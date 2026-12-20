<!-- Copyright 2026 Ast Rin -->
<!-- SPDX-License-Identifier: Apache-2.0 -->

# `lancet-node` 工作指引

本 crate 实现 Linux 软件工作区的 CXP 节点。先读[根指引](../../AGENTS.md)、[工程规范](../../docs/development/engineering.md)、[节点总览](../../docs/architecture/lancet-node/README.md)和 [CXP 协议](https://github.com/Skyline10124/lattice/blob/6367f5888f396239efc0f1f3c992dbe9de6f5832/docs/architecture/cxp/protocol.md)，再按修改范围读下表中的合同。

| 范围 | 入口与职责 | 合同 |
| --- | --- | --- |
| 启动和目录 | `src/main.rs` 装配节点。`src/config.rs` 与 `src/config/` 校验配置、路径和授权，生成静态目录。`src/skills.rs` 逐次扫描技能 | [节点配置与工作区](../../docs/architecture/lancet-node/config.md) |
| 工具构建 | `build.rs` 和 `build/` 封装、核对并预编译组件。`src/decl.rs` 与 `src/engine.rs` 由构建和运行时共用，`src/tools.rs` 读取内嵌产物 | [工具声明](../../docs/architecture/lancet-node/tools.md#工具声明) |
| 操作 | `src/dispatch.rs` 校验授权并准备参数，隔离运行工具，按模板核对效果和返回窗口 | [分发](../../docs/architecture/lancet-node/tools.md#分发) |
| 连接与结算 | `src/server.rs` 持有同名锁并处理连接，`src/state.rs` 管理状态目录与身份，`src/calls.rs` 维护账本，`src/execute.rs` 结算并生成回复 | [节点总览](../../docs/architecture/lancet-node/README.md) |
| 宿主 | `wit/lancet-host/` 定义资源，`src/read_dir.rs` 约束目录访问，`src/exec_env.rs`、其子模块与 `src/bin/lancet-init.rs` 管理沙箱和进程组 | [宿主资源](../../docs/architecture/lancet-node/host-resources.md) |

## 验证

```sh
cargo test -p lancet-node --test tool_declarations
cargo test -p lancet-node --test dispatch
cargo test -p lancet-node --test node
cargo test -p lancet-node
cargo xtask ci
```

`tests/fixtures/tool-probe` 仅供分发测试使用。节点测试启动真实进程，环境要求见[根 README](../../README.md#环境要求与验证)。
