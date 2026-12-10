// Prevents an extra console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == syntrix_lib::scheduler::RUN_FLAG) {
        let Some(id) = args.get(i + 1) else {
            eprintln!("usage: syntrix {} <profile-id>", syntrix_lib::scheduler::RUN_FLAG);
            std::process::exit(64);
        };
        std::process::exit(syntrix_lib::run_headless(id));
    }
    syntrix_lib::run();
}
