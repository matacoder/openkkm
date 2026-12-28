#!/bin/sh
# Установка OpenKKM как службы systemd (Ubuntu, Debian, Astra Linux).
#
# Использование:
#   sudo sh install.sh [--stop-conflicting] [путь-к-бинарнику]
#   sudo sh install.sh --restore-conflicting
#
# Если HTTP-порт OpenKKM уже слушает другая служба, установщик называет её и спрашивает,
# остановить ли её и отключить автозапуск (--stop-conflicting — без вопроса; без терминала
# и в режиме пакета служба не трогается, печатаются команды). --restore-conflicting
# возвращает отключённые так службы. Подробности — у функции check_port_conflicts.
#
# По умолчанию берётся ./openkkm-server-linux-x86_64 или ./openkkm-server.
# Повторный запуск — это обновление: новые бинарник, юнит и правила udev кладутся
# рядом (*.new), бинарник проверяется (--version), прежние файлы сохраняются как
# *.bak, затем служба останавливается, файлы заменяются (mv), юнит включается,
# в конфигурации выставляется auto_start = true и служба запускается. Любая ошибка
# или прерывание после остановки службы возвращает прежние бинарник, юнит, правила
# udev, конфигурацию и состояния автозапуска и работы службы (остановленная до
# установки служба после отката не запускается). Файлы откат возвращает только под
# остановленной службой (systemctl stop, при необходимости systemctl kill); служба не
# останавливается — файлы не трогаются, установка завершается ошибкой с инструкцией.
# Готовность проверяется по /health: для bind_addr = "::" — сначала [::1], затем
# 127.0.0.1. Конфигурация переписывается только
# атомарно (временный файл, sync, mv); перед каждым обновлением её копия сохраняется
# в openkkm.toml.bak.<дата-время> (хранятся 5 последних, прежние копии не
# перезаписываются). Пустая или повреждённая конфигурация до начала обновления
# восстанавливается из самой новой пригодной копии, и установка останавливается с
# ошибкой; отсутствующая — восстанавливается из копии, а не создаётся заново. Нет ни
# конфигурации, ни пригодной копии, но есть журнал команд прежней установки
# (commands_wal.jsonl в /var/lib/openkkm, /var/lib/openkkm/data, /etc/openkkm/data или
# /etc/openkkm) — конфигурация по умолчанию не создаётся, установка завершается ошибкой
# до замены файлов. Файл блокировки openkkm.toml.lock получает владельца и группу
# конфигурации и права 0644.
# Состояние службы (systemctl is-enabled/is-active) читается до любых изменений:
# неизвестный ответ systemctl прекращает установку, переходное состояние (activating,
# deactivating, reloading) — ожидание до 30 с, затем ошибка без изменений. Перед заменой
# файлов служба останавливается (systemctl stop) и проверяется, что она остановлена и не
# запустилась снова. Остальная конфигурация и данные сохраняются.
#
# Пакеты .deb и .rpm (packaging/linux/nfpm.yaml) кладут бинарник, юнит, правила udev и
# этот скрипт в /usr/lib/openkkm, а скрипты сопровождения пакета вызывают его:
#   install.sh --package-configure — установка или обновление теми же шагами и с теми же
#     гарантиями (транзакция, откат, проверка конфигурации и журнала команд). Отличия от
#     ручного запуска: при обновлении (уже установленные бинарник или юнит — пакетом или
#     этим скриптом) автозапуск и работа службы остаются как были, auto_start в
#     конфигурации не меняется; без работающего systemd (контейнер, chroot) файлы
#     устанавливаются, служба не останавливается и не запускается.
#   install.sh --package-remove — удаление пакета: служба останавливается, автозапуск
#     отключается, бинарник, юнит и правила udev удаляются; конфигурация /etc/openkkm и
#     данные /var/lib/openkkm (журнал команд, журналы, сертификаты) сохраняются.
set -eu

SERVICE_USER=openkkm
CONFIG_DIR=/etc/openkkm
CONFIG_FILE=/etc/openkkm/openkkm.toml
DATA_DIR=/var/lib/openkkm
BIN_DEST=/usr/local/bin/openkkm-server
UNIT_DEST=/etc/systemd/system/openkkm.service
RULES_DEST=/etc/udev/rules.d/99-openkkm.rules
DIGSIG_CONF=/etc/digsig/digsig_initramfs.conf

# Вызов из скриптов сопровождения пакета (--package-configure, --package-remove).
PACKAGE_MODE=0
# Каталог, который есть только при работающем systemd (так проверяет sd_booted()).
SYSTEMD_RUN_DIR=/run/systemd/system
# 1 — systemd не запущен (контейнер, chroot; только в режиме пакета): служба не
# останавливается и не запускается, daemon-reload не выполняется.
SYSTEMD_OFFLINE=0
# 1 — обновление пакетом (бинарник или юнит уже установлены): автозапуск и работа
# службы остаются как до обновления, auto_start в конфигурации не меняется.
KEEP_SERVICE_STATE=0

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
    fix_config_lock_access "$cfg"
}

# Файл блокировки конфигурации $1.lock (его создаёт сервер рядом с конфигурацией): тот же
# владелец и группа, что у конфигурации, права 0644 (файл пустой, секретов в нём нет). Нет
# файла — создаётся. Ссылка или не обычный файл — ошибка (chown и chmod прошли бы по ссылке).
fix_config_lock_access() {
    lock="$1.lock"
    if [ -L "$lock" ] || { [ -e "$lock" ] && [ ! -f "$lock" ]; }; then
        fail "$lock — не обычный файл (ссылка?); удалите его и запустите установку снова"
    fi
    if [ ! -e "$lock" ]; then
        : >"$lock" || fail "не удалось создать файл блокировки $lock"
    fi
    lock_owner=$(stat -c %U:%G "$1" 2>/dev/null || true)
    [ -n "$lock_owner" ] || fail "не удалось прочитать владельца $1"
    chown "$lock_owner" "$lock" || fail "не удалось сменить владельца $lock на $lock_owner"
    chmod 0644 "$lock" || fail "не удалось выставить права 0644 на $lock"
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

# Адреса проверки доступности из секции [server] конфигурации, по одному в строке, в
# порядке проверки: «::» (все адреса IPv6; на системе только с IPv6 петля IPv4 может не
# отвечать) — сначала [::1], затем 127.0.0.1; «0.0.0.0» или пусто — 127.0.0.1;
# конкретный адрес — он сам.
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
    ::) hosts="[::1] 127.0.0.1" ;;
    "" | 0.0.0.0) hosts=127.0.0.1 ;;
    *:*) hosts="[$host]" ;;
    *) hosts=$host ;;
    esac
    for h in $hosts; do
        printf 'http://%s:%s/health\n' "$h" "${port:-5893}"
    done
}

# Служба должна быть активна, не перезапускаться после сбоя и отвечать по HTTP
# (без curl — продержаться активной несколько секунд). Ошибка — код 1 и сообщение.
check_service_started() {
    attempts=${OPENKKM_VERIFY_ATTEMPTS:-30}
    urls=$(health_url "$CONFIG_FILE")
    # Для сообщений: адреса через «или».
    url=""
    for u in $urls; do
        url=${url:+$url или }$u
    done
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
            # Успех — ответ OpenKKM хотя бы по одному адресу (по порядку health_url).
            answered=0
            for u in $urls; do
                # -f: ответ 4xx/5xx — не успех; тело должно быть ответом OpenKKM.
                body=$(curl -fsS -m 2 "$u" 2>/dev/null) || continue
                case "$body" in
                *'"server":"OpenKKM"'* | *'"server": "OpenKKM"'*)
                    answered=1
                    break
                    ;;
                *) foreign=1 ;;
                esac
            done
            [ "$answered" = 1 ] || continue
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
    # В минимальной системе (контейнер) каталога может не быть.
    install -d -m 0755 -o root -g root "$(dirname "$BIN_DEST")" ||
        fail "не удалось создать каталог $(dirname "$BIN_DEST")"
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
    # Без установленного udev или systemd (минимальная система, контейнер) каталогов
    # /etc/udev/rules.d и /etc/systemd/system может не быть.
    for dir in "$(dirname "$UNIT_DEST")" "$(dirname "$RULES_DEST")"; do
        install -d -m 0755 -o root -g root "$dir" ||
            fail_before_stop "не удалось создать каталог $dir"
    done
    rm -f "$UNIT_DEST.new" "$RULES_DEST.new"
    install -m 0644 -o root -g root "$1/openkkm.service" "$UNIT_DEST.new" ||
        fail_before_stop "не удалось скопировать openkkm.service в $UNIT_DEST.new"
    install -m 0644 -o root -g root "$1/99-openkkm.rules" "$RULES_DEST.new" ||
        fail_before_stop "не удалось скопировать 99-openkkm.rules в $RULES_DEST.new"
}

# Сбросить на диск файл $1 и каталог $2 (sync с аргументом — GNU coreutils; иначе
# сбрасывается всё).
sync_paths() {
    sync "$@" 2>/dev/null || sync
}

# Временный файл рядом с $1 с владельцем и правами $1 (или копия $2, если $1 нет).
# Печатает его имя.
config_tmp_like() {
    tmp="$1.tmp.$$"
    rm -f "$tmp"
    if [ -e "$1" ]; then
        cp -p "$1" "$tmp" || {
            rm -f "$tmp"
            return 1
        }
    fi
    printf '%s\n' "$tmp"
}

# Атомарно заменить файл $1 подготовленным временным файлом $2 (в том же каталоге):
# sync, mv, sync каталога. При потере питания на диске остаётся либо прежний файл
# целиком, либо новый — но не пустой и не обрезанный.
commit_config_tmp() {
    if [ ! -s "$2" ]; then
        rm -f "$2"
        return 1
    fi
    sync_paths "$2" || {
        rm -f "$2"
        return 1
    }
    mv -f "$2" "$1" || {
        rm -f "$2"
        return 1
    }
    sync_paths "$(dirname "$1")"
}

# Атомарно записать содержимое файла $1 в конфигурацию $2 (владелец и права $2
# сохраняются; если $2 нет — берутся у $1).
replace_config_atomic() {
    tmp=$(config_tmp_like "$2") || return 1
    if [ -e "$2" ]; then
        cat "$1" >"$tmp" || {
            rm -f "$tmp"
            return 1
        }
    else
        cp -p "$1" "$tmp" || {
            rm -f "$tmp"
            return 1
        }
    fi
    commit_config_tmp "$2" "$tmp"
}

# Конфигурация $1 пригодна: непустая и разбирается сервером (check-config нового бинарника).
config_usable() {
    [ -s "$1" ] || return 1
    "$BIN_DEST.new" --config "$1" check-config >/dev/null 2>&1
}

# Резервные копии конфигурации: $CONFIG_FILE.bak.<дата-время> — по одной на каждое
# обновление (установщик их не перезаписывает и после успешной установки оставляет
# OPENKKM_CONFIG_BACKUPS_KEEP последних, по умолчанию 5), и $CONFIG_FILE.bak прежних
# версий установщика (не удаляется никогда). Печатает самую новую пригодную копию
# (проверка check-config); пригодной нет — код 1.
latest_usable_config_backup() {
    found=""
    for f in "$CONFIG_FILE.bak" "$CONFIG_FILE".bak.[0-9]*; do
        if [ -f "$f" ] && config_usable "$f"; then
            found=$f
        fi
    done
    [ -n "$found" ] || return 1
    printf '%s\n' "$found"
}

# Имя новой резервной копии конфигурации (существующие не перезаписываются).
new_config_backup_name() {
    base="$CONFIG_FILE.bak.$(date +%Y%m%d-%H%M%S)"
    name=$base
    n=0
    while [ -e "$name" ]; do
        n=$((n + 1))
        name="$base-$n"
    done
    printf '%s\n' "$name"
}

# После успешной установки: оставить OPENKKM_CONFIG_BACKUPS_KEEP последних копий
# $CONFIG_FILE.bak.<дата-время> (самые старые удаляются; сбой удаления — предупреждение).
prune_config_backups() {
    keep=${OPENKKM_CONFIG_BACKUPS_KEEP:-5}
    case "$keep" in
    "" | *[!0-9]* | 0) keep=5 ;;
    esac
    total=0
    for f in "$CONFIG_FILE".bak.[0-9]*; do
        [ -f "$f" ] && total=$((total + 1))
    done
    excess=$((total - keep))
    for f in "$CONFIG_FILE".bak.[0-9]*; do
        [ "$excess" -gt 0 ] || break
        [ -f "$f" ] || continue
        rm -f "$f" || info "ВНИМАНИЕ: не удалось удалить старую копию конфигурации $f"
        excess=$((excess - 1))
    done
}

# До остановки службы: текущая конфигурация должна быть пригодной. Пустая или
# повреждённая (например, после потери питания) — восстанавливается из самой новой
# пригодной резервной копии, и установка останавливается с ошибкой; копия не удаляется.
ensure_config_usable() {
    if config_usable "$CONFIG_FILE"; then
        return 0
    fi
    if bak=$(latest_usable_config_backup); then
        check_backup_wal "$bak"
        replace_config_atomic "$bak" "$CONFIG_FILE" ||
            fail_before_stop "конфигурация $CONFIG_FILE пуста или повреждена, восстановить её из $bak не удалось — восстановите вручную"
        fail_before_stop "конфигурация $CONFIG_FILE была пустой или повреждённой и восстановлена из $bak (копия сохранена). Проверьте настройки и запустите установку снова"
    fi
    fail_before_stop "конфигурация $CONFIG_FILE пуста или повреждена (проверка: $BIN_DEST.new --config $CONFIG_FILE check-config), пригодной резервной копии ($CONFIG_FILE.bak*) нет. Исправьте файл вручную или удалите его, чтобы создать конфигурацию по умолчанию, и запустите установку снова"
}

# Журнал команд (commands_wal.jsonl) прежней установки: в $DATA_DIR и в каталогах, куда
# прежние версии клали относительный data_dir = "data" ($DATA_DIR/data, $CONFIG_DIR/data),
# и в $CONFIG_DIR. Печатает путь первого найденного; не найден — код 1.
find_existing_wal() {
    for d in "$DATA_DIR" "$DATA_DIR/data" "$CONFIG_DIR/data" "$CONFIG_DIR"; do
        if [ -e "$d/commands_wal.jsonl" ] || [ -L "$d/commands_wal.jsonl" ]; then
            printf '%s\n' "$d/commands_wal.jsonl"
            return 0
        fi
    done
    return 1
}

# Каталоги данных, в которых сервер с конфигурацией $1 возьмёт журнал команд (как
# resolve_data_dir в config.rs для /etc/openkkm): абсолютный data_dir — он сам;
# относительный (ключа нет — "data") — $DATA_DIR/<путь> и прежний $CONFIG_DIR/<путь>
# (сервер выбирает тот, где есть данные); пустой — журнал только в памяти, ничего не
# печатается.
config_data_dirs() {
    # Метка «x» отличает отсутствующий ключ (вывода нет) от пустого значения (пустая строка).
    dd=$(server_value "$1" data_dir && printf x)
    if [ "$dd" = x ]; then
        dd=data
    else
        dd=${dd%x}
        dd=${dd%"
"}
    fi
    case "$dd" in
    "") ;;
    /*) printf '%s\n' "$dd" ;;
    *) printf '%s\n%s\n' "$DATA_DIR/$dd" "$CONFIG_DIR/$dd" ;;
    esac
}

# Перед восстановлением конфигурации из копии $1: журнал команд прежней установки должен
# лежать в каталоге данных копии. Иначе сервер начал бы новый журнал, и повтор уже
# выполненной команды прошёл бы на кассе ещё раз — ошибка до любых изменений.
check_backup_wal() {
    dirs=$(config_data_dirs "$1")
    old_ifs=$IFS
    IFS='
'
    for d in $dirs; do
        if [ -e "$d/commands_wal.jsonl" ] || [ -L "$d/commands_wal.jsonl" ]; then
            IFS=$old_ifs
            return 0
        fi
    done
    IFS=$old_ifs
    wal=$(find_existing_wal) || return 0
    if [ -z "$dirs" ]; then
        where="пустой data_dir (журнал только в памяти)"
    else
        where="data_dir = $(printf '%s\n' "$dirs" | sed -n 1p)"
    fi
    fail_before_stop "резервная копия конфигурации $1 указывает $where, а журнал команд найден в $wal. Восстановление отменено, ничего не изменено. Исправьте в $1 строку на data_dir = \"$(dirname "$wal")\" (или восстановите $CONFIG_FILE вручную) и запустите установку снова"
}

# Конфигурация перед установкой. Есть — не меняется (кроме auto_start позже). Нет, но
# есть пригодная резервная копия — конфигурация восстанавливается из самой новой копии
# (а не создаётся по умолчанию, иначе настройки потеряются). Копий нет — создаётся
# конфигурация по умолчанию (init-config нового бинарника).
prepare_config() {
    if [ -f "$CONFIG_FILE" ] && [ "$KEEP_SERVICE_STATE" = 1 ]; then
        info "конфигурация $CONFIG_FILE уже есть и не меняется"
        return 0
    fi
    if [ -f "$CONFIG_FILE" ]; then
        info "конфигурация $CONFIG_FILE уже есть — меняется только auto_start = true (юнит включается)"
        return 0
    fi
    if bak=$(latest_usable_config_backup); then
        check_backup_wal "$bak"
        info "ВНИМАНИЕ: конфигурации $CONFIG_FILE нет — восстанавливаю её из резервной копии $bak (копия сохраняется)"
        replace_config_atomic "$bak" "$CONFIG_FILE" ||
            fail_before_stop "не удалось восстановить $CONFIG_FILE из $bak — восстановите вручную"
        return 0
    fi
    # Журнал команд прежней установки без конфигурации: новая конфигурация с другим
    # data_dir начала бы новый журнал, и повтор уже выполненной команды прошёл бы на
    # кассе ещё раз. Конфигурация не создаётся — её нужно восстановить.
    if wal=$(find_existing_wal); then
        fail_before_stop "найден журнал команд $wal, но нет конфигурации; восстановите $CONFIG_FILE (укажите data_dir = \"$(dirname "$wal")\") или удалите журнал, если касса новая"
    fi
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
    sync_paths "$CONFIG_FILE" "$CONFIG_DIR"
}

# Состояние службы до установки — до любых изменений: автозапуск юнита (is-enabled) и
# работа (is-active) разбираются по тексту ответа systemctl. Неизвестный ответ или сбой
# systemctl (пустой вывод) — установка прекращается: иначе откат вернул бы неверное
# состояние (например, не запустил бы работавшую службу). Работающей считается служба
# в любом состоянии, кроме inactive и failed; переходные состояния (activating,
# deactivating, reloading, refreshing, maintenance) — ожидание стабильного до
# $OPENKKM_STATE_WAIT секунд (по умолчанию 30), затем ошибка без изменений.
query_service_state() {
    if [ "$SYSTEMD_OFFLINE" = 1 ]; then
        # systemd не запущен: служба работать не может; автозапуск — по ссылкам юнита
        # (is-enabled работает и без systemd).
        enabled=$(systemctl is-enabled openkkm 2>/dev/null || true)
        WAS_ENABLED=0
        [ "$enabled" != enabled ] || WAS_ENABLED=1
        WAS_ACTIVE=0
        SERVICE_STATE_KNOWN=1
        return 0
    fi
    enabled=$(systemctl is-enabled openkkm 2>/dev/null || true)
    case "$enabled" in
    enabled) WAS_ENABLED=1 ;;
    disabled | static | indirect | masked | masked-runtime | linked | linked-runtime | \
        alias | generated | transient | enabled-runtime | not-found)
        WAS_ENABLED=0
        ;;
    "")
        # Прежние версии systemd о неустановленном юните пишут только в stderr.
        [ ! -e "$UNIT_DEST" ] ||
            fail_before_stop "systemctl is-enabled openkkm не вернул состояние автозапуска — проверьте systemctl status openkkm"
        WAS_ENABLED=0
        ;;
    *) fail_before_stop "systemctl is-enabled openkkm вернул неизвестное состояние «$enabled» — проверьте systemctl status openkkm" ;;
    esac
    state_wait=${OPENKKM_STATE_WAIT:-30}
    waited=0
    while :; do
        active=$(systemctl is-active openkkm 2>/dev/null || true)
        case "$active" in
        active)
            WAS_ACTIVE=1
            break
            ;;
        inactive | failed)
            WAS_ACTIVE=0
            break
            ;;
        activating | deactivating | reloading | refreshing | maintenance)
            [ "$waited" -lt "$state_wait" ] ||
                fail_before_stop "служба openkkm не вышла из переходного состояния «$active» за $state_wait с — повторите установку позже, см. systemctl status openkkm"
            waited=$((waited + 1))
            sleep "${OPENKKM_STATE_SLEEP:-1}"
            ;;
        "") fail_before_stop "systemctl is-active openkkm не вернул состояние службы (systemd недоступен?) — проверьте systemctl status openkkm" ;;
        *) fail_before_stop "systemctl is-active openkkm вернул неизвестное состояние «$active» — проверьте systemctl status openkkm" ;;
        esac
    done
    SERVICE_STATE_KNOWN=1
}

# Служба остановлена: is-active = inactive или failed, и через паузу — по-прежнему (служба
# с Restart=always или активацией по сокету не запустилась снова сама). Код 1 — иначе.
service_stays_stopped() {
    # Без работающего systemd служба запущена быть не может.
    [ "$SYSTEMD_OFFLINE" != 1 ] || return 0
    for check in 1 2; do
        [ "$check" = 1 ] || sleep "${OPENKKM_STATE_SLEEP:-1}"
        st=$(systemctl is-active openkkm 2>/dev/null || true)
        case "$st" in
        inactive | failed) ;;
        *)
            report "служба openkkm после остановки в состоянии «${st:-нет ответа}»"
            return 1
            ;;
        esac
    done
}

# Остановка службы при откате: systemctl stop и проверка (service_stays_stopped). Не
# остановилась — принудительное завершение процессов (systemctl kill --signal=SIGKILL),
# снова systemctl stop (отменяет перезапуск по Restart=always) и проверка. Код 1 — служба
# так и работает.
rollback_stop_service() {
    [ "$SYSTEMD_OFFLINE" != 1 ] || return 0
    systemctl stop openkkm || report "systemctl stop openkkm завершился с ошибкой"
    service_stays_stopped && return 0
    report "служба openkkm не остановилась — принудительно завершаю её процессы (systemctl kill --signal=SIGKILL openkkm)"
    systemctl kill --signal=SIGKILL openkkm || report "systemctl kill openkkm завершился с ошибкой"
    systemctl stop openkkm || report "повторный systemctl stop openkkm завершился с ошибкой"
    service_stays_stopped
}

# Выставить auto_start = true в секции [server] файла $1 (юнит включается установщиком,
# конфигурация должна это отражать). Остальные строки не меняются; ключа нет — он
# добавляется в [server], секции нет — она добавляется в конец. Владелец и права файла
# сохраняются; файл заменяется атомарно (временный файл, sync, mv).
set_auto_start_true() {
    cfg=$1
    tmp=$(config_tmp_like "$cfg") || return 1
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
        }' "$cfg" >"$tmp" || {
        rm -f "$tmp"
        return 1
    }
    commit_config_tmp "$cfg" "$tmp" || return 1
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
# Была ли служба активна (systemctl is-active) до установки: откат возвращает именно это
# состояние — остановленная администратором служба после отката не запускается.
WAS_ACTIVE=0
# Сохранена ли копия конфигурации ($CONFIG_BAK) после остановки службы.
CONFIG_SAVED=0
CONFIG_BAK=""
# Состояние службы до установки получено (query_service_state).
SERVICE_STATE_KNOWN=0

# Ошибка до остановки службы: подготовленные файлы удаляются, установленная версия
# и работающая служба не меняются.
fail_before_stop() {
    rm -f "$BIN_DEST.new" "$UNIT_DEST.new" "$RULES_DEST.new"
    fail "$* — служба не останавливалась, установленная версия не изменена"
}

# Вернуть файл $1 из $1.bak ($2 = 1) или удалить его, если до установки его не было.
restore_file() {
    if [ "$2" = 1 ]; then
        cp -p "$1.bak" "$1.restore" && sync_paths "$1.restore" &&
            mv -f "$1.restore" "$1" && sync_paths "$(dirname "$1")" && return 0
        rm -f "$1.restore"
        return 1
    fi
    rm -f "$1"
}

# Перечитать правила udev (если udevadm есть); сбой — только предупреждение.
# Без работающего systemd (контейнер, chroot) службы udev нет — пропуск. Правила
# применяются повторно только к последовательным портам и USB-устройствам.
reload_udev() {
    [ "$SYSTEMD_OFFLINE" != 1 ] || return 0
    if command -v udevadm >/dev/null 2>&1; then
        udevadm control --reload-rules || info "ВНИМАНИЕ: udevadm не перечитал правила"
        udevadm trigger --action=change --subsystem-match=tty --subsystem-match=usb || true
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
    # Файлы возвращаются только под остановленной службой: иначе работающая служба могла
    # бы перезаписать возвращённую конфигурацию или работать с юнитом, которого уже нет.
    if ! rollback_stop_service; then
        fail "КРИТИЧНО: служба openkkm не останавливается (systemctl stop, затем systemctl kill) — прежние бинарник, юнит, правила udev и конфигурация НЕ возвращены, чтобы не менять их под работающей службой; сейчас на месте файлы новой версии (или частично заменённые). Остановите службу вручную: systemctl stop openkkm; если не помогло — systemctl kill --signal=SIGKILL openkkm и снова systemctl stop openkkm; убедитесь, что systemctl is-active openkkm выводит inactive или failed. Затем восстановите файлы из $BIN_DEST.bak, $UNIT_DEST.bak, $RULES_DEST.bak (если они есть) и ${CONFIG_BAK:-$CONFIG_FILE.bak.*}, выполните systemctl daemon-reload и systemctl start openkkm"
    fi
    report "возвращаю прежнее состояние (бинарник, юнит, правила udev, конфигурация, автозапуск)"
    restored=1
    # Отключать нужно до возврата файлов: без юнита systemctl disable не снимет ссылки.
    if [ "$WAS_ENABLED" != 1 ] && [ -f "$UNIT_DEST" ]; then
        systemctl disable openkkm || restored=0
    fi
    restore_file "$BIN_DEST" "$HAD_OLD" || restored=0
    restore_file "$UNIT_DEST" "$HAD_UNIT" || restored=0
    restore_file "$RULES_DEST" "$HAD_RULES" || restored=0
    # Резервная копия конфигурации после возврата не удаляется.
    if [ "$CONFIG_SAVED" = 1 ]; then
        replace_config_atomic "$CONFIG_BAK" "$CONFIG_FILE" || restored=0
    fi
    if [ "$SYSTEMD_OFFLINE" != 1 ]; then
        systemctl daemon-reload || restored=0
    fi
    if [ "$WAS_ENABLED" = 1 ]; then
        systemctl enable openkkm || restored=0
    fi
    reload_udev
    if [ "$restored" != 1 ]; then
        fail "не удалось полностью вернуть прежнее состояние: восстановите вручную из $BIN_DEST.bak, $UNIT_DEST.bak, $RULES_DEST.bak, ${CONFIG_BAK:-$CONFIG_FILE.bak.*}, затем systemctl daemon-reload и systemctl restart openkkm"
    fi
    if [ "$HAD_OLD" != 1 ]; then
        fail "установка не выполнена, служба не установлена — причина выше и в journalctl -u openkkm -n 50"
    fi
    if [ "$WAS_ACTIVE" != 1 ]; then
        fail "обновление не выполнено; прежняя версия восстановлена. Служба до обновления была остановлена и остаётся остановленной (запуск: systemctl start openkkm). Причина — выше и в journalctl -u openkkm -n 50"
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
    # Состояние службы — до любых изменений (при обычной установке уже получено в начале).
    [ "$SERVICE_STATE_KNOWN" = 1 ] || query_service_state
    ensure_config_usable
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
    CONFIG_SAVED=0

    ROLLBACK_ARMED=1
    trap rollback_on_exit EXIT
    trap 'exit 129' HUP
    trap 'exit 130' INT
    trap 'exit 143' TERM
    # Установленный юнит останавливается всегда, даже если служба была остановлена: с
    # Restart=always она могла запуститься сама. Файлы заменяются, только если служба
    # остановлена (inactive/failed) и не запустилась снова.
    if [ "$SYSTEMD_OFFLINE" = 1 ]; then
        info "systemd не запущен (контейнер или chroot) — служба не останавливается и не запускается"
    elif [ "$WAS_ACTIVE" = 1 ] || [ "$HAD_UNIT" = 1 ]; then
        info "останавливаю службу openkkm для обновления"
        systemctl stop openkkm || rollback "не удалось остановить службу openkkm"
    fi
    service_stays_stopped ||
        rollback "служба openkkm не остановилась или запустилась снова — файлы не заменены"
    # Копия конфигурации — после остановки: работающая служба могла её изменить. Каждое
    # обновление пишет новую копию с меткой времени (атомарно: временный файл, sync, mv);
    # прежние копии не перезаписываются и не удаляются до успешной установки.
    config_usable "$CONFIG_FILE" ||
        rollback "конфигурация $CONFIG_FILE пуста или повреждена после остановки службы; резервные копии $CONFIG_FILE.bak* не тронуты"
    CONFIG_BAK=$(new_config_backup_name)
    bak_tmp="$CONFIG_FILE.baktmp.$$"
    rm -f "$bak_tmp"
    if ! { cp -p "$CONFIG_FILE" "$bak_tmp" && sync_paths "$bak_tmp" && mv -f "$bak_tmp" "$CONFIG_BAK"; }; then
        rm -f "$bak_tmp"
        rollback "не удалось сохранить $CONFIG_FILE в $CONFIG_BAK"
    fi
    sync_paths "$(dirname "$CONFIG_FILE")"
    CONFIG_SAVED=1
    # Обновление пакетом сохраняет конфигурацию как есть: auto_start отражает выбор
    # администратора, и автозапуск юнита не меняется.
    if [ "$KEEP_SERVICE_STATE" != 1 ]; then
        set_auto_start_true "$CONFIG_FILE" || rollback "не удалось выставить auto_start = true в $CONFIG_FILE"
    fi
    info "устанавливаю $BIN_DEST, $UNIT_DEST, $RULES_DEST"
    mv -f "$BIN_DEST.new" "$BIN_DEST" || rollback "не удалось заменить $BIN_DEST"
    mv -f "$UNIT_DEST.new" "$UNIT_DEST" || rollback "не удалось заменить $UNIT_DEST"
    mv -f "$RULES_DEST.new" "$RULES_DEST" || rollback "не удалось заменить $RULES_DEST"
    if [ "$SYSTEMD_OFFLINE" != 1 ]; then
        systemctl daemon-reload || rollback "не удалось перечитать юниты systemd (daemon-reload)"
    fi
    if [ "$KEEP_SERVICE_STATE" = 1 ] && [ "$WAS_ENABLED" != 1 ]; then
        info "автозапуск службы до обновления был выключен — не включаю (включение: systemctl enable openkkm)"
    elif [ "$SYSTEMD_OFFLINE" = 1 ]; then
        # Без systemd включение — только ссылки юнита; сбой не откатывает установку.
        systemctl enable openkkm ||
            info "ВНИМАНИЕ: не удалось включить автозапуск без работающего systemd — после загрузки системы выполните systemctl enable --now openkkm"
    else
        systemctl enable openkkm || rollback "не удалось включить автозапуск службы openkkm"
    fi
    reload_udev
    if [ "$SYSTEMD_OFFLINE" = 1 ]; then
        info "служба не запущена: systemd не работает. После загрузки системы: systemctl start openkkm"
    elif [ "$KEEP_SERVICE_STATE" = 1 ] && [ "$WAS_ACTIVE" != 1 ]; then
        info "служба до обновления была остановлена — не запускаю (запуск: systemctl start openkkm)"
    else
        # restart запускает остановленную службу и перезапускает работающую.
        info "запускаю службу и проверяю, что она отвечает"
        systemctl restart openkkm || rollback "не удалось запустить службу openkkm с новой версией"
        check_service_started || rollback "новая версия не запустилась"
    fi
    ROLLBACK_ARMED=0
    trap - EXIT HUP INT TERM
    info "резервная копия конфигурации: $CONFIG_BAK"
    prune_config_backups
}

# Режим пакета: работает ли systemd ($SYSTEMD_RUN_DIR есть и systemctl найден). Нет —
# SYSTEMD_OFFLINE=1 (контейнер, chroot): файлы ставятся, служба не трогается.
detect_systemd() {
    if [ -d "$SYSTEMD_RUN_DIR" ] && command -v systemctl >/dev/null 2>&1; then
        SYSTEMD_OFFLINE=0
    else
        SYSTEMD_OFFLINE=1
    fi
}

# Режим пакета: юнит уже установлен (прежней версией пакета или install.sh) — это
# обновление, состояние службы сохраняется (KEEP_SERVICE_STATE=1).
detect_previous_install() {
    KEEP_SERVICE_STATE=0
    if [ -e "$UNIT_DEST" ] || [ -L "$UNIT_DEST" ]; then
        KEEP_SERVICE_STATE=1
    fi
}

# Удаление пакета (prerm remove, %preun при удалении): остановить службу (не
# остановилась — ошибка, удаление прерывается, файлы не тронуты), отключить автозапуск,
# удалить бинарник, юнит, правила udev и их копии *.bak/*.new. Конфигурация, её копии,
# каталог данных (журнал команд, журналы, сертификаты) и пользователь остаются.
package_remove() {
    detect_systemd
    if [ "$SYSTEMD_OFFLINE" != 1 ] && { [ -e "$UNIT_DEST" ] || [ -L "$UNIT_DEST" ]; }; then
        info "останавливаю службу openkkm"
        systemctl stop openkkm || report "systemctl stop openkkm завершился с ошибкой"
        service_stays_stopped ||
            fail "служба openkkm не остановилась — удаление прервано, файлы не тронуты. Остановите службу (systemctl stop openkkm) и повторите удаление"
    fi
    if [ -e "$UNIT_DEST" ] && command -v systemctl >/dev/null 2>&1; then
        systemctl disable openkkm || info "ВНИМАНИЕ: не удалось отключить автозапуск службы openkkm"
    fi
    for f in "$BIN_DEST" "$UNIT_DEST" "$RULES_DEST"; do
        rm -f "$f" "$f.new" "$f.bak" "$f.restore" || fail "не удалось удалить $f"
    done
    if [ "$SYSTEMD_OFFLINE" != 1 ]; then
        systemctl daemon-reload || info "ВНИМАНИЕ: systemctl daemon-reload завершился с ошибкой"
        systemctl reset-failed openkkm >/dev/null 2>&1 || true
    fi
    reload_udev
    info "служба удалена. Конфигурация $CONFIG_DIR и данные $DATA_DIR (журнал команд, журналы, сертификаты) сохранены, пользователь $SERVICE_USER не удалён — см. «Удаление» в docs/LINUX.md"
}

# --- Программа, занявшая HTTP-порт OpenKKM -----------------------------------
# Перед запуском службы установщик проверяет, не слушает ли порт OpenKKM (port в [server],
# по умолчанию 5893) другая программа. Владелец берётся из данных системы: ss -ltnp, без
# ss — /proc/net/tcp{,6} и /proc/<pid>/fd; служба systemd — по /proc/<pid>/cgroup. Дальше:
#   терминал (ручная установка)          — вопрос «Остановить и отключить <служба>? [y/N]»;
#   --stop-conflicting (или переменная    — остановка и отключение без вопроса;
#     OPENKKM_STOP_CONFLICTING=1)
#   без терминала, режим пакета           — служба не трогается: предупреждение с точными
#                                           командами, установка продолжается.
# Остановленные службы записываются в $INSTALLER_STATE_DIR/disabled-conflicts.list («юнит
# состояние-автозапуска состояние-работы»), их возвращает install.sh --restore-conflicting.
# Каталог $INSTALLER_STATE_DIR (/var/lib/openkkm-installer) принадлежит root (0755), писать
# в него может только root; каталог данных службы ($DATA_DIR) для списка не используется —
# его владелец пользователь службы, он мог бы подменить файл символической ссылкой (на
# журнал команд или конфигурацию). Символические ссылки и файлы не root отвергаются, список
# записывается атомарно (временный файл в том же каталоге и mv). Список прежнего места
# ($DATA_DIR/disabled-conflicts.list, сборки до 0.8.0) не читается.
# Сам OpenKKM (юнит openkkm.service), PID 1 (активация по сокету) и процессы без системной
# службы не останавливаются никогда — о них только сообщается.

# Корень /proc (для проверок упаковки — подменяемое дерево).
PROC_ROOT=${OPENKKM_PROC_ROOT:-/proc}
# 1 — останавливать занявшую порт службу без вопроса (--stop-conflicting).
STOP_CONFLICTING=${OPENKKM_STOP_CONFLICTING:-0}

# Каталог установщика (только root): список служб, отключённых установщиком.
INSTALLER_STATE_DIR=${INSTALLER_STATE_DIR:-/var/lib/openkkm-installer}

conflicts_file() {
    printf '%s\n' "$INSTALLER_STATE_DIR/disabled-conflicts.list"
}

# Каталог установщика есть, это настоящий каталог (не ссылка) с владельцем root и правами
# 0755; нет — создаётся. Иначе — ошибка (код 1), ничего не пишется.
ensure_installer_state_dir() {
    d=$INSTALLER_STATE_DIR
    if [ -L "$d" ]; then
        report "$d — символическая ссылка, а не каталог: список отключённых служб не записан"
        return 1
    fi
    if [ ! -e "$d" ]; then
        mkdir -m 0755 "$d" 2>/dev/null || {
            report "не удалось создать каталог $d"
            return 1
        }
    elif [ ! -d "$d" ]; then
        report "$d — не каталог: список отключённых служб не записан"
        return 1
    fi
    d_owner=$(stat -c %U "$d" 2>/dev/null || true)
    if [ "$d_owner" != root ]; then
        report "каталог $d принадлежит «$d_owner», а не root: список отключённых служб не записан"
        return 1
    fi
    chown root:root "$d" 2>/dev/null || true
    chmod 0755 "$d" 2>/dev/null || true
    return 0
}

# Файл списка $1 можно читать и заменять: его нет, или это обычный файл (не символическая
# ссылка) с владельцем root.
conflicts_file_safe() {
    if [ -L "$1" ]; then
        report "$1 — символическая ссылка: список не используется"
        return 1
    fi
    [ -e "$1" ] || return 0
    if [ ! -f "$1" ]; then
        report "$1 — не обычный файл: список не используется"
        return 1
    fi
    f_owner=$(stat -c %U "$1" 2>/dev/null || true)
    if [ "$f_owner" != root ]; then
        report "$1 принадлежит «$f_owner», а не root: список не используется"
        return 1
    fi
    return 0
}

# Атомарно записать в список $1 текст из стандартного ввода: временный файл в том же
# каталоге (mktemp, 0600 → 0644) и mv поверх (ссылка на месте файла заменяется, а не
# используется). Пустой текст удаляет список.
write_conflicts_file() {
    w_tmp=$(mktemp "$(dirname "$1")/.disabled-conflicts.XXXXXX") || return 1
    if ! cat >"$w_tmp"; then
        rm -f "$w_tmp"
        return 1
    fi
    if [ ! -s "$w_tmp" ]; then
        rm -f "$w_tmp" "$1"
        return 0
    fi
    chown root:root "$w_tmp" 2>/dev/null || true
    chmod 0644 "$w_tmp" 2>/dev/null || true
    if ! mv -f "$w_tmp" "$1"; then
        rm -f "$w_tmp"
        return 1
    fi
}

# HTTP-порт из конфигурации (по умолчанию 5893).
config_port() {
    p=$(server_value "$CONFIG_FILE" port)
    case "$p" in
    "" | *[!0-9]*) p=5893 ;;
    esac
    printf '%s\n' "$p"
}

# Есть ли у установщика собеседник: OPENKKM_INTERACTIVE=1/0 или терминал на вводе и выводе.
is_interactive() {
    case "${OPENKKM_INTERACTIVE:-}" in
    1) return 0 ;;
    0) return 1 ;;
    esac
    [ -t 0 ] && [ -t 1 ]
}

# Процессы, слушающие TCP-порт $1: строки «PID имя», без повторов; «- -» — порт слушает
# процесс, владельца которого определить не удалось.
port_listener_pids() {
    if command -v ss >/dev/null 2>&1 && ss_out=$(ss -ltnp 2>/dev/null); then
        printf '%s\n' "$ss_out" | awk -v port="$1" '
            $1 == "State" { next }
            {
                if ($4 !~ (":" port "$")) next
                line = $0; any = 0
                while (match(line, /\("[^"]*",pid=[0-9]+/)) {
                    item = substr(line, RSTART + 2, RLENGTH - 2)
                    line = substr(line, RSTART + RLENGTH)
                    q = index(item, "\"")
                    name = substr(item, 1, q - 1)
                    pid = substr(item, q + 6)
                    any = 1
                    if (!(pid in seen)) { seen[pid] = 1; print pid, name }
                }
                if (!any && !unknown) { unknown = 1; print "- -" }
            }'
        return 0
    fi
    proc_port_listener_pids "$1"
}

# То же без ss: иноды слушающих сокетов из /proc/net/tcp{,6} и поиск их в /proc/<pid>/fd.
proc_port_listener_pids() {
    hex=$(printf '%04X' "$1")
    inodes=$(cat "$PROC_ROOT/net/tcp" "$PROC_ROOT/net/tcp6" 2>/dev/null | awk -v hex="$hex" '
        $4 == "0A" { n = split($2, a, ":"); if (toupper(a[n]) == hex && $10 != "0") print $10 }' |
        sort -u)
    [ -n "$inodes" ] || return 0
    found=0
    for d in "$PROC_ROOT"/[0-9]*; do
        [ -d "$d/fd" ] || continue
        pid=${d##*/}
        hit=0
        for fd in "$d"/fd/*; do
            link=$(readlink "$fd" 2>/dev/null) || continue
            case "$link" in
            socket:\[*\]) ;;
            *) continue ;;
            esac
            ino=${link#socket:\[}
            ino=${ino%\]}
            for i in $inodes; do
                [ "$i" != "$ino" ] || hit=1
            done
            [ "$hit" = 0 ] || break
        done
        if [ "$hit" = 1 ]; then
            name=$(cat "$d/comm" 2>/dev/null || true)
            printf '%s %s\n' "$pid" "${name:-?}"
            found=1
        fi
    done
    [ "$found" = 1 ] || printf '%s\n' "- -"
}

# Системный юнит systemd процесса $1 по /proc/<pid>/cgroup (cgroup v2 «0::/…» или v1
# «name=systemd»); процессы пользовательского менеджера и сеансов — пусто.
unit_of_pid() {
    awk -F: '
        $2 == "" { v2 = $3 }
        $2 == "name=systemd" { v1 = $3 }
        END {
            p = (v2 != "") ? v2 : v1
            if (p ~ /\/user@/ || p ~ /^\/user\.slice/) exit
            n = split(p, c, "/")
            for (i = n; i >= 1; i--) if (c[i] ~ /.\.service$/) { print c[i]; exit }
        }' "$PROC_ROOT/$1/cgroup" 2>/dev/null || true
}

# Имя юнита безопасно для командной строки systemctl.
valid_unit_name() {
    case "$1" in
    "" | -* | *[!A-Za-z0-9@._:-]*) return 1 ;;
    *.service) return 0 ;;
    *) return 1 ;;
    esac
}

# Записать отключённую службу: «юнит автозапуск работа». Повтор не добавляется: в
# списке остаётся состояние до первого отключения.
record_conflict() {
    f=$(conflicts_file)
    if ! ensure_installer_state_dir || ! conflicts_file_safe "$f"; then
        report "вернуть службу $1 можно вручную: systemctl enable --now $1"
        return 0
    fi
    if [ -f "$f" ] && awk -v u="$1" '$1 == u { found = 1 } END { exit !found }' "$f"; then
        return 0
    fi
    if ! {
        [ ! -f "$f" ] || cat "$f"
        printf '%s %s %s\n' "$1" "$2" "$3"
    } | write_conflicts_file "$f"; then
        report "не удалось записать $f — вернуть службу $1 можно вручную: systemctl enable --now $1"
    fi
}

# Остановить и отключить службу $1, записав прежнее состояние. Сбой — только сообщение:
# проверка запуска OpenKKM ниже покажет, что порт по-прежнему занят.
stop_conflicting_unit() {
    was_enabled=$(systemctl is-enabled "$1" 2>/dev/null || true)
    was_active=$(systemctl is-active "$1" 2>/dev/null || true)
    info "останавливаю и отключаю службу $1 (вернуть: sudo sh install.sh --restore-conflicting)"
    if systemctl disable --now "$1"; then
        record_conflict "$1" "${was_enabled:-unknown}" "${was_active:-unknown}"
    else
        report "не удалось остановить службу $1 — выполните вручную: systemctl disable --now $1"
    fi
}

# Проверка порта перед запуском службы (см. начало раздела).
check_port_conflicts() {
    port=$(config_port)
    listeners=$(port_listener_pids "$port")
    [ -n "$listeners" ] || return 0
    handled=" "
    old_ifs=$IFS
    IFS='
'
    for line in $listeners; do
        IFS=$old_ifs
        pid=${line%% *}
        name=${line#* }
        if [ "$pid" = - ]; then
            info "ВНИМАНИЕ: порт $port уже слушает программа, которую не удалось определить — проверьте: ss -ltnp | grep :$port"
            continue
        fi
        unit=$(unit_of_pid "$pid")
        if [ "$unit" = openkkm.service ]; then
            continue
        fi
        case "$name" in
        openkkm-server*) continue ;;
        esac
        info "ВНИМАНИЕ: порт $port уже занят: процесс «$name» (PID $pid)${unit:+, служба systemd $unit} — OpenKKM не сможет его занять"
        if [ "$pid" = 1 ]; then
            info "порт открыт самим systemd (активация по сокету): найдите юнит командой systemctl list-sockets и отключите его (systemctl disable --now <юнит>.socket) или укажите другой port в $CONFIG_FILE"
            continue
        fi
        if [ -z "$unit" ] || ! valid_unit_name "$unit"; then
            info "процесс не относится к системной службе — завершите его и уберите из автозапуска вручную или укажите другой port в $CONFIG_FILE"
            continue
        fi
        case "$handled" in
        *" $unit "*) continue ;;
        esac
        handled="$handled$unit "
        if [ "$STOP_CONFLICTING" = 1 ]; then
            stop_conflicting_unit "$unit"
        elif [ "$PACKAGE_MODE" != 1 ] && is_interactive; then
            printf 'OpenKKM: остановить и отключить %s? [y/N] ' "$unit"
            answer=""
            read -r answer || answer=""
            case "$answer" in
            y | Y | yes | YES | д | Д | да | Да | ДА) stop_conflicting_unit "$unit" ;;
            *) info "служба $unit не тронута. Освободить порт: systemctl disable --now $unit; или укажите другой port в $CONFIG_FILE" ;;
            esac
        else
            info "служба $unit не тронута (установка без вопросов). Освободить порт: systemctl disable --now $unit и systemctl restart openkkm, либо повторите установку с ключом --stop-conflicting (для пакета: sudo OPENKKM_STOP_CONFLICTING=1 apt install ./openkkm_<версия>_amd64.deb); или укажите другой port в $CONFIG_FILE"
        fi
    done
    IFS=$old_ifs
    return 0
}

# --restore-conflicting: вернуть службы из списка отключённых (автозапуск и работу — как
# было до отключения). Список принадлежит root; чужой файл не используется.
restore_conflicting() {
    f=$(conflicts_file)
    legacy="$DATA_DIR/disabled-conflicts.list"
    if [ -e "$legacy" ] || [ -L "$legacy" ]; then
        info "ВНИМАНИЕ: $legacy (прежнее место списка) не используется — каталог данных принадлежит пользователю службы. Если там перечислены нужные службы, верните их вручную: systemctl enable --now <служба>"
    fi
    if [ -L "$INSTALLER_STATE_DIR" ] || { [ -e "$INSTALLER_STATE_DIR" ] && [ ! -d "$INSTALLER_STATE_DIR" ]; }; then
        fail "$INSTALLER_STATE_DIR — не каталог (символическая ссылка?) — список не используется; верните службы вручную: systemctl enable --now <служба>"
    fi
    if [ -d "$INSTALLER_STATE_DIR" ]; then
        d_owner=$(stat -c %U "$INSTALLER_STATE_DIR" 2>/dev/null || true)
        [ "$d_owner" = root ] || fail "каталог $INSTALLER_STATE_DIR принадлежит «$d_owner», а не root — список не используется; верните службы вручную: systemctl enable --now <служба>"
    fi
    conflicts_file_safe "$f" || fail "список $f не используется; верните службы вручную: systemctl enable --now <служба>"
    if [ ! -s "$f" ]; then
        info "служб, отключённых установщиком, нет ($f)"
        return 0
    fi
    left=""
    rc=0
    while read -r unit en act; do
        [ -n "$unit" ] || continue
        if ! valid_unit_name "$unit"; then
            report "в $f недопустимое имя службы «$unit» — пропущено"
            continue
        fi
        ok=1
        if [ "$en" = enabled ]; then
            systemctl enable "$unit" || ok=0
        fi
        if [ "$act" = active ]; then
            systemctl start "$unit" || ok=0
        fi
        if [ "$ok" = 1 ]; then
            info "служба $unit возвращена (автозапуск: $en, работа: $act)"
        else
            report "службу $unit вернуть не удалось — выполните вручную: systemctl enable --now $unit"
            left="$left$unit $en $act
"
            rc=1
        fi
    done <"$f"
    if ! printf '%s' "$left" | write_conflicts_file "$f"; then
        report "не удалось обновить $f"
        rc=1
    fi
    info "ВНИМАНИЕ: возвращённые службы снова займут порт $(config_port). Чтобы OpenKKM работал одновременно с ними, укажите ему другой port в $CONFIG_FILE и выполните systemctl restart openkkm"
    return "$rc"
}

# Для проверок упаковки: только определения функций, без установки.
if [ "${OPENKKM_INSTALL_SOURCE_ONLY:-}" = 1 ]; then
    # shellcheck disable=SC2317
    return 0 2>/dev/null || exit 0
fi

if [ "$(id -u)" -ne 0 ]; then
    fail "скрипт нужно запускать от root: sudo sh $0 [путь-к-бинарнику]"
fi

# --- Режим: ручная установка или скрипт сопровождения пакета -------------------
MODE=install
BIN_ARG=""
for arg in "$@"; do
    case "$arg" in
    --package-remove) MODE=remove ;;
    --package-configure) MODE=package ;;
    --restore-conflicting) MODE=restore ;;
    --stop-conflicting) STOP_CONFLICTING=1 ;;
    --*) fail "неизвестный ключ $arg. Использование: sudo sh $0 [--stop-conflicting] [путь-к-бинарнику] или sudo sh $0 --restore-conflicting" ;;
    *)
        [ -z "$BIN_ARG" ] || fail "лишний аргумент «$arg». Использование: sudo sh $0 [--stop-conflicting] [путь-к-бинарнику]"
        BIN_ARG=$arg
        ;;
    esac
done
case "$MODE" in
remove)
    PACKAGE_MODE=1
    package_remove
    exit 0
    ;;
restore)
    command -v systemctl >/dev/null 2>&1 || fail "не найден systemctl — нужна система с systemd"
    restore_conflicting || exit 1
    exit 0
    ;;
package)
    PACKAGE_MODE=1
    detect_systemd
    detect_previous_install
    ;;
*)
    command -v systemctl >/dev/null 2>&1 || fail "не найден systemctl — нужна система с systemd"
    ;;
esac
# Состояние службы — до любых изменений: неизвестный ответ systemctl прекращает установку.
query_service_state

# --- Бинарник -----------------------------------------------------------------
if [ "$PACKAGE_MODE" = 1 ]; then
    # Пакет кладёт бинарник рядом с этим скриптом (/usr/lib/openkkm/openkkm-server).
    BIN_SRC=$SCRIPT_DIR/openkkm-server
elif [ -n "$BIN_ARG" ]; then
    BIN_SRC=$BIN_ARG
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
# Нет файла, но есть пригодная резервная копия — восстанавливается из неё.
prepare_config
# Существующий файл мог быть создан root с правами 0600 — служба его бы не прочитала.
fix_config_access "$CONFIG_FILE"

# --- Порт OpenKKM занят другой программой? -------------------------------------
# Без работающего systemd служба не запускается — проверять нечего.
if [ "$SYSTEMD_OFFLINE" != 1 ]; then
    check_port_conflicts
fi

# --- Остановка службы, замена бинарника, юнита и правил udev, запуск с откатом ---
# auto_start = true выставляется после остановки службы вместе с включением юнита.
replace_binary_and_start

info "установка завершена."
info "Веб-интерфейс: http://127.0.0.1:5893/"
info "Состояние: systemctl status openkkm; журнал: journalctl -u openkkm -f"
if [ "$PACKAGE_MODE" = 1 ]; then
    info "Обновление: установите пакет новой версии (sudo apt install ./openkkm_<версия>_amd64.deb или sudo dnf install ./openkkm-<версия>-1.x86_64.rpm)."
else
    info "Обновление: скачайте новую версию и снова выполните sudo sh install.sh <бинарник>."
fi
