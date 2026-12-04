//! In-game overlay (Alt+X). A topmost layered window that exists only while open:
//! zero cost when closed. It is excluded from screen capture, so it never shows up in recordings.
use crate::audio;
use crate::i18n::{tr, trf};
use crate::config::{hk_text, is_fkey, vk_name, Codec, Config, Hk};
use crate::engine::{self, Status};
use crate::library::{self, Item};
use crate::player;
use crate::util::{autostart_get, autostart_set, config_dir, wide};
use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::Instant;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, ReleaseCapture, SetCapture, VK_BACK, VK_CONTROL, VK_DELETE, VK_ESCAPE, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;

static OV_HWND: AtomicIsize = AtomicIsize::new(0);
static DIM_HWND: AtomicIsize = AtomicIsize::new(0);

extern "system" fn dim_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe { if msg == WM_LBUTTONDOWN { close(); return LRESULT(0); } DefWindowProcW(hwnd, msg, wp, lp) }
}

#[derive(Clone, Copy, PartialEq)]
enum Setting { Bitrate, Fps, Codec, Quality, Duration, Storage, SysAudio, Mic, Monitor, Desktop }
#[derive(Clone, Copy, PartialEq)]
enum Sl { SysVol, MicVol, MicBoost }
#[derive(Clone, Copy, PartialEq)]
enum View { Home, Library, Settings, Shortcuts, Notify, Audio, Behavior, Video, Files }
#[derive(Clone, Copy, PartialEq)]
enum Opt { BgStart, Lang(i32), Autostart, Notify, Sound, GameDetect, PostRoll(i32), ShotClip, MaxGb(i32), NameGame, MaxGbToggle, NRepSaved, NRecSaved, NShotSaved, NRepToggle, NRecStart }
#[derive(Clone, Copy, PartialEq)]
enum Filter { All, Video, Photo }
#[derive(Clone, Copy, PartialEq)]
enum Act { Close, Save, Rec, Replay, Shot, Stats, Step(Setting, i32), Apply, Folder, Tab(View), Filter(Filter), Select(usize), Play, Reveal, Delete, Vol, Dur, Preset(usize), GalNav(i32), OpenItem(usize), PlayItem(usize), ChooseDir, ResetDir, SaveLen(u32), CopyFile, Hotkey(usize), Opt(Opt), Slide(Sl), MicMenu, MicPick(usize), ResetHotkeys, PresetStep(i32), OpenTemp, Quit, Log, None }

struct St {
    pending: Config, hover: Option<usize>, hits: Vec<(RECT, Act)>,
    view: View, filter: Filter, items: Vec<Item>, selected: Option<PathBuf>, scroll: usize,
    confirm: Option<PathBuf>, last_scan: Instant, drag_vol: bool, vol_rect: RECT, visible_rows: usize,
    capture: Option<usize>, msg: (String, bool), autostart: bool, usage: (u64, u64),
    back: View, gal: usize, vscroll: i32, max_v: i32, drag_dur: bool, dur_rect: RECT, ax: i32, ay: i32, aw: i32, frame: u32,
    slide: Option<(Sl, RECT)>, mics: Vec<(String, String)>, mic_open: bool, closing: bool,
}
thread_local! { static ST: RefCell<Option<St>> = const { RefCell::new(None) }; }

const BG: COLORREF = rgb(30, 30, 30);
const HEADER: COLORREF = rgb(44, 44, 44);
const CARD: COLORREF = rgb(40, 40, 40);
const CARD2: COLORREF = rgb(54, 54, 54);
const HOVER: COLORREF = rgb(52, 52, 52);
const LINE: COLORREF = rgb(66, 66, 66);
const TXT: COLORREF = rgb(245, 245, 245);
const DIM: COLORREF = rgb(172, 172, 172);
const ACCENT: COLORREF = rgb(118, 185, 0);
const ONACC: COLORREF = rgb(10, 20, 0);
const SELBG: COLORREF = rgb(40, 52, 20);
const RED: COLORREF = rgb(232, 72, 72);
const AMBER: COLORREF = rgb(232, 184, 92);
const fn rgb(r: u8, g: u8, b: u8) -> COLORREF { COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16) }

pub fn is_open() -> bool { OV_HWND.load(Ordering::Relaxed) != 0 }
pub fn toggle() { if is_open() { close(); } else { open(); } }

pub fn close() {
    let h = OV_HWND.load(Ordering::Relaxed);
    if h == 0 { return; }
    if ST.with(|s| s.borrow().as_ref().map_or(true, |st| st.closing)) { return; }
    end_capture();
    let pend = ST.with(|s| s.borrow().as_ref().map(|s| s.pending.clone()));
    if let Some(p) = pend { let e = engine::get(); if e.cfg.lock().unwrap().pipeline_key() != p.pipeline_key() { let _ = e.apply(p); } }
    // slide/fade out like the opening animation; the click catcher goes away at once so clicks pass through
    ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.closing = true; st.frame = 10; });
    let d = DIM_HWND.swap(0, Ordering::Relaxed);
    unsafe {
        if d != 0 { let _ = DestroyWindow(HWND(d as *mut _)); }
        SetTimer(Some(HWND(h as *mut _)), 2, 15, None);
    }
    crate::app::poke();
}

const HK_LABELS: [&str; 6] = ["リプレイを保存", "オーバーレイを開く / 閉じる", "録画 開始 / 停止", "インスタント リプレイのオン / オフ", "スクリーンショットを保存する", "統計情報オーバーレイのオン / オフ"];
fn hk_ref(c: &Config, i: usize) -> &Hk { [&c.hk_save, &c.hk_overlay, &c.hk_record, &c.hk_replay, &c.hk_shot, &c.hk_stats][i] }
fn hk_mut(c: &mut Config, i: usize) -> &mut Hk { match i { 0 => &mut c.hk_save, 1 => &mut c.hk_overlay, 2 => &mut c.hk_record, 3 => &mut c.hk_replay, 4 => &mut c.hk_shot, _ => &mut c.hk_stats } }

/// Apply a non-encoder setting immediately to both the live config and the overlay's pending copy.
fn both(f: impl Fn(&mut Config)) {
    { let mut c = engine::get().cfg.lock().unwrap(); f(&mut c); c.save(); }
    ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { f(&mut st.pending); });
}
fn set_msg(m: &str, ok: bool) { ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.msg = (m.to_string(), ok); }); }

/// Leave hotkey-capture mode and put the global hotkeys back.
fn end_capture() {
    let was = ST.with(|s| s.borrow_mut().as_mut().map_or(false, |st| st.capture.take().is_some()));
    if was { let _ = crate::app::reregister(); }
}

fn handle_capture_key(vk: u32) {
    let Some(idx) = ST.with(|s| s.borrow().as_ref().and_then(|st| st.capture)) else { return };
    if matches!(vk, 0x10 | 0x11 | 0x12 | 0x5B | 0x5C | 0xA0..=0xA5) { return; } // just a modifier so far
    if vk == VK_ESCAPE.0 as u32 { end_capture(); set_msg(tr("キャンセルしました"), true); return; }
    let down = |k: u16| unsafe { GetKeyState(k as i32) < 0 };
    let (alt, ctrl, shift, win) = (down(VK_MENU.0), down(VK_CONTROL.0), down(VK_SHIFT.0), down(VK_LWIN.0) || down(VK_RWIN.0));
    let any_mod = alt || ctrl || shift || win;
    if (vk == VK_DELETE.0 as u32 || vk == VK_BACK.0 as u32) && !any_mod {
        if idx == 1 { set_msg(tr("オーバーレイのホットキーは解除できません"), false); return; }
        both(|c| *hk_mut(c, idx) = Hk::default());
        ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.capture = None; });
        let _ = crate::app::reregister();
        set_msg(tr("ホットキーを解除しました"), true);
        return;
    }
    if !any_mod && !is_fkey(vk) { set_msg(tr("Alt / Ctrl / Shift と組み合わせてください (F1〜F24 は単独OK)"), false); return; }
    if vk_name(vk).is_none() { set_msg(tr("このキーは使えません"), false); return; }
    let text = hk_text(alt, ctrl, shift, win, vk);
    let cur = engine::get().cfg.lock().unwrap().clone();
    if let Some(j) = (0..6).find(|&j| j != idx && hk_ref(&cur, j).text.eq_ignore_ascii_case(&text)) {
        set_msg(&trf("{} は「{}」で使用中です", &[&text, tr(HK_LABELS[j])]), false);
        return;
    }
    both(|c| *hk_mut(c, idx) = Hk::parse(&text));
    ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.capture = None; });
    let failed = crate::app::reregister();
    if failed.iter().any(|f| f.eq_ignore_ascii_case(&text)) { set_msg(&trf("{} は他のアプリが使用中で登録できません", &[&text]), false); }
    else { set_msg(&trf("{} に変更しました", &[&text]), true); }
}

fn open() {
    unsafe {
        let hi = GetModuleHandleW(None).unwrap();
        let cls = w!("LightReplayOverlay");
        let wc = WNDCLASSEXW { cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(proc), hInstance: hi.into(), lpszClassName: cls,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(), ..Default::default() };
        RegisterClassExW(&wc);
        let sc = GetDpiForSystem() as f32 / 96.0;
        let w = (512.0 * sc) as i32;
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(mon, &mut mi);
        // whole monitor (not the work area): in full-screen the taskbar is hidden, so the work area would leave a gap there
        let h = mi.rcMonitor.bottom - mi.rcMonitor.top;
        let x = mi.rcMonitor.left;
        let y = mi.rcMonitor.top;
        let dcls = w!("LightReplayDim");
        let dwc = WNDCLASSEXW { cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(dim_proc), hInstance: hi.into(), lpszClassName: dcls,
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0), ..Default::default() };
        RegisterClassExW(&dwc);
        let mr = mi.rcMonitor;
        if let Ok(dh) = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE, dcls, w!("LightReplay Click Catcher"), WS_POPUP, mr.left, mr.top, mr.right - mr.left, mr.bottom - mr.top, None, None, Some(hi.into()), None) {
            let _ = SetLayeredWindowAttributes(dh, COLORREF(0), 1, LWA_ALPHA);
            if std::env::var_os("LR_NO_EXCLUDE").is_none() { let _ = SetWindowDisplayAffinity(dh, WDA_EXCLUDEFROMCAPTURE); }
            let _ = ShowWindow(dh, SW_SHOWNOACTIVATE);
            DIM_HWND.store(dh.0 as isize, Ordering::Relaxed);
        }
        let pending = engine::get().cfg.lock().unwrap().clone();
        let view = if std::env::var("LR_VIEW").map_or(false, |v| v == "library") { View::Library } else { View::Home };
        ST.with(|s| *s.borrow_mut() = Some(St { pending, hover: None, hits: vec![], view, filter: Filter::All, items: vec![], selected: None, scroll: 0,
            confirm: None, last_scan: Instant::now() - std::time::Duration::from_secs(10), drag_vol: false, vol_rect: RECT::default(), visible_rows: 8,
            capture: None, msg: (String::new(), true), autostart: autostart_get(), usage: (0, 0),
            back: View::Home, gal: 0, vscroll: 0, max_v: 0, drag_dur: false, dur_rect: RECT::default(), ax: x, ay: y, aw: w, frame: 0, slide: None, mics: vec![], mic_open: false, closing: false }));
        let hwnd = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED, cls, w!("LightReplay Overlay"), WS_POPUP, x - w / 4, y, w, h, None, None, Some(hi.into()), None).unwrap();
        OV_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
        rescan(); // gallery strip on the home view
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA);
        if std::env::var_os("LR_NO_EXCLUDE").is_none() { let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE); }
        let round = 1i32; // flush against the screen edge: no rounding
        let _ = DwmSetWindowAttribute(hwnd, windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(33), &round as *const _ as *const _, 4);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        SetTimer(Some(hwnd), 1, 400, None);
        SetTimer(Some(hwnd), 2, 15, None); // short slide-in / fade-in, then the timer is removed
    }
}

fn hit_at(x: i32, y: i32) -> Option<(RECT, Act)> {
    ST.with(|s| s.borrow().as_ref().and_then(|st| st.hits.iter().rev().find(|(r, a)| *a != Act::None && x >= r.left && x < r.right && y >= r.top && y < r.bottom).copied()))
}

fn set_duration_from_x(x: i32) {
    let r = ST.with(|s| s.borrow().as_ref().map(|st| st.dur_rect).unwrap_or_default());
    let f = ((x - r.left) as f64 / (r.right - r.left).max(1) as f64).clamp(0.0, 1.0);
    let v = DURS[(f * (DURS.len() - 1) as f64).round() as usize];
    ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.pending.duration_secs = v; });
}

fn apply_slide(k: Sl, r: RECT, x: i32) {
    let pad = unsafe { (8.0 * GetDpiForSystem() as f32 / 96.0) as i32 };
    let (l, rr) = (r.left + pad, r.right - pad);
    let v = (((x - l) as f64 / (rr - l).max(1) as f64).clamp(0.0, 1.0) * 100.0).round() as u32;
    let f = |c: &mut Config| match k { Sl::SysVol => c.sys_vol = v, Sl::MicVol => c.mic_vol = v, Sl::MicBoost => c.mic_boost = v };
    f(&mut *engine::get().cfg.lock().unwrap());
    ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { f(&mut st.pending); });
}

fn set_volume_from_x(x: i32) {
    let r = ST.with(|s| s.borrow().as_ref().map(|st| st.vol_rect).unwrap_or_default());
    let v = (((x - r.left) as f64 / (r.right - r.left).max(1) as f64).clamp(0.0, 1.0) * 100.0).round() as u32;
    ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.pending.player_volume = v; });
    engine::get().cfg.lock().unwrap().player_volume = v;
    player::set_volume(v);
}

extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let (x, y) = ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32);
        match msg {
            WM_PAINT => { paint(hwnd); LRESULT(0) }
            WM_ERASEBKGND => LRESULT(1),
            WM_TIMER => {
                if wp.0 == 2 {
                    let (n, ax, ay, aw, closing) = ST.with(|s| s.borrow_mut().as_mut().map_or((99, 0, 0, 0, false), |st| { if st.closing { st.frame = st.frame.saturating_sub(1); } else { st.frame += 1; } (st.frame, st.ax, st.ay, st.aw, st.closing) }));
                    let t = (n as f32 / 10.0).min(1.0);
                    let e = 1.0 - (1.0 - t).powi(3);
                    let _ = SetWindowPos(hwnd, None, ax - ((1.0 - e) * aw as f32 / 4.0) as i32, ay, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
                    let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), (250.0 * e) as u8, LWA_ALPHA);
                    let d = DIM_HWND.load(Ordering::Relaxed);
                    if d != 0 { let _ = SetLayeredWindowAttributes(HWND(d as *mut _), COLORREF(0), 1u8, LWA_ALPHA); }
                    if closing { if n == 0 { let _ = KillTimer(Some(hwnd), 2); let _ = DestroyWindow(hwnd); } }
                    else if n >= 10 { let _ = KillTimer(Some(hwnd), 2); }
                    return LRESULT(0);
                }
                let _ = InvalidateRect(Some(hwnd), None, false); LRESULT(0)
            }
            m if m == library::WM_THUMB => { let _ = InvalidateRect(Some(hwnd), None, false); LRESULT(0) }
            m if m == WM_DIR => { apply_chosen_dir(); let _ = InvalidateRect(Some(hwnd), None, false); LRESULT(0) }
            WM_MOUSEMOVE => {
                let sl = ST.with(|s| s.borrow().as_ref().and_then(|s| s.slide));
                if let Some((k, r)) = sl { if wp.0 & 1 != 0 { apply_slide(k, r, x); let _ = InvalidateRect(Some(hwnd), None, false); return LRESULT(0); } }
                let (dv, dd) = ST.with(|s| s.borrow().as_ref().map_or((false, false), |s| (s.drag_vol, s.drag_dur)));
                if dv && wp.0 & 1 != 0 { set_volume_from_x(x); let _ = InvalidateRect(Some(hwnd), None, false); return LRESULT(0); }
                if dd && wp.0 & 1 != 0 { set_duration_from_x(x); let _ = InvalidateRect(Some(hwnd), None, false); return LRESULT(0); }
                let changed = ST.with(|s| { let mut b = s.borrow_mut(); let Some(st) = b.as_mut() else { return false };
                    let h = st.hits.iter().rposition(|(r, a)| *a != Act::None && x >= r.left && x < r.right && y >= r.top && y < r.bottom);
                    if h != st.hover { st.hover = h; true } else { false } });
                if changed { let _ = InvalidateRect(Some(hwnd), None, false); }
                LRESULT(0)
            }
            WM_MOUSEWHEEL => {
                let d = (wp.0 >> 16) as i16 as i32 / 120;
                ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.vscroll = (st.vscroll - d * 60).clamp(0, st.max_v); });
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                if ST.with(|s| s.borrow().as_ref().map_or(true, |st| st.closing)) { return LRESULT(0); }
                if let Some((hr, a)) = hit_at(x, y) {
                    if !matches!(a, Act::Hotkey(_)) { end_capture(); }
                    if a == Act::Vol { ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.drag_vol = true; }); set_volume_from_x(x); let _ = SetCapture(hwnd); }
                    else if a == Act::Dur { ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.drag_dur = true; }); set_duration_from_x(x); let _ = SetCapture(hwnd); }
                    else if let Act::Slide(k) = a { ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.slide = Some((k, hr)); }); apply_slide(k, hr, x); let _ = SetCapture(hwnd); }
                    else { do_act(a); }
                    if is_open() { let _ = InvalidateRect(Some(hwnd), None, false); }
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let (was, wd) = ST.with(|s| s.borrow_mut().as_mut().map_or((false, false), |st| (std::mem::replace(&mut st.drag_vol, false), std::mem::replace(&mut st.drag_dur, false))));
                let ws = ST.with(|s| s.borrow_mut().as_mut().and_then(|st| st.slide.take())).is_some();
                if ws { engine::get().cfg.lock().unwrap().save(); }
                if was || wd || ws { let _ = ReleaseCapture(); }
                if was { engine::get().cfg.lock().unwrap().save(); }
                LRESULT(0)
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                if ST.with(|s| s.borrow().as_ref().map_or(false, |st| st.capture.is_some())) { handle_capture_key(wp.0 as u32); let _ = InvalidateRect(Some(hwnd), None, false); return LRESULT(0); }
                if msg == WM_KEYDOWN && wp.0 as u16 == VK_ESCAPE.0 { close(); }
                LRESULT(0)
            }
            WM_SYSKEYUP | WM_SYSCHAR | WM_CHAR => LRESULT(0),
            WM_DESTROY => {
                let _ = KillTimer(Some(hwnd), 1);
                OV_HWND.store(0, Ordering::Relaxed);
                let d = DIM_HWND.swap(0, Ordering::Relaxed);
                if d != 0 { let _ = DestroyWindow(HWND(d as *mut _)); }
                ST.with(|s| *s.borrow_mut() = None);
                library::clear_cache(); // nothing stays resident while the overlay is closed
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

fn step_list(cur: u32, list: &[u32], d: i32) -> u32 {
    let i = list.iter().enumerate().min_by_key(|(_, v)| (**v as i64 - cur as i64).abs()).map(|(i, _)| i).unwrap_or(0) as i32;
    list[(i + d).clamp(0, list.len() as i32 - 1) as usize]
}
fn nmon() -> u32 { unsafe { GetSystemMetrics(SM_CMONITORS).max(1) as u32 } }

fn apply_step(c: &mut Config, s: Setting, d: i32) {
    match s {
        Setting::Bitrate => c.bitrate_mbps = step_list(c.bitrate_mbps, &[0, 10, 15, 20, 30, 40, 50, 60, 80, 100, 120, 150, 200], d),
        Setting::Fps => c.fps = step_list(c.fps, &[0, 30, 60, 90, 120, 144, 165, 240], d),
        Setting::Codec => c.codec = if c.codec == Codec::H264 { Codec::Hevc } else { Codec::H264 },
        Setting::Quality => c.quality_vs_speed = (c.quality_vs_speed as i32 + d * 10).clamp(0, 100) as u32,
        Setting::Duration => c.duration_secs = step_list(c.duration_secs, &[10, 15, 30, 45, 60, 90, 120, 180, 300], d),
        Setting::Storage => c.ring_disk = !c.ring_disk,
        Setting::SysAudio => c.audio_system = !c.audio_system,
        Setting::Mic => c.audio_mic = !c.audio_mic,
        Setting::Monitor => c.monitor = (c.monitor as i32 + d).clamp(0, nmon() as i32 - 1) as u32,
        Setting::Desktop => c.desktop_capture = !c.desktop_capture,
    }
}

fn visible_items(st: &St) -> Vec<&Item> {
    st.items.iter().filter(|i| match st.filter { Filter::All => true, Filter::Video => i.video, Filter::Photo => !i.video }).collect()
}

fn selected_item() -> Option<Item> {
    ST.with(|s| s.borrow().as_ref().and_then(|st| st.selected.as_ref().and_then(|p| st.items.iter().find(|i| &i.path == p).cloned())))
}

fn rescan() {
    let cfg = engine::get().cfg.lock().unwrap().clone();
    let items = library::scan(&cfg);
    ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() {
        st.items = items; st.last_scan = Instant::now();
        if st.selected.as_ref().map_or(true, |p| !st.items.iter().any(|i| &i.path == p)) { st.selected = visible_items(st).first().map(|i| i.path.clone()); }
    });
}

fn do_act(a: Act) {
    let e = engine::get();
    match a {
        Act::None | Act::Vol | Act::Dur | Act::Slide(_) => {}
        Act::OpenTemp => open_path(&std::env::temp_dir().to_string_lossy()),
        Act::MicMenu => ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.mic_open = !st.mic_open; }),
        Act::MicPick(i) => {
            let mics = ST.with(|s| s.borrow().as_ref().map(|s| s.mics.clone()).unwrap_or_default());
            let nid = if i == 0 { String::new() } else { mics.get(i - 1).map(|m| m.0.clone()).unwrap_or_default() };
            both(|c| c.mic_dev = nid.clone());
            ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.mic_open = false; });
        }
        Act::ResetHotkeys => {
            both(|c| { c.hk_save = Hk::parse("Alt+F10"); c.hk_overlay = Hk::parse("Alt+X"); c.hk_record = Hk::parse("Alt+F9"); c.hk_replay = Hk::parse("Alt+F11"); c.hk_shot = Hk::parse("Alt+F8"); c.hk_stats = Hk::parse("Alt+R"); });
            let _ = crate::app::reregister();
            set_msg(tr("ショートカットを初期設定に戻しました"), true);
        }
        Act::PresetStep(d) => ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() {
            let cur = PRESETS.iter().position(|(_, fps, br)| st.pending.fps == *fps && st.pending.bitrate_mbps == *br);
            let ni = match cur { Some(i) => (i as i32 + d).clamp(0, PRESETS.len() as i32 - 1) as usize, None => 2 };
            let (_, fps, br) = PRESETS[ni]; st.pending.fps = fps; st.pending.bitrate_mbps = br;
        }),
        Act::GalNav(d) => ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.gal = (st.gal as i32 + d * 2).max(0) as usize; }),
        Act::OpenItem(i) => do_act(Act::PlayItem(i)),
        Act::Preset(i) => ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { let (_, fps, br) = PRESETS[i]; st.pending.fps = fps; st.pending.bitrate_mbps = br; }),
        Act::Close => close(),
        Act::Save => e.save_replay(|_| {}),
        Act::Rec => e.toggle_record(),
        Act::Shot => e.screenshot(),
        Act::Stats => crate::hud::toggle(),
        Act::Replay => { e.toggle_replay(); let on = e.cfg.lock().unwrap().replay_on; ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.pending.replay_on = on; }); }
        Act::Step(s, d) => ST.with(|st| if let Some(st) = st.borrow_mut().as_mut() { apply_step(&mut st.pending, s, d); }),
        Act::Apply => { if let Some(p) = ST.with(|s| s.borrow().as_ref().map(|s| s.pending.clone())) { let _ = e.apply(p); } }
        Act::Folder => { let d = e.cfg.lock().unwrap().output_dir(); let _ = std::fs::create_dir_all(&d); open_path(&d.to_string_lossy()); }
        Act::Tab(v) => {
            end_capture();
            ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() {
                st.mic_open = false;
                st.back = if st.view == View::Home && v == View::Video { View::Home } else { parent(v) };
                st.view = v; st.confirm = None; st.vscroll = 0;
            });
            if v == View::Library || v == View::Home { rescan(); }
            if v == View::Files { refresh_usage(); }
            if v == View::Audio { let m = audio::list_mics(); ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.mics = m; }); }
            if v == View::Behavior { let a = autostart_get(); ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.autostart = a; }); }
        }
        Act::PlayItem(i) => {
            let it = ST.with(|s| s.borrow_mut().as_mut().and_then(|st| {
                let it = st.items.get(i).cloned();
                if let Some(x) = &it { st.selected = Some(x.path.clone()); st.confirm = None; }
                it
            }));
            if let Some(it) = it { { let pv = e.cfg.lock().unwrap().player_volume; player::open(&it.path, pv) }; }
        }
        Act::ChooseDir => choose_dir(OV_HWND.load(Ordering::Relaxed)),
        Act::ResetDir => { both(|c| c.output_dir_raw = String::new()); refresh_usage(); rescan(); set_msg(tr("既定の保存先に戻しました"), true); }
        Act::SaveLen(n) => e.save_replay_len(n, |_| {}),
        Act::CopyFile => if let Some(it) = selected_item() {
            let ok = library::copy_file_to_clipboard(&it.path);
            set_msg(if ok { tr("コピーしました (Discord などに貼り付けできます)") } else { tr("コピーに失敗しました") }, ok);
        },
        Act::Quit => crate::app::quit(),
        Act::Log => open_path(&config_dir().join("log.txt").to_string_lossy()),
        Act::Hotkey(i) => {
            let cur = ST.with(|s| s.borrow().as_ref().and_then(|st| st.capture));
            if cur == Some(i) { end_capture(); }
            else { crate::app::suspend_hotkeys(); ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.capture = Some(i); st.msg = (String::new(), true); }); }
        }
        Act::Opt(o) => {
            match o {
                Opt::Autostart => { let now = autostart_get(); autostart_set(!now); let v = autostart_get(); ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.autostart = v; }); }
                Opt::BgStart => both(|c| c.bg_start = !c.bg_start),
                Opt::Lang(d) => { let n = crate::i18n::LANGS.len() as i32; let ni = (crate::i18n::index() as i32 + d).rem_euclid(n) as usize; both(|c| c.lang = crate::i18n::LANGS[ni].0.to_string()); crate::i18n::set(crate::i18n::LANGS[ni].0); }
                Opt::Notify => both(|c| c.notify = !c.notify),
                Opt::Sound => both(|c| c.sound = !c.sound),
                Opt::GameDetect => { both(|c| c.game_detect = !c.game_detect); let _ = crate::app::reregister(); }
                Opt::PostRoll(d) => both(|c| c.post_roll = step_list(c.post_roll, &[0, 5, 10, 15, 30, 60], d)),
                Opt::ShotClip => both(|c| c.shot_clip = !c.shot_clip),
                Opt::MaxGb(d) => both(|c| c.max_gb = step_list(c.max_gb, &[0, 5, 10, 20, 50, 100, 200, 500], d)),
                Opt::NameGame => both(|c| c.name_game = !c.name_game),
                Opt::MaxGbToggle => { both(|c| c.max_gb = if c.max_gb == 0 { 20 } else { 0 }); refresh_usage(); }
                Opt::NRepSaved => both(|c| c.n_rep_saved = !c.n_rep_saved),
                Opt::NRecSaved => both(|c| c.n_rec_saved = !c.n_rec_saved),
                Opt::NShotSaved => both(|c| c.n_shot_saved = !c.n_shot_saved),
                Opt::NRepToggle => both(|c| c.n_rep_toggle = !c.n_rep_toggle),
                Opt::NRecStart => both(|c| c.n_rec_start = !c.n_rec_start),
            }
        }
        Act::Filter(f) => ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() {
            st.filter = f; st.scroll = 0; st.confirm = None;
            st.selected = visible_items(st).first().map(|i| i.path.clone());
        }),
        Act::Select(i) => ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() {
            st.confirm = None;
            let p = visible_items(st).get(i).map(|it| it.path.clone());
            if p.is_some() { st.selected = p; }
        }),
        Act::Play => if let Some(it) = selected_item() {
            { let pv = e.cfg.lock().unwrap().player_volume; player::open(&it.path, pv) };
        },
        Act::Reveal => if let Some(it) = selected_item() {
            let arg = wide(&format!("/select,\"{}\"", it.path.to_string_lossy()));
            unsafe { ShellExecuteW(None, w!("open"), w!("explorer.exe"), PCWSTR(arg.as_ptr()), None, SW_SHOWNORMAL); }
        },
        Act::Delete => if let Some(it) = selected_item() {
            let confirmed = ST.with(|s| s.borrow().as_ref().map_or(false, |st| st.confirm.as_ref() == Some(&it.path)));
            if confirmed {
                library::delete_to_recycle(&it.path);
                ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.confirm = None; st.selected = None; });
                rescan();
            } else { ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.confirm = Some(it.path.clone()); }); }
        },
    }
}

fn open_path(p: &str) {
    let w = wide(p);
    unsafe { ShellExecuteW(None, w!("open"), PCWSTR(w.as_ptr()), None, None, SW_SHOWNORMAL); }
}

fn value_text(c: &Config, s: Setting, st: &Status) -> String {
    match s {
        Setting::Bitrate => if c.bitrate_mbps == 0 { if st.running && st.bitrate > 0 { trf("自動 ({} Mbps)", &[&(st.bitrate / 1_000_000).to_string()]) } else { tr("自動").into() } } else { format!("{} Mbps", c.bitrate_mbps) },
        Setting::Fps => if c.fps == 0 { if st.running && st.fps > 0 { trf("自動 ({} fps)", &[&st.fps.to_string()]) } else { tr("自動 (モニターHz)").into() } } else { format!("{} fps", c.fps) },
        Setting::Codec => if c.codec == Codec::Hevc { "HEVC (H.265)".into() } else { "H.264".into() },
        Setting::Quality => format!("{}", c.quality_vs_speed),
        Setting::Duration => trf("{} 秒", &[&c.duration_secs.to_string()]),
        Setting::Storage => if c.ring_disk { tr("ディスク(一時)").into() } else { tr("メモリ").into() },
        Setting::SysAudio | Setting::Mic => { let on = if s == Setting::SysAudio { c.audio_system } else { c.audio_mic }; if on { "ON".into() } else { "OFF".into() } }
        Setting::Monitor => trf("モニター {}", &[&(c.monitor + 1).to_string()]),
        Setting::Desktop => (if c.desktop_capture { tr("画面全体") } else { tr("前面のウィンドウ") }).into(),
    }
}

unsafe fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let (w, h) = (rc.right, rc.bottom);
    let mem = CreateCompatibleDC(Some(hdc));
    let bmp = CreateCompatibleBitmap(hdc, w, h);
    let old = SelectObject(mem, bmp.into());
    draw(mem, w, h, hwnd);
    let _ = BitBlt(hdc, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);
    SelectObject(mem, old);
    let _ = DeleteObject(bmp.into());
    let _ = DeleteDC(mem);
    let _ = EndPaint(hwnd, &ps);
}

struct Fonts { title: HFONT, head: HFONT, norm: HFONT, small: HFONT, sym: HFONT }
unsafe fn font(px: i32, weight: i32) -> HFONT {
    CreateFontW(-px, 0, 0, 0, weight, 0, 0, 0, FONT_CHARSET(1), FONT_OUTPUT_PRECISION(0), FONT_CLIP_PRECISION(0), FONT_QUALITY(5), 0, w!("Yu Gothic UI"))
}
unsafe fn font_sym(px: i32) -> HFONT {
    CreateFontW(-px, 0, 0, 0, 400, 0, 0, 0, FONT_CHARSET(1), FONT_OUTPUT_PRECISION(0), FONT_CLIP_PRECISION(0), FONT_QUALITY(5), 0, w!("Segoe UI Symbol"))
}
unsafe fn fill(dc: HDC, r: RECT, c: COLORREF, rad: i32) {
    let cap = ((GetDpiForSystem() as f32 / 96.0) * 6.0) as i32;
    fillc(dc, r, c, rad.min(cap));
}
unsafe fn fillc(dc: HDC, r: RECT, c: COLORREF, rad: i32) {
    let br = CreateSolidBrush(c);
    let pen = CreatePen(PS_NULL, 0, COLORREF(0));
    let ob = SelectObject(dc, br.into()); let op = SelectObject(dc, pen.into());
    let _ = RoundRect(dc, r.left, r.top, r.right + 1, r.bottom + 1, rad, rad);
    SelectObject(dc, ob); SelectObject(dc, op);
    let _ = DeleteObject(br.into()); let _ = DeleteObject(pen.into());
}
unsafe fn outline(dc: HDC, r: RECT, c: COLORREF, rad: i32) {
    let circ = rad >= 99;
    let pen = CreatePen(PS_SOLID, 1, c);
    let ob = SelectObject(dc, GetStockObject(NULL_BRUSH));
    let op = SelectObject(dc, pen.into());
    let rad = if circ { r.right - r.left } else { rad.min(((GetDpiForSystem() as f32 / 96.0) * 6.0) as i32) };
    let _ = RoundRect(dc, r.left, r.top, r.right, r.bottom, rad, rad);
    SelectObject(dc, ob); SelectObject(dc, op);
    let _ = DeleteObject(pen.into());
}
unsafe fn text(dc: HDC, s: &str, mut r: RECT, c: COLORREF, f: HFONT, fl: DRAW_TEXT_FORMAT) {
    if s.is_empty() { return; }
    let mut v: Vec<u16> = s.encode_utf16().collect();
    let of = SelectObject(dc, f.into());
    SetTextColor(dc, c);
    SetBkMode(dc, TRANSPARENT);
    DrawTextW(dc, &mut v, &mut r, fl | DT_NOPREFIX);
    SelectObject(dc, of);
}
fn rc(x: i32, y: i32, w: i32, h: i32) -> RECT { RECT { left: x, top: y, right: x + w, bottom: y + h } }
fn fmt_time(s: f64) -> String { let t = s as u64; format!("{:02}:{:02}", t / 60, t % 60) }
const L: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0);
const C: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_CENTER.0 | DT_VCENTER.0 | DT_SINGLELINE.0);
const R: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_RIGHT.0 | DT_VCENTER.0 | DT_SINGLELINE.0);
const LE: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_END_ELLIPSIS.0);
const LP: DRAW_TEXT_FORMAT = DRAW_TEXT_FORMAT(DT_LEFT.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_PATH_ELLIPSIS.0);

/// Registers clickable regions while drawing (immediate-mode UI).
struct Ctx<'a> { dc: HDC, hits: &'a mut Vec<(RECT, Act)>, hover: Option<usize>, p: &'a dyn Fn(i32) -> i32, f: &'a Fonts, clip: RECT }
impl Ctx<'_> {
    /// Register a hit region; returns whether it is hovered. Regions scrolled out of view are inert.
    unsafe fn hot(&mut self, r: RECT, act: Act) -> bool {
        let cy = (r.top + r.bottom) / 2;
        let act = if cy < self.clip.top || cy > self.clip.bottom { Act::None } else { act };
        let hov = self.hover == Some(self.hits.len()) && act != Act::None;
        self.hits.push((r, act));
        hov
    }
    unsafe fn button(&mut self, r: RECT, col: COLORREF, rad: i32, act: Act) {
        let hov = self.hot(r, act);
        fill(self.dc, r, if hov { HOVER } else { col }, rad);
    }
}

const PRESETS: [(&str, u32, u32); 5] = [("最低", 30, 8), ("低", 60, 15), ("標準", 60, 0), ("高", 60, 50), ("最高", 0, 100)];
const DURS: [u32; 12] = [5, 10, 15, 20, 30, 45, 60, 90, 120, 180, 240, 300];
fn dur_index(v: u32) -> usize { DURS.iter().enumerate().min_by_key(|(_, d)| (**d as i64 - v as i64).abs()).map(|(i, _)| i).unwrap_or(0) }

unsafe fn slider(cx: &mut Ctx, track: RECT, frac: f64, act: Act, ticks: usize) {
    let p = cx.p; let dc = cx.dc;
    let mid = (track.top + track.bottom) / 2;
    let x = track.left + ((track.right - track.left) as f64 * frac.clamp(0.0, 1.0)) as i32;
    fill(dc, rc(track.left, mid - p(2), track.right - track.left, p(4)), CARD2, p(2));
    for i in 0..ticks { let tx = track.left + (track.right - track.left) * i as i32 / (ticks as i32 - 1).max(1); fill(dc, rc(tx - 1, mid - p(5), 2, p(10)), if tx <= x { rgb(70, 110, 0) } else { LINE }, 0); }
    fill(dc, rc(track.left, mid - p(2), (x - track.left).max(p(2)), p(4)), ACCENT, p(4));
    let hov = cx.hot(RECT { left: track.left - p(8), top: track.top - p(8), right: track.right + p(8), bottom: track.bottom + p(8) }, act);
    let k = if hov { p(18) } else { p(16) };
    fillc(dc, rc(x - k / 2, mid - k / 2, k, k), TXT, k);
}

unsafe fn divider(cx: &mut Ctx, w: i32, y: i32) { fill(cx.dc, rc((cx.p)(28), y, w - 2 * (cx.p)(28), 1), LINE, 0); }
unsafe fn heading(cx: &mut Ctx, y: i32, s: &str) { text(cx.dc, s, rc((cx.p)(28), y, (cx.p)(300), (cx.p)(24)), DIM, cx.f.small, L); }

unsafe fn switch_row(cx: &mut Ctx, w: i32, y: i32, label: &str, on: bool, act: Act) {
    let p = cx.p; let dc = cx.dc; let pad = p(28); let rh = p(46);
    let r = rc(pad - p(8), y, w - 2 * pad + p(16), rh);
    if cx.hot(r, act) { fill(dc, r, CARD, p(10)); }
    text(dc, label, rc(pad, y, w - 2 * pad - p(60), rh), TXT, cx.f.norm, L);
    let tr = rc(w - pad - p(40), y + (rh - p(22)) / 2, p(40), p(22));
    fillc(dc, tr, if on { ACCENT } else { CARD2 }, p(22));
    let k = p(16);
    fillc(dc, rc(if on { tr.right - k - p(3) } else { tr.left + p(3) }, tr.top + p(3), k, k), if on { ONACC } else { DIM }, k);
    divider(cx, w, y + rh);
}

unsafe fn stepper_row(cx: &mut Ctx, w: i32, y: i32, label: &str, val: &str, changed: bool, enabled: bool, minus: Act, plus: Act) {
    let p = cx.p; let dc = cx.dc; let pad = p(28); let rh = p(46);
    text(dc, label, rc(pad, y, w / 2 - pad, rh), if enabled { TXT } else { DIM }, cx.f.norm, L);
    let x0 = w - pad - p(190);
    let lb = rc(x0, y + p(7), p(30), p(32));
    let rb = rc(x0 + p(160), y + p(7), p(30), p(32));
    for (r, ch, a) in [(lb, "‹", minus), (rb, "›", plus)] {
        let hov = cx.hot(r, if enabled { a } else { Act::None });
        if hov { fill(dc, r, HOVER, p(8)); }
        text(dc, ch, r, if enabled { TXT } else { DIM }, cx.f.title, C);
    }
    text(dc, val, rc(x0 + p(30), y, p(130), rh), if changed { ACCENT } else if enabled { TXT } else { DIM }, cx.f.norm, C);
    divider(cx, w, y + rh);
}

unsafe fn key_row(cx: &mut Ctx, w: i32, y: i32, label: &str, key: &str, capturing: bool, act: Act) {
    let p = cx.p; let dc = cx.dc; let pad = p(28); let rh = p(46);
    text(dc, label, rc(pad, y, w / 2 - pad, rh), TXT, cx.f.norm, L);
    let r = rc(w - pad - p(190), y + p(7), p(190), p(32));
    let hov = cx.hot(r, act);
    fill(dc, r, if hov { HOVER } else { CARD }, p(9));
    outline(dc, r, if capturing { ACCENT } else { LINE }, p(9));
    text(dc, if capturing { tr("キーを押してください…") } else if key.is_empty() { tr("未設定") } else { key }, r, if capturing { ACCENT } else if key.is_empty() { DIM } else { TXT }, cx.f.small, C);
    divider(cx, w, y + rh);
}

const MDL: &str = "Segoe MDL2 Assets";

unsafe fn mdl(dc: HDC, glyph: char, r: RECT, c: COLORREF, px: i32) {
    let f = CreateFontW(-px, 0, 0, 0, 400, 0, 0, 0, FONT_CHARSET(1), FONT_OUTPUT_PRECISION(0), FONT_CLIP_PRECISION(0), FONT_QUALITY(5), 0, PCWSTR(wide(MDL).as_ptr()));
    let mut s = [0u16; 2];
    let n = glyph.encode_utf16(&mut s).len();
    let of = SelectObject(dc, f.into());
    SetTextColor(dc, c);
    SetBkMode(dc, TRANSPARENT);
    let mut rr = r;
    DrawTextW(dc, &mut s[..n], &mut rr, DRAW_TEXT_FORMAT(DT_CENTER.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_NOPREFIX.0));
    SelectObject(dc, of);
    let _ = DeleteObject(f.into());
}

enum Rt { None, Chev, Switch(bool), Glyph(char, COLORREF), Rec(String, bool) }

/// NVIDIA-overlay style list row: icon, title + dim subtitle, optional control on the right.
unsafe fn list_row(cx: &mut Ctx, w: i32, y: i32, icon: char, title: &str, sub: &str, rt: Rt, act: Act, en: bool) {
    let p = cx.p; let dc = cx.dc; let f = cx.f;
    let rh = p(72);
    let r = rc(0, y, w, rh);
    if cx.hot(r, if en { act } else { Act::None }) { fill(dc, r, HOVER, 0); }
    if icon == 'R' {
        let c = rc(p(26), y + p(28), p(16), p(16));
        outline(dc, RECT { left: c.left - p(3), top: c.top - p(3), right: c.right + p(3), bottom: c.bottom + p(3) }, if en { TXT } else { DIM }, 99);
        fillc(dc, RECT { left: c.left + p(3), top: c.top + p(3), right: c.right - p(3), bottom: c.bottom - p(3) }, if en { TXT } else { DIM }, 99);
    } else { mdl(dc, icon, rc(p(14), y + p(16), p(40), p(40)), if en { TXT } else { DIM }, p(20)); }
    let rw = match rt { Rt::None => p(20), Rt::Rec(..) => p(150), _ => p(70) };
    if sub.is_empty() { text(dc, title, rc(p(72), y, w - p(72) - rw, rh), if en { TXT } else { DIM }, f.head, LE); }
    else { text(dc, title, rc(p(72), y + p(13), w - p(72) - rw, p(24)), if en { TXT } else { DIM }, f.head, LE); }
    if !sub.is_empty() { text(dc, sub, rc(p(72), y + p(38), w - p(72) - rw, p(22)), DIM, f.small, LE); }
    match rt {
        Rt::None => {}
        Rt::Chev => mdl(dc, '\u{E76C}', rc(w - p(54), y + p(16), p(40), p(40)), DIM, p(14)),
        Rt::Glyph(g, c) => mdl(dc, g, rc(w - p(54), y + p(16), p(40), p(40)), c, p(20)),
        Rt::Switch(on) => {
            let tr = rc(w - p(20) - p(40), y + (rh - p(22)) / 2, p(40), p(22));
            fillc(dc, tr, if on { ACCENT } else { CARD2 }, p(22));
            let k = p(16);
            fillc(dc, rc(if on { tr.right - k - p(3) } else { tr.left + p(3) }, tr.top + p(3), k, k), if on { ONACC } else { DIM }, k);
        }
        Rt::Rec(t, _) => {
            text(dc, &t, rc(w - p(150), y, p(90), rh), RED, f.small, R);
            fillc(dc, rc(w - p(44), y + p(30), p(12), p(12)), RED, p(12));
        }
    }
}

/// Mic / system-audio style row: icon, title, ‹ value › stepper (like the reference overlay).
unsafe fn stepper_list_row(cx: &mut Ctx, w: i32, y: i32, icon: char, title: &str, sub: &str, val: &str, changed: bool, minus: Act, plus: Act) {
    let p = cx.p; let dc = cx.dc; let f = cx.f;
    let rh = p(72);
    mdl(dc, icon, rc(p(14), y + p(16), p(40), p(40)), TXT, p(20));
    text(dc, title, rc(p(72), y + p(13), p(150), p(24)), TXT, f.head, LE);
    if !sub.is_empty() { text(dc, sub, rc(p(72), y + p(38), p(170), p(22)), DIM, f.small, LE); }
    let x0 = w - p(20) - p(210);
    for (r, g, a) in [(rc(x0, y + p(18), p(36), p(36)), '\u{E76B}', minus), (rc(x0 + p(174), y + p(18), p(36), p(36)), '\u{E76C}', plus)] {
        if cx.hot(r, a) { fill(dc, r, HOVER, p(4)); }
        mdl(dc, g, r, TXT, p(13));
    }
    text(dc, val, rc(x0 + p(36), y, p(138), rh), if changed { ACCENT } else { TXT }, f.norm, C);
}

unsafe fn draw(dc: HDC, w: i32, h: i32, hwnd: HWND) {
    let sc = GetDpiForSystem() as f32 / 96.0;
    let p = move |v: i32| (v as f32 * sc) as i32;
    let fonts = Fonts { title: font(p(19), 600), head: font(p(15), 400), norm: font(p(14), 400), small: font(p(12), 400), sym: font_sym(p(17)) };
    let e = engine::get();
    let st = e.status();
    let cfg = e.cfg.lock().unwrap().clone();
    let (pending, hover, view, vscroll, back) = ST.with(|s| { let b = s.borrow(); let s = b.as_ref().unwrap(); (s.pending.clone(), s.hover, s.view, s.vscroll, s.back) });
    if matches!(view, View::Library | View::Home) && ST.with(|s| s.borrow().as_ref().map_or(false, |s| s.last_scan.elapsed().as_millis() > 1500)) { rescan(); }
    let mut hits: Vec<(RECT, Act)> = vec![];
    let mut cx = Ctx { dc, hits: &mut hits, hover, p: &p, f: &fonts, clip: rc(0, 0, w, h) };

    fill(dc, rc(0, 0, w, h), BG, 0);
    fill(dc, rc(0, 0, w, p(56)), HEADER, 0);
    fill(dc, rc(w - 1, 0, 1, h), LINE, 0);
    let title = match view { View::Home => "LightReplay", View::Library => tr("ギャラリー"), View::Settings => tr("設定"), View::Shortcuts => tr("ショートカット"), View::Notify => tr("通知"),
        View::Audio => tr("オーディオ"), View::Behavior => tr("動作"), View::Video => tr("ビデオのキャプチャ"), View::Files => tr("ファイルと空きディスク領域") };
    if view == View::Home {
        text(dc, title, rc(p(20), 0, w - p(120), p(56)), TXT, fonts.title, L);
        let g = rc(w - p(96), p(8), p(40), p(40));
        if cx.hot(g, Act::Tab(View::Settings)) { fill(dc, g, HOVER, p(4)); }
        mdl(dc, '\u{E713}', g, TXT, p(19));
    } else {
        let b = rc(p(8), p(8), p(40), p(40));
        if cx.hot(b, Act::Tab(back)) { fill(dc, b, HOVER, p(4)); }
        mdl(dc, '\u{E72B}', b, TXT, p(17));
        text(dc, title, rc(p(56), 0, w - p(120), p(56)), TXT, fonts.title, L);
    }
    let cr = rc(w - p(52), p(8), p(40), p(40));
    if cx.hot(cr, Act::Close) { fill(dc, cr, HOVER, p(4)); }
    mdl(dc, '\u{E8BB}', cr, TXT, p(15));

    let top = p(76);
    match view {
        View::Home => draw_home(&mut cx, w, h, hwnd, &st, &cfg, &pending),
        View::Library => draw_library(&mut cx, w, h, top, hwnd, &cfg),
        View::Settings => draw_settings(&mut cx, w),
        View::Shortcuts => draw_shortcuts(&mut cx, w, h, top, &cfg),
        View::Notify => draw_notify(&mut cx, w, top, &cfg),
        View::Audio => draw_audio(&mut cx, w, top, &cfg, &pending),
        View::Behavior => draw_behavior(&mut cx, w, top, &cfg, &pending),
        View::Video => draw_video(&mut cx, w, h, top, &st, &cfg, &pending),
        View::Files => draw_files(&mut cx, w, top, &cfg),
    }

    ST.with(|s| if let Some(s) = s.borrow_mut().as_mut() { s.hits = hits; });
    for f in [fonts.title, fonts.head, fonts.norm, fonts.small, fonts.sym] { let _ = DeleteObject(f.into()); }
}

unsafe fn draw_home(cx: &mut Ctx, w: i32, h: i32, hwnd: HWND, st: &Status, cfg: &Config, pending: &Config) {
    let p = cx.p; let dc = cx.dc; let f = cx.f; let pad = p(20);
    let mut y = p(56);
    // gallery header + thumbnail strip
    list_row(cx, w, y, '\u{E8B9}', tr("ギャラリー"), "", Rt::Chev, Act::Tab(View::Library), true);
    y += p(66);
    let (items, gal) = ST.with(|s| { let b = s.borrow(); let s = b.as_ref().unwrap(); (s.items.iter().take(40).cloned().collect::<Vec<Item>>(), s.gal) });
    let tw = p(94); let th = p(80); let gap = p(6);
    let nvis = ((w - 2 * pad - p(56) + gap) / (tw + gap)).max(1) as usize;
    let gal = gal.min(items.len().saturating_sub(nvis));
    if items.is_empty() { text(dc, tr("まだ録画やスクリーンショットがありません"), rc(pad, y, w - 2 * pad, th), DIM, f.small, C); }
    else {
        for (nav, x, g) in [(-1, pad, '\u{E76B}'), (1, w - pad - p(24), '\u{E76C}')] {
            let r = rc(x, y + th / 2 - p(18), p(24), p(36));
            let en = if nav < 0 { gal > 0 } else { gal + nvis < items.len() };
            if cx.hot(r, if en { Act::GalNav(nav) } else { Act::None }) { fill(dc, r, HOVER, p(4)); }
            mdl(dc, g, r, if en { TXT } else { LINE }, p(13));
        }
        for (k, it) in items.iter().enumerate().skip(gal).take(nvis) {
            let r = rc(pad + p(28) + (k - gal) as i32 * (tw + gap), y, tw, th);
            fill(dc, r, CARD, p(2));
            draw_thumb(dc, &it.path, r, tw, th, hwnd, f);
            if cx.hot(r, Act::OpenItem(k)) { outline(dc, r, ACCENT, p(2)); }
            if it.video { fill(dc, rc(r.left + p(4), r.bottom - p(18), p(22), p(14)), rgb(0, 0, 0), p(2)); text(dc, "▶", rc(r.left + p(4), r.bottom - p(18), p(22), p(14)), TXT, f.small, C); }
        }
    }
    y += th + p(14);

    let rec_t = if st.recording { { let t = st.rec_secs as u64; format!("{:02}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60) } } else { "00:00:00".to_string() };
    list_row(cx, w, y, 'R', tr("録画"), &cfg.hk_record.text, if st.recording { Rt::Rec(rec_t, true) } else { Rt::None }, Act::Rec, true);
    y += p(72);
    list_row(cx, w, y, '\u{E81C}', tr("インスタント リプレイ"), &cfg.hk_replay.text, Rt::Switch(st.replay_on), Act::Replay, true);
    y += p(72);
    list_row(cx, w, y, '\u{E74E}', &trf("リプレイを保存 (直近 {} 秒)", &[&cfg.duration_secs.to_string()]), &cfg.hk_save.text, Rt::Glyph('\u{E74E}', if st.replay_on { TXT } else { DIM }), Act::Save, st.replay_on);
    y += p(72);
    list_row(cx, w, y, '\u{E91B}', tr("スクリーンショット"), &cfg.hk_shot.text, Rt::Glyph('\u{E722}', TXT), Act::Shot, true);
    y += p(72);
    list_row(cx, w, y, '\u{E9D9}', tr("統計情報オーバーレイ"), &cfg.hk_stats.text, Rt::Switch(crate::hud::is_on()), Act::Stats, true);
    y += p(72);
    list_row(cx, w, y, '\u{E713}', tr("リプレイ・画質の設定"), tr("プリセット / 時間 / ビットレート / FPS"), Rt::Chev, Act::Tab(View::Video), true);
    y += p(72);

    fill(dc, rc(pad, y, w - 2 * pad, 1), LINE, 0);
    y += p(6);
    let on_off = |b: bool| if b { tr("常にオン") } else { tr("オフ") };
    stepper_list_row(cx, w, y, '\u{E720}', tr("マイク"), "", on_off(pending.audio_mic), pending.audio_mic != cfg.audio_mic, Act::Step(Setting::Mic, -1), Act::Step(Setting::Mic, 1));
    y += p(72);
    stepper_list_row(cx, w, y, '\u{E767}', tr("システム音声"), "", on_off(pending.audio_system), pending.audio_system != cfg.audio_system, Act::Step(Setting::SysAudio, -1), Act::Step(Setting::SysAudio, 1));
    y += p(78);
    if !st.rec_error.is_empty() && y + p(24) <= h { text(dc, tr(&st.rec_error), rc(pad, y, w - 2 * pad, p(24)), RED, f.small, LE); }
}

unsafe fn section(cx: &mut Ctx, y: i32, s: &str) { text(cx.dc, s, rc((cx.p)(24), y, (cx.p)(400), (cx.p)(22)), DIM, cx.f.small, L); }
unsafe fn note(cx: &mut Ctx, w: i32, y: i32, s: &str, c: COLORREF) { text(cx.dc, s, rc((cx.p)(24), y, w - 2 * (cx.p)(24), (cx.p)(22)), c, cx.f.small, LE); }

unsafe fn toggle_at(dc: HDC, right: i32, cy: i32, on: bool, p: &dyn Fn(i32) -> i32) {
    let tr = rc(right - p(40), cy - p(11), p(40), p(22));
    fillc(dc, tr, if on { ACCENT } else { CARD2 }, p(22));
    let k = p(16);
    fillc(dc, rc(if on { tr.right - k - p(3) } else { tr.left + p(3) }, tr.top + p(3), k, k), if on { ONACC } else { DIM }, k);
}

/// "Title [switch]" heading line with an optional dim description below (NVIDIA settings style).
unsafe fn title_switch(cx: &mut Ctx, w: i32, y: i32, title: &str, desc: &str, on: bool, act: Act) -> i32 {
    let p = cx.p; let dc = cx.dc; let f = cx.f;
    let rh = if desc.is_empty() { p(44) } else { p(66) };
    let r = rc(0, y, w, rh);
    if cx.hot(r, act) { fill(dc, r, HOVER, 0); }
    text(dc, title, rc(p(24), y + p(8), w - p(110), p(26)), TXT, f.head, LE);
    if !desc.is_empty() { text(dc, desc, rc(p(24), y + p(34), w - p(110), p(24)), DIM, f.small, LE); }
    toggle_at(dc, w - p(24), y + p(21), on, p);
    rh
}

unsafe fn check_row(cx: &mut Ctx, w: i32, y: i32, label: &str, on: bool, act: Act, en: bool) {
    let p = cx.p; let dc = cx.dc; let f = cx.f;
    let rh = p(42);
    let r = rc(0, y, w, rh);
    if cx.hot(r, if en { act } else { Act::None }) { fill(dc, r, HOVER, 0); }
    let b = rc(p(24), y + (rh - p(20)) / 2, p(20), p(20));
    if on { fill(dc, b, if en { ACCENT } else { rgb(70, 100, 20) }, p(4)); mdl(dc, '\u{E73E}', b, ONACC, p(13)); }
    else { outline(dc, b, LINE, p(4)); }
    text(dc, label, rc(p(60), y, w - p(80), rh), if en { TXT } else { DIM }, f.norm, LE);
}

/// "Label" on one line, track + "100 %" underneath (like the reference).
unsafe fn slider_row(cx: &mut Ctx, w: i32, y: i32, label: &str, v: u32, txt: &str, act: Act) -> i32 {
    let p = cx.p; let dc = cx.dc; let f = cx.f;
    text(dc, label, rc(p(24), y, w - p(48), p(26)), TXT, f.norm, L);
    let track = rc(p(24), y + p(30), w - p(48) - p(70), p(24));
    let mid = track.top + p(12);
    let x = track.left + ((track.right - track.left) as f64 * (v.min(100) as f64 / 100.0)) as i32;
    fill(dc, rc(track.left, mid - p(1), track.right - track.left, p(2)), LINE, p(1));
    fill(dc, rc(track.left, mid - p(1), (x - track.left).max(p(2)), p(2)), ACCENT, p(1));
    let hov = cx.hot(RECT { left: track.left - p(8), top: track.top - p(6), right: track.right + p(8), bottom: track.bottom + p(6) }, act);
    let k = if hov { p(14) } else { p(12) };
    fillc(dc, rc(x - k / 2, mid - k / 2, k, k), ACCENT, k);
    text(dc, txt, rc(w - p(24) - p(62), track.top, p(62), track.bottom - track.top), TXT, f.small, R);
    p(62)
}

unsafe fn dropdown(cx: &mut Ctx, w: i32, y: i32, val: &str, act: Act) {
    let p = cx.p; let dc = cx.dc; let f = cx.f;
    let r = rc(p(24), y, w - p(48), p(40));
    let hov = cx.hot(r, act);
    fill(dc, r, if hov { HOVER } else { CARD2 }, p(3));
    text(dc, val, rc(r.left + p(12), r.top, r.right - r.left - p(44), r.bottom - r.top), TXT, f.small, LE);
    mdl(dc, '\u{E70D}', rc(r.right - p(36), r.top, p(28), r.bottom - r.top), TXT, p(12));
}

unsafe fn footer_row(cx: &mut Ctx, w: i32, h: i32, icon: char, title: &str, act: Act) {
    let p = cx.p; let dc = cx.dc;
    let y = h - p(64);
    fill(dc, rc(p(16), y - p(6), w - p(32), 1), LINE, 0);
    let r = rc(0, y, w, p(56));
    if cx.hot(r, act) { fill(dc, r, HOVER, 0); }
    mdl(dc, icon, rc(p(14), y + p(8), p(40), p(40)), TXT, p(17));
    text(dc, title, rc(p(60), y, w - p(80), p(56)), TXT, cx.f.norm, L);
}

fn pct(v: u32) -> String { format!("{} %", v) }

unsafe fn draw_video(cx: &mut Ctx, w: i32, h: i32, top: i32, st: &Status, cfg: &Config, pending: &Config) {
    let p = cx.p; let dc = cx.dc; let f = cx.f;
    let dirty = cfg.pipeline_key() != pending.pipeline_key();
    let en = !st.recording;
    let mut y = top - p(16);
    y += title_switch(cx, w, y, tr("デスクトップ キャプチャ"), "", pending.desktop_capture,
        if en { Act::Step(Setting::Desktop, 1) } else { Act::None });
    y += p(6);
    fill(dc, rc(p(24), y, w - p(48), 1), LINE, 0);
    y += p(14);

    // replay length
    text(dc, tr("インスタントリプレイの長さ"), rc(p(24), y, w - p(48), p(26)), TXT, f.head, L);
    text(dc, tr("5 秒 〜 5 分"), rc(p(24), y + p(26), w - p(48), p(22)), DIM, f.small, L);
    y += p(58);
    let nd = pending.duration_secs;
    let track = rc(p(24), y, w - p(48) - p(70), p(24));
    let mid = track.top + p(12);
    let frac = dur_index(nd) as f64 / (DURS.len() - 1) as f64;
    let x = track.left + ((track.right - track.left) as f64 * frac) as i32;
    fill(dc, rc(track.left, mid - p(1), track.right - track.left, p(2)), LINE, p(1));
    fill(dc, rc(track.left, mid - p(1), (x - track.left).max(p(2)), p(2)), if en { ACCENT } else { DIM }, p(1));
    if en {
        let hov = cx.hot(RECT { left: track.left - p(8), top: track.top - p(6), right: track.right + p(8), bottom: track.bottom + p(6) }, Act::Dur);
        let k = if hov { p(14) } else { p(12) };
        fillc(dc, rc(x - k / 2, mid - k / 2, k, k), ACCENT, k);
    } else { cx.hits.push((track, Act::None)); fillc(dc, rc(x - p(6), mid - p(6), p(12), p(12)), DIM, p(12)); }
    ST.with(|s| if let Some(s) = s.borrow_mut().as_mut() { s.dur_rect = track; });
    text(dc, &fmt_time(nd as f64), rc(w - p(24) - p(62), track.top, p(62), p(24)), if nd != cfg.duration_secs { ACCENT } else { TXT }, f.small, R);
    y += p(40);
    fill(dc, rc(p(24), y, w - p(48), 1), LINE, 0);
    y += p(14);

    // output format
    text(dc, tr("出力フォーマット"), rc(p(24), y, w - p(48), p(26)), TXT, f.head, L);
    y += p(60);
    let cur = PRESETS.iter().position(|(_, fps, br)| pending.fps == *fps && pending.bitrate_mbps == *br);
    let qual = match cur { Some(i) => tr(PRESETS[i].0).to_string(), None => tr("カスタム").to_string() };
    let qold = PRESETS.iter().position(|(_, fps, br)| cfg.fps == *fps && cfg.bitrate_mbps == *br);
    stepper_row(cx, w, y, tr("クオリティ"), &qual, cur != qold, en, Act::PresetStep(-1), Act::PresetStep(1)); y += p(46);
    for (label, s) in [(tr("フレームレート"), Setting::Fps), ("Codec", Setting::Codec), (tr("ビットレート (Mbps)"), Setting::Bitrate)] {
        let (nv, ov) = (value_text(pending, s, st), value_text(cfg, s, st));
        stepper_row(cx, w, y, label, &nv, nv != ov, en, Act::Step(s, -1), Act::Step(s, 1)); y += p(46);
    }
    if nmon() > 1 {
        let (nv, ov) = (value_text(pending, Setting::Monitor, st), value_text(cfg, Setting::Monitor, st));
        stepper_row(cx, w, y, tr("録画するモニター"), &nv, nv != ov, en, Act::Step(Setting::Monitor, -1), Act::Step(Setting::Monitor, 1)); y += p(46);
    }
    y += p(6);
    if !en { note(cx, w, y, tr("録画中はこれらの設定を変更できません"), AMBER); }

    let by = h - p(24) - p(48);
    let ar = rc(p(24), by, w - p(48), p(48));
    let can = dirty && en;
    if can { cx.button(ar, ACCENT, p(14), Act::Apply); } else { fill(dc, ar, CARD, p(14)); cx.hits.push((ar, Act::None)); }
    text(dc, if dirty { tr("適用する (バッファはリセット)") } else { tr("変更なし") }, ar, if can { ONACC } else { DIM }, f.head, C);
}

fn days_from_civil(y: i32, m: u32, d: u32) -> i64 {
    let y = (if m <= 2 { y - 1 } else { y }) as i64;
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// (day number, heading) of a file, from the timestamp in its name ("..._2026-12-05_01-58-24.ext").
fn group_of(name: &str) -> (i64, String) {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    let stem = name.rsplit_once('.').map_or(name, |x| x.0);
    if stem.len() >= 19 && stem.is_char_boundary(stem.len() - 19) {
        let t = &stem[stem.len() - 19..];
        let b = t.as_bytes();
        if b[4] == b'-' && b[7] == b'-' && b[10] == b'_' {
            if let (Ok(y), Ok(m), Ok(d)) = (t[0..4].parse::<i32>(), t[5..7].parse::<u32>(), t[8..10].parse::<u32>()) {
                let day = days_from_civil(y, m, d);
                let n = unsafe { GetLocalTime() };
                let today = days_from_civil(n.wYear as i32, n.wMonth as u32, n.wDay as u32);
                let wd = [tr("日"), tr("月"), tr("火"), tr("水"), tr("木"), tr("金"), tr("土")][(day + 4).rem_euclid(7) as usize];
                let label = match today - day { 0 => tr("今日").to_string(), 1 => tr("昨日").to_string(), _ => trf("{}月{}日 {}曜日", &[&m.to_string(), &d.to_string(), tr(wd)]) };
                return (day, label);
            }
        }
    }
    (i64::MIN, tr("その他").to_string())
}

fn parent(v: View) -> View {
    match v { View::Shortcuts | View::Notify | View::Audio | View::Behavior | View::Video | View::Files => View::Settings, _ => View::Home }
}

fn refresh_usage() {
    let cfg = engine::get().cfg.lock().unwrap().clone();
    let u = (library::total_size(&cfg), library::disk_free(&cfg.output_dir()));
    ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() { st.usage = u; });
}

static DIR_CHOSEN: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);
const WM_DIR: u32 = WM_APP + 31;

/// Folder picker on its own STA thread; the result comes back to the overlay as WM_DIR.
fn choose_dir(owner: isize) {
    std::thread::spawn(move || unsafe {
        use windows::Win32::System::Com::*;
        use windows::Win32::UI::Shell::*;
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let r: windows::core::Result<PathBuf> = (|| {
            let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            dlg.SetOptions(dlg.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
            dlg.SetTitle(PCWSTR(wide(tr("保存先フォルダを選択")).as_ptr()))?;
            dlg.Show(Some(HWND(owner as *mut _)))?;
            let item = dlg.GetResult()?;
            let name = item.GetDisplayName(SIGDN_FILESYSPATH)?;
            let s = name.to_string().unwrap_or_default();
            CoTaskMemFree(Some(name.0 as *const _));
            Ok(PathBuf::from(s))
        })();
        if let Ok(p) = r {
            if !p.as_os_str().is_empty() { *DIR_CHOSEN.lock().unwrap() = Some(p); let _ = PostMessageW(Some(HWND(owner as *mut _)), WM_DIR, WPARAM(0), LPARAM(0)); }
        }
    });
}

fn apply_chosen_dir() {
    let Some(p) = DIR_CHOSEN.lock().unwrap().take() else { return };
    let s = p.to_string_lossy().into_owned();
    both(|c| c.output_dir_raw = s.clone());
    refresh_usage();
    rescan();
    set_msg(tr("保存先を変更しました"), true);
}

unsafe fn draw_settings(cx: &mut Ctx, w: i32) {
    let p = cx.p; let dc = cx.dc; let pad = p(20);
    let mut y = p(56);
    for (icon, title, act) in [('\u{E765}', tr("ショートカット"), View::Shortcuts), ('\u{E7ED}', tr("通知"), View::Notify)] {
        list_row(cx, w, y, icon, title, "", Rt::Chev, Act::Tab(act), true);
        y += p(56);
    }
    fill(dc, rc(pad, y + p(4), w - 2 * pad, 1), LINE, 0);
    y += p(14);
    for (icon, title, act) in [('\u{E767}', tr("オーディオ"), View::Audio), ('\u{E714}', tr("ビデオのキャプチャ"), View::Video), ('\u{E838}', tr("ファイルと空きディスク領域"), View::Files), ('\u{E713}', tr("動作"), View::Behavior)] {
        list_row(cx, w, y, icon, title, "", Rt::Chev, Act::Tab(act), true);
        y += p(56);
    }
    fill(dc, rc(pad, y + p(4), w - 2 * pad, 1), LINE, 0);
    y += p(14);
    list_row(cx, w, y, '\u{E7C3}', tr("ログを開く"), "", Rt::None, Act::Log, true);
    y += p(56);
    list_row(cx, w, y, '\u{E7E8}', tr("LightReplay を終了"), "", Rt::None, Act::Quit, true);
}

unsafe fn key_box(cx: &mut Ctx, w: i32, y: i32, label: &str, key: &str, capturing: bool, act: Act) {
    let p = cx.p; let dc = cx.dc; let f = cx.f;
    let rh = p(56);
    text(dc, label, rc(p(24), y, w - p(24) - p(190) - p(16), rh), TXT, f.norm, L);
    let r = rc(w - p(24) - p(150), y + (rh - p(36)) / 2, p(150), p(36));
    let hov = cx.hot(r, act);
    fill(dc, r, if hov { HOVER } else { CARD2 }, p(3));
    if capturing { outline(dc, r, ACCENT, p(3)); }
    text(dc, if capturing { tr("キーを押してください…") } else if key.is_empty() { tr("なし") } else { key }, r, if capturing { ACCENT } else if key.is_empty() { DIM } else { TXT }, f.small, C);
}

unsafe fn draw_shortcuts(cx: &mut Ctx, w: i32, h: i32, top: i32, cfg: &Config) {
    let p = cx.p; let f = cx.f;
    let (capture, msg) = ST.with(|s| { let b = s.borrow(); let s = b.as_ref().unwrap(); (s.capture, s.msg.clone()) });
    let mut y = top - p(20);
    // (section, [hotkey index])
    for (sec, ids) in [(tr("全般"), &[1usize][..]), (tr("録画する"), &[2, 3, 0][..]), (tr("キャプチャ"), &[4][..]), (tr("統計情報モニター"), &[5][..])] {
        section(cx, y, sec); y += p(28);
        for &i in ids {
            key_box(cx, w, y, tr(HK_LABELS[i]), &hk_ref(cfg, i).text, capture == Some(i), Act::Hotkey(i));
            y += p(56);
        }
        y += p(6);
    }
    if !msg.0.is_empty() { text(cx.dc, &msg.0, rc(p(24), y, w - p(48), p(22)), if msg.1 { ACCENT } else { RED }, f.small, LE); y += p(26); }
    text(cx.dc, tr("クリック → 新しいキーを押す ・ Esc: キャンセル ・ Del: 解除"), rc(p(24), y, w - p(48), p(22)), DIM, f.small, LE);
    y += p(30);
    let rr = rc(p(24), y, w - p(48), p(40));
    cx.button(rr, CARD2, p(4), Act::ResetHotkeys);
    mdl(cx.dc, '\u{E777}', rc(rr.left + p(12), rr.top, p(30), p(40)), TXT, p(16));
    text(cx.dc, tr("初期設定にリセットします"), rr, TXT, f.small, C);
}

unsafe fn draw_notify(cx: &mut Ctx, w: i32, top: i32, cfg: &Config) {
    let p = cx.p; let dc = cx.dc;
    let mut y = top - p(20);
    y += title_switch(cx, w, y, tr("通知を表示"), tr("オフにしてすべての通知を一度に無効化"), cfg.notify, Act::Opt(Opt::Notify));
    fill(dc, rc(p(24), y + p(4), w - p(48), 1), LINE, 0);
    y += p(14);
    let en = cfg.notify;
    section(cx, y, tr("ギャラリー")); y += p(26);
    check_row(cx, w, y, tr("録画が保存されました"), cfg.n_rec_saved, Act::Opt(Opt::NRecSaved), en); y += p(42);
    check_row(cx, w, y, tr("インスタント リプレイが保存されました"), cfg.n_rep_saved, Act::Opt(Opt::NRepSaved), en); y += p(42);
    check_row(cx, w, y, tr("スクリーンショットが保存されました"), cfg.n_shot_saved, Act::Opt(Opt::NShotSaved), en); y += p(42);
    y += p(8);
    section(cx, y, tr("録画およびインスタント リプレイ")); y += p(26);
    check_row(cx, w, y, tr("インスタント リプレイがオン/オフです"), cfg.n_rep_toggle, Act::Opt(Opt::NRepToggle), en); y += p(42);
    check_row(cx, w, y, tr("録画を開始しました"), cfg.n_rec_start, Act::Opt(Opt::NRecStart), en); y += p(50);
}

unsafe fn draw_audio(cx: &mut Ctx, w: i32, top: i32, cfg: &Config, pending: &Config) {
    let p = cx.p; let dc = cx.dc;
    let mics = ST.with(|s| s.borrow().as_ref().map(|s| s.mics.clone()).unwrap_or_default());
    let mut y = top - p(20);
    y += title_switch(cx, w, y, tr("システム サウンド"), "", pending.audio_system, Act::Step(Setting::SysAudio, 1));
    y += p(6);
    y += slider_row(cx, w, y, tr("音量"), cfg.sys_vol, &pct(cfg.sys_vol), Act::Slide(Sl::SysVol)) + p(6);
    fill(dc, rc(p(24), y, w - p(48), 1), LINE, 0);
    y += p(10);
    y += title_switch(cx, w, y, tr("マイク"), "", pending.audio_mic, Act::Step(Setting::Mic, 1));
    y += p(6);
    text(dc, tr("ソース"), rc(p(24), y, w - p(48), p(26)), TXT, cx.f.norm, L); y += p(30);
    let cur = if cfg.mic_dev.is_empty() { tr("既定のデバイス").to_string() } else { mics.iter().find(|m| m.0 == cfg.mic_dev).map(|m| m.1.clone()).unwrap_or_else(|| tr("(見つかりません) 既定のデバイスを使用").to_string()) };
    let mic_open = ST.with(|s| s.borrow().as_ref().map_or(false, |s| s.mic_open));
    dropdown(cx, w, y, &cur, Act::MicMenu); y += p(46);
    if mic_open {
        let mut opts: Vec<(String, String)> = vec![(String::new(), tr("既定のデバイス").to_string())];
        opts.extend(mics.iter().cloned());
        let lh = p(38);
        let box_ = rc(p(24), y, w - p(48), lh * opts.len() as i32 + p(8));
        fill(dc, box_, CARD, p(3));
        outline(dc, box_, LINE, p(3));
        for (i, (id, name)) in opts.iter().enumerate() {
            let r = rc(p(26), y + p(4) + i as i32 * lh, w - p(52), lh);
            if cx.hot(r, Act::MicPick(i)) { fill(dc, r, HOVER, p(3)); }
            let sel = *id == cfg.mic_dev;
            if sel { mdl(dc, '\u{E73E}', rc(r.left + p(6), r.top, p(26), lh), ACCENT, p(13)); }
            text(dc, name, rc(r.left + p(36), r.top, r.right - r.left - p(44), lh), if sel { ACCENT } else { TXT }, cx.f.small, LE);
        }
        y += box_.bottom - box_.top + p(8);
    } else { y += p(6); }
    y += slider_row(cx, w, y, tr("音量"), cfg.mic_vol, &pct(cfg.mic_vol), Act::Slide(Sl::MicVol)) + p(8);
    y += slider_row(cx, w, y, tr("ブースト"), cfg.mic_boost, &pct(cfg.mic_boost), Act::Slide(Sl::MicBoost)) + p(10);
    fill(dc, rc(p(24), y, w - p(48), 1), LINE, 0);
    y += p(14);
    let dirty = cfg.audio_system != pending.audio_system || cfg.audio_mic != pending.audio_mic;
    mdl(dc, '\u{E946}', rc(p(20), y, p(24), p(24)), DIM, p(15));
    text(dc, if dirty { tr("オーバーレイを閉じると、オン/オフの変更が反映されます") } else { tr("マイクの音声は別トラックで保存されます。音量とブーストはすぐ反映") }, rc(p(52), y, w - p(72), p(24)), if dirty { AMBER } else { DIM }, cx.f.small, LE);
}

unsafe fn draw_behavior(cx: &mut Ctx, w: i32, top: i32, cfg: &Config, pending: &Config) {
    let p = cx.p;
    let autostart = ST.with(|s| s.borrow().as_ref().map_or(false, |s| s.autostart));
    let mut y = top - p(20);
    y += title_switch(cx, w, y, tr("PC 起動時に自動起動"), "", autostart, Act::Opt(Opt::Autostart));
    y += title_switch(cx, w, y, tr("起動時にバックグラウンドで起動"), "", cfg.bg_start, Act::Opt(Opt::BgStart));
    y += title_switch(cx, w, y, tr("ゲーム (フルスクリーン) 検出で自動 ON/OFF"), "", cfg.game_detect, Act::Opt(Opt::GameDetect));
    y += title_switch(cx, w, y, tr("スクショをクリップボードにもコピー"), "", cfg.shot_clip, Act::Opt(Opt::ShotClip));
    y += title_switch(cx, w, y, tr("ファイル名にゲーム名を入れる"), "", cfg.name_game, Act::Opt(Opt::NameGame));
    y += title_switch(cx, w, y, tr("リプレイのバッファをディスク (OSキャッシュ) に置く"), tr("オフにするとメモリに置きます。変更はオーバーレイを閉じると反映"), pending.ring_disk, Act::Step(Setting::Storage, 1));
    y += p(6);
    stepper_row(cx, w, y, "Language / 言語", crate::i18n::LANGS[crate::i18n::index()].1, false, true, Act::Opt(Opt::Lang(-1)), Act::Opt(Opt::Lang(1)));
    y += p(46);
    stepper_row(cx, w, y, tr("保存後の追加録画"), &(if cfg.post_roll == 0 { tr("なし").to_string() } else { trf("+{} 秒", &[&cfg.post_roll.to_string()]) }), false, true, Act::Opt(Opt::PostRoll(-1)), Act::Opt(Opt::PostRoll(1)));
}

unsafe fn path_row(cx: &mut Ctx, w: i32, y: i32, title: &str, path: &str, act: Act) -> i32 {
    let p = cx.p; let dc = cx.dc; let f = cx.f;
    let rh = p(64);
    let r = rc(0, y, w, rh);
    if cx.hot(r, act) { fill(dc, r, HOVER, 0); }
    text(dc, title, rc(p(24), y + p(8), w - p(100), p(26)), TXT, f.norm, LE);
    text(dc, path, rc(p(24), y + p(34), w - p(100), p(22)), DIM, f.small, LP);
    mdl(dc, '\u{E838}', rc(w - p(60), y + p(12), p(36), p(40)), TXT, p(18));
    rh
}

unsafe fn draw_files(cx: &mut Ctx, w: i32, top: i32, cfg: &Config) {
    let p = cx.p; let dc = cx.dc; let f = cx.f;
    let (usage, msg) = ST.with(|s| { let b = s.borrow(); let s = b.as_ref().unwrap(); (s.usage, s.msg.clone()) });
    let mut y = top - p(20);
    y += title_switch(cx, w, y, tr("ディスク スペースの制限"), tr("古い動画・スクリーンショットから自動削除して容量を制限"), cfg.max_gb > 0, Act::Opt(Opt::MaxGbToggle));
    if cfg.max_gb > 0 {
        stepper_row(cx, w, y, tr("容量の上限"), &format!("{} GB", cfg.max_gb), false, true, Act::Opt(Opt::MaxGb(-1)), Act::Opt(Opt::MaxGb(1)));
        y += p(46);
    }
    y += p(6);
    let tmp = std::env::temp_dir();
    y += path_row(cx, w, y, tr("一時ファイルの場所"), &tmp.to_string_lossy(), Act::OpenTemp);
    y += path_row(cx, w, y, tr("ギャラリー ロケーション"), &cfg.output_dir().to_string_lossy(), Act::ChooseDir);
    y += p(4);
    let gap = p(8);
    let bw = (w - p(48) - gap) / 2;
    for (i, (lb, a)) in [(tr("フォルダを開く"), Act::Folder), (tr("既定の場所に戻す"), Act::ResetDir)].into_iter().enumerate() {
        let r = rc(p(24) + i as i32 * (bw + gap), y, bw, p(38));
        cx.button(r, CARD2, p(4), a);
        text(dc, lb, r, TXT, f.small, C);
    }
    y += p(52);
    if !msg.0.is_empty() { text(dc, &msg.0, rc(p(24), y, w - p(48), p(22)), if msg.1 { ACCENT } else { RED }, f.small, LE); y += p(28); }
    section(cx, y, tr("ストレージ")); y += p(26);
    text(dc, &trf("使用 {}  ・  空き {}", &[&library::size_text(usage.0), &library::size_text(usage.1)]), rc(p(24), y, w - p(48), p(24)), TXT, f.small, L);
    y += p(32);
    note(cx, w, y, tr("保存先を変えても、既存のファイルは移動しません"), DIM);
}

unsafe fn draw_library(cx: &mut Ctx, w: i32, h: i32, _top: i32, hwnd: HWND, cfg: &Config) {
    let p = cx.p; let dc = cx.dc; let f = cx.f; let pad = p(20);
    let (filter, vis, selected, vscroll, confirm, note) = ST.with(|s| { let b = s.borrow(); let s = b.as_ref().unwrap();
        let v: Vec<(usize, Item)> = s.items.iter().enumerate().filter(|(_, i)| match s.filter { Filter::All => true, Filter::Video => i.video, Filter::Photo => !i.video }).map(|(k, i)| (k, i.clone())).collect();
        (s.filter, v, s.selected.clone(), s.vscroll, s.confirm.clone(), s.msg.clone()) });
    let total = ST.with(|s| s.borrow().as_ref().map_or(0, |s| s.items.len()));
    for (i, (label, fl)) in [(tr("すべて"), Filter::All), (tr("動画"), Filter::Video), (tr("写真"), Filter::Photo)].into_iter().enumerate() {
        let r = rc(pad + i as i32 * p(72), p(66), p(64), p(30));
        let hov = cx.hot(r, Act::Filter(fl));
        fill(dc, r, if filter == fl { rgb(40, 58, 14) } else if hov { HOVER } else { CARD }, p(4));
        text(dc, label, r, if filter == fl { ACCENT } else { TXT }, f.small, C);
    }
    text(dc, &trf("{} 件", &[&vis.len().to_string()]), rc(w - pad - p(80), p(66), p(80), p(30)), DIM, f.small, R);

    let dh = p(168);
    let dtop = h - p(16) - dh;
    let ltop = p(108);
    let lbot = dtop - p(8);
    cx.clip = rc(0, ltop, w, lbot - ltop);
    let _ = IntersectClipRect(dc, 0, ltop, w, lbot);
    let gap = p(8);
    let tw = (w - 2 * pad - 2 * gap) / 3;
    let th = tw * 9 / 16;
    let y0 = ltop - vscroll;
    let mut y = y0;
    if vis.is_empty() {
        text(dc, if total == 0 { tr("まだ録画やスクリーンショットがありません") } else { tr("該当するファイルがありません") }, rc(pad, ltop, w - 2 * pad, p(80)), DIM, f.norm, C);
    }
    let mut cur: Option<i64> = None;
    let mut col = 0;
    for (k, it) in vis.iter() {
        let (key, label) = group_of(&it.name);
        if cur != Some(key) {
            if col != 0 { y += th + gap; col = 0; }
            cur = Some(key);
            text(dc, &label, rc(pad, y, w - 2 * pad, p(30)), TXT, f.head, L);
            y += p(34);
        }
        let r = rc(pad + col * (tw + gap), y, tw, th);
        let visible = r.bottom > ltop && r.top < lbot;
        if visible { fill(dc, r, CARD, p(2)); draw_thumb(dc, &it.path, r, tw, th, hwnd, f); }
        let hov = cx.hot(r, Act::PlayItem(*k));
        if visible {
            if selected.as_ref() == Some(&it.path) { outline(dc, r, ACCENT, p(2)); } else if hov { outline(dc, r, TXT, p(2)); }
            if it.video { fill(dc, rc(r.left + p(4), r.bottom - p(18), p(22), p(14)), rgb(0, 0, 0), p(2)); text(dc, "▶", rc(r.left + p(4), r.bottom - p(18), p(22), p(14)), TXT, f.small, C); }
        }
        col += 1;
        if col == 3 { col = 0; y += th + gap; }
    }
    if col != 0 { y += th + gap; }
    ST.with(|s| if let Some(s) = s.borrow_mut().as_mut() { s.max_v = ((y - y0) - (lbot - ltop)).max(0); });
    let _ = SelectClipRgn(dc, None);
    cx.clip = rc(0, 0, w, h);

    fill(dc, rc(pad - p(4), dtop, w - 2 * pad + p(8), dh), CARD, p(4));
    let ix = pad + p(8); let iw = w - 2 * pad - p(16);
    let Some((_, it)) = vis.iter().find(|(_, i)| selected.as_ref() == Some(&i.path)).cloned() else {
        text(dc, tr("サムネイルをクリックすると再生します"), rc(pad, dtop, w - 2 * pad, dh), DIM, f.norm, C);
        return;
    };
    text(dc, &format!("{} ・ {}", library::kind_label(&it), library::pretty_time(&it.name)), rc(ix, dtop + p(8), iw, p(24)), TXT, f.head, LE);
    text(dc, &format!("{} ・ {}", library::size_text(it.size), it.name), rc(ix, dtop + p(32), iw, p(20)), DIM, f.small, LE);
    let by = dtop + p(58);
    let g = p(8);
    let bw = (iw - 3 * g) / 4;
    let confirming = confirm.as_ref() == Some(&it.path);
    let btns: [(&str, Act, COLORREF, COLORREF); 4] = [
        (if it.video { tr("▶ 再生") } else { tr("開く") }, Act::Play, ACCENT, ONACC),
        (tr("フォルダ"), Act::Reveal, CARD2, TXT),
        (tr("コピー"), Act::CopyFile, CARD2, TXT),
        (if confirming { tr("本当に?") } else { tr("削除") }, Act::Delete, if confirming { rgb(170, 50, 50) } else { CARD2 }, if confirming { TXT } else { RED }),
    ];
    for (i, (lb, a, bg, fg)) in btns.into_iter().enumerate() {
        let r = rc(ix + i as i32 * (bw + g), by, bw, p(36));
        cx.button(r, bg, p(4), a);
        text(dc, lb, r, fg, f.small, C);
    }
    let vy = by + p(44);
    text(dc, tr("音量"), rc(ix, vy, p(40), p(26)), DIM, f.small, L);
    let vr = rc(ix + p(44), vy + p(2), iw - p(44) - p(40), p(22));
    let vol = cfg.player_volume.min(100);
    slider(cx, vr, vol as f64 / 100.0, Act::Vol, 0);
    text(dc, &format!("{}", vol), rc(vr.right + p(8), vy, p(34), p(26)), TXT, f.small, L);
    ST.with(|s| if let Some(s) = s.borrow_mut().as_mut() { s.vol_rect = vr; });
    if !note.0.is_empty() { text(dc, &note.0, rc(ix, vy + p(26), iw, p(20)), if note.1 { ACCENT } else { RED }, f.small, LE); }
}

unsafe fn draw_thumb(dc: HDC, path: &std::path::Path, box_: RECT, tw: i32, th: i32, hwnd: HWND, f: &Fonts) {
    match library::thumb(path, tw, th, hwnd.0 as isize) {
        Some((hb, bw, bh)) if bw > 0 && bh > 0 => {
            let mem = CreateCompatibleDC(Some(dc));
            let old = SelectObject(mem, hb.into());
            let (bwid, bhei) = (box_.right - box_.left, box_.bottom - box_.top);
            let s = (bwid as f64 / bw as f64).min(bhei as f64 / bh as f64);
            let (dw, dh) = ((bw as f64 * s) as i32, (bh as f64 * s) as i32);
            SetStretchBltMode(dc, HALFTONE);
            let _ = StretchBlt(dc, box_.left + (bwid - dw) / 2, box_.top + (bhei - dh) / 2, dw, dh, Some(mem), 0, 0, bw, bh, SRCCOPY);
            SelectObject(mem, old);
            let _ = DeleteDC(mem);
        }
        Some(_) => text(dc, "—", box_, DIM, f.norm, C),
        None => text(dc, "…", box_, DIM, f.norm, C),
    }
}
