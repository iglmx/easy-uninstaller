//! Módulo B: escaneo de lanzadores `.desktop` y mapeo inverso al paquete propietario.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::distro_detect::{query_rpm_ostree_state, DistroInfo, PackageManager, RpmOstreeState};

/// Alcance de una instalación Flatpak.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FlatpakScope {
    System,
    User,
}

impl FlatpakScope {
    pub const fn id(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::User => "user",
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::System => "Flatpak (sistema)",
            Self::User => "Flatpak (usuario)",
        }
    }
}

/// Origen de una aplicación listada.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppSource {
    Native,
    Flatpak(FlatpakScope),
}

/// Aplicación de usuario lista para mostrarse en la interfaz.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppEntry {
    /// Clave única para la selección en la UI.
    pub id: String,
    /// Nombre visible (`Name=` del lanzador).
    pub name: String,
    /// Nombre técnico real (paquete nativo o AppID Flatpak).
    pub package: String,
    /// Tipo de paquete y alcance.
    pub source: AppSource,
    /// Número de lanzadores `.desktop` agrupados en esta entrada.
    pub launchers: usize,
    /// En sistemas atómicos, indica si el paquete nativo está en capas
    /// (`rpm-ostree uninstall`) en lugar de en la imagen base
    /// (`rpm-ostree override remove`).
    pub atomic_layered: bool,
    /// El paquete ya está programado para eliminarse en el próximo reinicio.
    pub pending_removal: bool,
}

/// Resultado de un escaneo completo.
#[derive(Debug, Clone, Default)]
pub struct ScanResult {
    pub apps: Vec<AppEntry>,
    pub warnings: Vec<String>,
}

/// Paquetes críticos que nunca deben poder desinstalarse desde la aplicación.
pub const BLACKLIST: &[&str] = &[
    "gnome-shell",
    "gnome-control-center",
    "nautilus",
    "gnome-terminal",
    "konsole",
    "dolphin",
    "plasma-desktop",
    "xfce4-terminal",
    "thunar",
    "dnf",
    "dnf5",
    "apt",
    "pacman",
    "rpm-ostree",
    "ostree",
    "flatpak",
    "systemd",
    "xorg-x11-server-xorg",
    "wayland",
    "kwin",
];

const MAX_WARNINGS: usize = 80;

/// Entrada `.desktop` parseada (solo las claves relevantes del grupo `[Desktop Entry]`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DesktopEntry {
    pub name: Option<String>,
    pub exec: Option<String>,
    pub entry_type: Option<String>,
    pub no_display: bool,
    pub hidden: bool,
}

impl DesktopEntry {
    /// Aplica las reglas de filtrado del proyecto y de la especificación XDG.
    pub fn is_launchable(&self) -> bool {
        self.entry_type.as_deref() == Some("Application")
            && !self.no_display
            && !self.hidden
            && self
                .name
                .as_deref()
                .is_some_and(|name| !name.trim().is_empty())
            && self
                .exec
                .as_deref()
                .is_some_and(|exec| !exec.trim().is_empty())
    }
}

/// Indica si un paquete pertenece a la lista negra de componentes críticos.
pub fn is_blacklisted(package: &str) -> bool {
    let normalized = package.trim().to_ascii_lowercase();
    BLACKLIST.iter().any(|blocked| *blocked == normalized)
}

/// Escanea los lanzadores `.desktop` y resuelve el paquete propietario de cada uno.
///
/// Debe invocarse desde un hilo de trabajo: ejecuta `rpm`, `dpkg` o `pacman` como
/// máximo una vez por binario canónico distinto.
pub fn scan_apps(distro: &DistroInfo) -> ScanResult {
    let mut result = ScanResult::default();
    let home = std::env::var_os("HOME").map(PathBuf::from);

    let atomic_state = if distro.atomic.is_some() {
        match query_rpm_ostree_state() {
            Ok(state) => Some(state),
            Err(error) => {
                push_warning(
                    &mut result.warnings,
                    format!("No se pudo consultar el estado de rpm-ostree: {error}"),
                );
                None
            }
        }
    } else {
        None
    };

    scan_native_apps(distro, home.as_deref(), atomic_state.as_ref(), &mut result);
    if distro.has_flatpak {
        scan_flatpak_apps(home.as_deref(), &mut result);
    }

    result.apps.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.package.to_lowercase().cmp(&b.package.to_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });

    result
}

fn scan_native_apps(
    distro: &DistroInfo,
    home: Option<&Path>,
    atomic_state: Option<&RpmOstreeState>,
    result: &mut ScanResult,
) {
    let manager = if distro.atomic.is_some() {
        // En sistemas atómicos Fedora el propietario se resuelve con `rpm -qf`.
        PackageManager::Dnf
    } else if let Some(manager) = distro.package_manager {
        manager
    } else {
        push_warning(
            &mut result.warnings,
            "No se detectó un gestor de paquetes nativo; no se listarán aplicaciones nativas."
                .to_string(),
        );
        return;
    };

    let mut directories = vec![
        PathBuf::from("/usr/share/applications"),
        PathBuf::from("/usr/local/share/applications"),
    ];
    if let Some(home) = home {
        directories.push(home.join(".local/share/applications"));
    }

    // Deduplicación por nombre de archivo: los directorios posteriores (usuario)
    // tienen prioridad sobre los del sistema, como marca la especificación XDG.
    let mut desktop_files: BTreeMap<String, PathBuf> = BTreeMap::new();
    for directory in &directories {
        for path in desktop_files_in(directory) {
            if let Some(file_name) = path
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_string)
            {
                desktop_files.insert(file_name, path);
            }
        }
    }

    let mut by_package: BTreeMap<String, NativeAccumulator> = BTreeMap::new();
    let mut owner_cache: HashMap<PathBuf, Result<String, String>> = HashMap::new();

    for (file_name, path) in desktop_files {
        let contents = match fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(error) => {
                push_warning(
                    &mut result.warnings,
                    format!("{file_name}: no se pudo leer el lanzador ({error})"),
                );
                continue;
            }
        };

        let entry = parse_desktop_entry(&contents);
        if !entry.is_launchable() {
            continue;
        }

        let Some(name) = entry
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        else {
            continue;
        };
        let Some(exec) = entry.exec.as_deref() else {
            continue;
        };

        let binary_path = match resolve_exec_binary(exec) {
            Ok(path) => path,
            Err(reason) => {
                push_warning(&mut result.warnings, format!("{file_name}: {reason}"));
                continue;
            }
        };

        let owner = owner_cache
            .entry(binary_path.clone())
            .or_insert_with(|| query_owner(manager, &binary_path));

        let package = match owner {
            Ok(package) => package.trim().to_string(),
            Err(reason) => {
                push_warning(&mut result.warnings, format!("{file_name}: {reason}"));
                continue;
            }
        };

        if !is_safe_package_name(&package) {
            push_warning(
                &mut result.warnings,
                format!("{file_name}: nombre de paquete no seguro `{package}`"),
            );
            continue;
        }
        if is_blacklisted(&package) {
            continue;
        }

        by_package
            .entry(package)
            .and_modify(|accumulator| {
                accumulator.launchers += 1;
                if name < accumulator.name.as_str() {
                    accumulator.name = name.to_string();
                }
            })
            .or_insert_with(|| NativeAccumulator {
                name: name.to_string(),
                launchers: 1,
            });
    }

    for (package, accumulator) in by_package {
        let atomic_layered = atomic_state.is_some_and(|state| state.is_layered(&package));
        let pending_removal = atomic_state.is_some_and(|state| state.is_pending_removal(&package));
        result.apps.push(AppEntry {
            id: format!("native:{package}"),
            name: accumulator.name,
            package,
            source: AppSource::Native,
            launchers: accumulator.launchers,
            atomic_layered,
            pending_removal,
        });
    }
}

struct NativeAccumulator {
    name: String,
    launchers: usize,
}

fn scan_flatpak_apps(home: Option<&Path>, result: &mut ScanResult) {
    if let Some(home) = home {
        scan_flatpak_directory(
            &home.join(".local/share/flatpak/exports/share/applications"),
            FlatpakScope::User,
            result,
        );
    }
    scan_flatpak_directory(
        Path::new("/var/lib/flatpak/exports/share/applications"),
        FlatpakScope::System,
        result,
    );
}

fn scan_flatpak_directory(directory: &Path, scope: FlatpakScope, result: &mut ScanResult) {
    let mut desktop_files: BTreeMap<String, PathBuf> = BTreeMap::new();
    for path in desktop_files_in(directory) {
        if let Some(file_name) = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_string)
        {
            desktop_files.insert(file_name, path);
        }
    }

    for (file_name, path) in desktop_files {
        let Some(app_id) = file_name.strip_suffix(".desktop") else {
            continue;
        };
        let app_id = app_id.trim();
        if app_id.is_empty() {
            continue;
        }

        let contents = match fs::read_to_string(&path) {
            Ok(contents) => contents,
            Err(error) => {
                push_warning(
                    &mut result.warnings,
                    format!("{file_name}: no se pudo leer el lanzador ({error})"),
                );
                continue;
            }
        };

        let entry = parse_desktop_entry(&contents);
        if !entry.is_launchable() {
            continue;
        }
        if !is_safe_package_name(app_id) {
            push_warning(
                &mut result.warnings,
                format!("{file_name}: AppID Flatpak no seguro"),
            );
            continue;
        }
        if is_blacklisted(app_id) {
            continue;
        }

        let Some(name) = entry
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        else {
            continue;
        };

        result.apps.push(AppEntry {
            id: format!("flatpak:{}:{app_id}", scope.id()),
            name: name.to_string(),
            package: app_id.to_string(),
            source: AppSource::Flatpak(scope),
            launchers: 1,
            atomic_layered: false,
            pending_removal: false,
        });
    }
}

fn desktop_files_in(directory: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("desktop") {
            continue;
        }
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_file() => files.push(path),
            _ => {}
        }
    }
    files.sort();
    files
}

fn push_warning(warnings: &mut Vec<String>, message: String) {
    if warnings.len() < MAX_WARNINGS {
        warnings.push(message);
    } else if warnings.len() == MAX_WARNINGS {
        warnings.push("… (se omiten avisos adicionales)".to_string());
    }
}

fn is_safe_package_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name.chars().any(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '_' | '-'))
}

/// Parsea un archivo `.desktop`, atendiendo únicamente al grupo `[Desktop Entry]`.
pub fn parse_desktop_entry(contents: &str) -> DesktopEntry {
    let mut entry = DesktopEntry::default();
    let mut in_desktop_entry = false;

    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_desktop_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_desktop_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "Name" => entry.name = Some(unescape_desktop_string(value)),
            "Exec" => entry.exec = Some(value.to_string()),
            "Type" => entry.entry_type = Some(value.to_string()),
            "NoDisplay" => entry.no_display = value.eq_ignore_ascii_case("true"),
            "Hidden" => entry.hidden = value.eq_ignore_ascii_case("true"),
            _ => {}
        }
    }

    entry
}

fn unescape_desktop_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('s') => out.push(' '),
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Extrae el comando ejecutable de un campo `Exec=`.
///
/// Elimina comillas, códigos de campo XDG y prefijos como `env VAR=valor`.
pub fn extract_binary_from_exec(exec: &str) -> Option<String> {
    let tokens = tokenize_exec(exec);
    let mut index = 0;

    while index < tokens.len() {
        let token = &tokens[index];
        let is_env_command = token == "env"
            || Path::new(token).file_name().and_then(|name| name.to_str()) == Some("env");
        if is_env_command {
            index += 1;
            while index < tokens.len() && is_env_assignment(&tokens[index]) {
                index += 1;
            }
        } else if is_env_assignment(token) {
            index += 1;
        } else {
            break;
        }
    }

    tokens[index..]
        .iter()
        .map(|token| strip_field_codes(token))
        .find(|token| !token.is_empty())
}

fn tokenize_exec(exec: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = exec.chars();

    while let Some(c) = chars.next() {
        if let Some(active_quote) = quote {
            if c == active_quote {
                quote = None;
            } else if c == '\\' && active_quote == '"' {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            } else {
                current.push(c);
            }
            continue;
        }

        match c {
            '"' | '\'' => {
                quote = Some(c);
                in_token = true;
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                    in_token = true;
                }
            }
            c if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            c => {
                current.push(c);
                in_token = true;
            }
        }
    }

    if in_token {
        tokens.push(current);
    }
    tokens
}

fn is_env_assignment(token: &str) -> bool {
    let Some((name, _)) = token.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn strip_field_codes(token: &str) -> String {
    let mut out = String::with_capacity(token.len());
    let mut chars = token.chars().peekable();

    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('%') => {
                chars.next();
                out.push('%');
            }
            Some('f' | 'F' | 'u' | 'U' | 'i' | 'c' | 'k' | 'd' | 'D' | 'n' | 'N' | 'v' | 'm') => {
                chars.next();
            }
            _ => out.push('%'),
        }
    }

    out.trim().to_string()
}

fn resolve_exec_binary(exec: &str) -> Result<PathBuf, String> {
    let binary = extract_binary_from_exec(exec)
        .ok_or_else(|| "el campo Exec no contiene un comando ejecutable".to_string())?;
    let located = which::which(&binary)
        .map_err(|error| format!("no se encontró el binario `{binary}` ({error})"))?;
    fs::canonicalize(&located).map_err(|error| {
        format!(
            "no se pudo resolver el binario `{}`: {error}",
            located.display()
        )
    })
}

fn query_owner(manager: PackageManager, absolute_path: &Path) -> Result<String, String> {
    match manager {
        PackageManager::Dnf | PackageManager::Zypper => query_rpm_owner(absolute_path),
        PackageManager::Apt => query_dpkg_owner(absolute_path),
        PackageManager::Pacman => query_pacman_owner(absolute_path),
    }
}

fn query_rpm_owner(path: &Path) -> Result<String, String> {
    let output = Command::new("rpm")
        .arg("-qf")
        .arg(path)
        .arg("--queryformat")
        .arg("%{NAME}")
        .output()
        .map_err(|error| format!("no se pudo ejecutar `rpm`: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "`rpm -qf` no encontró dueño ({})",
            first_nonempty(&output.stderr).unwrap_or_else(|| "sin detalles".to_string())
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "`rpm -qf` devolvió una salida vacía".to_string())
}

fn query_dpkg_owner(path: &Path) -> Result<String, String> {
    let output = Command::new("dpkg")
        .arg("-S")
        .arg(path)
        .output()
        .map_err(|error| format!("no se pudo ejecutar `dpkg`: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "`dpkg -S` no encontró dueño ({})",
            first_nonempty(&output.stderr).unwrap_or_else(|| "sin detalles".to_string())
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_dpkg_owner(&stdout)
        .ok_or_else(|| "no se pudo interpretar la salida de `dpkg -S`".to_string())
}

fn query_pacman_owner(path: &Path) -> Result<String, String> {
    let output = Command::new("pacman")
        .arg("-Qoq")
        .arg(path)
        .output()
        .map_err(|error| format!("no se pudo ejecutar `pacman`: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "`pacman -Qoq` no encontró dueño ({})",
            first_nonempty(&output.stderr).unwrap_or_else(|| "sin detalles".to_string())
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
        .ok_or_else(|| "`pacman -Qoq` devolvió una salida vacía".to_string())
}

/// Interpreta la salida de `dpkg -S` (`paquete: /ruta` o `paquete:arch: /ruta`).
pub fn parse_dpkg_owner(output: &str) -> Option<String> {
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((packages, path)) = line.split_once(": ") else {
            continue;
        };
        if !path.trim_start().starts_with('/') {
            continue;
        }
        let package = packages.split(',').next()?.trim();
        let package = package.split(':').next()?.trim();
        if !package.is_empty() {
            return Some(package.to_string());
        }
    }
    None
}

fn first_nonempty(bytes: &[u8]) -> Option<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsea_entrada_desktop_valida() {
        let entry = parse_desktop_entry(
            r#"
[Desktop Entry]
Type=Application
Name=Mi Aplicación
Exec=/usr/bin/miapp %U
NoDisplay=false
Hidden=false

[Desktop Action extra]
Name=No debería usarse
Exec=/usr/bin/otro
"#,
        );
        assert_eq!(entry.name.as_deref(), Some("Mi Aplicación"));
        assert_eq!(entry.exec.as_deref(), Some("/usr/bin/miapp %U"));
        assert_eq!(entry.entry_type.as_deref(), Some("Application"));
        assert!(entry.is_launchable());
    }

    #[test]
    fn filtra_entradas_segun_especificacion() {
        let base = "[Desktop Entry]\nType=Application\nName=App\nExec=app\n";

        let no_display = parse_desktop_entry(&format!("{base}NoDisplay=true\n"));
        assert!(!no_display.is_launchable());

        let hidden = parse_desktop_entry(&format!("{base}Hidden=True\n"));
        assert!(!hidden.is_launchable());

        let link = parse_desktop_entry("[Desktop Entry]\nType=Link\nName=Web\nExec=x\n");
        assert!(!link.is_launchable());

        let no_name = parse_desktop_entry("[Desktop Entry]\nType=Application\nExec=x\n");
        assert!(!no_name.is_launchable());

        let no_exec = parse_desktop_entry("[Desktop Entry]\nType=Application\nName=X\n");
        assert!(!no_exec.is_launchable());
    }

    #[test]
    fn desescapa_nombre() {
        let entry = parse_desktop_entry(
            "[Desktop Entry]\nType=Application\nName=Nombre\\sCon\\sEspacios\nExec=x\n",
        );
        assert_eq!(entry.name.as_deref(), Some("Nombre Con Espacios"));
    }

    #[test]
    fn extrae_binario_de_exec_con_comillas_y_codigos() {
        assert_eq!(
            extract_binary_from_exec("\"/opt/Mi App/bin/app\" --flag %U %f"),
            Some("/opt/Mi App/bin/app".to_string())
        );
        assert_eq!(
            extract_binary_from_exec("'/usr/bin/app' %F"),
            Some("/usr/bin/app".to_string())
        );
        assert_eq!(
            extract_binary_from_exec("env LANG=C.UTF-8 FOO=bar /usr/bin/app %u"),
            Some("/usr/bin/app".to_string())
        );
        assert_eq!(
            extract_binary_from_exec("/usr/bin/env VAR=1 /usr/bin/app"),
            Some("/usr/bin/app".to_string())
        );
        assert_eq!(
            extract_binary_from_exec("app --file=%f"),
            Some("app".to_string())
        );
        assert_eq!(extract_binary_from_exec("   "), None);
    }

    #[test]
    fn preserva_porcentaje_escapado() {
        assert_eq!(
            extract_binary_from_exec("app 100%%"),
            Some("app".to_string())
        );
    }

    #[test]
    fn parsea_salida_de_dpkg() {
        assert_eq!(
            parse_dpkg_owner("firefox: /usr/lib/firefox/firefox\n"),
            Some("firefox".to_string())
        );
        assert_eq!(
            parse_dpkg_owner("libfoo:amd64: /usr/lib/libfoo.so\n"),
            Some("libfoo".to_string())
        );
        assert_eq!(parse_dpkg_owner("sin_formato\n"), None);
    }

    #[test]
    fn lista_negra_no_distingue_mayusculas() {
        assert!(is_blacklisted("gnome-shell"));
        assert!(is_blacklisted("Xorg-x11-server-Xorg"));
        assert!(is_blacklisted("KWin"));
        assert!(is_blacklisted("plasma-desktop"));
        assert!(!is_blacklisted("firefox"));
    }

    #[test]
    fn valida_nombres_seguros() {
        assert!(is_safe_package_name("org.spotify.Client"));
        assert!(is_safe_package_name("g++-13"));
        assert!(is_safe_package_name("python3.12"));
        assert!(!is_safe_package_name("--option"));
        assert!(!is_safe_package_name("pkg;rm -rf /"));
        assert!(!is_safe_package_name(""));
    }
}
