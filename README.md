# Easy Uninstaller

Aplicación de escritorio nativa en Rust (Linux) para listar, seleccionar y
desinstalar aplicaciones de usuario con lanzador `.desktop` válido, tanto
paquetes nativos de la distribución como aplicaciones Flatpak.

Se distribuye como una única **AppImage** portable: no requiere instalación ni
permisos de root para ejecutarse y no modifica el sistema por el mero hecho de
usarse.

Las especificaciones de arquitectura y desarrollo están en [`AGENT.md`](AGENT.md).

## Funcionalidades

- Detección automática de la distribución (`/etc/os-release`), del gestor de
  paquetes nativo (`dnf`, `apt-get`/`apt`, `pacman`, `zypper`) y de Flatpak.
- Escaneo de lanzadores `.desktop` en rutas de sistema y usuario, filtrando
  `NoDisplay`, `Hidden`, entradas que no sean `Type=Application` y lanzadores sin
  `Name=` o `Exec=`.
- Mapeo inverso al paquete propietario (`rpm -qf`, `dpkg -S`, `pacman -Qoq`) y
  detección del AppID y alcance (`--system`/`--user`) en Flatpak.
- Deduplicación por paquete y lista negra obligatoria de componentes críticos.
- Interfaz `eframe`/`egui` con soporte Wayland y X11: búsqueda en tiempo real,
  filtro por tipo, selección múltiple, confirmación obligatoria, consola de logs
  en tiempo real y re-escaneo automático al finalizar.
- Desinstalación agrupada: una única llamada a `pkexec` para todos los paquetes
  nativos seleccionados (con `autoremove` opcional), validación estricta de
  nombres (`[a-zA-Z0-9.+_-]`) y manejo de cancelación de `pkexec` (códigos
  126/127).
- Flatpak delega los datos del usuario en `--delete-data` y la limpieza de
  dependencias en `--unused`.
- Soporte para sistemas atómicos Fedora basados en `rpm-ostree` (Silverblue,
  Kinoite, Bazzite, Aurora, Bluefin, etc.): desinstala paquetes de la imagen
  base con `rpm-ostree override remove` y paquetes en capas con
  `rpm-ostree uninstall`, avisando del reinicio necesario.

## Sistemas atómicos Fedora (rpm-ostree)

Si se detecta un sistema atómico Fedora (`/run/ostree-booted` y `rpm-ostree`),
la aplicación activa el modo atómico:

- Las aplicaciones nativas se siguen resolviendo con `rpm -qf`, pero se
  desinstalan con `rpm-ostree` en lugar de `dnf`.
- Los paquetes de la **imagen base** se eliminan con
  `pkexec rpm-ostree override remove <paquetes...>`.
- Antes de ejecutar `rpm-ostree`, se consultan las dependencias instaladas con
  `rpm` y se incluyen automáticamente los paquetes que dependen de los
  seleccionados (por ejemplo, al quitar `firefox` se añade `firefox-langpacks`, y
  al quitar `kde-connect` se añade `kde-connect-libs`) para que la transacción
  resuelva correctamente.
- Los paquetes instalados en **capas** (`rpm-ostree install`) se quitan con
  `pkexec rpm-ostree uninstall <paquetes...>`.
- Si hay ambos tipos, se agrupan en una sola operación privilegiada.
- Los cambios de `rpm-ostree` se preparan para el **próximo arranque**: hay que
  reiniciar para que las apps desaparezcan. Mientras tanto, la interfaz las
  marca como `[Pendiente de reinicio]`, las bloquea y muestra un aviso.
- Las apps Flatpak se siguen desinstalando al momento, sin reinicio.
- Se puede revertir un cambio con `sudo rpm-ostree override reset <paquete>`
  (imagen base) o volviendo a instalar el paquete en capas, y reiniciando.
- El resto de distros atómicas (por ejemplo Vanilla OS/ABRoot) todavía no están
  soportadas y se gestionan como hasta ahora.

## Usar la AppImage

Descarga `uninstaller-<versión>-x86_64.AppImage` desde la sección **Releases**
de GitHub, dale permiso de ejecución y ejecútala:

```bash
chmod +x uninstaller-0.1.0-x86_64.AppImage
./uninstaller-0.1.0-x86_64.AppImage
```

Puedes mover el archivo donde quieras (por ejemplo `~/Aplicaciones/`) y crear un
acceso directo si lo deseas. Opcionalmente, herramientas como **Gear Lever**
(KDE) o **AppImageLauncher** permiten integrarla en el menú de aplicaciones sin
instalar nada en el sistema.

Notas:

- La AppImage no necesita FUSE para construirse, pero al ejecutarse directamente
  sí puede requerir `libfuse2` (Debian/Ubuntu) o `fuse-libs` (Fedora). Si tu
  sistema no lo tiene, puedes ejecutarla sin FUSE con:
  ```bash
  APPIMAGE_EXTRACT_AND_RUN=1 ./uninstaller-0.1.0-x86_64.AppImage
  ```
- Las operaciones de desinstalación de paquetes nativos siguen solicitando
  autorización mediante `pkexec`/polkit, y Flatpak gestiona sus propios permisos.
  La AppImage en sí no se instala ni requiere root para abrirse.
- La AppImage usa las bibliotecas gráficas del sistema (Wayland, X11 y OpenGL se
  cargan dinámicamente) y requiere una versión de glibc compatible. Las Releases
  oficiales se compilan en Ubuntu 22.04 (glibc 2.35).

## Construir la AppImage

Requisitos: Rust estable, `git` opcional, y `curl` o `wget`. La primera vez el
script descarga `appimagetool` en `target/tools/`.

```bash
./packaging/build-appimage.sh
```

El resultado queda en:

```
dist/uninstaller-0.1.0-x86_64.AppImage
```

El script:

1. Compila el binario release con `cargo build --release --locked`.
2. Monta un `AppDir` en `target/appimage/Uninstaller.AppDir` con el binario,
   `AppRun`, lanzador `.desktop`, iconos PNG/SVG y licencia.
3. Ejecuta `appimagetool` con `--appimage-extract-and-run` (no necesita FUSE para
   construir) y genera la AppImage final.

Variables opcionales:

- `APPIMAGETOOL=/ruta/appimagetool-x86_64.AppImage` para usar una copia local.
- `OUTPUT_DIR=/ruta/salida` para cambiar el directorio de salida.
- `ARCH=x86_64` (también acepta `aarch64` si se dispone del `appimagetool`
  correspondiente).

## Compilación directa (desarrollo)

```bash
cargo build --release
./target/release/uninstaller
```

En Fedora, por ejemplo, para compilar localmente:

```bash
sudo dnf install gcc pkgconf-pkg-config libxcb-devel libxkbcommon-devel \
  wayland-devel mesa-libGL-devel
```

En Debian/Ubuntu:

```bash
sudo apt install build-essential pkg-config libxcb1-dev libxkbcommon-dev \
  libwayland-dev libgl1-mesa-dev
```

## Descargas desde GitHub Releases

Al publicar una etiqueta `v*` (por ejemplo `v0.1.0`), el flujo de trabajo
`.github/workflows/release.yml` compila la AppImage en Ubuntu 22.04 y la adjunta
a la Release de GitHub con el nombre:

```
uninstaller-0.1.0-x86_64.AppImage
```

Recuerda actualizar `version` en `Cargo.toml` antes de crear la etiqueta.

Cada push ejecuta además `cargo fmt --check`, `cargo clippy` y `cargo test`
mediante GitHub Actions (`.github/workflows/ci.yml`).

## Licencia

Este proyecto se distribuye bajo la licencia MIT. Consulta [`LICENSE`](LICENSE).

## Estructura del código

- `src/distro_detect.rs` (Módulo A): detección de distro, gestor, Flatpak,
  sistemas atómicos y estado de `rpm-ostree`.
- `src/scanner.rs` (Módulo B): escaneo `.desktop`, mapeo inverso, deduplicación
  y lista negra.
- `src/uninstaller.rs` (Módulo C): construcción y ejecución de comandos,
  batching con `pkexec`, soporte `rpm-ostree`, validación de nombres y streaming
  de stdout/stderr.
- `src/app.rs`: interfaz `egui` y coordinación de hilos mediante canales `mpsc`.
- `src/main.rs`: punto de entrada y configuración de la ventana.
- `packaging/build-appimage.sh`: construcción de la AppImage.
- `packaging/AppRun`, `packaging/uninstaller.desktop`: lanzador y entrada de
  escritorio para el `AppDir`.
- `assets/uninstaller.svg` y `assets/uninstaller.png`: iconos.

## Pruebas y calidad

```bash
cargo test
cargo clippy --all-targets -- -D warnings
```
