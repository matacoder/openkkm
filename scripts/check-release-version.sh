#!/bin/sh
# Сверка тега релиза с версией workspace (Cargo.toml, [workspace.package]).
#
# Использование: sh scripts/check-release-version.sh <тег> [путь-к-Cargo.toml]
# Например:      sh scripts/check-release-version.sh v0.7.0
#
# Ненулевой код возврата, если тег не равен «v<версия>»: релиз с бинарником,
# сообщающим другую версию, сломал бы самообновление и сверку версий.
set -eu

TAG=${1:-}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
MANIFEST=${2:-$ROOT/Cargo.toml}

fail() {
    printf '%s\n' "ОШИБКА: $*" >&2
    exit 1
}

[ -n "$TAG" ] || fail "не указан тег релиза: sh $0 v<версия>"
[ -f "$MANIFEST" ] || fail "не найден $MANIFEST"

VERSION=$(awk '
    /^\[/ { s = ($0 == "[workspace.package]") }
    s && /^version[[:space:]]*=/ {
        v = $0
        sub(/^version[[:space:]]*=[[:space:]]*"/, "", v)
        sub(/".*$/, "", v)
        print v
        exit
    }' "$MANIFEST")

[ -n "$VERSION" ] || fail "в $MANIFEST нет version в секции [workspace.package]"

if [ "$TAG" != "v$VERSION" ]; then
    fail "тег $TAG не совпадает с версией workspace v$VERSION ($MANIFEST). Обновите версию в Cargo.toml или исправьте тег"
fi
printf '%s\n' "Тег $TAG совпадает с версией workspace $VERSION"
