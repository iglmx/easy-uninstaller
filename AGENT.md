# AGENT.md - Especificaciones de Arquitectura y Desarrollo

## 1. Objetivo del Proyecto
Desarrollar una aplicación de escritorio nativa en **Rust** para Linux que permita listar, seleccionar y desinstalar de forma limpia aplicaciones de usuario (tanto paquetes nativos de la distribución como paquetes Flatpak).

**Regla de Filtrado Principal:** La aplicación **NO** debe listar librerías ni paquetes internos del sistema. Únicamente debe mostrar aplicaciones que tengan un lanzador visible en el menú del entorno de escritorio (archivos `.desktop` válidos).

---

## 2. Stack Tecnológico Obligatorio
Para garantizar compatibilidad transversal en entornos de escritorio (GNOME, KDE Plasma, XFCE, Hyprland, Sway, Cinnamon) y sesiones tanto en **Wayland** como en **X11**, sin conflictos de versiones de GTK/Qt:

* **Lenguaje:** Rust (Edición 2021 o superior).
* **GUI Framework:** **`eframe` / `egui`** con soporte explícito tanto para **Wayland** como para **X11** en `Cargo.toml` (no desactivar features por defecto que eliminen alguno de los dos backends gráficos). Binario autocontenido, sin dependencia de temas GTK/Qt del sistema. *Alternativa aceptable solo si se justifica: `iced`.*
* **Asincronía / Concurrencia:** `std::thread` + `std::sync::mpsc` (canales) o `tokio` para ejecutar subprocesos sin congelar el loop de renderizado de la UI.
* **Parsing `.desktop`:** `freedesktop-desktop-entry` o parser propio estricto basado en especificaciones XDG.
* **Error Handling:** `anyhow` para la aplicación y `thiserror` para errores de dominio.

---

## 3. Arquitectura del Sistema

El código debe dividirse estrictamente en tres módulos desacoplados:

### Módulo A: `distro_detect.rs` (Detección de Entorno)
1. Leer `/etc/os-release` para obtener el `PRETTY_NAME` e `ID` de la distribución.
2. Detectar el gestor de paquetes nativo verificando la existencia de binarios en `$PATH` (usando el crate `which`):
   * `dnf` (Fedora / RHEL / Nobara)
   * `apt-get` / `apt` (Debian / Ubuntu / Mint / Pop!_OS)
   * `pacman` (Arch / Manjaro / EndeavourOS)
   * `zypper` (openSUSE)
3. Detectar soporte de **Flatpak** verificando la existencia del binario `flatpak` (independiente de la distro).

### Módulo B: `scanner.rs` (Escaneo y Mapeo Inverso)
1. **Rutas de escaneo `.desktop`:**
   * Nativos Sistema: `/usr/share/applications`, `/usr/local/share/applications`
   * Nativos Usuario: `~/.local/share/applications`
   * Flatpak Sistema: `/var/lib/flatpak/exports/share/applications`
   * Flatpak Usuario: `~/.local/share/flatpak/exports/share/applications`
   * *(Opcional)* Snap: `/var/lib/snapd/desktop/applications`
2. **Reglas de filtrado de `.desktop`:**
   * Ignorar si `NoDisplay=true` o `Hidden=true`.
   * Ignorar si `Type` != `Application`.
   * Ignorar si carece de `Name=` o `Exec=`.
3. **Resolución de paquete propietario (Mapeo Inverso):**
   * **Si es Flatpak:** Extraer el AppID directamente del nombre del archivo `.desktop` (ej. `com.spotify.Client.desktop` -> `com.spotify.Client`) y registrar su alcance (`--system` o `--user` según la ruta donde se encontró).
   * **Si es Nativo:**
     1. Parsear el campo `Exec=`: eliminar códigos de campo XDG (`%u`, `%U`, `%f`, `%F`, `%i`, `%c`, `%k`), comillas y prefijos como `env VAR=val`.
     2. Resolver la ruta absoluta del binario ejecutando `which::which(binary)` y `std::fs::canonicalize()` para resolver symlinks.
     3. Consultar al gestor de bajo nivel quién es el dueño del archivo:
        * **RPM (`dnf`/`zypper`):** `rpm -qf <ruta_absoluta> --queryformat "%{NAME}"`
        * **DEB (`apt`):** `dpkg -S <ruta_absoluta>` (parsear salida `paquete: /ruta`)
        * **Arch (`pacman`):** `pacman -Qoq <ruta_absoluta>`
4. **Deduplicación y Lista Negra (Seguridad Crítica):**
   * Agrupar por nombre de paquete real (si un paquete instala 2 `.desktop`, mostrarlo una sola vez o agruparlo).
   * **BLACKLIST OBLIGATORIA:** Nunca permitir desinstalar componentes críticos del sistema aunque tengan `.desktop`. Excluir explícitamente:
     `gnome-shell`, `gnome-control-center`, `nautilus`, `gnome-terminal`, `konsole`, `dolphin`, `plasma-desktop`, `xfce4-terminal`, `thunar`, `dnf`, `apt`, `pacman`, `systemd`, `xorg-x11-server-Xorg`, `wayland`, `kwin`.

### Módulo C: `uninstaller.rs` (Ejecución y Limpieza)
1. **Agrupación de transacciones y autenticación única (Batching):**
   * Nunca ejecutar `pkexec` dentro de un bucle por cada aplicación. Agrupar todos los paquetes nativos seleccionados en una sola operación privilegiada para solicitar la contraseña **una única vez** al usuario.
   * Antes de interpolar cualquier nombre de paquete en un comando de shell, validar con una función explícita que cada nombre contenga únicamente caracteres seguros (`[a-zA-Z0-9.+_-]`) para prevenir inyección de comandos.
2. **Comandos por Gestor:**
   * **DNF:**
     * Sin autoremove: `pkexec dnf remove -y <pkgs...>`
     * Con autoremove (en una sola llamada a `pkexec`): `pkexec sh -c "dnf remove -y <pkgs...> && dnf autoremove -y"`
   * **APT:**
     * Sin autoremove: `pkexec apt-get purge -y <pkgs...>`
     * Con autoremove (en una sola llamada a `pkexec`): `pkexec sh -c "apt-get purge -y <pkgs...> && apt-get autoremove --purge -y"`
   * **Pacman:**
     * Ejecutar `pkexec pacman -Rns --noconfirm <pkgs...>`.
     * Para huérfanos: consultar primero `pacman -Qdtq`; **SOLO SI** la salida estándar no está vacía (y tras validar cada nombre), ejecutar `pkexec pacman -Rns --noconfirm <huérfanos...>`.
   * **Zypper:**
     * Ejecutar `pkexec zypper remove -u -y <pkgs...>`.
   * **Flatpak:** Ejecutar sin `pkexec` (polkit de flatpak maneja sus propios permisos):
     * `flatpak uninstall --system --delete-data -y <system_flatpaks...>`
     * `flatpak uninstall --user --delete-data -y <user_flatpaks...>`
     * Si autoremove está activo: `flatpak uninstall --unused -y`.

---

## 4. Requisitos de Interfaz de Usuario (UI/UX)

1. **Cabecera:** Mostrar la distribución detectada, el gestor de paquetes activo y estado de Flatpak.
2. **Barra de Herramientas:**
   * Campo de búsqueda en tiempo real (filtra por nombre visible o nombre del paquete).
   * Filtro por tipo: `Todos` | `Nativos` | `Flatpak`.
   * Checkbox: `Limpiar dependencias huérfanas al finalizar (autoremove)` (activado por defecto).
3. **Lista de Aplicaciones:**
   * ScrollArea con filas seleccionables mediante Checkbox.
   * Cada fila debe mostrar: `[Checkbox] Nombre de la App | Nombre técnico del paquete | Badge [Nativo / Flatpak]`.
4. **Diálogo de Confirmación (Obligatorio antes de ejecutar):**
   * Mostrar la lista exacta de nombres de paquetes reales que serán eliminados y advertir si se ejecutará `autoremove`.
5. **Consola de Progreso / Logs en Tiempo Real:**
   * Durante la desinstalación, bloquear los botones de acción, mostrar un spinner y renderizar en tiempo real la salida `stdout` y `stderr` de los subprocesos usando `std::io::BufReader` en un hilo separado.
   * Al finalizar, disparar automáticamente un re-escaneo (`scanner.rs`) para actualizar la lista.

---

## 5. Restricciones y Reglas para el Agente de Código

* **PROHIBIDO** usar `sudo` hardcodeado en comandos. Usar siempre `pkexec` para operaciones administrativas.
* **PROHIBIDO** deshabilitar los backends de Wayland o X11 en la configuración de `eframe` / `egui`.
* **PROHIBIDO** ejecutar comandos del sistema (`rpm`, `dpkg`, `dnf`, `flatpak`) en el hilo principal de `eframe::App::update`. Todo I/O pesado o subproceso debe correr en `std::thread` y comunicarse con la UI mediante canales (`mpsc::channel`) llamando a `ctx.request_repaint()`.
* **PROHIBIDO** intentar borrar carpetas manualmente dentro de `/home/$USER/.config` o `/home/$USER/.local` mediante heurísticas de nombres para paquetes nativos (alto riesgo de pérdida de datos). Para Flatpak, delegar exclusivamente en el flag nativo `--delete-data`.
* El código debe compilar sin `warnings` bajo `cargo clippy` y manejar graciosamente errores como que el usuario cancele el diálogo de contraseña de `pkexec` (código de salida `126` o `127`).