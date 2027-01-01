#!/bin/sh
# Проверку можно запускать из любого каталога.
set -eu
cd "$(dirname "$0")"
for f in nfpm.yaml openkkm-fleet.service fleet-server.example.toml package/copyright ../../docs/FLEET.md; do
    test -s "$f" || { echo "Нет файла $f" >&2; exit 1; }
done
grep -Fxq 'ExecStart=/usr/bin/openkkm-fleet-server serve' openkkm-fleet.service
grep -Fxq 'User=openkkm-fleet' openkkm-fleet.service
grep -Fxq '      mode: 0755' nfpm.yaml
for f in check-packaging.sh package/postinst package/prerm package/postrm ../../scripts/build-fleet-packages.sh; do
    if ! test -s "$f" || ! test -r "$f"; then
        echo "Скрипт недоступен: $f" >&2
        exit 1
    fi
    if [ -n "$(find "$f" -perm /022 -print)" ]; then
        echo "Скрипт доступен для записи другим пользователям: $f" >&2
        exit 1
    fi
    sh -n "$f"
    shellcheck -s sh "$f"
done
echo "Упаковка сервера парка проверена"
