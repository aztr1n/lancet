#!/bin/sh
# Copyright 2026 Ast Rin
# SPDX-License-Identifier: Apache-2.0

fail() {
    printf '错误：%s\n' "$*" >&2
    exit 1
}

check_path_safe() {
    CHECK_PATH="$1" LC_ALL=C awk '
        BEGIN {
            p = ENVIRON["CHECK_PATH"]
            if (p ~ /["'\''\\[:cntrl:]]/ || length(p) >= 4000) exit 1
        }
    ' || fail "$2包含引号、反斜杠、控制字符或长度超出限制：$1"
}

escape_systemd_exec_path() {
    EXEC_RAW="$1" LC_ALL=C awk '
        BEGIN {
            p = ENVIRON["EXEC_RAW"]
            gsub(/%/, "%%", p)
            if (p ~ /[ ]/) p = "\"" p "\""
            printf "%s", p
        }
    '
}

restore_installation() {
    restore_failed=0
    for binary in lancet-node lancet-init; do
        # 暂存源消失表示 rename 已完成；无需依赖可能被信号打断的标记更新。
        if [ -f "$staging_dir/$binary" ]; then
            continue
        fi
        if [ -e "$staging_dir/previous-$binary" ] || [ -L "$staging_dir/previous-$binary" ]; then
            mv -fT -- "$staging_dir/previous-$binary" "$install_dir/$binary" \
                || restore_failed=1
        else
            rm -f -- "$install_dir/$binary" || restore_failed=1
        fi
    done
    [ "$restore_failed" -eq 0 ]
}

cleanup() {
    if [ "$replace_pending" -eq 1 ] && ! restore_installation; then
        printf '错误：无法完整恢复原安装，备份保留在 %s。\n' "$staging_dir" >&2
    elif [ -n "$staging_dir" ]; then
        rm -rf -- "$staging_dir"
    fi
    if [ -n "$tmp_unit" ]; then
        rm -f -- "$tmp_unit"
    fi
    if [ -n "$download_dir" ]; then
        rm -rf -- "$download_dir"
    fi
}

verify_checksum() {
    # 清单包含多个文件；必须找到当前文件，不能用 --ignore-missing 跳过它。
    awk -v name="$1" '$2 == name { print; count++ } END { if (count != 1) exit 1 }' \
        "$download_dir/SHA256SUMS" > "$download_dir/check.sha256" \
        || fail "校验清单必须恰好包含一条 $1 的 SHA-256。"
    (cd "$download_dir" && sha256sum --check --strict --status check.sha256) \
        || fail "$1 的 SHA-256 校验失败，请重新运行安装脚本。"
}

collect_enabled_units() {
    wants_dir=$1
    [ -d "$wants_dir" ] || return 0
    for entry in "$wants_dir"/lancet-node@*.service; do
        if [ -e "$entry" ] || [ -L "$entry" ]; then
            unit_name=${entry##*/}
            case "$unit_name" in
                lancet-node@.service) ;;
                lancet-node@*.service) printf '%s\n' "$unit_name" ;;
            esac
        fi
    done
}

main() {
    set -eu

    case "${1:-}" in
        -h|--help)
            cat <<'EOF'
安装或升级 LANCET nightly，写入用户级服务模板并重启已启用或运行中的节点实例

用法：sh install.sh

环境变量：
  LANCET_INSTALL_DIR  二进制安装目录，须为绝对路径；默认 $HOME/.local/bin

要求：x86_64 Linux、glibc 2.39 或更新版本、可用的 systemd 用户服务
EOF
            return
            ;;
    esac
    [ "$#" -eq 0 ] || fail "不支持安装参数；查看用法请运行 sh install.sh --help。"

    for tool in uname curl tar gzip sha256sum awk sort mktemp install ln mv mkdir rm chmod systemctl; do
        command -v "$tool" >/dev/null 2>&1 || fail "缺少命令 $tool，请安装后重试。"
    done
    [ "$(uname -s)" = Linux ] || fail "LANCET 仅支持 Linux。"
    [ "$(uname -m)" = x86_64 ] || fail "nightly 目前只提供 x86_64 Linux 二进制。"

    if [ -n "${LANCET_INSTALL_DIR:-}" ]; then
        install_dir=$LANCET_INSTALL_DIR
    else
        [ -n "${HOME:-}" ] || fail "请设置 HOME 或 LANCET_INSTALL_DIR。"
        install_dir=$HOME/.local/bin
    fi
    case "$install_dir" in
        /*) ;;
        *) fail "安装目录必须是绝对路径：$install_dir" ;;
    esac
    check_path_safe "$install_dir" "安装目录"

    case "${XDG_CONFIG_HOME:-}" in
        /*) config_home=$XDG_CONFIG_HOME ;;
        *)
            case "${HOME:-}" in
                /*) config_home=$HOME/.config ;;
                *) fail "请设置绝对路径的 XDG_CONFIG_HOME 或 HOME。" ;;
            esac
            ;;
    esac
    unit_dir=$config_home/systemd/user
    unit_path=$unit_dir/lancet-node@.service
    check_path_safe "$unit_path" "服务单元路径"

    systemctl --user show-environment >/dev/null \
        || fail "无法连接 systemd 用户服务，请在可用的用户登录会话中重试。"

    download_dir=
    staging_dir=
    tmp_unit=
    replace_pending=0
    trap cleanup 0
    trap 'exit 129' HUP
    trap 'exit 130' INT
    trap 'exit 143' TERM
    download_dir=$(mktemp -d "${TMPDIR:-/tmp}/lancet-download.XXXXXX")

    base=https://github.com/aztr1n/lancet/releases/download/nightly
    archive=lancet-nightly-x86_64-unknown-linux-gnu.tar.gz
    printf '正在下载 LANCET nightly…\n'
    for file in "$archive" SHA256SUMS; do
        curl --fail --location --silent --show-error --proto '=https' --tlsv1.2 \
            --retry 3 --connect-timeout 15 --max-time 300 \
            --output "$download_dir/$file" "$base/$file" \
            || fail "下载 $file 失败，请检查网络后重试。"
    done
    verify_checksum "$archive"
    tar -xzf "$download_dir/$archive" -C "$download_dir" lancet-node lancet-init \
        || fail "无法解压 nightly 安装包。"
    for binary in lancet-node lancet-init; do
        [ -f "$download_dir/$binary" ] && [ ! -L "$download_dir/$binary" ] \
            || fail "安装包中的 $binary 必须是普通文件。"
        verify_checksum "$binary"
    done

    mkdir -p -- "$install_dir"
    install_dir=$(CDPATH= cd -- "$install_dir" && pwd -P)
    check_path_safe "$install_dir" "安装目录"
    for binary in lancet-node lancet-init; do
        [ ! -d "$install_dir/$binary" ] || fail "安装目标是目录：$install_dir/$binary"
    done
    # 暂存文件与目标位于同一文件系统；重命名不截断仍被旧进程使用的可执行文件。
    staging_dir=$(mktemp -d "$install_dir/.lancet-install.XXXXXX")
    install -m 755 -- "$download_dir/lancet-node" "$download_dir/lancet-init" "$staging_dir/"
    "$staging_dir/lancet-node" --help >/dev/null \
        || fail "lancet-node 无法运行；nightly 要求 glibc 2.39 或更新版本。"
    "$staging_dir/lancet-init" --probe-sandbox >/dev/null \
        || fail "lancet-init 无法运行；nightly 要求 glibc 2.39 或更新版本。"

    for binary in lancet-node lancet-init; do
        if [ -e "$install_dir/$binary" ] || [ -L "$install_dir/$binary" ]; then
            ln -P -- "$install_dir/$binary" "$staging_dir/previous-$binary"
        fi
    done
    replace_pending=1
    for binary in lancet-init lancet-node; do
        mv -fT -- "$staging_dir/$binary" "$install_dir/$binary"
    done
    replace_pending=0

    escaped_exec=$(escape_systemd_exec_path "$install_dir/lancet-node")
    mkdir -p -- "$unit_dir"
    tmp_unit=$(mktemp "$unit_dir/.lancet-node@.service.XXXXXX")
    # 不配置 ExecStartPre，避免 Delegate=yes 下 systemd 预先创建 .control 子组破坏委派根校验。
    cat > "$tmp_unit" <<EOF
[Unit]
Description=LANCET CXP node (%i)
StartLimitIntervalSec=120
StartLimitBurst=5

[Service]
Type=simple
Delegate=yes
ExecStart=$escaped_exec "%E/lancet/%i.toml"
KillMode=control-group
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
EOF
    chmod 0644 -- "$tmp_unit"
    mv -f -- "$tmp_unit" "$unit_path"
    tmp_unit=

    systemctl --user daemon-reload \
        || fail "已写入服务模板 $unit_path，但执行 systemctl --user daemon-reload 失败。"

    running_units=$(systemctl --user list-units 'lancet-node@*.service' \
        --state=active,activating,reloading --plain --no-legend --no-pager) \
        || fail "无法列出运行中的 lancet-node 实例。"
    restart_units=$(
        {
            if [ -n "$running_units" ]; then
                printf '%s\n' "$running_units" \
                    | awk '$1 ~ /^lancet-node@.+\.service$/ { print $1 }'
            fi
            collect_enabled_units "$unit_dir/default.target.wants"
            if [ -n "${HOME:-}" ]; then
                case "$HOME" in
                    /*)
                        default_wants=$HOME/.config/systemd/user/default.target.wants
                        if [ "$default_wants" != "$unit_dir/default.target.wants" ]; then
                            collect_enabled_units "$default_wants"
                        fi
                        ;;
                esac
            fi
        } | LC_ALL=C sort -u
    )

    if [ -n "$restart_units" ]; then
        printf '%s\n' "$restart_units" | while IFS= read -r unit; do
            [ -n "$unit" ] || continue
            systemctl --user restart "$unit" \
                || fail "重启服务 $unit 失败；请运行 systemctl --user status $unit 查看详情。"
            printf '已重启服务：%s\n' "$unit"
        done
    else
        cat <<EOF
已写入服务模板：$unit_path
准备节点配置 $config_home/lancet/<节点名>.toml 后，运行：
  systemctl --user enable --now lancet-node@<节点名>
EOF
    fi

    printf '安装完成：%s\n' "$install_dir"
    current_node=$(command -v lancet-node || true)
    if [ "$current_node" != "$install_dir/lancet-node" ]; then
        printf '请将 %s 放在 PATH 首位。\n' "$install_dir"
        if [ -n "$current_node" ]; then
            printf '当前 PATH 中的 lancet-node 指向：%s\n' "$current_node"
        fi
    fi
}

# 先读完函数定义再执行，适用于 curl 下载后通过管道交给 sh 的入口。
main "$@"
