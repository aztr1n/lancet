// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 宿主侧流式文本搜索：glob 目录剪枝、有界复用缓冲逐行 UTF-8/NUL 扫描与紧凑 JSON 输出上限提前中止。

use std::ffi::{OsStr, OsString};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use globset::{GlobBuilder, GlobMatcher};
use regex::{Regex, RegexBuilder};
use rustix::fs::{Dir, FileType, Mode, OFlags, ResolveFlags, fstat, openat, openat2};
use rustix::io::Errno;
use serde::Serialize;

use crate::dispatch::TOOL_MEMORY_LIMIT_BYTES;
use crate::read_dir::HostDir;

/// 宿主侧正则编译的尺寸上限（10 MiB），防止不受信任模式耗尽内存。
const SEARCH_REGEX_SIZE_LIMIT: usize = 10 * 1024 * 1024;
/// 宿主侧正则 DFA 缓存上限（2 MiB）。
const SEARCH_REGEX_DFA_SIZE_LIMIT: usize = 2 * 1024 * 1024;
/// 流式文件读取分块大小（32 KiB）。
const SEARCH_CHUNK_SIZE: usize = 32 * 1024;
/// 跨文件复用的行缓冲容量上限（64 KiB），避免单个超长行长期占用内存。
const MAX_REUSABLE_LINE_CAP: usize = 64 * 1024;
/// glob 花括号展开的最大分支数；超过则退回保守不剪枝。
const MAX_BRACE_BRANCHES: usize = 64;
/// 单个 glob 分支支持剪枝的最大路径段数（位掩码宽度 0..=63）。
const MAX_PRUNER_SEGMENTS: usize = 63;

/// 文本搜索命中记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    pub path: String,
    pub line_no: u32,
    pub text: String,
}

/// 宿主侧搜索参数与执行约束。
pub struct SearchOptions<'a> {
    pub pattern: &'a str,
    pub glob: Option<&'a str>,
    pub skip_git: bool,
    pub output_limit: u64,
    pub deadline: Instant,
    pub cancelled: &'a AtomicBool,
}

/// 宿主侧搜索失败或中断原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchError {
    /// 业务或 I/O 错误（无效正则/glob、非 UTF-8 目录项、单文件超 128 MiB 等）。
    ToolError(String),
    /// 累计命中结果的紧凑 JSON 字节数超过 `output_limit`。
    OutputLimitExceeded { bytes: u64, limit: u64 },
    /// 调用已被取消。
    Cancelled,
    /// 调用到达截止时间。
    Deadline,
}

/// 搜索遍历统计，用于回归测试核对目录剪枝与提前中止。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SearchStats {
    pub dirs_opened: usize,
    pub files_scanned: usize,
}

#[derive(Serialize)]
struct SearchHitJson<'a> {
    line_no: u32,
    path: &'a str,
    text: &'a str,
}

struct JsonSize(u64);

impl std::io::Write for JsonSize {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn json_hit_bytes(path: &str, line_no: u32, text: &str) -> u64 {
    let mut size = JsonSize(0);
    serde_json::to_writer(
        &mut size,
        &SearchHitJson {
            line_no,
            path,
            text,
        },
    )
    .expect("SearchHit 可编码为 JSON");
    size.0
}

struct ScanScratch {
    buf: Vec<u8>,
    line_buf: String,
}

impl ScanScratch {
    fn new() -> Self {
        Self {
            buf: vec![0u8; 4 + SEARCH_CHUNK_SIZE],
            line_buf: String::new(),
        }
    }

    fn reset_line(&mut self) {
        if self.line_buf.capacity() > MAX_REUSABLE_LINE_CAP {
            self.line_buf = String::new();
        } else {
            self.line_buf.clear();
        }
    }
}

struct SearchCtx<'a> {
    dir: &'a HostDir,
    re: &'a Regex,
    glob_matcher: Option<&'a GlobMatcher>,
    pruner: &'a GlobDirPruner,
    skip_git: bool,
    output_limit: u64,
    deadline: Instant,
    cancelled: &'a AtomicBool,
    scratch: ScanScratch,
    hits: Vec<SearchHit>,
    json_bytes: u64,
    stats: SearchStats,
}

impl SearchCtx<'_> {
    fn check_interrupt(&self) -> Result<(), SearchError> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(SearchError::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(SearchError::Deadline);
        }
        Ok(())
    }
}

/// 在 `HostDir` 根内执行流式文本搜索并返回命中列表与统计信息。
pub(crate) fn search_host_dir(
    dir: &HostDir,
    opts: SearchOptions<'_>,
) -> Result<(Vec<SearchHit>, SearchStats), SearchError> {
    let re = RegexBuilder::new(opts.pattern)
        .size_limit(SEARCH_REGEX_SIZE_LIMIT)
        .dfa_size_limit(SEARCH_REGEX_DFA_SIZE_LIMIT)
        .build()
        .map_err(|err| {
            SearchError::ToolError(format!("正则表达式 `{}` 无效：{err}", opts.pattern))
        })?;

    let (glob_matcher, pruner) = match opts.glob {
        Some(pat) => {
            let matcher = GlobBuilder::new(pat)
                .literal_separator(true)
                .build()
                .map_err(|err| SearchError::ToolError(format!("glob 模式 `{pat}` 无效：{err}")))?
                .compile_matcher();
            let pruner = GlobDirPruner::compile(pat);
            (Some(matcher), pruner)
        }
        None => (None, GlobDirPruner::unpruned()),
    };

    // 空数组 `[]` 的紧凑 JSON 长度为 2 字节。
    let initial_json_bytes = 2u64;
    if initial_json_bytes > opts.output_limit {
        return Err(SearchError::OutputLimitExceeded {
            bytes: initial_json_bytes,
            limit: opts.output_limit,
        });
    }

    let mut ctx = SearchCtx {
        dir,
        re: &re,
        glob_matcher: glob_matcher.as_ref(),
        pruner: &pruner,
        skip_git: opts.skip_git,
        output_limit: opts.output_limit,
        deadline: opts.deadline,
        cancelled: opts.cancelled,
        scratch: ScanScratch::new(),
        hits: Vec::new(),
        json_bytes: initial_json_bytes,
        stats: SearchStats::default(),
    };

    ctx.check_interrupt()?;

    let root_rd = openat(
        dir.root_fd(),
        c".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|err| SearchError::ToolError(format!("打开目录 `.` 失败：{err}")))?;
    ctx.stats.dirs_opened += 1;

    let init_state = ctx.pruner.initial_state();
    search_dir_fd(&mut ctx, root_rd, "", &init_state)?;

    ctx.hits
        .sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.line_no.cmp(&b.line_no)));
    Ok((ctx.hits, ctx.stats))
}

enum EntryKind {
    Dir,
    File,
    Symlink,
}

struct PendingEntry {
    name: String,
    kind: EntryKind,
}

fn search_dir_fd(
    ctx: &mut SearchCtx<'_>,
    dir_fd: OwnedFd,
    rel_dir: &str,
    pruner_state: &PrunerState,
) -> Result<(), SearchError> {
    ctx.check_interrupt()?;

    let dir_label = if rel_dir.is_empty() { "." } else { rel_dir };
    let mut dir = Dir::read_from(&dir_fd)
        .map_err(|err| SearchError::ToolError(format!("读取目录 `{dir_label}` 条目失败：{err}")))?;

    let mut entries: Vec<PendingEntry> = Vec::new();
    while let Some(next) = dir.read() {
        let entry = next
            .map_err(|err| SearchError::ToolError(format!("遍历目录 `{dir_label}` 失败：{err}")))?;
        let name_bytes = entry.file_name().to_bytes();
        if name_bytes == b"." || name_bytes == b".." {
            continue;
        }

        let ft = match entry.file_type() {
            FileType::Unknown => {
                let name_os = OsStr::from_bytes(name_bytes);
                let Ok(child_fd) = openat2(
                    dir_fd.as_fd(),
                    name_os,
                    OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                    ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
                ) else {
                    continue;
                };
                let Ok(st) = fstat(&child_fd) else {
                    continue;
                };
                FileType::from_raw_mode(st.st_mode)
            }
            known => known,
        };

        let kind = match ft {
            FileType::Directory => EntryKind::Dir,
            FileType::RegularFile => EntryKind::File,
            FileType::Symlink => EntryKind::Symlink,
            _ => continue,
        };

        let Ok(name) = std::str::from_utf8(name_bytes) else {
            if matches!(kind, EntryKind::Symlink) {
                let access_child = join_rel_path(rel_dir, OsStr::from_bytes(name_bytes));
                if !ctx.dir.is_visible_symlink(&access_child, dir_label) {
                    continue;
                }
            }
            return Err(SearchError::ToolError(format!(
                "目录 `{dir_label}` 中有名称不是有效 UTF-8 的条目"
            )));
        };

        entries.push(PendingEntry {
            name: name.to_owned(),
            kind,
        });
    }
    drop(dir);

    entries.sort_by(|a, b| a.name.cmp(&b.name));

    for entry in entries {
        ctx.check_interrupt()?;
        match entry.kind {
            EntryKind::Dir => {
                if ctx.skip_git && entry.name == ".git" {
                    continue;
                }
                let next_state = ctx.pruner.step(pruner_state, &entry.name);
                if !ctx.pruner.can_have_descendant(&next_state) {
                    continue;
                }
                let rel_path = join_rel_str(rel_dir, &entry.name);
                let child_fd = match openat2(
                    dir_fd.as_fd(),
                    entry.name.as_str(),
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                    ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
                ) {
                    Ok(fd) => fd,
                    Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => continue,
                    Err(err) => {
                        return Err(SearchError::ToolError(format!(
                            "打开目录 `{rel_path}` 失败：{err}"
                        )));
                    }
                };
                ctx.stats.dirs_opened += 1;
                search_dir_fd(ctx, child_fd, &rel_path, &next_state)?;
            }
            EntryKind::File => {
                let rel_path = join_rel_str(rel_dir, &entry.name);
                if let Some(matcher) = ctx.glob_matcher
                    && !matcher.is_match(&rel_path)
                {
                    continue;
                }
                let rd_fd = match openat2(
                    dir_fd.as_fd(),
                    entry.name.as_str(),
                    OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                    Mode::empty(),
                    ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
                ) {
                    Ok(fd) => fd,
                    Err(Errno::NOENT | Errno::LOOP) => continue,
                    Err(err) => {
                        return Err(SearchError::ToolError(format!(
                            "打开文件 `{rel_path}` 失败：{err}"
                        )));
                    }
                };
                let st = fstat(&rd_fd).map_err(|err| {
                    SearchError::ToolError(format!("读取路径 `{rel_path}` 属性失败：{err}"))
                })?;
                if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
                    continue;
                }
                scan_candidate_file(ctx, std::fs::File::from(rd_fd), &rel_path)?;
            }
            EntryKind::Symlink => {
                let rel_path = join_rel_str(rel_dir, &entry.name);
                if let Some(matcher) = ctx.glob_matcher
                    && !matcher.is_match(&rel_path)
                {
                    continue;
                }
                let access_child = Path::new(&rel_path);
                let Some(file) = ctx
                    .dir
                    .open_symlink_regular_file(access_child, &rel_path)
                    .map_err(SearchError::ToolError)?
                else {
                    continue;
                };
                scan_candidate_file(ctx, file, &rel_path)?;
            }
        }
    }

    Ok(())
}

fn scan_candidate_file(
    ctx: &mut SearchCtx<'_>,
    file: std::fs::File,
    rel_path: &str,
) -> Result<(), SearchError> {
    ctx.stats.files_scanned += 1;
    let hits_start = ctx.hits.len();
    let json_start = ctx.json_bytes;
    let outcome = scan_reader_streaming(
        file,
        rel_path,
        TOOL_MEMORY_LIMIT_BYTES,
        ctx.re,
        ctx.output_limit,
        ctx.deadline,
        ctx.cancelled,
        &mut ctx.scratch,
        &mut ctx.hits,
        &mut ctx.json_bytes,
    )?;
    if outcome == FileScanOutcome::SkippedBinary {
        ctx.hits.truncate(hits_start);
        ctx.json_bytes = json_start;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileScanOutcome {
    Scanned,
    SkippedBinary,
}

/// 在可复用有界缓冲区上流式读取并逐行匹配正则，保留与 `read_utf8_bounded` 一致的
/// `[0, limit)` 字节窗口、NUL 拒绝、无效 UTF-8 检测与大小超限优先级。
#[allow(clippy::too_many_arguments)]
fn scan_reader_streaming(
    mut reader: impl std::io::Read,
    rel_path: &str,
    limit: usize,
    re: &Regex,
    output_limit: u64,
    deadline: Instant,
    cancelled: &AtomicBool,
    scratch: &mut ScanScratch,
    hits: &mut Vec<SearchHit>,
    json_bytes: &mut u64,
) -> Result<FileScanOutcome, SearchError> {
    scratch.line_buf.clear();
    let mut validated_bytes = 0usize;
    let mut pending_len = 0usize;
    let mut line_no = 0u32;

    let result = loop {
        if cancelled.load(Ordering::Relaxed) {
            break Err(SearchError::Cancelled);
        }
        if Instant::now() >= deadline {
            break Err(SearchError::Deadline);
        }

        let remaining = limit - (validated_bytes + pending_len);
        if remaining == 0 {
            match has_more_bytes(&mut reader, rel_path) {
                Ok(true) => {
                    break Err(SearchError::ToolError(format!(
                        "文件 `{rel_path}` 大小超过单次读取上限 {limit} 字节"
                    )));
                }
                Ok(false) => {
                    if pending_len > 0 && std::str::from_utf8(&scratch.buf[..pending_len]).is_err()
                    {
                        break Ok(FileScanOutcome::SkippedBinary);
                    }
                    if !scratch.line_buf.is_empty() {
                        line_no += 1;
                        let line = scratch.line_buf.as_str();
                        if re.is_match(line)
                            && let Err(err) =
                                push_hit(rel_path, line_no, line, output_limit, hits, json_bytes)
                        {
                            break Err(err);
                        }
                    }
                    break Ok(FileScanOutcome::Scanned);
                }
                Err(err) => break Err(err),
            }
        }

        let max_read = remaining.min(scratch.buf.len() - pending_len);
        let n = match reader.read(&mut scratch.buf[pending_len..pending_len + max_read]) {
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                break Err(SearchError::ToolError(format!(
                    "读取文件 `{rel_path}` 失败：{err}"
                )));
            }
        };
        if n == 0 {
            if pending_len > 0 && std::str::from_utf8(&scratch.buf[..pending_len]).is_err() {
                break Ok(FileScanOutcome::SkippedBinary);
            }
            if !scratch.line_buf.is_empty() {
                line_no += 1;
                let line = scratch.line_buf.as_str();
                if re.is_match(line)
                    && let Err(err) =
                        push_hit(rel_path, line_no, line, output_limit, hits, json_bytes)
                {
                    break Err(err);
                }
            }
            break Ok(FileScanOutcome::Scanned);
        }

        let total = pending_len + n;
        let slice = &scratch.buf[..total];
        let utf8_res = std::str::from_utf8(slice);
        let valid_end = match &utf8_res {
            Ok(_) => total,
            Err(err) => err.valid_up_to(),
        };

        // 按文件字节序判定：只扫描非法 UTF-8 之前的有效前缀，确保 NUL 与非 UTF-8 的先后不受分块影响。
        if slice[..valid_end].contains(&0) {
            break Ok(FileScanOutcome::SkippedBinary);
        }

        match utf8_res {
            Ok(valid) => {
                if let Err(err) = process_valid_chunk(
                    valid,
                    &mut scratch.line_buf,
                    &mut line_no,
                    rel_path,
                    re,
                    output_limit,
                    hits,
                    json_bytes,
                ) {
                    break Err(err);
                }
                validated_bytes += valid.len();
                pending_len = 0;
            }
            Err(err) => {
                if err.error_len().is_some() {
                    break Ok(FileScanOutcome::SkippedBinary);
                }
                let valid = std::str::from_utf8(&slice[..valid_end]).expect("已校验为有效 UTF-8");
                if let Err(err) = process_valid_chunk(
                    valid,
                    &mut scratch.line_buf,
                    &mut line_no,
                    rel_path,
                    re,
                    output_limit,
                    hits,
                    json_bytes,
                ) {
                    break Err(err);
                }
                validated_bytes += valid.len();
                scratch.buf.copy_within(valid_end..total, 0);
                pending_len = total - valid_end;
            }
        }
    };

    scratch.reset_line();
    result
}

#[allow(clippy::too_many_arguments)]
fn process_valid_chunk(
    valid: &str,
    line_buf: &mut String,
    line_no: &mut u32,
    rel_path: &str,
    re: &Regex,
    output_limit: u64,
    hits: &mut Vec<SearchHit>,
    json_bytes: &mut u64,
) -> Result<(), SearchError> {
    let mut start = 0usize;
    while let Some(rel_nl) = valid[start..].find('\n') {
        let nl = start + rel_nl;
        let segment = &valid[start..nl];
        *line_no += 1;
        let line = if line_buf.is_empty() {
            segment.strip_suffix('\r').unwrap_or(segment)
        } else {
            line_buf.push_str(segment);
            line_buf.strip_suffix('\r').unwrap_or(line_buf.as_str())
        };
        if re.is_match(line) {
            push_hit(rel_path, *line_no, line, output_limit, hits, json_bytes)?;
        }
        if !line_buf.is_empty() {
            line_buf.clear();
        }
        start = nl + 1;
    }
    if start < valid.len() {
        line_buf.push_str(&valid[start..]);
    }
    Ok(())
}

fn push_hit(
    rel_path: &str,
    line_no: u32,
    text: &str,
    output_limit: u64,
    hits: &mut Vec<SearchHit>,
    json_bytes: &mut u64,
) -> Result<(), SearchError> {
    let comma = u64::from(!hits.is_empty());
    let delta = comma + json_hit_bytes(rel_path, line_no, text);
    let next_bytes = json_bytes.saturating_add(delta);
    if next_bytes > output_limit {
        return Err(SearchError::OutputLimitExceeded {
            bytes: next_bytes,
            limit: output_limit,
        });
    }
    *json_bytes = next_bytes;
    hits.push(SearchHit {
        path: rel_path.to_owned(),
        line_no,
        text: text.to_owned(),
    });
    Ok(())
}

fn has_more_bytes(reader: &mut impl std::io::Read, rel_path: &str) -> Result<bool, SearchError> {
    let mut probe = [0u8; 1];
    loop {
        match reader.read(&mut probe) {
            Ok(0) => return Ok(false),
            Ok(_) => return Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(SearchError::ToolError(format!(
                    "读取文件 `{rel_path}` 失败：{err}"
                )));
            }
        }
    }
}

fn join_rel_str(rel_dir: &str, name: &str) -> String {
    if rel_dir.is_empty() {
        name.to_owned()
    } else {
        format!("{rel_dir}/{name}")
    }
}

fn join_rel_path(rel_dir: &str, name: &OsStr) -> std::path::PathBuf {
    if rel_dir.is_empty() {
        std::path::PathBuf::from(name)
    } else {
        let mut out = OsString::from(rel_dir);
        out.push("/");
        out.push(name);
        std::path::PathBuf::from(out)
    }
}

// ---------------------------------------------------------------------------
// Glob 目录剪枝器：基于路径段 NFA 的保守前缀匹配（零漏报）
// ---------------------------------------------------------------------------

enum SegmentMatcher {
    GlobStar,
    Literal(String),
    Glob(GlobMatcher),
}

struct PrunerBranch {
    segments: Vec<SegmentMatcher>,
}

impl PrunerBranch {
    fn epsilon_closure(&self, mut mask: u64) -> u64 {
        loop {
            let mut next = mask;
            for (i, seg) in self.segments.iter().enumerate() {
                if matches!(seg, SegmentMatcher::GlobStar) && (mask & (1u64 << i)) != 0 {
                    next |= 1u64 << (i + 1);
                }
            }
            if next == mask {
                return mask;
            }
            mask = next;
        }
    }

    fn initial_state(&self) -> u64 {
        self.epsilon_closure(1u64)
    }

    fn step(&self, mask: u64, dir_name: &str) -> u64 {
        if mask == 0 {
            return 0;
        }
        let mut next = 0u64;
        for (i, seg) in self.segments.iter().enumerate() {
            if (mask & (1u64 << i)) == 0 {
                continue;
            }
            match seg {
                SegmentMatcher::GlobStar => {
                    next |= 1u64 << i;
                }
                SegmentMatcher::Literal(lit) => {
                    if lit == dir_name {
                        next |= 1u64 << (i + 1);
                    }
                }
                SegmentMatcher::Glob(matcher) => {
                    if matcher.is_match(dir_name) {
                        next |= 1u64 << (i + 1);
                    }
                }
            }
        }
        self.epsilon_closure(next)
    }

    fn can_have_descendant(&self, mask: u64) -> bool {
        if self.segments.is_empty() {
            return false;
        }
        let non_terminal_mask = (1u64 << self.segments.len()) - 1;
        (mask & non_terminal_mask) != 0
    }
}

struct GlobDirPruner {
    /// `None` 表示不剪枝（所有子目录均进入）。
    branches: Option<Vec<PrunerBranch>>,
}

struct PrunerState {
    masks: Vec<u64>,
}

impl GlobDirPruner {
    fn unpruned() -> Self {
        Self { branches: None }
    }

    fn compile(pattern: &str) -> Self {
        let Some(expanded) = expand_braces(pattern, MAX_BRACE_BRANCHES) else {
            return Self::unpruned();
        };
        let mut branches = Vec::with_capacity(expanded.len());
        for branch_pat in expanded {
            let Some(raw_segs) = split_glob_segments(&branch_pat) else {
                return Self::unpruned();
            };
            if raw_segs.len() > MAX_PRUNER_SEGMENTS {
                return Self::unpruned();
            }
            let mut segments = Vec::with_capacity(raw_segs.len());
            for seg in raw_segs {
                if seg == "**" {
                    segments.push(SegmentMatcher::GlobStar);
                } else if !seg.contains(['*', '?', '[', ']', '\\']) {
                    segments.push(SegmentMatcher::Literal(seg));
                } else {
                    let Ok(glob) = GlobBuilder::new(&seg).literal_separator(true).build() else {
                        return Self::unpruned();
                    };
                    segments.push(SegmentMatcher::Glob(glob.compile_matcher()));
                }
            }
            branches.push(PrunerBranch { segments });
        }
        Self {
            branches: Some(branches),
        }
    }

    fn initial_state(&self) -> PrunerState {
        match &self.branches {
            None => PrunerState { masks: Vec::new() },
            Some(branches) => PrunerState {
                masks: branches.iter().map(PrunerBranch::initial_state).collect(),
            },
        }
    }

    fn step(&self, state: &PrunerState, dir_name: &str) -> PrunerState {
        match &self.branches {
            None => PrunerState { masks: Vec::new() },
            Some(branches) => PrunerState {
                masks: branches
                    .iter()
                    .zip(&state.masks)
                    .map(|(b, &m)| b.step(m, dir_name))
                    .collect(),
            },
        }
    }

    fn can_have_descendant(&self, state: &PrunerState) -> bool {
        match &self.branches {
            None => true,
            Some(branches) => branches
                .iter()
                .zip(&state.masks)
                .any(|(b, &m)| b.can_have_descendant(m)),
        }
    }
}

/// 展开 glob 中的 `{a,b}` 花括号分支；遇到字符类含 `/`、不匹配括号或分支爆炸时返回 `None`。
fn expand_braces(pat: &str, max_branches: usize) -> Option<Vec<String>> {
    let bytes = pat.as_bytes();
    let mut i = 0usize;
    let mut in_class = false;
    let mut class_start = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i += 2;
            continue;
        }
        if in_class {
            if b == b'/' {
                return None;
            }
            if b == b']' && i > class_start {
                in_class = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'[' => {
                in_class = true;
                class_start = i + 1;
                if class_start < bytes.len()
                    && (bytes[class_start] == b'!' || bytes[class_start] == b'^')
                {
                    class_start += 1;
                }
                i += 1;
            }
            b'{' => {
                let prefix = &pat[..i];
                let (alts, end_idx) = parse_brace_group(pat, i)?;
                let suffix = &pat[end_idx + 1..];
                let suffix_expanded = expand_braces(suffix, max_branches)?;
                let mut out = Vec::new();
                for alt in alts {
                    let alt_expanded = expand_braces(alt, max_branches)?;
                    for a in &alt_expanded {
                        for s in &suffix_expanded {
                            if out.len() >= max_branches {
                                return None;
                            }
                            let mut combined =
                                String::with_capacity(prefix.len() + a.len() + s.len());
                            combined.push_str(prefix);
                            combined.push_str(a);
                            combined.push_str(s);
                            out.push(combined);
                        }
                    }
                }
                return Some(out);
            }
            b'}' => return None,
            _ => i += 1,
        }
    }

    if in_class {
        return None;
    }
    Some(vec![pat.to_owned()])
}

fn parse_brace_group(pat: &str, open_idx: usize) -> Option<(Vec<&str>, usize)> {
    let bytes = pat.as_bytes();
    let mut i = open_idx + 1;
    let mut depth = 1usize;
    let mut in_class = false;
    let mut class_start = 0usize;
    let mut alt_start = open_idx + 1;
    let mut alts = Vec::new();

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i += 2;
            continue;
        }
        if in_class {
            if b == b'/' {
                return None;
            }
            if b == b']' && i > class_start {
                in_class = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'[' => {
                in_class = true;
                class_start = i + 1;
                if class_start < bytes.len()
                    && (bytes[class_start] == b'!' || bytes[class_start] == b'^')
                {
                    class_start += 1;
                }
            }
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    alts.push(&pat[alt_start..i]);
                    return Some((alts, i));
                }
            }
            b',' if depth == 1 => {
                alts.push(&pat[alt_start..i]);
                alt_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }

    None
}

/// 按字符类外的 `/` 将无花括号 glob 拆分为路径段；字符类含 `/` 时返回 `None`。
fn split_glob_segments(pat: &str) -> Option<Vec<String>> {
    let bytes = pat.as_bytes();
    let mut segs = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut in_class = false;
    let mut class_start = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            i += 2;
            continue;
        }
        if in_class {
            if b == b'/' {
                return None;
            }
            if b == b']' && i > class_start {
                in_class = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'[' => {
                in_class = true;
                class_start = i + 1;
                if class_start < bytes.len()
                    && (bytes[class_start] == b'!' || bytes[class_start] == b'^')
                {
                    class_start += 1;
                }
            }
            b'/' => {
                segs.push(pat[start..i].to_owned());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }

    if in_class {
        return None;
    }
    segs.push(pat[start..].to_owned());
    Some(segs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn should_descend(pattern: &str, dirs: &[&str]) -> bool {
        let pruner = GlobDirPruner::compile(pattern);
        let mut state = pruner.initial_state();
        for dir in dirs {
            state = pruner.step(&state, dir);
            if !pruner.can_have_descendant(&state) {
                return false;
            }
        }
        true
    }

    #[test]
    fn glob_dir_pruner_prunes_unrelated_and_preserves_matches() {
        assert!(!should_descend("*.rs", &["src"]));
        assert!(!should_descend("*.rs", &["dir.rs"]));

        assert!(should_descend("src/**/*.rs", &["src"]));
        assert!(should_descend("src/**/*.rs", &["src", "a", "b"]));
        assert!(!should_descend("src/**/*.rs", &["tests"]));

        assert!(should_descend("src/*.rs", &["src"]));
        assert!(!should_descend("src/*.rs", &["src", "sub"]));
        assert!(!should_descend("src/*.rs", &["src", "dir.rs"]));

        assert!(should_descend("{src,crates}/**/*.rs", &["src"]));
        assert!(should_descend("{src,crates}/**/*.rs", &["crates", "node"]));
        assert!(!should_descend("{src,crates}/**/*.rs", &["docs"]));

        assert!(should_descend("{src/a,tests/b}/*.rs", &["src"]));
        assert!(should_descend("{src/a,tests/b}/*.rs", &["src", "a"]));
        assert!(!should_descend("{src/a,tests/b}/*.rs", &["src", "c"]));
        assert!(should_descend("{src/a,tests/b}/*.rs", &["tests", "b"]));
        assert!(!should_descend("{src/a,tests/b}/*.rs", &["tests", "a"]));

        assert!(should_descend("a/?/c.txt", &["a"]));
        assert!(should_descend("a/?/c.txt", &["a", "x"]));
        assert!(!should_descend("a/?/c.txt", &["a", "xy"]));
        assert!(!should_descend("a/?/c.txt", &["a", "x", "z"]));

        assert!(should_descend("[ab]/*.rs", &["a"]));
        assert!(should_descend("[ab]/*.rs", &["b"]));
        assert!(!should_descend("[ab]/*.rs", &["c"]));

        assert!(should_descend("**/target/**", &["any", "dir"]));
        assert!(should_descend(".git/**", &[".git"]));
        assert!(!should_descend(".git/**", &["src"]));

        // 超过展开上限时保守退回不剪枝。
        let huge = "{a,b}/{a,b}/{a,b}/{a,b}/{a,b}/{a,b}/{a,b}/*.rs";
        assert!(should_descend(huge, &["anything"]));
    }

    #[test]
    fn json_hit_bytes_matches_serde_json_compact_encoding() {
        let samples = vec![
            SearchHit {
                path: "a.rs".to_owned(),
                line_no: 1,
                text: "hello".to_owned(),
            },
            SearchHit {
                path: "dir/\"quote\"\\中文.rs".to_owned(),
                line_no: 12345,
                text: "tab\tquote\"backslash\\ctrl\x07中".to_owned(),
            },
        ];

        let mut acc = 2u64;
        let mut hits = Vec::new();
        for s in &samples {
            push_hit(&s.path, s.line_no, &s.text, u64::MAX, &mut hits, &mut acc).unwrap();
            let as_value: Vec<_> = hits
                .iter()
                .map(|h| json!({"path": h.path, "line_no": h.line_no, "text": h.text}))
                .collect();
            let exact = serde_json::to_vec(&as_value).unwrap().len() as u64;
            assert_eq!(acc, exact);
        }
    }

    struct ChunkedReader<'a> {
        data: &'a [u8],
        step: usize,
    }

    impl std::io::Read for ChunkedReader<'_> {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let n = self.data.len().min(out.len()).min(self.step);
            out[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            Ok(n)
        }
    }

    #[test]
    fn streaming_scanner_matches_lines_and_precedence_across_chunks() {
        let re = Regex::new("needle").unwrap();
        let cancel = AtomicBool::new(false);
        let deadline = Instant::now() + Duration::from_secs(5);
        let text = "first\r\nneedle one\r\nplain\rneedle two\nlast needle";

        for step in [1usize, 2, 5, 13, 1024] {
            let mut scratch = ScanScratch::new();
            let mut hits = Vec::new();
            let mut json_bytes = 2u64;
            let outcome = scan_reader_streaming(
                ChunkedReader {
                    data: text.as_bytes(),
                    step,
                },
                "f.txt",
                1024,
                &re,
                u64::MAX,
                deadline,
                &cancel,
                &mut scratch,
                &mut hits,
                &mut json_bytes,
            )
            .unwrap();
            assert_eq!(outcome, FileScanOutcome::Scanned, "step={step}");
            assert_eq!(
                hits,
                vec![
                    SearchHit {
                        path: "f.txt".to_owned(),
                        line_no: 2,
                        text: "needle one".to_owned(),
                    },
                    SearchHit {
                        path: "f.txt".to_owned(),
                        line_no: 3,
                        text: "plain\rneedle two".to_owned(),
                    },
                    SearchHit {
                        path: "f.txt".to_owned(),
                        line_no: 4,
                        text: "last needle".to_owned(),
                    },
                ],
                "step={step}"
            );
        }

        // 窗口边界与 NUL / 非 UTF-8 / 超限优先级不随步长变化。
        let limit = 16usize;
        let mut nul_in_window = vec![b'a'; limit + 4];
        nul_in_window[limit - 1] = 0;

        let mut nul_past_limit = vec![b'a'; limit + 4];
        nul_past_limit[limit] = 0;

        let mut bad_in_window = vec![b'a'; limit + 4];
        bad_in_window[limit - 1] = 0xff;

        let mut cjk_straddling = vec![b'a'; limit - 1];
        cjk_straddling.extend_from_slice("中".as_bytes());

        for step in [1usize, 3, 64] {
            let mut scratch = ScanScratch::new();
            let mut hits = Vec::new();
            let mut json_bytes = 2u64;
            assert_eq!(
                scan_reader_streaming(
                    ChunkedReader {
                        data: &nul_in_window,
                        step,
                    },
                    "f",
                    limit,
                    &re,
                    u64::MAX,
                    deadline,
                    &cancel,
                    &mut scratch,
                    &mut hits,
                    &mut json_bytes,
                )
                .unwrap(),
                FileScanOutcome::SkippedBinary,
                "step={step}"
            );
            assert!(
                matches!(
                    scan_reader_streaming(
                        ChunkedReader {
                            data: &nul_past_limit,
                            step,
                        },
                        "f",
                        limit,
                        &re,
                        u64::MAX,
                        deadline,
                        &cancel,
                        &mut scratch,
                        &mut hits,
                        &mut json_bytes,
                    ),
                    Err(SearchError::ToolError(msg)) if msg.contains("超过单次读取上限")
                ),
                "step={step}"
            );
            assert_eq!(
                scan_reader_streaming(
                    ChunkedReader {
                        data: &bad_in_window,
                        step,
                    },
                    "f",
                    limit,
                    &re,
                    u64::MAX,
                    deadline,
                    &cancel,
                    &mut scratch,
                    &mut hits,
                    &mut json_bytes,
                )
                .unwrap(),
                FileScanOutcome::SkippedBinary,
                "step={step}"
            );
            assert!(
                matches!(
                    scan_reader_streaming(
                        ChunkedReader {
                            data: &cjk_straddling,
                            step,
                        },
                        "f",
                        limit,
                        &re,
                        u64::MAX,
                        deadline,
                        &cancel,
                        &mut scratch,
                        &mut hits,
                        &mut json_bytes,
                    ),
                    Err(SearchError::ToolError(msg)) if msg.contains("超过单次读取上限")
                ),
                "step={step}"
            );
        }
    }

    #[test]
    fn host_dir_search_prunes_dirs_and_aborts_early_on_output_limit() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for i in 0..20 {
            let dir = root.join(format!("unrelated_{i:02}/nested"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("a.rs"), "needle\n").unwrap();
        }
        std::fs::create_dir_all(root.join("src/sub")).unwrap();
        std::fs::write(root.join("src/sub/hit.rs"), "needle in src\n").unwrap();
        std::fs::write(root.join("top.rs"), "needle at root\n").unwrap();
        // 命中行之后出现 NUL/非法 UTF-8 时整文件命中必须回滚丢弃。
        std::fs::write(root.join("src/late_nul.rs"), b"needle\n\0binary").unwrap();
        std::fs::write(root.join("src/late_bad.rs"), b"needle\n\xffbad").unwrap();

        let dir = HostDir::open("work", root).unwrap();
        let cancel = AtomicBool::new(false);

        // 限定 glob 只打开 root、src、src/sub 三个目录。
        let (hits, stats) = dir
            .search_with_stats(SearchOptions {
                pattern: "needle",
                glob: Some("src/**/*.rs"),
                skip_git: true,
                output_limit: 64 * 1024,
                deadline: Instant::now() + Duration::from_secs(5),
                cancelled: &cancel,
            })
            .unwrap();
        assert_eq!(stats.dirs_opened, 3);
        assert_eq!(
            hits,
            vec![SearchHit {
                path: "src/sub/hit.rs".to_owned(),
                line_no: 1,
                text: "needle in src".to_owned(),
            }]
        );

        // 顶层 glob 只打开根目录 1 次。
        let (top_hits, top_stats) = dir
            .search_with_stats(SearchOptions {
                pattern: "needle",
                glob: Some("*.rs"),
                skip_git: true,
                output_limit: 64 * 1024,
                deadline: Instant::now() + Duration::from_secs(5),
                cancelled: &cancel,
            })
            .unwrap();
        assert_eq!(top_stats.dirs_opened, 1);
        assert_eq!(top_hits.len(), 1);
        assert_eq!(top_hits[0].path, "top.rs");

        // 极小 output_limit 立即提前中止，不扫描全部文件。
        let many_tmp = tempfile::tempdir().unwrap();
        for i in 0..100 {
            std::fs::write(
                many_tmp.path().join(format!("f_{i:03}.txt")),
                "match line one\nmatch line two\n",
            )
            .unwrap();
        }
        let many_dir = HostDir::open("many", many_tmp.path()).unwrap();
        let err = many_dir
            .search_with_stats(SearchOptions {
                pattern: "match",
                glob: None,
                skip_git: true,
                output_limit: 120,
                deadline: Instant::now() + Duration::from_secs(5),
                cancelled: &cancel,
            })
            .unwrap_err();
        assert!(matches!(
            err,
            SearchError::OutputLimitExceeded { limit: 120, .. }
        ));

        // 取消标志生效。
        cancel.store(true, Ordering::Relaxed);
        let err = many_dir
            .search_with_stats(SearchOptions {
                pattern: "match",
                glob: None,
                skip_git: true,
                output_limit: 64 * 1024,
                deadline: Instant::now() + Duration::from_secs(5),
                cancelled: &cancel,
            })
            .unwrap_err();
        assert_eq!(err, SearchError::Cancelled);
    }
}
