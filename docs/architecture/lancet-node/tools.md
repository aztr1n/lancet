---
status: active
---

# API 工具与工具基座

工具基座将每个 [API 工具](../../reference/glossary.md#术语)映射为一个 CXP 操作。宿主通过 [`lancet:host`](../../../crates/lancet-node/wit/lancet-host/host.wit) 提供资源，调用方按[目录声明](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/protocol.md#目录与形状校验)组织参数。

## 工具声明

每个导出函数恰有一个顶层 `borrow` 句柄参数。其类型决定可调用的句柄、所需授权 κ 和允许的效果 ε。下表的 `d`、`e`、`n` 分别代表目录、执行环境和网络出口。

| 句柄参数 | 声明的种类 | κ | 允许的效果 |
| --- | --- | --- | --- |
| `borrow<read-dir>` | `ReadDir` 与 `WriteDir` | `d` 可读 | 空 |
| `borrow<write-dir>` | `WriteDir` | `d` 可读写 | `Write(d)` |
| `borrow<exec-env>` | `ExecEnv` | 已授予 `e`，每个挂载的槽位、目录名和读写模式均满足要求 | `Exec(e)` 和每个可写挂载的 `Write(d)` |
| `borrow<egress>` | `Egress` | 已授予 `n` | `Emit(n)` |

分发器在构造时核对每个执行环境的挂载槽位、目录名和读写权限，任一不符则启动失败。构造后槽位与挂载关系固定。操作声明只列直接效果种类，受理时按已核对的可写挂载展开允许的效果。网络出口资源注入由 [#9](https://github.com/Skyline10124/lancet/issues/9) 实现。

## 声明加载

1. 节点构建时用 `wit-component` 封装工具模块，附加包含带注释 WIT 包的顶层 `lancet:wit` 自定义段。组件只能导入与当前 `lancet:host` 兼容的接口。
2. 包中恰有一个 world。逐一比较组件和文档导出的接口，忽略注释后签名须一致，并按 world 核对导入类型。函数、记录与字段保留非空原始说明，导入的宿主记录说明取自宿主 WIT。
3. 句柄参数保留位置供运行时注入。其余参数依次写入 `params`。方法、参数、字段名中的连字符改为下划线，记录名按连字符分段并将各段首字母大写。布尔、字符串、整数、浮点、列表、可选值和记录映射为 [CXP 类型](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/protocol.md#目录与形状校验)。各位宽整数统一声明为 `Int`，浮点统一声明为 `Float`。可选形参须连续位于末尾，`option` 不能直接嵌套 `option`。返回值可以为空、直接值或以字符串为错误类型的 `result`。
4. 按上表的目标种类检查方法唯一性，包括 `WriteDir` 上的只读操作。跨组件同名记录的字段、类型与说明必须完全一致，目录按首次出现顺序收录。任一核对失败即终止构建并报告原因。
5. 构建脚本与运行时共用引擎配置，工具声明与预编译组件成对嵌入节点。启动时反序列化、预链接，并从组件保留 WIT 参数位宽。

## 分发

节点按 [CXP 受理规则](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/protocol.md#受理与结局)查重并比较目录摘要，然后核对 `output_limit`、句柄是否已授权以及该句柄是否支持请求的方法。`arguments` 必须是键集合恰好等于形参名集合的对象，缺省的可选值也要传 `null`。节点在登记 `Pending` 前将参数一次转换为 WIT 值，核对整数范围、浮点有限性与 `f32` 范围。执行线程直接使用已准备的实参。

成功值按 [CXP 值编码](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/protocol.md#值的-json-编码)返回。`Unit` 和 `Result { ok: null }` 成功时返回 `null`。记录保留所有字段，包括值为 `null` 的字段。紧凑 UTF-8 JSON 的长度等于 `output_limit` 时允许返回，超过时提示用 `proc.pipe` 先过滤。

每次调用独立记录实际效果。宿主写入内容变化时记 `Write`，目标为真实根相对路径，`action` 为 `write`，`residue` 为 `NotRetained`，不保存差异。垫片确认首段启动后记一条变更列表为空的 `Exec`，原生进程的文件写入不逐项记录。结算时按受理时的效果集合逐条核对，失败或中断仍保留已经发生的效果。

### 失败与中断

`ToolError.message` 在 UTF-8 字符边界截断至多 16,384 字节。

| `ToolError.code` | 适用情形 |
| --- | --- |
| `ToolError` | 工具返回的业务错误，包括路径、编码、正则、匹配、进程启动失败、启用检查时非零退出、沙箱 8 GiB OOM，以及组件超出 128 MiB 线性内存或陷入 |
| `OutputLimitExceeded` | 成功值超过本次 `output_limit`，或进程双流合计超过 `MAX_OUTPUT_LIMIT` 捕获上限 |
| `InternalError` | 宿主挂载、垫片或叶组回收故障，回执效果越出模板，或[重启恢复](config.md#节点状态目录)时遗留调用的 `writes_possible` 为假 |
| `SeamBlocked` | 协议为 `Deny` 边拦截保留。当前[边策略](config.md#环境简述与-seam-边集)均为 `Allow` |

## 组件运行时

每次调用新建 Wasmtime `Store` 与工具实例，只注入本次的借用资源。可写目录传给只读工具时收窄为只读视图。每个实例的线性内存合计上限为 128 MiB，含初始分配。引擎计时线程每 10 毫秒推进 epoch，实例在检查点核对本次截止时间和取消标志。超时结算为 `Deadline`，取消或断连结算为 `Cancelled`。引擎释放后计时线程退出。

## API 工具

以下示例采用[脚本进程的调用语法](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/act.md#参数与值的转换)。`read` 和 `list` 默认在目标缺失时报错，`missing_ok = True` 时返回 `None`。`edit` 默认要求恰好匹配一次，`all = True` 时要求至少一次并替换全部。

只读工具的调用示例与行为，`d` 为 `ReadDir`（`WriteDir` 同样具备这些方法）：

| 方法 | 返回 | 行为 |
| --- | --- | --- |
| `d.read(path, missing_ok = None)` | `str` 或 `None` | 读取 UTF-8 文本文件 |
| `d.list(path, missing_ok = None)` | `Entry` 的列表，或 `None` | 宿主 `entries` 的结果：目录中可见的直接子项；空目录为空列表 |
| `d.search(pattern, glob = None)` | `SearchHit` 的列表 | 见下 |

`d.search`：

- 自句柄根递归遍历目录中的文件，不进入符号链接指向的目录；`glob` 省略或未显式包含 `.git` 路径段时跳过 `.git` 目录；指向目录内文件的链接照常参与。
- `glob` 匹配文件的根相对路径：区分大小写，`*` 不跨 `/`，`**` 可跨目录。省略时检查全部候选文件。
- 跳过非 UTF-8 或含 NUL 字节的二进制文件；对文本文件按正则逐行匹配，每个匹配行记一条 `{ path, line_no, text }`：行号从 1 开始，`text` 为去掉行结束符的整行。
- 结果按 `path` 的字节序、再按 `line_no` 升序排列；没有命中时为空列表。

写入工具的调用示例与行为，`d` 为 `WriteDir`：

| 方法 | 返回 | 行为 |
| --- | --- | --- |
| `d.write(path, content)` | `None` | 整文件直接写入宿主目录的 UTF-8 文本；缺少的上级目录一并创建，替换已有普通文件时保持其权限。内容与原文件相同时不发生写入 |
| `d.edit(path, old, new, all = None)` | `None` | 按字面、自左向右、不重叠地匹配 `old`；核对通过后直接写回宿主目录 |

执行工具的调用示例与行为，`e` 为 `ExecEnv`：

| 方法 | 返回 | 行为 |
| --- | --- | --- |
| `e.run(argv, cwd = None, check = None)` | `ProcOutput`（`{ code, stdout, stderr }`） | 在每次调用新建的沙箱中以参数数组 `argv` 运行单个进程，不经过 shell |
| `e.pipe(stages, cwd = None, check = None)` | `ProcOutput`（`{ code, stdout, stderr }`） | 在每次调用新建的沙箱中用内核管道依次串联 `stages` 中的各阶段参数数组（至少一段，不经过 shell），返回末段 `stdout`、各段公共 `stderr` 与 pipefail 退出码（自右向左首个非零码，全零为 `0`）；任一段启动失败时中止后续阶段并报错（写明阶段序号、程序名与 errno） |

`e.run` 与 `e.pipe` 共用的参数、输出边界、结局与回执：

- `cwd` 省略时为私有家目录，指定时须为挂载进 `e` 的工作目录名（管道全部阶段共用）；`check` 省略时视为 `True`：非零退出时报错并附 `stdout` 与 `stderr` 的有界尾部（管道按聚合退出码报告），`check = False` 时返回 `ProcOutput`。
- 双流捕获和进程回收见[执行环境](host-resources.md#执行环境)。

## 验证

运行 `cargo test -p lancet-node --test tool_declarations --test dispatch --test node` 检查组件声明、目录回复、资源注入、隔离、返回窗口、实际效果与进程级调用。`cargo test -p lancet-node --lib --bin lancet-node` 核对挂载权限、效果越界与账本恢复。
