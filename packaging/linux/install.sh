#!/bin/sh
# Установка OpenKKM как службы systemd (Ubuntu, Debian, Astra Linux).
#
# Использование:
#   sudo sh install.sh [путь-к-бинарнику]
#
# По умолчанию берётся ./openkkm-server-linux-x86_64 или ./openkkm-server.
# Повторный запуск — это обновление: новый бинарник кладётся рядом
# (openkkm-server.new) и проверяется (--version), прежний сохраняется как
# openkkm-server.bak, затем служба останавливается, бинарник заменяется (mv)
# и служба запускается. Любая ошибка или прерывание после остановки службы
# возвращает прежнюю версию и запускает её. Конфигурация и данные сохраняются.
set -eu

SERVICE_USER=openkkm
CONFIG_DIR=/etc/openkkm
CONFIG_FILE=/etc/openkkm/openkkm.toml
DATA_DIR=/var/lib/openkkm
BIN_DEST=/usr/local/bin/openkkm-server
UNIT_DEST=/etc/systemd/system/openkkm.service
RULES_DEST=/etc/udev/rules.d/99-openkkm.rules
DIGSIG_CONF=/etc/digsig/digsig_initramfs.conf

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)

info() {
    printf '%s\n' "OpenKKM: $*"
}

fail() {
    report "$*"
    exit 1
}

report() {
    printf '%s\n' "OpenKKM: ошибка: $*" >&2
}

# Служба работает от $SERVICE_USER и должна читать конфигурацию. Файл, созданный
# службой или веб-интерфейсом, принадлежит $SERVICE_USER (0600); любой другой
# (например, созданный root вручную) получает владельца root:$SERVICE_USER и 0640.
fix_config_access() {
    cfg=$1
    owner=$(stat -c %U "$cfg" 2>/dev/null || true)
    if [ "$owner" = "$SERVICE_USER" ]; then
        chmod 0600 "$cfg" || fail "не удалось выставить права 0600 на $cfg"
    else
        chown "root:$SERVICE_USER" "$cfg" || fail "не удалось сменить владельца $cfg на root:$SERVICE_USER"
        chmod 0640 "$cfg" || fail "не удалось выставить права 0640 на $cfg"
    fi
    if command -v runuser >/dev/null 2>&1; then
        runuser -u "$SERVICE_USER" -- test -r "$cfg" ||
            fail "служба ($SERVICE_USER) не может прочитать $cfg — проверьте владельца, права и каталог $CONFIG_DIR"
    fi
}

# Значение ключа $2 из секции [server] файла $1: пробелы вокруг «=» и комментарии
# допускаются, строка — в двойных или одинарных кавычках.
server_value() {
    awk -v key="$2" '
        { line = $0; sub(/\r$/, "", line) }
        line ~ /^[[:space:]]*\[/ {
            h = line; sub(/#.*/, "", h); gsub(/[[:space:]]/, "", h)
            s = (h == "[server]"); next
        }
        s && line ~ ("^[[:space:]]*" key "[[:space:]]*=") {
            v = line; sub(/^[^=]*=[[:space:]]*/, "", v)
            q = substr(v, 1, 1)
            if (q == "\"" || q == "\047") {
                v = substr(v, 2); i = index(v, q); if (i == 0) next
                v = substr(v, 1, i - 1)
            } else {
                sub(/[[:space:]]*#.*/, "", v); sub(/[[:space:]]+$/, "", v)
            }
            print v; exit
        }' "$1" 2>/dev/null || true
}

# Адрес проверки доступности из секции [server] конфигурации.
health_url() {
    port=$(server_value "$1" port)
    case "$port" in
    "" | *[!0-9]*) port="" ;;
    esac
    host=$(server_value "$1" bind_addr)
    # Адрес IPv6 допускается и в скобках («[::1]»): снимаем их, скобки добавляются ниже.
    case "$host" in
    \[*\]) host=${host#\[} && host=${host%\]} ;;
    esac
    case "$host" in
    "" | 0.0.0.0 | ::) host=127.0.0.1 ;;
    *:*) host="[$host]" ;;
    esac
    printf 'http://%s:%s/health\n' "$host" "${port:-5893}"
}

# Служба должна быть активна, не перезапускаться после сбоя и отвечать по HTTP
# (без curl — продержаться активной несколько секунд). Ошибка — код 1 и сообщение.
check_service_started() {
    attempts=${OPENKKM_VERIFY_ATTEMPTS:-30}
    url=$(health_url "$CONFIG_FILE")
    restarts_before=$(systemctl show -p NRestarts --value openkkm 2>/dev/null || true)
    foreign=0
    i=0
    while [ "$i" -lt "$attempts" ]; do
        i=$((i + 1))
        sleep "${OPENKKM_VERIFY_SLEEP:-1}"
        restarts=$(systemctl show -p NRestarts --value openkkm 2>/dev/null || true)
        if [ "$restarts" != "$restarts_before" ]; then
            report "служба openkkm падает и перезапускается — см. journalctl -u openkkm -n 50"
            return 1
        fi
        systemctl is-active --quiet openkkm || continue
        if command -v curl >/dev/null 2>&1; then
            # -f: ответ 4xx/5xx — не успех; тело должно быть ответом OpenKKM.
            body=$(curl -fsS -m 2 "$url" 2>/dev/null) || continue
            case "$body" in
            *'"server":"OpenKKM"'* | *'"server": "OpenKKM"'*) ;;
            *)
                foreign=1
                continue
                ;;
            esac
        elif [ "$i" -lt 5 ]; then
            continue
        fi
        return 0
    done
    if [ "$foreign" = 1 ]; then
        report "на $url отвечает не OpenKKM — порт занят другой программой; укажите другой port в $CONFIG_FILE"
        return 1
    fi
    report "служба openkkm не запустилась или не отвечает на $url — см. systemctl status openkkm и journalctl -u openkkm -n 50"
    return 1
}

verify_service_started() {
    check_service_started || exit 1
}

# Положить новый бинарник рядом с установленным ($BIN_DEST.new) и проверить, что он
# запускается (--version). Работающая служба при этом не останавливается.
stage_binary() {
    rm -f "$BIN_DEST.new"
    install -m 0755 -o root -g root "$1" "$BIN_DEST.new" ||
        fail "не удалось скопировать $1 в $BIN_DEST.new"
    if ! version=$("$BIN_DEST.new" --version 2>&1); then
        rm -f "$BIN_DEST.new"
        fail "новый бинарник $1 не запускается ($version). Служба не останавливалась, установленная версия не изменена. Для ЗПС Astra бинарник нужно подписать"
    fi
    info "новая версия: $version"
}

# Откат обновления: 1 — с момента остановки службы до успешного запуска новой версии.
ROLLBACK_ARMED=0
HAD_OLD=0

# Ошибка до остановки службы: подготовленный бинарник удаляется, установленная версия
# и работающая служба не меняются.
fail_before_stop() {
    rm -f "$BIN_DEST.new"
    fail "$* — служба не останавливалась, установленная версия не изменена"
}

# Единый обработчик любой ошибки после остановки службы (сбой команды, неожиданное
# завершение, прерывание сигналом): вернуть прежний бинарник из $BIN_DEST.bak, запустить
# службу с ним и завершить установку с ошибкой.
rollback() {
    ROLLBACK_ARMED=0
    trap - EXIT HUP INT TERM
    report "$1"
    rm -f "$BIN_DEST.new"
    if [ "$HAD_OLD" != 1 ]; then
        fail "установка не выполнена — см. systemctl status openkkm и journalctl -u openkkm -n 50"
    fi
    report "возвращаю прежнюю версию ($BIN_DEST.bak)"
    systemctl stop openkkm || true
    if ! { cp -p "$BIN_DEST.bak" "$BIN_DEST.restore" && mv -f "$BIN_DEST.restore" "$BIN_DEST"; }; then
        rm -f "$BIN_DEST.restore"
        fail "не удалось вернуть прежний бинарник: восстановите вручную: cp -p $BIN_DEST.bak $BIN_DEST && systemctl restart openkkm"
    fi
    if systemctl restart openkkm && check_service_started; then
        fail "обновление не выполнено; прежняя версия восстановлена и работает. Причина — выше и в journalctl -u openkkm -n 50"
    fi
    fail "обновление не выполнено, прежняя версия после восстановления тоже не отвечает — см. systemctl status openkkm и journalctl -u openkkm -n 50"
}

# Неожиданное завершение (set -e) или сигнал в период отката — откат.
rollback_on_exit() {
    rc=$?
    if [ "$ROLLBACK_ARMED" = 1 ]; then
        rollback "установка прервана после остановки службы (код $rc)"
    fi
}

# Заменить установленный бинарник подготовленным ($BIN_DEST.new) и запустить службу.
# Всё, что не требует остановки (сохранение .bak, daemon-reload, enable), делается до
# остановки: ошибка там не трогает работающую службу. Любая ошибка после остановки —
# откат к прежнему бинарнику ($BIN_DEST.bak) и запуск службы с ним (rollback).
replace_binary_and_start() {
    HAD_OLD=0
    if [ -f "$BIN_DEST" ]; then
        rm -f "$BIN_DEST.bak"
        cp -p "$BIN_DEST" "$BIN_DEST.bak" ||
            fail_before_stop "не удалось сохранить прежний бинарник в $BIN_DEST.bak"
        HAD_OLD=1
    fi
    systemctl daemon-reload || fail_before_stop "не удалось перечитать юниты systemd (daemon-reload)"
    systemctl enable openkkm || fail_before_stop "не удалось включить автозапуск службы openkkm"

    ROLLBACK_ARMED=1
    trap rollback_on_exit EXIT
    trap 'exit 129' HUP
    trap 'exit 130' INT
    trap 'exit 143' TERM
    if systemctl is-active --quiet openkkm 2>/dev/null; then
        info "останавливаю службу openkkm для обновления"
        systemctl stop openkkm || rollback "не удалось остановить службу openkkm"
    fi
    info "устанавливаю $BIN_DEST"
    mv -f "$BIN_DEST.new" "$BIN_DEST" || rollback "не удалось заменить $BIN_DEST"
    # restart запускает остановленную службу и перезапускает работающую.
    info "запускаю службу и проверяю, что она отвечает"
    systemctl restart openkkm || rollback "не удалось запустить службу openkkm с новой версией"
    check_service_started || rollback "новая версия не запустилась"
    ROLLBACK_ARMED=0
    trap - EXIT HUP INT TERM
}

# Для проверок упаковки: только определения функций, без установки.
if [ "${OPENKKM_INSTALL_SOURCE_ONLY:-}" = 1 ]; then
    # shellcheck disable=SC2317
    return 0 2>/dev/null || exit 0
fi

if [ "$(id -u)" -ne 0 ]; then
    fail "скрипт нужно запускать от root: sudo sh $0 [путь-к-бинарнику]"
fi

command -v systemctl >/dev/null 2>&1 || fail "не найден systemctl — нужна система с systemd"

# --- Бинарник -----------------------------------------------------------------
if [ "$#" -ge 1 ]; then
    BIN_SRC=$1
elif [ -f ./openkkm-server-linux-x86_64 ]; then
    BIN_SRC=./openkkm-server-linux-x86_64
elif [ -f ./openkkm-server ]; then
    BIN_SRC=./openkkm-server
elif [ -f "$SCRIPT_DIR/openkkm-server-linux-x86_64" ]; then
    BIN_SRC=$SCRIPT_DIR/openkkm-server-linux-x86_64
else
    fail "не найден бинарник. Укажите путь: sudo sh $0 ./openkkm-server-linux-x86_64"
fi
[ -f "$BIN_SRC" ] || fail "файл не найден: $BIN_SRC"

for f in openkkm.service 99-openkkm.rules; do
    [ -f "$SCRIPT_DIR/$f" ] || fail "рядом со скриптом нет файла $f ($SCRIPT_DIR)"
done

# --- Замкнутая программная среда Astra Linux ----------------------------------
if [ -f "$DIGSIG_CONF" ] &&
    grep -Eq '^[[:space:]]*DIGSIG_ELF_MODE[[:space:]]*=[[:space:]]*["'\'']?1["'\'']?[[:space:]]*$' "$DIGSIG_CONF"; then
    info "ВНИМАНИЕ: включён режим замкнутой программной среды Astra Linux (DIGSIG_ELF_MODE=1)."
    info "Неподписанный бинарник не запустится. Подпишите его ключом организации (bsign)"
    info "до установки — см. раздел «Astra Linux: ЗПС» в docs/LINUX.md."
    info "Самоустановка обновлений в этом режиме отключается: OpenKKM будет только уведомлять."
fi

# --- Пользователь и группы ----------------------------------------------------
NOLOGIN=/usr/sbin/nologin
[ -x "$NOLOGIN" ] || NOLOGIN=/sbin/nologin

if ! getent group dialout >/dev/null 2>&1; then
    info "создаю группу dialout"
    groupadd --system dialout
fi

if ! id "$SERVICE_USER" >/dev/null 2>&1; then
    info "создаю системного пользователя $SERVICE_USER"
    if getent group "$SERVICE_USER" >/dev/null 2>&1; then
        useradd --system --gid "$SERVICE_USER" --home-dir "$DATA_DIR" --no-create-home \
            --shell "$NOLOGIN" "$SERVICE_USER"
    else
        useradd --system --user-group --home-dir "$DATA_DIR" --no-create-home \
            --shell "$NOLOGIN" "$SERVICE_USER"
    fi
fi
usermod -aG dialout "$SERVICE_USER"

# --- Каталоги -----------------------------------------------------------------
install -d -m 0770 -o root -g "$SERVICE_USER" "$CONFIG_DIR"
install -d -m 0750 -o "$SERVICE_USER" -g "$SERVICE_USER" "$DATA_DIR"

# --- Новый бинарник: рядом с прежним, с проверкой запуска --------------------
stage_binary "$BIN_SRC"

# --- Конфигурация -------------------------------------------------------------
if [ ! -f "$CONFIG_FILE" ]; then
    info "создаю конфигурацию $CONFIG_FILE"
    if ! "$BIN_DEST.new" --config "$CONFIG_FILE" init-config; then
        fail "не удалось создать конфигурацию (бинарник не запускается? для ЗПС Astra его нужно подписать)"
    fi
    # Относительный data_dir указывал бы в /etc/openkkm/data — переносим в /var/lib/openkkm.
    sed -i 's|^data_dir = "data"$|data_dir = "/var/lib/openkkm"|' "$CONFIG_FILE"
    # Автозапуск через XDG не нужен: сервером управляет systemd.
    sed -i 's|^auto_start = true$|auto_start = false|' "$CONFIG_FILE"
    if ! grep -q '^data_dir = "/var/lib/openkkm"$' "$CONFIG_FILE"; then
        info "ВНИМАНИЕ: не удалось выставить data_dir = \"/var/lib/openkkm\" — проверьте $CONFIG_FILE вручную"
    fi
    chown "$SERVICE_USER:$SERVICE_USER" "$CONFIG_FILE"
    chmod 0600 "$CONFIG_FILE"
else
    info "конфигурация $CONFIG_FILE уже есть — оставляю содержимое без изменений"
fi
# Существующий файл мог быть создан root с правами 0600 — служба его бы не прочитала.
fix_config_access "$CONFIG_FILE"

# --- Юнит systemd и правила udev ----------------------------------------------
install -m 0644 -o root -g root "$SCRIPT_DIR/openkkm.service" "$UNIT_DEST"
install -m 0644 -o root -g root "$SCRIPT_DIR/99-openkkm.rules" "$RULES_DEST"

if command -v udevadm >/dev/null 2>&1; then
    udevadm control --reload-rules
    udevadm trigger || true
fi

# --- Перечитывание юнитов, остановка службы, замена бинарника, запуск с откатом ---
replace_binary_and_start

info "установка завершена."
info "Веб-интерфейс: http://127.0.0.1:5893/"
info "Состояние: systemctl status openkkm; журнал: journalctl -u openkkm -f"
info "Обновление: скачайте новую версию и снова выполните sudo sh install.sh <бинарник>."
