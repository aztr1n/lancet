// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! API 工具分发层：κ 核对、组件实例化、数值转换、资源收窄、ε 记录与模板核对。

use crate::decl::{HandleKind, ToolDecl, wit_to_ident};
use anyhow::Context as _;
use lattice_cxp::{
    Change, EffectEntry, EffectKind, MAX_OUTPUT_LIMIT, ReceiptOutcome, Residue, ToolError,
};
use serde_json::Value;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use wasmtime::component::types::ComponentItem;
use wasmtime::component::{
    Component, ComponentExportIndex, HasSelf, InstancePre, Linker, Resource, ResourceAny,
    ResourceTable, Type, Val,
};
use wasmtime::{Engine, ResourceLimiter, Store, UpdateDeadline};

use crate::exec_env::{ExecRunOutcome, HostExecEnv};
use crate::read_dir::{
    HostDir, NulPolicy as HostNulPolicy, ReadError as HostReadError, SearchError, SearchOptions,
};

wasmtime::component::bindgen!({
    world: "tool-host",
    path: "wit/lancet-host",
    with: {
        "lancet:host/handles.read-dir": ReadDirResource,
        "lancet:host/handles.write-dir": WriteDirResource,
        "lancet:host/handles.exec-env": ExecEnvResource,
    },
    imports: {
        default: trappable,
    },
});

/// 单次 API 工具组件调用的线性内存上限（128 MiB）。
pub const TOOL_MEMORY_LIMIT_BYTES: usize = 128 * 1024 * 1024;

#[derive(Debug)]
enum Interrupt {
    MemoryLimit,
    Failure(ToolError),
    Cancelled,
    Deadline,
}

impl fmt::Display for Interrupt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failure(e) => f.write_str(&e.message),
            Self::MemoryLimit => write!(f, "组件超出线性内存上限"),
            Self::Cancelled => f.write_str("组件已被取消"),
            Self::Deadline => f.write_str("组件到达截止时间"),
        }
    }
}

impl std::error::Error for Interrupt {}

struct MemoryBudget {
    allocated_bytes: usize,
}

impl ResourceLimiter for MemoryBudget {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        let delta = desired.saturating_sub(current);
        let total = self.allocated_bytes.saturating_add(delta);
        if total > TOOL_MEMORY_LIMIT_BYTES {
            return Err(wasmtime::Error::new(Interrupt::MemoryLimit));
        }
        self.allocated_bytes = total;
        Ok(true)
    }

    fn table_growing(
        &mut self,
        _current: usize,
        _desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(true)
    }
}

fn check_epoch_interrupt(
    deadline: Instant,
    cancelled: &AtomicBool,
) -> wasmtime::Result<UpdateDeadline> {
    if cancelled.load(Ordering::Relaxed) {
        return Err(wasmtime::Error::new(Interrupt::Cancelled));
    }
    if Instant::now() >= deadline {
        return Err(wasmtime::Error::new(Interrupt::Deadline));
    }
    Ok(UpdateDeadline::Continue(1))
}

fn new_tool_engine() -> anyhow::Result<Engine> {
    let engine = Engine::new(&crate::engine::engine_config())
        .map_err(anyhow::Error::from)
        .context("创建工具引擎失败")?;
    let weak = engine.weak();
    std::thread::Builder::new()
        .name("tool-epoch".to_owned())
        .spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(10));
                let Some(engine) = weak.upgrade() else {
                    break;
                };
                engine.increment_epoch();
            }
        })
        .context("启动工具 epoch 计时线程失败")?;

    Ok(engine)
}

/// 分发层按配置顺序持有的统一授权槽位（依次为目录与执行环境）。
#[derive(Clone)]
pub enum HandleSlot {
    ReadDir(HostDir),
    WriteDir(HostDir),
    ExecEnv(HostExecEnv),
}

impl HandleSlot {
    pub fn name(&self) -> &str {
        match self {
            Self::ReadDir(dir) | Self::WriteDir(dir) => dir.name(),
            Self::ExecEnv(env) => env.name(),
        }
    }

    pub fn handle_kind(&self) -> HandleKind {
        match self {
            Self::ReadDir(_) => HandleKind::ReadDir,
            Self::WriteDir(_) => HandleKind::WriteDir,
            Self::ExecEnv(_) => HandleKind::ExecEnv,
        }
    }
}

/// 压入工具组件 `ResourceTable` 的 `read-dir` 资源；可写槽位落到 `borrow<read-dir>` 时仍收窄为只读资源。
pub struct ReadDirResource(HostDir);

/// 压入工具组件 `ResourceTable` 的 `write-dir` 资源，仅在形参为 `borrow<write-dir>` 时注入。
pub struct WriteDirResource(HostDir);

/// 压入工具组件 `ResourceTable` 的 `exec-env` 资源。
pub struct ExecEnvResource(HostExecEnv);

/// 待加载的工具组件声明与预编译产物。
pub struct ComponentArtifact<'a> {
    pub name: &'a str,
    pub decls: Vec<ToolDecl>,
    pub cwasm: &'a [u8],
}

pub struct Dispatcher {
    tools: Vec<Arc<PreparedTool>>,
    slots: Vec<HandleSlot>,
}

struct PreparedTool {
    decl: ToolDecl,
    pre: InstancePre<ToolStoreState>,
    func_index: ComponentExportIndex,
    param_types: Vec<Type>,
}

/// 受理时固定工具、授权与已按 WIT 位宽转换的数据。资源在执行线程的 Store 内注入。
pub struct PreparedCall {
    tool: Arc<PreparedTool>,
    slot: HandleSlot,
    args: Vec<Val>,
    allowed: Vec<(String, EffectKind)>,
    output_limit: u64,
}

struct ToolStoreState {
    memory: MemoryBudget,
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
    output_limit: u64,
    table: ResourceTable,
    call_effects: Vec<EffectEntry>,
}

impl ToolStoreState {
    fn record_write_effect(&mut self, handle: &str, target: String) {
        let entry = EffectEntry::new(
            handle,
            EffectKind::Write,
            vec![Change {
                target,
                action: "write".to_owned(),
                diff: None,
                diff_truncated: false,
                residue: Residue::NotRetained,
            }],
        )
        .expect("Write 变更使用 NotRetained 始终合法");
        self.call_effects.push(entry);
    }

    fn record_exec_effect(&mut self, handle: &str) {
        let entry = EffectEntry::new(handle, EffectKind::Exec, Vec::new())
            .expect("无变更项的 Exec 条目始终合法");
        self.call_effects.push(entry);
    }

    fn map_exec_outcome(
        &mut self,
        env_name: &str,
        any_started: bool,
        outcome: ExecRunOutcome,
    ) -> wasmtime::Result<Result<lancet::host::handles::ProcOutput, String>> {
        if any_started {
            self.record_exec_effect(env_name);
        }
        match outcome {
            ExecRunOutcome::Finished(out) => Ok(Ok(lancet::host::handles::ProcOutput {
                code: out.code,
                stdout: out.stdout,
                stderr: out.stderr,
            })),
            ExecRunOutcome::ToolError(msg) => Ok(Err(msg)),
            ExecRunOutcome::OutputLimitExceeded(message) => Err(wasmtime::Error::new(
                Interrupt::Failure(ToolError::new("OutputLimitExceeded", message)),
            )),
            ExecRunOutcome::Cancelled => Err(wasmtime::Error::new(Interrupt::Cancelled)),
            ExecRunOutcome::Deadline => Err(wasmtime::Error::new(Interrupt::Deadline)),
            ExecRunOutcome::InternalError(message) => Err(wasmtime::Error::new(
                Interrupt::Failure(ToolError::new("InternalError", message)),
            )),
        }
    }
}

impl lancet::host::handles::Host for ToolStoreState {}

fn map_nul_policy(policy: lancet::host::handles::NulPolicy) -> HostNulPolicy {
    match policy {
        lancet::host::handles::NulPolicy::Allow => HostNulPolicy::Allow,
        lancet::host::handles::NulPolicy::Reject => HostNulPolicy::Reject,
    }
}

fn map_read_error(err: HostReadError) -> lancet::host::handles::ReadError {
    match err {
        HostReadError::NonUtf8(msg) => lancet::host::handles::ReadError::NonUtf8(msg),
        HostReadError::ContainsNul => lancet::host::handles::ReadError::ContainsNul,
        HostReadError::Other(msg) => lancet::host::handles::ReadError::Other(msg),
    }
}

impl lancet::host::handles::HostReadDir for ToolStoreState {
    fn read(
        &mut self,
        self_: Resource<ReadDirResource>,
        path: String,
        nul_policy: lancet::host::handles::NulPolicy,
    ) -> wasmtime::Result<Result<Option<String>, lancet::host::handles::ReadError>> {
        let dir = self.table.get(&self_).map_err(wasmtime::Error::from)?;
        Ok(dir
            .0
            .read(&path, map_nul_policy(nul_policy))
            .map_err(map_read_error))
    }

    fn entries(
        &mut self,
        self_: Resource<ReadDirResource>,
        path: String,
    ) -> wasmtime::Result<Result<Option<Vec<lancet::host::handles::Entry>>, String>> {
        let dir = self.table.get(&self_).map_err(wasmtime::Error::from)?;
        let raw = dir.0.entries(&path);
        Ok(raw.map(|opt| {
            opt.map(|entries| {
                entries
                    .into_iter()
                    .map(|entry| lancet::host::handles::Entry {
                        name: entry.name,
                        is_dir: entry.is_dir,
                        is_link: entry.is_link,
                    })
                    .collect()
            })
        }))
    }

    fn search(
        &mut self,
        self_: Resource<ReadDirResource>,
        pattern: String,
        glob: Option<String>,
        skip_git: bool,
    ) -> wasmtime::Result<Result<Vec<lancet::host::handles::SearchHit>, String>> {
        let dir = self
            .table
            .get(&self_)
            .map_err(wasmtime::Error::from)?
            .0
            .clone();
        match dir.search(SearchOptions {
            pattern: &pattern,
            glob: glob.as_deref(),
            skip_git,
            output_limit: self.output_limit,
            deadline: self.deadline,
            cancelled: &self.cancelled,
        }) {
            Ok(hits) => Ok(Ok(hits
                .into_iter()
                .map(|hit| lancet::host::handles::SearchHit {
                    path: hit.path,
                    line_no: hit.line_no,
                    text: hit.text,
                })
                .collect())),
            Err(SearchError::ToolError(msg)) => Ok(Err(msg)),
            Err(SearchError::OutputLimitExceeded { bytes, limit }) => {
                Err(wasmtime::Error::new(Interrupt::Failure(ToolError::new(
                    "OutputLimitExceeded",
                    format!(
                        "返回值 {bytes} 字节超过 output_limit 上限 {limit} 字节，请改用 proc.pipe 过滤后再返回"
                    ),
                ))))
            }
            Err(SearchError::Cancelled) => Err(wasmtime::Error::new(Interrupt::Cancelled)),
            Err(SearchError::Deadline) => Err(wasmtime::Error::new(Interrupt::Deadline)),
        }
    }

    fn drop(&mut self, rep: Resource<ReadDirResource>) -> wasmtime::Result<()> {
        self.table.delete(rep).map_err(wasmtime::Error::from)?;
        Ok(())
    }
}

impl lancet::host::handles::HostWriteDir for ToolStoreState {
    fn read(
        &mut self,
        self_: Resource<WriteDirResource>,
        path: String,
    ) -> wasmtime::Result<Result<Option<String>, String>> {
        let dir = self.table.get(&self_).map_err(wasmtime::Error::from)?;
        Ok(dir
            .0
            .read(&path, HostNulPolicy::Allow)
            .map_err(HostReadError::into_message))
    }

    fn write(
        &mut self,
        self_: Resource<WriteDirResource>,
        path: String,
        content: String,
    ) -> wasmtime::Result<Result<(), String>> {
        let dir = self
            .table
            .get(&self_)
            .map_err(wasmtime::Error::from)?
            .0
            .clone();
        match dir.write_file(&path, &content) {
            Ok(res) => {
                if res.changed {
                    self.record_write_effect(dir.name(), res.real_rel);
                }
                Ok(Ok(()))
            }
            Err(msg) => Ok(Err(msg)),
        }
    }

    fn drop(&mut self, rep: Resource<WriteDirResource>) -> wasmtime::Result<()> {
        self.table.delete(rep).map_err(wasmtime::Error::from)?;
        Ok(())
    }
}

impl lancet::host::handles::HostExecEnv for ToolStoreState {
    fn run(
        &mut self,
        self_: Resource<ExecEnvResource>,
        argv: Vec<String>,
        cwd: Option<String>,
    ) -> wasmtime::Result<Result<lancet::host::handles::ProcOutput, String>> {
        let env = self
            .table
            .get(&self_)
            .map_err(wasmtime::Error::from)?
            .0
            .clone();
        let (any_started, outcome) = env.run(&argv, cwd.as_deref(), self.deadline, &self.cancelled);
        self.map_exec_outcome(env.name(), any_started, outcome)
    }

    fn pipe(
        &mut self,
        self_: Resource<ExecEnvResource>,
        stages: Vec<Vec<String>>,
        cwd: Option<String>,
    ) -> wasmtime::Result<Result<lancet::host::handles::ProcOutput, String>> {
        let env = self
            .table
            .get(&self_)
            .map_err(wasmtime::Error::from)?
            .0
            .clone();
        let (any_started, outcome) =
            env.pipe(&stages, cwd.as_deref(), self.deadline, &self.cancelled);
        self.map_exec_outcome(env.name(), any_started, outcome)
    }

    fn drop(&mut self, rep: Resource<ExecEnvResource>) -> wasmtime::Result<()> {
        self.table.delete(rep).map_err(wasmtime::Error::from)?;
        Ok(())
    }
}

impl lancet::host::handles::HostEgress for ToolStoreState {
    fn drop(&mut self, rep: Resource<lancet::host::handles::Egress>) -> wasmtime::Result<()> {
        self.table.delete(rep).map_err(wasmtime::Error::from)?;
        Ok(())
    }
}

fn check_mount_grants(slots: &[HandleSlot]) -> anyhow::Result<()> {
    for slot in slots {
        let HandleSlot::ExecEnv(env) = slot else {
            continue;
        };
        for mount in env.mounts() {
            let required = if mount.writable {
                HandleKind::WriteDir
            } else {
                HandleKind::ReadDir
            };
            if !slots
                .get(mount.slot as usize)
                .is_some_and(|s| s.name() == mount.dir.name() && required.accepts(s.handle_kind()))
            {
                anyhow::bail!(
                    "执行环境 {} 挂载的工作目录 {} 在槽位 {} 未授予 {required:?} 权限",
                    env.name(),
                    mount.dir.name(),
                    mount.slot
                );
            }
        }
    }
    Ok(())
}

impl Dispatcher {
    /// # Safety
    /// 组件必须由同一构建使用相同的引擎配置预编译。
    pub unsafe fn new(
        components: Vec<ComponentArtifact<'_>>,
        slots: Vec<HandleSlot>,
    ) -> anyhow::Result<Self> {
        check_mount_grants(&slots)?;
        let engine = new_tool_engine()?;
        let mut linker = Linker::<ToolStoreState>::new(&engine);
        ToolHost::add_to_linker::<_, HasSelf<ToolStoreState>>(&mut linker, |state| state)
            .map_err(anyhow::Error::from)
            .context("注册宿主接口 lancet:host 失败")?;

        let mut tools = Vec::new();
        for artifact in components {
            // SAFETY: 预编译产物均在同一构建由与 `engine` 一致的 `engine_config()` 生成。
            let component = unsafe { Component::deserialize(&engine, artifact.cwasm) }
                .map_err(anyhow::Error::from)
                .with_context(|| format!("反序列化预编译工具组件 `{}` 失败", artifact.name))?;
            let instance_pre = linker
                .instantiate_pre(&component)
                .map_err(anyhow::Error::from)
                .with_context(|| format!("预链接工具组件 `{}` 失败", artifact.name))?;

            for decl in artifact.decls {
                let iface_index = component
                    .get_export_index(None, &decl.wit_interface)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "工具组件 `{}` 缺少导出接口 `{}`",
                            artifact.name,
                            decl.wit_interface
                        )
                    })?;
                let Some((ComponentItem::ComponentFunc(func), func_index)) =
                    component.get_export(Some(&iface_index), &decl.wit_function)
                else {
                    anyhow::bail!("组件 {} 缺少函数 {}", artifact.name, decl.wit_function)
                };
                let param_types = func
                    .params()
                    .enumerate()
                    .filter_map(|(i, (_, ty))| (i != decl.handle_param_index).then_some(ty))
                    .collect();
                tools.push(Arc::new(PreparedTool {
                    decl,
                    pre: instance_pre.clone(),
                    func_index,
                    param_types,
                }));
            }
        }
        Ok(Self { tools, slots })
    }

    pub fn prepare_call(
        &self,
        handle: &str,
        method: &str,
        arguments: &Value,
        output_limit: u64,
    ) -> Result<PreparedCall, String> {
        if output_limit > MAX_OUTPUT_LIMIT {
            return Err(format!(
                "output_limit {output_limit} 超过上限 {MAX_OUTPUT_LIMIT}"
            ));
        }
        let slot = self
            .slots
            .iter()
            .find(|s| s.name() == handle)
            .ok_or_else(|| format!("未授予句柄 {handle}"))?;
        let tool = self
            .tools
            .iter()
            .find(|t| t.decl.method == method && t.decl.handle_kind.accepts(slot.handle_kind()))
            .ok_or_else(|| format!("句柄 {handle} 不支持方法 {method}"))?;
        let obj = arguments.as_object().ok_or("arguments 必须是 JSON 对象")?;
        let decl = &tool.decl;
        if obj.len() != decl.params.len() {
            return Err(format!("方法 {method} 需要 {} 个参数", decl.params.len()));
        }
        let mut args = Vec::with_capacity(obj.len() + 1);
        for (param, ty) in decl.params.iter().zip(&tool.param_types) {
            let value = obj
                .get(&param.name)
                .ok_or_else(|| format!("缺少参数 {}", param.name))?;
            args.push(json_to_val(&param.name, ty, value)?);
        }
        Ok(PreparedCall {
            tool: Arc::clone(tool),
            slot: slot.clone(),
            args,
            allowed: allowed_effects(decl.handle_kind, slot),
            output_limit,
        })
    }
}

fn allowed_effects(kind: HandleKind, slot: &HandleSlot) -> Vec<(String, EffectKind)> {
    let mut allowed: Vec<_> = kind
        .declared_effects()
        .into_iter()
        .map(|effect| (slot.name().to_owned(), effect))
        .collect();
    if let HandleSlot::ExecEnv(env) = slot {
        for m in env.mounts().iter().filter(|m| m.writable) {
            allowed.push((m.dir.name().to_owned(), EffectKind::Write));
        }
    }
    allowed
}

impl PreparedCall {
    pub fn writes_possible(&self) -> bool {
        !self.allowed.is_empty()
    }

    pub fn execute(
        mut self,
        deadline: Instant,
        cancelled: Arc<AtomicBool>,
    ) -> (ReceiptOutcome, Vec<EffectEntry>) {
        let mut store = new_tool_store(
            self.tool.pre.engine(),
            deadline,
            cancelled,
            self.output_limit,
        );
        let result = self.invoke(&mut store);
        let effects = store.into_data().call_effects;
        let outcome = if let Some(entry) = effects.iter().find(|e| {
            !self
                .allowed
                .iter()
                .any(|(name, kind)| name == e.handle() && *kind == e.kind())
        }) {
            failed(ToolError::new(
                "InternalError",
                format!(
                    "句柄 {} 的 {:?} effect 越出模板",
                    entry.handle(),
                    entry.kind()
                ),
            ))
        } else {
            match result {
                Ok(content) => {
                    let mut bytes = JsonSize(0);
                    serde_json::to_writer(&mut bytes, &content).expect("返回值可编码为 JSON");
                    let bytes = bytes.0;
                    if bytes > self.output_limit {
                        failed(ToolError::new(
                            "OutputLimitExceeded",
                            format!(
                                "返回值 {bytes} 字节超过 output_limit 上限 {} 字节，请改用 proc.pipe 过滤后再返回",
                                self.output_limit
                            ),
                        ))
                    } else {
                        ReceiptOutcome::Succeeded { content }
                    }
                }
                Err(err) => match err.downcast_ref::<Interrupt>() {
                    Some(Interrupt::Deadline) => ReceiptOutcome::Deadline,
                    Some(Interrupt::Cancelled) => ReceiptOutcome::Cancelled,
                    Some(Interrupt::Failure(error)) => failed(error.clone()),
                    Some(Interrupt::MemoryLimit) => failed(ToolError::new(
                        "ToolError",
                        format!("组件超出线性内存上限 {TOOL_MEMORY_LIMIT_BYTES} 字节"),
                    )),
                    None => failed(ToolError::new(
                        "ToolError",
                        format!("工具陷入：{}", err.root_cause()),
                    )),
                },
            }
        };
        (outcome, effects)
    }

    fn invoke(&mut self, store: &mut Store<ToolStoreState>) -> wasmtime::Result<Value> {
        let instance = self.tool.pre.instantiate(&mut *store)?;
        let func = instance
            .get_func(&mut *store, self.tool.func_index)
            .expect("导出索引来自同一组件");
        let decl = &self.tool.decl;
        let resource = match (decl.handle_kind, &self.slot) {
            (HandleKind::ReadDir, HandleSlot::ReadDir(d) | HandleSlot::WriteDir(d)) => {
                inject(store, ReadDirResource(d.clone()))?
            }
            (HandleKind::WriteDir, HandleSlot::WriteDir(d)) => {
                inject(store, WriteDirResource(d.clone()))?
            }
            (HandleKind::ExecEnv, HandleSlot::ExecEnv(e)) => {
                inject(store, ExecEnvResource(e.clone()))?
            }
            _ => unreachable!("已核对句柄授权"),
        };
        self.args
            .insert(decl.handle_param_index, Val::Resource(resource));
        let mut results = vec![Val::Bool(false); func.ty(&*store).results().len()];
        func.call(store, &self.args, &mut results)?;
        let value = match results.first() {
            None | Some(Val::Result(Ok(None))) => return Ok(Value::Null),
            Some(Val::Result(Ok(Some(val)))) => val.as_ref(),
            Some(Val::Result(Err(Some(err)))) => {
                let Val::String(msg) = err.as_ref() else {
                    unreachable!("错误类型已校验")
                };
                return Err(wasmtime::Error::new(Interrupt::Failure(ToolError::new(
                    "ToolError",
                    msg,
                ))));
            }
            Some(val) => val,
        };
        val_to_json(value).map_err(wasmtime::Error::msg)
    }
}

fn inject<T: Send + Sync + 'static>(
    store: &mut Store<ToolStoreState>,
    value: T,
) -> wasmtime::Result<ResourceAny> {
    let resource = store.data_mut().table.push(value)?;
    ResourceAny::try_from_resource(resource, store)
}

// 超窗值可能包含大量需要转义的字符，计长时不分配整份 JSON。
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

fn failed(mut error: ToolError) -> ReceiptOutcome {
    error
        .message
        .truncate(error.message.floor_char_boundary(16_384));
    ReceiptOutcome::Failed { error }
}

fn new_tool_store(
    engine: &Engine,
    deadline: Instant,
    cancelled: Arc<AtomicBool>,
    output_limit: u64,
) -> Store<ToolStoreState> {
    let mut store = Store::new(
        engine,
        ToolStoreState {
            memory: MemoryBudget { allocated_bytes: 0 },
            deadline,
            cancelled,
            output_limit,
            table: ResourceTable::new(),
            call_effects: Vec::new(),
        },
    );
    store.limiter(|state| &mut state.memory);
    store.set_epoch_deadline(0);
    store.epoch_deadline_callback(|cx| {
        let state = cx.data();
        check_epoch_interrupt(state.deadline, &state.cancelled)
    });
    store
}

fn json_to_val(param_name: &str, ty: &Type, value: &Value) -> Result<Val, String> {
    match ty {
        Type::Bool => value
            .as_bool()
            .map(Val::Bool)
            .ok_or_else(|| format!("参数 `{param_name}` 需要 bool")),
        Type::String => value
            .as_str()
            .map(|s| Val::String(s.to_owned()))
            .ok_or_else(|| format!("参数 `{param_name}` 需要 string")),
        Type::S8 => parse_signed(param_name, value, i8::MIN as i64, i8::MAX as i64)
            .map(|v| Val::S8(v as i8)),
        Type::S16 => parse_signed(param_name, value, i16::MIN as i64, i16::MAX as i64)
            .map(|v| Val::S16(v as i16)),
        Type::S32 => parse_signed(param_name, value, i32::MIN as i64, i32::MAX as i64)
            .map(|v| Val::S32(v as i32)),
        Type::S64 => parse_signed(param_name, value, i64::MIN, i64::MAX).map(Val::S64),
        Type::U8 => parse_unsigned(param_name, value, u8::MAX as u64).map(|v| Val::U8(v as u8)),
        Type::U16 => parse_unsigned(param_name, value, u16::MAX as u64).map(|v| Val::U16(v as u16)),
        Type::U32 => parse_unsigned(param_name, value, u32::MAX as u64).map(|v| Val::U32(v as u32)),
        Type::U64 => parse_unsigned(param_name, value, u64::MAX).map(Val::U64),
        Type::Float32 => {
            let v64 = value
                .as_f64()
                .filter(|v| v.is_finite())
                .ok_or_else(|| format!("参数 `{param_name}` 需要有限浮点数"))?;
            if v64.abs() > f64::from(f32::MAX) {
                return Err(format!("参数 `{param_name}` 的值 {v64} 超出 float32 范围"));
            }
            Ok(Val::Float32(v64 as f32))
        }
        Type::Float64 => value
            .as_f64()
            .filter(|v| v.is_finite())
            .map(Val::Float64)
            .ok_or_else(|| format!("参数 `{param_name}` 需要有限 float64")),
        Type::Option(opt_ty) => match value {
            Value::Null => Ok(Val::Option(None)),
            other => Ok(Val::Option(Some(Box::new(json_to_val(
                param_name,
                &opt_ty.ty(),
                other,
            )?)))),
        },
        Type::List(list_ty) => {
            let items = value
                .as_array()
                .ok_or_else(|| format!("参数 `{param_name}` 需要数组"))?;
            let elem_ty = list_ty.ty();
            let converted = items
                .iter()
                .map(|item| json_to_val(param_name, &elem_ty, item))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Val::List(converted))
        }
        Type::Record(record) => {
            let obj = value
                .as_object()
                .filter(|o| o.len() == record.fields().len())
                .ok_or_else(|| format!("参数 {param_name} 的记录字段不符"))?;
            let mut fields = Vec::with_capacity(obj.len());
            for field in record.fields() {
                let key = wit_to_ident(field.name);
                let item = obj
                    .get(&key)
                    .ok_or_else(|| format!("参数 {param_name} 缺少字段 {key}"))?;
                fields.push((field.name.to_owned(), json_to_val(&key, &field.ty, item)?));
            }
            Ok(Val::Record(fields))
        }
        _ => unreachable!("声明加载已校验参数 `{param_name}` 为支持的 WIT 数据类型"),
    }
}

fn parse_signed(param_name: &str, value: &Value, min: i64, max: i64) -> Result<i64, String> {
    value
        .as_i64()
        .filter(|n| (min..=max).contains(n))
        .ok_or_else(|| format!("参数 `{param_name}` 需要 [{min}, {max}] 范围内的整数"))
}

fn parse_unsigned(param_name: &str, value: &Value, max: u64) -> Result<u64, String> {
    value
        .as_u64()
        .filter(|&n| n <= max)
        .ok_or_else(|| format!("参数 `{param_name}` 需要 [0, {max}] 范围内的整数"))
}

fn val_to_json(val: &Val) -> Result<Value, String> {
    match val {
        Val::Bool(b) => Ok(Value::Bool(*b)),
        Val::S8(n) => Ok(Value::from(*n)),
        Val::U8(n) => Ok(Value::from(*n)),
        Val::S16(n) => Ok(Value::from(*n)),
        Val::U16(n) => Ok(Value::from(*n)),
        Val::S32(n) => Ok(Value::from(*n)),
        Val::U32(n) => Ok(Value::from(*n)),
        Val::S64(n) => Ok(Value::from(*n)),
        Val::U64(n) => Ok(Value::from(*n)),
        Val::Float32(f) => serde_json::Number::from_f64(f64::from(*f))
            .map(Value::Number)
            .ok_or_else(|| format!("float32 返回值 {f} 无法表示为有限 JSON 数字")),
        Val::Float64(f) => serde_json::Number::from_f64(*f)
            .map(Value::Number)
            .ok_or_else(|| format!("float64 返回值 {f} 无法表示为有限 JSON 数字")),
        Val::String(s) => Ok(Value::String(s.clone())),
        Val::Option(None) => Ok(Value::Null),
        Val::Option(Some(inner)) => val_to_json(inner),
        Val::List(items) => items
            .iter()
            .map(val_to_json)
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        Val::Record(fields) => {
            let mut map = serde_json::Map::with_capacity(fields.len());
            for (name, field_val) in fields {
                map.insert(wit_to_ident(name), val_to_json(field_val)?);
            }
            Ok(Value::Object(map))
        }
        other => unreachable!("声明加载已校验 WIT 返回值为支持的数据类型：{other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec_env::EnvMount;
    use serde_json::json;

    #[test]
    fn mount_grants_and_allowed_effects() {
        let root = tempfile::tempdir().unwrap();
        let dir = HostDir::open("work", root.path()).unwrap();
        let env = HostExecEnv::for_unit_test(
            "dev",
            vec![EnvMount {
                slot: 0,
                dir: dir.clone(),
                writable: true,
            }],
        );
        // SAFETY: 测试使用本次构建的内嵌组件。
        let build = |slot| unsafe {
            Dispatcher::new(
                crate::tools::embedded_artifacts(),
                vec![slot, HandleSlot::ExecEnv(env.clone())],
            )
        };
        let err = build(HandleSlot::ReadDir(dir.clone()))
            .err()
            .expect("只读槽位不能授权可写挂载");
        assert!(err.to_string().contains("work"), "{err}");
        let dispatcher = build(HandleSlot::WriteDir(dir)).unwrap();
        let args = json!({"argv":["true"],"cwd":null,"check":null});
        let call = dispatcher.prepare_call("dev", "run", &args, 100).unwrap();
        assert_eq!(
            call.allowed,
            vec![
                ("dev".into(), EffectKind::Exec),
                ("work".into(), EffectKind::Write)
            ]
        );
    }

    #[test]
    fn unexpected_effect_is_retained() {
        let root = tempfile::tempdir().unwrap();
        let dir = HostDir::open("work", root.path()).unwrap();
        // SAFETY: 测试使用本次构建的内嵌组件。
        let dispatcher = unsafe {
            Dispatcher::new(
                crate::tools::embedded_artifacts(),
                vec![HandleSlot::WriteDir(dir)],
            )
        }
        .unwrap();
        let mut call = dispatcher
            .prepare_call("work", "write", &json!({"path":"a","content":"x"}), 100)
            .unwrap();
        call.allowed.clear();
        let (out, effects) = call.execute(Instant::now() + Duration::from_secs(5), Arc::default());
        assert!(matches!(out,ReceiptOutcome::Failed{error} if error.code=="InternalError"));
        assert_eq!(effects[0].kind(), EffectKind::Write);
    }
}
