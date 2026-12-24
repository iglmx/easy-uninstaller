//! Interfaz gráfica basada en `eframe` / `egui`.
//!
//! Todo el trabajo de E/S y subprocesos se ejecuta en hilos secundarios y se
//! comunica con el hilo de renderizado mediante canales `mpsc`.

use std::collections::{BTreeSet, HashSet};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::thread;
use std::time::Duration;

use eframe::egui::{self, Color32, RichText};

use crate::distro_detect::{self, AtomicBackend, DistroInfo, PackageManager};
use crate::scanner::{self, AppEntry, AppSource, FlatpakScope, ScanResult};
use crate::uninstaller::{
    self, LogLine, LogStream, UninstallError, UninstallOutcome, UninstallRequest,
};

const MAX_LOG_LINES: usize = 5000;

const COLOR_MUTED: Color32 = Color32::from_rgb(150, 156, 165);
const COLOR_SUBTLE: Color32 = Color32::from_rgb(196, 202, 210);
const COLOR_NATIVE: Color32 = Color32::from_rgb(120, 210, 140);
const COLOR_FLATPAK: Color32 = Color32::from_rgb(120, 175, 255);
const COLOR_ACCENT: Color32 = Color32::from_rgb(120, 190, 255);
const COLOR_SUCCESS: Color32 = Color32::from_rgb(120, 210, 140);
const COLOR_WARNING: Color32 = Color32::from_rgb(255, 190, 90);
const COLOR_ERROR: Color32 = Color32::from_rgb(255, 130, 130);
const COLOR_DESTRUCTIVE: Color32 = Color32::from_rgb(165, 48, 48);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Native,
    Flatpak,
}

struct ScanMessage {
    distro: DistroInfo,
    result: ScanResult,
}

enum WorkerEvent {
    Log(LogLine),
    Finished(Result<UninstallOutcome, String>),
}

pub struct UninstallerApp {
    distro: Option<DistroInfo>,
    apps: Vec<AppEntry>,
    selected: HashSet<String>,
    search: String,
    filter: Filter,
    autoremove: bool,
    scanning: bool,
    scan_rx: Option<Receiver<ScanMessage>>,
    operation_running: bool,
    op_rx: Option<Receiver<WorkerEvent>>,
    logs: Vec<LogLine>,
    pending_confirmation: Option<UninstallRequest>,
    last_error: Option<String>,
}

impl UninstallerApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());

        let mut app = Self {
            distro: None,
            apps: Vec::new(),
            selected: HashSet::new(),
            search: String::new(),
            filter: Filter::All,
            autoremove: true,
            scanning: false,
            scan_rx: None,
            operation_running: false,
            op_rx: None,
            logs: Vec::new(),
            pending_confirmation: None,
            last_error: None,
        };
        app.start_scan(&cc.egui_ctx, None);
        app
    }

    fn start_scan(&mut self, ctx: &egui::Context, known_distro: Option<DistroInfo>) {
        if self.scanning {
            return;
        }
        self.scanning = true;
        let (tx, rx) = mpsc::channel();
        self.scan_rx = Some(rx);
        let ctx = ctx.clone();

        thread::spawn(move || {
            let distro = match known_distro {
                Some(distro) => distro,
                None => distro_detect::detect(),
            };
            let result = scanner::scan_apps(&distro);
            let _ = tx.send(ScanMessage { distro, result });
            ctx.request_repaint();
        });
    }

    fn start_rescan(&mut self, ctx: &egui::Context) {
        let distro = self.distro.clone();
        self.start_scan(ctx, distro);
    }

    fn poll_scan(&mut self) {
        let Some(rx) = self.scan_rx.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(message) => {
                let ScanMessage { distro, result } = message;
                let ScanResult { apps, warnings } = result;
                self.distro = Some(distro);
                self.apps = apps;
                let valid_ids: HashSet<String> = self
                    .apps
                    .iter()
                    .filter(|app| !app.pending_removal)
                    .map(|app| app.id.clone())
                    .collect();
                self.selected.retain(|id| valid_ids.contains(id));

                let count = self.apps.len();
                self.append_log(LogLine::info(format!(
                    "Escaneo completado: {count} aplicación(es) encontrada(s)."
                )));
                if !warnings.is_empty() {
                    let shown = warnings.len().min(6);
                    for warning in warnings.iter().take(shown) {
                        self.append_log(LogLine::stderr(format!("Aviso: {warning}")));
                    }
                    if warnings.len() > shown {
                        self.append_log(LogLine::stderr(format!(
                            "… y {} aviso(s) adicional(es).",
                            warnings.len() - shown
                        )));
                    }
                }

                self.scanning = false;
                self.scan_rx = None;
            }
            Err(TryRecvError::Empty) => {
                self.scan_rx = Some(rx);
            }
            Err(TryRecvError::Disconnected) => {
                self.scanning = false;
                self.scan_rx = None;
                self.last_error = Some("El hilo de escaneo finalizó inesperadamente.".to_string());
            }
        }
    }

    fn poll_operation(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.op_rx.take() else {
            return;
        };
        loop {
            match rx.try_recv() {
                Ok(WorkerEvent::Log(line)) => self.append_log(line),
                Ok(WorkerEvent::Finished(result)) => {
                    self.operation_running = false;
                    self.op_rx = None;
                    match result {
                        Ok(outcome) => {
                            if outcome.reboot_required {
                                self.append_log(LogLine::info(
                                    "Los cambios de rpm-ostree se aplicarán en el próximo reinicio. Reinicia el equipo para completar la desinstalación.",
                                ));
                            } else {
                                self.append_log(LogLine::info(
                                    "Desinstalación completada. Actualizando la lista de aplicaciones…",
                                ));
                            }
                            self.last_error = None;
                        }
                        Err(message) => {
                            self.append_log(LogLine::stderr(format!("Error: {message}")));
                            self.last_error = Some(message);
                        }
                    }
                    self.start_rescan(ctx);
                    break;
                }
                Err(TryRecvError::Empty) => {
                    self.op_rx = Some(rx);
                    break;
                }
                Err(TryRecvError::Disconnected) => {
                    self.op_rx = None;
                    if self.operation_running {
                        self.operation_running = false;
                        let message =
                            "La tarea de desinstalación finalizó inesperadamente.".to_string();
                        self.append_log(LogLine::stderr(format!("Error: {message}")));
                        self.last_error = Some(message);
                        self.start_rescan(ctx);
                    }
                    break;
                }
            }
        }
    }

    fn append_log(&mut self, line: LogLine) {
        self.logs.push(line);
        if self.logs.len() > MAX_LOG_LINES {
            let excess = self.logs.len() - MAX_LOG_LINES;
            self.logs.drain(..excess);
        }
    }

    fn build_request_from_selection(&self) -> UninstallRequest {
        let mut native = BTreeSet::new();
        let mut flatpak_system = BTreeSet::new();
        let mut flatpak_user = BTreeSet::new();

        for app in &self.apps {
            if !self.selected.contains(&app.id) {
                continue;
            }
            match app.source {
                AppSource::Native => {
                    native.insert(app.package.clone());
                }
                AppSource::Flatpak(FlatpakScope::System) => {
                    flatpak_system.insert(app.package.clone());
                }
                AppSource::Flatpak(FlatpakScope::User) => {
                    flatpak_user.insert(app.package.clone());
                }
            }
        }

        UninstallRequest {
            package_manager: self
                .distro
                .as_ref()
                .and_then(|distro| distro.package_manager),
            atomic: self.distro.as_ref().and_then(|distro| distro.atomic),
            native_packages: native.into_iter().collect(),
            flatpak_system: flatpak_system.into_iter().collect(),
            flatpak_user: flatpak_user.into_iter().collect(),
            autoremove: self.autoremove,
        }
    }

    fn open_confirmation(&mut self) {
        let request = self.build_request_from_selection();
        let is_empty = request.native_packages.is_empty()
            && request.flatpak_system.is_empty()
            && request.flatpak_user.is_empty();
        if is_empty {
            return;
        }
        if let Err(error) = validate_request(&request) {
            self.last_error = Some(error.to_string());
            return;
        }
        self.last_error = None;
        self.pending_confirmation = Some(request);
    }

    fn start_uninstall(&mut self, request: UninstallRequest, ctx: &egui::Context) {
        self.operation_running = true;
        self.last_error = None;
        self.logs.clear();

        let count = request.native_packages.len()
            + request.flatpak_system.len()
            + request.flatpak_user.len();
        self.append_log(LogLine::info(format!(
            "Iniciando desinstalación de {count} paquete(s)…"
        )));

        let (tx, rx) = mpsc::channel();
        self.op_rx = Some(rx);
        let ctx_clone = ctx.clone();

        thread::spawn(move || {
            let tx_log = tx.clone();
            let ctx_log = ctx_clone.clone();
            let mut emit = move |line: LogLine| {
                let _ = tx_log.send(WorkerEvent::Log(line));
                ctx_log.request_repaint();
            };
            let result = uninstaller::uninstall(&request, &mut emit);
            let _ = tx.send(WorkerEvent::Finished(
                result.map_err(|error| error.to_string()),
            ));
            ctx_clone.request_repaint();
        });
    }

    fn render_header(&self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("header_panel").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.label(
                RichText::new("Desinstalador de Aplicaciones")
                    .size(22.0)
                    .strong(),
            );
            ui.add_space(2.0);
            ui.horizontal_wrapped(|ui| {
                if let Some(distro) = &self.distro {
                    ui.label(RichText::new("Distribución:").strong());
                    ui.label(&distro.pretty_name);
                    ui.separator();
                    ui.label(RichText::new("Gestor de paquetes:").strong());
                    if let Some(atomic) = distro.atomic {
                        ui.label(RichText::new(atomic.display_name()).color(COLOR_WARNING));
                    } else {
                        ui.label(
                            distro
                                .package_manager
                                .map(PackageManager::display_name)
                                .unwrap_or("No detectado"),
                        );
                    }
                    ui.separator();
                    ui.label(RichText::new("Flatpak:").strong());
                    if distro.has_flatpak {
                        ui.label(RichText::new("Disponible").color(COLOR_SUCCESS));
                    } else {
                        ui.label(RichText::new("No disponible").color(COLOR_MUTED));
                    }
                } else if self.scanning {
                    ui.spinner();
                    ui.label("Detectando distribución y gestor de paquetes…");
                } else {
                    ui.label(RichText::new("Entorno no detectado.").color(COLOR_MUTED));
                }
            });
            ui.add_space(6.0);
        });
    }

    fn render_toolbar(&mut self, ctx: &egui::Context) {
        let interaction_locked = self.operation_running || self.pending_confirmation.is_some();
        egui::TopBottomPanel::top("toolbar_panel").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new("Buscar:").strong());
                ui.add(
                    egui::TextEdit::singleline(&mut self.search)
                        .hint_text("Nombre visible o paquete…")
                        .desired_width(250.0),
                );
                ui.separator();
                ui.label(RichText::new("Tipo:").strong());
                ui.selectable_value(&mut self.filter, Filter::All, "Todos");
                ui.selectable_value(&mut self.filter, Filter::Native, "Nativos");
                ui.selectable_value(&mut self.filter, Filter::Flatpak, "Flatpak");
                ui.separator();
                ui.add_enabled_ui(!interaction_locked, |ui| {
                    ui.checkbox(
                        &mut self.autoremove,
                        "Limpiar dependencias huérfanas al finalizar (autoremove)",
                    );
                });
            });
            ui.add_space(4.0);
        });
    }

    fn render_footer(&mut self, ctx: &egui::Context) {
        let pending_count = self.apps.iter().filter(|app| app.pending_removal).count();
        egui::TopBottomPanel::bottom("footer_panel").show(ctx, |ui| {
            ui.add_space(4.0);
            if pending_count > 0 {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("↻").color(COLOR_WARNING).strong());
                    ui.label(
                        RichText::new(format!(
                            "Hay {pending_count} paquete(s) pendientes de eliminarse. Reinicia el equipo para aplicar los cambios."
                        ))
                        .color(COLOR_WARNING),
                    );
                });
                ui.add_space(2.0);
            }
            if let Some(error) = self.last_error.clone() {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new("⚠").color(COLOR_ERROR).strong());
                    ui.label(RichText::new(&error).color(COLOR_ERROR));
                    if ui.small_button("Descartar").clicked() {
                        self.last_error = None;
                    }
                });
                ui.add_space(2.0);
            }

            ui.horizontal(|ui| {
                if self.operation_running {
                    ui.spinner();
                    ui.label(RichText::new("Desinstalando…").strong());
                } else if self.scanning {
                    ui.spinner();
                    ui.label("Escaneando…");
                } else if self.selected.is_empty() {
                    ui.label(RichText::new("Ninguna aplicación seleccionada.").color(COLOR_MUTED));
                } else {
                    ui.label(
                        RichText::new(format!(
                            "{} aplicación(es) seleccionada(s)",
                            self.selected.len()
                        ))
                        .strong(),
                    );
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let can_uninstall = !self.operation_running
                        && !self.scanning
                        && self.pending_confirmation.is_none()
                        && !self.selected.is_empty();
                    let uninstall_button = egui::Button::new(
                        RichText::new("Desinstalar seleccionadas")
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(COLOR_DESTRUCTIVE);
                    if ui.add_enabled(can_uninstall, uninstall_button).clicked() {
                        self.open_confirmation();
                    }

                    let can_rescan = !self.operation_running
                        && !self.scanning
                        && self.pending_confirmation.is_none();
                    if ui
                        .add_enabled(can_rescan, egui::Button::new("Re-escanear"))
                        .clicked()
                    {
                        self.start_rescan(ctx);
                    }
                });
            });
            ui.add_space(4.0);
        });
    }

    fn render_console(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("console_panel")
            .resizable(true)
            .default_height(190.0)
            .min_height(90.0)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Consola de progreso").strong());
                    if self.operation_running {
                        ui.spinner();
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if !self.logs.is_empty()
                            && !self.operation_running
                            && ui.small_button("Limpiar").clicked()
                        {
                            self.logs.clear();
                        }
                    });
                });
                ui.separator();

                let logs = &self.logs;
                egui::ScrollArea::vertical()
                    .id_salt("console_scroll")
                    .auto_shrink([false, false])
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        if logs.is_empty() {
                            ui.label(RichText::new("Sin actividad todavía.").color(COLOR_MUTED));
                        } else {
                            for line in logs {
                                let color = match line.stream {
                                    LogStream::Stdout => Color32::from_rgb(215, 220, 225),
                                    LogStream::Stderr => Color32::from_rgb(255, 165, 115),
                                    LogStream::Info => Color32::from_rgb(125, 200, 255),
                                };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&line.text).monospace().color(color),
                                    )
                                    .wrap(),
                                );
                            }
                        }
                    });
            });
    }

    fn render_list(&mut self, ctx: &egui::Context) {
        let query = self.search.trim().to_lowercase();
        let active_filter = self.filter;
        let atomic_mode = self
            .distro
            .as_ref()
            .is_some_and(|distro| distro.atomic.is_some());
        let visible: Vec<usize> = self
            .apps
            .iter()
            .enumerate()
            .filter(|(_, app)| {
                let matches_type = match active_filter {
                    Filter::All => true,
                    Filter::Native => matches!(app.source, AppSource::Native),
                    Filter::Flatpak => matches!(app.source, AppSource::Flatpak(_)),
                };
                let matches_search = query.is_empty()
                    || app.name.to_lowercase().contains(&query)
                    || app.package.to_lowercase().contains(&query);
                matches_type && matches_search
            })
            .map(|(index, _)| index)
            .collect();

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("Aplicaciones ({})", visible.len())).strong());
                if self.scanning {
                    ui.spinner();
                    ui.label("Escaneando…");
                }
                if !self.selected.is_empty() {
                    ui.label(
                        RichText::new(format!("· {} seleccionada(s)", self.selected.len()))
                            .color(COLOR_ACCENT),
                    );
                }
            });
            ui.separator();

            if visible.is_empty() {
                ui.add_space(24.0);
                ui.vertical_centered(|ui| {
                    if self.scanning {
                        ui.spinner();
                        ui.label("Escaneando lanzadores y resolviendo paquetes…");
                    } else if self.apps.is_empty() {
                        ui.label(
                            "No se encontraron aplicaciones de usuario con lanzador .desktop.",
                        );
                    } else {
                        ui.label("Ninguna aplicación coincide con el filtro o la búsqueda actual.");
                    }
                });
                return;
            }

            let busy = self.operation_running || self.pending_confirmation.is_some();
            let apps = &self.apps;
            let selected = &mut self.selected;
            egui::ScrollArea::vertical()
                .id_salt("apps_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 4.0;
                    for index in visible {
                        let app = &apps[index];
                        let mut checked = selected.contains(&app.id) && !app.pending_removal;
                        ui.horizontal(|ui| {
                            let response = ui.add_enabled(
                                !busy && !app.pending_removal,
                                egui::Checkbox::new(&mut checked, ""),
                            );
                            if response.changed() {
                                if checked {
                                    selected.insert(app.id.clone());
                                } else {
                                    selected.remove(&app.id);
                                }
                            }
                            ui.label(RichText::new(&app.name).strong());
                            ui.label(RichText::new("|").color(COLOR_MUTED));
                            ui.label(RichText::new(&app.package).monospace().color(COLOR_SUBTLE));
                            ui.label(RichText::new("|").color(COLOR_MUTED));

                            let (badge, color, tooltip): (&str, Color32, String) =
                                match app.source {
                                    AppSource::Native => {
                                        let tooltip = if app.pending_removal {
                                            "Este paquete ya está programado para eliminarse en el próximo reinicio.".to_string()
                                        } else if atomic_mode {
                                            if app.atomic_layered {
                                                "Paquete en capas: se quitará con rpm-ostree uninstall y requiere reinicio.".to_string()
                                            } else {
                                                "Paquete de la imagen base: se quitará con rpm-ostree override remove y requiere reinicio.".to_string()
                                            }
                                        } else {
                                            "Paquete nativo de la distribución".to_string()
                                        };
                                        ("[Nativo]", COLOR_NATIVE, tooltip)
                                    }
                                    AppSource::Flatpak(scope) => (
                                        "[Flatpak]",
                                        COLOR_FLATPAK,
                                        scope.display_name().to_string(),
                                    ),
                                };
                            ui.label(RichText::new(badge).small().strong().color(color))
                                .on_hover_text(tooltip);
                            if app.pending_removal {
                                ui.label(
                                    RichText::new("[Pendiente de reinicio]")
                                        .small()
                                        .strong()
                                        .color(COLOR_WARNING),
                                );
                            }

                            if app.launchers > 1 {
                                ui.label(
                                    RichText::new(format!("({} lanzadores)", app.launchers))
                                        .small()
                                        .color(COLOR_MUTED),
                                );
                            }
                        });
                    }
                });
        });
    }

    fn render_confirmation(&mut self, ctx: &egui::Context) {
        let Some(request) = self.pending_confirmation.clone() else {
            return;
        };
        let mut decision: Option<bool> = None;

        egui::Window::new("Confirmar desinstalación")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .min_width(460.0)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                ui.label(
                    RichText::new("Se eliminarán los siguientes paquetes:")
                        .strong(),
                );
                ui.add_space(4.0);

                let manager_name = if request.atomic.is_some() {
                    "rpm-ostree"
                } else {
                    request
                        .package_manager
                        .map(PackageManager::display_name)
                        .unwrap_or("gestor no detectado")
                };
                if !request.native_packages.is_empty() {
                    ui.label(
                        RichText::new(format!(
                            "Paquetes nativos ({manager_name}):"
                        ))
                        .strong(),
                    );
                    for package in &request.native_packages {
                        ui.label(
                            RichText::new(format!("  • {package}")).monospace(),
                        );
                    }
                    ui.add_space(4.0);
                }
                if !request.flatpak_system.is_empty() {
                    ui.label(RichText::new("Flatpak (sistema):").strong());
                    for package in &request.flatpak_system {
                        ui.label(
                            RichText::new(format!("  • {package}")).monospace(),
                        );
                    }
                    ui.add_space(4.0);
                }
                if !request.flatpak_user.is_empty() {
                    ui.label(RichText::new("Flatpak (usuario):").strong());
                    for package in &request.flatpak_user {
                        ui.label(
                            RichText::new(format!("  • {package}")).monospace(),
                        );
                    }
                    ui.add_space(4.0);
                }

                let total = request.native_packages.len()
                    + request.flatpak_system.len()
                    + request.flatpak_user.len();
                ui.label(format!("Total: {total} paquete(s)."));

                if request.atomic == Some(AtomicBackend::RpmOstree)
                    && !request.native_packages.is_empty()
                {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "⚠ Sistema atómico Fedora (rpm-ostree): los paquetes nativos no se eliminarán inmediatamente. Se prepararán cambios para el próximo arranque (imagen base con `rpm-ostree override remove`; capas con `rpm-ostree uninstall`) y deberás reiniciar el equipo.",
                        )
                        .color(COLOR_WARNING),
                    );
                }

                if autoremove_will_run(&request) {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "⚠ También se ejecutará la limpieza de dependencias huérfanas (autoremove).",
                        )
                        .color(COLOR_WARNING),
                    );
                }

                ui.add_space(8.0);
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Cancelar").clicked() {
                        decision = Some(false);
                    }
                    let confirm_button = egui::Button::new(
                        RichText::new("Desinstalar")
                            .strong()
                            .color(Color32::WHITE),
                    )
                    .fill(COLOR_DESTRUCTIVE);
                    if ui.add(confirm_button).clicked() {
                        decision = Some(true);
                    }
                });
            });

        match decision {
            Some(true) => {
                if let Some(request) = self.pending_confirmation.take() {
                    self.start_uninstall(request, ctx);
                }
            }
            Some(false) => {
                self.pending_confirmation = None;
            }
            None => {}
        }
    }
}

impl eframe::App for UninstallerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_scan();
        self.poll_operation(ctx);

        self.render_header(ctx);
        self.render_toolbar(ctx);
        self.render_footer(ctx);
        self.render_console(ctx);
        self.render_list(ctx);
        self.render_confirmation(ctx);

        if self.scanning || self.operation_running {
            ctx.request_repaint_after(Duration::from_millis(60));
        }
    }
}

fn validate_request(request: &UninstallRequest) -> Result<(), UninstallError> {
    uninstaller::validate_package_names(&request.native_packages)?;
    uninstaller::validate_package_names(&request.flatpak_system)?;
    uninstaller::validate_package_names(&request.flatpak_user)?;
    if !request.native_packages.is_empty()
        && request.package_manager.is_none()
        && request.atomic.is_none()
    {
        return Err(UninstallError::MissingPackageManager);
    }
    Ok(())
}

fn autoremove_will_run(request: &UninstallRequest) -> bool {
    if !request.autoremove {
        return false;
    }
    !request.flatpak_system.is_empty()
        || !request.flatpak_user.is_empty()
        || (!request.native_packages.is_empty() && request.atomic.is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valida_request_atomico_sin_gestor_nativo() {
        let request = UninstallRequest {
            atomic: Some(AtomicBackend::RpmOstree),
            native_packages: vec!["gnome-weather".to_string()],
            ..Default::default()
        };
        assert!(validate_request(&request).is_ok());

        let request = UninstallRequest {
            native_packages: vec!["gnome-weather".to_string()],
            ..Default::default()
        };
        assert!(matches!(
            validate_request(&request),
            Err(UninstallError::MissingPackageManager)
        ));
    }

    #[test]
    fn autoremove_no_aplica_a_nativos_de_sistema_atomico() {
        let mut request = UninstallRequest {
            atomic: Some(AtomicBackend::RpmOstree),
            native_packages: vec!["gnome-weather".to_string()],
            autoremove: true,
            ..Default::default()
        };
        assert!(!autoremove_will_run(&request));

        request.flatpak_user = vec!["org.example.App".to_string()];
        assert!(autoremove_will_run(&request));

        let non_atomic = UninstallRequest {
            package_manager: Some(PackageManager::Dnf),
            native_packages: vec!["vim".to_string()],
            autoremove: true,
            ..Default::default()
        };
        assert!(autoremove_will_run(&non_atomic));
    }
}
