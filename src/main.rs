#![windows_subsystem = "windows"] // no console window
mod app;
mod files;
mod folder;
mod net;
mod selftest;

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).is_some_and(|a| a.starts_with("--")) { std::process::exit(selftest::run(&args)); }
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Toss")
            .with_inner_size([600.0, 640.0])
            .with_min_inner_size([420.0, 420.0])
            .with_active(std::env::var_os("TOSS_DEMO").is_none())
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native("Toss", options, Box::new(|cc| Ok(Box::new(app::App::new(cc)))))
}
