#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![cfg_attr(not(windows), allow(dead_code))]

mod hotkey;
mod logging;
mod router;
mod runtime;
mod settings;
mod translate;
mod update;

#[cfg(windows)]
mod platform;
#[cfg(windows)]
mod ui;

#[cfg(windows)]
fn main() {
    logging::init();
    let args: Vec<String> = std::env::args().collect();
    if let [_, flag, source] = args.as_slice()
        && flag == "--install"
    {
        std::process::exit(update::install_here(std::path::Path::new(source)));
    }
    if let [_, flag] = args.as_slice()
        && matches!(flag.as_str(), "--enable-autostart" | "--disable-autostart")
    {
        if let Err(error) = platform::autostart::set_enabled(flag == "--enable-autostart") {
            log::error!("autostart: {error:#}");
            std::process::exit(1);
        }
        return;
    }
    // Generous wait: a freshly updated instance starts before the old one has exited.
    let Some(_instance) = platform::instance::acquire(std::time::Duration::from_secs(10)) else {
        return;
    };
    if let Err(error) = platform::autostart::migrate() {
        log::warn!("autostart migration failed: {error:#}");
    }
    update::clean_up();
    ui::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("MiniTranslation runs on Windows only.");
}
