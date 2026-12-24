#!/usr/bin/env sh
# Construye una AppImage autocontenida para Linux x86_64.
#
# Uso:
#   ./packaging/build-appimage.sh [ruta_de_salida.AppImage]
#
# Variables opcionales:
#   APPIMAGETOOL  Ruta a un appimagetool-x86_64.AppImage ya descargado.
#   OUTPUT_DIR    Directorio de salida (por defecto: dist/).
#
# La primera vez descarga appimagetool desde GitHub Releases en target/tools/.
# La appimagetool se ejecuta con --appimage-extract-and-run, por lo que no es
# necesario tener FUSE instalado para construir la AppImage.

set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$ROOT"

VERSION=$(sed -n 's/^version = "\([^"]*\)".*/\1/p' Cargo.toml | head -n 1)
if [ -z "$VERSION" ]; then
    echo "No se pudo leer la versión desde Cargo.toml." >&2
    exit 1
fi

ARCH="${ARCH:-x86_64}"
case "$ARCH" in
    x86_64|aarch64)
        ;;
    *)
        echo "Arquitectura no soportada por este script: $ARCH" >&2
        echo "Usa ARCH=x86_64." >&2
        exit 1
        ;;
esac

echo "Compilando binario release…"
cargo build --release --locked

APPDIR="$ROOT/target/appimage/Uninstaller.AppDir"
rm -rf "$APPDIR"
mkdir -p \
    "$APPDIR/usr/bin" \
    "$APPDIR/usr/share/applications" \
    "$APPDIR/usr/share/icons/hicolor/scalable/apps" \
    "$APPDIR/usr/share/icons/hicolor/256x256/apps" \
    "$APPDIR/usr/share/licenses/uninstaller"

install -Dm755 "$ROOT/target/release/uninstaller" "$APPDIR/usr/bin/uninstaller"
install -Dm755 "$ROOT/packaging/AppRun" "$APPDIR/AppRun"
install -Dm644 "$ROOT/packaging/uninstaller.desktop" "$APPDIR/uninstaller.desktop"
install -Dm644 "$ROOT/packaging/uninstaller.desktop" "$APPDIR/usr/share/applications/uninstaller.desktop"
install -Dm644 "$ROOT/assets/uninstaller.svg" "$APPDIR/uninstaller.svg"
install -Dm644 "$ROOT/assets/uninstaller.svg" "$APPDIR/usr/share/icons/hicolor/scalable/apps/uninstaller.svg"
install -Dm644 "$ROOT/assets/uninstaller.png" "$APPDIR/uninstaller.png"
install -Dm644 "$ROOT/assets/uninstaller.png" "$APPDIR/usr/share/icons/hicolor/256x256/apps/uninstaller.png"
install -Dm644 "$ROOT/LICENSE" "$APPDIR/usr/share/licenses/uninstaller/LICENSE"

TOOL="${APPIMAGETOOL:-}"
if [ -z "$TOOL" ]; then
    TOOLS_DIR="$ROOT/target/tools"
    TOOL="$TOOLS_DIR/appimagetool-${ARCH}.AppImage"
    if [ ! -x "$TOOL" ]; then
        mkdir -p "$TOOLS_DIR"
        URL="https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-${ARCH}.AppImage"
        echo "Descargando appimagetool (${ARCH})…"
        if command -v curl >/dev/null 2>&1; then
            curl -fsSL "$URL" -o "$TOOL"
        elif command -v wget >/dev/null 2>&1; then
            wget -qO "$TOOL" "$URL"
        else
            echo "Se necesita curl o wget para descargar appimagetool." >&2
            exit 1
        fi
        chmod +x "$TOOL"
    fi
fi

if [ ! -x "$TOOL" ]; then
    echo "No se encontró un appimagetool ejecutable en: $TOOL" >&2
    exit 1
fi

OUTPUT_DIR="${OUTPUT_DIR:-$ROOT/dist}"
mkdir -p "$OUTPUT_DIR"
OUTPUT="${1:-$OUTPUT_DIR/uninstaller-${VERSION}-${ARCH}.AppImage}"

echo "Generando AppImage…"
export ARCH
"$TOOL" --appimage-extract-and-run "$APPDIR" "$OUTPUT"

echo
echo "AppImage generada: $OUTPUT"
ls -lh "$OUTPUT"
