#!/usr/bin/env bash
# 在临时目录中测试安装器。替身记录 install、useradd、systemctl 请求。
set -euo pipefail

here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
TEST_ROOT=$(mktemp -d "$here/.install-test.XXXXXXXX")
TEST_ROOT=$(cd -- "$TEST_ROOT" && pwd -P)
cleanup() {
    case "$TEST_ROOT" in
        "$here"/.install-test.????????) rm -rf -- "$TEST_ROOT" ;;
    esac
}
trap cleanup EXIT

mock="$TEST_ROOT/mock"
package="$TEST_ROOT/package"
mkdir -p "$mock" "$package"
cp "$here/install.sh" "$here/hushsquad-server.service" "$package/"
printf '#!/usr/bin/env bash\nexit 0\n' > "$package/hushsquad-server"
printf 'test documentation\n' > "$package/部署.md"

cat > "$mock/mock-command" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
command_name=${0##*/}
printf '%s\n' "$command_name $*" >> "$TEST_CASE/calls"
case "$command_name" in
    id)
        case "$*" in
            -u) printf '0\n' ;;
            '-u hushsquad') [ -f "$TEST_CASE/user" ] ;;
            '-gn hushsquad') printf 'service-users\n' ;;
            *) exit 1 ;;
        esac
        ;;
    useradd) touch "$TEST_CASE/user" ;;
    install)
        dest="$TEST_CASE/stage${@: -1}"
        if [[ $1 == -d ]]; then
            mkdir -p -- "$dest"
        else
            mkdir -p -- "$(dirname -- "$dest")"
            cp -- "${@: -2:1}" "$dest"
        fi
        ;;
    systemctl|sleep) ;;
    *) exit 1 ;;
esac
MOCK
for cmd in id useradd install systemctl sleep; do
    cp "$mock/mock-command" "$mock/$cmd"
    chmod +x "$mock/$cmd"
done

run_install() {
    local name=$1 prefix=$2 data=$3
    shift 3
    # --help 是对已安装可执行文件的检查，隔离环境不能误调用现有服务二进制。
    if [[ -e "$prefix/bin/hushsquad-server" ]]; then
        printf '隔离测试路径已有服务器程序：%s\n' "$prefix/bin/hushsquad-server" >&2
        return 1
    fi
    export TEST_CASE="$TEST_ROOT/$name"
    mkdir -p "$TEST_CASE"
    PATH="$mock:$PATH" TMPDIR="$TEST_ROOT" bash "$package/install.sh" "$@" > "$TEST_CASE/stdout" 2> "$TEST_CASE/stderr"
    unit="$TEST_CASE/stage/etc/systemd/system/hushsquad-server.service"
    test -f "$TEST_CASE/stage$prefix/bin/hushsquad-server"
    test -f "$TEST_CASE/stage$prefix/share/doc/hushsquad/部署.md"
    test -d "$TEST_CASE/stage$data"
    grep -Fxq -- "install -d -o hushsquad -g service-users -m 0750 -- $data" "$TEST_CASE/calls"
    grep -Fxq -- "useradd --system --user-group --home-dir $data --shell /usr/sbin/nologin hushsquad" "$TEST_CASE/calls"
    grep -Fxq -- 'Group=service-users' "$unit"
    grep -Fxq -- 'ProtectSystem=strict' "$unit"
    grep -Fxq -- 'ProtectHome=yes' "$unit"
    grep -Fxq -- 'systemctl daemon-reload' "$TEST_CASE/calls"
    grep -Fxq -- 'systemctl enable hushsquad-server' "$TEST_CASE/calls"
}

run_install default /usr/local /var/lib/hushsquad --no-start
grep -Fxq -- 'WorkingDirectory=/var/lib/hushsquad' "$unit"
grep -Fxq -- 'ReadWritePaths="/var/lib/hushsquad"' "$unit"
grep -Fq -- 'ExecStart=":/usr/local/bin/hushsquad-server" "--db" "/var/lib/hushsquad/hushsquad.db" "--cert" "/var/lib/hushsquad/cert.pem" "--key" "/var/lib/hushsquad/key.pem"' "$unit"
if grep -Eq -- '^ExecStart=.*--voice-host|^systemctl restart' "$unit" "$TEST_CASE/calls"; then
    exit 1
fi
printf '默认安装路径通过\n'

prefix='/opt/Hush Squad $team%/server'
data='/srv/Hush Squad $team%/state'
run_install custom "$prefix" "$data" --prefix "$prefix/" --data "$data/" --voice-host voice.example.test
grep -Fxq -- 'WorkingDirectory=/srv/Hush Squad $team%%/state' "$unit"
grep -Fxq -- 'ReadWritePaths="/srv/Hush Squad $team%%/state"' "$unit"
grep -Fq -- 'ExecStart=":/opt/Hush Squad $team%%/server/bin/hushsquad-server" "--db" "/srv/Hush Squad $team%%/state/hushsquad.db" "--cert" "/srv/Hush Squad $team%%/state/cert.pem" "--key" "/srv/Hush Squad $team%%/state/key.pem"' "$unit"
grep -Fq -- '"--voice-host" "voice.example.test"' "$unit"
grep -Fxq -- 'Documentation=file:/opt/Hush%20Squad%20%24team%25/server/share/doc/hushsquad/%E9%83%A8%E7%BD%B2.md' "$unit"
grep -Fq -- 'openssl x509 -in /srv/Hush\ Squad\ \$team%/state/cert.pem -noout -fingerprint -sha256' "$TEST_CASE/stdout"
grep -Fxq -- 'systemctl restart hushsquad-server' "$TEST_CASE/calls"
printf '自定义安装路径与语音地址通过\n'

export TEST_CASE="$TEST_ROOT/invalid"
mkdir -p "$TEST_CASE"
if PATH="$mock:$PATH" TMPDIR="$TEST_ROOT" bash "$package/install.sh" --prefix /opt/hushsquad --data /opt/hushsquad --no-start > "$TEST_CASE/stdout" 2> "$TEST_CASE/stderr"; then
    exit 1
fi
grep -Fq -- '必须是独立的数据目录' "$TEST_CASE/stderr"
if grep -Eq -- '^(install|useradd|systemctl) ' "$TEST_CASE/calls"; then
    exit 1
fi
printf '拒绝覆盖程序的可写数据目录通过\n'
