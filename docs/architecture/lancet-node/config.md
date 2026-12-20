---
status: active
---

# 节点配置与工作区

节点配置由机器所有者维护，规定一个 `lancet-node` 服务的工作区与授予的句柄。节点启动时校验配置与路径隔离，再由配置与 API 工具声明推出环境简述、`seam` 边集与 `catalog_digest`。

## 概念

| 概念 | 含义 | 状态持有者 | 生命周期 |
| --- | --- | --- | --- |
| 节点配置 | 工作区组成、授权与网络出口清单 | 节点配置文件 | 由机器所有者修改；节点启动时读取 |
| 节点状态目录 | 节点的持久状态，内容见[节点状态目录](#节点状态目录) | 主机文件系统 | 节点首次启动时初始化，跨重启保留 |
| 工作区 | 一组互不重叠的工作目录 | 节点配置 | 随配置 |
| 工作目录 | 模型操作的对象：宿主上的一个目录，有自己的名称与读写级别，对应一个目录句柄；目录内所有路径一视同仁 | 节点配置 | 随配置 |
| 环境目录 | 执行环境挂载、但不属于工作目录的目录与文件（系统目录、只读工具链 `env.tools`、私有家目录与私有包缓存 `env.caches`，挂载细节见[执行环境](host-resources.md#执行环境)） | 节点配置 | 随配置 |

- 一个节点只对应一个工作区。多仓库协作由同一工作区内的多个工作目录表达。
- 只有 `proc.*` 能看到环境目录；`fs.*` 拿不到它们的句柄。

## 配置文件

授权与网络出口清单只写在节点配置文件里，由机器所有者维护；协议中没有修改它们的操作。节点配置文件与节点状态目录都放在所有工作目录之外的主机路径上，节点不在工作目录内生成配置文件或状态目录。

| 表 | 键 | 含义 |
| --- | --- | --- |
| `[node]` | `name` | 必填的[节点名](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/protocol.md#节点名与连接)，也是套接字文件名的主干 |
| `[node]` | `state_dir` | [节点状态目录](#节点状态目录)的宿主路径；必填 |
| `[node]` | `receipt_retention_ms` | 回执明细的保留期，单位毫秒，自结算起计算；可省略，默认 `2592000000`（30 天） |
| `[[dir]]` | `name` | 工作目录名，即目录句柄名 |
| `[[dir]]` | `path` | 工作目录在宿主上的路径 |
| `[[dir]]` | `access` | 读写级别：`"read"` 或 `"write"` |
| `[[dir]]` | `skills` | 布尔值，默认 `false`。开启后把此目录作为[技能根](#技能索引) |
| `[[env]]` | `name` | 执行环境句柄名 |
| `[[env]]` | `mounts` | 挂进执行环境的工作目录名；按对应 `[[dir]]` 的读写级别挂到真实绝对路径 |
| `[[env]]` | `tools` | 宿主路径列表（已存在的目录或普通文件），固定来源 fd 后按展开后的原路径只读挂入沙箱 |
| `[[env]]` | `caches` | 宿主目录路径列表，在节点状态目录内一次性以 `FICLONE` 播种为该环境私有的可写副本，挂在配置的原路径；Cargo registry 只播种 `cache/` 与 `index/` |
| `[[env]]` | `egress` | 执行环境持有的网络出口名（出口代理归 [#9](https://github.com/Skyline10124/lancet/issues/9)） |
| `[[env]]` | `path` | 按配置顺序追加到执行环境默认 `PATH`（`/usr/local/bin:/usr/bin:/bin`）之后的路径列表，可省略 |
| `[[env]]` | `vars` | 执行环境中除 `HOME` 与 `PATH` 之外的环境变量映射（不可覆盖 `HOME` 或 `PATH`），从空环境构造并仅交给目标进程，可省略 |
| `[[egress]]` | `name` | 网络出口句柄名 |
| `[[egress]]` | `hosts` | 允许访问的主机域名 |

每次执行环境调用的 cgroup 内存上限固定为 8 GiB（`8589934592` 字节），不可配置。`hello_ok.capabilities` 中的 `settle_grace_ms` 由节点实现固定为 5000 毫秒，不可配置。

未授予 `[[env]]` 时，节点可直接以 `lancet-node <配置文件路径>` 启动。配置授予了 `[[env]]` 时，节点需要独立的 cgroup v2 `memory` 控制器委派根：可通过用户级服务单元设置 `Delegate=yes`（例如 [`install.sh`](../../../install.sh) 写入的 `lancet-node@.service`），也可在前台运行时通过 `systemd-run` 启动：

```sh
systemd-run --user --scope -p Delegate=yes /绝对路径/lancet-node /绝对路径/node.toml
```

节点按下列规则读取配置：

- `[node]` 必须出现；`[[dir]]`、`[[env]]` 与 `[[egress]]` 可以没有。
- 可省略的键：`receipt_retention_ms`、`dir.skills`；`env` 的 `mounts`、`tools`、`caches`、`path`、`vars` 与 `egress`。省略的列表取空列表，省略的 `vars` 取空映射。其余键必填。
- 宿主路径（`state_dir`、`dir.path`、`env.tools`、`env.caches`、`env.path`）写成绝对路径，或以 `~/` 开头；`~/` 表示节点进程的 `HOME`。
- `dir.path` 必须是已存在的目录。
- `env.mounts` 中的名称必须是某个 `[[dir]]` 的 `name`；`env.egress` 必须是某个 `[[egress]]` 的 `name`。
- `dir.name`、`env.name` 与 `egress.name` 共用一个命名空间，必须是合法的 [Starlark 标识符](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/protocol.md#目录与形状校验)，跨表和表内均须唯一。错误信息指出表名与条目名。
- 配置中出现上表以外的键（`vars` 中的变量名除外），或违反上面任一条时，节点报错退出。

配置形态示意：

```toml
[node]
name = "lancet"
state_dir = "/home/dev/.local/state/lancet-node"

[[dir]]
name = "lancet"
path = "/home/dev/lancet"
access = "write"

[[dir]]
name = "lattice"
path = "/home/dev/lattice"
access = "read"

[[env]]
name = "dev"
mounts = ["lancet", "lattice"]
tools = ["~/.rustup", "~/.cargo/bin"]
caches = ["~/.cargo/registry"]
path = ["~/.cargo/bin"]
vars = { LANG = "C.UTF-8" }
egress = "crates"

[[egress]]
name = "crates"
hosts = ["index.crates.io", "static.crates.io"]

# seam 边集由上面的授权推出，不在配置中声明。本例推出：
#   integrity        lancet ⇒ dev       lancet 上的写入会在 dev 中被执行
#   confidentiality  lancet ⇒ crates    lancet 的可读内容可经 crates 外发
#   confidentiality  lattice ⇒ crates
#   confidentiality  dev ⇒ crates       dev 挂载的工具链与缓存可经 crates 外发
```

## 启动校验

节点进程的 `HOME` 必须为非空绝对路径。节点按 [CXP 连接合同](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/protocol.md#节点名与连接)创建目录，持有 `$HOME/.lattice/nodes/<name>.lock` 独占锁后，清理旧套接字并绑定同目录下的 `<name>.sock`。

节点在监听前校验下列条件。任一项不满足时，节点报出违反的规则、环境或条目名、失败的操作与相关路径后退出。

| 校验 | 适用条件 |
| --- | --- |
| 工作目录互不重叠 | 总是 |
| 节点配置文件与节点状态目录在所有工作目录之外 | 总是 |
| 可写工作目录不能是节点状态目录或其子目录 | 总是 |
| `/usr/bin/bwrap` 存在且非 setuid，垫片可执行，短命冒烟探针确认 bwrap 与垫片能施加 Landlock 并启动目标进程 | 授予 `[[env]]` 时 |
| 拥有全新的专用 cgroup v2 委派根 `D`（无其他进程与已有子组），可建 `D/node` 并启用 `+memory`，探针叶组验证 `memory.max`、`memory.oom.group`、`cgroup.kill`、`cgroup.events` 与删除通过 | 授予 `[[env]]` 时 |
| `env.tools` 为已存在的目录或普通文件，`env.caches` 为已存在的目录；展开后的目的路径与按原始展开路径解析链接后的来源均不等于家目录或其上级，且不与任一工作目录、节点状态目录相同或互为祖先；`env.vars` 不设 `HOME` 或 `PATH` | 授予 `[[env]]` 时 |
| `mounts`、`tools` 与 `caches` 的挂载目的地不覆盖 `/`、`/usr`、`/etc`、`/proc`、`/dev`、`/tmp`、`/run/lancet-init` 或私有家目录的根，且同一环境内目的地不重复 | 授予 `[[env]]` 时 |
| 在状态目录独占锁内对尚未播种的 `env.caches` 直接执行 `FICLONE` 播种（已播种的直接复用）；播种失败即报错退出 | 授予 `[[env]]` 时 |

- 路径按解析符号链接后的真实路径、以路径分量比较：`/x/a` 与 `/x/ab` 互不重叠；经符号链接指向同一目录的两个工作目录相互重叠。
- 可写工作目录与状态目录不要求位于同一文件系统，也不使用 `FICLONE`；`FICLONE` 仅用于首次播种 `env.caches`。
- 拿不到 cgroup 委派、委派根已有其他进程或子组，或权限不足时，节点直接报告缺少的条件并退出，不迁移其他进程。

## 节点状态目录

节点在 `state_dir` 中保存以下持久状态。

| 路径 | 内容 | 规则所在 |
| --- | --- | --- |
| `node_id` | 节点身份（一行小写带连字符的 UUID v4） | [版本与握手](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/protocol.md#版本与握手) |
| `calls/` | 调用记录账本与回执（`<sha256>.json`） | [调用记录与围栏](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/protocol.md#调用记录与围栏) |
| `envs/<env.name>/home/` | 执行环境的私有家目录，权限 `0700`，跨调用与节点重启保留 | [执行环境](host-resources.md#执行环境) |
| `envs/<env.name>/caches/<sha256>/` | 执行环境的私有缓存副本（键为缓存原路径 UTF-8 字节的 SHA-256），首次 `FICLONE` 播种，跨调用与重启复用 | [执行环境](host-resources.md#执行环境) |

- `state_dir` 不存在时，节点以权限 `0700` 创建它；它的上级目录必须已存在。
- 同一节点状态目录同一时间只由一个节点进程使用：节点启动时对它取独占锁，取不到时报错退出。
- 文件 `node_id` 保存一行小写、带连字符的 UUID。文件不存在时，节点生成 UUID v4，写入并落盘后才开始服务；文件无法解析时，节点报错退出。
- 每个 `call_id` 对应一个记录文件。依次拼接 `invocation_id` 的 UTF-8 字节数（大端 `u64`）、这些字节和 `ordinal`（大端 `u32`），取 SHA-256 小写十六进制并加 `.json`。每次迁移先写临时文件并刷盘，再改名替换并刷盘目录。
- 回执保留期自结算时刻起按节点本地时钟计算；节点在响应 `receipt` 查询与启动时，把到期的记录迁移为 `Expired`。
- 启动时在监听前结算全部遗留的 `Pending`。登记时按[该操作允许的效果](tools.md#工具声明)保存 `writes_possible`。集合为空时恢复为 `Failed(InternalError)`，否则恢复为 `Indeterminate`。
- 调用记录读写失败时，节点报错退出，重启后由上一条收敛。

## 环境简述与 `seam` 边集

节点在启动时用 `Catalog::new` 构造并校验静态目录，不保存技能索引。`private_paths` 依次列出配置文件和节点状态目录的真实路径。节点用[操作与记录声明](tools.md#声明加载)、环境简述和下表所列授权计算[目录摘要](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/protocol.md#目录与形状校验)。`skills` 开关和索引内容均不参与摘要。

| 句柄条目的字段 | 取值 |
| --- | --- |
| `name` | 配置中的句柄名 |
| `kind` | 资源种类：`ReadDir`、`WriteDir`、`ExecEnv`、`Egress` |
| `effects`、`modes` | 已注入的句柄（目录与执行环境）：由 API 工具的 effect 与 co-effect 模板对该句柄的类型推出，见[推导表](tools.md#工具声明)；执行环境推出 `effects = [Exec]`、`modes = []`。尚未注入的网络出口句柄为空，随 [#9](https://github.com/Skyline10124/lancet/issues/9) 注入 |
| `path` | 目录句柄给出真实绝对路径，执行环境与网络出口省略该字段 |
| `attributes` | 目录：空映射 `{}`；执行环境：`mounts`（挂载的工作目录名）与 `tools`（展开 `~/` 后的路径）；网络出口：`hosts` |

句柄依次列出全部 `[[dir]]`、`[[env]]` 与 `[[egress]]`，各组内按配置中的顺序。

`catalog_digest` 的当前授权是解析后的全部授权条目，即 JSON 对象 `{"dir": [...], "env": [...], "egress": [...]}`：

| 条目 | 字段 |
| --- | --- |
| `dir` | `name`、`path`（真实路径）、`access` |
| `env` | `name`、`mounts`、`tools`、`caches`、`egress`（省略时为 `null`）、`path`、`vars` |
| `egress` | `name`、`hosts` |

`[node]` 中的设置与 `node_id` 不属于授权。

`seam` 边集由授权推出，不在配置中声明。边按下面的循环顺序排列，各循环按配置中的顺序：

```text
for 每个执行环境 e, for 每个挂进 e 的可写目录 d:
    integrity        d ⇒ e     # d 上的 Write 成为 e 中 Exec 的上下文
for 每个网络出口 n:
    for 每个可读的目录 d（目录句柄或执行环境挂载）:
        confidentiality  d ⇒ n     # 经 Uses<d> 读到的内容可经 n 上的 Emit 外发
    for 每个执行环境 e:
        confidentiality  e ⇒ n     # e 自己挂载的工具链与缓存可经 n 外发
```

第一个版本每条边的 `policy` 都是 `Allow`：授予可读目录、执行环境与网络出口，就是确认它们之间的组合。机器所有者不接受某个组合时，在配置中收窄授权：

| 要去掉的边 | 配置中的做法 |
| --- | --- |
| 完整性 `d ⇒ e` | 不把 `d` 列进 `e` 的 `mounts`，或把 `d` 的 `access` 改为 `"read"` |
| 机密性 `d ⇒ n` | 不授予 `d`，或不授予 `n` |
| 机密性 `e ⇒ n` | 不授予 `e`，或不授予 `n`；要缩小 `e` 暴露的内容，只在 `tools` 中列需要的路径 |

机密性边覆盖跨调用传递的内容。[调用方](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/gateway.md)根据各节点的目录核对跨节点路径，以及工作目录与 LATTICE 配置、状态目录的重叠。

## 技能索引

每次 `describe` 按 `[[dir]]` 配置顺序重新扫描。先在开启 `skills` 的工作目录根下查找，再在每个工作目录的 `.agents/skills/` 下查找。每处只检查直接子目录中的 `SKILL.md`，列举与读取遵循[目录资源](host-resources.md#目录)的路径约束。

文件可带 UTF-8 BOM。首行与闭合行各为单独的 `---`，中间为单个 YAML 映射。

| 字段 | 条件 |
| --- | --- |
| `name` | 与子目录同名的字符串，含 1 至 64 个小写 ASCII 字母、数字或连字符 |
| `description` | 去除首尾空白后非空的字符串，原值至多 1,024 个 Unicode 字符 |

目录或文件缺失时跳过。目录列举、文件读取或解析失败时，节点向标准错误写明句柄、相对路径和原因，继续扫描。每项保留名称、描述、工作目录句柄名及相对该工作目录的文件路径。节点用共享的静态目录和本次完整索引构造 `DescribeOk`，网关在解码时按[目录上限](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/protocol.md#目录与形状校验)拒绝超限索引。

## 保证

| 保证 | 适用范围 | 成立条件 | 依据或验证 |
| --- | --- | --- | --- |
| 环境简述、`seam` 边集与 `catalog_digest` 只随配置、授权与节点版本变化 | 每次启动与 `describe` | 单一构造入口，输入只有配置与声明 | [ADR 0002 第 5 节](../../adr/0002-lancet-node-api-tools-and-act.md#5-工作区与节点配置)、[第 7 节](../../adr/0002-lancet-node-api-tools-and-act.md#7-effectco-effectresidue-与-seam-在工具基座中的读取方)、[ADR 0003](../../adr/0003-direct-workspace-and-per-call-sandbox.md)；`crates/lancet-node/tests/node.rs::hello_describe_matches_config`、`restart_preserves_identity_and_catalog`、`digest_tracks_non_displayed_grants` |
| 违反任一启动校验时，节点不提供服务 | 每次启动 | 校验先于监听协议连接 | [ADR 0002 第 4 节](../../adr/0002-lancet-node-api-tools-and-act.md#4-边界由宿主资源承担)、第 5 节、[ADR 0003](../../adr/0003-direct-workspace-and-per-call-sandbox.md)；`crates/lancet-node/tests/node.rs::startup_rejects_overlapping_dirs`、`startup_keeps_config_and_state_outside_dirs`、`crates/lancet-node/tests/node/exec_env.rs` |
| 授权与网络出口清单只能由机器所有者修改 | 节点运行期间 | 协议没有修改它们的操作；配置文件在所有工作目录之外，工具拿不到它的句柄 | ADR 0002 第 5 节；`crates/lancet-node/tests/node.rs::startup_keeps_config_and_state_outside_dirs` |

## 范围之外

| 职责 | 承担方 |
| --- | --- |
| 编辑与分发节点配置 | 机器所有者 |
| 审批 | 推后，见 [`lancet-node` 尚未承接](README.md#尚未承接) |

## 尚未承接

| 事项 | 现状 |
| --- | --- |
| 网络出口句柄与代理运行时接入 | 由 [#9](https://github.com/Skyline10124/lancet/issues/9) 实现 |

## 验证

- `cargo xtask docs-check`：本合同的链接与锚点有效。
- `cargo test -p lancet-node --test node`：节点进程级集成测试，覆盖配置读取、句柄名校验、路径与状态目录隔离启动校验、执行环境启动校验（cgroup 委派、`tools`/`caches` 边界、保留路径、保留环境变量与 `FICLONE` 播种）、跨文件系统可写目录启动、`node_id` 持久化与状态目录独占、环境简述、`seam` 边集与 `catalog_digest`。
