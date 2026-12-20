// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 宿主目录资源与共用路径解析：基于 `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)` 的逐分量安全解析、
//! 只读文件/目录访问与原子写入。

use std::collections::VecDeque;
use std::ffi::{OsStr, OsString};
use std::io::{Read as _, Write as _};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context as _;
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, ResolveFlags, fchmod, fstat, mkdirat, open, openat,
    openat2, readlinkat, renameat, unlinkat,
};
use rustix::io::Errno;

use crate::dispatch::TOOL_MEMORY_LIMIT_BYTES;

/// 跟随符号链接的最大累计跳转次数，与 Linux `MAXSYMLINKS` 对齐。
const MAX_SYMLINK_DEPTH: usize = 40;
/// 单个路径分量的最大字节数，与 Linux `NAME_MAX` 对齐。
const MAX_PATH_COMPONENT_BYTES: usize = 255;
/// 目标绝对路径的最大字节数，与 Linux `PATH_MAX`（4,096 字节，含结尾 NUL）对齐。
const MAX_ABS_PATH_BYTES: usize = 4095;

static WRITE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// `entries` 返回的直接子项元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
    pub is_link: bool,
}

/// 读取文本文件时的 NUL 字节处理策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NulPolicy {
    /// 允许合法 UTF-8 文本中包含 NUL 字节。
    Allow,
    /// 在分块读取期间遇 NUL 字节即按二进制提前中止。
    Reject,
}

/// 读取目录内文本文件失败的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadError {
    /// 文件内容不是有效的 UTF-8 文本。
    NonUtf8(String),
    /// 在 `NulPolicy::Reject` 策略下遇到 NUL 字节。
    ContainsNul,
    /// 路径、文件类型、权限、大小上限或 I/O 错误。
    Other(String),
}

impl ReadError {
    /// 取出面向调用方的错误说明文本。
    pub fn into_message(self) -> String {
        match self {
            Self::NonUtf8(msg) | Self::Other(msg) => msg,
            Self::ContainsNul => "文件包含 NUL 字节，不是纯文本".to_owned(),
        }
    }
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NonUtf8(msg) | Self::Other(msg) => f.write_str(msg),
            Self::ContainsNul => f.write_str("文件包含 NUL 字节，不是纯文本"),
        }
    }
}

/// `HostDir::write_file` 的写入结果。
pub(crate) struct WriteFileResult {
    /// 实际写入的根相对路径（有效 UTF-8）。
    pub real_rel: String,
    /// 文件是否实际发生变化（内容相同时为 `false`，未落盘）。
    pub changed: bool,
}

/// 绑定到单个经核验宿主工作目录根 fd 的目录资源，读与写共用同一个根 fd。
#[derive(Clone)]
pub struct HostDir {
    inner: Arc<HostDirInner>,
}

struct HostDirInner {
    name: String,
    root_path: PathBuf,
    root_fd: OwnedFd,
}

struct FoundTarget {
    /// `None` 表示根目录本身，使用 `root_fd`。
    fd: Option<OwnedFd>,
    real_rel: PathBuf,
    file_type: FileType,
}

impl FoundTarget {
    fn as_fd<'a>(&'a self, root_fd: &'a OwnedFd) -> BorrowedFd<'a> {
        self.fd
            .as_ref()
            .map_or_else(|| root_fd.as_fd(), AsFd::as_fd)
    }
}

impl HostDir {
    /// 打开给定宿主目录根的 `O_PATH` fd。
    pub fn open(name: &str, canonical_root: &Path) -> anyhow::Result<Self> {
        let root_fd = openat2(
            CWD,
            canonical_root,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::NO_SYMLINKS,
        )
        .with_context(|| format!("打开目录 `{name}` 失败"))?;
        Ok(Self {
            inner: Arc::new(HostDirInner {
                name: name.to_owned(),
                root_path: canonical_root.to_path_buf(),
                root_fd,
            }),
        })
    }

    /// 返回该目录在配置中的句柄名。
    pub fn name(&self) -> &str {
        &self.inner.name
    }

    /// 返回该目录在宿主上的真实绝对路径。
    pub fn root_path(&self) -> &Path {
        &self.inner.root_path
    }

    /// 返回该目录已核验的 `O_PATH` 根 fd。
    pub fn root_fd(&self) -> BorrowedFd<'_> {
        self.inner.root_fd.as_fd()
    }

    /// 读取目录内 `path` 处的 UTF-8 文本文件；目标不存在（`ENOENT`）时返回 `Ok(None)`。
    pub fn read(&self, path: &str, nul_policy: NulPolicy) -> Result<Option<String>, ReadError> {
        let Some(target) = self.resolve_target(path).map_err(ReadError::Other)? else {
            return Ok(None);
        };

        if target.file_type == FileType::Directory {
            return Err(ReadError::Other(format!("目标 `{path}` 是目录，不是文件")));
        }
        if target.file_type != FileType::RegularFile {
            return Err(ReadError::Other(format!("目标 `{path}` 不是普通文件")));
        }

        let proc_path = format!(
            "/proc/self/fd/{}",
            target.as_fd(&self.inner.root_fd).as_raw_fd()
        );
        let rd_fd = open(proc_path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())
            .map_err(|err| ReadError::Other(format!("打开文件 `{path}` 失败：{err}")))?;
        drop(target);

        read_utf8_bounded(
            std::fs::File::from(rd_fd),
            path,
            TOOL_MEMORY_LIMIT_BYTES,
            nul_policy,
        )
        .map(Some)
    }

    /// 列出目录内 `path` 处的直接子项；目标不存在（`ENOENT`）时返回 `Ok(None)`。
    pub fn entries(&self, path: &str) -> Result<Option<Vec<DirEntry>>, String> {
        let (access_dir_rel, require_dir) = self.lexical_rel(path)?;
        let Some(target) = self.resolve_rel(&access_dir_rel, require_dir, path)? else {
            return Ok(None);
        };

        if target.file_type != FileType::Directory {
            return Err(format!("路径 `{path}` 不是目录"));
        }

        let rd_fd = openat(
            target.as_fd(&self.inner.root_fd),
            c".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|err| format!("打开目录 `{path}` 失败：{err}"))?;
        let mut dir =
            Dir::new(rd_fd).map_err(|err| format!("读取目录 `{path}` 条目失败：{err}"))?;

        let mut entries = Vec::new();
        while let Some(next) = dir.read() {
            let entry = next.map_err(|err| format!("遍历目录 `{path}` 失败：{err}"))?;
            let name_bytes = entry.file_name().to_bytes();
            if name_bytes == b"." || name_bytes == b".." {
                continue;
            }

            let name_os = OsStr::from_bytes(name_bytes);
            let access_child = join_rel(&access_dir_rel, name_os);
            let real_child = join_rel(&target.real_rel, name_os);

            let Ok(child_fd) = self.open_rel_component(&real_child, OFlags::empty()) else {
                continue;
            };
            let Ok(st) = fstat(&child_fd) else {
                continue;
            };
            let ft = FileType::from_raw_mode(st.st_mode);
            drop(child_fd);

            let (is_dir, is_link) = match ft {
                FileType::RegularFile | FileType::Directory => (ft == FileType::Directory, false),
                FileType::Symlink => {
                    let Ok(Some(found)) = self.resolve_rel(&access_child, false, path) else {
                        continue;
                    };
                    if !matches!(found.file_type, FileType::RegularFile | FileType::Directory) {
                        continue;
                    }
                    (found.file_type == FileType::Directory, true)
                }
                _ => continue,
            };

            let Ok(name) = std::str::from_utf8(name_bytes) else {
                return Err(format!("目录 `{path}` 中有名称不是有效 UTF-8 的条目"));
            };
            entries.push(DirEntry {
                name: name.to_owned(),
                is_dir,
                is_link,
            });
        }

        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Some(entries))
    }

    /// 逐分量核验越界后，在已核验的上级目录内写临时文件并改名就位；内容相同时不写。
    pub(crate) fn write_file(&self, path: &str, content: &str) -> Result<WriteFileResult, String> {
        let (access_rel, require_dir) = self.lexical_rel(path)?;
        if access_rel.as_os_str().is_empty() {
            return Err(format!("目标 `{path}` 是目录，无法作为文件写入"));
        }

        let mut queue = rel_to_queue(&access_rel, require_dir);
        let mut dirs: Vec<OsString> = Vec::new();
        let mut symlinks = 0usize;

        while let Some(comp) = queue.pop_front() {
            if comp.as_os_str() == OsStr::new(".") {
                continue;
            }
            if comp.as_os_str() == OsStr::new("..") {
                if dirs.pop().is_none() {
                    return Err(self.out_of_bounds_msg(path));
                }
                continue;
            }
            if comp.as_os_str().as_bytes().contains(&0) {
                return Err(format!("路径 `{path}` 包含非法空字节"));
            }

            let mut loc = parts_to_path(&dirs);
            loc.push(&comp);

            match self.open_rel_component(&loc, OFlags::empty()) {
                Ok(fd) => {
                    let st =
                        fstat(&fd).map_err(|err| format!("读取路径 `{path}` 属性失败：{err}"))?;
                    let ft = FileType::from_raw_mode(st.st_mode);
                    let is_dir = ft == FileType::Directory;

                    if ft == FileType::Symlink {
                        symlinks += 1;
                        if symlinks > MAX_SYMLINK_DEPTH {
                            return Err(format!("解析路径 `{path}` 时符号链接层数过多"));
                        }
                        self.push_symlink_target(&fd, path, &mut queue)?;
                    } else if is_dir && !queue.is_empty() {
                        dirs.push(comp);
                    } else if is_dir {
                        return Err(format!("目标 `{path}` 是目录，无法作为文件写入"));
                    } else if !queue.is_empty() {
                        if queue.iter().all(|c| c.as_os_str() == OsStr::new(".")) {
                            return Err(format!("路径 `{path}` 不是目录"));
                        }
                        return Err(format!("路径 `{path}` 的上级不是目录"));
                    } else {
                        if ft != FileType::RegularFile {
                            return Err(format!("目标 `{path}` 不是普通文件，无法写入"));
                        }
                        self.check_write_path_limits(&loc, path)?;
                        let real_rel = loc
                            .to_str()
                            .ok_or_else(|| format!("写入目标 `{path}` 解析后的路径不是有效 UTF-8"))?
                            .to_owned();

                        // 大小一致时必须实际读取比较内容；读不了则报错，只有确认内容不同才替换。
                        if u64::try_from(st.st_size).ok() == Some(content.len() as u64) {
                            let proc_path = format!("/proc/self/fd/{}", fd.as_raw_fd());
                            let rd_fd =
                                open(proc_path, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())
                                    .map_err(|err| {
                                        format!("打开文件 `{path}` 比较内容失败：{err}")
                                    })?;
                            let mut existing = Vec::with_capacity(content.len());
                            std::fs::File::from(rd_fd)
                                .take(content.len() as u64 + 1)
                                .read_to_end(&mut existing)
                                .map_err(|err| format!("读取文件 `{path}` 比较内容失败：{err}"))?;
                            if existing == content.as_bytes() {
                                return Ok(WriteFileResult {
                                    real_rel,
                                    changed: false,
                                });
                            }
                        }
                        drop(fd);

                        let existing_mode = Mode::from_raw_mode(st.st_mode & 0o7777);
                        let parent_owned = self.open_verified_parent(&dirs, path)?;
                        let parent_fd = parent_owned
                            .as_ref()
                            .map_or_else(|| self.inner.root_fd.as_fd(), AsFd::as_fd);
                        write_atomic_in_dir(
                            parent_fd,
                            comp.as_os_str(),
                            content.as_bytes(),
                            Some(existing_mode),
                            path,
                        )?;
                        return Ok(WriteFileResult {
                            real_rel,
                            changed: true,
                        });
                    }
                }
                Err(Errno::NOENT) => {
                    // 先校验所有待创建的缺失段，再实际创建上级目录。
                    let mut remaining = Vec::with_capacity(queue.len() + 1);
                    remaining.push(comp);
                    remaining.extend(queue);

                    let mut sim_parts = dirs.clone();
                    let mut has_parent_dir_segment = false;
                    let mut clean_remaining = Vec::with_capacity(remaining.len());
                    let mut trailing_dir = false;
                    for item in &remaining {
                        if item.as_os_str() == OsStr::new(".") {
                            trailing_dir = true;
                            continue;
                        }
                        trailing_dir = false;
                        if item.as_os_str() == OsStr::new("..") {
                            if sim_parts.pop().is_none() {
                                return Err(self.out_of_bounds_msg(path));
                            }
                            has_parent_dir_segment = true;
                            continue;
                        }
                        if item.as_os_str().as_bytes().contains(&0) {
                            return Err(format!("路径 `{path}` 包含非法空字节"));
                        }
                        sim_parts.push(item.clone());
                        clean_remaining.push(item.clone());
                    }
                    if has_parent_dir_segment {
                        return Err(format!("路径 `{path}` 在缺失目录后包含 `..`"));
                    }
                    if trailing_dir {
                        return Err(format!("路径 `{path}` 末尾要求目录，无法写入普通文件"));
                    }
                    let final_rel_path = parts_to_path(&sim_parts);
                    self.check_write_path_limits(&final_rel_path, path)?;
                    let real_rel = final_rel_path
                        .to_str()
                        .ok_or_else(|| format!("写入目标 `{path}` 解析后的路径不是有效 UTF-8"))?
                        .to_owned();

                    let (leaf, missing_parents) = clean_remaining
                        .split_last()
                        .expect("缺失路径至少包含一个叶文件名");

                    let mut cur_owned = self.open_verified_parent(&dirs, path)?;
                    for dir_comp in missing_parents {
                        let parent_fd = cur_owned
                            .as_ref()
                            .map_or_else(|| self.inner.root_fd.as_fd(), AsFd::as_fd);
                        match mkdirat(parent_fd, dir_comp.as_os_str(), Mode::from_raw_mode(0o755)) {
                            Ok(()) | Err(Errno::EXIST) => {}
                            Err(err) => {
                                return Err(format!("为路径 `{path}` 创建上级目录失败：{err}"));
                            }
                        }
                        let next_fd = openat2(
                            parent_fd,
                            dir_comp.as_os_str(),
                            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                            Mode::empty(),
                            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
                        )
                        .map_err(|err| format!("打开新建上级目录 `{path}` 失败：{err}"))?;
                        cur_owned = Some(next_fd);
                    }

                    let parent_fd = cur_owned
                        .as_ref()
                        .map_or_else(|| self.inner.root_fd.as_fd(), AsFd::as_fd);
                    write_atomic_in_dir(
                        parent_fd,
                        leaf.as_os_str(),
                        content.as_bytes(),
                        None,
                        path,
                    )?;

                    return Ok(WriteFileResult {
                        real_rel,
                        changed: true,
                    });
                }
                Err(Errno::NOTDIR) => return Err(format!("路径 `{path}` 的上级不是目录")),
                Err(Errno::NAMETOOLONG) => {
                    return Err(format!("写入路径 `{path}` 超出系统路径长度上限"));
                }
                Err(Errno::LOOP | Errno::XDEV) => return Err(self.out_of_bounds_msg(path)),
                Err(err) => return Err(format!("访问路径 `{path}` 失败：{err}")),
            }
        }

        Err(format!("目标 `{path}` 是目录，无法作为文件写入"))
    }

    /// 核对写入目标各分量不超过 `NAME_MAX`（255 字节），且宿主绝对路径不超过 `PATH_MAX - 1`（4095 字节）。
    ///
    /// 报错只写出调用者传入的 `raw_path`，不泄露宿主目录的绝对路径。
    fn check_write_path_limits(&self, real_rel: &Path, raw_path: &str) -> Result<(), String> {
        for comp in real_rel.components() {
            if let Component::Normal(name) = comp
                && name.as_bytes().len() > MAX_PATH_COMPONENT_BYTES
            {
                return Err(format!(
                    "写入路径 `{raw_path}` 包含超过 {MAX_PATH_COMPONENT_BYTES} 字节的分量"
                ));
            }
        }
        let abs_len = self
            .inner
            .root_path
            .join(real_rel)
            .as_os_str()
            .as_bytes()
            .len();
        if abs_len > MAX_ABS_PATH_BYTES {
            return Err(format!(
                "写入路径 `{raw_path}` 超出 {MAX_ABS_PATH_BYTES} 字节路径长度上限"
            ));
        }
        Ok(())
    }

    fn open_verified_parent(
        &self,
        dirs: &[OsString],
        raw_path: &str,
    ) -> Result<Option<OwnedFd>, String> {
        if dirs.is_empty() {
            return Ok(None);
        }
        let parent_rel = parts_to_path(dirs);
        let fd = openat2(
            self.inner.root_fd.as_fd(),
            &parent_rel,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
        )
        .map_err(|err| format!("打开路径 `{raw_path}` 的上级目录失败：{err}"))?;
        Ok(Some(fd))
    }

    fn resolve_target(&self, path: &str) -> Result<Option<FoundTarget>, String> {
        let (access_rel, require_dir) = self.lexical_rel(path)?;
        self.resolve_rel(&access_rel, require_dir, path)
    }

    fn resolve_rel(
        &self,
        access_rel: &Path,
        require_dir: bool,
        err_path: &str,
    ) -> Result<Option<FoundTarget>, String> {
        let queue = rel_to_queue(access_rel, require_dir);
        self.walk(err_path, queue)
    }

    fn walk(
        &self,
        raw_path: &str,
        mut queue: VecDeque<OsString>,
    ) -> Result<Option<FoundTarget>, String> {
        let mut dirs: Vec<OsString> = Vec::new();
        let mut symlinks = 0usize;

        while let Some(comp) = queue.pop_front() {
            if comp.as_os_str() == OsStr::new(".") {
                continue;
            }
            if comp.as_os_str() == OsStr::new("..") {
                if dirs.pop().is_none() {
                    return Err(self.out_of_bounds_msg(raw_path));
                }
                continue;
            }

            if comp.as_os_str().as_bytes().contains(&0) {
                return Err(format!("路径 `{raw_path}` 包含非法空字节"));
            }

            let mut loc = parts_to_path(&dirs);
            loc.push(&comp);

            let fd = match self.open_rel_component(&loc, OFlags::empty()) {
                Ok(fd) => fd,
                Err(Errno::NOENT) => return Ok(None),
                Err(Errno::NOTDIR) => return Err(format!("路径 `{raw_path}` 的上级不是目录")),
                Err(Errno::LOOP | Errno::XDEV) => return Err(self.out_of_bounds_msg(raw_path)),
                Err(err) => return Err(format!("访问路径 `{raw_path}` 失败：{err}")),
            };

            let st = fstat(&fd).map_err(|err| format!("读取路径 `{raw_path}` 属性失败：{err}"))?;
            let ft = FileType::from_raw_mode(st.st_mode);

            if ft == FileType::Symlink {
                symlinks += 1;
                if symlinks > MAX_SYMLINK_DEPTH {
                    return Err(format!("解析路径 `{raw_path}` 时符号链接层数过多"));
                }
                self.push_symlink_target(&fd, raw_path, &mut queue)?;
            } else if ft == FileType::Directory && !queue.is_empty() {
                dirs.push(comp);
            } else if !queue.is_empty() {
                if queue.iter().all(|c| c.as_os_str() == OsStr::new(".")) {
                    return Err(format!("路径 `{raw_path}` 不是目录"));
                }
                return Err(format!("路径 `{raw_path}` 的上级不是目录"));
            } else {
                return Ok(Some(FoundTarget {
                    fd: Some(fd),
                    real_rel: loc,
                    file_type: ft,
                }));
            }
        }

        let real_rel = parts_to_path(&dirs);
        if real_rel.as_os_str().is_empty() {
            return Ok(Some(FoundTarget {
                fd: None,
                real_rel,
                file_type: FileType::Directory,
            }));
        }

        let fd = match self.open_rel_component(&real_rel, OFlags::DIRECTORY) {
            Ok(fd) => fd,
            Err(Errno::NOENT) => return Ok(None),
            Err(Errno::NOTDIR) => return Err(format!("路径 `{raw_path}` 不是目录")),
            Err(Errno::LOOP | Errno::XDEV) => return Err(self.out_of_bounds_msg(raw_path)),
            Err(err) => return Err(format!("访问路径 `{raw_path}` 失败：{err}")),
        };
        let st = fstat(&fd).map_err(|err| format!("读取路径 `{raw_path}` 属性失败：{err}"))?;
        let ft = FileType::from_raw_mode(st.st_mode);
        Ok(Some(FoundTarget {
            fd: Some(fd),
            real_rel,
            file_type: ft,
        }))
    }

    fn push_symlink_target(
        &self,
        fd: &OwnedFd,
        raw_path: &str,
        queue: &mut VecDeque<OsString>,
    ) -> Result<(), String> {
        let target_cstr = readlinkat(fd, c"", Vec::new())
            .map_err(|err| format!("读取路径 `{raw_path}` 符号链接目标失败：{err}"))?;
        let target_bytes = target_cstr.as_bytes();
        if target_bytes.first() == Some(&b'/') {
            return Err(self.out_of_bounds_msg(raw_path));
        }
        let target_os = OsStr::from_bytes(target_bytes);
        let mut target_parts = Vec::new();
        for part in Path::new(target_os).components() {
            match part {
                Component::Prefix(_) | Component::RootDir => {
                    return Err(self.out_of_bounds_msg(raw_path));
                }
                Component::CurDir => {}
                Component::Normal(s) => target_parts.push(s.to_os_string()),
                Component::ParentDir => target_parts.push(OsString::from("..")),
            }
        }
        if target_bytes.ends_with(b"/") || target_bytes == b"." || target_bytes.ends_with(b"/.") {
            target_parts.push(OsString::from("."));
        }
        for part in target_parts.into_iter().rev() {
            queue.push_front(part);
        }
        Ok(())
    }

    fn open_rel_component(&self, rel: &Path, extra_flags: OFlags) -> rustix::io::Result<OwnedFd> {
        openat2(
            self.inner.root_fd.as_fd(),
            rel,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC | extra_flags,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
        )
    }

    fn lexical_rel(&self, path: &str) -> Result<(PathBuf, bool), String> {
        let mut rel = PathBuf::new();
        for comp in Path::new(path).components() {
            match comp {
                Component::Prefix(_) | Component::RootDir | Component::ParentDir => {
                    return Err(self.out_of_bounds_msg(path));
                }
                Component::CurDir => {}
                Component::Normal(part) => rel.push(part),
            }
        }
        let require_dir = path.ends_with('/') || path.ends_with("/.");
        Ok((rel, require_dir))
    }

    fn out_of_bounds_msg(&self, path: &str) -> String {
        format!("路径 `{path}` 越出目录 `{}` 范围", self.inner.name)
    }
}

/// 分块流式校验 UTF-8 并限制读取上限；仅在 `[0, limit)` 字节窗口内按字节序判定非 UTF-8
/// 与 NUL，触及 `limit` 后只探测是否存在后续字节，确保结果与分块边界及短读无关。
fn read_utf8_bounded(
    mut reader: impl std::io::Read,
    path: &str,
    limit: usize,
    nul_policy: NulPolicy,
) -> Result<String, ReadError> {
    const CHUNK_SIZE: usize = 8 * 1024;
    let mut text = String::new();
    let mut buf = [0u8; 4 + CHUNK_SIZE];
    let mut pending_len = 0usize;

    loop {
        let remaining = limit - (text.len() + pending_len);
        if remaining == 0 {
            if has_more_bytes(&mut reader, path)? {
                return Err(ReadError::Other(format!(
                    "文件 `{path}` 大小超过单次读取上限 {limit} 字节"
                )));
            }
            if pending_len > 0
                && let Err(err) = std::str::from_utf8(&buf[..pending_len])
            {
                return Err(ReadError::NonUtf8(format_utf8_error(path, text.len(), err)));
            }
            return Ok(text);
        }

        let max_read = remaining.min(buf.len() - pending_len);
        let n = match reader.read(&mut buf[pending_len..pending_len + max_read]) {
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(ReadError::Other(format!("读取文件 `{path}` 失败：{err}"))),
        };
        if n == 0 {
            if pending_len > 0
                && let Err(err) = std::str::from_utf8(&buf[..pending_len])
            {
                return Err(ReadError::NonUtf8(format_utf8_error(path, text.len(), err)));
            }
            return Ok(text);
        }

        let total = pending_len + n;
        let slice = &buf[..total];
        let utf8_res = std::str::from_utf8(slice);
        let valid_end = match &utf8_res {
            Ok(_) => total,
            Err(err) => err.valid_up_to(),
        };
        // 按文件字节序判定：只扫描非法 UTF-8 之前的有效前缀，确保 NUL 与非 UTF-8 的先后不受分块影响。
        if nul_policy == NulPolicy::Reject && slice[..valid_end].contains(&0) {
            return Err(ReadError::ContainsNul);
        }

        match utf8_res {
            Ok(valid) => {
                text.push_str(valid);
                pending_len = 0;
            }
            Err(err) => {
                if err.error_len().is_some() {
                    return Err(ReadError::NonUtf8(format_utf8_error(path, text.len(), err)));
                }
                let valid = std::str::from_utf8(&slice[..valid_end]).expect("已校验为有效 UTF-8");
                text.push_str(valid);
                buf.copy_within(valid_end..total, 0);
                pending_len = total - valid_end;
            }
        }
    }
}

fn has_more_bytes(reader: &mut impl std::io::Read, path: &str) -> Result<bool, ReadError> {
    let mut probe = [0u8; 1];
    loop {
        match reader.read(&mut probe) {
            Ok(0) => return Ok(false),
            Ok(_) => return Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(ReadError::Other(format!("读取文件 `{path}` 失败：{err}"))),
        }
    }
}

fn format_utf8_error(path: &str, base_offset: usize, err: std::str::Utf8Error) -> String {
    let index = base_offset + err.valid_up_to();
    match err.error_len() {
        Some(len) => format!(
            "文件 `{path}` 不是有效的 UTF-8 文本：invalid utf-8 sequence of {len} bytes from index {index}"
        ),
        None => format!(
            "文件 `{path}` 不是有效的 UTF-8 文本：incomplete utf-8 byte sequence from index {index}"
        ),
    }
}

fn write_atomic_in_dir(
    parent_fd: BorrowedFd<'_>,
    leaf: &OsStr,
    bytes: &[u8],
    preserve_mode: Option<Mode>,
    raw_path: &str,
) -> Result<(), String> {
    let pid = std::process::id();
    let (tmp_name, tmp_fd) = loop {
        let seq = WRITE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = format!(".lancet-w-{pid}-{seq}");
        if OsStr::new(&candidate) == leaf {
            continue;
        }
        let mode = preserve_mode.unwrap_or_else(|| Mode::from_raw_mode(0o644));
        match openat(
            parent_fd,
            &candidate,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            mode,
        ) {
            Ok(fd) => break (candidate, fd),
            Err(Errno::EXIST) => continue,
            Err(err) => return Err(format!("创建文件 `{raw_path}` 临时文件失败：{err}")),
        }
    };

    let write_res = (|| -> Result<(), String> {
        let mut file = std::fs::File::from(tmp_fd);
        file.write_all(bytes)
            .map_err(|err| format!("写入文件 `{raw_path}` 失败：{err}"))?;
        if let Some(mode) = preserve_mode {
            fchmod(&file, mode).map_err(|err| format!("恢复文件 `{raw_path}` 权限失败：{err}"))?;
        }
        drop(file);
        renameat(parent_fd, &tmp_name, parent_fd, leaf)
            .map_err(|err| format!("替换文件 `{raw_path}` 失败：{err}"))
    })();

    if write_res.is_err() {
        let _ = unlinkat(parent_fd, &tmp_name, AtFlags::empty());
    }
    write_res
}

fn join_rel(base: &Path, child: &OsStr) -> PathBuf {
    if base.as_os_str().is_empty() {
        PathBuf::from(child)
    } else if child.is_empty() {
        base.to_path_buf()
    } else {
        base.join(child)
    }
}

fn parts_to_path(parts: &[OsString]) -> PathBuf {
    let mut path = PathBuf::new();
    for part in parts {
        path.push(part);
    }
    path
}

fn rel_components(rel: &Path) -> Vec<&OsStr> {
    rel.components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s),
            _ => None,
        })
        .collect()
}

fn rel_to_queue(rel: &Path, require_dir: bool) -> VecDeque<OsString> {
    let mut queue: VecDeque<OsString> = rel_components(rel)
        .into_iter()
        .map(OsStr::to_os_string)
        .collect();
    if require_dir {
        queue.push_back(OsString::from("."));
    }
    queue
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_bytes(bytes: &[u8], limit: usize, nul_policy: NulPolicy) -> Result<String, ReadError> {
        let dir = tempfile::tempdir().expect("创建临时目录失败");
        let path = dir.path().join("sample");
        std::fs::write(&path, bytes).expect("写入测试文件失败");
        let file = std::fs::File::open(&path).expect("打开测试文件失败");
        read_utf8_bounded(file, "sample", limit, nul_policy)
    }

    #[test]
    fn read_utf8_bounded_handles_multibyte_chunk_boundaries() {
        // 构造跨越 8 KiB 分块边界的多字节 UTF-8 字符（每个汉字占 3 字节）。
        let mut expected = "a".repeat(8 * 1024 + 3);
        expected.push_str("中文跨块验证");
        expected.push_str(&"b".repeat(8 * 1024));
        expected.push_str("结尾汉字");
        let actual = read_bytes(expected.as_bytes(), expected.len(), NulPolicy::Allow)
            .expect("应成功读取跨块 UTF-8");
        assert_eq!(actual, expected);
    }

    #[test]
    fn read_utf8_bounded_classifies_non_utf8_and_nul_before_size_limit() {
        let mut oversized_binary = vec![b'x'; 128];
        oversized_binary[10] = 0xff;
        oversized_binary.extend_from_slice(&vec![b'y'; 16 * 1024]);
        assert!(matches!(
            read_bytes(&oversized_binary, 64, NulPolicy::Allow),
            Err(ReadError::NonUtf8(_))
        ));

        // 末尾出现截断的不完整多字节 UTF-8 序列也须判为 NonUtf8。
        let truncated = [b'a', b'b', 0xe4, 0xb8];
        assert!(matches!(
            read_bytes(&truncated, 64, NulPolicy::Allow),
            Err(ReadError::NonUtf8(_))
        ));

        // 合法 UTF-8 超过上限时返回 Other（而非 NonUtf8）。
        let oversized_text = "a".repeat(65);
        assert!(matches!(
            read_bytes(oversized_text.as_bytes(), 64, NulPolicy::Allow),
            Err(ReadError::Other(msg)) if msg.contains("超过单次读取上限")
        ));

        // NulPolicy::Reject 在超限前遇 NUL 即提前返回 ContainsNul；NulPolicy::Allow 保持原有行为。
        let oversized_zeros = vec![0u8; 16 * 1024];
        assert_eq!(
            read_bytes(&oversized_zeros, 64, NulPolicy::Reject),
            Err(ReadError::ContainsNul)
        );
        assert!(matches!(
            read_bytes(&oversized_zeros, 64, NulPolicy::Allow),
            Err(ReadError::Other(msg)) if msg.contains("超过单次读取上限")
        ));
        assert_eq!(
            read_bytes(b"hello\0world", 64, NulPolicy::Allow).as_deref(),
            Ok("hello\0world")
        );
        assert_eq!(
            read_bytes(b"hello\0world", 64, NulPolicy::Reject),
            Err(ReadError::ContainsNul)
        );
    }

    #[test]
    fn read_utf8_bounded_reports_absolute_byte_offset() {
        let mut after_first_chunk = vec![b'a'; 9000];
        after_first_chunk.push(0xff);

        let mut split_1byte_bad = vec![b'a'; 8 * 1024 + 3];
        split_1byte_bad.extend_from_slice(&[0xe4, 0xff]);

        let mut split_2byte_bad = vec![b'a'; 8 * 1024 + 2];
        split_2byte_bad.extend_from_slice(&[0xe4, 0xb8, b'A']);

        let mut truncated_after_first_chunk = vec![b'a'; 9000];
        truncated_after_first_chunk.extend_from_slice(&[0xe4, 0xb8]);

        let mut truncated_across_boundary = vec![b'a'; 8 * 1024 + 3];
        truncated_across_boundary.extend_from_slice(&[0xe4, 0xb8]);

        for (name, bytes) in [
            ("块后非法字节", after_first_chunk),
            ("跨块 1 字节前导后非法", split_1byte_bad),
            ("跨块 2 字节前导后非法", split_2byte_bad),
            ("块后末尾截断", truncated_after_first_chunk),
            ("跨块末尾截断", truncated_across_boundary),
        ] {
            let expected = format!(
                "文件 `sample` 不是有效的 UTF-8 文本：{}",
                String::from_utf8(bytes.clone()).unwrap_err()
            );
            let actual = read_bytes(&bytes, 32 * 1024, NulPolicy::Allow)
                .expect_err(&format!("用例 `{name}` 应返回 NonUtf8 错误"));
            assert_eq!(actual, ReadError::NonUtf8(expected), "用例 `{name}`");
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

    fn read_chunked(
        bytes: &[u8],
        limit: usize,
        nul_policy: NulPolicy,
        step: usize,
    ) -> Result<String, ReadError> {
        read_utf8_bounded(
            ChunkedReader { data: bytes, step },
            "sample",
            limit,
            nul_policy,
        )
    }

    #[test]
    fn read_utf8_bounded_is_independent_of_chunk_boundaries_past_limit() {
        // 复现与 128 MiB 相同的 `limit % 8196 == 32` 边界：仅替换第 8195 字节处的 3 字节合法 UTF-8
        //（`aaa` vs `中`），文件总长与超出 limit 之后的 NUL/0xff 位置完全不变，结果必须一致为超限。
        let limit = 8196 * 2 + 32;
        let marker_offset = 8196 * 3 - 1;
        for marker in [0u8, 0xffu8] {
            let mut with_ascii = vec![b'a'; marker_offset + 16];
            with_ascii[marker_offset] = marker;

            let mut with_cjk = with_ascii.clone();
            with_cjk[8195..8198].copy_from_slice("中".as_bytes());

            let res_ascii = read_bytes(&with_ascii, limit, NulPolicy::Reject);
            let res_cjk = read_bytes(&with_cjk, limit, NulPolicy::Reject);
            assert!(
                matches!(&res_ascii, Err(ReadError::Other(msg)) if msg.contains("超过单次读取上限")),
                "marker={marker:#x} 时 `aaa` 应报超限，实际：{res_ascii:?}"
            );
            assert_eq!(
                res_ascii, res_cjk,
                "marker={marker:#x} 时仅替换合法 3 字节前缀不应改变结果"
            );
        }

        // `[0, limit)` 窗口边界与短读步长无关：
        // - 标记位于 `limit - 1` 时在窗口内被分类；位于 `limit` 时按超限处理；
        // - 合法多字节字符跨越 `limit` 时按超限处理（不能误报 NonUtf8）；
        // - 恰好在 `L == limit` 末尾截断的多字节序列按 NonUtf8 处理；
        // - 同一窗口内 NUL 与非法 UTF-8 共存时按文件字节序先出现者生效。
        let small_limit = 16usize;
        let mut nul_at_end = vec![b'a'; small_limit + 4];
        nul_at_end[small_limit - 1] = 0;

        let mut nul_past_limit = vec![b'a'; small_limit + 4];
        nul_past_limit[small_limit] = 0;

        let mut bad_at_end = vec![b'a'; small_limit + 4];
        bad_at_end[small_limit - 1] = 0xff;

        let mut bad_past_limit = vec![b'a'; small_limit + 4];
        bad_past_limit[small_limit] = 0xff;

        let mut cjk_straddling_limit = vec![b'a'; small_limit - 1];
        cjk_straddling_limit.extend_from_slice("中".as_bytes());

        let mut truncated_at_exact_limit = vec![b'a'; small_limit - 2];
        truncated_at_exact_limit.extend_from_slice(&[0xe4, 0xb8]);

        let nul_before_bad = [b'a', 0x00, b'b', 0xff];
        let bad_before_nul = [b'a', 0xff, b'b', 0x00];

        for step in [1usize, 2, 3, 7, 4096, 8196] {
            assert_eq!(
                read_chunked(&nul_at_end, small_limit, NulPolicy::Reject, step),
                Err(ReadError::ContainsNul),
                "step={step}"
            );
            assert!(
                matches!(
                    read_chunked(&nul_past_limit, small_limit, NulPolicy::Reject, step),
                    Err(ReadError::Other(msg)) if msg.contains("超过单次读取上限")
                ),
                "step={step}"
            );
            assert!(
                matches!(
                    read_chunked(&bad_at_end, small_limit, NulPolicy::Reject, step),
                    Err(ReadError::NonUtf8(msg)) if msg.contains("index 15")
                ),
                "step={step}"
            );
            assert!(
                matches!(
                    read_chunked(&bad_past_limit, small_limit, NulPolicy::Reject, step),
                    Err(ReadError::Other(msg)) if msg.contains("超过单次读取上限")
                ),
                "step={step}"
            );
            assert!(
                matches!(
                    read_chunked(&cjk_straddling_limit, small_limit, NulPolicy::Reject, step),
                    Err(ReadError::Other(msg)) if msg.contains("超过单次读取上限")
                ),
                "step={step}"
            );
            assert!(
                matches!(
                    read_chunked(&truncated_at_exact_limit, small_limit, NulPolicy::Allow, step),
                    Err(ReadError::NonUtf8(msg)) if msg.contains("incomplete utf-8 byte sequence from index 14")
                ),
                "step={step}"
            );
            assert_eq!(
                read_chunked(&nul_before_bad, small_limit, NulPolicy::Reject, step),
                Err(ReadError::ContainsNul),
                "step={step}"
            );
            assert!(
                matches!(
                    read_chunked(&bad_before_nul, small_limit, NulPolicy::Reject, step),
                    Err(ReadError::NonUtf8(msg)) if msg.contains("index 1")
                ),
                "step={step}"
            );
        }

        // `limit == 0` 边界：空文件成功，非空文件报超限。
        assert_eq!(
            read_chunked(b"", 0, NulPolicy::Reject, 1).as_deref(),
            Ok("")
        );
        assert!(matches!(
            read_chunked(b"\0", 0, NulPolicy::Reject, 1),
            Err(ReadError::Other(msg)) if msg.contains("超过单次读取上限 0 字节")
        ));
    }
}
