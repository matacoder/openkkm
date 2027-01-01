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
# Заглушка stat: «-c %U» — владелец FAKE_OWNER, «-c %U:%G» — владелец и группа
# (FAKE_GROUP, по умолчанию openkkm).
cat >"$FT/bin/stat" <<'EOF'
#!/bin/sh
case "${2:-}" in
*%G*) printf '%s:%s\n' "${FAKE_OWNER:-root}" "${FAKE_GROUP:-openkkm}" ;;
*) printf '%s\n' "${FAKE_OWNER:-root}" ;;
esac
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
# FAKE_CURL_DOWN — адрес (часть URL), по которому соединения нет (например, петля IPv4
# на системе только с IPv6).
if [ -n "${FAKE_CURL_DOWN:-}" ]; then
    case "$*" in
    *"$FAKE_CURL_DOWN"*) exit 7 ;;
    esac
fi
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
# Чужие юниты (*.service, кроме openkkm): вызов записывается целиком; is-enabled и
# is-active — по FAKE_OTHER_ENABLED и FAKE_OTHER_ACTIVE, код — FAKE_OTHER_RC.
case " $* " in
*" openkkm "* | *" openkkm.service "*) ;;
*" "*.service" "*)
    printf 'systemctl %s\n' "$*" >>"$FAKE_LOG"
    case "$1" in
    is-enabled) printf '%s\n' "${FAKE_OTHER_ENABLED:-enabled}" ;;
    is-active) printf '%s\n' "${FAKE_OTHER_ACTIVE:-active}" ;;
    disable | stop) exit "${FAKE_OTHER_RC:-0}" ;;
    esac
    exit 0
    ;;
esac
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
is-enabled)
    # FAKE_ENABLED_TEXT — ответ systemctl как есть (неизвестное состояние, пустой вывод
    # прежних версий systemd или сбой systemctl).
    if [ -n "${FAKE_ENABLED_TEXT+x}" ]; then
        [ -z "$FAKE_ENABLED_TEXT" ] || printf '%s\n' "$FAKE_ENABLED_TEXT"
        exit 1
    fi
    st=$(cat "${FAKE_ENABLED:-/dev/null}" 2>/dev/null)
    printf '%s\n' "${st:-not-found}"
    [ "$st" = enabled ]
    exit
    ;;
show)
    n=$(cat "$FAKE_RESTARTS" 2>/dev/null || echo 0)
    [ "${FAKE_CRASH:-0}" = 1 ] && n=$((n + 1)) && printf '%s\n' "$n" >"$FAKE_RESTARTS"
    printf '%s\n' "$n"
    ;;
is-active)
    # Текст состояния, как у systemctl (кроме --quiet); FAKE_ACTIVE_TEXT — ответ как есть.
    if [ -n "${FAKE_ACTIVE_TEXT+x}" ]; then
        [ -z "$FAKE_ACTIVE_TEXT" ] || printf '%s\n' "$FAKE_ACTIVE_TEXT"
        exit 1
    fi
    # FAKE_ACTIVE_QUEUE — очередь состояний: каждый вызов берёт первую строку (activating,
    # reloading и т. п.); пустая очередь — состояние по FAKE_STATE.
    if [ -s "${FAKE_ACTIVE_QUEUE:-/nonexistent}" ]; then
        st=$(sed -n 1p "$FAKE_ACTIVE_QUEUE")
        sed -i 1d "$FAKE_ACTIVE_QUEUE"
        [ "$2" = --quiet ] || printf '%s\n' "$st"
        [ "$st" = active ]
        exit
    fi
    if [ -n "${FAKE_STATE:-}" ] && [ -f "$FAKE_STATE" ]; then
        rc=$(cat "$FAKE_STATE")
    else
        rc=${FAKE_ACTIVE_RC:-0}
    fi
    if [ "$2" != --quiet ]; then
        if [ "$rc" = 0 ]; then echo active; else echo inactive; fi
    fi
    exit "$rc"
    ;;
start | restart | stop | enable | disable | daemon-reload | kill)
    ver=$(sed -n 2p "${FAKE_BIN:-/dev/null}" 2>/dev/null)
    printf 'systemctl %s %s (%s)\n' "$1" "${2:-}" "$ver" >>"$FAKE_LOG"
    # FAKE_STUCK_ON=<подкоманда> — после первого её вызова служба «зависает»: stop
    # завершается ошибкой и не останавливает её; kill останавливает её только при
    # FAKE_KILL_WORKS=1.
    if [ -e "${FAKE_STUCK_MARK:-/nonexistent}" ]; then
        case "$1" in
        stop)
            printf 'systemctl stop STUCK\n' >>"$FAKE_LOG"
            exit 1
            ;;
        kill)
            [ "${FAKE_KILL_WORKS:-0}" = 1 ] || exit 0
            rm -f "$FAKE_STUCK_MARK"
            printf '3\n' >"$FAKE_STATE"
            : >"$FAKE_RUNNING"
            exit 0
            ;;
        esac
    fi
    if [ "$1" = "${FAKE_STUCK_ON:-}" ] && [ ! -e "$FAKE_STUCK_MARK.done" ]; then
        : >"$FAKE_STUCK_MARK"
        : >"$FAKE_STUCK_MARK.done"
    fi
    [ "$1" != kill ] || exit 0
    case "$1" in
    enable) printf 'enabled\n' >"$FAKE_ENABLED" ;;
    disable) printf 'disabled\n' >"$FAKE_ENABLED" ;;
    esac
    [ -n "${FAKE_STATE:-}" ] || exit 0
    case "$1" in
    stop)
        printf '3\n' >"$FAKE_STATE"
        : >"$FAKE_RUNNING"
        # FAKE_AFTER_STOP — состояния is-active после первой остановки (служба с
        # Restart=always запустилась снова сама).
        if [ -n "${FAKE_AFTER_STOP:-}" ] && [ ! -e "$FAKE_ACTIVE_QUEUE.stopped" ]; then
            : >"$FAKE_ACTIVE_QUEUE.stopped"
            printf '%s\n' "$FAKE_AFTER_STOP" >"$FAKE_ACTIVE_QUEUE"
        fi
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
cat >"$FT/bin/udevadm" <<'EOF'
#!/bin/sh
printf 'udevadm %s\n' "$*" >>"$FAKE_LOG"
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
# Заглушка install: копирует файл (владелец и права в проверке не важны); -d — каталог.
cat >"$FT/bin/install" <<'EOF'
#!/bin/sh
if [ "$1" = -d ]; then
    for a in "$@"; do
        dir=$a
    done
    exec mkdir -p "$dir"
fi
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
expect_url "[::] — сначала [::1], затем 127.0.0.1" "http://[::1]:6005/health
http://127.0.0.1:6005/health"
printf '[server]\nbind_addr = "::"\nport = 6007\n' >"$FT/case.toml"
expect_url ":: — сначала [::1], затем 127.0.0.1" "http://[::1]:6007/health
http://127.0.0.1:6007/health"
printf '[server]\nbind_addr = "0.0.0.0"\nport = 6008\n' >"$FT/case.toml"
expect_url "0.0.0.0 — только 127.0.0.1" "http://127.0.0.1:6008/health"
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
        FAKE_ENABLED="$FT/enabled"
        FAKE_ACTIVE_QUEUE="$FT/active-queue"
        FAKE_STUCK_MARK="$FT/stuck"
        FAKE_CURL_BODY="${FAKE_CURL_BODY:-$FT/health.json}"
        export PATH FAKE_LOG FAKE_RESTARTS FAKE_CURL_BODY FAKE_FAIL_MARK FAKE_RUNNING FAKE_ENABLED FAKE_ACTIVE_QUEUE FAKE_STUCK_MARK
        export OPENKKM_INSTALL_SOURCE_ONLY=1
        # shellcheck disable=SC1090,SC1091
        . "$INSTALL"
        export CONFIG_FILE="$FT/openkkm.toml"
        # Каталоги поиска журнала команд прежней установки — во временном каталоге.
        export CONFIG_DIR="$FT"
        export DATA_DIR="$FT/varlib"
        export INSTALLER_STATE_DIR="$FT/installer"
        if [ -n "${TEST_DEST_DIR:-}" ]; then
            export BIN_DEST="$TEST_DEST_DIR/openkkm-server"
            export UNIT_DEST="$TEST_DEST_DIR/openkkm.service"
            export RULES_DEST="$TEST_DEST_DIR/99-openkkm.rules"
        fi
        export OPENKKM_VERIFY_ATTEMPTS=6
        export OPENKKM_VERIFY_SLEEP=0
        export OPENKKM_STATE_WAIT=3
        export OPENKKM_STATE_SLEEP=0
        "$@"
    ) >"${RUN_INSTALL_OUT:-/dev/null}" 2>"${RUN_INSTALL_ERR:-/dev/null}"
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
    unset FAKE_ENABLED_TEXT FAKE_ACTIVE_TEXT FAKE_AFTER_STOP FAKE_STUCK_ON FAKE_KILL_WORKS FAKE_CURL_DOWN
    rm -f "$FT/active-queue" "$FT/active-queue.stopped" "$FT/stuck" "$FT/stuck.done"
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
if grep -q '^chown .*openkkm\.toml$' "$FT/log"; then
    err "install.sh: владелец конфига службы не должен меняться"
fi

reset_fakes
FAKE_READ_FAIL=1
expect "нечитаемый для службы конфиг — ошибка установки" fail \
    run_install_fn fix_config_access "$FT/openkkm.toml"

# Файл блокировки конфигурации (его создаёт сервер): владелец и группа — как у
# конфигурации, права 0644; нет — создаётся; ссылка — ошибка.
rm -f "$FT/openkkm.toml.lock"
reset_fakes
expect "нет файла блокировки — создаётся" 0 run_install_fn fix_config_access "$FT/openkkm.toml"
if [ -f "$FT/openkkm.toml.lock" ] && [ ! -L "$FT/openkkm.toml.lock" ]; then
    ok "install.sh: создан файл блокировки openkkm.toml.lock"
else
    err "install.sh: файл блокировки openkkm.toml.lock не создан"
fi
log_has "chown root:openkkm $FT/openkkm.toml.lock"
log_has "chmod 0644 $FT/openkkm.toml.lock"

reset_fakes
FAKE_OWNER=openkkm
expect "файл блокировки есть, конфиг службы — владелец как у конфига" 0 \
    run_install_fn fix_config_access "$FT/openkkm.toml"
log_has "chown openkkm:openkkm $FT/openkkm.toml.lock"
log_has "chmod 0644 $FT/openkkm.toml.lock"

rm -f "$FT/openkkm.toml.lock"
# Без поддержки символьных ссылок (Git Bash в Windows) случай пропускается.
if ln -s "$FT/lock-target" "$FT/openkkm.toml.lock" 2>/dev/null && [ -L "$FT/openkkm.toml.lock" ]; then
    reset_fakes
    expect "файл блокировки — ссылка — ошибка" fail run_install_fn fix_config_access "$FT/openkkm.toml"
    if grep -qF "openkkm.toml.lock" "$FT/log" || [ -e "$FT/lock-target" ]; then
        err "install.sh: по ссылке файла блокировки выполнены chown/chmod или создан файл"
    else
        ok "install.sh: ссылка файла блокировки не тронута"
    fi
else
    echo "  пропуск: символьные ссылки не поддерживаются — случай «файл блокировки — ссылка»"
fi
rm -f "$FT/openkkm.toml.lock" "$FT/lock-target"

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

# bind_addr = "::": на системе только с IPv6 петля IPv4 не отвечает — готовность
# проверяется сначала по [::1], затем по 127.0.0.1; для 0.0.0.0 — только 127.0.0.1.
cp "$FT/openkkm.toml" "$FT/openkkm.toml.v4"
printf '[server]\nbind_addr = "::"\nport = 6000\n' >"$FT/openkkm.toml"
reset_fakes
FAKE_CURL_DOWN=127.0.0.1
export FAKE_CURL_DOWN
expect "bind_addr «::», 127.0.0.1 не отвечает (только IPv6) — успех по [::1]" 0 \
    run_install_fn verify_service_started
log_has "curl -fsS -m 2 http://[::1]:6000/health"
reset_fakes
FAKE_CURL_DOWN="[::1]"
export FAKE_CURL_DOWN
expect "bind_addr «::», [::1] не отвечает — успех по 127.0.0.1" 0 run_install_fn verify_service_started
if [ "$(grep -o 'http://[^ ]*' "$FT/log" | head -n 2 | tr '\n' ' ')" = "http://[::1]:6000/health http://127.0.0.1:6000/health " ]; then
    ok "install.sh: bind_addr «::»: сначала [::1], затем 127.0.0.1"
else
    err "install.sh: bind_addr «::»: порядок проверки адресов: $(tr '\n' ';' <"$FT/log")"
fi
reset_fakes
FAKE_CURL_RC=7
expect "bind_addr «::», не отвечает ни один адрес — ошибка" fail run_install_fn verify_service_started
mv "$FT/openkkm.toml.v4" "$FT/openkkm.toml"
reset_fakes
FAKE_CURL_DOWN=127.0.0.1
export FAKE_CURL_DOWN
expect "bind_addr «0.0.0.0», 127.0.0.1 не отвечает — ошибка ([::1] не проверяется)" fail \
    run_install_fn verify_service_started
if grep -qF "[::1]" "$FT/log"; then
    err "install.sh: для bind_addr «0.0.0.0» проверялся [::1]"
else
    ok "install.sh: для bind_addr «0.0.0.0» проверяется только 127.0.0.1"
fi
update_binary() {
    query_service_state && stage_binary "$1" && stage_unit_and_rules "$FT/src" && prepare_config &&
        replace_binary_and_start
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
        # check-config: пустая конфигурация или с меткой INVALID_TOML_MARK — ошибка.
        # shellcheck disable=SC2016
        printf 'if [ "${3:-}" = check-config ]; then [ -s "$2" ] && ! grep -q INVALID_TOML_MARK "$2"; exit; fi\n'
        # init-config: конфигурация по умолчанию с меткой DEFAULT_CONFIG_MARK.
        # shellcheck disable=SC2016
        printf 'if [ "${3:-}" = init-config ]; then printf "%%s\\n" "# DEFAULT_CONFIG_MARK" "[server]" "data_dir = \\"data\\"" >"$2"; printf "init-config\\n" >>"$FAKE_LOG"; exit; fi\n'
        printf 'echo "openkkm-server %s"\n' "$2"
    } >"$1"
    chmod 0755 "$1"
}
fake_bin "$FT/new-ok" 0.7.0
fake_bin "$FT/new-broken" 0.7.1 BROKEN
fake_bin "$FT/new-norun" 0.7.2 NORUN

# Новые юнит и правила udev из «дистрибутива» и исходная конфигурация для обновлений.
mkdir -p "$FT/src"
printf 'NEW-UNIT\n' >"$FT/src/openkkm.service"
printf 'NEW-RULES\n' >"$FT/src/99-openkkm.rules"

# Минимальная система (контейнер без udev и systemd): каталогов юнита и правил нет —
# установщик создаёт их, а не падает.
rm -rf "$FT/nodirs"
TEST_DEST_DIR="$FT/nodirs/etc"
export TEST_DEST_DIR
expect "нет каталогов юнита и правил udev — создаются" 0 run_install_fn stage_unit_and_rules "$FT/src"
unset TEST_DEST_DIR
if [ -f "$FT/nodirs/etc/openkkm.service.new" ] && [ -f "$FT/nodirs/etc/99-openkkm.rules.new" ]; then
    ok "install.sh: юнит и правила подготовлены в созданном каталоге"
else
    err "install.sh: юнит и правила не подготовлены, когда каталога не было"
fi
rm -rf "$FT/nodirs"
cat >"$FT/config-orig" <<'EOF2'
[server]
bind_addr = "0.0.0.0"
port = 6000
auto_start = false

[[devices]]
port = 7000
EOF2

# run_update <новый бинарник> [old [enabled|disabled]] — установка с заглушками; в
# $FT/dest — установленные бинарник, юнит и правила. С old — прежняя версия 0.6.12,
# прежние юнит (OLD-UNIT) и правила (OLD-RULES), автозапуск юнита — третий аргумент
# (по умолчанию disabled: установщик его включает, откат обязан вернуть).
run_update() {
    rm -rf "$FT/dest"
    mkdir -p "$FT/dest"
    rm -f "$FT/openkkm.toml" "$FT"/openkkm.toml.bak*
    if [ "${RUN_UPDATE_CONFIG:-}" != none ]; then
        cp "${RUN_UPDATE_CONFIG:-$FT/config-orig}" "$FT/openkkm.toml"
    fi
    if [ -n "${RUN_UPDATE_BAK:-}" ]; then
        cp "$RUN_UPDATE_BAK" "$FT/openkkm.toml.bak"
    fi
    # RUN_UPDATE_SETUP — функция, готовящая дополнительные резервные копии и т. п.
    if [ -n "${RUN_UPDATE_SETUP:-}" ]; then
        "$RUN_UPDATE_SETUP"
    fi
    if [ "${2:-}" = old ]; then
        fake_bin "$FT/dest/openkkm-server" 0.6.12
        printf 'OLD-UNIT\n' >"$FT/dest/openkkm.service"
        printf 'OLD-RULES\n' >"$FT/dest/99-openkkm.rules"
        printf '%s\n' "${3:-disabled}" >"$FT/enabled"
        if [ "${4:-}" = stopped ]; then
            printf '3\n' >"$FT/state"
            : >"$FT/running"
        else
            printf '0\n' >"$FT/state"
            sed -n 2p "$FT/dest/openkkm-server" >"$FT/running"
        fi
    else
        printf 'not-found\n' >"$FT/enabled"
        printf '3\n' >"$FT/state"
        : >"$FT/running"
    fi
    FAKE_STATE="$FT/state" FAKE_BIN="$FT/dest/openkkm-server" TEST_DEST_DIR="$FT/dest" \
        run_install_fn "${RUN_UPDATE_FN:-update_binary}" "$1"
}

# Файл $1 содержит ровно строку $2.
file_is() {
    if [ "$(cat "$1" 2>/dev/null)" = "$2" ]; then
        ok "install.sh: $3"
    else
        err "install.sh: $3 — нет ($1: «$(cat "$1" 2>/dev/null)»)"
    fi
}

# После отката: прежние юнит, правила, конфигурация и состояние автозапуска; *.new нет.
state_restored() {
    file_is "$FT/dest/openkkm.service" OLD-UNIT "$1: прежний юнит восстановлен"
    file_is "$FT/dest/99-openkkm.rules" OLD-RULES "$1: прежние правила udev восстановлены"
    file_is "$FT/enabled" "${2:-disabled}" "$1: прежнее состояние автозапуска юнита (${2:-disabled})"
    if cmp -s "$FT/openkkm.toml" "$FT/config-orig"; then
        ok "install.sh: $1: конфигурация не изменена"
    else
        err "install.sh: $1: конфигурация изменена: $(tr '\n' ';' <"$FT/openkkm.toml")"
    fi
    for leftover in "$FT/dest/openkkm.service.new" "$FT/dest/99-openkkm.rules.new" "$FT/openkkm.toml.bak" "$FT"/openkkm.toml.baktmp.*; do
        if [ -e "$leftover" ]; then
            err "install.sh: $1: остался $leftover"
        fi
    done
    # Резервная копия, сделанная при обновлении, после отката не удаляется и не меняется.
    for b in "$FT"/openkkm.toml.bak.[0-9]*; do
        [ -e "$b" ] || continue
        if cmp -s "$b" "$FT/config-orig"; then
            ok "install.sh: $1: резервная копия $(basename "$b") сохранена"
        else
            err "install.sh: $1: резервная копия $(basename "$b") изменена"
        fi
    done
}

# Число резервных копий конфигурации с меткой времени.
stamped_backups() {
    n=0
    for b in "$FT"/openkkm.toml.bak.[0-9]*; do
        [ -e "$b" ] && n=$((n + 1))
    done
    printf '%s\n' "$n"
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
# Юнит и правила заменяются только после остановки службы, прежние — в .bak.
log_before "systemctl stop openkkm" "systemctl daemon-reload"
log_before "systemctl stop openkkm" "systemctl enable openkkm"
log_before "systemctl daemon-reload" "systemctl restart openkkm"
log_has "udevadm control --reload-rules"
file_is "$FT/dest/openkkm.service" NEW-UNIT "новый юнит установлен"
file_is "$FT/dest/99-openkkm.rules" NEW-RULES "новые правила udev установлены"
file_is "$FT/dest/openkkm.service.bak" OLD-UNIT "прежний юнит сохранён в .bak"
file_is "$FT/dest/99-openkkm.rules.bak" OLD-RULES "прежние правила сохранены в .bak"
file_is "$FT/enabled" enabled "юнит включён"
# Юнит включён — и в конфигурации auto_start = true; прочее не тронуто.
sed 's/^auto_start = false$/auto_start = true/' "$FT/config-orig" >"$FT/config-want"
if cmp -s "$FT/openkkm.toml" "$FT/config-want"; then
    ok "install.sh: в конфигурации auto_start = true, остальное без изменений"
else
    err "install.sh: конфигурация после обновления: $(tr '\n' ';' <"$FT/openkkm.toml")"
fi
# Успешное обновление: копия прежней конфигурации с меткой времени остаётся.
if [ "$(stamped_backups)" = 1 ] && cmp -s "$FT"/openkkm.toml.bak.[0-9]* "$FT/config-orig"; then
    ok "install.sh: после обновления осталась копия прежней конфигурации openkkm.toml.bak.<дата-время>"
else
    err "install.sh: после обновления нет единственной копии прежней конфигурации ($(stamped_backups))"
fi
if [ -e "$FT/openkkm.toml.bak" ]; then
    err "install.sh: после успешного обновления появился openkkm.toml.bak без метки времени"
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
file_is "$FT/dest/openkkm.service" OLD-UNIT "юнит не тронут до остановки службы"

reset_fakes
expect "обновление: новая версия не стартует — ошибка и возврат прежней" fail \
    run_update "$FT/new-broken" old
installed_is 0.6.12
log_has "systemctl restart openkkm (# 0.7.1 BROKEN)"
log_has "systemctl restart openkkm (# 0.6.12 )"
service_state_is 0 "прежняя версия запущена после отката"
state_restored "новая версия не стартует"
log_has "systemctl disable openkkm"

# Юнит был включён до обновления — после отката он снова включён.
reset_fakes
expect "обновление включённого юнита: новая версия не стартует — откат" fail \
    run_update "$FT/new-broken" old enabled
state_restored "откат включённого юнита" enabled
if grep -q "systemctl disable" "$FT/log"; then
    err "install.sh: откат отключил юнит, который был включён"
fi

reset_fakes
expect "первая установка: .bak не создаётся" 0 run_update "$FT/new-ok"
installed_is 0.7.0
if [ -e "$FT/dest/openkkm-server.bak" ] || [ -e "$FT/dest/openkkm.service.bak" ]; then
    err "install.sh: при первой установке создан .bak"
else
    ok "install.sh: при первой установке .bak нет"
fi
file_is "$FT/enabled" enabled "первая установка: юнит включён"
if [ "$(install_fn_out server_value "$FT/openkkm.toml" auto_start)" = true ]; then
    ok "install.sh: первая установка: auto_start = true"
else
    err "install.sh: первая установка: в конфигурации не auto_start = true"
fi

reset_fakes
expect "первая установка: служба не стартует — ошибка" fail run_update "$FT/new-broken"
for leftover in openkkm-server openkkm.service 99-openkkm.rules; do
    if [ -e "$FT/dest/$leftover" ]; then
        err "install.sh: неудачная первая установка оставила $leftover"
    fi
done
file_is "$FT/enabled" disabled "неудачная первая установка: юнит отключён"
if cmp -s "$FT/openkkm.toml" "$FT/config-orig"; then
    ok "install.sh: неудачная первая установка: конфигурация возвращена"
else
    err "install.sh: неудачная первая установка: конфигурация не возвращена"
fi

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
    state_restored "$1" "${2:-}"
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

# Прерывание установщика (SIGTERM) после остановки службы и замены файлов.
reset_fakes
FAKE_KILL_ONCE=restart
export FAKE_KILL_ONCE
expect "обновление: прерывание после остановки службы — ошибка установки" fail \
    run_update "$FT/new-ok" old
log_has "restart KILLED"
previous_restored "прерывание после остановки службы"

# Откат под незавершённой остановкой: прерывание после запуска новой версии, а служба
# не останавливается обычным systemctl stop. Файлы возвращаются только после того, как
# служба остановлена (systemctl kill и повторная проверка).
reset_fakes
FAKE_KILL_ONCE=restart FAKE_STUCK_ON=restart FAKE_KILL_WORKS=1
export FAKE_KILL_ONCE FAKE_STUCK_ON FAKE_KILL_WORKS
expect "откат: systemctl stop не останавливает службу — systemctl kill, затем возврат" fail \
    run_update "$FT/new-ok" old
log_has "systemctl stop STUCK"
log_has "systemctl kill --signal=SIGKILL"
log_before "systemctl kill" "systemctl restart openkkm (# 0.6.12"
previous_restored "откат после systemctl kill"

# Служба не останавливается и после systemctl kill: прежние файлы не возвращаются под
# работающей службой, установка завершается громкой ошибкой с инструкцией.
reset_fakes
FAKE_KILL_ONCE=restart FAKE_STUCK_ON=restart FAKE_KILL_WORKS=0
export FAKE_KILL_ONCE FAKE_STUCK_ON FAKE_KILL_WORKS
RUN_INSTALL_ERR="$FT/stderr"
export RUN_INSTALL_ERR
expect "откат: служба не останавливается и после systemctl kill — ошибка без возврата файлов" fail \
    run_update "$FT/new-ok" old
unset RUN_INSTALL_ERR
log_has "systemctl kill --signal=SIGKILL"
installed_is 0.7.0
file_is "$FT/dest/openkkm.service" NEW-UNIT "служба не остановлена: юнит не заменён прежним под работающей службой"
if [ "$(install_fn_out server_value "$FT/openkkm.toml" auto_start)" = true ]; then
    ok "install.sh: служба не остановлена: конфигурация не возвращалась под работающей службой"
else
    err "install.sh: служба не остановлена: конфигурация возвращена под работающей службой"
fi
if [ "$(grep -c "systemctl daemon-reload" "$FT/log")" = 1 ] && ! grep -q "systemctl disable" "$FT/log"; then
    ok "install.sh: служба не остановлена: юниты не перечитывались, автозапуск не менялся"
else
    err "install.sh: служба не остановлена: откат менял юниты или автозапуск: $(tr '\n' ';' <"$FT/log")"
fi
if grep -q "КРИТИЧНО" "$FT/stderr" && grep -qF "systemctl kill --signal=SIGKILL openkkm" "$FT/stderr" &&
    grep -qF ".bak" "$FT/stderr"; then
    ok "install.sh: служба не остановлена: ошибка с инструкцией по ручной остановке и восстановлению"
else
    err "install.sh: служба не остановлена: нет инструкции в выводе: $(tr '\n' ';' <"$FT/stderr")"
fi

# Служба была остановлена администратором: откат возвращает и это состояние — прежняя
# версия восстанавливается, но не запускается.
reset_fakes
expect "обновление остановленной службы: новая версия не стартует — ошибка" fail \
    run_update "$FT/new-broken" old enabled stopped
installed_is 0.6.12
service_state_is 3 "откат: остановленная до обновления служба осталась остановленной"
if grep -qF "restart openkkm (# 0.6.12" "$FT/log" || grep -qF "start openkkm (# 0.6.12" "$FT/log"; then
    err "install.sh: откат запустил службу, остановленную до обновления: $(tr '\n' ';' <"$FT/log")"
else
    ok "install.sh: откат не запускал прежнюю версию остановленной службы"
fi
state_restored "откат остановленной службы" enabled

reset_fakes
FAKE_FAIL_ONCE=daemon-reload
export FAKE_FAIL_ONCE
expect "обновление остановленной службы: сбой daemon-reload — ошибка" fail \
    run_update "$FT/new-ok" old disabled stopped
service_state_is 3 "сбой daemon-reload: остановленная служба осталась остановленной"
state_restored "сбой daemon-reload у остановленной службы"

# Конфигурация перед обновлением пуста (обнуление при потере питания): копия .bak
# пригодна — конфигурация восстанавливается из неё, установка останавливается до
# остановки службы, копия не удаляется.
: >"$FT/config-empty"
reset_fakes
RUN_UPDATE_CONFIG="$FT/config-empty" RUN_UPDATE_BAK="$FT/config-orig"
expect "пустая конфигурация и пригодная .bak — ошибка до остановки службы" fail run_update "$FT/new-ok" old
RUN_UPDATE_CONFIG="" RUN_UPDATE_BAK=""
installed_is 0.6.12
service_state_is 0 "пустая конфигурация: служба не останавливалась"
if cmp -s "$FT/openkkm.toml" "$FT/config-orig"; then
    ok "install.sh: пустая конфигурация восстановлена из .bak"
else
    err "install.sh: пустая конфигурация не восстановлена из .bak: «$(cat "$FT/openkkm.toml")»"
fi
if cmp -s "$FT/openkkm.toml.bak" "$FT/config-orig"; then
    ok "install.sh: копия .bak сохранена"
else
    err "install.sh: копия .bak удалена или изменена"
fi
if grep -q "systemctl stop" "$FT/log"; then
    err "install.sh: служба остановлена при пустой конфигурации"
fi

# Пустая конфигурация и пустая (непригодная) копия: ничего не меняется, ошибка.
reset_fakes
RUN_UPDATE_CONFIG="$FT/config-empty" RUN_UPDATE_BAK="$FT/config-empty"
expect "пустая конфигурация без пригодной .bak — ошибка до остановки службы" fail run_update "$FT/new-ok" old
RUN_UPDATE_CONFIG="" RUN_UPDATE_BAK=""
installed_is 0.6.12
service_state_is 0 "пустая конфигурация без копии: служба не останавливалась"
if [ -e "$FT/openkkm.toml.bak" ] && [ ! -s "$FT/openkkm.toml" ]; then
    ok "install.sh: пустая конфигурация без копии не тронута, .bak не удалён"
else
    err "install.sh: пустая конфигурация без копии: изменены конфигурация или .bak"
fi

# Повреждённая (не разбирается) конфигурация — так же, как пустая.
printf '[server\nINVALID_TOML_MARK\n' >"$FT/config-broken"
reset_fakes
RUN_UPDATE_CONFIG="$FT/config-broken"
expect "повреждённая конфигурация — ошибка до остановки службы" fail run_update "$FT/new-ok" old
RUN_UPDATE_CONFIG=""
installed_is 0.6.12
if cmp -s "$FT/openkkm.toml" "$FT/config-broken"; then
    ok "install.sh: повреждённая конфигурация без копии не перезаписана"
else
    err "install.sh: повреждённая конфигурация перезаписана"
fi

# Конфигурация заменяется атомарно: новым файлом (rename), а не перезаписью на месте —
# при потере питания посреди записи на диске не остаётся пустого файла.
printf '[server]\nport = 6000\nauto_start = false\n' >"$FT/case.toml"
rm -f "$FT/case-link.toml"
ln "$FT/case.toml" "$FT/case-link.toml"
if install_fn_out set_auto_start_true "$FT/case.toml"; then
    if grep -q '^auto_start = false$' "$FT/case-link.toml" &&
        grep -q '^auto_start = true$' "$FT/case.toml"; then
        ok "install.sh: auto_start записывается атомарно (временный файл и mv)"
    else
        err "install.sh: конфигурация переписана на месте (обнуление при потере питания)"
    fi
else
    err "install.sh: set_auto_start_true завершилась ошибкой"
fi
for leftover in "$FT"/case.toml.tmp*; do
    if [ -e "$leftover" ]; then
        err "install.sh: остался временный файл конфигурации $leftover"
    fi
done
rm -f "$FT/case-link.toml"

# auto_start = true в [server]: остальные строки и другие секции не меняются.
expect_auto_start() {
    printf '%b' "$2" >"$FT/case.toml"
    printf '%b' "$3" >"$FT/case-want.toml"
    if install_fn_out set_auto_start_true "$FT/case.toml" && cmp -s "$FT/case.toml" "$FT/case-want.toml"; then
        ok "install.sh: auto_start: $1"
    else
        err "install.sh: auto_start: $1 — получено: $(tr '\n' ';' <"$FT/case.toml")"
    fi
}
expect_auto_start "false → true" \
    '[server]\nport = 6000\nauto_start = false # XDG\n[telemetry]\nauto_start = false\n' \
    '[server]\nport = 6000\nauto_start = true\n[telemetry]\nauto_start = false\n'
expect_auto_start "ключа нет — добавлен в [server]" \
    '[server]\nport = 6000\n\n[[devices]]\nport = 7000\n' \
    '[server]\nport = 6000\n\nauto_start = true\n[[devices]]\nport = 7000\n'
expect_auto_start "ключа нет, [server] последняя" \
    '[telemetry]\nauto_start = false\n[server]\nport = 6000\n' \
    '[telemetry]\nauto_start = false\n[server]\nport = 6000\nauto_start = true\n'
expect_auto_start "секции [server] нет — добавлена" \
    '[telemetry]\nenabled = true\n' \
    '[telemetry]\nenabled = true\n\n[server]\nauto_start = true\n'
expect_auto_start "уже true — без изменений" \
    '[server]\n  auto_start=true\nport = 1\n' \
    '[server]\nauto_start = true\nport = 1\n'

# --- Резервные копии конфигурации ------------------------------------------------
sed 's/^port = 6000$/port = 6100/' "$FT/config-orig" >"$FT/config-older"

# Конфигурации нет, пригодная копия прежнего установщика (.bak) есть: конфигурация
# восстанавливается из копии (а не создаётся по умолчанию), копия не удаляется.
reset_fakes
RUN_UPDATE_CONFIG=none RUN_UPDATE_BAK="$FT/config-orig"
expect "нет конфигурации, есть пригодная .bak — восстановление из копии, установка" 0 \
    run_update "$FT/new-ok" old enabled
RUN_UPDATE_CONFIG="" RUN_UPDATE_BAK=""
installed_is 0.7.0
if cmp -s "$FT/openkkm.toml" "$FT/config-want"; then
    ok "install.sh: конфигурация восстановлена из .bak (auto_start = true)"
else
    err "install.sh: конфигурация не восстановлена из .bak: $(tr '\n' ';' <"$FT/openkkm.toml" 2>/dev/null)"
fi
if grep -q init-config "$FT/log"; then
    err "install.sh: при пригодной .bak создана конфигурация по умолчанию"
fi
if cmp -s "$FT/openkkm.toml.bak" "$FT/config-orig"; then
    ok "install.sh: копия .bak после восстановления и установки сохранена"
else
    err "install.sh: копия .bak удалена или изменена"
fi

# Несколько копий с меткой времени: берётся самая новая пригодная (повреждённая самая
# новая пропускается), копии не удаляются.
backups_mixed() {
    cp "$FT/config-older" "$FT/openkkm.toml.bak.20200101-000000"
    cp "$FT/config-orig" "$FT/openkkm.toml.bak.20210101-000000"
    cp "$FT/config-broken" "$FT/openkkm.toml.bak.20220101-000000"
}
reset_fakes
RUN_UPDATE_CONFIG=none RUN_UPDATE_SETUP=backups_mixed
expect "нет конфигурации, несколько копий — восстановление из самой новой пригодной" 0 \
    run_update "$FT/new-ok" old enabled
RUN_UPDATE_CONFIG="" RUN_UPDATE_SETUP=""
if cmp -s "$FT/openkkm.toml" "$FT/config-want"; then
    ok "install.sh: восстановлена самая новая пригодная копия"
else
    err "install.sh: восстановлена не та копия: $(tr '\n' ';' <"$FT/openkkm.toml" 2>/dev/null)"
fi
if cmp -s "$FT/openkkm.toml.bak.20200101-000000" "$FT/config-older" &&
    cmp -s "$FT/openkkm.toml.bak.20220101-000000" "$FT/config-broken"; then
    ok "install.sh: прежние копии не удалены и не изменены"
else
    err "install.sh: прежние копии удалены или изменены"
fi
if [ "$(stamped_backups)" = 4 ]; then
    ok "install.sh: к трём копиям добавлена копия этого обновления"
else
    err "install.sh: ожидалось 4 копии, есть $(stamped_backups)"
fi

# Только повреждённая копия: создаётся конфигурация по умолчанию, копия не трогается.
backups_broken() {
    cp "$FT/config-broken" "$FT/openkkm.toml.bak.20220101-000000"
}
reset_fakes
RUN_UPDATE_CONFIG=none RUN_UPDATE_SETUP=backups_broken
expect "нет конфигурации, пригодной копии нет — конфигурация по умолчанию" 0 \
    run_update "$FT/new-ok"
RUN_UPDATE_CONFIG="" RUN_UPDATE_SETUP=""
log_has "init-config"
if grep -q DEFAULT_CONFIG_MARK "$FT/openkkm.toml" &&
    grep -q '^data_dir = "/var/lib/openkkm"$' "$FT/openkkm.toml"; then
    ok "install.sh: создана конфигурация по умолчанию с data_dir = /var/lib/openkkm"
else
    err "install.sh: конфигурация по умолчанию не создана: $(tr '\n' ';' <"$FT/openkkm.toml" 2>/dev/null)"
fi
if cmp -s "$FT/openkkm.toml.bak.20220101-000000" "$FT/config-broken"; then
    ok "install.sh: непригодная копия не тронута"
else
    err "install.sh: непригодная копия удалена или изменена"
fi

# Нет конфигурации и пригодной копии, но есть журнал команд прежней установки (в
# каталоге данных или там, куда прежние версии клали относительный data_dir = "data"):
# конфигурация по умолчанию не создаётся, установка — ошибка до замены файлов.
WAL_DIR=""
wal_setup() {
    rm -rf "$FT/varlib" "$FT/data" "$FT/commands_wal.jsonl"
    mkdir -p "$WAL_DIR"
    printf '%s\n' '{"id":"cmd-1"}' >"$WAL_DIR/commands_wal.jsonl"
}
RUN_INSTALL_ERR="$FT/stderr"
export RUN_INSTALL_ERR
for WAL_DIR in "$FT/varlib" "$FT/varlib/data" "$FT/data" "$FT"; do
    for prev in new old; do
        reset_fakes
        RUN_UPDATE_CONFIG=none RUN_UPDATE_SETUP=wal_setup
        if [ "$prev" = old ]; then
            expect "нет конфигурации, журнал $WAL_DIR, прежняя версия — ошибка" fail \
                run_update "$FT/new-ok" old enabled
        else
            expect "нет конфигурации, журнал $WAL_DIR, новая установка — ошибка" fail \
                run_update "$FT/new-ok"
        fi
        RUN_UPDATE_CONFIG="" RUN_UPDATE_SETUP=""
        if [ -e "$FT/openkkm.toml" ] || grep -q init-config "$FT/log"; then
            err "install.sh: журнал $WAL_DIR: создана конфигурация по умолчанию"
        else
            ok "install.sh: журнал $WAL_DIR: конфигурация по умолчанию не создана"
        fi
        if grep -qF "найден журнал команд $WAL_DIR/commands_wal.jsonl, но нет конфигурации" "$FT/stderr" &&
            grep -qF "data_dir = \"$WAL_DIR\"" "$FT/stderr"; then
            ok "install.sh: журнал $WAL_DIR: сообщение с путём журнала и data_dir"
        else
            err "install.sh: журнал $WAL_DIR: нет сообщения о журнале: $(tr '\n' ';' <"$FT/stderr")"
        fi
        if grep -q "systemctl stop" "$FT/log" || [ -e "$FT/dest/openkkm-server.new" ] ||
            [ -e "$FT/dest/openkkm-server.bak" ]; then
            err "install.sh: журнал $WAL_DIR: установка что-то изменила: $(tr '\n' ';' <"$FT/log")"
        elif [ "$prev" = old ]; then
            installed_is 0.6.12
        elif [ -e "$FT/dest/openkkm-server" ]; then
            err "install.sh: журнал $WAL_DIR: бинарник установлен"
        else
            ok "install.sh: журнал $WAL_DIR: ничего не установлено"
        fi
        if [ -s "$WAL_DIR/commands_wal.jsonl" ]; then
            ok "install.sh: журнал $WAL_DIR не тронут"
        else
            err "install.sh: журнал $WAL_DIR изменён или удалён"
        fi
    done
done

# Восстановление из копии: журнал команд должен лежать в каталоге данных копии (как его
# вычислит сервер). Совпадает — восстановление и установка; не совпадает — ошибка до
# любых изменений с путями обоих.
bak_with_data_dir() {
    printf '[server]\nport = 6000\nauto_start = false\ndata_dir = "%s"\n' "$1" >"$2"
}
bak_wal_ok() {
    # bak_wal_ok <описание> <data_dir копии> <каталог журнала>
    bak_with_data_dir "$2" "$FT/config-bak-dd"
    WAL_DIR=$3
    reset_fakes
    RUN_UPDATE_CONFIG=none RUN_UPDATE_BAK="$FT/config-bak-dd" RUN_UPDATE_SETUP=wal_setup
    expect "нет конфигурации, $1 — восстановление из копии, установка" 0 \
        run_update "$FT/new-ok" old enabled
    RUN_UPDATE_CONFIG="" RUN_UPDATE_BAK="" RUN_UPDATE_SETUP=""
    installed_is 0.7.0
    if grep -qF "data_dir = \"$2\"" "$FT/openkkm.toml" 2>/dev/null; then
        ok "install.sh: $1: конфигурация восстановлена из копии"
    else
        err "install.sh: $1: конфигурация не восстановлена: $(tr '\n' ';' <"$FT/openkkm.toml" 2>/dev/null)"
    fi
}
bak_wal_ok "data_dir копии совпадает с журналом" "$FT/varlib" "$FT/varlib"
bak_wal_ok "data_dir копии с завершающим /" "$FT/varlib/" "$FT/varlib"
bak_wal_ok "относительный data_dir копии, журнал в прежнем каталоге" "data" "$FT/data"
bak_wal_ok "относительный data_dir копии, журнал в новом каталоге" "data" "$FT/varlib/data"

# bak_wal_mismatch <описание> <data_dir копии> <каталог журнала> [повреждённая]
bak_wal_mismatch() {
    bak_with_data_dir "$2" "$FT/config-bak-dd"
    WAL_DIR=$3
    reset_fakes
    if [ "${4:-}" = broken ]; then
        RUN_UPDATE_CONFIG="$FT/config-broken"
    else
        RUN_UPDATE_CONFIG=none
    fi
    RUN_UPDATE_BAK="$FT/config-bak-dd" RUN_UPDATE_SETUP=wal_setup
    expect "$1 — ошибка до изменений" fail run_update "$FT/new-ok" old enabled
    RUN_UPDATE_CONFIG="" RUN_UPDATE_BAK="" RUN_UPDATE_SETUP=""
    installed_is 0.6.12
    service_state_is 0 "$1: служба не останавливалась"
    if grep -q "systemctl stop" "$FT/log" || [ -e "$FT/dest/openkkm-server.new" ]; then
        err "install.sh: $1: установка что-то изменила: $(tr '\n' ';' <"$FT/log")"
    fi
    if [ "${4:-}" = broken ]; then
        if cmp -s "$FT/openkkm.toml" "$FT/config-broken"; then
            ok "install.sh: $1: конфигурация не заменена копией"
        else
            err "install.sh: $1: конфигурация заменена копией"
        fi
    elif [ -e "$FT/openkkm.toml" ]; then
        err "install.sh: $1: конфигурация создана: $(tr '\n' ';' <"$FT/openkkm.toml")"
    else
        ok "install.sh: $1: конфигурация не восстановлена"
    fi
    if cmp -s "$FT/openkkm.toml.bak" "$FT/config-bak-dd" && [ -s "$WAL_DIR/commands_wal.jsonl" ]; then
        ok "install.sh: $1: копия и журнал не тронуты"
    else
        err "install.sh: $1: копия или журнал изменены"
    fi
    if grep -qF "указывает data_dir = $2" "$FT/stderr" &&
        grep -qF "журнал команд найден в $WAL_DIR/commands_wal.jsonl" "$FT/stderr" &&
        grep -qF "data_dir = \"$WAL_DIR\"" "$FT/stderr"; then
        ok "install.sh: $1: сообщение с путями копии и журнала"
    else
        err "install.sh: $1: нет сообщения о расхождении: $(tr '\n' ';' <"$FT/stderr")"
    fi
}
bak_wal_mismatch "нет конфигурации, data_dir копии $FT/varlib/data, журнал в $FT/varlib" \
    "$FT/varlib/data" "$FT/varlib"
bak_wal_mismatch "повреждённая конфигурация, data_dir копии $FT/varlib/data, журнал в $FT/varlib" \
    "$FT/varlib/data" "$FT/varlib" broken
# Пустой data_dir копии — журнал только в памяти, а журнал на диске есть.
bak_with_data_dir "" "$FT/config-bak-dd"
WAL_DIR="$FT/varlib"
reset_fakes
RUN_UPDATE_CONFIG=none RUN_UPDATE_BAK="$FT/config-bak-dd" RUN_UPDATE_SETUP=wal_setup
expect "нет конфигурации, пустой data_dir копии, журнал на диске — ошибка" fail \
    run_update "$FT/new-ok" old enabled
RUN_UPDATE_CONFIG="" RUN_UPDATE_BAK="" RUN_UPDATE_SETUP=""
if [ ! -e "$FT/openkkm.toml" ] && grep -qF "пустой data_dir" "$FT/stderr"; then
    ok "install.sh: пустой data_dir копии: конфигурация не восстановлена, сообщение есть"
else
    err "install.sh: пустой data_dir копии: $(tr '\n' ';' <"$FT/stderr")"
fi
unset RUN_INSTALL_ERR
rm -rf "$FT/varlib" "$FT/data" "$FT/commands_wal.jsonl"

# Чистая установка без журнала и без копий — конфигурация по умолчанию.
reset_fakes
RUN_UPDATE_CONFIG=none
expect "нет конфигурации, копий и журнала — новая установка с конфигурацией по умолчанию" 0 \
    run_update "$FT/new-ok"
RUN_UPDATE_CONFIG=""
installed_is 0.7.0
if grep -q DEFAULT_CONFIG_MARK "$FT/openkkm.toml" &&
    grep -q '^data_dir = "/var/lib/openkkm"$' "$FT/openkkm.toml"; then
    ok "install.sh: без журнала создана конфигурация по умолчанию"
else
    err "install.sh: без журнала конфигурация по умолчанию не создана: $(tr '\n' ';' <"$FT/openkkm.toml" 2>/dev/null)"
fi

# Успешная установка оставляет 5 последних копий с меткой времени; .bak прежнего
# установщика не удаляется.
backups_many() {
    for d in 01 02 03 04 05 06; do
        cp "$FT/config-orig" "$FT/openkkm.toml.bak.201901$d-000000"
    done
}
reset_fakes
RUN_UPDATE_SETUP=backups_many RUN_UPDATE_BAK="$FT/config-older"
expect "обновление при 6 копиях — успех" 0 run_update "$FT/new-ok" old enabled
RUN_UPDATE_SETUP="" RUN_UPDATE_BAK=""
if [ "$(stamped_backups)" = 5 ] && [ ! -e "$FT/openkkm.toml.bak.20190101-000000" ] &&
    [ ! -e "$FT/openkkm.toml.bak.20190102-000000" ] && [ -e "$FT/openkkm.toml.bak.20190103-000000" ]; then
    ok "install.sh: оставлены 5 последних копий, удалены самые старые"
else
    err "install.sh: очистка копий: $(stamped_backups) шт."
fi
if cmp -s "$FT/openkkm.toml.bak" "$FT/config-older"; then
    ok "install.sh: .bak прежнего установщика не удалён"
else
    err "install.sh: .bak прежнего установщика удалён или изменён"
fi

# Откат: копии (и прежняя .bak, и сделанная при обновлении) не удаляются.
reset_fakes
RUN_UPDATE_SETUP=backups_many
expect "откат при 6 копиях — ошибка установки" fail run_update "$FT/new-broken" old enabled
RUN_UPDATE_SETUP=""
state_restored "откат при 6 копиях" enabled
if [ "$(stamped_backups)" = 7 ]; then
    ok "install.sh: при откате копии не удаляются"
else
    err "install.sh: при откате копий $(stamped_backups), ожидалось 7"
fi

# --- Состояние службы до установки: неизвестный ответ systemctl — ошибка без изменений ---
nothing_changed() {
    installed_is 0.6.12
    file_is "$FT/dest/openkkm.service" OLD-UNIT "$1: юнит не тронут"
    if grep -q "systemctl stop" "$FT/log" || [ -e "$FT/dest/openkkm-server.new" ] ||
        [ -e "$FT/dest/openkkm-server.bak" ] || [ "$(stamped_backups)" != 0 ]; then
        err "install.sh: $1: установка что-то изменила: $(tr '\n' ';' <"$FT/log")"
    else
        ok "install.sh: $1: ничего не изменено"
    fi
    if cmp -s "$FT/openkkm.toml" "$FT/config-orig"; then
        ok "install.sh: $1: конфигурация не изменена"
    else
        err "install.sh: $1: конфигурация изменена"
    fi
}
for text in "bad-state" "" "enabled
disabled"; do
    reset_fakes
    FAKE_ENABLED_TEXT=$text
    shown=$(printf "%s" "$text" | tr "\n" "/")
    export FAKE_ENABLED_TEXT
    expect "is-enabled вернул «$shown» при установленном юните — ошибка" fail \
        run_update "$FT/new-ok" old enabled
    nothing_changed "is-enabled «$shown»"
done
for text in "" "unknown-state"; do
    reset_fakes
    FAKE_ACTIVE_TEXT=$text
    export FAKE_ACTIVE_TEXT
    expect "is-active вернул «$text» — ошибка" fail run_update "$FT/new-ok" old enabled
    nothing_changed "is-active «$text»"
done
# --- Переходные состояния службы (activating, deactivating, reloading) ---
# Запускающаяся служба (activating) — работающая: установщик ждёт стабильного состояния,
# останавливает её, а откат запускает прежнюю версию снова.
reset_fakes
printf 'activating\nactivating\nactive\n' >"$FT/active-queue"
expect "служба запускается (activating → active): новая версия не стартует — откат с запуском" fail \
    run_update "$FT/new-broken" old
log_has "systemctl stop openkkm (# 0.6.12 )"
previous_restored "activating → active"

# Останавливающаяся служба (deactivating → inactive) — остановленная, откат её не запускает.
reset_fakes
printf 'deactivating\ninactive\n' >"$FT/active-queue"
expect "служба останавливается (deactivating → inactive): новая версия не стартует — ошибка" fail \
    run_update "$FT/new-broken" old enabled stopped
service_state_is 3 "deactivating → inactive: служба после отката остановлена"
if grep -qF "restart openkkm (# 0.6.12" "$FT/log"; then
    err "install.sh: откат запустил службу, остановленную до обновления"
else
    ok "install.sh: deactivating → inactive: откат не запускал прежнюю версию"
fi

# Переходное состояние не заканчивается за отведённое время — ошибка без изменений.
for text in reloading activating deactivating; do
    reset_fakes
    printf '%s\n' "$text" "$text" "$text" "$text" "$text" "$text" >"$FT/active-queue"
    expect "служба в состоянии «$text» дольше ожидания — ошибка" fail \
        run_update "$FT/new-ok" old enabled
    nothing_changed "is-active «$text» дольше ожидания"
    service_state_is 0 "«$text»: служба не останавливалась"
done

# Служба после systemctl stop снова работает (Restart=always) — файлы не заменяются,
# новая версия не запускается, прежняя работает.
for after in "active" "inactive
activating"; do
    shown=$(printf "%s" "$after" | tr "\n" "/")
    reset_fakes
    FAKE_AFTER_STOP=$after
    export FAKE_AFTER_STOP
    expect "после остановки служба «$shown» — ошибка до замены файлов" fail \
        run_update "$FT/new-ok" old
    if grep -qF "(# 0.7.0" "$FT/log"; then
        err "install.sh: «$shown»: файлы заменены после незавершённой остановки: $(tr '\n' ';' <"$FT/log")"
    else
        ok "install.sh: «$shown»: файлы не заменялись, новая версия не запускалась"
    fi
    previous_restored "после остановки «$shown»"
done

# Остановленная служба тоже останавливается перед заменой файлов: с Restart=always она
# могла запуститься сама. Запустилась снова — ошибка, после отката она остановлена.
reset_fakes
FAKE_AFTER_STOP="inactive
active"
export FAKE_AFTER_STOP
expect "остановленная служба запустилась сама во время обновления — ошибка" fail \
    run_update "$FT/new-ok" old enabled stopped
log_has "systemctl stop openkkm (# 0.6.12 )"
if grep -qF "(# 0.7.0" "$FT/log"; then
    err "install.sh: остановленная служба: файлы заменены, хотя служба запустилась снова"
else
    ok "install.sh: остановленная служба запустилась снова — файлы не заменялись"
fi
service_state_is 3 "остановленная до обновления служба после отката остановлена"
state_restored "остановленная служба запустилась сама" enabled
reset_fakes
printf 'inactive\n' >"$FT/active-queue"
expect "обновление остановленной службы — успех" 0 run_update "$FT/new-ok" old enabled stopped
installed_is 0.7.0
log_before "systemctl stop openkkm" "systemctl daemon-reload"
unset FAKE_AFTER_STOP

# Прежние версии systemd о неустановленном юните пишут только в stderr: первая установка.
reset_fakes
FAKE_ENABLED_TEXT=""
export FAKE_ENABLED_TEXT
expect "первая установка, is-enabled без вывода (прежний systemd) — успех" 0 run_update "$FT/new-ok"
installed_is 0.7.0

# --- Режим пакета (.deb/.rpm): install.sh --package-configure и --package-remove ---
# Тот же путь установки, что и вручную; отличия: при обновлении состояние службы и
# конфигурация остаются как были, без работающего systemd служба не трогается.
# $FT/run-systemd — «работающий systemd» (каталог есть), $FT/no-systemd — нет.
mkdir -p "$FT/run-systemd"
package_update() {
    # shellcheck disable=SC2034 # переменные install.sh (загружен в run_install_fn)
    PACKAGE_MODE=1
    SYSTEMD_RUN_DIR=${TEST_SYSTEMD_RUN_DIR:-$FT/run-systemd}
    detect_systemd
    detect_previous_install
    update_binary "$1"
}
run_package_update() {
    RUN_UPDATE_FN=package_update run_update "$@"
}
config_unchanged() {
    if cmp -s "$FT/openkkm.toml" "$FT/config-orig"; then
        ok "install.sh: $1: конфигурация не изменена (auto_start тоже)"
    else
        err "install.sh: $1: конфигурация изменена: $(tr '\n' ';' <"$FT/openkkm.toml")"
    fi
}
log_lacks() {
    if grep -qF -- "$1" "$FT/log"; then
        err "install.sh: $2: в журнале «$1»: $(tr '\n' ';' <"$FT/log")"
    else
        ok "install.sh: $2"
    fi
}

reset_fakes
expect "пакет: обновление работающей включённой службы — успех" 0 \
    run_package_update "$FT/new-ok" old enabled
installed_is 0.7.0
log_before "version 0.7.0" "systemctl stop openkkm"
log_has "systemctl restart openkkm (# 0.7.0 )"
service_state_is 0 "пакет: служба работает с новой версией"
file_is "$FT/enabled" enabled "пакет: автозапуск остался включённым"
config_unchanged "пакет: обновление"
if [ "$(stamped_backups)" = 1 ]; then
    ok "install.sh: пакет: копия конфигурации openkkm.toml.bak.<дата-время> сохранена"
else
    err "install.sh: пакет: копий конфигурации $(stamped_backups), ожидалась 1"
fi

reset_fakes
printf 'inactive\n' >"$FT/active-queue"
expect "пакет: обновление остановленной службы с выключенным автозапуском — успех" 0 \
    run_package_update "$FT/new-ok" old disabled stopped
installed_is 0.7.0
log_has "systemctl stop openkkm"
log_lacks "systemctl restart" "пакет: остановленная служба не запускалась"
log_lacks "systemctl enable" "пакет: выключенный автозапуск не включался"
service_state_is 3 "пакет: служба осталась остановленной"
file_is "$FT/enabled" disabled "пакет: автозапуск остался выключенным"
config_unchanged "пакет: остановленная служба"

reset_fakes
printf 'inactive\n' >"$FT/active-queue"
expect "пакет: обновление остановленной службы с включённым автозапуском — успех" 0 \
    run_package_update "$FT/new-ok" old enabled stopped
log_lacks "systemctl restart" "пакет: остановленная служба с автозапуском не запускалась"
service_state_is 3 "пакет: служба с автозапуском осталась остановленной"
file_is "$FT/enabled" enabled "пакет: автозапуск остался включённым"

reset_fakes
expect "пакет: первая установка — автозапуск, запуск и auto_start = true, как у install.sh" 0 \
    run_package_update "$FT/new-ok"
installed_is 0.7.0
file_is "$FT/enabled" enabled "пакет: первая установка: юнит включён"
service_state_is 0 "пакет: первая установка: служба работает"
if [ "$(install_fn_out server_value "$FT/openkkm.toml" auto_start)" = true ]; then
    ok "install.sh: пакет: первая установка: auto_start = true"
else
    err "install.sh: пакет: первая установка: в конфигурации не auto_start = true"
fi

reset_fakes
expect "пакет: новая версия не стартует — откат, прежняя версия работает" fail \
    run_package_update "$FT/new-broken" old enabled
previous_restored "пакет: новая версия не стартует" enabled
file_is "$FT/enabled" enabled "пакет: после отката автозапуск включён"

reset_fakes
expect "пакет: новый бинарник не запускается — ошибка до остановки службы" fail \
    run_package_update "$FT/new-norun" old enabled
installed_is 0.6.12
log_lacks "systemctl stop" "пакет: служба не останавливалась"

# Без работающего systemd (контейнер, chroot): файлы ставятся, служба не трогается.
reset_fakes
TEST_SYSTEMD_RUN_DIR="$FT/no-systemd"
export TEST_SYSTEMD_RUN_DIR
expect "пакет без systemd: первая установка — успех" 0 run_package_update "$FT/new-ok"
installed_is 0.7.0
file_is "$FT/dest/openkkm.service" NEW-UNIT "пакет без systemd: юнит установлен"
file_is "$FT/enabled" enabled "пакет без systemd: автозапуск включён (ссылки юнита)"
for c in "systemctl stop" "systemctl restart" "systemctl daemon-reload" "udevadm"; do
    log_lacks "$c" "пакет без systemd: нет «$c»"
done
reset_fakes
expect "пакет без systemd: обновление — успех, конфигурация не меняется" 0 \
    run_package_update "$FT/new-ok" old enabled stopped
installed_is 0.7.0
config_unchanged "пакет без systemd: обновление"
log_lacks "systemctl stop" "пакет без systemd: обновление без systemctl stop"
reset_fakes
FAKE_FAIL_ONCE=enable
export FAKE_FAIL_ONCE
expect "пакет без systemd: сбой systemctl enable — предупреждение, не откат" 0 \
    run_package_update "$FT/new-ok"
installed_is 0.7.0
reset_fakes
FAKE_FAIL_ONCE="mv"
export FAKE_FAIL_ONCE
expect "пакет без systemd: сбой mv — ошибка и возврат прежних файлов" fail \
    run_package_update "$FT/new-ok" old enabled stopped
installed_is 0.6.12
state_restored "пакет без systemd: сбой mv" enabled
unset TEST_SYSTEMD_RUN_DIR

# Журнал команд без конфигурации — и в режиме пакета конфигурация по умолчанию не создаётся.
reset_fakes
WAL_DIR="$FT/varlib"
RUN_UPDATE_CONFIG=none RUN_UPDATE_SETUP=wal_setup
expect "пакет: нет конфигурации, есть журнал команд — ошибка" fail run_package_update "$FT/new-ok"
RUN_UPDATE_CONFIG="" RUN_UPDATE_SETUP=""
if [ -e "$FT/openkkm.toml" ] || [ -e "$FT/dest/openkkm-server" ]; then
    err "install.sh: пакет: при журнале без конфигурации что-то установлено"
else
    ok "install.sh: пакет: при журнале без конфигурации ничего не установлено"
fi
rm -rf "$FT/varlib"

# Удаление пакета: служба остановлена, автозапуск выключен, файлы удалены; конфигурация,
# копии и данные остаются. Служба не останавливается — ошибка, файлы не тронуты.
package_remove_case() {
    # shellcheck disable=SC2034 # переменная install.sh
    SYSTEMD_RUN_DIR=${TEST_SYSTEMD_RUN_DIR:-$FT/run-systemd}
    package_remove
}
run_package_remove() {
    rm -rf "$FT/dest"
    mkdir -p "$FT/dest" "$FT/varlib"
    cp "$FT/config-orig" "$FT/openkkm.toml"
    cp "$FT/config-orig" "$FT/openkkm.toml.bak.20260101-000000"
    printf '%s\n' '{"id":"cmd-1"}' >"$FT/varlib/commands_wal.jsonl"
    fake_bin "$FT/dest/openkkm-server" 0.7.0
    for f in openkkm-server.bak openkkm-server.new openkkm.service openkkm.service.bak 99-openkkm.rules 99-openkkm.rules.bak; do
        printf 'X\n' >"$FT/dest/$f"
    done
    printf 'enabled\n' >"$FT/enabled"
    printf '0\n' >"$FT/state"
    FAKE_STATE="$FT/state" FAKE_BIN="$FT/dest/openkkm-server" TEST_DEST_DIR="$FT/dest" \
        run_install_fn package_remove_case
}
remove_kept_data() {
    config_unchanged "$1"
    if [ -e "$FT/openkkm.toml.bak.20260101-000000" ] && [ -e "$FT/varlib/commands_wal.jsonl" ]; then
        ok "install.sh: $1: копия конфигурации и журнал команд сохранены"
    else
        err "install.sh: $1: удалены копия конфигурации или журнал команд"
    fi
}
reset_fakes
expect "пакет: удаление — успех" 0 run_package_remove
log_before "systemctl stop openkkm" "systemctl disable openkkm"
log_has "systemctl daemon-reload"
service_state_is 3 "пакет: удаление: служба остановлена"
file_is "$FT/enabled" disabled "пакет: удаление: автозапуск выключен"
left=$(ls -A "$FT/dest")
if [ -z "$left" ]; then
    ok "install.sh: пакет: удаление: бинарник, юнит, правила и их копии удалены"
else
    err "install.sh: пакет: удаление: остались файлы: $left"
fi
remove_kept_data "пакет: удаление"

reset_fakes
: >"$FT/stuck"
expect "пакет: удаление, служба не останавливается — ошибка" fail run_package_remove
rm -f "$FT/stuck"
installed_is 0.7.0
file_is "$FT/dest/openkkm.service" X "пакет: служба не остановилась: юнит не удалён"
file_is "$FT/enabled" enabled "пакет: служба не остановилась: автозапуск не тронут"
remove_kept_data "пакет: удаление прервано"

reset_fakes
TEST_SYSTEMD_RUN_DIR="$FT/no-systemd"
export TEST_SYSTEMD_RUN_DIR
expect "пакет без systemd: удаление — успех" 0 run_package_remove
unset TEST_SYSTEMD_RUN_DIR
log_lacks "systemctl stop" "пакет без systemd: удаление без systemctl stop"
log_has "systemctl disable openkkm"
if [ -z "$(ls -A "$FT/dest")" ]; then
    ok "install.sh: пакет без systemd: удаление: файлы удалены"
else
    err "install.sh: пакет без systemd: удаление: остались файлы"
fi
remove_kept_data "пакет без systemd: удаление"

# --- Порт OpenKKM занят другой программой: обнаружение, вопрос, остановка, возврат ---
# Заглушки: ss (вывод из FAKE_SS_OUT; FAKE_SS_FAIL=1 — ss недоступен), дерево /proc в
# $FT/proc (OPENKKM_PROC_ROOT), readlink (дескриптор — файл с текстом ссылки), systemctl
# для чужих юнитов (FAKE_OTHER_*). Порт в тестовой конфигурации — 6000 (0x1770).
mkdir -p "$FT/proc/net" "$FT/proc/4242/fd" "$FT/proc/4243/fd" "$FT/proc/1/fd" "$FT/proc/5000/fd"
printf '%s\n' \
    '  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode' \
    '   0: 00000000:1770 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 777 1 0 100 0 0 10 0' \
    '   1: 0100007F:1771 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 778 1 0 100 0 0 10 0' \
    >"$FT/proc/net/tcp"
printf '%s\n' '  sl  local_address remote_address st' >"$FT/proc/net/tcp6"
printf 'kassa-web\n' >"$FT/proc/4242/comm"
printf '0::/system.slice/kassa-web.service\n' >"$FT/proc/4242/cgroup"
printf 'socket:[777]\n' >"$FT/proc/4242/fd/7"
printf '/dev/null\n' >"$FT/proc/4242/fd/0"
printf 'kassa-web\n' >"$FT/proc/4243/comm"
printf '0::/system.slice/kassa-web.service\n' >"$FT/proc/4243/cgroup"
printf 'socket:[778]\n' >"$FT/proc/4243/fd/3"
printf 'systemd\n' >"$FT/proc/1/comm"
printf '0::/init.scope\n' >"$FT/proc/1/cgroup"
printf 'openkkm-server\n' >"$FT/proc/5000/comm"
printf '0::/system.slice/openkkm.service\n' >"$FT/proc/5000/cgroup"
cat >"$FT/bin/ss" <<'EOF2'
#!/bin/sh
[ "${FAKE_SS_FAIL:-0}" != 1 ] || exit 1
cat "$FAKE_SS_OUT"
EOF2
cat >"$FT/bin/readlink" <<'EOF2'
#!/bin/sh
[ -f "$1" ] || exit 1
cat "$1"
EOF2
chmod +x "$FT/bin/ss" "$FT/bin/readlink"
cat >"$FT/ss-foreign" <<'EOF2'
State  Recv-Q Send-Q Local Address:Port  Peer Address:Port Process
LISTEN 0      128          0.0.0.0:6000       0.0.0.0:*     users:(("kassa-web",pid=4242,fd=7),("kassa-web",pid=4243,fd=7))
LISTEN 0      128          0.0.0.0:60001      0.0.0.0:*     users:(("other",pid=99,fd=3))
LISTEN 0      128             [::]:6000          [::]:*     users:(("kassa-web",pid=4242,fd=8))
EOF2
cat >"$FT/ss-own" <<'EOF2'
State  Recv-Q Send-Q Local Address:Port  Peer Address:Port Process
LISTEN 0      128          0.0.0.0:6000       0.0.0.0:*     users:(("openkkm-server",pid=5000,fd=9))
EOF2
cat >"$FT/ss-init" <<'EOF2'
LISTEN 0      4096         0.0.0.0:6000       0.0.0.0:*     users:(("systemd",pid=1,fd=40))
EOF2
cat >"$FT/ss-noproc" <<'EOF2'
LISTEN 0      128          0.0.0.0:6000       0.0.0.0:*
EOF2
cp "$FT/config-orig" "$FT/openkkm.toml"

OPENKKM_PROC_ROOT="$FT/proc"
RUN_INSTALL_OUT="$FT/out"
export OPENKKM_PROC_ROOT RUN_INSTALL_OUT

# conflict_run <функция> — вызов функции install.sh с заглушками; ввод — CONFLICT_INPUT,
# вывод ss — CONFLICT_SS (файл в $FT); вывод установщика — в $FT/out и $FT/out.err.
conflict_run() {
    rm -f "$FT/out" "$FT/out.err"
    FAKE_SS_OUT="$FT/${CONFLICT_SS:-ss-foreign}"
    export FAKE_SS_OUT
    printf '%s' "${CONFLICT_INPUT:-}" | RUN_INSTALL_ERR="$FT/out.err" run_install_fn "$@"
}
out_has() {
    if cat "$FT/out" "$FT/out.err" 2>/dev/null | grep -qF -- "$1"; then
        ok "install.sh: в выводе «$1»"
    else
        err "install.sh: нет «$1» в выводе: $(cat "$FT/out" "$FT/out.err" 2>/dev/null | tr '\n' ';')"
    fi
}
reset_conflict() {
    reset_fakes
    rm -rf "$FT/varlib" "$FT/installer"
    unset CONFLICT_INPUT CONFLICT_SS FAKE_SS_FAIL FAKE_OTHER_RC
    OPENKKM_INTERACTIVE=0 OPENKKM_STOP_CONFLICTING=0
    export OPENKKM_INTERACTIVE OPENKKM_STOP_CONFLICTING
}

reset_conflict
conflict_run port_listener_pids 6000 || true
got=$(cat "$FT/out")
if [ "$got" = "4242 kassa-web
4243 kassa-web" ]; then
    ok "install.sh: владельцы порта из ss -ltnp (без повторов, порт 60001 не путается с 6000)"
else
    err "install.sh: port_listener_pids по ss: «$got»"
fi
FAKE_SS_FAIL=1
export FAKE_SS_FAIL
conflict_run port_listener_pids 6000 || true
unset FAKE_SS_FAIL
got=$(cat "$FT/out")
if [ "$got" = "4242 kassa-web" ]; then
    ok "install.sh: без ss владелец порта найден по /proc/net/tcp и /proc/<pid>/fd"
else
    err "install.sh: port_listener_pids по /proc: «$got»"
fi
conflict_run unit_of_pid 4242 || true
got=$(cat "$FT/out")
if [ "$got" = kassa-web.service ]; then
    ok "install.sh: служба процесса по /proc/<pid>/cgroup"
else
    err "install.sh: unit_of_pid: «$got»"
fi

reset_conflict
expect "порт занят чужой службой, без терминала — служба не тронута, установка продолжается" 0 \
    conflict_run check_port_conflicts
log_lacks "disable --now" "чужая служба без подтверждения не отключается"
out_has "порт 6000 уже занят: процесс «kassa-web» (PID 4242), служба systemd kassa-web.service"
out_has "systemctl disable --now kassa-web.service"
out_has "--stop-conflicting"

reset_conflict
OPENKKM_INTERACTIVE=1
CONFLICT_INPUT='n
'
expect "терминал, ответ «нет» — служба не тронута" 0 conflict_run check_port_conflicts
log_lacks "disable --now" "ответ «нет»: служба не отключена"
out_has "остановить и отключить kassa-web.service? [y/N]"

reset_conflict
OPENKKM_INTERACTIVE=1
CONFLICT_INPUT='y
'
expect "терминал, ответ «да» — служба остановлена и отключена" 0 conflict_run check_port_conflicts
log_has "systemctl is-enabled kassa-web.service"
log_has "systemctl disable --now kassa-web.service"
if [ "$(grep -c 'disable --now' "$FT/log")" = 1 ]; then
    ok "install.sh: служба двух процессов отключается один раз"
else
    err "install.sh: disable --now вызван $(grep -c 'disable --now' "$FT/log") раз"
fi
file_is "$FT/installer/disabled-conflicts.list" "kassa-web.service enabled active" \
    "отключённая служба записана для возврата"

reset_conflict
OPENKKM_STOP_CONFLICTING=1
expect "--stop-conflicting без терминала — служба отключена без вопроса" 0 conflict_run check_port_conflicts
log_has "systemctl disable --now kassa-web.service"
expect "повторное отключение не затирает записанное состояние" 0 conflict_run check_port_conflicts
file_is "$FT/installer/disabled-conflicts.list" "kassa-web.service enabled active" \
    "в списке одна запись о службе"

reset_conflict
OPENKKM_STOP_CONFLICTING=1
FAKE_OTHER_RC=1
export FAKE_OTHER_RC
expect "служба не останавливается — сообщение, установка продолжается" 0 conflict_run check_port_conflicts
out_has "не удалось остановить службу kassa-web.service"
if [ -e "$FT/installer/disabled-conflicts.list" ]; then
    err "install.sh: неостановленная служба записана как отключённая"
else
    ok "install.sh: неостановленная служба не записана как отключённая"
fi

reset_conflict
OPENKKM_INTERACTIVE=1
CONFLICT_INPUT='y
'
check_package_conflict() {
    # shellcheck disable=SC2034 # переменная install.sh (загружен в run_install_fn)
    PACKAGE_MODE=1
    check_port_conflicts
}
expect "режим пакета без ключа — служба не тронута даже при ответе «да»" 0 conflict_run check_package_conflict
log_lacks "disable --now" "режим пакета: служба не отключена"

for c in ss-own ss-init ss-noproc; do
    reset_conflict
    OPENKKM_STOP_CONFLICTING=1
    CONFLICT_SS=$c
    expect "$c: с --stop-conflicting ничего не останавливается" 0 conflict_run check_port_conflicts
    log_lacks "disable" "$c: systemctl disable не вызывался"
done
out_has "ss -ltnp | grep :6000"
reset_conflict
CONFLICT_SS=ss-init
expect "порт открыт systemd (PID 1) — подсказка про сокеты" 0 conflict_run check_port_conflicts
out_has "systemctl list-sockets"

reset_conflict
mkdir -p "$FT/varlib" "$FT/installer"
printf 'kassa-web.service enabled active\nidle.service disabled inactive\nbad;name.service enabled active\n' \
    >"$FT/installer/disabled-conflicts.list"
expect "--restore-conflicting — службы возвращены" 0 conflict_run restore_conflicting
log_has "systemctl enable kassa-web.service"
log_has "systemctl start kassa-web.service"
log_lacks "idle.service" "выключенная до отключения служба не включается"
log_lacks "bad;name" "недопустимое имя службы не передаётся systemctl"
if [ -e "$FT/installer/disabled-conflicts.list" ]; then
    err "install.sh: список отключённых служб остался после возврата"
else
    ok "install.sh: список отключённых служб удалён после возврата"
fi
out_has "снова займут порт 6000"

reset_conflict
mkdir -p "$FT/varlib" "$FT/installer"
printf 'kassa-web.service enabled active\n' >"$FT/installer/disabled-conflicts.list"
FAKE_OWNER=openkkm
export FAKE_OWNER
expect "--restore-conflicting: список не root — отказ" fail conflict_run restore_conflicting
log_lacks "systemctl enable" "чужой список не используется"

# Список отключённых служб: каталог root вне каталога данных, ссылки не используются.
reset_conflict
OPENKKM_STOP_CONFLICTING=1
expect "отключённая служба записана в каталог установщика" 0 conflict_run check_port_conflicts
file_is "$FT/installer/disabled-conflicts.list" "kassa-web.service enabled active" \
    "список — в каталоге установщика, а не в каталоге данных"
log_has "chmod 0755 $FT/installer"
if [ -e "$FT/varlib/disabled-conflicts.list" ]; then
    err "install.sh: список записан в каталог данных службы"
else
    ok "install.sh: в каталоге данных службы списка нет"
fi
leftover=$(find "$FT/installer" -maxdepth 1 -name '.disabled-conflicts.*' | head -n 1)
if [ -n "$leftover" ]; then
    err "install.sh: после записи списка остался временный файл"
else
    ok "install.sh: список записан через временный файл без остатков"
fi

# Символические ссылки (в Git Bash для Windows — только с MSYS=winsymlinks:nativestrict).
mkdir -p "$FT/lncheck"
: >"$FT/lncheck/t"
ln -s "$FT/lncheck/t" "$FT/lncheck/l" 2>/dev/null || true
if [ -L "$FT/lncheck/l" ]; then
    rm -rf "$FT/lncheck"
    plant_link() {
        # plant_link <цель> <ссылка>
        mkdir -p "$(dirname "$2")"
        ln -s "$1" "$2"
    }
    wal_text='{"seq":1,"op":"sale"}'

    # Ссылка на журнал команд вместо списка: запись отклонена, WAL не тронут.
    reset_conflict
    mkdir -p "$FT/varlib"
    printf '%s\n' "$wal_text" >"$FT/varlib/commands_wal.jsonl"
    plant_link "$FT/varlib/commands_wal.jsonl" "$FT/installer/disabled-conflicts.list"
    OPENKKM_STOP_CONFLICTING=1
    expect "ссылка на журнал команд вместо списка — запись отклонена, установка продолжается" 0 \
        conflict_run check_port_conflicts
    file_is "$FT/varlib/commands_wal.jsonl" "$wal_text" "журнал команд не изменён ссылкой"
    log_lacks "commands_wal.jsonl" "владелец и права журнала команд не меняются"
    out_has "символическая ссылка"
    out_has "systemctl enable --now kassa-web.service"
    if [ -L "$FT/installer/disabled-conflicts.list" ]; then
        ok "install.sh: подложенная ссылка не заменена файлом молча"
    else
        err "install.sh: подложенная ссылка исчезла"
    fi

    # Ссылка на конфигурацию: права 0644 ей не выставляются.
    reset_conflict
    cp "$FT/config-orig" "$FT/openkkm.toml"
    plant_link "$FT/openkkm.toml" "$FT/installer/disabled-conflicts.list"
    OPENKKM_STOP_CONFLICTING=1
    expect "ссылка на конфигурацию вместо списка — запись отклонена" 0 conflict_run check_port_conflicts
    log_lacks "openkkm.toml" "права и владелец конфигурации не меняются"
    if cmp -s "$FT/config-orig" "$FT/openkkm.toml"; then
        ok "install.sh: конфигурация не изменена ссылкой"
    else
        err "install.sh: конфигурация изменена через ссылку"
    fi

    # Сам каталог установщика — ссылка в каталог данных службы.
    reset_conflict
    mkdir -p "$FT/varlib"
    plant_link "$FT/varlib" "$FT/installer"
    OPENKKM_STOP_CONFLICTING=1
    expect "каталог установщика — ссылка — запись отклонена" 0 conflict_run check_port_conflicts
    if [ -e "$FT/varlib/disabled-conflicts.list" ]; then
        err "install.sh: список записан по ссылке на каталог данных"
    else
        ok "install.sh: по ссылке на каталог данных ничего не записано"
    fi
    expect "--restore-conflicting: каталог установщика — ссылка — отказ" fail \
        conflict_run restore_conflicting
    log_lacks "systemctl enable" "по ссылке на каталог службы ничего не возвращается"

    # Ссылка в прежнем месте (каталог данных): запись идёт в каталог установщика, WAL цел.
    reset_conflict
    mkdir -p "$FT/varlib"
    printf '%s\n' "$wal_text" >"$FT/varlib/commands_wal.jsonl"
    plant_link "$FT/varlib/commands_wal.jsonl" "$FT/varlib/disabled-conflicts.list"
    OPENKKM_STOP_CONFLICTING=1
    expect "ссылка в прежнем месте списка не используется" 0 conflict_run check_port_conflicts
    file_is "$FT/varlib/commands_wal.jsonl" "$wal_text" "журнал команд не изменён (прежнее место)"
    file_is "$FT/installer/disabled-conflicts.list" "kassa-web.service enabled active" \
        "список записан в каталог установщика"

    # --restore-conflicting по ссылке: отказ, systemctl не вызывается, WAL цел.
    reset_conflict
    mkdir -p "$FT/varlib" "$FT/installer"
    printf 'kassa-web.service enabled active\n' >"$FT/varlib/commands_wal.jsonl"
    plant_link "$FT/varlib/commands_wal.jsonl" "$FT/installer/disabled-conflicts.list"
    expect "--restore-conflicting: список — ссылка — отказ" fail conflict_run restore_conflicting
    log_lacks "systemctl enable" "список по ссылке не используется"
    file_is "$FT/varlib/commands_wal.jsonl" "kassa-web.service enabled active" \
        "журнал команд не изменён при возврате"
else
    rm -rf "$FT/lncheck"
    echo "  пропуск: символьные ссылки не поддерживаются (Git Bash без MSYS=winsymlinks:nativestrict) — случаи «список отключённых служб — ссылка»"
fi

# Прежнее место списка (каталог данных, сборки до 0.8.0) при возврате не читается.
reset_conflict
mkdir -p "$FT/varlib"
printf 'kassa-web.service enabled active\n' >"$FT/varlib/disabled-conflicts.list"
expect "--restore-conflicting: список в каталоге данных не используется" 0 conflict_run restore_conflicting
log_lacks "systemctl enable" "службы из прежнего места не возвращаются"
out_has "прежнее место списка) не используется"

# Каталог установщика не root — запись отклонена.
reset_conflict
mkdir -p "$FT/installer"
FAKE_OWNER=openkkm
export FAKE_OWNER
OPENKKM_STOP_CONFLICTING=1
expect "каталог установщика не root — запись отклонена" 0 conflict_run check_port_conflicts
out_has "а не root: список отключённых служб не записан"
if [ -e "$FT/installer/disabled-conflicts.list" ]; then
    err "install.sh: список записан в каталог не root"
else
    ok "install.sh: в каталог не root ничего не записано"
fi

reset_conflict
rm -rf "$FT/proc" "$FT/varlib" "$FT/installer"
unset OPENKKM_PROC_ROOT RUN_INSTALL_OUT OPENKKM_INTERACTIVE OPENKKM_STOP_CONFLICTING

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

# Описание релиза: скрипт проверки, передача в публикацию и обязательная подпись — в
# действующем release.yml и в шаблоне публичного релиза.
NOTES_CHECK=$DIR/../../scripts/check-release-notes.sh
RT=$(mktemp -d)
printf '## Что нового\n\n- Первый пункт.\n' >"$RT/v1.2.3.md"
printf '## Что нового\n\nПунктов нет.\n- \n' >"$RT/v1.2.4.md"
if sh "$NOTES_CHECK" v1.2.3 "$RT" >/dev/null 2>&1; then
    ok "check-release-notes.sh: принято описание с пунктом"
else
    err "check-release-notes.sh: отклонено описание с пунктом"
fi
for bad in v1.2.4 v1.2.5 ""; do
    if sh "$NOTES_CHECK" "$bad" "$RT" >/dev/null 2>&1; then
        err "check-release-notes.sh: принято пустое или отсутствующее описание «$bad»"
    else
        ok "check-release-notes.sh: отклонено пустое или отсутствующее описание «$bad»"
    fi
done
rm -rf "$RT"
WORKSPACE_VERSION=$(awk '/^\[/ { s = ($0 ~ /^\[workspace\.package\]/) }
    s && /^version[[:space:]]*=/ { split($0, v, "\""); print v[2]; exit }' "$DIR/../../Cargo.toml")
if sh "$NOTES_CHECK" "v$WORKSPACE_VERSION" >/dev/null 2>&1; then
    ok "есть описание релиза v$WORKSPACE_VERSION"
else
    err "нет описания релиза docs/releases/v$WORKSPACE_VERSION.md с пунктами «- »"
fi
for f in "$RELEASE_YML" "$DIR/../../docs/workflows/release.yml"; do
    [ -f "$f" ] || continue
    name=${f#"$DIR/../../"}
    if awk '/^  version:/ { s = 1; next } /^  [a-z]/ { s = 0 }
        s && /run: sh scripts\/check-release-notes\.sh "\$GITHUB_REF_NAME"/ { f = 1 } END { exit !f }' "$f"; then
        ok "$name: описание релиза проверяется до сборки"
    else
        err "$name: в задаче version нет вызова scripts/check-release-notes.sh"
    fi
    # Код получают до скачивания файлов: checkout очищает рабочий каталог.
    if awk '/^  publish:/ { s = 1; next } /^  [a-z]/ { s = 0 }
        s && /uses: actions\/checkout@/ { c = 1 }
        s && /uses: actions\/download-artifact@/ { d = c }
        s && d && /^ *body_path: docs\/releases\/\$\{\{ github\.ref_name \}\}\.md/ { f = 1 }
        END { exit !f }' "$f"; then
        ok "$name: описание передаётся в публикацию"
    else
        err "$name: описание docs/releases/<тег>.md не передаётся в публикацию (checkout, body_path)"
    fi
    if awk '/^      - name: / { s = /Подпись Ed25519/ }
        s && /if \[ -z "\$UPDATE_SIGNING_KEY" \]; then/ { k = 1; next }
        s && k && /^ *exit 1$/ { f = 1 }
        k && /^ *fi$/ { k = 0 }
        END { exit !f }' "$f"; then
        ok "$name: без ключа подписи выпуск останавливается"
    else
        err "$name: без UPDATE_SIGNING_KEY релиз публикуется без подписи"
    fi
done

# --- Пакеты .deb и .rpm: описание nfpm и скрипты сопровождения ---------------------
PKG_DIR=$DIR/package
NFPM_YAML=$DIR/nfpm.yaml
BUILD_PKG=$DIR/../../scripts/build-linux-packages.sh
TEST_PKG=$DIR/../../scripts/test-linux-packages.sh
echo "Пакеты: $NFPM_YAML, $PKG_DIR"
for f in "$NFPM_YAML" "$PKG_DIR/postinst" "$PKG_DIR/prerm" "$PKG_DIR/postrm" "$PKG_DIR/copyright" \
    "$BUILD_PKG" "$TEST_PKG"; do
    [ -f "$f" ] || err "нет файла $f"
done
for f in "$PKG_DIR/postinst" "$PKG_DIR/prerm" "$PKG_DIR/postrm" "$BUILD_PKG" "$TEST_PKG"; do
    if sh -n "$f"; then
        ok "$(basename "$f"): синтаксис POSIX sh"
    else
        err "$(basename "$f"): синтаксическая ошибка"
    fi
done
# Пакет кладёт файлы туда, где их ждут скрипты: install.sh в режиме пакета берёт бинарник
# рядом с собой (openkkm-server), юнит и правила — из того же каталога.
for d in 'dst: /usr/lib/openkkm/openkkm-server' 'dst: /usr/lib/openkkm/install.sh' \
    'dst: /usr/lib/openkkm/openkkm.service' 'dst: /usr/lib/openkkm/99-openkkm.rules' \
    'dst: /usr/share/doc/openkkm/copyright' 'postinstall: packaging/linux/package/postinst' \
    'preremove: packaging/linux/package/prerm' 'postremove: packaging/linux/package/postrm' \
    '- libc6 (>= 2.28)' '- libc.so.6(GLIBC_2.28)(64bit)' '- systemd'; do
    require_line "$NFPM_YAML" "$d"
done
# Пакет не владеет файлами в /etc, /usr/local и /var: конфигурацию и данные пакетный
# менеджер не перезаписывает и не удаляет, а живые файлы ставит install.sh.
if grep -v '^[[:space:]]*#' "$NFPM_YAML" | grep -E '^[[:space:]]*dst:' | grep -qE 'dst: /(etc|var|usr/local)/'; then
    err "nfpm.yaml: пакет владеет файлом в /etc, /var или /usr/local"
else
    ok "nfpm.yaml: в /etc, /var и /usr/local пакет файлов не ставит"
fi
# shellcheck disable=SC2016 # ищется буквальный текст
if grep -qF 'BIN_SRC=$SCRIPT_DIR/openkkm-server' "$INSTALL"; then
    ok "install.sh: в режиме пакета бинарник — рядом со скриптом (openkkm-server)"
else
    err "install.sh: в режиме пакета бинарник не берётся из \$SCRIPT_DIR/openkkm-server"
fi
# postrm выполняется после удаления файлов пакета и не может подключить install.sh: пути
# конфигурации, данных и каталоги поиска журнала команд должны совпадать.
for v in CONFIG_DIR CONFIG_FILE DATA_DIR; do
    a=$(sed -n "s/^$v=//p" "$INSTALL" | head -n 1)
    b=$(sed -n "s/^$v=//p" "$PKG_DIR/postrm" | head -n 1)
    if [ -n "$a" ] && [ "$a" = "$b" ]; then
        ok "postrm: $v=$a — как в install.sh"
    else
        err "postrm: $v=«$b», в install.sh «$a»"
    fi
done
wal_dirs() {
    # shellcheck disable=SC2016 # ищется буквальный текст
    grep -F 'for d in "$DATA_DIR" ' "$1" | head -n 1 | sed 's/^[[:space:]]*//'
}
if [ -n "$(wal_dirs "$INSTALL")" ] && [ "$(wal_dirs "$INSTALL")" = "$(wal_dirs "$PKG_DIR/postrm")" ]; then
    ok "postrm: каталоги журнала команд — как в install.sh"
else
    err "postrm: каталоги журнала команд расходятся с install.sh: «$(wal_dirs "$PKG_DIR/postrm")» и «$(wal_dirs "$INSTALL")»"
fi

# Скрипты сопровождения: какой режим install.sh вызывается при каждом аргументе deb и rpm.
PT=$(mktemp -d)
cat >"$PT/install.sh" <<'EOF2'
printf '%s\n' "$*" >>"$PKG_LOG"
EOF2
for s in postinst prerm; do
    sed "s|/usr/lib/openkkm/install.sh|$PT/install.sh|" "$PKG_DIR/$s" >"$PT/$s"
done
# hook <скрипт> <аргумент> <ожидаемый вызов install.sh или пусто>
hook() {
    : >"$PT/log"
    if ! PKG_LOG="$PT/log" sh "$PT/$1" "$2" 1.0 >/dev/null 2>&1; then
        err "$1 $2: ненулевой код"
        return
    fi
    got=$(cat "$PT/log")
    if [ "$got" = "$3" ]; then
        ok "$1 $2: ${3:-install.sh не вызывается}"
    else
        err "$1 $2: ожидалось «$3», вызвано «$got»"
    fi
}
for a in configure 1 2; do
    hook postinst "$a" --package-configure
done
for a in abort-upgrade abort-remove abort-deconfigure; do
    hook postinst "$a" ""
done
for a in remove 0; do
    hook prerm "$a" --package-remove
done
for a in upgrade 1 2 deconfigure failed-upgrade; do
    hook prerm "$a" ""
done
# postrm purge: конфигурация, копии и блокировка удаляются; журнал команд и данные — нет.
mkdir -p "$PT/etc/data" "$PT/var"
sed -e "s|^CONFIG_DIR=.*|CONFIG_DIR=$PT/etc|" -e "s|^CONFIG_FILE=.*|CONFIG_FILE=$PT/etc/openkkm.toml|" \
    -e "s|^DATA_DIR=.*|DATA_DIR=$PT/var|" "$PKG_DIR/postrm" >"$PT/postrm"
postrm_setup() {
    for f in openkkm.toml openkkm.toml.lock openkkm.toml.bak openkkm.toml.bak.20260101-000000; do
        printf 'x\n' >"$PT/etc/$f"
    done
    printf '{}\n' >"$PT/var/commands_wal.jsonl"
    printf '{}\n' >"$PT/etc/data/commands_wal.jsonl"
}
for a in remove upgrade 0 1 failed-upgrade; do
    postrm_setup
    if sh "$PT/postrm" "$a" >/dev/null 2>&1 && [ -e "$PT/etc/openkkm.toml" ] &&
        [ -e "$PT/etc/openkkm.toml.bak.20260101-000000" ]; then
        ok "postrm $a: конфигурация не тронута"
    else
        err "postrm $a: удалена конфигурация или ненулевой код"
    fi
done
postrm_setup
if sh "$PT/postrm" purge >/dev/null 2>"$PT/purge.err"; then
    ok "postrm purge: код 0"
else
    err "postrm purge: ненулевой код"
fi
left=""
for f in openkkm.toml openkkm.toml.lock openkkm.toml.bak openkkm.toml.bak.20260101-000000; do
    [ ! -e "$PT/etc/$f" ] || left="$left $f"
done
if [ -z "$left" ]; then
    ok "postrm purge: конфигурация, копии и файл блокировки удалены"
else
    err "postrm purge: остались$left"
fi
if [ -e "$PT/var/commands_wal.jsonl" ] && [ -e "$PT/etc/data/commands_wal.jsonl" ]; then
    ok "postrm purge: журналы команд не удалены"
else
    err "postrm purge: удалён журнал команд"
fi
if grep -qF "журнал команд $PT/var/commands_wal.jsonl НЕ удалён" "$PT/purge.err" &&
    grep -qF "журнал команд $PT/etc/data/commands_wal.jsonl НЕ удалён" "$PT/purge.err"; then
    ok "postrm purge: предупреждение о каждом оставленном журнале команд"
else
    err "postrm purge: нет предупреждения о журнале команд: $(tr '\n' ';' <"$PT/purge.err")"
fi
rm -rf "$PT"

# release.yml и ci.yml: пакеты собираются, проверяются и публикуются с прежними ассетами.
CI_YML=$DIR/../../.github/workflows/ci.yml
# shellcheck disable=SC2016 # ищется буквальный текст
for d in 'scripts/build-linux-packages.sh' 'openkkm_${VERSION}_amd64.deb' \
    'openkkm-${VERSION}-1.x86_64.rpm' 'openkkm-server-linux-x86_64' 'SHA256SUMS.txt'; do
    if grep -v '^[[:space:]]*#' "$RELEASE_YML" | grep -qF -- "$d"; then
        ok "release.yml: $d"
    else
        err "release.yml: нет «$d»"
    fi
done
# shellcheck disable=SC2016 # ищется буквальный текст
for d in 'scripts/build-linux-packages.sh' 'scripts/test-linux-packages.sh' 'lintian' \
    'dpkg-deb --contents' 'rpm -qlp' 'ubuntu:22.04' 'debian:12' 'rockylinux:8' 'almalinux:9' \
    'cargo build --release -p openkkm-fleet --bin openkkm-fleet-server' \
    '--bin openkkm-fleet-server --target "$TARGET.$GLIBC_MAX"' \
    'for NAME in openkkm-server openkkm-fleet-server' \
    'docker build -f packaging/fleet/Dockerfile'; do
    if grep -v '^[[:space:]]*#' "$CI_YML" | grep -qF -- "$d"; then
        ok "ci.yml: $d"
    else
        err "ci.yml: нет «$d»"
    fi
done
# Образ в CI только собирается: ни входа в реестр, ни публикации.
for f in "$CI_YML" "$RELEASE_YML"; do
    if grep -v '^[[:space:]]*#' "$f" | grep -qE 'docker (login|push)|docker/login-action|docker/build-push-action'; then
        err "$(basename "$f"): образ Docker публикуется в реестр"
    else
        ok "$(basename "$f"): образ Docker в реестр не публикуется"
    fi
done

# Пока действующий процесс выпускает оба сервера, сохраняем проверки его артефактов.
if has_line "$RELEASE_YML" 'cargo build --release -p openkkm-server --bin openkkm-server'; then
    require_line "$RELEASE_YML" 'cargo zigbuild --release -p openkkm-server --bin openkkm-server'
    if grep -v '^[[:space:]]*#' "$RELEASE_YML" | grep -q 'openkkm-fleet'; then
        err "release.yml: публичный релиз содержит сервер парка"
    fi
    EXTRA_ASSETS=
else
    EXTRA_ASSETS="openkkm-fleet-server-windows-x86_64.exe openkkm-fleet-server-linux-x86_64"
    # Сервер парка (docs/FLEET.md) в релизе: сборка для Windows и Linux (glibc 2.28), оба файла
    # в артефактах и в SHA256SUMS.txt (подпись SHA256SUMS.txt.sig покрывает и их).
    # shellcheck disable=SC2016 # ищется буквальный текст
    for d in '-p openkkm-fleet --bin openkkm-server --bin openkkm-fleet-server' \
        '--bin openkkm-fleet-server --target "$TARGET.$GLIBC_MAX"' \
        'for NAME in openkkm-server openkkm-fleet-server' \
        'Copy-Item target/release/openkkm-fleet-server.exe openkkm-fleet-server-windows-x86_64.exe' \
        'cp "target/$TARGET/release/openkkm-fleet-server" openkkm-fleet-server-linux-x86_64'; do
        if grep -v '^[[:space:]]*#' "$RELEASE_YML" | grep -qF -- "$d"; then
            ok "release.yml: $d"
        else
            err "release.yml: нет «$d»"
        fi
    done
    # Пакеты сервера парка: собираются и проверяются в CI и в релизе, в релизе — ещё и
    # публикуются. Имена в артефактах заданы шаблоном, в SHA256SUMS.txt — с версией.
    # shellcheck disable=SC2016 # ищется буквальный текст
    for d in 'sh packaging/fleet/check-packaging.sh' \
        'sh scripts/build-fleet-packages.sh openkkm-fleet-server-linux-x86_64 "$VERSION"' \
        'openkkm-fleet_${VERSION}_amd64.deb' 'openkkm-fleet-${VERSION}-1.x86_64.rpm'; do
        require_line "$RELEASE_YML" "$d"
        require_line "$CI_YML" "$d"
    done
    # shellcheck disable=SC2016 # ищется буквальный текст
    require_line "$RELEASE_YML" 'lintian --fail-on error --tag-display-limit 0 "openkkm-fleet_${VERSION}_amd64.deb"'
    for a in 'openkkm-fleet_*_amd64.deb' 'openkkm-fleet-*-1.x86_64.rpm'; do
        if awk -v a="$a" '{ sub(/\r$/, "") } /^      - uses: actions\/upload-artifact@v4/ { s = 1 } s && $1 == a { f = 1 }
            /^  publish:/ { s = 0 } END { exit !f }' "$RELEASE_YML"; then
            ok "release.yml: $a в артефактах сборки"
        else
            err "release.yml: $a нет в артефактах сборки (upload-artifact)"
        fi
    done
    # shellcheck disable=SC2016 # ищется буквальный текст
    for a in 'openkkm-fleet_${VERSION}_amd64.deb' 'openkkm-fleet-${VERSION}-1.x86_64.rpm'; do
        if grep -v '^[[:space:]]*#' "$RELEASE_YML" | grep '^[[:space:]]*FILES="' | grep -qF -- "$a"; then
            ok "release.yml: $a в SHA256SUMS.txt"
        else
            err "release.yml: $a нет в списке FILES для SHA256SUMS.txt"
        fi
    done
fi
SUMS_FILES=$(grep -v '^[[:space:]]*#' "$RELEASE_YML" | sed -n 's/^[[:space:]]*FILES="\(.*\)"[[:space:]]*$/\1/p')
for a in openkkm-server-windows-x86_64.exe openkkm-server-linux-x86_64 \
    $EXTRA_ASSETS \
    openkkm-linux-x86_64-packaging.tar.gz; do
    case " $SUMS_FILES " in
    *" $a "*) ok "release.yml: $a в SHA256SUMS.txt" ;;
    *) err "release.yml: $a нет в списке FILES для SHA256SUMS.txt" ;;
    esac
    if awk -v a="$a" '{ sub(/\r$/, "") } /^      - uses: actions\/upload-artifact@v4/ { s = 1 } s && $1 == a { f = 1 }
        /^  publish:/ { s = 0 } END { exit !f }' "$RELEASE_YML"; then
        ok "release.yml: $a в артефактах сборки"
    else
        err "release.yml: $a нет в артефактах сборки (upload-artifact)"
    fi
done
if awk '/^      - name: Подпись Ed25519/ { s = 1 } s && /-in SHA256SUMS.txt -out SHA256SUMS.txt.sig/ { f = 1 }
    END { exit !f }' "$RELEASE_YML"; then
    ok "release.yml: подписывается SHA256SUMS.txt со всеми файлами"
else
    err "release.yml: нет подписи SHA256SUMS.txt"
fi
# Самообновление кассы выбирает только файлы openkkm-server-*: сервер парка не подхватит.
UPDATER_RS=$DIR/../../crates/openkkm-server/src/updater.rs
if sed -n '/^fn expected_binary_asset_names/,/^}/p' "$UPDATER_RS" | grep -q 'fleet'; then
    err "updater.rs: среди файлов самообновления есть сервер парка"
else
    ok "updater.rs: самообновление не выбирает сервер парка"
fi

# Образ Docker сервера парка: многоэтапная сборка, не root, том состояния, проверка /health.
FLEET_DOCKERFILE=$DIR/../fleet/Dockerfile
echo "Образ сервера парка: $FLEET_DOCKERFILE"
if [ -f "$FLEET_DOCKERFILE" ]; then
    for d in 'FROM rust:1-bookworm AS builder' \
        'cargo build --release --locked -p openkkm-fleet --bin openkkm-fleet-server' \
        'COPY --from=builder /app/target/release/openkkm-fleet-server /usr/local/bin/openkkm-fleet-server' \
        'USER openkkm-fleet:openkkm-fleet' \
        'VOLUME ["/var/lib/openkkm-fleet"]' \
        'ENV OPENKKM_FLEET_CONFIG=/etc/openkkm-fleet/fleet-server.toml' \
        'ENV OPENKKM_FLEET_HEALTH_URL=http://127.0.0.1:8790/health' \
        'HEALTHCHECK ' \
        'ENTRYPOINT ["openkkm-fleet-server"]'; do
        require_line "$FLEET_DOCKERFILE" "$d"
    done
    if grep -v '^[[:space:]]*#' "$FLEET_DOCKERFILE" | grep -qE '^USER[[:space:]]+(root|0)([:[:space:]]|$)'; then
        err "Dockerfile: сервер парка запускается от root"
    fi
    for f in "$DIR/../fleet/Dockerfile.dockerignore" "$DIR/../fleet/fleet-server.example.toml"; do
        if [ -f "$f" ]; then ok "есть $(basename "$f")"; else err "нет файла $f"; fi
    done
else
    err "нет файла $FLEET_DOCKERFILE"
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
        # Учитываются только строки о нашем юните: systemd-analyze проверяет и связанные
        # системные юниты (например, snapd.service на раннере CI), их предупреждения не наши.
        if printf '%s\n' "$OUT" | grep -E 'Unknown key name|Unknown lvalue' | grep -q 'openkkm\.service'; then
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
    if shellcheck -s sh "$INSTALL" "$SELF" "$RELEASE_CHECK" "$NOTES_CHECK" "$PKG_DIR/postinst" "$PKG_DIR/prerm" \
        "$PKG_DIR/postrm" "$BUILD_PKG" "$TEST_PKG"; then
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
