---
status: accepted
---

# ADR 0004：协议与 `act` 移入 LATTICE，`lancet-node` 直接提供操作

## 背景

### 现状

以下按 lancet `main` 的 `bf35a9e` 核对。

| 方面 | 现状 | 出处 |
| --- | --- | --- |
| 协议 | `lancet-protocol` 定义节点协议 v1：帧、五个操作、零重放、围栏、五种结局与回执；`lancet-tool-decl` 定义 API 工具声明的共享类型 | [ADR 0001](0001-lancet-protocol.md)、[协议合同](https://github.com/aztr1n/lancet/blob/82e30547ca4a19a67677d29372a9e43e905c330a/docs/architecture/lancet-protocol.md) |
| `act` | `lancet-node` 对模型只暴露 `act`：`lancet-act` 的 Starlark 解释器以 WASM 组件在节点内运行，脚本经句柄方法调用 API 工具；`act` 的说明是由声明渲染的 `.pyi` 类型存根 | [ADR 0002 第 2 节](0002-lancet-node-api-tools-and-act.md#2-唯一的定义单元是-api-工具对外唯一工具是-act)、[`act` 合同](https://github.com/aztr1n/lancet/blob/82e30547ca4a19a67677d29372a9e43e905c330a/docs/architecture/lancet-node/act.md) |
| 回执 | 每次 API 工具调用在回执的 `steps` 中只记 `{tool, outcome}`，effect 按整次 `act` 汇总 | [分发](https://github.com/aztr1n/lancet/blob/82e30547ca4a19a67677d29372a9e43e905c330a/docs/architecture/lancet-node/tools.md#分发) |
| 单次返回窗口 | 8 MiB（8,388,608 字节），大于协议 v1 的 `MAX_OUTPUT_LIMIT`（8,372,092 字节） | [分发](https://github.com/aztr1n/lancet/blob/82e30547ca4a19a67677d29372a9e43e905c330a/docs/architecture/lancet-node/tools.md#分发)、[`execute` 的受理与结局](https://github.com/aztr1n/lancet/blob/82e30547ca4a19a67677d29372a9e43e905c330a/docs/architecture/lancet-protocol.md#execute-的受理与结局) |
| MCP | ADR 0001 否决以 MCP 为主协议；第三方 MCP 服务器计划经独立的桥接进程接入 | [协议合同的范围之外](https://github.com/aztr1n/lancet/blob/82e30547ca4a19a67677d29372a9e43e905c330a/docs/architecture/lancet-protocol.md#范围之外) |

### 问题

1. LATTICE 要在一次 `act` 中编排多个 CXP 节点，并把每次子调用与它的 effect 记成会话事实（lattice ADR 0016）。`act` 在节点内做不到：脚本只能调用本节点的工具，LATTICE 只看到整次 `act`。
2. 协议的唯一调用方是 LATTICE，它的执行器、结局与会话库都依据协议；协议却定义在节点仓库，每次变更都要由调用方另行适配。
3. 单次返回窗口大于协议一帧装得下的 `content` 上限。

### 维护者已确定的事项

- 2026-12-03：把 lancet-protocol 移入 lattice，演进为接入 Agent Skills 的上下文交换协议（context exchange protocol，下称 CXP）。
- 2026-12-04：暂不合并两个仓库（“暂时不动”）。
- 2026-12-06：CXP 不兼容 MCP，也不做 MCP 的适配，但要做到 MCP 能做到的事（“可以不兼容，甚至可以说不做 mcp 的适配，但是要做到 mcp 能做到的事情”）。
- 2026-12-07：每个工作目录下 `.agents/skills/` 中的技能自动进入技能索引，不另设信任规则（“可以，接受”）。
- 2026-12-07：每个操作作用于恰好一个句柄；节点在 LATTICE 中只用一个名字，`hello_ok` 去掉 `display_name`（“我认为可以”）。
- 2026-12-10：节点与会话解耦：会话在会话设置中保存要用的节点名，CXP 节点监听 `~/.lattice/nodes/<名字>.sock`，名字只在套接字的文件名里定义一次（“节点是节点，会话是会话”；lattice ADR 0016 第 2 节）。

`act` 移到 LATTICE、本仓库只保留 CXP 节点以及切换顺序，在 2026-12-03 至 12-04 的逐题问答中经维护者确认，记在 lattice ADR 0016。

### 约束

| 约束 | 出处 |
| --- | --- |
| 只支持 Linux 主机 | [README](../../README.md#环境要求与验证) |
| 执行环境按调用新建，结束时整组终止，不在两次调用之间保留进程 | [ADR 0003](0003-direct-workspace-and-per-call-sandbox.md)、[ADR 0002 否决的方案](0002-lancet-node-api-tools-and-act.md#否决的方案) |
| API 工具只经句柄使用宿主资源，实际的 effect 不越出由声明推出的模板 | [ADR 0002 第 4 节](0002-lancet-node-api-tools-and-act.md#4-边界由宿主资源承担) |

## 决策

### 1. 协议移入 lattice

- 删除 `lancet-protocol` 与 `lancet-tool-decl`。`lancet-node` 以 git 依赖使用 lattice 的 `lattice-cxp`，固定到 lattice 的某个提交；升级协议时显式改这个提交。
- CXP 的规则由 lattice 的 CXP 合同与 lattice ADR 0016 规定。本仓库删除协议合同，节点合同改为链接 lattice。
- `lancet-node` 只支持 CXP 版本 `2`，不兼容 v1 的调用方。
- 节点配置删除 `[node] display_name`，增加 `[node] name`：CXP v2 的 `hello_ok` 只报告身份 `node_id`，节点在 LATTICE 中的名字就是 `name`，也是套接字的文件名。`name` 的写法由 `lattice-cxp` 的解析函数检查（lattice ADR 0016 第 2 节）。
- 套接字由 `<state_dir>/node.sock` 改为 `~/.lattice/nodes/<name>.sock`，路径由 `lattice-cxp` 的函数给出（`~` 是节点进程的 `HOME`）；`state_dir` 继续保存 `node_id`、调用账本与执行环境的私有目录，它的独占锁不变。节点以 `0700` 创建 `nodes/`；同名节点同一时间只能运行一个：绑定前先对 `nodes/<name>.lock` 取独占锁，取不到时报错退出，取到后删除同名的旧套接字再绑定。
- 取消 [ADR 0001 第 1 节](0001-lancet-protocol.md#1-定位与-lancet-protocol-边界)经独立桥接进程接入第三方 MCP 服务器的计划：CXP 不兼容 MCP，也不做 MCP 的适配（lattice ADR 0016 第 10 节）。

### 2. `act` 移到 LATTICE，节点直接提供操作

- 删除 `lancet-act`、节点内的 `act` 运行时与解释器组件的构建、`.pyi` 说明的渲染、脚本的检查与诊断，以及 `act` 的结局映射。解释器的规则移入 lattice 的 `act` 合同。
- 每个 API 工具函数是一个操作，作用于它唯一的 `borrow` 句柄参数：声明加载核对每个函数恰好有一个句柄参数。方法名是函数名，WIT 名称中的连字符写作下划线；其余参数与返回类型按声明转为 CXP 的类型，其中没有句柄。`ReadDir` 的操作同时以 `WriteDir` 声明。

`describe_ok` 的内容：

| 字段 | 来源 |
| --- | --- |
| `ops`、`records` | 由 API 工具的声明推出 |
| `environment_summary` | 同 v1；目录句柄另带真实路径 |
| `private_paths` | 节点配置文件与节点状态目录 |
| `skills` | 第 3 节 |

- 一次 `execute` 执行一个操作，沿用现有的分发规则：用实参实例化 κ 并核对授权，实例化工具组件、只注入本次调用的句柄，在内存上限与截止中断下运行，记录并核对 ε。
- 操作的错误以 `Failed(ToolError)` 返回，API 工具返回的错误字符串作为 `message`；错误码由节点合同规定。
- 调用记录以 `call_id` 为键。受理时保存的 `writes_possible` 改由这次调用的 effect 模板推出：以实参实例化的模板非空的调用，在节点重启后结算为 `Indeterminate`；模板为空的调用没有 effect，结算为 `Failed(InternalError)`。一次 `execute` 只执行一个操作，模板比 v1 按授予的句柄推出更准。
- 回执与回执摘要去掉 `steps`。CXP v2 删除了 `labels`（lattice ADR 0016 第 1 节），调用记录与回执不再保存它。
- 单次返回窗口改为每次 `execute` 的 `output_limit`，它至多是 CXP v2 的 `MAX_OUTPUT_LIMIT`。成功值超出时该次调用为 Failed，错误提示改用 `proc.pipe` 过滤后再返回。
- 句柄名只需是合法的 Starlark 标识符，不再与 `act` 的内置名称比较，因为句柄在节点对象之下；保留名 `lancet_act_entry__` 删除。
- 工具实例的 128 MiB 内存上限与截止中断不变；解释器的内存上限随解释器移到 LATTICE。

### 3. 技能

- 节点在每次 `describe` 时建技能索引，来源有两处：
  - `[[dir]]` 增加可选键 `skills`（布尔，默认 `false`）。为 `true` 的工作目录是技能根：它的每个含 `SKILL.md` 的直接子目录是一个技能。
  - 每个工作目录下的 `.agents/skills/` 按同一规则扫描。
- 节点读取 `SKILL.md` 的 frontmatter：`name`（至多 64 个字符，小写字母、数字与连字符，与所在目录同名）与 `description`（至多 1024 个字符）都合规的技能才进索引；不合规的不进索引，节点日志记 WARN 并写明原因。
- 索引条目为 `{ name, description, handle, path }`：`handle` 是所在工作目录的句柄名，`path` 是 `SKILL.md` 相对该目录的路径。
- 索引的大小上限由 CXP 规定；超出时 LATTICE 按配置错误拒绝提交，节点不截断。
- 正文与附属文件用 `read` 读取；技能中的脚本经执行环境的 `run` 运行，技能所在的工作目录须列在该环境的 `mounts` 中。
- 项目内的技能不另设信任规则：构建与测试本来就在执行工作区中的任意代码（[ADR 0002 否决的方案](0002-lancet-node-api-tools-and-act.md#否决的方案)）。

### 4. 切换顺序

- lancet `main` 保持 v1，直到 LATTICE 能运行 `act`（lattice ADR 0016 第 13 节第 2 阶段）。
- v2 节点在分支上实现，固定到含 `lattice-cxp` 的 lattice 提交，与 LATTICE 端到端通过后合入。同一个 PR 一次删除 v1 的代码、文档与测试。
- 合入之后，`act` 只经 LATTICE 使用。

## 归属

| 概念 | 状态持有者 | 规则执行者 | 只使用结果的组件 |
| --- | --- | --- | --- |
| CXP 线格式 | lattice 的 `lattice-cxp` | `lattice-cxp` | `lancet-node` |
| 节点名与套接字路径 | 节点配置的 `[node] name` | lattice 的 `lattice-cxp`：名字的解析与路径函数 | `lancet-node`、LATTICE 的 CXP 网关 |
| 同名节点的唯一性 | `nodes/<name>.lock` 上的独占锁 | 节点：启动时取锁，取不到则退出 | 无 |
| 操作声明 | API 工具组件的 WIT 声明 | 声明加载：推出操作、类型与 effect 模板 | `describe`、LATTICE |
| 调用记录与回执 | 节点状态目录的 `calls/` | 节点 | LATTICE（对账） |
| 技能索引 | 技能目录中的 `SKILL.md` | 节点：扫描与 frontmatter 校验 | LATTICE |

## 否决的方案

| 方案 | 否决理由 |
| --- | --- |
| 协议留在本仓库，LATTICE 依赖 lancet | LATTICE 是唯一的调用方，执行器、结局与会话库都依据协议；协议由使用方持有，节点跟随 |
| `act` 留在节点内 | 一个脚本只能编排一个节点；LATTICE 拿不到逐次的子调用 |
| 节点保留 `act`，同时直接暴露操作 | 两条调用路径；`act` 的规则要在两个仓库各维护一份 |
| 接入 MCP 服务器：ADR 0001 计划的桥接进程，或 CXP 适配节点 | 维护者决定不兼容、不适配（2026-12-06）。服务器对 CXP 是黑箱：effect 只能按整次调用记录，取消后结局不确定，凭据留在第三方进程里，每次 `act` 还要启动服务器进程 |
| 现在合并两个仓库 | 维护者决定暂不合并 |

## 影响

### 代码与包结构

| 位置 | 变化 |
| --- | --- |
| `crates/lancet-protocol`、`crates/lancet-tool-decl`、`crates/lancet-act` | 删除 |
| `lancet-node` | 改用 `lattice-cxp`；监听 `~/.lattice/nodes/<name>.sock` 并取 `<name>.lock`，配置增加 `name`；删除 `act` 运行时、解释器组件的构建与 `.pyi` 渲染；操作级的 `describe` 与 `execute`；按操作的调用记录；返回窗口；技能索引 |
| 测试 | 删除解释器与 `act` 的测试；新增操作级受理与技能索引的测试；工具探针夹具删去带两个句柄参数的 `write-first` 及其分发场景，新增声明加载拒绝多句柄函数的测试 |

### 文档

- 删除 `docs/architecture/lancet-protocol.md`（规则迁入 lattice 的 CXP 合同）与 `docs/architecture/lancet-node/act.md`（规则迁入 lattice 的 `act` 合同）。
- 改写 `lancet-node` 合同的 README、`tools.md` 与 `config.md`，以及术语表：删除 `act` 与协议的词条，改为链接 lattice 的术语表。
- `config.md`：`[node]` 删除 `display_name`、增加 `name`；节点状态目录表删去 `node.sock`，套接字的位置与启动规则改为链接 lattice 的 CXP 合同。
- 根 README 与文档索引改写为“本仓库提供 CXP 节点”。

### 与其他 ADR 的关系

| ADR | 关系 |
| --- | --- |
| [ADR 0001](0001-lancet-protocol.md) | 部分取代：第 1 节的 `lancet-protocol` 边界与第 6 节的接回边界由本 ADR 与 lattice ADR 0016 取代，第 1 节经桥接进程接入 MCP 服务器的计划取消，节点不再收到会话与轮次标识，也不再报告 `display_name`；第 2 至 5 节的规则随协议移入 lattice，在 CXP v2 中按 lattice ADR 0016 第 1 节修改；否决以 MCP 为主协议的决定保留 |
| [ADR 0002](0002-lancet-node-api-tools-and-act.md) | 部分取代：第 2 节的“对外唯一工具是 `act`”与第 3 节的 Starlark 编排移到 LATTICE，第 4 节中解释器组件的部分删除；API 工具限定为恰好一个句柄参数，宿主资源不变，节点配置增加第 3 节的 `skills` 键 |
| [ADR 0003](0003-direct-workspace-and-per-call-sandbox.md) | 不变 |
| lattice ADR 0016 | 本 ADR 是它在本仓库一侧的决定 |
