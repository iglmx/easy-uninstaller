//! Módulo A: detección de la distribución, gestor de paquetes nativo, Flatpak
//! y sistemas atómicos basados en `rpm-ostree`.

use std::path::Path;
use std::process::Command;

use serde_json::Value;

/// Gestor de paquetes nativo soportado por la aplicación.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PackageManager {
    Dnf,
    Apt,
    Pacman,
    Zypper,
}

impl PackageManager {
    /// Nombre legible para mostrar en la interfaz.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Dnf => "DNF (RPM)",
            Self::Apt => "APT (DEB)",
            Self::Pacman => "Pacman (Arch)",
            Self::Zypper => "Zypper (RPM)",
        }
    }
}

/// Sistema atómico/inmutable soportado.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtomicBackend {
    RpmOstree,
}

impl AtomicBackend {
    /// Nombre legible para mostrar en la interfaz.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::RpmOstree => "rpm-ostree (Fedora atómica)",
        }
    }
}

/// Información del entorno detectado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DistroInfo {
    pub pretty_name: String,
    pub id: String,
    pub package_manager: Option<PackageManager>,
    pub has_flatpak: bool,
    pub atomic: Option<AtomicBackend>,
}

/// Datos relevantes leídos de `/etc/os-release`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OsRelease {
    pretty_name: String,
    id: String,
    ostree_version: Option<String>,
}

/// Detecta la distribución, el gestor de paquetes nativo, Flatpak y si se trata
/// de un sistema atómico Fedora basado en `rpm-ostree`.
///
/// Debe invocarse desde un hilo de trabajo, nunca desde el hilo de renderizado.
pub fn detect() -> DistroInfo {
    let release = read_os_release_info(Path::new("/etc/os-release"));
    let has_rpm_ostree = which::which("rpm-ostree").is_ok();
    let atomic = detect_atomic_backend(
        Path::new("/run/ostree-booted").exists(),
        has_rpm_ostree,
        release.ostree_version.is_some(),
    );
    let package_manager = detect_package_manager();
    let has_flatpak = which::which("flatpak").is_ok();

    DistroInfo {
        pretty_name: release.pretty_name,
        id: release.id,
        package_manager,
        has_flatpak,
        atomic,
    }
}

fn detect_atomic_backend(
    ostree_booted: bool,
    has_rpm_ostree: bool,
    has_ostree_version: bool,
) -> Option<AtomicBackend> {
    if has_rpm_ostree && (ostree_booted || has_ostree_version) {
        Some(AtomicBackend::RpmOstree)
    } else {
        None
    }
}

/// Detecta el gestor de paquetes nativo comprobando binarios en `$PATH`.
fn detect_package_manager() -> Option<PackageManager> {
    if which::which("dnf").is_ok() {
        return Some(PackageManager::Dnf);
    }
    if which::which("apt-get").is_ok() || which::which("apt").is_ok() {
        return Some(PackageManager::Apt);
    }
    if which::which("pacman").is_ok() {
        return Some(PackageManager::Pacman);
    }
    if which::which("zypper").is_ok() {
        return Some(PackageManager::Zypper);
    }
    None
}

/// Lee `/etc/os-release` devolviendo `(PRETTY_NAME, ID)` con valores de respaldo.
#[cfg(test)]
fn read_os_release(path: &Path) -> (String, String) {
    let info = read_os_release_info(path);
    (info.pretty_name, info.id)
}

/// Parsea el contenido de un archivo `os-release` según la especificación XDG.
#[cfg(test)]
fn parse_os_release(contents: &str) -> (String, String) {
    let info = parse_os_release_info(contents);
    (info.pretty_name, info.id)
}

fn read_os_release_info(path: &Path) -> OsRelease {
    match std::fs::read_to_string(path) {
        Ok(contents) => parse_os_release_info(&contents),
        Err(_) => OsRelease {
            pretty_name: "Linux (distribución no detectada)".to_string(),
            id: "linux".to_string(),
            ostree_version: None,
        },
    }
}

fn parse_os_release_info(contents: &str) -> OsRelease {
    let mut pretty_name: Option<String> = None;
    let mut id: Option<String> = None;
    let mut ostree_version: Option<String> = None;

    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = unquote_os_release(value.trim());
        match key.trim() {
            "PRETTY_NAME" if !value.is_empty() => pretty_name = Some(value),
            "ID" if !value.is_empty() => id = Some(value),
            "OSTREE_VERSION" if !value.is_empty() => ostree_version = Some(value),
            _ => {}
        }
    }

    let id = id.unwrap_or_else(|| "linux".to_string());
    let pretty_name = pretty_name.unwrap_or_else(|| id.clone());
    OsRelease {
        pretty_name,
        id,
        ostree_version,
    }
}

/// Elimina comillas y procesa escapes simples de un valor de `os-release`.
fn unquote_os_release(value: &str) -> String {
    if value.len() >= 2 {
        let bytes = value.as_bytes();
        let first = bytes[0];
        let last = bytes[value.len() - 1];
        if first == b'\'' && last == b'\'' {
            return value[1..value.len() - 1].to_string();
        }
        if first == b'"' && last == b'"' {
            let inner = &value[1..value.len() - 1];
            let mut out = String::with_capacity(inner.len());
            let mut chars = inner.chars();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    match chars.next() {
                        Some('"') => out.push('"'),
                        Some('\\') => out.push('\\'),
                        Some('$') => out.push('$'),
                        Some('`') => out.push('`'),
                        Some('n') => out.push('\n'),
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
            return out;
        }
    }
    value.to_string()
}

/// Estado de `rpm-ostree` relevante para la aplicación.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RpmOstreeState {
    /// Paquetes en capas (overlay) del despliegue actualmente arrancado.
    pub layered_packages: Vec<String>,
    /// Paquetes locales en capas (NEVRA) del despliegue actualmente arrancado.
    pub layered_local_packages: Vec<String>,
    /// Paquetes de la imagen base con eliminación pendiente para el próximo arranque.
    pub pending_base_removals: Vec<String>,
    /// Paquetes en capas presentes en el despliegue arrancado que ya no estarán
    /// en el próximo despliegue.
    pub pending_layered_removals: Vec<String>,
}

impl RpmOstreeState {
    /// Indica si un paquete está instalado como capa sobre la imagen base.
    pub fn is_layered(&self, package: &str) -> bool {
        self.layered_packages.iter().any(|item| item == package)
            || self
                .layered_local_packages
                .iter()
                .any(|item| item == package)
    }

    /// Indica si un paquete ya está programado para eliminarse en el próximo arranque.
    pub fn is_pending_removal(&self, package: &str) -> bool {
        self.pending_base_removals
            .iter()
            .any(|item| item == package)
            || self
                .pending_layered_removals
                .iter()
                .any(|item| item == package)
    }
}

/// Consulta `rpm-ostree status --json` y devuelve el estado interpretado.
///
/// Debe invocarse desde un hilo de trabajo.
pub fn query_rpm_ostree_state() -> Result<RpmOstreeState, String> {
    let output = Command::new("rpm-ostree")
        .args(["status", "--json"])
        .output()
        .map_err(|error| format!("no se pudo ejecutar `rpm-ostree status --json`: {error}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("sin detalles");
        return Err(format!("`rpm-ostree status --json` falló: {detail}"));
    }
    parse_rpm_ostree_state_json(&String::from_utf8_lossy(&output.stdout))
}

/// Interpreta la salida JSON de `rpm-ostree status --json`.
pub fn parse_rpm_ostree_state_json(json: &str) -> Result<RpmOstreeState, String> {
    let root: Value = serde_json::from_str(json)
        .map_err(|error| format!("JSON de rpm-ostree no válido: {error}"))?;
    let deployments = root
        .get("deployments")
        .and_then(Value::as_array)
        .ok_or_else(|| "la salida de rpm-ostree no contiene `deployments`".to_string())?;
    if deployments.is_empty() {
        return Err("rpm-ostree no reportó ningún despliegue".to_string());
    }

    let booted_index = deployments
        .iter()
        .position(|deployment| deployment.get("booted").and_then(Value::as_bool) == Some(true));
    let booted = match booted_index.and_then(|index| deployments.get(index)) {
        Some(deployment) => deployment,
        None => &deployments[0],
    };

    let booted_repo_layers = layer_identifiers(booted, false);
    let booted_local_layers = layer_identifiers(booted, true);
    let mut state = RpmOstreeState {
        layered_packages: booted_repo_layers.clone(),
        layered_local_packages: booted_local_layers.clone(),
        pending_base_removals: Vec::new(),
        pending_layered_removals: Vec::new(),
    };

    // `rpm-ostree status` coloca primero el despliegue que se usará en el próximo
    // arranque; si no es el arrancado, sus cambios están pendientes de reinicio.
    let next = &deployments[0];
    let next_is_booted = next.get("booted").and_then(Value::as_bool) == Some(true);
    if booted_index.is_some() && !next_is_booted {
        let mut pending_base = string_array(next, "requested-base-removals");
        pending_base.extend(string_array(next, "base-removals"));
        state.pending_base_removals = unique_sorted(pending_base);

        let next_repo_layers = layer_identifiers(next, false);
        let next_local_layers = layer_identifiers(next, true);
        let mut pending_layers: Vec<String> = booted_repo_layers
            .iter()
            .filter(|package| !next_repo_layers.contains(package))
            .cloned()
            .collect();
        pending_layers.extend(
            booted_local_layers
                .iter()
                .filter(|package| !next_local_layers.contains(package))
                .cloned(),
        );
        state.pending_layered_removals = unique_sorted(pending_layers);
    }

    Ok(state)
}

fn layer_identifiers(deployment: &Value, local: bool) -> Vec<String> {
    if local {
        let mut packages = string_array(deployment, "requested-local-packages");
        packages.extend(string_array(
            deployment,
            "requested-local-fileoverride-packages",
        ));
        unique_sorted(packages)
    } else {
        let mut packages = string_array(deployment, "packages");
        packages.extend(string_array(deployment, "requested-packages"));
        unique_sorted(packages)
    }
}

fn string_array(value: &Value, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|array| {
            array
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn unique_sorted(mut items: Vec<String>) -> Vec<String> {
    items.retain(|item| !item.is_empty());
    items.sort();
    items.dedup();
    items
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parsea_os_release_con_comillas_y_escapes() {
        let content = r#"
# comentario
NAME="Fedora Linux"
PRETTY_NAME="Fedora \"Linux\" 45"
ID=fedora
VERSION_ID="45"
"#;
        let (pretty, id) = parse_os_release(content);
        assert_eq!(pretty, "Fedora \"Linux\" 45");
        assert_eq!(id, "fedora");
    }

    #[test]
    fn usa_id_como_respaldo_si_falta_pretty_name() {
        let (pretty, id) = parse_os_release("ID=arch\n");
        assert_eq!(pretty, "arch");
        assert_eq!(id, "arch");
    }

    #[test]
    fn valores_por_defecto_si_esta_vacio() {
        let (pretty, id) = parse_os_release("");
        assert_eq!(id, "linux");
        assert_eq!(pretty, "linux");
    }

    #[test]
    fn lectura_de_archivo_inexistente_no_falla() {
        let (pretty, id) = read_os_release(Path::new("/ruta/que/no/existe/os-release"));
        assert_eq!(id, "linux");
        assert!(!pretty.is_empty());
    }

    #[test]
    fn detecta_ostree_version_en_os_release() {
        let info = parse_os_release_info("ID=fedora\nOSTREE_VERSION='45.1'\n");
        assert_eq!(info.ostree_version.as_deref(), Some("45.1"));
    }

    #[test]
    fn detecta_backend_atomico_solo_si_corresponde() {
        assert_eq!(
            detect_atomic_backend(true, true, false),
            Some(AtomicBackend::RpmOstree)
        );
        assert_eq!(
            detect_atomic_backend(false, true, true),
            Some(AtomicBackend::RpmOstree)
        );
        assert_eq!(detect_atomic_backend(false, true, false), None);
        assert_eq!(detect_atomic_backend(true, false, true), None);
    }

    #[test]
    fn parsea_rpm_ostree_arrancado_sin_cambios_pendientes() {
        let json = r#"
{
  "deployments": [
    {
      "booted": true,
      "staged": false,
      "packages": ["htop"],
      "requested-packages": ["htop"],
      "requested-local-packages": [],
      "requested-base-removals": []
    }
  ]
}
"#;
        let state = parse_rpm_ostree_state_json(json).unwrap();
        assert_eq!(state.layered_packages, vec!["htop"]);
        assert!(state.layered_local_packages.is_empty());
        assert!(state.pending_base_removals.is_empty());
        assert!(state.pending_layered_removals.is_empty());
        assert!(state.is_layered("htop"));
        assert!(!state.is_pending_removal("htop"));
    }

    #[test]
    fn parsea_rpm_ostree_con_cambios_pendientes() {
        let json = r#"
{
  "deployments": [
    {
      "booted": false,
      "staged": true,
      "packages": [],
      "requested-packages": [],
      "requested-local-packages": [],
      "requested-base-removals": ["gnome-weather"]
    },
    {
      "booted": true,
      "staged": false,
      "packages": ["htop"],
      "requested-packages": ["htop"],
      "requested-local-packages": [],
      "requested-base-removals": []
    }
  ]
}
"#;
        let state = parse_rpm_ostree_state_json(json).unwrap();
        assert_eq!(state.layered_packages, vec!["htop"]);
        assert_eq!(state.pending_base_removals, vec!["gnome-weather"]);
        assert_eq!(state.pending_layered_removals, vec!["htop"]);
        assert!(state.is_pending_removal("gnome-weather"));
        assert!(state.is_pending_removal("htop"));
    }

    #[test]
    fn parsea_rpm_ostree_con_capas_locales() {
        let json = r#"
{
  "deployments": [
    {
      "booted": true,
      "staged": false,
      "packages": [],
      "requested-packages": [],
      "requested-local-packages": ["sl-5.02-26.fc45.aarch64"],
      "requested-base-removals": []
    }
  ]
}
"#;
        let state = parse_rpm_ostree_state_json(json).unwrap();
        assert_eq!(
            state.layered_local_packages,
            vec!["sl-5.02-26.fc45.aarch64"]
        );
        assert!(state.is_layered("sl-5.02-26.fc45.aarch64"));
    }

    #[test]
    fn rechaza_json_de_rpm_ostree_invalido() {
        assert!(parse_rpm_ostree_state_json("no es json").is_err());
        assert!(parse_rpm_ostree_state_json(r#"{"deployments": []}"#).is_err());
    }
}
