#!/bin/sh
# Проверка файлов упаковки для Linux (запускается в CI: sh packaging/linux/check-packaging.sh).
# Ненулевой код возврата, если хотя бы одна проверка не прошла.
set -eu

DIR=$(cd "$(dirname "$0")" && pwd)
UNIT=$DIR/openkkm.service
RULES=$DIR/99-openkkm.rules
INSTALL=$DIR/install.sh
SELF=$DIR/check-packaging.sh

ERRORS=0

ok() {
    printf '%s\n' "  ok: $*"
}

err() {
    printf '%s\n' "ОШИБКА: $*" >&2
    ERRORS=$((ERRORS + 1))
}

# Строка в файле, начинающаяся с указанного текста (без учёта комментариев).
has_line() {
    grep -v '^[[:space:]]*#' "$1" | grep -qF -- "$2"
}

require_line() {
    if has_line "$1" "$2"; then
        ok "$(basename "$1"): $2"
    else
        err "$(basename "$1"): нет «$2»"
    fi
}

for f in "$UNIT" "$RULES" "$INSTALL"; do
    [ -f "$f" ] || err "нет файла $f"
done
if [ "$ERRORS" -ne 0 ]; then
    exit 1
fi

echo "Юнит systemd: $UNIT"
for d in \
    'User=openkkm' \
    'Group=openkkm' \
    'SupplementaryGroups=dialout' \
    'Environment=OPENKKM_SUPERVISED=systemd' \
    'Environment=OPENKKM_CONFIG=/etc/openkkm/openkkm.toml' \
    'ExecStart=/usr/local/bin/openkkm-server --config /etc/openkkm/openkkm.toml run --silent' \
    'Restart=always' \
    'SuccessExitStatus=75' \
    'RestartForceExitStatus=75' \
    'KillSignal=SIGTERM' \
    'TimeoutStopSec=' \
    'StateDirectory=openkkm' \
    'ProtectSystem=strict' \
    'NoNewPrivileges=true' \
    'WantedBy=multi-user.target'; do
    require_line "$UNIT" "$d"
done

# Сервер ждёт завершения принятых команд до 300 с (SHUTDOWN_DRAIN_LIMIT): systemd не
# должен завершить его принудительно раньше.
stop_sec=$(grep -v '^[[:space:]]*#' "$UNIT" | sed -n 's/^TimeoutStopSec=\([0-9][0-9]*\)$/\1/p' | head -n 1)
if [ -n "$stop_sec" ] && [ "$stop_sec" -gt 300 ]; then
    ok "openkkm.service: TimeoutStopSec=$stop_sec больше предела ожидания команд (300 с)"
else
    err "openkkm.service: TimeoutStopSec должен быть числом больше 300 (сейчас «${stop_sec}»)"
fi

if grep -v '^[[:space:]]*#' "$UNIT" | grep -E '^ReadWritePaths=' | grep -qF '/var/lib/openkkm'; then
    ok "openkkm.service: ReadWritePaths содержит /var/lib/openkkm"
else
    err "openkkm.service: ReadWritePaths не содержит /var/lib/openkkm"
fi
if grep -v '^[[:space:]]*#' "$UNIT" | grep -E '^ReadWritePaths=' | grep -qF '/etc/openkkm'; then
    ok "openkkm.service: ReadWritePaths содержит /etc/openkkm"
else
    err "openkkm.service: ReadWritePaths не содержит /etc/openkkm (веб-интерфейс не сохранит конфиг)"
fi
if grep -v '^[[:space:]]*#' "$UNIT" | grep -qE '^PrivateDevices=(true|yes|1)'; then
    err "openkkm.service: PrivateDevices закроет доступ к /dev/ttyACM* и /dev/ttyUSB*"
else
    ok "openkkm.service: PrivateDevices не включён"
fi

echo "Правила udev: $RULES"
for d in 'ATTRS{idVendor}=="2912"' 'ATTRS{idVendor}=="2fb8"' 'GROUP="dialout"' 'MODE="0660"' \
    'SUBSYSTEM=="tty"' 'SUBSYSTEM=="usb"'; do
    require_line "$RULES" "$d"
done

echo "Скрипт установки: $INSTALL"
if sh -n "$INSTALL"; then
    ok "install.sh: синтаксис POSIX sh"
else
    err "install.sh: синтаксическая ошибка"
fi
for d in 'openkkm.service' '99-openkkm.rules' 'init-config' 'data_dir = "/var/lib/openkkm"' \
    'DIGSIG_ELF_MODE' 'systemctl daemon-reload' 'chmod 0600' 'fix_config_access ' \
    'verify_service_started'; do
    if grep -qF -- "$d" "$INSTALL"; then
        ok "install.sh: $d"
    else
        err "install.sh: нет «$d»"
    fi
done

# Функциональная проверка функций install.sh: права конфигурации и проверка запуска
# службы. Команды системы подменяются заглушками во временном каталоге.
echo "Функции install.sh (заглушки команд во временном каталоге)"
FT=$(mktemp -d)
mkdir -p "$FT/bin"
cat >"$FT/bin/stat" <<'EOF'
#!/bin/sh
printf '%s\n' "${FAKE_OWNER:-root}"
EOF
for c in chown chmod; do
    cat >"$FT/bin/$c" <<'EOF'
#!/bin/sh
printf '%s %s\n' "$(basename "$0")" "$*" >>"$FAKE_LOG"
EOF
done
cat >"$FT/bin/runuser" <<'EOF'
#!/bin/sh
exit "${FAKE_READ_FAIL:-0}"
EOF
cat >"$FT/bin/curl" <<'EOF'
#!/bin/sh
printf 'curl %s\n' "$*" >>"$FAKE_LOG"
rc=${FAKE_CURL_RC:-0}
[ "$rc" = 0 ] || exit "$rc"
# Ответ HTTP 404: curl завершается с ошибкой только с ключом -f.
if [ "${FAKE_HTTP_404:-0}" = 1 ]; then
    case " $* " in
    *" -f"*) exit 22 ;;
    esac
    printf '%s' 'Not Found'
    exit 0
fi
cat "$FAKE_CURL_BODY"
EOF
# Заглушка systemctl. С FAKE_STATE (файл с кодом is-active) моделирует службу:
# start/restart запускают бинарник FAKE_BIN — бинарник с меткой BROKEN не стартует;
# в FAKE_RUNNING — версия работающей службы (пусто, если служба остановлена).
# FAKE_FAIL_ONCE=<подкоманда> — первый её вызов завершается ошибкой; FAKE_KILL_ONCE —
# первый вызов прерывает установщик сигналом TERM (как Ctrl+C или обрыв SSH).
cat >"$FT/bin/systemctl" <<'EOF'
#!/bin/sh
if [ "$1" = "${FAKE_FAIL_ONCE:-}" ] && [ ! -e "$FAKE_FAIL_MARK" ]; then
    : >"$FAKE_FAIL_MARK"
    printf 'systemctl %s FAILED\n' "$1" >>"$FAKE_LOG"
    exit 1
fi
if [ "$1" = "${FAKE_KILL_ONCE:-}" ] && [ ! -e "$FAKE_FAIL_MARK" ]; then
    : >"$FAKE_FAIL_MARK"
    printf 'systemctl %s KILLED\n' "$1" >>"$FAKE_LOG"
    kill -TERM "$PPID"
fi
case "$1" in
show)
    n=$(cat "$FAKE_RESTARTS" 2>/dev/null || echo 0)
    [ "${FAKE_CRASH:-0}" = 1 ] && n=$((n + 1)) && printf '%s\n' "$n" >"$FAKE_RESTARTS"
    printf '%s\n' "$n"
    ;;
is-active)
    if [ -n "${FAKE_STATE:-}" ] && [ -f "$FAKE_STATE" ]; then
        exit "$(cat "$FAKE_STATE")"
    fi
    exit "${FAKE_ACTIVE_RC:-0}"
    ;;
start | restart | stop | enable | daemon-reload)
    ver=$(sed -n 2p "${FAKE_BIN:-/dev/null}" 2>/dev/null)
    printf 'systemctl %s %s (%s)\n' "$1" "${2:-}" "$ver" >>"$FAKE_LOG"
    [ -n "${FAKE_STATE:-}" ] || exit 0
    case "$1" in
    stop)
        printf '3\n' >"$FAKE_STATE"
        : >"$FAKE_RUNNING"
        ;;
    start | restart)
        if grep -q BROKEN "$FAKE_BIN"; then
            printf '3\n' >"$FAKE_STATE"
            : >"$FAKE_RUNNING"
        else
            printf '0\n' >"$FAKE_STATE"
            printf '%s\n' "$ver" >"$FAKE_RUNNING"
        fi
        ;;
    esac
    ;;
esac
EOF
# Заглушка mv: с FAKE_FAIL_ONCE=mv первый вызов завершается ошибкой.
cat >"$FT/bin/mv" <<'EOF'
#!/bin/sh
if [ "${FAKE_FAIL_ONCE:-}" = mv ] && [ ! -e "$FAKE_FAIL_MARK" ]; then
    : >"$FAKE_FAIL_MARK"
    printf 'mv FAILED\n' >>"$FAKE_LOG"
    exit 1
fi
exec /bin/mv "$@"
EOF
# Заглушка install: копирует файл (владелец и права в проверке не важны).
cat >"$FT/bin/install" <<'EOF'
#!/bin/sh
src=
dst=
for a in "$@"; do
    src=$dst
    dst=$a
done
cp "$src" "$dst" && chmod 0755 "$dst"
EOF
chmod +x "$FT/bin/"*
cat >"$FT/openkkm.toml" <<'EOF'
[server]
bind_addr = "0.0.0.0"
port = 6000

[[devices]]
port = 7000
EOF
printf '%s' '{"status":"ok","server":"OpenKKM","version":"0.7.0"}' >"$FT/health.json"
printf '%s' '<html><body>nginx</body></html>' >"$FT/foreign.html"

# Вывод функции install.sh (для проверки разбора конфигурации).
install_fn_out() {
    # shellcheck disable=SC1090,SC2016
    OPENKKM_INSTALL_SOURCE_ONLY=1 sh -c '. "$1"; shift; "$@"' sh "$INSTALL" "$@" 2>/dev/null
}

# expect_url <описание> <ожидаемый адрес> — health_url по содержимому $FT/case.toml.
expect_url() {
    got=$(install_fn_out health_url "$FT/case.toml")
    if [ "$got" = "$2" ]; then
        ok "install.sh: $1 → $2"
    else
        err "install.sh: $1: ожидалось $2, получено «$got»"
    fi
}

printf '[server]\nport=6001\n' >"$FT/case.toml"
expect_url "port=6001 без пробелов" "http://127.0.0.1:6001/health"
printf '[server] # основной\nhttps_port = 7443\n  port   =   6002   # HTTP\nbind_addr="192.168.1.5" # LAN\n' >"$FT/case.toml"
expect_url "пробелы, отступ, комментарии; https_port не путается с port" "http://192.168.1.5:6002/health"
printf "[server]\r\nbind_addr = '::1'\r\nport = 6003\r\n" >"$FT/case.toml"
expect_url "одинарные кавычки, IPv6, CRLF" "http://[::1]:6003/health"
printf '[server]\nbind_addr = "[::1]"\nport = 6004\n' >"$FT/case.toml"
expect_url "IPv6 в скобках не получает вторые скобки" "http://[::1]:6004/health"
printf '[server]\nbind_addr = "[::]"\nport = 6005\n' >"$FT/case.toml"
expect_url "[::] — проверка через 127.0.0.1" "http://127.0.0.1:6005/health"
printf '[server]\nbind_addr = "[127.0.0.1]"\nport = 6006\n' >"$FT/case.toml"
expect_url "IPv4 в скобках — без скобок" "http://127.0.0.1:6006/health"
printf '[telemetry]\nport = 9\n[server]\n# port = 1\nbind_addr = "0.0.0.0"\n' >"$FT/case.toml"
expect_url "port из другой секции и закомментированный не берутся" "http://127.0.0.1:5893/health"

# Запуск функции install.sh в подоболочке с заглушками; код возврата — код функции.
run_install_fn() {
    (
        PATH="$FT/bin:$PATH"
        FAKE_LOG="$FT/log"
        FAKE_RESTARTS="$FT/restarts"
        FAKE_FAIL_MARK="$FT/failmark"
        FAKE_RUNNING="$FT/running"
        FAKE_CURL_BODY="${FAKE_CURL_BODY:-$FT/health.json}"
        export PATH FAKE_LOG FAKE_RESTARTS FAKE_CURL_BODY FAKE_FAIL_MARK FAKE_RUNNING
        export OPENKKM_INSTALL_SOURCE_ONLY=1
        # shellcheck disable=SC1090,SC1091
        . "$INSTALL"
        export CONFIG_FILE="$FT/openkkm.toml"
        if [ -n "${TEST_BIN_DEST:-}" ]; then
            export BIN_DEST="$TEST_BIN_DEST"
        fi
        export OPENKKM_VERIFY_ATTEMPTS=6
        export OPENKKM_VERIFY_SLEEP=0
        "$@"
    ) >/dev/null 2>&1
}

expect() {
    # expect <описание> <ожидаемый код: 0|fail> <команда...>
    what=$1
    want=$2
    shift 2
    : >"$FT/log"
    rm -f "$FT/restarts" "$FT/failmark"
    if "$@"; then got=0; else got=fail; fi
    if [ "$got" = "$want" ]; then
        ok "install.sh: $what"
    else
        err "install.sh: $what (ожидалось $want, получено $got)"
    fi
}

log_has() {
    if grep -qF -- "$1" "$FT/log"; then
        ok "install.sh: в журнале «$1»"
    else
        err "install.sh: нет «$1» в журнале заглушек: $(tr '\n' ';' <"$FT/log")"
    fi
}

# Сбросить параметры заглушек перед очередным случаем.
reset_fakes() {
    FAKE_OWNER=root FAKE_READ_FAIL=0 FAKE_CURL_RC=0 FAKE_ACTIVE_RC=0 FAKE_CRASH=0
    FAKE_FAIL_ONCE='' FAKE_KILL_ONCE=''
    export FAKE_OWNER FAKE_READ_FAIL FAKE_CURL_RC FAKE_ACTIVE_RC FAKE_CRASH FAKE_FAIL_ONCE FAKE_KILL_ONCE
}

reset_fakes
expect "чужой конфиг (root, 0600) — владелец root:openkkm и 0640" 0 \
    run_install_fn fix_config_access "$FT/openkkm.toml"
log_has "chown root:openkkm"
log_has "chmod 0640"

reset_fakes
FAKE_OWNER=openkkm
expect "конфиг службы остаётся openkkm 0600" 0 run_install_fn fix_config_access "$FT/openkkm.toml"
log_has "chmod 0600"
if grep -q '^chown' "$FT/log"; then
    err "install.sh: владелец конфига службы не должен меняться"
fi

reset_fakes
FAKE_READ_FAIL=1
expect "нечитаемый для службы конфиг — ошибка установки" fail \
    run_install_fn fix_config_access "$FT/openkkm.toml"

reset_fakes
expect "служба активна и отвечает по HTTP — успех" 0 run_install_fn verify_service_started
log_has "curl -fsS -m 2 http://127.0.0.1:6000/health"

reset_fakes
FAKE_HTTP_404=1
export FAKE_HTTP_404
expect "HTTP 404/500 на /health — ошибка, а не успех" fail run_install_fn verify_service_started
unset FAKE_HTTP_404

reset_fakes
FAKE_CURL_BODY="$FT/foreign.html"
export FAKE_CURL_BODY
expect "на порту отвечает не OpenKKM — ошибка" fail run_install_fn verify_service_started
unset FAKE_CURL_BODY

reset_fakes
FAKE_ACTIVE_RC=3
expect "служба не активна — ошибка, а не «установка завершена»" fail \
    run_install_fn verify_service_started

reset_fakes
FAKE_CURL_RC=7
expect "служба не отвечает по HTTP — ошибка" fail run_install_fn verify_service_started

reset_fakes
FAKE_CRASH=1
expect "служба падает и перезапускается — ошибка" fail run_install_fn verify_service_started
update_binary() {
    stage_binary "$1" && replace_binary_and_start
}

# --- Обновление бинарника: проверка нового до остановки, откат при сбое запуска ---
# Бинарники-заглушки: рабочая версия, версия, которую служба не может запустить
# (BROKEN), и бинарник, который не запускается вовсе (NORUN: --version с ошибкой).
fake_bin() {
    # fake_bin <файл> <версия> [BROKEN|NORUN]
    {
        printf '#!/bin/sh\n# %s %s\n' "$2" "${3:-}"
        # shellcheck disable=SC2016
        printf 'printf "%%s\\n" "version %s" >>"$FAKE_LOG"\n' "$2"
        if [ "${3:-}" = NORUN ]; then
            printf 'exit 1\n'
        fi
        printf 'echo "openkkm-server %s"\n' "$2"
    } >"$1"
    chmod 0755 "$1"
}
fake_bin "$FT/new-ok" 0.7.0
fake_bin "$FT/new-broken" 0.7.1 BROKEN
fake_bin "$FT/new-norun" 0.7.2 NORUN

# run_update <новый бинарник> [old] — установка с заглушками; в $FT/dest — установленный.
run_update() {
    rm -rf "$FT/dest"
    mkdir -p "$FT/dest"
    if [ "${2:-}" = old ]; then
        fake_bin "$FT/dest/openkkm-server" 0.6.12
        printf '0\n' >"$FT/state"
        sed -n 2p "$FT/dest/openkkm-server" >"$FT/running"
    else
        printf '3\n' >"$FT/state"
        : >"$FT/running"
    fi
    FAKE_STATE="$FT/state" FAKE_BIN="$FT/dest/openkkm-server" TEST_BIN_DEST="$FT/dest/openkkm-server" \
        run_install_fn update_binary "$1"
}

installed_is() {
    if grep -q "^# $1" "$FT/dest/openkkm-server" 2>/dev/null; then
        ok "install.sh: установлена версия $1"
    else
        err "install.sh: ожидалась установленная версия $1, сейчас: $(sed -n 2p "$FT/dest/openkkm-server" 2>/dev/null)"
    fi
}

# Строка журнала $1 встречается раньше строки $2.
log_before() {
    a=$(grep -nF -- "$1" "$FT/log" | head -n 1 | cut -d: -f1)
    b=$(grep -nF -- "$2" "$FT/log" | head -n 1 | cut -d: -f1)
    if [ -n "$a" ] && [ -n "$b" ] && [ "$a" -lt "$b" ]; then
        ok "install.sh: «$1» раньше «$2»"
    else
        err "install.sh: «$1» должно быть раньше «$2»: $(tr '\n' ';' <"$FT/log")"
    fi
}

service_state_is() {
    if [ "$(cat "$FT/state")" = "$1" ]; then
        ok "install.sh: $2"
    else
        err "install.sh: $2 — нет (состояние службы $(cat "$FT/state"))"
    fi
}

reset_fakes
expect "обновление: новая версия проверена до остановки, служба запущена с ней" 0 \
    run_update "$FT/new-ok" old
installed_is 0.7.0
log_before "version 0.7.0" "systemctl stop openkkm"
log_has "systemctl restart openkkm (# 0.7.0 )"
service_state_is 0 "служба работает с новой версией"
if grep -q "^# 0.6.12" "$FT/dest/openkkm-server.bak" 2>/dev/null && [ ! -e "$FT/dest/openkkm-server.new" ]; then
    ok "install.sh: прежняя версия сохранена в .bak, .new не остался"
else
    err "install.sh: после обновления нет .bak с прежней версией или остался .new"
fi

reset_fakes
expect "обновление: новый бинарник не запускается — ошибка до остановки службы" fail \
    run_update "$FT/new-norun" old
installed_is 0.6.12
if grep -q "systemctl stop" "$FT/log" || [ -e "$FT/dest/openkkm-server.new" ]; then
    err "install.sh: служба остановлена или остался .new при неработающем новом бинарнике"
else
    ok "install.sh: служба не останавливалась, .new удалён"
fi
service_state_is 0 "прежняя служба продолжает работать"

reset_fakes
expect "обновление: новая версия не стартует — ошибка и возврат прежней" fail \
    run_update "$FT/new-broken" old
installed_is 0.6.12
log_has "systemctl restart openkkm (# 0.7.1 BROKEN)"
log_has "systemctl restart openkkm (# 0.6.12 )"
service_state_is 0 "прежняя версия запущена после отката"

reset_fakes
expect "первая установка: .bak не создаётся" 0 run_update "$FT/new-ok"
installed_is 0.7.0
if [ -e "$FT/dest/openkkm-server.bak" ]; then
    err "install.sh: при первой установке создан .bak"
else
    ok "install.sh: при первой установке .bak нет"
fi

reset_fakes
expect "первая установка: служба не стартует — ошибка" fail run_update "$FT/new-broken"

# Работает прежняя версия, установлена прежняя, .new не остался.
previous_restored() {
    installed_is 0.6.12
    if grep -q "^# 0.6.12" "$FT/running" 2>/dev/null; then
        ok "install.sh: $1: работает прежняя версия"
    else
        err "install.sh: $1: прежняя версия не работает (работает «$(cat "$FT/running")»): $(tr '\n' ';' <"$FT/log")"
    fi
    service_state_is 0 "$1: служба активна"
    if [ -e "$FT/dest/openkkm-server.new" ]; then
        err "install.sh: $1: остался $FT/dest/openkkm-server.new"
    fi
}

# Каждая точка отказа обновления: ошибка установки и работающая прежняя версия.
for point in daemon-reload enable stop mv restart; do
    reset_fakes
    FAKE_FAIL_ONCE=$point
    export FAKE_FAIL_ONCE
    expect "обновление: сбой «$point» — ошибка установки" fail run_update "$FT/new-ok" old
    log_has "$point FAILED"
    previous_restored "сбой «$point»"
done

# Прерывание установщика (SIGTERM) после остановки службы и замены бинарника.
reset_fakes
FAKE_KILL_ONCE=restart
export FAKE_KILL_ONCE
expect "обновление: прерывание после остановки службы — ошибка установки" fail \
    run_update "$FT/new-ok" old
log_has "restart KILLED"
previous_restored "прерывание после остановки службы"
reset_fakes
rm -rf "$FT"

# Сверка тега релиза с версией workspace: скрипт и его вызов в release.yml.
RELEASE_CHECK=$DIR/../../scripts/check-release-version.sh
RELEASE_YML=$DIR/../../.github/workflows/release.yml
echo "Сверка версии релиза: $RELEASE_CHECK"
RT=$(mktemp -d)
cat >"$RT/Cargo.toml" <<'EOF2'
[workspace]
members = ["a"]

[workspace.dependencies]
version = "9.9.9"

[workspace.package]
version = "1.2.3"
edition = "2021"
EOF2
if sh "$RELEASE_CHECK" v1.2.3 "$RT/Cargo.toml" >/dev/null 2>&1; then
    ok "check-release-version.sh: v1.2.3 совпадает с 1.2.3"
else
    err "check-release-version.sh: отклонён совпадающий тег"
fi
for bad in v1.2.4 1.2.3 v9.9.9 v1.2.3-rc1 ""; do
    if sh "$RELEASE_CHECK" "$bad" "$RT/Cargo.toml" >/dev/null 2>&1; then
        err "check-release-version.sh: принят несовпадающий тег «$bad»"
    else
        ok "check-release-version.sh: отклонён тег «$bad»"
    fi
done
rm -rf "$RT"
if [ -f "$RELEASE_YML" ] && grep -v '^[[:space:]]*#' "$RELEASE_YML" |
    grep -F 'scripts/check-release-version.sh' | grep -qF 'GITHUB_REF_NAME'; then
    ok "release.yml: тег сверяется с версией workspace"
else
    err "release.yml: нет вызова scripts/check-release-version.sh с GITHUB_REF_NAME"
fi
if awk '/^  verify:/ { s = 1; next } /^  [a-z]/ { s = 0 } s && /needs: version/ { f = 1 }
    END { exit !f }' "$RELEASE_YML"; then
    ok "release.yml: проверки и сборка начинаются только после сверки версии"
else
    err "release.yml: задача verify не зависит от сверки версии (needs: version)"
fi

# Проверка юнита средствами systemd (если доступно). Бинарника в CI нет, поэтому
# ExecStart подменяется на /bin/true — проверяется синтаксис остальных директив.
if command -v systemd-analyze >/dev/null 2>&1; then
    TMP=$(mktemp -d)
    trap 'rm -rf "$TMP"' EXIT
    if [ -x /usr/local/bin/openkkm-server ]; then
        cp "$UNIT" "$TMP/openkkm.service"
    else
        sed 's|^ExecStart=/usr/local/bin/openkkm-server|ExecStart=/bin/true|' "$UNIT" >"$TMP/openkkm.service"
    fi
    if OUT=$(systemd-analyze verify --man=no "$TMP/openkkm.service" 2>&1); then
        ok "systemd-analyze verify"
    else
        err "systemd-analyze verify: $OUT"
    fi
    if [ -n "${OUT:-}" ]; then
        printf '%s\n' "$OUT"
        # Неизвестная директива — только предупреждение systemd, но для нас это ошибка.
        if printf '%s\n' "$OUT" | grep -qE 'Unknown key name|Unknown lvalue'; then
            err "systemd-analyze: неизвестная директива в юните"
        fi
    fi
else
    echo "  пропуск: systemd-analyze не найден, выполнены только текстовые проверки"
fi

if command -v udevadm >/dev/null 2>&1 && udevadm verify --help >/dev/null 2>&1; then
    if udevadm verify "$RULES"; then
        ok "udevadm verify"
    else
        err "udevadm verify: ошибка в правилах"
    fi
fi

if command -v shellcheck >/dev/null 2>&1; then
    if shellcheck -s sh "$INSTALL" "$SELF" "$RELEASE_CHECK"; then
        ok "shellcheck"
    else
        err "shellcheck нашёл замечания"
    fi
else
    echo "  пропуск: shellcheck не найден"
fi

if [ "$ERRORS" -ne 0 ]; then
    printf '%s\n' "Проверка упаковки: ошибок — $ERRORS" >&2
    exit 1
fi
echo "Проверка упаковки пройдена."
