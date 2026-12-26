#!/bin/sh
# Проверка установки пакетов OpenKKM на настоящей системе (от root): установка,
# обновление с сохранением изменённой конфигурации и состояния службы, удаление с
# сохранением конфигурации и данных, purge (deb), отказ установки при журнале команд
# без конфигурации.
#
# Использование:
#   sh scripts/test-linux-packages.sh <пакет-прежней-версии> <пакет-новой-версии>
#
# .deb ставится через apt-get, .rpm — через dnf (или yum). Скрипт МЕНЯЕТ систему:
# запускайте его только в одноразовом контейнере (CI) или на машине разработки. Без
# работающего systemd (обычный контейнер) проверяется, что скрипты пакета ставят файлы
# и не падают; с systemd — ещё и что служба запущена, отвечает и сохраняет состояние.
# TEST_CLEANUP=1 — в конце удалить пакет, данные и пользователя openkkm.
set -eu

[ "$#" -eq 2 ] || {
    echo "использование: sh $0 <пакет-прежней-версии> <пакет-новой-версии>" >&2
    exit 2
}
abs() {
    printf '%s/%s\n' "$(cd "$(dirname "$1")" && pwd)" "$(basename "$1")"
}
OLD=$(abs "$1")
NEW=$(abs "$2")
case "$NEW" in
*.deb) KIND=deb ;;
*.rpm) KIND=rpm ;;
*)
    echo "неизвестный тип пакета: $NEW" >&2
    exit 2
    ;;
esac

BIN=/usr/local/bin/openkkm-server
UNIT=/etc/systemd/system/openkkm.service
RULES=/etc/udev/rules.d/99-openkkm.rules
CFG=/etc/openkkm/openkkm.toml
DATA=/var/lib/openkkm
WAL=$DATA/commands_wal.jsonl
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

SYSTEMD=0
[ -d /run/systemd/system ] && SYSTEMD=1
ERRORS=0

ok() {
    printf '%s\n' "  ok: $*"
}
err() {
    printf '%s\n' "ОШИБКА: $*" >&2
    ERRORS=$((ERRORS + 1))
}
step() {
    printf '%s\n' "== $*"
}
check() {
    # check <описание> <команда...>
    what=$1
    shift
    if "$@"; then ok "$what"; else err "$what"; fi
}
# Файлы совпадают байт в байт (cksum из coreutils: в минимальных образах нет cmp).
same_file() {
    [ -f "$1" ] && [ -f "$2" ] && [ "$(cksum <"$1")" = "$(cksum <"$2")" ]
}
absent() {
    [ ! -e "$1" ] && [ ! -L "$1" ]
}
mode_is() {
    # mode_is <путь> <владелец:группа права>
    [ "$(stat -c '%U:%G %a' "$1" 2>/dev/null)" = "$2" ]
}
enabled_is() {
    [ "$(systemctl is-enabled openkkm 2>/dev/null || true)" = "$1" ]
}
active_is() {
    [ "$(systemctl is-active openkkm 2>/dev/null || true)" = "$1" ]
}

if [ "$KIND" = rpm ]; then
    PM=dnf
    command -v dnf >/dev/null 2>&1 || PM=yum
fi
pkg_install() {
    if [ "$KIND" = deb ]; then
        DEBIAN_FRONTEND=noninteractive apt-get install -y -q --no-install-recommends "$1"
    else
        # Без -q: вывод %post (например, причина отказа установки) должен быть виден.
        "$PM" install -y "$1"
    fi
}
pkg_reinstall() {
    if [ "$KIND" = deb ]; then
        DEBIAN_FRONTEND=noninteractive apt-get install -y -q --reinstall --no-install-recommends "$1"
    else
        "$PM" reinstall -y -q "$1"
    fi
}
pkg_remove() {
    if [ "$KIND" = deb ]; then
        DEBIAN_FRONTEND=noninteractive apt-get remove -y -q openkkm
    else
        "$PM" remove -y -q openkkm
    fi
}
pkg_version() {
    if [ "$KIND" = deb ]; then
        dpkg-query -W -f '${Version}' openkkm 2>/dev/null || true
    else
        rpm -q --qf '%{VERSION}' openkkm 2>/dev/null || true
    fi
}
file_version() {
    if [ "$KIND" = deb ]; then
        dpkg-deb -f "$1" Version
    else
        rpm -qp --qf '%{VERSION}' "$1" 2>/dev/null
    fi
}

echo "Пакеты: $OLD -> $NEW ($KIND, systemd: $([ "$SYSTEMD" = 1 ] && echo работает || echo не запущен))"
if [ "$KIND" = deb ] && [ "${TEST_SKIP_APT_UPDATE:-0}" != 1 ]; then
    apt-get update -q >/dev/null
fi
for p in "$BIN" "$UNIT" "$CFG"; do
    absent "$p" || {
        echo "OpenKKM уже установлен ($p) — проверка нужна на чистой системе" >&2
        exit 2
    }
done

step "Первая установка $(file_version "$OLD")"
pkg_install "$OLD"
check "пакет установлен" [ "$(pkg_version)" = "$(file_version "$OLD")" ]
check "бинарник $BIN" [ -x "$BIN" ]
check "бинарник запускается" "$BIN" --version
check "юнит $UNIT" [ -f "$UNIT" ]
check "правила udev $RULES" [ -f "$RULES" ]
check "пакет хранит копии в /usr/lib/openkkm" [ -x /usr/lib/openkkm/openkkm-server ]
check "пользователь openkkm" id openkkm
check "openkkm в группе dialout" sh -c 'id -nG openkkm | tr " " "\n" | grep -qx dialout'
check "/etc/openkkm — root:openkkm 0770" mode_is /etc/openkkm "root:openkkm 770"
check "/var/lib/openkkm — openkkm:openkkm 0750" mode_is "$DATA" "openkkm:openkkm 750"
check "конфигурация создана (openkkm, 0600)" mode_is "$CFG" "openkkm:openkkm 600"
check "data_dir = /var/lib/openkkm" grep -qx 'data_dir = "/var/lib/openkkm"' "$CFG"
check "автозапуск включён" enabled_is enabled
if [ "$SYSTEMD" = 1 ]; then
    check "служба работает" active_is active
fi

# Администратор меняет конфигурацию — обновление обязано её сохранить байт в байт.
printf '\n# изменено администратором (проверка обновления)\n' >>"$CFG"
cp -p "$CFG" "$TMP/config-before"

step "Обновление до $(file_version "$NEW")"
pkg_install "$NEW"
check "установлена новая версия" [ "$(pkg_version)" = "$(file_version "$NEW")" ]
check "изменённая конфигурация сохранена без изменений" same_file "$CFG" "$TMP/config-before"
check "владелец и права конфигурации сохранены" mode_is "$CFG" "openkkm:openkkm 600"
check "автозапуск по-прежнему включён" enabled_is enabled
check "копия конфигурации openkkm.toml.bak.<дата-время>" sh -c 'ls /etc/openkkm/openkkm.toml.bak.[0-9]* >/dev/null 2>&1'
if [ "$SYSTEMD" = 1 ]; then
    check "служба работает после обновления" active_is active
fi

step "Обновление при выключенной службе: состояние сохраняется"
if [ "$SYSTEMD" = 1 ]; then
    systemctl disable --now openkkm
else
    systemctl disable openkkm
fi
pkg_reinstall "$NEW"
check "автозапуск остался выключенным" enabled_is disabled
if [ "$SYSTEMD" = 1 ]; then
    check "служба осталась остановленной" active_is inactive
    systemctl enable --now openkkm
else
    systemctl enable openkkm
fi
check "конфигурация не изменена" same_file "$CFG" "$TMP/config-before"

step "Удаление (remove): конфигурация и данные сохраняются"
pkg_remove
for p in "$BIN" "$UNIT" "$RULES" /usr/lib/openkkm/openkkm-server "$BIN.bak" "$UNIT.bak"; do
    check "удалён $p" absent "$p"
done
check "конфигурация сохранена" same_file "$CFG" "$TMP/config-before"
check "каталог данных сохранён" [ -d "$DATA" ]
check "пользователь openkkm сохранён" id openkkm
if [ "$SYSTEMD" = 1 ]; then
    check "служба остановлена" sh -c '! systemctl is-active --quiet openkkm'
fi

# Журнал команд прежней установки (служба остановлена — запись безопасна).
[ -e "$WAL" ] || install -m 0600 -o openkkm -g openkkm /dev/null "$WAL"

if [ "$KIND" = deb ]; then
    step "Удаление с конфигурацией (purge): журнал команд остаётся"
    DEBIAN_FRONTEND=noninteractive apt-get purge -y -q openkkm
    check "конфигурация удалена" absent "$CFG"
    check "копии конфигурации удалены" sh -c '! ls /etc/openkkm/openkkm.toml.bak* >/dev/null 2>&1'
    check "журнал команд не удалён" [ -e "$WAL" ]
else
    # В rpm нет purge — конфигурацию удаляет администратор.
    rm -f "$CFG" "$CFG".bak* "$CFG.lock"
fi

step "Журнал команд без конфигурации: установка отказывает, конфигурация не создаётся"
if pkg_install "$NEW" >"$TMP/wal.log" 2>&1; then
    # rpm: сбой %post не отменяет установку пакета — важно, что служба не поставлена.
    [ "$KIND" = rpm ] || err "установка прошла, хотя есть журнал команд без конфигурации"
else
    ok "установка завершилась ошибкой"
fi
check "в выводе — причина (журнал команд)" grep -q "найден журнал команд" "$TMP/wal.log"
check "конфигурация по умолчанию не создана" absent "$CFG"
check "бинарник службы не установлен" absent "$BIN"
check "журнал команд не тронут" [ -e "$WAL" ]
if [ "$KIND" = deb ]; then
    dpkg --purge openkkm >/dev/null
else
    "$PM" remove -y -q openkkm >/dev/null
fi
check "после удаления неудачной установки бинарника нет" absent "$BIN"

step "Новая касса: журнал удалён — установка с конфигурацией по умолчанию"
rm -f "$WAL"
pkg_install "$NEW"
check "конфигурация создана" [ -s "$CFG" ]
check "бинарник установлен" [ -x "$BIN" ]
check "автозапуск включён" enabled_is enabled

if [ "${TEST_CLEANUP:-0}" = 1 ]; then
    step "Очистка"
    if [ "$KIND" = deb ]; then
        DEBIAN_FRONTEND=noninteractive apt-get purge -y -q openkkm >/dev/null
    else
        "$PM" remove -y -q openkkm >/dev/null
    fi
    rm -rf "$DATA" /etc/openkkm
    userdel openkkm 2>/dev/null || true
    groupdel openkkm 2>/dev/null || true
fi

if [ "$ERRORS" -ne 0 ]; then
    printf '%s\n' "Проверка пакетов: ошибок — $ERRORS" >&2
    exit 1
fi
echo "Проверка пакетов пройдена."
