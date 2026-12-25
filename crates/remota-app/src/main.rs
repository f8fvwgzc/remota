//! Remota: control this Mac from a browser on another computer.

mod app;
mod command_line;
mod desktop;
mod host;
mod logging;
mod login_item;
mod network;
mod signals;
mod status_icon;
mod viewer;
mod wake;

use remota_host::cli;

fn main() {
    logging::install();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "--daemon") {
        remota_macos::input::run_daemon(remota_macos::system::power::wake_display);
    }
    let status = if cli::should_handle(&args) {
        command_line::run(&args)
    } else {
        let running = args
            .is_empty()
            .then(|| cli::activate_existing(&command_line::MacPlatform));
        running
            .flatten()
            .unwrap_or_else(|| app::run(args.iter().any(|arg| arg == "--headless")))
    };
    std::process::exit(status);
}
