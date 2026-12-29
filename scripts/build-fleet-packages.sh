#!/bin/sh
# Сборка пакетов OpenKKM для Linux: openkkm-fleet_<версия>_amd64.deb и
# openkkm-fleet-<версия>-1.x86_64.rpm (описание — packaging/fleet/nfpm.yaml).
#
# Использование:
#   sh scripts/build-fleet-packages.sh <бинарник> <версия> [каталог-результата]
#
# Нужен nfpm фиксированной версии: берётся из $NFPM, иначе скачивается с GitHub в
# $NFPM_DIR (по умолчанию ~/.cache/openkkm-nfpm) с проверкой SHA-256 архива.
set -eu

NFPM_VERSION=2.49.1
NFPM_SHA256=381db5efc5b65219f14b91aae0493577191ac399d1108abd5d1387a6ff900dd6

fail() {
    printf '%s\n' "build-fleet-packages: ошибка: $*" >&2
    exit 1
}

[ "$#" -ge 2 ] || fail "использование: sh $0 <бинарник> <версия> [каталог-результата]"
BIN=$1
VERSION=$2
OUT=${3:-dist}
[ -f "$BIN" ] || fail "нет бинарника $BIN"
case "$VERSION" in
"" | *[!0-9.]* | .* | *.) fail "версия должна быть вида 0.9.3, получено «$VERSION»" ;;
esac

ROOT=$(cd "$(dirname "$0")/.." && pwd)
BIN=$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")
mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)

# nfpm: заданный, уже скачанный или скачать и проверить сумму.
if [ -z "${NFPM:-}" ]; then
    NFPM_DIR=${NFPM_DIR:-${HOME:-/tmp}/.cache/openkkm-nfpm}
    NFPM=$NFPM_DIR/$NFPM_VERSION/nfpm
    if [ ! -x "$NFPM" ]; then
        mkdir -p "$NFPM_DIR/$NFPM_VERSION"
        archive=$NFPM_DIR/$NFPM_VERSION/nfpm.tar.gz
        curl -fsSL -o "$archive" \
            "https://github.com/goreleaser/nfpm/releases/download/v$NFPM_VERSION/nfpm_${NFPM_VERSION}_Linux_x86_64.tar.gz" ||
            fail "не удалось скачать nfpm $NFPM_VERSION"
        printf '%s  %s\n' "$NFPM_SHA256" "$archive" | sha256sum -c - >/dev/null ||
            fail "сумма SHA-256 архива nfpm $NFPM_VERSION не совпадает"
        tar -xzf "$archive" -C "$NFPM_DIR/$NFPM_VERSION" nfpm
        rm -f "$archive"
    fi
fi
"$NFPM" --version >/dev/null 2>&1 || fail "nfpm не запускается: $NFPM"

# Каталог сборки: копия packaging/fleet и build/ с бинарником и журналом изменений —
# пути в nfpm.yaml относительны него.
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
mkdir -p "$TMP/packaging" "$TMP/build"
cp -R "$ROOT/packaging/fleet" "$TMP/packaging/fleet"
cp "$ROOT/docs/FLEET.md" "$TMP/build/FLEET.md"
gzip -9n "$TMP/build/FLEET.md"
chmod 0755 "$TMP/packaging/fleet/package/postinst" "$TMP/packaging/fleet/package/prerm" "$TMP/packaging/fleet/package/postrm"
cp "$BIN" "$TMP/build/openkkm-fleet-server"
chmod 0755 "$TMP/build/openkkm-fleet-server"
# Таблица символов в пакете не нужна (lintian: unstripped-binary-or-object): strip из
# binutils; нет его — ошибка, чтобы в релиз не попал пакет с лишними 10+ МБ.
command -v strip >/dev/null 2>&1 || fail "нет strip (пакет binutils)"
strip --strip-unneeded "$TMP/build/openkkm-fleet-server" || fail "strip завершился с ошибкой"
"$TMP/build/openkkm-fleet-server" --version >/dev/null 2>&1 ||
    fail "бинарник после strip не запускается (--version)"
# Журнал изменений для /usr/share/doc/openkkm-fleet (формат Debian, сжатие без метки времени).
{
    printf 'openkkm-fleet (%s) stable; urgency=medium\n\n' "$VERSION"
    printf '  * Выпуск %s: https://github.com/matacoder/openkkm/releases/tag/v%s\n\n' "$VERSION" "$VERSION"
    printf ' -- OpenKKM <d@mtkv.ru>  %s\n' "$(LC_ALL=C date -u -R)"
} >"$TMP/build/changelog"
gzip -9n "$TMP/build/changelog"

DEB=$OUT/openkkm-fleet_${VERSION}_amd64.deb
RPM=$OUT/openkkm-fleet-${VERSION}-1.x86_64.rpm
rm -f "$DEB" "$RPM"
cd "$TMP"
export OPENKKM_VERSION="$VERSION"
OPENKKM_RELEASE="" "$NFPM" package --config packaging/fleet/nfpm.yaml --packager deb --target "$DEB"
OPENKKM_RELEASE=1 "$NFPM" package --config packaging/fleet/nfpm.yaml --packager rpm --target "$RPM"
[ -s "$DEB" ] || fail "не создан $DEB"
[ -s "$RPM" ] || fail "не создан $RPM"
printf '%s\n' "$DEB" "$RPM"
