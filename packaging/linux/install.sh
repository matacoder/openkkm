#!/bin/sh
# Установка OpenKKM как службы systemd (Ubuntu, Debian, Astra Linux).
#
# Использование:
#   sudo sh install.sh [путь-к-бинарнику]
#
# По умолчанию берётся ./openkkm-server-linux-x86_64 или ./openkkm-server.
# Повторный запуск — это обновление: служба останавливается, бинарник
# заменяется, служба запускается снова. Конфигурация и данные сохраняются.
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
    printf '%s\n' "OpenKKM: ошибка: $*" >&2
    exit 1
}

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

# --- Остановка службы и замена бинарника --------------------------------------
if systemctl is-active --quiet openkkm 2>/dev/null; then
    info "останавливаю службу openkkm для обновления"
    systemctl stop openkkm
fi

info "устанавливаю $BIN_DEST"
install -m 0755 -o root -g root "$BIN_SRC" "$BIN_DEST"

# --- Конфигурация -------------------------------------------------------------
if [ ! -f "$CONFIG_FILE" ]; then
    info "создаю конфигурацию $CONFIG_FILE"
    if ! "$BIN_DEST" --config "$CONFIG_FILE" init-config; then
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
    info "конфигурация $CONFIG_FILE уже есть — оставляю без изменений"
fi

# --- Юнит systemd и правила udev ----------------------------------------------
install -m 0644 -o root -g root "$SCRIPT_DIR/openkkm.service" "$UNIT_DEST"
install -m 0644 -o root -g root "$SCRIPT_DIR/99-openkkm.rules" "$RULES_DEST"

if command -v udevadm >/dev/null 2>&1; then
    udevadm control --reload-rules
    udevadm trigger || true
fi

systemctl daemon-reload
systemctl enable openkkm
# restart запускает остановленную службу и перезапускает работающую.
systemctl restart openkkm

info "установка завершена."
info "Веб-интерфейс: http://127.0.0.1:5893/"
info "Состояние: systemctl status openkkm; журнал: journalctl -u openkkm -f"
info "Обновление: скачайте новую версию и снова выполните sudo sh install.sh <бинарник>."
