#!/usr/bin/env bash
# HushSquad 服务器安装脚本（Linux）。
#
# 做的事：建系统用户 → 装二进制 → 建数据目录 → 装 systemd unit → 启动。
# 账号库与自签证书都在第一次启动时自动生成，不需要准备任何文件。
#
#   sudo ./install.sh
#
# 参数：
#   --voice-host <主机>  可选。默认由客户端沿用连接控制面时使用的地址。
#   --data <目录>        专用数据目录，默认 /var/lib/hushsquad
#   --prefix <目录>      安装前缀，默认 /usr/local
#   --no-start           只安装，不启动服务
#   -h, --help           看这段说明

set -euo pipefail

BIN_NAME=hushsquad-server
SVC_USER=hushsquad
PREFIX=/usr/local
DATA_DIR=/var/lib/hushsquad
VOICE_HOST=
START=1
HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

usage() {
    sed -n '2,/^$/p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

fail() {
    printf '%s\n' "$*" >&2
    exit 1
}

canonical_dir() {
    local option=$1 dir=$2
    if [[ $dir == *[[:cntrl:]]* ]]; then
        fail "$option 的路径不能包含控制字符"
    fi
    # 保留路径中的空格，解析已有的符号链接，允许目标目录尚未创建。
    if ! IFS= read -r -d '' dir < <(realpath -mz -- "$dir") || [[ $dir == *[[:cntrl:]]* ]]; then
        fail "$option 无法解析为可用的绝对路径"
    fi
    printf '%s' "$dir"
}

check_service_path() {
    case "$1/" in
        /home/*|/root/*|/run/user/*|/tmp/*|/var/tmp/*|/dev/*|/proc/*|/sys/*)
            fail "systemd 沙箱无法使用此路径：$1。请选用 /opt、/srv 或 /var/lib 下的目录。"
            ;;
    esac
}

unit_word() {
    # ExecStart 与 ReadWritePaths 按引号拆词，并展开 % 说明符。
    local word=${1//%/%%}
    word=${word//\\/\\\\}
    word=${word//\"/\\\"}
    printf '"%s"' "$word"
}

file_url() {
    local LC_ALL=C path=$1 i ch
    printf 'file:'
    for ((i = 0; i < ${#path}; i++)); do
        ch=${path:i:1}
        case $ch in
            [a-zA-Z0-9/._~-]) printf '%s' "$ch" ;;
            *) printf '%%%02X' "'$ch" ;;
        esac
    done
}

render_unit() {
    local line arg workdir=${DATA_DIR//%/%%}
    while IFS= read -r line || [[ -n $line ]]; do
        case "$line" in
            Documentation=*) printf 'Documentation=%s\n' "$(file_url "$DOC_PATH")" ;;
            Group=*)         printf 'Group=%s\n' "$SVC_GROUP" ;;
            WorkingDirectory=*)
                # WorkingDirectory 读取整行路径。尾部斜线保留路径末端的空格或反斜线。
                if [[ $workdir == *[[:space:]] || $workdir == *\\ ]]; then
                    workdir+=/
                fi
                printf 'WorkingDirectory=%s\n' "$workdir"
                ;;
            ExecStart=*)
                # 冒号前缀关闭 $ 环境变量替换，路径和参数保持字面值。
                printf 'ExecStart=%s' "$(unit_word ":$BIN_PATH")"
                for arg in "${SERVICE_ARGS[@]}"; do
                    printf ' %s' "$(unit_word "$arg")"
                done
                printf '\n'
                ;;
            ReadWritePaths=*) printf 'ReadWritePaths=%s\n' "$(unit_word "$DATA_DIR")" ;;
            *) printf '%s\n' "$line" ;;
        esac
    done < "$HERE/$BIN_NAME.service"
}

shell_command() {
    printf '       '
    printf '%q ' "$@"
    printf '\n'
}

while [ $# -gt 0 ]; do
    case "$1" in
        --voice-host) VOICE_HOST=${2:?--voice-host 需要取值}; shift 2 ;;
        --data)       DATA_DIR=${2:?--data 需要取值}; shift 2 ;;
        --prefix)     PREFIX=${2:?--prefix 需要取值}; shift 2 ;;
        --no-start)   START=0; shift ;;
        -h|--help)    usage; exit 0 ;;
        *)            echo "未知参数：$1" >&2; usage >&2; exit 2 ;;
    esac
done

[ "$(id -u)" -eq 0 ] || fail "需要 root：sudo ./install.sh"
[ -f "$HERE/$BIN_NAME" ] || fail "包不完整：找不到 $HERE/$BIN_NAME"
[ -f "$HERE/$BIN_NAME.service" ] || fail "包不完整：找不到 $HERE/$BIN_NAME.service"

PREFIX=$(canonical_dir --prefix "$PREFIX")
DATA_DIR=$(canonical_dir --data "$DATA_DIR")
BIN_PATH="${PREFIX%/}/bin/$BIN_NAME"
DOC_PATH="${PREFIX%/}/share/doc/hushsquad/部署.md"
DB_PATH="$DATA_DIR/hushsquad.db"
CERT_PATH="$DATA_DIR/cert.pem"
KEY_PATH="$DATA_DIR/key.pem"

# ReadWritePaths 只放开服务自己的数据目录，避免把程序或文档也变成可写。
if [[ $DATA_DIR == / || $BIN_PATH == "$DATA_DIR/"* || $DOC_PATH == "$DATA_DIR/"* ]]; then
    fail "--data 必须是独立的数据目录，不能包含安装后的二进制或文档"
fi
if [[ $VOICE_HOST == *[[:space:][:cntrl:]]* ]]; then
    fail "--voice-host 不能包含空白或控制字符"
fi
if command -v systemctl >/dev/null 2>&1; then
    check_service_path "$BIN_PATH"
    check_service_path "$DATA_DIR"
fi

FILE_ARGS=(--db "$DB_PATH" --cert "$CERT_PATH" --key "$KEY_PATH")
SERVICE_ARGS=("${FILE_ARGS[@]}" --bind 0.0.0.0:64738 --voice-bind 0.0.0.0:64739)
if [ -n "$VOICE_HOST" ]; then
    SERVICE_ARGS+=(--voice-host "$VOICE_HOST")
fi
SERVICE_ARGS+=(--channel 大厅 --channel 游戏 --metrics-interval 60)

if ! id -u "$SVC_USER" >/dev/null 2>&1; then
    useradd --system --user-group --home-dir "$DATA_DIR" --shell /usr/sbin/nologin "$SVC_USER"
    echo "已创建系统用户 $SVC_USER"
fi
SVC_GROUP=$(id -gn "$SVC_USER")
install -Dm755 -- "$HERE/$BIN_NAME" "$BIN_PATH"
if [ -f "$HERE/部署.md" ]; then
    install -Dm644 -- "$HERE/部署.md" "$DOC_PATH"
fi
install -d -o "$SVC_USER" -g "$SVC_GROUP" -m 0750 -- "$DATA_DIR"

if ! "$BIN_PATH" --help >/dev/null 2>&1; then
    echo "警告：$BIN_PATH --help 执行失败，检查这个包是不是给本机架构的" >&2
fi

if command -v systemctl >/dev/null 2>&1; then
    unit_tmp=$(mktemp)
    trap 'rm -f -- "$unit_tmp"' EXIT
    render_unit > "$unit_tmp"
    install -Dm644 -- "$unit_tmp" "/etc/systemd/system/$BIN_NAME.service"
    systemctl daemon-reload
    systemctl enable "$BIN_NAME" >/dev/null

    if [ "$START" -eq 1 ]; then
        systemctl restart "$BIN_NAME"
        sleep 1
        systemctl --no-pager --lines=12 status "$BIN_NAME" || true
    fi
else
    echo "警告：没有 systemd，可使用以下命令手动启动服务：" >&2
    shell_command sudo -u "$SVC_USER" "$BIN_PATH" "${SERVICE_ARGS[@]}" >&2
fi

cat <<EOF

装好了。下一步：

  1. 加账号（会问两遍密码，不回显）：
EOF
shell_command sudo -u "$SVC_USER" "$BIN_PATH" "${FILE_ARGS[@]}" adduser 你的名字
cat <<EOF

  2. 放行端口（控制面 TCP / 语音面 UDP，两个都要）：
       ufw allow 64738/tcp && ufw allow 64739/udp        # Debian/Ubuntu
       firewall-cmd --add-port=64738/tcp --add-port=64739/udp --permanent && firewall-cmd --reload

  3. 服务首次启动后查看现有证书的 SHA-256 指纹：
EOF
shell_command sudo -u "$SVC_USER" openssl x509 -in "$CERT_PATH" -noout -fingerprint -sha256
cat <<EOF

  4. 日志：journalctl -u $BIN_NAME -f
     只有两类行：metrics {...} 与 event {...}

  客户端：hushsquad-client --server <服务器地址> --user 你的名字
  详细说明：$DOC_PATH
EOF
