#!/bin/sh
# Установка OpenKKM как службы systemd (Ubuntu, Debian, Astra Linux).
#
# Использование:
#   sudo sh install.sh [путь-к-бинарнику]
#
# По умолчанию берётся ./openkkm-server-linux-x86_64 или ./openkkm-server.
# Повторный запуск — это обновление: новые бинарник, юнит и правила udev кладутся
# рядом (*.new), бинарник проверяется (--version), прежние файлы сохраняются как
# *.bak, затем служба останавливается, файлы заменяются (mv), юнит включается,
# в конфигурации выставляется auto_start = true и служба запускается. Любая ошибка
# или прерывание после остановки службы возвращает прежние бинарник, юнит, правила
# udev, конфигурацию и состояние автозапуска юнита и запускает прежнюю версию.
# Остальная конфигурация и данные сохраняются.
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

# Положить юнит и правила udev рядом с установленными ($UNIT_DEST.new, $RULES_DEST.new).
# Установленные файлы и работающая служба при этом не меняются.
stage_unit_and_rules() {
    rm -f "$UNIT_DEST.new" "$RULES_DEST.new"
    install -m 0644 -o root -g root "$1/openkkm.service" "$UNIT_DEST.new" ||
        fail_before_stop "не удалось скопировать openkkm.service в $UNIT_DEST.new"
    install -m 0644 -o root -g root "$1/99-openkkm.rules" "$RULES_DEST.new" ||
        fail_before_stop "не удалось скопировать 99-openkkm.rules в $RULES_DEST.new"
}

# Выставить auto_start = true в секции [server] файла $1 (юнит включается установщиком,
# конфигурация должна это отражать). Остальные строки не меняются; ключа нет — он
# добавляется в [server], секции нет — она добавляется в конец. Владелец и права файла
# сохраняются (файл переписывается на месте).
set_auto_start_true() {
    cfg=$1
    awk '
        { line = $0; sub(/\r$/, "", line) }
        line ~ /^[[:space:]]*\[/ {
            if (s && !done) { print "auto_start = true"; done = 1 }
            h = line; sub(/#.*/, "", h); gsub(/[[:space:]]/, "", h)
            s = (h == "[server]")
            if (s) seen = 1
            print
            next
        }
        s && line ~ /^[[:space:]]*auto_start[[:space:]]*=/ {
            if (!done) { print "auto_start = true"; done = 1 }
            next
        }
        { print }
        END {
            if (s && !done) print "auto_start = true"
            else if (!seen) { print ""; print "[server]"; print "auto_start = true" }
        }' "$cfg" >"$cfg.tmp" || {
        rm -f "$cfg.tmp"
        return 1
    }
    cat "$cfg.tmp" >"$cfg" || {
        rm -f "$cfg.tmp"
        return 1
    }
    rm -f "$cfg.tmp"
    [ "$(server_value "$cfg" auto_start)" = true ]
}

# Откат обновления: 1 — с момента остановки службы до успешного запуска новой версии.
ROLLBACK_ARMED=0
# Были ли бинарник, юнит и правила udev до установки (их копии — в *.bak).
HAD_OLD=0
HAD_UNIT=0
HAD_RULES=0
# Был ли юнит включён (systemctl is-enabled = enabled) до установки.
WAS_ENABLED=0
# Сохранена ли копия конфигурации ($CONFIG_FILE.bak) после остановки службы.
CONFIG_SAVED=0

# Ошибка до остановки службы: подготовленные файлы удаляются, установленная версия
# и работающая служба не меняются.
fail_before_stop() {
    rm -f "$BIN_DEST.new" "$UNIT_DEST.new" "$RULES_DEST.new"
    fail "$* — служба не останавливалась, установленная версия не изменена"
}

# Вернуть файл $1 из $1.bak ($2 = 1) или удалить его, если до установки его не было.
restore_file() {
    if [ "$2" = 1 ]; then
        cp -p "$1.bak" "$1.restore" && mv -f "$1.restore" "$1" && return 0
        rm -f "$1.restore"
        return 1
    fi
    rm -f "$1"
}

# Перечитать правила udev (если udevadm есть); сбой — только предупреждение.
reload_udev() {
    if command -v udevadm >/dev/null 2>&1; then
        udevadm control --reload-rules || info "ВНИМАНИЕ: udevadm не перечитал правила"
        udevadm trigger || true
    fi
}

# Единый обработчик любой ошибки после остановки службы (сбой команды, неожиданное
# завершение, прерывание сигналом): вернуть прежние бинарник, юнит, правила udev,
# конфигурацию и состояние автозапуска юнита, запустить прежнюю версию и завершить
# установку с ошибкой.
rollback() {
    ROLLBACK_ARMED=0
    trap - EXIT HUP INT TERM
    report "$1"
    rm -f "$BIN_DEST.new" "$UNIT_DEST.new" "$RULES_DEST.new"
    report "возвращаю прежнее состояние (бинарник, юнит, правила udev, конфигурация, автозапуск)"
    systemctl stop openkkm || true
    restored=1
    # Отключать нужно до возврата файлов: без юнита systemctl disable не снимет ссылки.
    if [ "$WAS_ENABLED" != 1 ] && [ -f "$UNIT_DEST" ]; then
        systemctl disable openkkm || restored=0
    fi
    restore_file "$BIN_DEST" "$HAD_OLD" || restored=0
    restore_file "$UNIT_DEST" "$HAD_UNIT" || restored=0
    restore_file "$RULES_DEST" "$HAD_RULES" || restored=0
    if [ "$CONFIG_SAVED" = 1 ]; then
        if cat "$CONFIG_FILE.bak" >"$CONFIG_FILE"; then
            rm -f "$CONFIG_FILE.bak"
        else
            restored=0
        fi
    fi
    systemctl daemon-reload || restored=0
    if [ "$WAS_ENABLED" = 1 ]; then
        systemctl enable openkkm || restored=0
    fi
    reload_udev
    if [ "$restored" != 1 ]; then
        fail "не удалось полностью вернуть прежнее состояние: восстановите вручную из $BIN_DEST.bak, $UNIT_DEST.bak, $RULES_DEST.bak, $CONFIG_FILE.bak, затем systemctl daemon-reload и systemctl restart openkkm"
    fi
    if [ "$HAD_OLD" != 1 ]; then
        fail "установка не выполнена, служба не установлена — причина выше и в journalctl -u openkkm -n 50"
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

# Сохранить копию файла $1 в $1.bak (ошибка — до остановки службы).
backup_file() {
    rm -f "$1.bak"
    cp -p "$1" "$1.bak" || fail_before_stop "не удалось сохранить прежний $1 в $1.bak"
}

# Заменить установленные бинарник, юнит и правила udev подготовленными (*.new) и
# запустить службу. До остановки только сохраняются копии (*.bak) и состояние
# автозапуска — ошибка там не трогает работающую службу. Всё остальное — после
# остановки, и любая ошибка возвращает прежнее состояние целиком (rollback).
replace_binary_and_start() {
    HAD_OLD=0
    HAD_UNIT=0
    HAD_RULES=0
    if [ -f "$BIN_DEST" ]; then
        backup_file "$BIN_DEST"
        HAD_OLD=1
    fi
    if [ -f "$UNIT_DEST" ]; then
        backup_file "$UNIT_DEST"
        HAD_UNIT=1
    fi
    if [ -f "$RULES_DEST" ]; then
        backup_file "$RULES_DEST"
        HAD_RULES=1
    fi
    WAS_ENABLED=0
    if [ "$(systemctl is-enabled openkkm 2>/dev/null || true)" = enabled ]; then
        WAS_ENABLED=1
    fi
    CONFIG_SAVED=0

    ROLLBACK_ARMED=1
    trap rollback_on_exit EXIT
    trap 'exit 129' HUP
    trap 'exit 130' INT
    trap 'exit 143' TERM
    if systemctl is-active --quiet openkkm 2>/dev/null; then
        info "останавливаю службу openkkm для обновления"
        systemctl stop openkkm || rollback "не удалось остановить службу openkkm"
    fi
    # Копия конфигурации — после остановки: работающая служба могла её изменить.
    rm -f "$CONFIG_FILE.bak"
    cp -p "$CONFIG_FILE" "$CONFIG_FILE.bak" || rollback "не удалось сохранить $CONFIG_FILE в $CONFIG_FILE.bak"
    CONFIG_SAVED=1
    set_auto_start_true "$CONFIG_FILE" || rollback "не удалось выставить auto_start = true в $CONFIG_FILE"
    info "устанавливаю $BIN_DEST, $UNIT_DEST, $RULES_DEST"
    mv -f "$BIN_DEST.new" "$BIN_DEST" || rollback "не удалось заменить $BIN_DEST"
    mv -f "$UNIT_DEST.new" "$UNIT_DEST" || rollback "не удалось заменить $UNIT_DEST"
    mv -f "$RULES_DEST.new" "$RULES_DEST" || rollback "не удалось заменить $RULES_DEST"
    systemctl daemon-reload || rollback "не удалось перечитать юниты systemd (daemon-reload)"
    systemctl enable openkkm || rollback "не удалось включить автозапуск службы openkkm"
    reload_udev
    # restart запускает остановленную службу и перезапускает работающую.
    info "запускаю службу и проверяю, что она отвечает"
    systemctl restart openkkm || rollback "не удалось запустить службу openkkm с новой версией"
    check_service_started || rollback "новая версия не запустилась"
    ROLLBACK_ARMED=0
    trap - EXIT HUP INT TERM
    rm -f "$CONFIG_FILE.bak"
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
stage_unit_and_rules "$SCRIPT_DIR"

# --- Конфигурация -------------------------------------------------------------
if [ ! -f "$CONFIG_FILE" ]; then
    info "создаю конфигурацию $CONFIG_FILE"
    if ! "$BIN_DEST.new" --config "$CONFIG_FILE" init-config; then
        fail_before_stop "не удалось создать конфигурацию (бинарник не запускается? для ЗПС Astra его нужно подписать)"
    fi
    # Относительный data_dir указывал бы в /etc/openkkm/data — переносим в /var/lib/openkkm.
    sed -i 's|^data_dir = "data"$|data_dir = "/var/lib/openkkm"|' "$CONFIG_FILE"
    if ! grep -q '^data_dir = "/var/lib/openkkm"$' "$CONFIG_FILE"; then
        info "ВНИМАНИЕ: не удалось выставить data_dir = \"/var/lib/openkkm\" — проверьте $CONFIG_FILE вручную"
    fi
    chown "$SERVICE_USER:$SERVICE_USER" "$CONFIG_FILE"
    chmod 0600 "$CONFIG_FILE"
else
    info "конфигурация $CONFIG_FILE уже есть — меняется только auto_start = true (юнит включается)"
fi
# Существующий файл мог быть создан root с правами 0600 — служба его бы не прочитала.
fix_config_access "$CONFIG_FILE"

# --- Остановка службы, замена бинарника, юнита и правил udev, запуск с откатом ---
# auto_start = true выставляется после остановки службы вместе с включением юнита.
replace_binary_and_start

info "установка завершена."
info "Веб-интерфейс: http://127.0.0.1:5893/"
info "Состояние: systemctl status openkkm; журнал: journalctl -u openkkm -f"
info "Обновление: скачайте новую версию и снова выполните sudo sh install.sh <бинарник>."
