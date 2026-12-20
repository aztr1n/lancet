// Copyright 2026 Ast Rin
// SPDX-License-Identifier: Apache-2.0

//! 安装脚本经真实 tar、SHA-256 与构建出的两个二进制运行；下载和 systemctl 留在隔离夹具内。

use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;

const NODE_BIN: &str = env!("CARGO_BIN_EXE_lancet-node");
const INIT_BIN: &str = env!("CARGO_BIN_EXE_lancet-init");
const BINARIES: [&str; 2] = ["lancet-node", "lancet-init"];
const ARCHIVE: &str = "lancet-nightly-x86_64-unknown-linux-gnu.tar.gz";

const FAKE_CURL: &str = r#"#!/bin/sh
set -eu
output=
url=
while [ "$#" -gt 0 ]; do
    case "$1" in
        --output|-o) output=$2; shift 2 ;;
        --retry|--connect-timeout|--max-time|--proto) shift 2 ;;
        -*) shift ;;
        *) url=$1; shift ;;
    esac
done
case "$url" in
    https://github.com/aztr1n/lancet/releases/download/nightly/*) ;;
    *) printf '未知下载地址：%s\n' "$url" >&2; exit 99 ;;
esac
printf '%s\n' "$url" >> "$FIXTURE_ROOT/download.log"
if [ "${DOWNLOAD_MODE:-}" = failed ]; then exit 22; fi
file=${url##*/}
cp "$FIXTURE_ROOT/release/$file" "$output"
case "${DOWNLOAD_MODE:-}:$file" in
    corrupt:*.tar.gz) printf '损坏\n' >> "$output" ;;
    missing:SHA256SUMS) sed -i '/lancet-init$/d' "$output" ;;
esac
"#;

const FAKE_SYSTEMCTL: &str = r#"#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$FIXTURE_ROOT/systemctl.log"
case "$*" in
    '--user show-environment') exit "${MANAGER_EXIT:-0}" ;;
    '--user daemon-reload') exit "${RELOAD_EXIT:-0}" ;;
    '--user list-units lancet-node@*.service --state=active,activating,reloading --plain --no-legend --no-pager')
        if [ -n "${RUNNING_UNITS:-}" ]; then
            printf '%s\n' "$RUNNING_UNITS"
        fi
        exit 0
        ;;
    '--user restart '*) exit "${RESTART_EXIT:-0}" ;;
    *) printf '未知 systemctl 参数：%s\n' "$*" >&2; exit 99 ;;
esac
"#;

const FAKE_MV_FAIL_SECOND: &str = r#"#!/bin/sh
set -eu
count=0
if [ -f "$FIXTURE_ROOT/mv.count" ]; then
    count=$(cat "$FIXTURE_ROOT/mv.count")
fi
count=$((count + 1))
printf '%s\n' "$count" > "$FIXTURE_ROOT/mv.count"
if [ "$count" -eq 2 ] && [ "${MV_MODE:-}" = term ]; then
    kill -TERM "$PPID"
    exit 143
fi
if [ "$count" -eq 2 ]; then
    printf '模拟替换 lancet-node 失败\n' >&2
    exit 1
fi
exec "$REAL_MV" "$@"
"#;

struct InstallRig {
    _root: TempDir,
    root_path: PathBuf,
    script: PathBuf,
    home: PathBuf,
    xdg_config: PathBuf,
    tools: PathBuf,
    tmp: PathBuf,
    release: PathBuf,
}

impl InstallRig {
    fn new() -> Self {
        let root = TempDir::new().expect("创建测试根目录失败");
        let root_path = root.path().to_path_buf();
        let home = root_path.join("home");
        let xdg_config = root_path.join("xdg-config");
        let tools = root_path.join("tools");
        let tmp = root_path.join("tmp");
        let release = root_path.join("release");
        for dir in [&home, &xdg_config, &tools, &tmp, &release] {
            fs::create_dir_all(dir).expect("创建夹具目录失败");
        }
        fs::copy(NODE_BIN, release.join("lancet-node")).expect("复制 lancet-node 失败");
        fs::copy(INIT_BIN, release.join("lancet-init")).expect("复制 lancet-init 失败");
        pack_release(&release);

        write_exec(&tools.join("curl"), FAKE_CURL);
        write_exec(&tools.join("systemctl"), FAKE_SYSTEMCTL);

        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let script = manifest_dir
            .parent()
            .and_then(Path::parent)
            .expect("定位仓库根目录失败")
            .join("install.sh");

        Self {
            _root: root,
            root_path,
            script,
            home,
            xdg_config,
            tools,
            tmp,
            release,
        }
    }

    fn run_install(&self, extra_envs: &[(&str, &str)], extra_path_prefix: Option<&Path>) -> Output {
        let mut path = format!("{}:/usr/bin:/bin", self.tools.display());
        if let Some(prefix) = extra_path_prefix {
            path = format!("{}:{path}", prefix.display());
        }
        let mut cmd = Command::new("/bin/sh");
        cmd.arg(&self.script)
            .env_clear()
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("TMPDIR", &self.tmp)
            .env("FIXTURE_ROOT", &self.root_path)
            .env("PATH", path);
        for &(k, v) in extra_envs {
            cmd.env(k, v);
        }
        cmd.output().expect("执行 install.sh 失败")
    }

    fn read_log(&self, name: &str) -> String {
        fs::read_to_string(self.root_path.join(name)).unwrap_or_default()
    }

    fn clear_logs(&self) {
        for name in ["download.log", "systemctl.log", "mv.count"] {
            let _ = fs::remove_file(self.root_path.join(name));
        }
    }

    fn seed_existing(&self, install_dir: &Path, node_bytes: &[u8], init_bytes: &[u8]) {
        fs::create_dir_all(install_dir).expect("创建旧安装目录失败");
        fs::write(install_dir.join("lancet-node"), node_bytes).expect("写入旧 lancet-node 失败");
        fs::write(install_dir.join("lancet-init"), init_bytes).expect("写入旧 lancet-init 失败");
        for bin in BINARIES {
            fs::set_permissions(install_dir.join(bin), fs::Permissions::from_mode(0o755))
                .expect("设置旧二进制权限失败");
        }
    }
}

fn write_exec(path: &Path, contents: &str) {
    fs::write(path, contents).expect("写入夹具脚本失败");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("设置夹具脚本权限失败");
}

fn pack_release(release: &Path) {
    // 测试打包只求速度，避免占用过多时间。
    let status = Command::new("/bin/sh")
        .current_dir(release)
        .args([
            "-c",
            "archive=$1; shift; tar -cf - \"$@\" | gzip -1 > \"$archive\" && sha256sum \"$@\" \"$archive\" > SHA256SUMS",
            "fixture",
            ARCHIVE,
        ])
        .args(BINARIES)
        .status()
        .expect("打包测试安装包失败");
    assert!(status.success(), "打包测试安装包失败：{status}");
}

fn find_real_mv() -> PathBuf {
    for candidate in ["/usr/bin/mv", "/bin/mv"] {
        let p = Path::new(candidate);
        if p.is_file() {
            return p.to_path_buf();
        }
    }
    panic!("未找到系统 mv 命令");
}

fn stdout_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn cli_help_and_version_flags() {
    for flag in ["--help", "-h"] {
        let out = Command::new(NODE_BIN)
            .arg(flag)
            .output()
            .expect("运行 lancet-node 帮助选项失败");
        assert!(
            out.status.success(),
            "{flag} 应退出 0：{}",
            stderr_str(&out)
        );
        assert!(
            stdout_str(&out).contains("用法：lancet-node <配置文件路径>"),
            "{flag} 输出应包含用法：{:?}",
            stdout_str(&out)
        );
    }

    for flag in ["--version", "-V"] {
        let out = Command::new(NODE_BIN)
            .arg(flag)
            .output()
            .expect("运行 lancet-node 版本选项失败");
        assert!(
            out.status.success(),
            "{flag} 应退出 0：{}",
            stderr_str(&out)
        );
        assert!(
            stdout_str(&out).contains("lancet-node "),
            "{flag} 输出应包含版本：{:?}",
            stdout_str(&out)
        );
    }

    for args in [vec![], vec!["a.toml", "b.toml"]] {
        let out = Command::new(NODE_BIN)
            .args(&args)
            .output()
            .expect("运行 lancet-node 参数错误用例失败");
        assert!(!out.status.success(), "参数 {args:?} 应退出非 0");
        assert!(
            stderr_str(&out).contains("用法：lancet-node <配置文件路径>"),
            "参数 {args:?} 报错应包含用法：{:?}",
            stderr_str(&out)
        );
    }
}

#[test]
fn install_script_installs_unit_upgrades_and_restarts_deduped_instances() {
    let rig = InstallRig::new();
    let shadow_dir = rig.root_path.join("shadow");
    fs::create_dir(&shadow_dir).expect("创建遮蔽目录失败");
    write_exec(&shadow_dir.join("lancet-node"), "#!/bin/sh\nexit 0\n");

    // 首次安装：验证下载 URL、产物字节与权限、模板单元、无实例提示与 PATH 遮蔽提示。
    let first = rig.run_install(&[], Some(&shadow_dir));
    assert!(
        first.status.success(),
        "首次安装应成功，stderr：\n{}",
        stderr_str(&first)
    );
    let dl_log = rig.read_log("download.log");
    assert_eq!(
        dl_log.lines().collect::<Vec<_>>(),
        [
            "https://github.com/aztr1n/lancet/releases/download/nightly/lancet-nightly-x86_64-unknown-linux-gnu.tar.gz",
            "https://github.com/aztr1n/lancet/releases/download/nightly/SHA256SUMS",
        ]
    );

    let install_dir = rig.home.join(".local/bin");
    let expected_node = fs::read(NODE_BIN).expect("读取源 lancet-node 失败");
    let expected_init = fs::read(INIT_BIN).expect("读取源 lancet-init 失败");
    for (name, expected) in [
        ("lancet-node", expected_node.as_slice()),
        ("lancet-init", expected_init.as_slice()),
    ] {
        let installed = install_dir.join(name);
        assert_eq!(
            fs::read(&installed).expect("读取已安装二进制失败"),
            expected,
            "{name} 内容应与安装包一致"
        );
        assert_eq!(
            installed.metadata().unwrap().permissions().mode() & 0o777,
            0o755,
            "{name} 权限应为 0755"
        );
    }

    let unit_path = rig.xdg_config.join("systemd/user/lancet-node@.service");
    let unit_text = fs::read_to_string(&unit_path).expect("读取生成的 unit 文件失败");
    assert!(unit_text.contains("Delegate=yes"), "{unit_text}");
    assert!(
        unit_text.contains(&format!(
            "ExecStart={} \"%E/lancet/%i.toml\"",
            install_dir.join("lancet-node").display()
        )),
        "{unit_text}"
    );
    assert!(!unit_text.contains("ExecStartPre="), "{unit_text}");

    let sc_log = rig.read_log("systemctl.log");
    assert!(sc_log.contains("--user daemon-reload"), "{sc_log}");
    assert!(!sc_log.contains("--user restart"), "{sc_log}");

    let first_stdout = stdout_str(&first);
    assert!(
        first_stdout.contains("systemctl --user enable --now lancet-node@<节点名>"),
        "{first_stdout}"
    );
    assert!(
        first_stdout.contains(&format!(
            "当前 PATH 中的 lancet-node 指向：{}",
            shadow_dir.join("lancet-node").display()
        )),
        "{first_stdout}"
    );

    // 升级安装：模拟 work 同时处于 enabled 与 running，notes 仅 running，验证重命名替换与去重重启。
    let wants_dir = rig.xdg_config.join("systemd/user/default.target.wants");
    fs::create_dir_all(&wants_dir).expect("创建 default.target.wants 失败");
    std::os::unix::fs::symlink(&unit_path, wants_dir.join("lancet-node@work.service"))
        .expect("创建 work 实例符号链接失败");
    let old_node_ino = install_dir.join("lancet-node").metadata().unwrap().ino();
    let old_init_ino = install_dir.join("lancet-init").metadata().unwrap().ino();

    rig.clear_logs();
    let running = "\
lancet-node@work.service loaded active running LANCET CXP node (work)
lancet-node@notes.service loaded active running LANCET CXP node (notes)
";
    let upgrade = rig.run_install(&[("RUNNING_UNITS", running)], None);
    assert!(
        upgrade.status.success(),
        "升级应成功，stderr：\n{}",
        stderr_str(&upgrade)
    );
    assert_ne!(
        install_dir.join("lancet-node").metadata().unwrap().ino(),
        old_node_ino,
        "升级应通过 rename 替换 lancet-node"
    );
    assert_ne!(
        install_dir.join("lancet-init").metadata().unwrap().ino(),
        old_init_ino,
        "升级应通过 rename 替换 lancet-init"
    );
    let upgrade_sc = rig.read_log("systemctl.log");
    let restarts: Vec<&str> = upgrade_sc
        .lines()
        .filter(|l| l.starts_with("--user restart "))
        .collect();
    assert_eq!(
        restarts,
        [
            "--user restart lancet-node@notes.service",
            "--user restart lancet-node@work.service",
        ],
        "已启用与运行中实例应去重后各重启一次：\n{upgrade_sc}"
    );

    // 自定义含空格与 % 的安装目录：核对 ExecStart 转义与引号包裹。
    let custom_dir = rig.root_path.join("my bin%dir");
    rig.clear_logs();
    let custom = rig.run_install(
        &[("LANCET_INSTALL_DIR", custom_dir.to_str().unwrap())],
        None,
    );
    assert!(
        custom.status.success(),
        "自定义目录安装应成功，stderr：\n{}",
        stderr_str(&custom)
    );
    let custom_unit = fs::read_to_string(&unit_path).expect("读取自定义目录 unit 失败");
    let expected_exec = format!(
        "ExecStart=\"{}/lancet-node\" \"%E/lancet/%i.toml\"",
        custom_dir.display().to_string().replace('%', "%%")
    );
    assert!(
        custom_unit.contains(&expected_exec),
        "预期包含 `{expected_exec}`，实际：\n{custom_unit}"
    );
}

#[test]
fn install_script_rejects_invalid_inputs_and_preserves_existing_binaries() {
    let rig = InstallRig::new();
    let install_dir = rig.home.join(".local/bin");
    rig.seed_existing(&install_dir, b"old-node", b"old-init");

    let cases = [
        ("download-failed", "DOWNLOAD_MODE", "failed"),
        ("corrupt-archive", "DOWNLOAD_MODE", "corrupt"),
        ("missing-entry", "DOWNLOAD_MODE", "missing"),
        ("systemd-unavailable", "MANAGER_EXIT", "1"),
        ("relative-install-dir", "LANCET_INSTALL_DIR", "rel/bin"),
        (
            "backslash-install-dir",
            "LANCET_INSTALL_DIR",
            "/tmp/bad\\dir",
        ),
        ("quote-install-dir", "LANCET_INSTALL_DIR", "/tmp/bad\"dir"),
    ];

    for (name, key, val) in cases {
        let out = rig.run_install(&[(key, val)], None);
        assert!(
            !out.status.success(),
            "用例 `{name}` 应失败退出，stdout：\n{}",
            stdout_str(&out)
        );
        assert_eq!(
            fs::read(install_dir.join("lancet-node")).unwrap(),
            b"old-node",
            "用例 `{name}` 不应破坏旧 lancet-node"
        );
        assert_eq!(
            fs::read(install_dir.join("lancet-init")).unwrap(),
            b"old-init",
            "用例 `{name}` 不应破坏旧 lancet-init"
        );
    }

    // 不支持的架构（假 uname 返回 aarch64）。
    let arch_tools = rig.root_path.join("arch-tools");
    fs::create_dir(&arch_tools).expect("创建假 uname 目录失败");
    write_exec(
        &arch_tools.join("uname"),
        "#!/bin/sh\nif [ \"${1:-}\" = -m ]; then printf 'aarch64\\n'; else printf 'Linux\\n'; fi\n",
    );
    let arch_out = rig.run_install(&[], Some(&arch_tools));
    assert!(!arch_out.status.success(), "不支持的架构应失败");
    assert_eq!(
        fs::read(install_dir.join("lancet-node")).unwrap(),
        b"old-node"
    );
    assert_eq!(
        fs::read(install_dir.join("lancet-init")).unwrap(),
        b"old-init"
    );

    // 预检无法运行的损坏二进制（摘要合法但不可执行 ELF）。
    fs::write(rig.release.join("lancet-node"), b"not-a-valid-elf").expect("写入损坏二进制失败");
    pack_release(&rig.release);
    let probe_out = rig.run_install(&[], None);
    assert!(!probe_out.status.success(), "不可运行二进制应失败");
    assert_eq!(
        fs::read(install_dir.join("lancet-node")).unwrap(),
        b"old-node"
    );
    assert_eq!(
        fs::read(install_dir.join("lancet-init")).unwrap(),
        b"old-init"
    );
}

#[test]
fn install_script_rolls_back_both_binaries_when_replacement_interrupted() {
    let real_mv = find_real_mv();
    let real_mv_str = real_mv.to_str().expect("系统 mv 路径须为 UTF-8");

    for (case_name, mode) in [("mv-fail", "fail"), ("sigterm", "term")] {
        let rig = InstallRig::new();
        let install_dir = rig.home.join(".local/bin");
        rig.seed_existing(&install_dir, b"old-node", b"old-init");

        let mv_tools = rig.root_path.join("mv-tools");
        fs::create_dir(&mv_tools).expect("创建假 mv 目录失败");
        write_exec(&mv_tools.join("mv"), FAKE_MV_FAIL_SECOND);

        let out = rig.run_install(
            &[("REAL_MV", real_mv_str), ("MV_MODE", mode)],
            Some(&mv_tools),
        );
        assert!(
            !out.status.success(),
            "回滚用例 `{case_name}` 应返回非 0 退出码"
        );
        assert_eq!(
            fs::read(install_dir.join("lancet-node")).unwrap(),
            b"old-node",
            "回滚用例 `{case_name}` 应保留/恢复旧 lancet-node"
        );
        assert_eq!(
            fs::read(install_dir.join("lancet-init")).unwrap(),
            b"old-init",
            "回滚用例 `{case_name}` 应恢复旧 lancet-init"
        );
        let leftovers: Vec<_> = fs::read_dir(&install_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with(".lancet-install."))
            .collect();
        assert!(
            leftovers.is_empty(),
            "回滚用例 `{case_name}` 不应残留暂存目录：{leftovers:?}"
        );
    }
}
