mod app;
mod clipboard;
mod capture;
mod codec;
mod display;
pub mod i18n;
mod input;
mod net;
mod protocol;
mod session;
mod ui;

#[cfg(test)]
mod tests;

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("m2_remote_control=info")
        .init();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([600.0, 450.0])
            .with_min_inner_size([400.0, 300.0]),
        ..Default::default()
    };
    eframe::run_native(
        "M2 Remote Control",
        options,
        Box::new(|_| Ok(Box::new(app::App::new()))),
    )
}
