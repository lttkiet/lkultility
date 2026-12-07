mod app;
mod calibrator;
mod debug_log;
mod fiducial;
mod icc;
mod monitor;
mod server;

use app::ColorMatcherApp;
use eframe::egui;

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt().init();

    let server = server::start_server(8443).expect("Failed to start HTTPS server");
    tracing::info!("Open {} on your phone", server.url);

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([960.0, 620.0])
            .with_min_inner_size([760.0, 480.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Color Matcher",
        options,
        Box::new(move |cc| Ok(Box::new(ColorMatcherApp::new(cc, server)))),
    )
}
