use crate::config::Config;
use crate::i18n::{tr, trf};
use crate::engine::{self, Engine};
use crate::overlay;
use crate::util::*;
use std::collections::VecDeque;
use std::sync::Mutex;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

static NOTES: Mutex<VecDeque<(bool, String, String)>> = Mutex::new(VecDeque::new());
static MAIN_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
const WM_TRAY: u32 = WM_APP + 1;
const WM_NOTE: u32 = WM_APP + 2;
const ID_SAVE: usize = 1001;
const ID_OPEN: usize = 1002;
const ID_QUIT: usize = 1003;
const ID_OVERLAY: usize = 1004;
const ID_REC: usize = 1005;
const ID_REPLAY: usize = 1006;
const ID_SHOT: usize = 1007;

fn copy_u16<const N: usize>(dst: &mut [u16; N], s: &str) {
    let w: Vec<u16> = s.encode_utf16().take(N - 1).collect();
    dst[..w.len()].copy_from_slice(&w);
    dst[w.len()] = 0;
}

unsafe fn balloon(hwnd: HWND, title: &str, msg: &str) {
    let mut nid = NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, uFlags: NIF_INFO, ..Default::default() };
    copy_u16(&mut nid.szInfoTitle, title);
    copy_u16(&mut nid.szInfo, msg);
    nid.dwInfoFlags = NIIF_INFO | NIIF_NOSOUND;
    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
}

fn notifier(ok: bool, title: String, msg: String) {
    NOTES.lock().unwrap().push_back((ok, title, msg));
    let h = MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed);
    if h != 0 { unsafe { let _ = PostMessageW(Some(HWND(h as *mut _)), WM_NOTE, WPARAM(0), LPARAM(0)); } }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let e = engine::get();
        match msg {
            WM_HOTKEY => {
                note_foreground();
                match wp.0 {
                    1 => e.save_replay(|_| {}),
                    2 => overlay::toggle(),
                    3 => e.toggle_record(),
                    4 => e.toggle_replay(),
                    5 => e.screenshot(),
                    6 => crate::hud::toggle(),
                    _ => {}
                }
                refresh_tray(hwnd);
                LRESULT(0)
            }
            WM_NOTE => {
                loop {
                    let n = NOTES.lock().unwrap().pop_front();
                    let Some((ok, t, m)) = n else { break };
                    let (sound, notif, allowed) = { let c = e.cfg.lock().unwrap();
                        let al = !ok || if t.contains("リプレイを保存") { c.n_rep_saved } else if t.contains("録画を保存") { c.n_rec_saved }
                            else if t.contains("スクリーンショットを保存") { c.n_shot_saved } else if t.contains("録画を開始しました") { c.n_rec_start }
                            else if m.starts_with("リプレイ O") { c.n_rep_toggle } else { true };
                        (c.sound, c.notify, al) };
                    if !allowed { continue; }
                    if sound && !(t.contains("リプレイを保存") || t.contains("録画を保存")) { beep(ok, &t); }
                    if notif && !overlay::is_open() { balloon(hwnd, tr(&t), tr(&m)); }
                }
                refresh_tray(hwnd);
                LRESULT(0)
            }
            WM_TIMER => {
                if wp.0 == 77 { game_tick(); }
                LRESULT(0)
            }
            WM_TRAY => {
                let ev = (lp.0 & 0xFFFF) as u32;
                if ev == WM_LBUTTONUP { overlay::toggle(); }
                if ev == WM_RBUTTONUP {
                    let menu = CreatePopupMenu().unwrap();
                    let mi = |s: &str| wide(tr(s));
                    let _ = AppendMenuW(menu, MF_STRING, ID_OVERLAY, PCWSTR(mi("オーバーレイを開く").as_ptr()));
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                    let _ = AppendMenuW(menu, MF_STRING, ID_SAVE, PCWSTR(mi("リプレイを保存").as_ptr()));
                    let _ = AppendMenuW(menu, MF_STRING, ID_REC, PCWSTR(mi(if e.is_recording() { "録画を停止" } else { "録画を開始" }).as_ptr()));
                    let rp_on = e.cfg.lock().unwrap().replay_on;
                    let _ = AppendMenuW(menu, MF_STRING, ID_REPLAY, PCWSTR(mi(if rp_on { "リプレイをOFFにする" } else { "リプレイをONにする" }).as_ptr()));
                    let _ = AppendMenuW(menu, MF_STRING, ID_SHOT, PCWSTR(mi("スクリーンショット").as_ptr()));
                    let _ = AppendMenuW(menu, MF_STRING, ID_OPEN, PCWSTR(mi("保存フォルダを開く").as_ptr()));
                    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
                    let _ = AppendMenuW(menu, MF_STRING, ID_QUIT, PCWSTR(mi("終了").as_ptr()));
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    let _ = SetForegroundWindow(hwnd);
                    let _ = TrackPopupMenu(menu, TPM_RIGHTBUTTON, pt.x, pt.y, Some(0), hwnd, None);
                    let _ = DestroyMenu(menu);
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                match wp.0 & 0xFFFF {
                    ID_OVERLAY => overlay::toggle(),
                    ID_SAVE => e.save_replay(|_| {}),
                    ID_REC => e.toggle_record(),
                    ID_REPLAY => e.toggle_replay(),
                    ID_SHOT => e.screenshot(),
                    ID_OPEN => {
                        let d = e.cfg.lock().unwrap().output_dir();
                        let _ = std::fs::create_dir_all(&d);
                        let p = wide(&d.to_string_lossy());
                        ShellExecuteW(None, w!("open"), PCWSTR(p.as_ptr()), None, None, SW_SHOWNORMAL);
                    }
                    ID_QUIT => { let _ = DestroyWindow(hwnd); }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                let nid = NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, ..Default::default() };
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
                overlay::close();
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

pub fn suspend_hotkeys() {
    let h = MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed);
    if h != 0 { unsafe { for id in 1..=5 { let _ = UnregisterHotKey(Some(HWND(h as *mut _)), id); } } }
}
pub fn quit() {
    let h = MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed);
    if h != 0 { unsafe { let _ = PostMessageW(Some(HWND(h as *mut _)), WM_COMMAND, WPARAM(ID_QUIT), LPARAM(0)); } }
}
/// Ask the main window to refresh the tray icon (safe from any thread).
pub fn poke() {
    let h = MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed);
    if h != 0 { unsafe { let _ = PostMessageW(Some(HWND(h as *mut _)), WM_NOTE, WPARAM(0), LPARAM(0)); } }
}

static ICONS: Mutex<[isize; 3]> = Mutex::new([0; 3]);
unsafe fn make_icon(c: COLORREF) -> HICON {
    use windows::Win32::Graphics::Gdi::*;
    let sdc = GetDC(None);
    let dc = CreateCompatibleDC(Some(sdc));
    let bmp = CreateCompatibleBitmap(sdc, 32, 32);
    let old = SelectObject(dc, bmp.into());
    let bg = CreateSolidBrush(COLORREF(0x00101010));
    FillRect(dc, &RECT { left: 0, top: 0, right: 32, bottom: 32 }, bg);
    let _ = DeleteObject(bg.into());
    let br = CreateSolidBrush(c);
    let ob = SelectObject(dc, br.into());
    let pen = CreatePen(PS_SOLID, 2, COLORREF(0x00F0F0F0));
    let op = SelectObject(dc, pen.into());
    let _ = Ellipse(dc, 3, 3, 29, 29);
    SelectObject(dc, ob); SelectObject(dc, op);
    let _ = DeleteObject(br.into()); let _ = DeleteObject(pen.into());
    SelectObject(dc, old);
    let mask = CreateBitmap(32, 32, 1, 1, None);
    let ii = ICONINFO { fIcon: TRUE, xHotspot: 0, yHotspot: 0, hbmMask: mask, hbmColor: bmp };
    let ic = CreateIconIndirect(&ii).unwrap_or_default();
    let _ = DeleteObject(mask.into()); let _ = DeleteObject(bmp.into()); let _ = DeleteDC(dc); ReleaseDC(None, sdc);
    ic
}

/// Grey = idle, green = replay buffer running, red = recording.
unsafe fn refresh_tray(hwnd: HWND) {
    let e = engine::get();
    let cfg = e.cfg.lock().unwrap().clone();
    let (rec, on) = (e.is_recording(), cfg.replay_on);
    let k = if rec { 2 } else if on { 1 } else { 0 };
    let ic = {
        let mut g = ICONS.lock().unwrap();
        if g[k] == 0 { g[k] = make_icon([COLORREF(0x00909090), COLORREF(0x008CD63D), COLORREF(0x005050EB)][k]).0 as isize; }
        HICON(g[k] as *mut _)
    };
    let mut nid = NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, uFlags: NIF_ICON | NIF_TIP, hIcon: ic, ..Default::default() };
    copy_u16(&mut nid.szTip, &trf("LightReplay [{}] {}: オーバーレイ / {}: 保存", &[tr(if rec { "録画中" } else if on { "リプレイON" } else { "リプレイOFF" }), &cfg.hk_overlay.text, &cfg.hk_save.text]));
    let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
}

/// Distinct tones (on a throwaway thread so the UI never blocks).
fn beep(ok: bool, title: &str) {
    if true { return; } // no UI/notification sounds at all
    let tones: Vec<(u32, u32)> = if !ok { vec![(300, 160)] }
        else if title.contains("スクリーン") { vec![(1500, 40), (1900, 50)] }
        else if title.contains("録画") || title.contains("リプレイ ") { vec![(900, 60), (1200, 80)] }
        else { vec![(1000, 70), (1400, 70)] };
    std::thread::spawn(move || unsafe { for (f, d) in tones { let _ = windows::Win32::System::Diagnostics::Debug::Beep(f, d); } });
}

static GAME_AUTO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static GAME_IDLE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Optional: run the replay only while a fullscreen game is in front (2 s poll; no timer at all when disabled).
fn game_tick() {
    use std::sync::atomic::Ordering::Relaxed;
    let e = engine::get();
    let Some((name, full)) = foreground() else { return };
    let is_game = full && !is_non_game(&name);
    let on = e.cfg.lock().unwrap().replay_on;
    if is_game { GAME_IDLE.store(0, Relaxed); if !on { GAME_AUTO.store(true, Relaxed); e.set_replay(true); } }
    else if on && GAME_AUTO.load(Relaxed) && !e.is_recording() {
        if GAME_IDLE.fetch_add(1, Relaxed) >= 5 { GAME_AUTO.store(false, Relaxed); e.set_replay(false); }
    }
}

/// (Re)register the global hotkeys from the current config and (de)activate the game-detect timer. Returns the hotkeys that failed.
pub fn reregister() -> Vec<String> {
    let h = MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed);
    if h == 0 { return vec![]; }
    let hwnd = HWND(h as *mut _);
    let cfg = engine::get().cfg.lock().unwrap().clone();
    let mut failed = vec![];
    unsafe {
        for (id, hk) in [(1, &cfg.hk_save), (2, &cfg.hk_overlay), (3, &cfg.hk_record), (4, &cfg.hk_replay), (5, &cfg.hk_shot), (6, &cfg.hk_stats)] {
            let _ = UnregisterHotKey(Some(hwnd), id);
            if hk.vk != 0 { if let Err(e) = RegisterHotKey(Some(hwnd), id, HOT_KEY_MODIFIERS(hk.mods), hk.vk) { log(&format!("hotkey {} failed: {e}", hk.text)); failed.push(hk.text.clone()); } }
        }
        if cfg.game_detect { SetTimer(Some(hwnd), 77, 2000, None); } else { let _ = KillTimer(Some(hwnd), 77); GAME_AUTO.store(false, std::sync::atomic::Ordering::Relaxed); }
    }
    failed
}

pub fn run() {
    unsafe {
        let _mutex = CreateMutexW(None, true, w!("Local\\LightReplaySingleton")).ok();
        if windows::Win32::Foundation::GetLastError() == ERROR_ALREADY_EXISTS { return; }
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let cfg = Config::load();
        crate::i18n::set(&cfg.lang);
        log(&format!("start: save={} overlay={} rec={} replay={}", cfg.hk_save.text, cfg.hk_overlay.text, cfg.hk_record.text, cfg.hk_replay.text));
        let _ = engine::NOTIFIER.set(notifier);
        let eng = engine::init(cfg.clone());

        let hi = GetModuleHandleW(None).unwrap();
        let cls = w!("LightReplayWnd");
        let wc = WNDCLASSEXW { cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(wndproc), hInstance: hi.into(), lpszClassName: cls, ..Default::default() };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(WS_EX_TOOLWINDOW, cls, w!("LightReplay"), WS_POPUP, 0, 0, 0, 0, None, None, Some(hi.into()), None).unwrap();
        MAIN_HWND.store(hwnd.0 as isize, std::sync::atomic::Ordering::Relaxed);

        let mut nid = NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP, uCallbackMessage: WM_TRAY, hIcon: LoadIconW(None, IDI_APPLICATION).unwrap(), ..Default::default() };
        copy_u16(&mut nid.szTip, &trf("LightReplay - {}: オーバーレイ / {}: リプレイ保存", &[&cfg.hk_overlay.text, &cfg.hk_save.text]));
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);

        refresh_tray(hwnd);
        let failed = reregister();
        if !failed.is_empty() { balloon(hwnd, "LightReplay", &trf("登録できないホットキー: {} (他アプリが使用中)。オーバーレイのショートカット設定で変更してください", &[&failed.join(", ")])); }
        eng.reconcile();
        if !cfg.bg_start { overlay::toggle(); }

        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).as_bool() { let _ = TranslateMessage(&m); DispatchMessageW(&m); }
        eng.shutdown();
    }
}

/// Headless self-test: replay running; manual recording from t=2s; at the end save the replay and stop the recording.
pub fn selftest(secs: u64) {
    crate::config::NO_PERSIST.store(true, std::sync::atomic::Ordering::Relaxed);
    unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); }
    let mut cfg = Config::load();
    cfg.duration_secs = cfg.duration_secs.min(secs as u32 - 1).max(3);
    cfg.replay_on = true;
    let e = engine::init(cfg);
    e.reconcile();
    std::thread::sleep(std::time::Duration::from_secs(2));
    log(&format!("start_recording -> {:?}", e.start_recording()));
    std::thread::sleep(std::time::Duration::from_secs(secs - 2));
    let s = e.status();
    log(&format!("status: running={} rec={} rec_secs={:.1} ring={:.1}s {:.1}MB enc={}", s.running, s.recording, s.rec_secs, s.ring_secs, s.ring_bytes as f64 / 1e6, s.encoder));
    let (tx, rx) = std::sync::mpsc::channel();
    e.save_replay(move |r| { let _ = tx.send(r); });
    log(&format!("selftest replay: {:?}", rx.recv().unwrap()));
    e.stop_recording();
    std::thread::sleep(std::time::Duration::from_secs(2));
    log(&format!("screenshot: {:?}", crate::shot::capture(&e.cfg.lock().unwrap().clone())));
    // replay OFF while idle: pipeline must stop
    e.set_replay(false);
    let s = e.status();
    log(&format!("after replay OFF: running={} recording={}", s.running, s.recording));
    e.shutdown();
}
