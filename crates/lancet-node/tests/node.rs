// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::io::Read as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use lattice_cxp::*;
use serde_json::{Value, json};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_lancet-node");
const DEFAULT_TIMEOUT_MS: u64 = 20_000;
// 引用 lancet-init 确保 `cargo test -p lancet-node --test node` 一并构建同目录垫片。
const _INIT_BIN: &str = env!("CARGO_BIN_EXE_lancet-init");

fn temp_env() -> (TempDir, PathBuf) {
    temp_env_in("/tmp")
}

fn temp_env_in(parent: &str) -> (TempDir, PathBuf) {
    let root = tempfile::Builder::new()
        .prefix("ln-")
        .tempdir_in(parent)
        .expect("创建临时目录失败");
    let home = root.path().join("home");
    std::fs::create_dir(&home).expect("创建 home 失败");
    (root, home)
}

fn delegated() -> Command {
    let mut cmd = Command::new("systemd-run");
    cmd.args(["--user", "--scope", "-p", "Delegate=yes", "--quiet", "--"]);
    cmd
}

fn spawn_node(cmd: &mut Command, config_path: &Path, toml_content: &str, home: &Path) -> Child {
    std::fs::write(config_path, toml_content).expect("写入测试配置文件失败");
    cmd.arg(config_path)
        .env("HOME", home)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动 lancet-node 子进程失败")
}

struct NodeProcess {
    child: Child,
    sock_path: PathBuf,
}

impl NodeProcess {
    fn start_delegated(
        config_path: &Path,
        toml_content: &str,
        home: &Path,
        extra_envs: &[(&str, &str)],
    ) -> Self {
        let mut cmd = delegated();
        cmd.arg(BIN).envs(extra_envs.iter().copied());
        let child = spawn_node(&mut cmd, config_path, toml_content, home);
        Self::wait_ready(child, home, Duration::from_secs(15))
    }

    fn start(config_path: &Path, toml_content: &str, home: &Path) -> Self {
        let child = spawn_node(&mut Command::new(BIN), config_path, toml_content, home);
        Self::wait_ready(child, home, Duration::from_secs(10))
    }

    fn wait_ready(mut child: Child, home: &Path, timeout: Duration) -> Self {
        let sock_path = home.join(".lattice/nodes/testnode.sock");
        let deadline = Instant::now() + timeout;
        loop {
            match UnixStream::connect(&sock_path) {
                Ok(stream) => {
                    drop(stream);
                    return Self { child, sock_path };
                }
                Err(_) => {
                    if let Some(status) = child.try_wait().expect("检查子进程状态失败") {
                        let mut stderr = String::new();
                        if let Some(mut pipe) = child.stderr.take() {
                            let _ = pipe.read_to_string(&mut stderr);
                        }
                        panic!("节点提前退出（状态 {status}），标准错误：\n{stderr}");
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }

        let _ = child.kill();
        let _ = child.wait();
        panic!("在规定时间内未能连上套接字：{}", sock_path.display());
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn connect(&self) -> UnixStream {
        let stream = UnixStream::connect(&self.sock_path).expect("连接节点套接字失败");
        stream
            .set_read_timeout(Some(Duration::from_secs(25)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(25)))
            .unwrap();
        stream
    }
}

impl Drop for NodeProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn run_expect_failure(config_path: &Path, toml_content: &str, home: &Path) -> String {
    let child = spawn_node(&mut Command::new(BIN), config_path, toml_content, home);
    wait_child_expect_failure(child, Duration::from_secs(2))
}

fn wait_child_expect_failure(mut child: Child, timeout: Duration) -> String {
    // 有限等待：节点若意外启动成功会一直监听，不能让测试挂起。
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().expect("检查子进程状态失败") {
            assert!(!status.success(), "节点应当启动失败");
            let mut stderr = String::new();
            child
                .stderr
                .take()
                .expect("缺少标准错误管道")
                .read_to_string(&mut stderr)
                .expect("读取标准错误失败");
            return stderr;
        }
        thread::sleep(Duration::from_millis(20));
    }

    let _ = child.kill();
    let _ = child.wait();
    panic!("节点应当启动失败，却在规定时间内仍未退出");
}

fn send_only(stream: &mut UnixStream, request_id: u64, message: Request) {
    write_frame(
        stream,
        &Frame {
            request_id,
            message,
        },
    )
    .expect("发送请求帧失败");
}

fn read_reply(stream: &mut UnixStream) -> Frame<Response> {
    read_frame(stream)
        .expect("读取回复帧失败")
        .expect("期望收到回复帧，却遇到 EOF")
}

fn send_request(stream: &mut UnixStream, request_id: u64, message: Request) -> Frame<Response> {
    send_only(stream, request_id, message);
    let reply = read_reply(stream);
    assert_eq!(reply.request_id, request_id);
    reply
}

struct HelloInfo {
    version: ProtocolVersion,
    node_id: String,
    capabilities: Capabilities,
}

fn hello(stream: &mut UnixStream, request_id: u64) -> HelloInfo {
    let resp = send_request(
        stream,
        request_id,
        Request::Hello {
            supported_versions: vec![CXP_VERSION],
        },
    );
    match resp.message {
        Response::HelloOk {
            version,
            node_id,
            capabilities,
        } => HelloInfo {
            version,
            node_id,
            capabilities,
        },
        other => panic!("期望 HelloOk，实际为：{other:?}"),
    }
}

fn describe(stream: &mut UnixStream, id: u64) -> DescribeOk {
    match send_request(stream, id, Request::Describe).message {
        Response::DescribeOk(base) => base,
        other => panic!("期望节点目录，收到 {other:?}"),
    }
}

fn connect_ready(node: &NodeProcess) -> (UnixStream, CatalogDigest) {
    let mut stream = node.connect();
    let _ = hello(&mut stream, 1);
    let digest = describe(&mut stream, 2).catalog().digest().clone();
    (stream, digest)
}

fn id(name: &str) -> CallId {
    CallId {
        invocation_id: name.into(),
        ordinal: 0,
    }
}

fn request(
    call_id: CallId,
    digest: &CatalogDigest,
    handle: &str,
    method: &str,
    arguments: Value,
) -> Request {
    request_with_timeout(
        call_id,
        digest,
        handle,
        method,
        arguments,
        DEFAULT_TIMEOUT_MS,
    )
}

fn request_with_timeout(
    call_id: CallId,
    digest: &CatalogDigest,
    handle: &str,
    method: &str,
    arguments: Value,
    remaining_ms: u64,
) -> Request {
    Request::Execute {
        call_id,
        catalog_digest: digest.clone(),
        handle: handle.into(),
        method: method.into(),
        arguments,
        remaining_ms,
        output_limit: MAX_OUTPUT_LIMIT,
    }
}

fn query_receipt(stream: &mut UnixStream, req_id: u64, inv_id: &str) -> ReceiptLookup {
    match send_request(
        stream,
        req_id,
        Request::Receipt {
            call_id: id(inv_id),
        },
    )
    .message
    {
        Response::ReceiptResult { lookup } => lookup,
        other => panic!("期望回执，收到 {other:?}"),
    }
}

fn run_exec(stream: &mut UnixStream, req_id: u64, req: Request) -> ExecuteOutcome {
    match send_request(stream, req_id, req).message {
        Response::ExecuteResult { outcome } => outcome,
        other => panic!("期望执行结局，收到 {other:?}"),
    }
}

fn seam(from: &str, to: &str, direction: SeamDirection) -> Seam {
    Seam {
        from: from.to_owned(),
        to: to.to_owned(),
        direction,
        policy: SeamPolicy::Allow,
    }
}

#[test]
fn hello_describe_matches_config() {
    let (root, home) = temp_env();
    let app_dir = root.path().join("app");
    let lib_dir = root.path().join("lib");
    let docs_dir = root.path().join("docs");
    let state_dir = root.path().join("state");
    for d in [&app_dir, &lib_dir, &docs_dir] {
        std::fs::create_dir(d).expect("创建目录失败");
    }
    std::fs::create_dir(home.join(".rustup")).expect("创建合成 .rustup 工具目录失败");

    let config_path = root.path().join("node.toml");
    let toml_content = format!(
        r#"
[node]
name = "testnode"
state_dir = {state_dir:?}
receipt_retention_ms = 86400000

[[dir]]
name = "app"
path = {app_dir:?}
access = "write"

[[dir]]
name = "lib"
path = {lib_dir:?}
access = "read"

[[dir]]
name = "docs"
path = {docs_dir:?}
access = "read"

[[env]]
name = "dev"
mounts = ["app", "lib"]
tools = ["~/.rustup"]
egress = "crates"

[[egress]]
name = "crates"
hosts = ["index.crates.io", "static.crates.io"]

[[egress]]
name = "pypi"
hosts = ["pypi.org"]
"#,
        state_dir = state_dir.to_str().unwrap(),
        app_dir = app_dir.to_str().unwrap(),
        lib_dir = lib_dir.to_str().unwrap(),
        docs_dir = docs_dir.to_str().unwrap(),
    );

    let node = NodeProcess::start_delegated(&config_path, &toml_content, &home, &[]);
    let mut stream = node.connect();

    let hello = hello(&mut stream, 11);
    assert_eq!(hello.version, CXP_VERSION);

    assert_eq!(
        hello.capabilities,
        Capabilities {
            settle_grace_ms: 5_000,
            receipt_retention_ms: 86_400_000,
        }
    );
    assert!(
        uuid::Uuid::parse_str(&hello.node_id).is_ok(),
        "node_id 应能解析为 UUID：{}",
        hello.node_id
    );

    let reply = describe(&mut stream, 22);
    let catalog = reply.catalog();
    let environment_summary = catalog.environment_summary();
    let handles = environment_summary.handles();
    assert_eq!(catalog.private_paths(), [config_path, state_dir]);
    assert_eq!(
        handles.iter().map(|h| h.path.as_ref()).collect::<Vec<_>>(),
        [
            Some(&app_dir),
            Some(&lib_dir),
            Some(&docs_dir),
            None,
            None,
            None
        ]
    );
    assert!(catalog.records().iter().map(|r| r.name.as_str()).eq([
        "Entry",
        "SearchHit",
        "ProcOutput"
    ]));
    let mut ops = catalog
        .ops()
        .iter()
        .map(|op| ((op.handle_kind.as_str(), op.method.as_str()), op))
        .collect::<BTreeMap<_, _>>();
    let read = (["ReadDir", "WriteDir"].as_slice(), None);
    let write = (["WriteDir"].as_slice(), Some(EffectKind::Write));
    let exec = (["ExecEnv"].as_slice(), Some(EffectKind::Exec));
    for ((kinds, effect), method, params) in [
        (read, "read", "path missing_ok"),
        (read, "list", "path missing_ok"),
        (read, "search", "pattern glob"),
        (write, "write", "path content"),
        (write, "edit", "path old new all"),
        (exec, "run", "argv cwd check"),
        (exec, "pipe", "stages cwd check"),
    ] {
        for &kind in kinds {
            let op = ops
                .remove(&(kind, method))
                .unwrap_or_else(|| panic!("缺少 {kind}.{method}"));
            assert_eq!(op.effects, effect.as_slice(), "{kind}.{method}");
            assert!(
                op.docs.as_ref().is_some_and(|d| !d.is_empty()),
                "{kind}.{method}"
            );
            assert!(
                op.params
                    .iter()
                    .map(|p| p.name.as_str())
                    .eq(params.split_whitespace()),
                "{kind}.{method}"
            );
        }
    }
    assert!(ops.is_empty(), "意外的操作：{:?}", ops.keys());
    let names: Vec<&str> = handles.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(names, ["app", "lib", "docs", "dev", "crates", "pypi"]);

    for h in handles {
        match h.kind.as_str() {
            "ReadDir" => {
                assert_eq!(
                    h.modes,
                    vec![Mode::Read],
                    "只读目录句柄 {} 的 modes 应为 [Read]",
                    h.name
                );
                assert!(
                    h.effects.is_empty(),
                    "只读目录句柄 {} 的 effects 应为空",
                    h.name
                );
            }
            "WriteDir" => {
                assert_eq!(
                    h.modes,
                    vec![Mode::Read, Mode::ReadWrite],
                    "可写目录句柄 {} 的 modes 应为 [Read, ReadWrite]",
                    h.name
                );
                assert_eq!(
                    h.effects,
                    vec![EffectKind::Write],
                    "可写目录句柄 {} 的 effects 应为 [Write]",
                    h.name
                );
            }
            "ExecEnv" => {
                assert!(
                    h.modes.is_empty(),
                    "执行环境句柄 {} 的 modes 应为空",
                    h.name
                );
                assert_eq!(
                    h.effects,
                    vec![EffectKind::Exec],
                    "执行环境句柄 {} 的 effects 应为 [Exec]",
                    h.name
                );
            }
            _ => {
                assert!(h.modes.is_empty(), "未注入句柄 {} 的 modes 应为空", h.name);
                assert!(
                    h.effects.is_empty(),
                    "未注入句柄 {} 的 effects 应为空",
                    h.name
                );
            }
        }
    }

    assert_eq!(handles[0].kind, "WriteDir");
    assert_eq!(handles[0].attributes, BTreeMap::new());

    assert_eq!(handles[1].kind, "ReadDir");
    assert_eq!(handles[1].attributes, BTreeMap::new());

    assert_eq!(handles[2].kind, "ReadDir");
    assert_eq!(handles[2].attributes, BTreeMap::new());

    assert_eq!(handles[3].kind, "ExecEnv");
    let expanded_tool = home.join(".rustup").to_string_lossy().into_owned();
    assert_eq!(
        handles[3].attributes,
        BTreeMap::from([
            ("mounts".to_owned(), serde_json::json!(["app", "lib"])),
            ("tools".to_owned(), serde_json::json!([expanded_tool])),
        ])
    );

    assert_eq!(handles[4].kind, "Egress");
    assert_eq!(
        handles[4].attributes,
        BTreeMap::from([(
            "hosts".to_owned(),
            serde_json::json!(["index.crates.io", "static.crates.io"])
        )])
    );

    assert_eq!(handles[5].kind, "Egress");
    assert_eq!(
        handles[5].attributes,
        BTreeMap::from([("hosts".to_owned(), serde_json::json!(["pypi.org"]))])
    );

    let expected_seams = [
        seam("app", "dev", SeamDirection::Integrity),
        seam("app", "crates", SeamDirection::Confidentiality),
        seam("lib", "crates", SeamDirection::Confidentiality),
        seam("docs", "crates", SeamDirection::Confidentiality),
        seam("dev", "crates", SeamDirection::Confidentiality),
        seam("app", "pypi", SeamDirection::Confidentiality),
        seam("lib", "pypi", SeamDirection::Confidentiality),
        seam("docs", "pypi", SeamDirection::Confidentiality),
        seam("dev", "pypi", SeamDirection::Confidentiality),
    ];
    assert_eq!(environment_summary.seams(), &expected_seams);
}

#[test]
fn restart_preserves_identity_and_catalog() {
    let (root, home) = temp_env();
    let app_dir = root.path().join("app");
    let state_dir = root.path().join("state");
    std::fs::create_dir(&app_dir).expect("创建 app 失败");

    let config_path = root.path().join("node.toml");
    let toml_content = format!(
        r#"
[node]
name = "testnode"
state_dir = {state_dir:?}

[[dir]]
name = "app"
path = {app_dir:?}
access = "write"
"#,
        state_dir = state_dir.to_str().unwrap(),
        app_dir = app_dir.to_str().unwrap(),
    );

    let node_a = NodeProcess::start(&config_path, &toml_content, &home);
    let mut stream_a = node_a.connect();
    let hello_a = hello(&mut stream_a, 1);
    assert_eq!(
        hello_a.capabilities.receipt_retention_ms, 2_592_000_000,
        "默认回执保留期应为 30 天"
    );
    let digest_a = describe(&mut stream_a, 2).catalog().digest().clone();
    drop(stream_a);

    // 节点 A 运行期间启动节点 B，应因状态目录独占锁失败退出。
    let stderr_b = run_expect_failure(&config_path, &toml_content, &home);
    assert!(
        stderr_b.contains("正被另一个节点进程使用"),
        "节点 B 标准错误应说明状态目录被占用，实际为：\n{stderr_b}"
    );

    let lock = home.join(".lattice/nodes/testnode.lock");
    let sock = lock.with_extension("sock");
    use std::os::unix::fs::PermissionsExt as _;
    assert_eq!(lock.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(sock.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    for dir in [".lattice", ".lattice/nodes"] {
        assert_eq!(
            home.join(dir).metadata().unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    let other = toml_content.replace(
        state_dir.to_str().unwrap(),
        root.path().join("other").to_str().unwrap(),
    );
    let error = run_expect_failure(&root.path().join("second.toml"), &other, &home);
    assert!(error.contains("testnode.lock"), "{error}");
    assert_eq!(hello(&mut node_a.connect(), 1).node_id, hello_a.node_id);
    drop(node_a);
    assert!(lock.with_extension("sock").exists());

    let node_c = NodeProcess::start(&config_path, &toml_content, &home);
    let mut stream_c = node_c.connect();
    let hello_c = hello(&mut stream_c, 1);
    let digest_c = describe(&mut stream_c, 2).catalog().digest().clone();

    assert_eq!(
        hello_c.node_id, hello_a.node_id,
        "重启后 node_id 应保持不变"
    );
    assert_eq!(digest_c, digest_a, "重启后 catalog_digest 应保持不变");
    let persisted_id = std::fs::read(state_dir.join("node_id")).expect("读取 node_id 失败");
    let expected_id = format!(
        "{}\n",
        uuid::Uuid::parse_str(&hello_a.node_id)
            .expect("node_id 应为合法 UUID")
            .hyphenated()
    );
    assert_eq!(
        persisted_id,
        expected_id.as_bytes(),
        "node_id 文件应为一行小写带连字符的 UUID 并以换行结束"
    );
}

#[test]
fn digest_tracks_non_displayed_grants() {
    let (root, home) = temp_env();
    let app_dir = root.path().join("app");
    let state_dir = root.path().join("state");
    std::fs::create_dir(&app_dir).expect("创建 app 失败");

    let make_toml = |egress: &str| {
        format!(
            r#"
[node]
name = "testnode"
state_dir = {state_dir:?}

[[dir]]
name = "app"
path = {app_dir:?}
access = "write"

[[env]]
name = "dev"
mounts = ["app"]
egress = {egress:?}

[[egress]]
name = "crates"
hosts = ["index.crates.io"]

[[egress]]
name = "pypi"
hosts = ["pypi.org"]
"#,
            state_dir = state_dir.to_str().unwrap(),
            app_dir = app_dir.to_str().unwrap(),
        )
    };

    let config_path = root.path().join("node.toml");
    let node_a = NodeProcess::start_delegated(&config_path, &make_toml("crates"), &home, &[]);
    let mut stream_a = node_a.connect();
    let hello_a = hello(&mut stream_a, 1);
    let catalog_a = describe(&mut stream_a, 2).catalog().clone();
    drop(stream_a);
    drop(node_a);

    let node_b = NodeProcess::start_delegated(&config_path, &make_toml("pypi"), &home, &[]);
    let mut stream_b = node_b.connect();
    let hello_b = hello(&mut stream_b, 1);
    let catalog_b = describe(&mut stream_b, 2).catalog().clone();

    assert_eq!(
        hello_a.node_id, hello_b.node_id,
        "同状态目录重启后 node_id 应相同"
    );
    assert_eq!(
        catalog_a.environment_summary(),
        catalog_b.environment_summary(),
        "两者的 environment_summary 应一致"
    );
    assert_eq!(catalog_a.ops(), catalog_b.ops());
    assert_ne!(
        catalog_a.digest(),
        catalog_b.digest(),
        "env.egress 变化未出现在环境简述中，但必须改变 catalog_digest"
    );
}

#[test]
fn startup_rejects_overlapping_dirs() {
    let (root, home) = temp_env();
    let x_dir = root.path().join("x");
    let dir_a = x_dir.join("a");
    let dir_sub = dir_a.join("sub");
    let dir_ab = x_dir.join("ab");
    let dir_link = x_dir.join("link_to_a");
    for d in [&x_dir, &dir_a, &dir_sub, &dir_ab] {
        std::fs::create_dir(d).expect("创建目录失败");
    }
    std::os::unix::fs::symlink(&dir_a, &dir_link).expect("创建符号链接失败");

    let cases = [
        ("nested", "outer", &dir_a, "inner", &dir_sub),
        ("symlink", "orig", &dir_a, "alias", &dir_link),
    ];

    for (case_name, name_1, path_1, name_2, path_2) in cases {
        let state_dir = root.path().join(format!("state-{case_name}"));
        let config_path = root.path().join(format!("{case_name}.toml"));
        let toml_content = format!(
            r#"
[node]
name = "testnode"
state_dir = {state_dir:?}

[[dir]]
name = {name_1:?}
path = {path_1:?}
access = "read"

[[dir]]
name = {name_2:?}
path = {path_2:?}
access = "write"
"#,
            state_dir = state_dir.to_str().unwrap(),
            path_1 = path_1.to_str().unwrap(),
            path_2 = path_2.to_str().unwrap(),
        );
        let stderr = run_expect_failure(&config_path, &toml_content, &home);
        assert!(
            stderr.contains("工作目录互不重叠")
                && stderr.contains(name_1)
                && stderr.contains(name_2),
            "用例 `{case_name}` 应报规则与两个目录名，实际标准错误：\n{stderr}"
        );
    }

    // 同前缀但分量不同的目录（x/a 与 x/ab）不重叠，应正常启动。
    let state_ok = root.path().join("state-ok");
    let cfg_ok = root.path().join("ok.toml");
    let toml_ok = format!(
        r#"
[node]
name = "testnode"
state_dir = {state_dir:?}

[[dir]]
name = "a"
path = {dir_a:?}
access = "write"

[[dir]]
name = "ab"
path = {dir_ab:?}
access = "read"
"#,
        state_dir = state_ok.to_str().unwrap(),
        dir_a = dir_a.to_str().unwrap(),
        dir_ab = dir_ab.to_str().unwrap(),
    );
    let node = NodeProcess::start(&cfg_ok, &toml_ok, &home);
    let mut stream = node.connect();
    let _ = hello(&mut stream, 1);
}

#[test]
fn startup_keeps_config_and_state_outside_dirs() {
    let (root, home) = temp_env();
    let app_dir = root.path().join("app");
    std::fs::create_dir(&app_dir).expect("创建 app 失败");

    // 情形 1：配置文件位于工作目录内。
    let cfg_inside = app_dir.join("node.toml");
    let state_outside = root.path().join("state-outside");
    let err_cfg = run_expect_failure(
        &cfg_inside,
        &format!(
            r#"
[node]
name = "testnode"
state_dir = {state_dir:?}

[[dir]]
name = "app"
path = {app_dir:?}
access = "write"
"#,
            state_dir = state_outside.to_str().unwrap(),
            app_dir = app_dir.to_str().unwrap(),
        ),
        &home,
    );
    let real_cfg_inside = std::fs::canonicalize(&cfg_inside).expect("规范化配置文件路径失败");
    assert!(
        err_cfg.contains("节点配置文件与节点状态目录在所有工作目录之外")
            && err_cfg.contains(real_cfg_inside.to_str().unwrap())
            && err_cfg.contains("app"),
        "应报规则、违规配置文件真实路径与目录名，实际标准错误：\n{err_cfg}"
    );

    // 情形 2：state_dir 指向工作目录内尚不存在的路径，失败后该路径仍不得存在。
    let cfg_outside = root.path().join("node.toml");
    let state_inside = app_dir.join("nested-state");
    let err_state = run_expect_failure(
        &cfg_outside,
        &format!(
            r#"
[node]
name = "testnode"
state_dir = {state_dir:?}

[[dir]]
name = "app"
path = {app_dir:?}
access = "write"
"#,
            state_dir = state_inside.to_str().unwrap(),
            app_dir = app_dir.to_str().unwrap(),
        ),
        &home,
    );
    let real_state_inside = std::fs::canonicalize(&app_dir)
        .expect("规范化工作目录路径失败")
        .join("nested-state");
    assert!(
        err_state.contains("节点配置文件与节点状态目录在所有工作目录之外")
            && err_state.contains(real_state_inside.to_str().unwrap())
            && err_state.contains("app"),
        "应报规则、违规状态目录真实路径与目录名，实际标准错误：\n{err_state}"
    );
    assert!(
        !state_inside.exists(),
        "启动校验失败后，尚不存在的 state_dir 不应被创建"
    );

    // 情形 3：把已存在的状态目录本身授为可写工作目录，启动报错。
    let existing_state = root.path().join("existing-state");
    let state_calls = existing_state.join("calls");
    std::fs::create_dir_all(&state_calls).expect("创建状态目录与 calls 失败");
    let cfg_state_self = root.path().join("state-self.toml");
    let err_state_self = run_expect_failure(
        &cfg_state_self,
        &format!(
            r#"
[node]
name = "testnode"
state_dir = {state_dir:?}

[[dir]]
name = "st"
path = {state_dir:?}
access = "write"
"#,
            state_dir = existing_state.to_str().unwrap(),
        ),
        &home,
    );
    assert!(
        err_state_self.contains("可写工作目录不能是节点状态目录或其子目录")
            && err_state_self.contains("st"),
        "状态目录本身授为可写工作目录应报启动校验失败，实际标准错误：\n{err_state_self}"
    );

    // 情形 4：把状态目录的子目录（如 state_dir/calls）授为可写工作目录，启动报错。
    let cfg_state_sub = root.path().join("state-sub.toml");
    let err_state_sub = run_expect_failure(
        &cfg_state_sub,
        &format!(
            r#"
[node]
name = "testnode"
state_dir = {state_dir:?}

[[dir]]
name = "calls_dir"
path = {calls_dir:?}
access = "write"
"#,
            state_dir = existing_state.to_str().unwrap(),
            calls_dir = state_calls.to_str().unwrap(),
        ),
        &home,
    );
    assert!(
        err_state_sub.contains("可写工作目录不能是节点状态目录或其子目录")
            && err_state_sub.contains("calls_dir"),
        "状态目录子目录授为可写工作目录应报启动校验失败，实际标准错误：\n{err_state_sub}"
    );
}

#[test]
fn startup_allows_writable_dir_on_different_filesystem() {
    let (xfs_root, home) = temp_env();
    let shm_root = tempfile::Builder::new()
        .prefix("ln-")
        .tempdir_in("/dev/shm")
        .expect("在 /dev/shm 创建临时目录失败");

    let shm_dir = shm_root.path().join("dir");
    let xfs_dir = xfs_root.path().join("dir");
    std::fs::create_dir(&shm_dir).expect("创建 shm dir 失败");
    std::fs::create_dir(&xfs_dir).expect("创建 xfs dir 失败");

    // 情形 1：可写目录在 /dev/shm，状态目录在 /tmp（不同文件系统且无 reflink）。
    let state_1 = xfs_root.path().join("state-1");
    let cfg_1 = xfs_root.path().join("cross-1.toml");
    let toml_1 = format!(
        r#"
[node]
name = "testnode"
state_dir = {state_dir:?}

[[dir]]
name = "app"
path = {shm_dir:?}
access = "write"
"#,
        state_dir = state_1.to_str().unwrap(),
        shm_dir = shm_dir.to_str().unwrap(),
    );
    let node_1 = NodeProcess::start(&cfg_1, &toml_1, &home);
    let mut s1 = node_1.connect();
    let _ = hello(&mut s1, 1);
    let digest_1 = describe(&mut s1, 2).catalog().digest().clone();
    let write_resp = send_request(
        &mut s1,
        3,
        request(
            id("cross"),
            &digest_1,
            "app",
            "write",
            json!({"path":"hi.txt","content":"ok"}),
        ),
    );
    assert!(
        matches!(
            write_resp.message,
            Response::ExecuteResult {
                outcome: lattice_cxp::ExecuteOutcome::Succeeded { .. }
            }
        ),
        "跨文件系统可写目录应能正常写入：{:?}",
        write_resp.message
    );
    assert_eq!(
        std::fs::read_to_string(shm_dir.join("hi.txt")).expect("读取跨文件系统写入结果失败"),
        "ok"
    );

    drop(node_1);
    // 情形 2：状态目录在 /dev/shm，可写目录在 /tmp。
    let state_2 = shm_root.path().join("state-2");
    let cfg_2 = xfs_root.path().join("cross-2.toml");
    let toml_2 = format!(
        r#"
[node]
name = "testnode"
state_dir = {state_dir:?}

[[dir]]
name = "app"
path = {xfs_dir:?}
access = "write"
"#,
        state_dir = state_2.to_str().unwrap(),
        xfs_dir = xfs_dir.to_str().unwrap(),
    );
    let node_2 = NodeProcess::start(&cfg_2, &toml_2, &home);
    let mut s2 = node_2.connect();
    let _ = hello(&mut s2, 1);
}

#[test]
fn connection_requires_hello() {
    let (root, home) = temp_env();
    let state_dir = root.path().join("state");

    let config_path = root.path().join("node.toml");
    let toml_content = format!(
        r#"
[node]
name = "testnode"
state_dir = {state_dir:?}
"#,
        state_dir = state_dir.to_str().unwrap(),
    );

    let node = NodeProcess::start(&config_path, &toml_content, &home);

    // 1. 未握手先发 describe：连接被关闭、无回复。
    let mut s1 = node.connect();
    send_only(&mut s1, 1, Request::Describe);
    let r1: Option<Frame<Response>> = read_frame(&mut s1).expect("读取 s1 失败");
    assert!(r1.is_none(), "未握手先发 describe 应直接关闭连接且无回复");

    let mut unsupported = node.connect();
    let response = send_request(
        &mut unsupported,
        1,
        Request::Hello {
            supported_versions: vec![ProtocolVersion(9)],
        },
    );
    assert_eq!(
        response.message,
        Response::HelloUnsupported {
            supported_versions: vec![ProtocolVersion(2)]
        }
    );
    assert!(
        read_frame::<_, Response>(&mut unsupported)
            .unwrap()
            .is_none()
    );
    let mut connected = node.connect();
    let msg = Request::Hello {
        supported_versions: vec![ProtocolVersion(9), ProtocolVersion(2)],
    };
    assert!(matches!(
        send_request(&mut connected, 1, msg.clone()).message,
        Response::HelloOk {
            version: ProtocolVersion(2),
            ..
        }
    ));
    send_only(&mut connected, 2, msg);
    assert!(read_frame::<_, Response>(&mut connected).unwrap().is_none());
}

#[test]
fn startup_rejects_unknown_references() {
    let (root, home) = temp_env();
    let app_dir = root.path().join("app");
    std::fs::create_dir(&app_dir).expect("创建 app 失败");

    // 情形 1：env.mounts 引用不存在的目录名。
    let cfg_bad_mount = root.path().join("bad-mount.toml");
    let state_1 = root.path().join("state-1");
    let err_mount = run_expect_failure(
        &cfg_bad_mount,
        &format!(
            r#"
[node]
name = "testnode"
state_dir = {state_dir:?}

[[dir]]
name = "app"
path = {app_dir:?}
access = "write"

[[env]]
name = "dev"
mounts = ["missing_dir"]
"#,
            state_dir = state_1.to_str().unwrap(),
            app_dir = app_dir.to_str().unwrap(),
        ),
        &home,
    );
    assert!(
        err_mount.contains("dev") && err_mount.contains("missing_dir"),
        "应写明条目名与引用名，实际标准错误：\n{err_mount}"
    );

    // 情形 2：env.egress 引用不存在的出口名。
    let cfg_bad_egress = root.path().join("bad-egress.toml");
    let state_2 = root.path().join("state-2");
    let err_egress = run_expect_failure(
        &cfg_bad_egress,
        &format!(
            r#"
[node]
name = "testnode"
state_dir = {state_dir:?}

[[dir]]
name = "app"
path = {app_dir:?}
access = "write"

[[env]]
name = "runner"
mounts = ["app"]
egress = "missing_egress"
"#,
            state_dir = state_2.to_str().unwrap(),
            app_dir = app_dir.to_str().unwrap(),
        ),
        &home,
    );
    assert!(
        err_egress.contains("runner") && err_egress.contains("missing_egress"),
        "应写明条目名与引用名，实际标准错误：\n{err_egress}"
    );
}

#[test]
fn startup_rejects_invalid_handle_names() {
    let (root, home) = temp_env();
    let ro_dir = root.path().join("ro");
    std::fs::create_dir(&ro_dir).expect("创建 ro 失败");

    let duplicate = format!(
        "[node]\nname='testnode'\nstate_dir={:?}\n[[env]]\nname='same'\n[[egress]]\nname='same'\nhosts=[]",
        root.path().join("state")
    );
    assert!(run_expect_failure(&root.path().join("bad.toml"), &duplicate, &home).contains("重复"));
    let invalid_cases = [
        ("dir_1abc", "dir", "1abc"),
        ("dir_spaces", "dir", " app "),
        ("env_keyword", "env", "for"),
        ("egress_bad", "egress", "a-b"),
    ];

    for (case_name, table, bad_name) in invalid_cases {
        let state_dir = root.path().join(format!("state-{case_name}"));
        let config_path = root.path().join(format!("{case_name}.toml"));
        let extra = match table {
            "dir" => format!(
                "[[dir]]\nname = {bad_name:?}\npath = {ro_dir:?}\naccess = \"read\"\n",
                ro_dir = ro_dir.to_str().unwrap(),
            ),
            "env" => format!("[[env]]\nname = {bad_name:?}\n"),
            "egress" => format!("[[egress]]\nname = {bad_name:?}\nhosts = [\"example.com\"]\n"),
            _ => unreachable!(),
        };
        let toml_content = format!(
            "[node]\nname = \"testnode\"\nstate_dir = {state_dir:?}\n\n{extra}",
            state_dir = state_dir.to_str().unwrap(),
        );
        let stderr = run_expect_failure(&config_path, &toml_content, &home);
        assert!(
            stderr.contains(bad_name) && stderr.contains(table),
            "用例 `{case_name}` 报错应写明表 `{table}` 与条目名 `{bad_name}`，实际标准错误：\n{stderr}"
        );
    }
}

#[path = "node/calls.rs"]
mod calls;
#[path = "node/exec_env.rs"]
mod exec_env;
#[path = "node/writable.rs"]
mod writable;

struct Workspace {
    root: TempDir,
    home: PathBuf,
    work: PathBuf,
}
impl Workspace {
    fn new() -> Self {
        let (root, home) = temp_env();
        let work = root.path().join("work");
        std::fs::create_dir(&work).unwrap();
        Self { root, home, work }
    }
    fn start(&self, settings: &str, dir_settings: &str) -> NodeProcess {
        let config = format!(
            "[node]\nname='testnode'\nstate_dir={:?}\n{settings}\n[[dir]]\nname='work'\npath={:?}\naccess='write'\n{dir_settings}",
            self.root.path().join("state"),
            self.work
        );
        NodeProcess::start(&self.root.path().join("node.toml"), &config, &self.home)
    }
    fn skill(&self, folder: &str, text: &str) -> PathBuf {
        let dir = self.work.join(folder);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("SKILL.md");
        std::fs::write(&file, text).unwrap();
        file
    }
}

#[test]
fn describes_live_skills_without_changing_digest() {
    let ws = Workspace::new();
    let node = ws.start("", "");
    let (mut stream, digest) = connect_ready(&node);
    ws.skill("root", "---\nname: root\ndescription: 根\n---");
    let file = ws.skill(
        ".agents/skills/-a--",
        "\u{feff}---\r\nname: -a--\r\ndescription: >-\r\n  one\r\n  two\r\n---\r\n正文",
    );
    assert_eq!(
        describe(&mut stream, 3).skills(),
        [SkillEntry {
            name: "-a--".into(),
            description: "one two".into(),
            handle: "work".into(),
            path: ".agents/skills/-a--/SKILL.md".into()
        }]
    );
    std::fs::write(&file, "---\nname: -a--\ndescription: 更新\n---").unwrap();
    assert_eq!(describe(&mut stream, 4).skills()[0].description, "更新");
    std::fs::remove_file(file).unwrap();
    assert!(describe(&mut stream, 5).skills().is_empty());
    drop(node);
    let node = ws.start("", "skills=true");
    let (mut stream, updated) = connect_ready(&node);
    assert_eq!(digest, updated);
    assert_eq!(describe(&mut stream, 3).skills()[0].path, "root/SKILL.md");
}

#[test]
fn skips_bad_skills_with_diagnostics() {
    let ws = Workspace::new();
    let mut node = ws.start("", "skills=true");
    let (mut stream, _) = connect_ready(&node);
    std::fs::create_dir(ws.work.join("empty")).unwrap();
    std::fs::create_dir_all(ws.work.join("bad-file/SKILL.md")).unwrap();
    std::fs::create_dir(ws.work.join(".agents")).unwrap();
    std::fs::write(ws.work.join(".agents/skills"), "x").unwrap();
    let invalid = [
        ("bad", "name: other\ndescription: x"),
        ("missing", "name: missing"),
        ("invalid", "name: ["),
        ("Bad", "name: Bad\ndescription: x"),
        ("blank", "name: blank\ndescription: '  '"),
    ];
    for (folder, header) in invalid {
        ws.skill(folder, &format!("---\n{header}\n---"));
    }
    assert!(describe(&mut stream, 3).skills().is_empty());
    let mut pipe = node.child.stderr.take().unwrap();
    drop(node);
    let mut log = String::new();
    pipe.read_to_string(&mut log).unwrap();
    for name in invalid.iter().map(|(name, _)| *name).chain(["bad-file"]) {
        assert!(
            log.contains(&format!("警告：跳过技能 {name}/SKILL.md")),
            "{log}"
        );
    }
    assert!(log.contains(".agents/skills"));
    assert!(!log.contains("empty"));
}

#[test]
fn sends_complete_oversized_skill_index() {
    let ws = Workspace::new();
    for i in 0..6 {
        ws.skill(
            &format!("s{i}"),
            &format!("---\nname: s{i}\ndescription: {}\n---", "文".repeat(1024)),
        );
    }
    let node = ws.start("", "skills=true");
    let mut stream = node.connect();
    hello(&mut stream, 1);
    send_only(&mut stream, 2, Request::Describe);
    let frame = read_frame::<_, Value>(&mut stream).unwrap().unwrap();
    let skills = &frame.message["skills"];
    assert_eq!(skills.as_array().unwrap().len(), 6);
    assert!(serde_json::to_vec(skills).unwrap().len() > 16_384);
}

#[test]
fn socket_mode_is_0600_even_under_permissive_umask() {
    use std::os::unix::fs::PermissionsExt as _;

    let (root, real_home) = temp_env();
    // HOME 之上存在符号链接父目录时仍应正常工作。
    let home = root.path().join("home-link");
    std::os::unix::fs::symlink(&real_home, &home).expect("创建 HOME 符号链接失败");
    let app_dir = root.path().join("app");
    let state_dir = root.path().join("state");
    std::fs::create_dir(&app_dir).expect("创建 app 失败");

    let config_path = root.path().join("node.toml");
    let toml_content = format!(
        r#"
[node]
name = "testnode"
state_dir = {state_dir:?}

[[dir]]
name = "app"
path = {app_dir:?}
access = "read"
"#,
        state_dir = state_dir.to_str().unwrap(),
        app_dir = app_dir.to_str().unwrap(),
    );

    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", r#"umask 0000 && exec "$@""#, "sh", BIN]);
    let child = spawn_node(&mut cmd, &config_path, &toml_content, &home);
    let node = NodeProcess::wait_ready(child, &home, Duration::from_secs(10));

    let sock = home.join(".lattice/nodes/testnode.sock");
    let lock = home.join(".lattice/nodes/testnode.lock");
    assert_eq!(
        sock.metadata().unwrap().permissions().mode() & 0o777,
        0o600,
        "宽松 umask 下套接字权限也必须为 0600"
    );
    assert_eq!(
        lock.metadata().unwrap().permissions().mode() & 0o777,
        0o600,
        "宽松 umask 下锁文件权限也必须为 0600"
    );
    for dir in [
        home.join(".lattice"),
        home.join(".lattice/nodes"),
        state_dir,
    ] {
        assert_eq!(
            dir.metadata().unwrap().permissions().mode() & 0o777,
            0o700,
            "私有目录 {} 权限必须为 0700",
            dir.display()
        );
    }

    let mut stream = node.connect();
    hello(&mut stream, 1);
    let _ = describe(&mut stream, 2);
}

#[test]
fn rejects_insecure_or_symlink_private_dirs() {
    use std::os::unix::fs::PermissionsExt as _;

    let make_case = || {
        let (root, home) = temp_env();
        let app_dir = root.path().join("app");
        let state_dir = root.path().join("state");
        std::fs::create_dir(&app_dir).expect("创建 app 失败");
        let config_path = root.path().join("node.toml");
        let toml_content = format!(
            r#"
[node]
name = "testnode"
state_dir = {state_dir:?}

[[dir]]
name = "app"
path = {app_dir:?}
access = "read"
"#,
            state_dir = state_dir.to_str().unwrap(),
            app_dir = app_dir.to_str().unwrap(),
        );
        (root, home, state_dir, config_path, toml_content)
    };

    // 1. 预先存在的 .lattice 权限为 0755。
    {
        let (_root, home, _state_dir, config_path, toml_content) = make_case();
        let lattice_dir = home.join(".lattice");
        std::fs::create_dir(&lattice_dir).unwrap();
        std::fs::set_permissions(&lattice_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let stderr = run_expect_failure(&config_path, &toml_content, &home);
        assert!(
            stderr.contains(".lattice") && stderr.contains("0700"),
            "应指明 .lattice 路径与 0700 要求，实际为：\n{stderr}"
        );
    }

    // 2. 预先存在的 .lattice/nodes 权限为 0755。
    {
        let (_root, home, _state_dir, config_path, toml_content) = make_case();
        let lattice_dir = home.join(".lattice");
        let nodes_dir = lattice_dir.join("nodes");
        std::fs::create_dir(&lattice_dir).unwrap();
        std::fs::set_permissions(&lattice_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir(&nodes_dir).unwrap();
        std::fs::set_permissions(&nodes_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let stderr = run_expect_failure(&config_path, &toml_content, &home);
        assert!(
            stderr.contains("nodes") && stderr.contains("0700"),
            "应指明 .lattice/nodes 路径与 0700 要求，实际为：\n{stderr}"
        );
    }

    // 3. .lattice 为符号链接。
    {
        let (root, home, _state_dir, config_path, toml_content) = make_case();
        let target = root.path().join("real-lattice");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&target, home.join(".lattice")).unwrap();
        let stderr = run_expect_failure(&config_path, &toml_content, &home);
        assert!(
            stderr.contains("符号链接"),
            "应拒绝符号链接 .lattice，实际为：\n{stderr}"
        );
    }

    // 4. .lattice/nodes 为符号链接。
    {
        let (root, home, _state_dir, config_path, toml_content) = make_case();
        let lattice_dir = home.join(".lattice");
        std::fs::create_dir(&lattice_dir).unwrap();
        std::fs::set_permissions(&lattice_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let target = root.path().join("real-nodes");
        std::fs::create_dir(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&target, lattice_dir.join("nodes")).unwrap();
        let stderr = run_expect_failure(&config_path, &toml_content, &home);
        assert!(
            stderr.contains("符号链接"),
            "应拒绝符号链接 .lattice/nodes，实际为：\n{stderr}"
        );
    }

    // 5. state_dir 权限为 0755。
    {
        let (_root, home, state_dir, config_path, toml_content) = make_case();
        std::fs::create_dir(&state_dir).unwrap();
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        let stderr = run_expect_failure(&config_path, &toml_content, &home);
        assert!(
            stderr.contains("0700"),
            "应拒绝权限为 0755 的 state_dir，实际为：\n{stderr}"
        );
    }

    // 6. .lattice/nodes 为普通文件而非目录。
    {
        let (_root, home, _state_dir, config_path, toml_content) = make_case();
        let lattice_dir = home.join(".lattice");
        std::fs::create_dir(&lattice_dir).unwrap();
        std::fs::set_permissions(&lattice_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(lattice_dir.join("nodes"), b"not a dir").unwrap();
        let stderr = run_expect_failure(&config_path, &toml_content, &home);
        assert!(
            stderr.contains("不是目录"),
            "应拒绝非目录的 .lattice/nodes，实际为：\n{stderr}"
        );
    }
}
