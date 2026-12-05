use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

/// COM objects we know are used from a single thread at a time (or are free-threaded).
pub struct Sendable<T>(pub T);
unsafe impl<T> Send for Sendable<T> {}
unsafe impl<T> Sync for Sendable<T> {}

pub fn qpc_100ns() -> i64 {
    static FREQ: OnceLock<i64> = OnceLock::new();
    let f = *FREQ.get_or_init(|| {
        let mut f = 0i64;
        unsafe { let _ = QueryPerformanceFrequency(&mut f); }
        f.max(1)
    });
    let mut c = 0i64;
    unsafe { let _ = QueryPerformanceCounter(&mut c); }
    (c as i128 * 10_000_000 / f as i128) as i64
}

pub fn qpc_ticks_to_100ns(t: i64) -> i64 {
    let mut f = 0i64;
    unsafe { let _ = QueryPerformanceFrequency(&mut f); }
    (t as i128 * 10_000_000 / f.max(1) as i128) as i64
}

pub fn config_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    let d = base.join("LightReplay");
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn log(msg: &str) {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    let p = PATH.get_or_init(|| config_dir().join("log.txt"));
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
        let _ = writeln!(f, "[{:>10.3}] {}", qpc_100ns() as f64 / 1e7, msg);
    }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub static NEW_FPS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub static CAP_RUN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false); // capture thread is running
pub static CAP_FPS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub static CAP_DROPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_alphanumeric() || c == '-' { c } else { '_' }).collect::<String>().chars().take(32).collect()
}

/// (exe name without extension, covers its whole monitor) of the foreground window, if it is not LightReplay itself.
pub fn foreground() -> Option<(String, bool)> {
    use windows::Win32::Foundation::{CloseHandle, RECT};
    use windows::Win32::Graphics::Gdi::*;
    use windows::Win32::System::Threading::*;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::PWSTR;
    unsafe {
        let h = GetForegroundWindow();
        if h.0.is_null() { return None; }
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        if pid == 0 || pid == GetCurrentProcessId() { return None; }
        let ph = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 520];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(ph, PROCESS_NAME_FORMAT(0), PWSTR(buf.as_mut_ptr()), &mut n).is_ok();
        let _ = CloseHandle(ph);
        if !ok { return None; }
        let path = String::from_utf16_lossy(&buf[..n as usize]);
        let stem = std::path::Path::new(&path).file_stem()?.to_string_lossy().into_owned();
        let mut r = RECT::default();
        let _ = GetWindowRect(h, &mut r);
        let mon = MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let m = mi.rcMonitor;
        Some((stem, r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom))
    }
}

/// Apps that go fullscreen but are not games.
pub fn is_non_game(exe: &str) -> bool {
    const IGNORE: [&str; 20] = ["explorer", "chrome", "msedge", "firefox", "brave", "opera", "vivaldi", "vlc", "mpv", "applicationframehost",
        "searchhost", "shellexperiencehost", "startmenuexperiencehost", "lockapp", "taskmgr", "photos", "microsoft.photos", "wmplayer", "mpc-hc64", "lightreplay"];
    let l = exe.to_ascii_lowercase();
    IGNORE.contains(&l.as_str())
}

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
pub fn autostart_get() -> bool {
    use windows::Win32::System::Registry::*;
    use windows::core::PCWSTR;
    unsafe {
        let mut k = HKEY::default();
        let key = wide(RUN_KEY);
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()), None, KEY_READ, &mut k).is_err() { return false; }
        let name = wide("LightReplay");
        let r = RegQueryValueExW(k, PCWSTR(name.as_ptr()), None, None, None, None).is_ok();
        let _ = RegCloseKey(k);
        r
    }
}
pub fn autostart_set(on: bool) {
    use windows::Win32::System::Registry::*;
    use windows::core::PCWSTR;
    unsafe {
        let mut k = HKEY::default();
        let key = wide(RUN_KEY);
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()), None, KEY_WRITE, &mut k).is_err() { return; }
        let name = wide("LightReplay");
        if on {
            let exe = std::env::current_exe().map(|p| format!("\"{}\"", p.display())).unwrap_or_default();
            let v: Vec<u8> = wide(&exe).iter().flat_map(|c| c.to_le_bytes()).collect();
            let _ = RegSetValueExW(k, PCWSTR(name.as_ptr()), None, REG_SZ, Some(&v));
        } else {
            let _ = RegDeleteValueW(k, PCWSTR(name.as_ptr()));
        }
        let _ = RegCloseKey(k);
    }
}

static LAST_FG: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
/// Remember the app in front (call right when a hotkey fires, before our own overlay takes focus).
pub fn note_foreground() { if let Some((n, _)) = foreground() { *LAST_FG.lock().unwrap() = sanitize(&n); } }
pub fn game_tag(enabled: bool) -> String {
    if !enabled { return String::new(); }
    let g = LAST_FG.lock().unwrap().clone();
    if g.is_empty() { g } else { format!("{g}_") }
}
