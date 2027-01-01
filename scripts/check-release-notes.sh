#!/bin/sh
# Проверка описания релиза: docs/releases/<тег>.md есть и содержит хотя бы один пункт «- ».
#
# Использование: sh scripts/check-release-notes.sh <тег> [каталог-описаний]
# Например:      sh scripts/check-release-notes.sh v0.9.8
#
# Из этих пунктов сайт берёт блок «Что нового»: без них релиз вышел бы без описания.
set -eu

TAG=${1:-}
ROOT=$(cd "$(dirname "$0")/.." && pwd)
NOTES_DIR=${2:-$ROOT/docs/releases}

fail() {
    printf '%s\n' "ОШИБКА: $*" >&2
    exit 1
}

[ -n "$TAG" ] || fail "не указан тег релиза: sh $0 v<версия>"
NOTES=$NOTES_DIR/$TAG.md
[ -f "$NOTES" ] || fail "нет описания релиза $NOTES"
COUNT=$(grep -c '^- [^[:space:]]' "$NOTES" || true)
[ "$COUNT" -gt 0 ] || fail "в $NOTES нет ни одного пункта, начинающегося с «- »"
printf '%s\n' "Описание релиза $TAG: пунктов — $COUNT"
