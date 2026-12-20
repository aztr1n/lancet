# 文档索引

本页按主题列出文档入口。文档的位置与写法见[文档写作](governance/writing.md)。

## 项目入口

- [项目介绍](../README.md)：项目定位、环境要求与本地验证。
- [Agent 工作指引](../AGENTS.md)：阅读顺序、推进任务的方式与交付要求。

## 治理

- [项目宪章](governance/charter.md)：角色、规则怎样生效，以及 Agent 的工作原则。
- [Agent 身份与权限](governance/agent-permissions.md)：bot 身份，Agent 与维护者各自执行的操作，安全边界与委派。
- [Git 与 GitHub](governance/git-operations.md)：操作流程，以及提交、Issue、PR 与评论的格式模板。
- [文档写作](governance/writing.md)：文档位置、语言与状态、写法，以及架构合同与 ADR 的模板。

## 开发与验证

- [工程规范](development/engineering.md)：设计中的归属、代码可读性、测试判定、TDD 与验证范围。

## 架构合同

- [`lancet-node`](architecture/lancet-node/README.md) 提供 CXP 节点的配置、技能索引、操作分发、宿主资源与恢复规则。
- LATTICE 维护 [CXP 协议](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/protocol.md)、[网关](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/gateway.md)与[脚本进程](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/act.md)合同。

## 架构决策

- [ADR 0001](adr/0001-lancet-protocol.md)（accepted）：以 `lancet-protocol` 定义外部上下文节点协议（连接、零重放、五态结局与回执；部分已被 [ADR 0004](adr/0004-protocol-and-act-move-to-lattice.md) 取代）。
- [ADR 0002](adr/0002-lancet-node-api-tools-and-act.md)（accepted）：`lancet-node` 以 Starlark 编排、API 工具、宿主资源与写时复制提供 `act`（部分已被 [ADR 0003](adr/0003-direct-workspace-and-per-call-sandbox.md)、[ADR 0004](adr/0004-protocol-and-act-move-to-lattice.md) 取代）。
- [ADR 0003](adr/0003-direct-workspace-and-per-call-sandbox.md)（accepted）：取消影子工作区、发布与路径规则，可写目录直接写宿主，执行环境按调用新建并在结束时整组终止。
- [ADR 0004](adr/0004-protocol-and-act-move-to-lattice.md)（accepted）：协议移入 lattice 的 `lattice-cxp`（CXP 2），`act` 移到 LATTICE；`lancet-node` 直接提供操作并报告技能索引，不接入 MCP；切换前 `main` 保持 v1。

## 参考资料

- [领域术语](reference/glossary.md)：节点术语、合同入口与 LATTICE 术语表。
- [Agent 辅助资料](agents/)：任务系统、标签映射与领域文档读取资料。

ADR 与合同的分工见[文档写作](governance/writing.md#文档放在哪里)。
