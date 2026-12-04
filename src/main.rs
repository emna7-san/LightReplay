#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod app; mod audio; mod capture; mod config; mod encoder; mod fps; mod i18n; mod hud; mod engine; mod mux; mod library; mod overlay; mod player; mod shot; mod ring; mod util; mod verify;

fn main() {
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 3 && args[1] == "--selftest" {
        app::selftest(args[2].parse().unwrap_or(8));
    } else if args.len() >= 3 && args[1] == "--verify" {
        verify::verify(&args[2]);
    } else {
        trim_thread();
        app::run();
    }
}

/// Hand back unused pages to Windows every 20 s while no UI is showing (they fault back in only if needed).
fn trim_thread() {
    std::thread::spawn(|| loop {
        std::thread::sleep(std::time::Duration::from_secs(20));
        if overlay::is_open() || player::is_open() { continue; }
        unsafe { let _ = windows::Win32::System::ProcessStatus::EmptyWorkingSet(windows::Win32::System::Threading::GetCurrentProcess()); }
    });
}
