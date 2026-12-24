mod app;
mod distro_detect;
mod scanner;
mod uninstaller;

use app::UninstallerApp;
use eframe::egui;

fn main() -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1040.0, 720.0])
            .with_min_inner_size([760.0, 520.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Desinstalador de Aplicaciones",
        options,
        Box::new(|cc| Ok(Box::new(UninstallerApp::new(cc)))),
    )
    .map_err(|error| anyhow::anyhow!("No se pudo iniciar la interfaz gráfica: {error}"))?;

    Ok(())
}
