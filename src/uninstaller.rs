//! Módulo C: ejecución de desinstalaciones, batching con `pkexec` y limpieza.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;

use thiserror::Error;

use crate::distro_detect::{query_rpm_ostree_state, AtomicBackend, PackageManager, RpmOstreeState};

/// Flujo del que proviene una línea de log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogStream {
    Stdout,
    Stderr,
    Info,
}

/// Línea emitida durante una operación de desinstalación.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub stream: LogStream,
    pub text: String,
}

impl LogLine {
    pub fn info(text: impl Into<String>) -> Self {
        Self {
            stream: LogStream::Info,
            text: text.into(),
        }
    }

    pub fn stdout(text: impl Into<String>) -> Self {
        Self {
            stream: LogStream::Stdout,
            text: text.into(),
        }
    }

    pub fn stderr(text: impl Into<String>) -> Self {
        Self {
            stream: LogStream::Stderr,
            text: text.into(),
        }
    }
}

/// Errores de dominio del módulo de desinstalación.
#[derive(Debug, Error)]
pub enum UninstallError {
    #[error(
        "Nombre de paquete no válido: `{0}`. Solo se permiten caracteres [a-zA-Z0-9.+_-] y no puede empezar por '-'."
    )]
    InvalidPackageName(String),

    #[error("No hay un gestor de paquetes nativo disponible para desinstalar paquetes nativos.")]
    MissingPackageManager,

    #[error("No se pudo consultar el estado de rpm-ostree: {0}")]
    RpmOstreeStatus(String),

    #[error("No se pudieron consultar las dependencias instaladas con rpm: {0}")]
    DependencyQuery(String),

    #[error(
        "No se pudo completar la operación privilegiada: autenticación cancelada o denegada, o comando no disponible (pkexec devolvió {code})."
    )]
    AuthorizationError { code: i32 },

    #[error("No se pudo iniciar el comando `{command}`: {source}")]
    Spawn {
        command: String,
        #[source]
        source: std::io::Error,
    },

    #[error("El comando `{command}` finalizó con código de salida {code}.")]
    CommandFailed { command: String, code: i32 },

    #[error("El comando `{command}` fue terminado por una señal.")]
    CommandTerminated { command: String },

    #[error("Error de E/S al esperar al comando `{command}`: {source}")]
    Wait {
        command: String,
        #[source]
        source: std::io::Error,
    },
}

/// Conjunto de paquetes solicitados para desinstalar.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UninstallRequest {
    pub package_manager: Option<PackageManager>,
    pub atomic: Option<AtomicBackend>,
    pub native_packages: Vec<String>,
    pub flatpak_system: Vec<String>,
    pub flatpak_user: Vec<String>,
    pub autoremove: bool,
}

/// Resultado de una operación de desinstalación.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UninstallOutcome {
    /// Los cambios de `rpm-ostree` requieren reiniciar para aplicarse.
    pub reboot_required: bool,
    /// Paquetes que quedarán eliminados en el próximo arranque.
    pub pending_removals: Vec<String>,
}

/// Comando preparado para ejecutarse sin pasar por un shell del sistema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
}

impl CommandSpec {
    fn new(program: &str, args: impl IntoIterator<Item = String>) -> Self {
        Self {
            program: program.to_string(),
            args: args.into_iter().collect(),
        }
    }

    /// Representación legible del comando para la consola de logs.
    pub fn display(&self) -> String {
        let mut parts = Vec::with_capacity(self.args.len() + 1);
        parts.push(quote_argument(&self.program));
        for arg in &self.args {
            parts.push(quote_argument(arg));
        }
        parts.join(" ")
    }
}

/// Valida explícitamente que un nombre de paquete contenga únicamente
/// caracteres seguros (`[a-zA-Z0-9.+_-]`) y no pueda interpretarse como opción.
pub fn is_valid_package_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name.chars().any(|c| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '_' | '-'))
}

/// Valida una lista completa de nombres de paquete.
pub fn validate_package_names(names: &[String]) -> Result<(), UninstallError> {
    for name in names {
        if !is_valid_package_name(name) {
            return Err(UninstallError::InvalidPackageName(name.clone()));
        }
    }
    Ok(())
}

/// Construye los comandos nativos para el gestor indicado.
///
/// Los paquetes se validan antes de interpolarlos en el script de `sh -c`.
pub fn build_native_commands(
    manager: PackageManager,
    packages: &[String],
    autoremove: bool,
) -> Result<Vec<CommandSpec>, UninstallError> {
    validate_package_names(packages)?;
    if packages.is_empty() {
        return Ok(Vec::new());
    }

    let command = match manager {
        PackageManager::Dnf => {
            if autoremove {
                pkexec_shell(format!(
                    "dnf remove -y {} && dnf autoremove -y",
                    packages.join(" ")
                ))
            } else {
                pkexec(&["dnf", "remove", "-y"], packages)
            }
        }
        PackageManager::Apt => {
            if autoremove {
                pkexec_shell(format!(
                    "apt-get purge -y {} && apt-get autoremove --purge -y",
                    packages.join(" ")
                ))
            } else {
                pkexec(&["apt-get", "purge", "-y"], packages)
            }
        }
        PackageManager::Pacman => pkexec(&["pacman", "-Rns", "--noconfirm"], packages),
        PackageManager::Zypper => pkexec(&["zypper", "remove", "-u", "-y"], packages),
    };

    Ok(vec![command])
}

/// Construye los comandos de `rpm-ostree` para un sistema atómico Fedora.
///
/// Los paquetes de la imagen base se eliminan con `override remove` y los
/// paquetes en capas con `uninstall`. Si se seleccionan ambos tipos se agrupan
/// en una sola invocación privilegiada.
pub fn build_rpm_ostree_commands(
    base_packages: &[String],
    layered_packages: &[String],
) -> Result<Vec<CommandSpec>, UninstallError> {
    validate_package_names(base_packages)?;
    validate_package_names(layered_packages)?;

    match (base_packages.is_empty(), layered_packages.is_empty()) {
        (true, true) => Ok(Vec::new()),
        (false, true) => Ok(vec![pkexec(
            &["rpm-ostree", "override", "remove"],
            base_packages,
        )]),
        (true, false) => Ok(vec![pkexec(&["rpm-ostree", "uninstall"], layered_packages)]),
        (false, false) => {
            let base_command = format!("rpm-ostree override remove {}", base_packages.join(" "));
            let layered_command = format!("rpm-ostree uninstall {}", layered_packages.join(" "));
            Ok(vec![pkexec_shell(format!(
                "{base_command} && {layered_command}"
            ))])
        }
    }
}

/// Construye los comandos de Flatpak (sin `pkexec`: Flatpak gestiona su propio polkit).
pub fn build_flatpak_commands(
    system_packages: &[String],
    user_packages: &[String],
    autoremove: bool,
) -> Result<Vec<CommandSpec>, UninstallError> {
    validate_package_names(system_packages)?;
    validate_package_names(user_packages)?;

    let mut commands = Vec::new();
    if !system_packages.is_empty() {
        commands.push(flatpak(
            &["uninstall", "--system", "--delete-data", "-y"],
            system_packages,
        ));
    }
    if !user_packages.is_empty() {
        commands.push(flatpak(
            &["uninstall", "--user", "--delete-data", "-y"],
            user_packages,
        ));
    }
    if autoremove && (!system_packages.is_empty() || !user_packages.is_empty()) {
        commands.push(flatpak(&["uninstall", "--unused", "-y"], &[]));
    }

    Ok(commands)
}

fn pkexec(prefix_args: &[&str], packages: &[String]) -> CommandSpec {
    let mut args: Vec<String> = prefix_args.iter().map(|arg| (*arg).to_string()).collect();
    args.extend(packages.iter().cloned());
    CommandSpec::new("pkexec", args)
}

fn pkexec_shell(script: String) -> CommandSpec {
    CommandSpec::new("pkexec", ["sh".to_string(), "-c".to_string(), script])
}

fn flatpak(prefix_args: &[&str], packages: &[String]) -> CommandSpec {
    let mut args: Vec<String> = prefix_args.iter().map(|arg| (*arg).to_string()).collect();
    args.extend(packages.iter().cloned());
    CommandSpec::new("flatpak", args)
}

fn quote_argument(arg: &str) -> String {
    let safe = !arg.is_empty()
        && arg.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '-' | '_' | '.' | '/' | '+' | ':' | '=' | '%' | '{' | '}')
        });
    if safe {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

fn classify_rpm_ostree_packages(
    packages: &[String],
    state: &RpmOstreeState,
) -> (Vec<String>, Vec<String>) {
    let mut base_packages = Vec::new();
    let mut layered_packages = Vec::new();

    for package in packages {
        if let Some(selector) = layered_uninstall_selector(package, state) {
            layered_packages.push(selector);
        } else {
            base_packages.push(package.clone());
        }
    }

    (base_packages, layered_packages)
}

fn layered_uninstall_selector(package: &str, state: &RpmOstreeState) -> Option<String> {
    if state.layered_packages.iter().any(|item| item == package)
        || state
            .layered_local_packages
            .iter()
            .any(|item| item == package)
    {
        return Some(package.to_string());
    }
    if state.layered_local_packages.is_empty() {
        return None;
    }

    // `rpm-ostree uninstall` requiere el NEVRA completo para paquetes locales.
    let output = Command::new("rpm")
        .args([
            "-q",
            "--qf",
            "%{NAME}-%{VERSION}-%{RELEASE}.%{ARCH}",
            package,
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let nevra = String::from_utf8_lossy(&output.stdout).trim().to_string();
    state
        .layered_local_packages
        .iter()
        .find(|item| **item == nevra)
        .cloned()
}

/// Amplía un conjunto inicial de paquetes con todos los paquetes instalados que
/// dependen de ellos, directa o transitivamente.
///
/// En sistemas atómicos `rpm-ostree override remove` no elimina automáticamente
/// los dependientes de un paquete de la imagen base (por ejemplo,
/// `firefox-langpacks` requiere `firefox`). Sin incluirlos, la transacción falla
/// al resolver dependencias.
fn expand_with_dependents<F>(
    initial: &[String],
    mut dependents_of: F,
) -> Result<Vec<String>, UninstallError>
where
    F: FnMut(&str) -> Result<Vec<String>, UninstallError>,
{
    let mut packages = BTreeSet::new();
    let mut queue = Vec::new();
    for package in initial {
        if packages.insert(package.clone()) {
            queue.push(package.clone());
        }
    }

    let mut index = 0;
    while index < queue.len() {
        let package = queue[index].clone();
        index += 1;
        for dependent in dependents_of(&package)? {
            if dependent == package || !is_valid_package_name(&dependent) {
                continue;
            }
            if packages.insert(dependent.clone()) {
                queue.push(dependent);
            }
        }
    }

    Ok(packages.into_iter().collect())
}

/// Obtiene los paquetes instalados que requieren `package`.
fn rpm_dependents_of(package: &str) -> Result<Vec<String>, UninstallError> {
    let mut terms = rpm_provided_capabilities(package)?;
    terms.push(package.to_string());
    terms.extend(rpm_owned_files(package)?);
    terms.sort();
    terms.dedup();
    query_rpm_whatrequires(&terms)
}

fn rpm_provided_capabilities(package: &str) -> Result<Vec<String>, UninstallError> {
    let output = Command::new("rpm")
        .args(["-q", "--qf", "[%{PROVIDENAME}\n]", "--", package])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            UninstallError::DependencyQuery(format!(
                "no se pudo ejecutar `rpm` para consultar capacidades de `{package}`: {error}"
            ))
        })?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(UninstallError::DependencyQuery(format!(
            "`rpm -q --provides {package}` falló: {detail}"
        )));
    }
    Ok(parse_rpm_query_lines(&output.stdout))
}

fn rpm_owned_files(package: &str) -> Result<Vec<String>, UninstallError> {
    let output = Command::new("rpm")
        .args(["-q", "--list", "--", package])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            UninstallError::DependencyQuery(format!(
                "no se pudo ejecutar `rpm` para consultar archivos de `{package}`: {error}"
            ))
        })?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(UninstallError::DependencyQuery(format!(
            "`rpm -q --list {package}` falló: {detail}"
        )));
    }
    Ok(parse_rpm_query_lines(&output.stdout))
}

fn query_rpm_whatrequires(terms: &[String]) -> Result<Vec<String>, UninstallError> {
    const CHUNK_SIZE: usize = 200;
    let mut dependents = BTreeSet::new();

    for chunk in terms.chunks(CHUNK_SIZE) {
        let output = Command::new("rpm")
            .args(["-q", "--whatrequires", "--qf", "%{NAME}\n", "--"])
            .args(chunk)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()
            .map_err(|error| {
                UninstallError::DependencyQuery(format!(
                    "no se pudo ejecutar `rpm --whatrequires`: {error}"
                ))
            })?;

        if let Some(detail) = rpm_whatrequires_failure(output.status, &output.stderr) {
            return Err(UninstallError::DependencyQuery(format!(
                "`rpm --whatrequires` falló: {detail}"
            )));
        }

        for name in parse_rpm_query_lines(&output.stdout) {
            if is_valid_package_name(&name) {
                dependents.insert(name);
            }
        }
    }

    Ok(dependents.into_iter().collect())
}

fn parse_rpm_query_lines(bytes: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// Interpreta un fallo de `rpm -q --whatrequires`.
///
/// RPM devuelve como código de salida el número de capacidades sin ninguna
/// coincidencia (hasta 254) y escribe el aviso en stdout. Ese caso no es un
/// error real; solo lo es una salida por stderr o una terminación por señal.
fn rpm_whatrequires_failure(status: ExitStatus, stderr: &[u8]) -> Option<String> {
    if status.success() {
        return None;
    }
    let detail = String::from_utf8_lossy(stderr).trim().to_string();
    if detail.is_empty() && status.code().is_some() {
        return None;
    }
    Some(if detail.is_empty() {
        describe_status(status)
    } else {
        detail
    })
}

/// Ejecuta la desinstalación completa, emitiendo los logs en tiempo real.
///
/// Debe invocarse desde un hilo de trabajo. Los comandos se ejecutan en serie y
/// la primera credencial de `pkexec` cubre todos los paquetes nativos agrupados.
pub fn uninstall<F>(
    request: &UninstallRequest,
    mut log: F,
) -> Result<UninstallOutcome, UninstallError>
where
    F: FnMut(LogLine),
{
    validate_package_names(&request.native_packages)?;
    validate_package_names(&request.flatpak_system)?;
    validate_package_names(&request.flatpak_user)?;

    let mut outcome = UninstallOutcome::default();

    if !request.native_packages.is_empty() {
        if request.atomic == Some(AtomicBackend::RpmOstree) {
            let state = query_rpm_ostree_state().map_err(UninstallError::RpmOstreeStatus)?;
            let mut active = Vec::new();
            let mut already_pending = Vec::new();

            for package in &request.native_packages {
                if state.is_pending_removal(package) {
                    already_pending.push(package.clone());
                    log(LogLine::info(format!(
                        "`{package}` ya está pendiente de eliminarse en el próximo reinicio; se omite."
                    )));
                } else {
                    active.push(package.clone());
                }
            }

            if !already_pending.is_empty() {
                outcome.reboot_required = true;
                outcome.pending_removals.extend(already_pending);
            }

            if !active.is_empty() {
                log(LogLine::info(
                    "Sistema atómico Fedora detectado: se usará rpm-ostree. Los cambios se aplicarán en el próximo reinicio.",
                ));

                // `rpm-ostree override remove` no elimina dependientes de forma
                // automática: si un paquete de la imagen base requiere al que se
                // quita, la transacción falla en la resolución de dependencias.
                let expanded_packages = expand_with_dependents(&active, rpm_dependents_of)?;
                let added_dependents: Vec<String> = expanded_packages
                    .iter()
                    .filter(|package| !active.contains(package))
                    .cloned()
                    .collect();
                if !added_dependents.is_empty() {
                    log(LogLine::info(format!(
                        "Se incluyen también los paquetes que dependen de la selección: {}",
                        added_dependents.join(", ")
                    )));
                }

                let packages_to_remove: Vec<String> = expanded_packages
                    .iter()
                    .filter(|package| !state.is_pending_removal(package))
                    .cloned()
                    .collect();

                let (base_packages, layered_packages) =
                    classify_rpm_ostree_packages(&packages_to_remove, &state);
                if !base_packages.is_empty() {
                    log(LogLine::info(format!(
                        "Paquetes de la imagen base (rpm-ostree override remove): {}",
                        base_packages.join(", ")
                    )));
                }
                if !layered_packages.is_empty() {
                    log(LogLine::info(format!(
                        "Paquetes en capas (rpm-ostree uninstall): {}",
                        layered_packages.join(", ")
                    )));
                }

                let commands = build_rpm_ostree_commands(&base_packages, &layered_packages)?;
                for command in &commands {
                    run_command(command, &mut log)?;
                }

                outcome.reboot_required = true;
                outcome.pending_removals.extend(expanded_packages);
                log(LogLine::info(
                    "Cambios preparados con rpm-ostree. Reinicia el equipo para aplicar la desinstalación.",
                ));
            }

            outcome.pending_removals.sort();
            outcome.pending_removals.dedup();
        } else {
            let manager = request
                .package_manager
                .ok_or(UninstallError::MissingPackageManager)?;
            let commands =
                build_native_commands(manager, &request.native_packages, request.autoremove)?;
            for command in &commands {
                run_command(command, &mut log)?;
            }
            if manager == PackageManager::Pacman && request.autoremove {
                cleanup_pacman_orphans(&mut log)?;
            }
        }
    }

    let flatpak_commands = build_flatpak_commands(
        &request.flatpak_system,
        &request.flatpak_user,
        request.autoremove,
    )?;
    for command in &flatpak_commands {
        run_command(command, &mut log)?;
    }

    log(LogLine::info("Operación de desinstalación finalizada."));
    Ok(outcome)
}

fn cleanup_pacman_orphans(log: &mut dyn FnMut(LogLine)) -> Result<(), UninstallError> {
    log(LogLine::info("Buscando paquetes huérfanos (pacman -Qdtq)…"));

    let output = match Command::new("pacman")
        .arg("-Qdtq")
        .stdin(Stdio::null())
        .output()
    {
        Ok(output) => output,
        Err(error) => {
            log(LogLine::stderr(format!(
                "Aviso: no se pudo ejecutar `pacman -Qdtq`: {error}"
            )));
            return Ok(());
        }
    };

    for line in String::from_utf8_lossy(&output.stderr).lines() {
        let line = line.trim();
        if !line.is_empty() {
            log(LogLine::stderr(line.to_string()));
        }
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let raw_names: Vec<String> = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();

    if raw_names.is_empty() {
        if output.status.success() || output.status.code() == Some(1) {
            log(LogLine::info("No hay paquetes huérfanos que eliminar."));
        } else {
            log(LogLine::stderr(format!(
                "Aviso: `pacman -Qdtq` finalizó con {}; se omite la limpieza de huérfanos.",
                describe_status(output.status)
            )));
        }
        return Ok(());
    }

    let mut orphans: Vec<String> = Vec::new();
    for name in raw_names {
        if is_valid_package_name(&name) {
            if !orphans.contains(&name) {
                orphans.push(name);
            }
        } else {
            log(LogLine::stderr(format!(
                "Aviso: se omite nombre de huérfano no válido: `{name}`"
            )));
        }
    }

    if orphans.is_empty() {
        return Ok(());
    }

    let command = pkexec(&["pacman", "-Rns", "--noconfirm"], &orphans);
    run_command(&command, log)
}

fn describe_status(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("código {code}"),
        None => "una señal".to_string(),
    }
}

fn run_command(spec: &CommandSpec, log: &mut dyn FnMut(LogLine)) -> Result<(), UninstallError> {
    let display = spec.display();
    log(LogLine::info(format!("$ {display}")));

    let mut command = Command::new(&spec.program);
    command
        .args(&spec.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.spawn().map_err(|source| UninstallError::Spawn {
        command: display.clone(),
        source,
    })?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (tx, rx) = mpsc::channel::<LogLine>();

    let stdout_thread = stdout.map(|pipe| spawn_pipe_reader(pipe, LogStream::Stdout, tx.clone()));
    let stderr_thread = stderr.map(|pipe| spawn_pipe_reader(pipe, LogStream::Stderr, tx.clone()));
    drop(tx);

    // Los lectores drenan stdout/stderr en hilos separados; aquí se consumen las
    // líneas hasta que ambos pipes se cierran, evitando bloqueos por buffer lleno.
    for line in rx {
        log(line);
    }

    if let Some(handle) = stdout_thread {
        let _ = handle.join();
    }
    if let Some(handle) = stderr_thread {
        let _ = handle.join();
    }

    let status = child.wait().map_err(|source| UninstallError::Wait {
        command: display.clone(),
        source,
    })?;

    check_status(&spec.program, &display, status)
}

fn spawn_pipe_reader<R>(
    pipe: R,
    stream: LogStream,
    tx: mpsc::Sender<LogLine>,
) -> thread::JoinHandle<()>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let mut reader = BufReader::new(pipe);
        let mut buffer = Vec::new();
        loop {
            buffer.clear();
            match reader.read_until(b'\n', &mut buffer) {
                Ok(0) => break,
                Ok(_) => {
                    while matches!(buffer.last().copied(), Some(b'\n' | b'\r')) {
                        buffer.pop();
                    }
                    let text = String::from_utf8_lossy(&buffer).into_owned();
                    let line = match stream {
                        LogStream::Stdout => LogLine::stdout(text),
                        LogStream::Stderr => LogLine::stderr(text),
                        LogStream::Info => LogLine::info(text),
                    };
                    if tx.send(line).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    })
}

fn check_status(program: &str, display: &str, status: ExitStatus) -> Result<(), UninstallError> {
    if status.success() {
        return Ok(());
    }
    match status.code() {
        Some(code) => {
            if program == "pkexec" && matches!(code, 126 | 127) {
                Err(UninstallError::AuthorizationError { code })
            } else {
                Err(UninstallError::CommandFailed {
                    command: display.to_string(),
                    code,
                })
            }
        }
        None => Err(UninstallError::CommandTerminated {
            command: display.to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn valida_nombres_de_paquete() {
        assert!(is_valid_package_name("firefox"));
        assert!(is_valid_package_name("org.spotify.Client"));
        assert!(is_valid_package_name("python3.12"));
        assert!(is_valid_package_name("g++"));
        assert!(is_valid_package_name("my_pkg-1.0"));

        assert!(!is_valid_package_name(""));
        assert!(!is_valid_package_name("--assume-yes"));
        assert!(!is_valid_package_name("firefox; rm -rf /"));
        assert!(!is_valid_package_name("paquete con espacios"));
        assert!(!is_valid_package_name("paquete\ninyectado"));
        assert!(!is_valid_package_name("..."));
    }

    #[test]
    fn comandos_dnf() {
        let pkgs = names(&["firefox", "vim"]);
        let without = build_native_commands(PackageManager::Dnf, &pkgs, false).unwrap();
        assert_eq!(
            without,
            vec![CommandSpec::new(
                "pkexec",
                names(&["dnf", "remove", "-y", "firefox", "vim"])
            )]
        );

        let with = build_native_commands(PackageManager::Dnf, &pkgs, true).unwrap();
        assert_eq!(
            with,
            vec![CommandSpec::new(
                "pkexec",
                names(&["sh", "-c", "dnf remove -y firefox vim && dnf autoremove -y"])
            )]
        );
    }

    #[test]
    fn comandos_apt() {
        let pkgs = names(&["firefox", "vim"]);
        let without = build_native_commands(PackageManager::Apt, &pkgs, false).unwrap();
        assert_eq!(
            without,
            vec![CommandSpec::new(
                "pkexec",
                names(&["apt-get", "purge", "-y", "firefox", "vim"])
            )]
        );

        let with = build_native_commands(PackageManager::Apt, &pkgs, true).unwrap();
        assert_eq!(
            with,
            vec![CommandSpec::new(
                "pkexec",
                names(&[
                    "sh",
                    "-c",
                    "apt-get purge -y firefox vim && apt-get autoremove --purge -y"
                ])
            )]
        );
    }

    #[test]
    fn comandos_pacman_y_zypper() {
        let pkgs = names(&["firefox"]);
        assert_eq!(
            build_native_commands(PackageManager::Pacman, &pkgs, true).unwrap(),
            vec![CommandSpec::new(
                "pkexec",
                names(&["pacman", "-Rns", "--noconfirm", "firefox"])
            )]
        );
        assert_eq!(
            build_native_commands(PackageManager::Zypper, &pkgs, false).unwrap(),
            vec![CommandSpec::new(
                "pkexec",
                names(&["zypper", "remove", "-u", "-y", "firefox"])
            )]
        );
    }

    #[test]
    fn rechaza_nombres_invalidos_antes_de_construir() {
        let pkgs = names(&["firefox;rm -rf /"]);
        assert!(matches!(
            build_native_commands(PackageManager::Dnf, &pkgs, true),
            Err(UninstallError::InvalidPackageName(_))
        ));
        assert!(matches!(
            build_flatpak_commands(&pkgs, &[], false),
            Err(UninstallError::InvalidPackageName(_))
        ));
    }

    #[test]
    fn comandos_rpm_ostree_base_capas_y_mixtos() {
        let base = names(&["gnome-weather", "gnome-maps"]);
        assert_eq!(
            build_rpm_ostree_commands(&base, &[]).unwrap(),
            vec![CommandSpec::new(
                "pkexec",
                names(&[
                    "rpm-ostree",
                    "override",
                    "remove",
                    "gnome-weather",
                    "gnome-maps"
                ])
            )]
        );

        let layered = names(&["htop"]);
        assert_eq!(
            build_rpm_ostree_commands(&[], &layered).unwrap(),
            vec![CommandSpec::new(
                "pkexec",
                names(&["rpm-ostree", "uninstall", "htop"])
            )]
        );

        assert_eq!(
            build_rpm_ostree_commands(&base, &layered).unwrap(),
            vec![CommandSpec::new(
                "pkexec",
                names(&[
                    "sh",
                    "-c",
                    "rpm-ostree override remove gnome-weather gnome-maps && rpm-ostree uninstall htop"
                ])
            )]
        );

        assert!(matches!(
            build_rpm_ostree_commands(&names(&["gnome-weather;malo"]), &[]),
            Err(UninstallError::InvalidPackageName(_))
        ));
        assert!(matches!(
            build_rpm_ostree_commands(&[], &names(&["--flag"])),
            Err(UninstallError::InvalidPackageName(_))
        ));
    }

    #[test]
    fn clasifica_paquetes_rpm_ostree_base_y_capas() {
        let state = RpmOstreeState {
            layered_packages: names(&["htop", "vim"]),
            ..Default::default()
        };
        let (base, layered) =
            classify_rpm_ostree_packages(&names(&["gnome-weather", "htop", "gnome-maps"]), &state);
        assert_eq!(base, names(&["gnome-weather", "gnome-maps"]));
        assert_eq!(layered, names(&["htop"]));
    }

    #[test]
    fn amplia_paquetes_con_dependientes_transitivos() {
        let initial = names(&["firefox", "kde-connect"]);
        let expanded = expand_with_dependents(&initial, |package| {
            let dependents = match package {
                "firefox" => names(&["firefox-langpacks"]),
                "kde-connect" => names(&["kde-connect-libs"]),
                "firefox-langpacks" => names(&["firefox-langpacks", "meta-firefox"]),
                _ => Vec::new(),
            };
            Ok(dependents)
        })
        .unwrap();

        assert_eq!(
            expanded,
            names(&[
                "firefox",
                "firefox-langpacks",
                "kde-connect",
                "kde-connect-libs",
                "meta-firefox"
            ])
        );
    }

    #[test]
    fn tolera_codigo_de_salida_por_capacidades_sin_coincidencias() {
        let status = |code: &str| {
            Command::new("sh")
                .arg("-c")
                .arg(format!("exit {code}"))
                .status()
                .unwrap()
        };

        // RPM usa como código el número de capacidades no encontradas.
        assert_eq!(rpm_whatrequires_failure(status("107"), b""), None);
        assert_eq!(rpm_whatrequires_failure(status("254"), b"   \n"), None);
        assert_eq!(rpm_whatrequires_failure(status("0"), b""), None);
        assert_eq!(
            rpm_whatrequires_failure(status("2"), b"error real\n"),
            Some("error real".to_string())
        );
    }

    #[test]
    fn propaga_errores_al_ampliar_dependientes() {
        let initial = names(&["firefox"]);
        let result = expand_with_dependents(&initial, |_| {
            Err(UninstallError::DependencyQuery(
                "fallo simulado".to_string(),
            ))
        });
        assert!(matches!(result, Err(UninstallError::DependencyQuery(_))));
    }

    #[test]
    fn comandos_flatpak() {
        let system = names(&["org.gnome.Calculator"]);
        let user = names(&["org.spotify.Client"]);

        let commands = build_flatpak_commands(&system, &user, true).unwrap();
        assert_eq!(
            commands,
            vec![
                CommandSpec::new(
                    "flatpak",
                    names(&[
                        "uninstall",
                        "--system",
                        "--delete-data",
                        "-y",
                        "org.gnome.Calculator"
                    ])
                ),
                CommandSpec::new(
                    "flatpak",
                    names(&[
                        "uninstall",
                        "--user",
                        "--delete-data",
                        "-y",
                        "org.spotify.Client"
                    ])
                ),
                CommandSpec::new("flatpak", names(&["uninstall", "--unused", "-y"])),
            ]
        );

        let without_cleanup = build_flatpak_commands(&[], &user, false).unwrap();
        assert_eq!(
            without_cleanup,
            vec![CommandSpec::new(
                "flatpak",
                names(&[
                    "uninstall",
                    "--user",
                    "--delete-data",
                    "-y",
                    "org.spotify.Client"
                ])
            )]
        );
    }

    #[test]
    fn uninstall_valida_antes_de_ejecutar() {
        let request = UninstallRequest {
            package_manager: None,
            native_packages: names(&["paquete;malo"]),
            ..Default::default()
        };
        let result = uninstall(&request, |_| {});
        assert!(matches!(result, Err(UninstallError::InvalidPackageName(_))));

        let request = UninstallRequest {
            package_manager: None,
            native_packages: names(&["firefox"]),
            ..Default::default()
        };
        let result = uninstall(&request, |_| {});
        assert!(matches!(result, Err(UninstallError::MissingPackageManager)));
    }

    #[test]
    fn transmite_stdout_y_stderr_en_tiempo_real() {
        let spec = CommandSpec::new(
            "sh",
            names(&["-c", "printf 'linea1\\nlinea2\\n'; printf 'error1\\n' >&2"]),
        );
        let mut lines = Vec::new();
        run_command(&spec, &mut |line| lines.push(line)).unwrap();

        assert!(lines.contains(&LogLine::stdout("linea1")));
        assert!(lines.contains(&LogLine::stdout("linea2")));
        assert!(lines.contains(&LogLine::stderr("error1")));
    }

    #[test]
    fn informa_codigo_de_salida_no_cero() {
        let spec = CommandSpec::new("sh", names(&["-c", "exit 3"]));
        let result = run_command(&spec, &mut |_| {});
        match result {
            Err(UninstallError::CommandFailed { code, .. }) => assert_eq!(code, 3),
            other => panic!("resultado inesperado: {other:?}"),
        }
    }

    #[test]
    fn interpreta_codigos_de_pkexec() {
        let status = |code: &str| {
            Command::new("sh")
                .arg("-c")
                .arg(format!("exit {code}"))
                .status()
                .unwrap()
        };

        let result = check_status("pkexec", "pkexec dnf", status("126"));
        assert!(matches!(
            result,
            Err(UninstallError::AuthorizationError { code: 126 })
        ));
        let result = check_status("pkexec", "pkexec dnf", status("127"));
        assert!(matches!(
            result,
            Err(UninstallError::AuthorizationError { code: 127 })
        ));
        let result = check_status("flatpak", "flatpak uninstall", status("126"));
        assert!(matches!(
            result,
            Err(UninstallError::CommandFailed { code: 126, .. })
        ));
    }
}
