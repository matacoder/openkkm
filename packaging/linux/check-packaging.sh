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
    'DIGSIG_ELF_MODE' 'systemctl daemon-reload' 'chmod 0600'; do
    if grep -qF -- "$d" "$INSTALL"; then
        ok "install.sh: $d"
    else
        err "install.sh: нет «$d»"
    fi
done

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
    if shellcheck -s sh "$INSTALL" "$SELF"; then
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
