mod app;
mod capture;
mod clipboard;
mod clipboard_windows;
mod codec;
mod display;
mod explorer;
pub mod i18n;
mod input;
mod net;
mod ordered_input;
mod protocol;
mod session;
mod ui;

#[cfg(test)]
mod input_order_tests;
#[cfg(test)]
mod tests;

fn app_icon() -> egui::IconData {
    let image = image::load_from_memory(include_bytes!("../assets/eclipse.ico"))
        .expect("Invalid embedded Eclipse icon")
        .into_rgba8();
    egui::IconData {
        width: image.width(),
        height: image.height(),
        rgba: image.into_raw(),
    }
}

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter("m2_remote_control=info")
        .init();
    let bridge = ui::paste_intent::PasteBridge::default();
    #[cfg(windows)]
    let hook = ui::paste_intent::Hook::install(bridge.clone());
    #[cfg(windows)]
    if hook.is_err() {
        tracing::warn!("Native clipboard paste intent hook unavailable");
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_icon(app_icon())
            .with_inner_size([600.0, 450.0])
            .with_min_inner_size([400.0, 300.0]),
        ..Default::default()
    };
    eframe::run_native(
        "M2 Remote Control",
        options,
        Box::new(move |_| Ok(Box::new(app::App::with_bridge(bridge)))),
    )
}
