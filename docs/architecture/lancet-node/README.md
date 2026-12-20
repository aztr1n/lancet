---
status: active
---

# `lancet-node`

`lancet-node` 在 Linux 上管理一个[工作区](../../reference/glossary.md#术语)，经 [CXP v2](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/protocol.md) 提供目录、文件和进程操作。LATTICE 的[网关](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/gateway.md)连接节点，[脚本进程](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/act.md)按目录声明编排操作。

## 组件与职责

| 组件 | 持有的状态 | 规则 |
| --- | --- | --- |
| [配置与目录](config.md) | 启动时解析的授权、静态操作与记录声明、目录摘要 | 校验工作区，按配置顺序扫描技能 |
| 套接字服务 | 节点名独占锁和连接 | [握手与请求分派](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/protocol.md#版本与握手)，断连取消本连接在途调用 |
| [调用账本](config.md#节点状态目录) | 持久调用记录、在途调用的连接与取消标志 | 查重、登记、围栏、结算、到期与重启恢复 |
| [工具基座](tools.md) | 预链接的组件、授权槽位与计时线程 | 每次执行一个操作，核对授权、参数、返回窗口和效果 |
| [宿主资源](host-resources.md) | 工作目录、执行环境与每次执行的进程组 | 限制文件访问和进程可见范围，回收沙箱 |

## 流程

```mermaid
sequenceDiagram
    participant G as CXP 网关
    participant N as 节点
    participant L as 调用账本
    participant D as 工具基座
    G->>N: hello
    N-->>G: hello_ok
    G->>N: describe
    N-->>G: 静态目录与本次技能索引
    G->>N: execute
    N->>L: 查重、核对目录摘要
    L->>D: 核对授权和参数，准备调用
    D-->>L: 已转换的实参与允许的效果
    L->>L: 持久登记 Pending
    N->>D: 运行组件
    D-->>N: 结局与实际效果
    N->>L: 持久结算
    N-->>G: execute_result
```

受理失败按 [CXP 受理顺序](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/protocol.md#受理与结局)回复拒绝码。调用执行期间连接仍可处理取消和查询。节点按完整调用身份置位取消标志并回复 `cancel_ok`，执行线程独立结算。回执查询、裁剪、围栏和到期行为见[调用记录](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/protocol.md#调用记录与围栏)。

## 尚未承接

网络出口代理与 `egress` 资源注入见 [#9](https://github.com/Skyline10124/lancet/issues/9)。审批策略由后续决策确定。

## 验证

运行 `cargo test -p lancet-node` 检查节点、构建产物、账本、工具分发和真实沙箱。
