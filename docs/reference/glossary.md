---
status: active
---

# LANCET 领域术语

本文件是本仓库唯一的领域术语表，提供节点侧概念的简短定义、关键区别与合同入口；完整规则由对应合同维护。协议与脚本术语（CXP、CXP 节点、操作、`node_id`、`catalog_digest`、回执、调用记录、围栏、effect、句柄、`seam`、`residue`、环境简述、`act` 等）见 [LATTICE 术语表](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/reference/glossary.md)、[CXP 合同](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/protocol.md)与[脚本进程合同](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/act.md)。

## 术语

**lancet-node**:
在 Linux 软件工作区上实现 CXP v2 的独立节点服务进程，直接提供目录、文件与进程操作并持久保存调用记录与回执。
见 [README.md](../../README.md#定位与状态)、[`lancet-node` 合同](../architecture/lancet-node/README.md)。
_Avoid_: in-process LancetRuntime, CEP host, embedded tool runner, MCP server

**工作区**:
一个 `lancet-node` 服务的软件工作区，由一组互不重叠的工作目录组成。一个节点只对应一个工作区，多仓库协作由同一工作区内的多个工作目录表达。
见[节点配置与工作区](../architecture/lancet-node/config.md#概念)。
_Avoid_: 仓库, project

**工作目录**:
模型操作的对象：工作区中对应宿主路径的一个目录，对应一个目录句柄，有自己的名称与读写级别。可写工作目录直接读写宿主，写入立即生效，目录内所有路径一视同仁。
见[节点配置与工作区](../architecture/lancet-node/config.md#概念)。
_Avoid_: cwd, 挂载点, 环境目录

**环境目录**:
执行环境挂载、但不属于工作目录的目录与文件（系统目录、只读工具链 `env.tools`、私有家目录与私有包缓存 `env.caches`）。只有 `proc.*` 能看到，`fs.*` 拿不到它们的句柄。
见[节点配置与工作区](../architecture/lancet-node/config.md#概念)、[执行环境](../architecture/lancet-node/host-resources.md#执行环境)。
_Avoid_: 工作目录

**API 工具**:
`lancet-node` 内部唯一的工具定义单元，是一个 WASM 组件；声明就是它导出的 WIT 接口，在一个借用句柄参数上实现一种 CXP 操作，effect 与 co-effect 模板由该句柄参数的类型推出。
见 [API 工具与工具基座](../architecture/lancet-node/tools.md#工具声明)。
_Avoid_: MCP tool, 内置函数

**宿主资源**:
原生能力进入 `lancet-node` 的唯一形式，即句柄的种类：目录、执行环境、网络出口。它是由节点实现的封闭集合，API 工具只经句柄使用。
见[宿主资源](../architecture/lancet-node/host-resources.md)。
_Avoid_: 宿主函数, 沙箱

**工具基座**:
`lancet-node` 中由 API 工具声明、分发层与配置加载组成的部分，核对声明、授权 κ 与效果 ε，隔离加载和运行工具组件。
见 [API 工具与工具基座](../architecture/lancet-node/tools.md)。
_Avoid_: 脚本层

**co-effect**:
一次操作调用对上下文的依赖，记为 κ：需要持有哪些句柄、以什么模式使用（含执行环境的挂载要求）。节点在受理阶段登记 `Pending` 前核对 κ。
见 [API 工具与工具基座](../architecture/lancet-node/tools.md#工具声明)。
_Avoid_: 权限, capability
