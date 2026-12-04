//! Video player card (NVIDIA-overlay style) with its own volume control (never touches the system volume).
//! Uses the Media Foundation Media Engine (hardware decode + direct render). The window and the
//! engine exist only while a video is being watched.
use crate::engine;
use crate::i18n::{tr, trf};
use crate::library;
use crate::util::{log, wide};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicIsize, Ordering};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::*;

static PL_HWND: AtomicIsize = AtomicIsize::new(0);
const WM_ENGINE: u32 = WM_APP + 30;
const MDL: &str = "Segoe MDL2 Assets";

#[implement(IMFMediaEngineNotify)]
struct Notify { hwnd: isize }
impl IMFMediaEngineNotify_Impl for Notify_Impl {
    fn EventNotify(&self, event: u32, _p1: usize, _p2: u32) -> Result<()> {
        unsafe { let _ = PostMessageW(Some(HWND(self.hwnd as *mut _)), WM_ENGINE, WPARAM(event as usize), LPARAM(0)); }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Drag { None, Seek, Vol }

struct Pl {
    engine: IMFMediaEngine, vid: HWND, ctl: [HWND; 3], volume: u32, drag: Drag, ended: bool,
    list: Vec<PathBuf>, idx: usize, hover: i32, res: (u32, u32), size: u64,
    is_img: bool, bmp: Option<(HBITMAP, i32, i32)>,
}

fn is_image(p: &Path) -> bool { !p.extension().and_then(|s| s.to_str()).map_or(false, |s| s.eq_ignore_ascii_case("mp4")) }

/// Decode a screenshot with WIC into a top-down 32-bit DIB.
unsafe fn load_bitmap(path: &Path) -> Result<(HBITMAP, i32, i32)> {
    use windows::Win32::Graphics::Imaging::*;
    let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
    let wp = wide(&path.to_string_lossy());
    let d = f.CreateDecoderFromFilename(PCWSTR(wp.as_ptr()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)?;
    let fr = d.GetFrame(0)?;
    let conv = f.CreateFormatConverter()?;
    conv.Initialize(&fr, &GUID_WICPixelFormat32bppBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom)?;
    let (mut w, mut h) = (0u32, 0u32);
    conv.GetSize(&mut w, &mut h)?;
    let bmi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w as i32, biHeight: -(h as i32), biPlanes: 1, biBitCount: 32, biCompression: 0, ..Default::default() }, ..Default::default() };
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let bmp = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)?;
    let buf = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
    conv.CopyPixels(std::ptr::null(), w * 4, buf)?;
    Ok((bmp, w as i32, h as i32))
}
thread_local! { static PL: RefCell<Option<Pl>> = const { RefCell::new(None) }; }

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF { COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16) }
const BG: COLORREF = rgb(26, 26, 26);
const FG: COLORREF = rgb(245, 245, 245);
const DIM: COLORREF = rgb(172, 172, 172);
const ACCENT: COLORREF = rgb(118, 185, 0);
const TRACK: COLORREF = rgb(78, 78, 78);
const HOVER: COLORREF = rgb(60, 60, 60);
const RED: COLORREF = rgb(232, 72, 72);

fn sc() -> f32 { unsafe { GetDpiForSystem() as f32 / 96.0 } }
fn p(v: i32) -> i32 { (v as f32 * sc()) as i32 }
fn head_h() -> i32 { p(84) }
fn bar_h() -> i32 { p(76) }

pub fn is_open() -> bool { PL_HWND.load(Ordering::Relaxed) != 0 }

pub fn set_volume(v: u32) {
    PL.with(|pl| if let Some(pl) = pl.borrow_mut().as_mut() { pl.volume = v; unsafe { let _ = pl.engine.SetVolume((v as f64 / 100.0).powi(2)); } });
}

fn fallback_open(path: &Path) {
    let w = wide(&path.to_string_lossy());
    unsafe { ShellExecuteW(None, w!("open"), PCWSTR(w.as_ptr()), None, None, SW_SHOWNORMAL); }
}

pub fn open(path: &Path, volume: u32) {
    if let Err(e) = open_inner(path, volume) { log(&format!("player failed: {e}")); close(); fallback_open(path); }
}

/// Window children that sit above the video: 0 = big play circle, 1 = previous, 2 = next.
unsafe fn make_ctl(parent: HWND, kind: isize, hi: HINSTANCE) -> Result<HWND> {
    let cls = w!("LightReplayPlayerCtl");
    let h = CreateWindowExW(WINDOW_EX_STYLE(0), cls, PCWSTR::null(), WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS, 0, 0, 10, 10, Some(parent), None, Some(hi), None)?;
    SetWindowLongPtrW(h, GWLP_USERDATA, kind);
    Ok(h)
}

fn open_inner(path: &Path, volume: u32) -> Result<()> {
    close();
    unsafe {
        let hi = GetModuleHandleW(None)?;
        let cls = w!("LightReplayPlayer");
        let wc = WNDCLASSEXW { cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(proc), hInstance: hi.into(), lpszClassName: cls,
            hCursor: LoadCursorW(None, IDC_ARROW)?, hbrBackground: HBRUSH::default(), ..Default::default() };
        RegisterClassExW(&wc);
        let cc = WNDCLASSEXW { cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(ctl_proc), hInstance: hi.into(), lpszClassName: w!("LightReplayPlayerCtl"),
            hCursor: LoadCursorW(None, IDC_HAND)?, hbrBackground: HBRUSH::default(), ..Default::default() };
        RegisterClassExW(&cc);

        // Card geometry: to the right of the overlay sidebar (like NVIDIA's), vertically centred.
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(mon, &mut mi);
        let r = mi.rcMonitor;
        let left = if crate::overlay::is_open() { r.left + p(536) } else { r.left + p(80) };
        let (x, y) = (left, r.top + p(96).min((r.bottom - r.top) / 8));
        let (cw, ch) = (((r.right - p(58)) - left).max(p(640)), ((r.bottom - r.top) - 2 * p(96)).max(p(420)));
        let hwnd = CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW, cls, w!("LightReplay Player"), WS_POPUP | WS_CLIPCHILDREN, x, y, cw, ch, None, None, Some(hi.into()), None)?;
        PL_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
        if std::env::var_os("LR_NO_EXCLUDE").is_none() { let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE); }
        let rgn = CreateRoundRectRgn(0, 0, cw + 1, ch + 1, p(24), p(24));
        SetWindowRgn(hwnd, Some(rgn), true);
        let vid = CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), PCWSTR::null(), WS_CHILD | WS_VISIBLE | WS_CLIPSIBLINGS, 0, head_h(), cw, ch - head_h() - bar_h(), Some(hwnd), None, Some(hi.into()), None)?;
        let ctl = [make_ctl(hwnd, 0, hi.into())?, make_ctl(hwnd, 1, hi.into())?, make_ctl(hwnd, 2, hi.into())?];

        let factory: IMFMediaEngineClassFactory = CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
        let mut attr: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attr, 3)?;
        let attr = attr.unwrap();
        let notify: IMFMediaEngineNotify = Notify { hwnd: hwnd.0 as isize }.into();
        attr.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
        attr.SetUINT64(&MF_MEDIA_ENGINE_PLAYBACK_HWND, vid.0 as u64)?;
        let engine = factory.CreateInstance(0, &attr)?;
        engine.SetVolume((volume as f64 / 100.0).powi(2))?;

        // sibling videos for the < > buttons: newest first, same order as the gallery
        let cfg = engine::get().cfg.lock().unwrap().clone();
        let is_img = is_image(path);
        let list: Vec<PathBuf> = library::scan(&cfg).into_iter().filter(|i| i.video != is_img).map(|i| i.path).collect();
        let idx = list.iter().position(|q| q == path).unwrap_or(0);
        let list = if list.iter().any(|q| q == path) { list } else { vec![path.to_path_buf()] };
        PL.with(|pl| *pl.borrow_mut() = Some(Pl { engine: engine.clone(), vid, ctl, volume, drag: Drag::None, ended: false, list, idx, hover: -1, res: (0, 0), size: 0, is_img, bmp: None }));
        load_current();
        layout(hwnd);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        SetTimer(Some(hwnd), 1, 200, None);
    }
    Ok(())
}

fn load_current() {
    PL.with(|pl| {
        let mut b = pl.borrow_mut();
        let Some(pl) = b.as_mut() else { return };
        let path = pl.list[pl.idx].clone();
        pl.size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        pl.res = (0, 0); pl.ended = false;
        if pl.is_img {
            unsafe {
                if let Some((b, _, _)) = pl.bmp.take() { let _ = DeleteObject(b.into()); }
                match load_bitmap(&path) { Ok((b, w, h)) => { pl.bmp = Some((b, w, h)); pl.res = (w as u32, h as u32); } Err(e) => log(&format!("image load failed: {e}")) }
            }
            return;
        }
        unsafe {
            let url = BSTR::from(path.to_string_lossy().as_ref());
            let _ = pl.engine.SetSource(&url);
            let _ = pl.engine.Load();
            let _ = pl.engine.Play();
        }
    });
}

fn nav(d: i32) {
    let moved = PL.with(|pl| {
        let mut b = pl.borrow_mut();
        let Some(pl) = b.as_mut() else { return false };
        let n = pl.list.len() as i32;
        let ni = pl.idx as i32 + d;
        if n <= 1 || ni < 0 || ni >= n { return false; }
        pl.idx = ni as usize; true
    });
    if moved { load_current(); }
}

pub fn close() {
    let h = PL_HWND.load(Ordering::Relaxed);
    if h != 0 { unsafe { let _ = DestroyWindow(HWND(h as *mut _)); } }
}

fn cur_path() -> Option<PathBuf> { PL.with(|pl| pl.borrow().as_ref().map(|pl| pl.list[pl.idx].clone())) }

fn delete_current() {
    let Some(path) = cur_path() else { return };
    let owner = HWND(PL_HWND.load(Ordering::Relaxed) as *mut _);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let what = if is_image(&path) { tr("この画像") } else { tr("この動画") };
    let msg = wide(&trf("{}を削除しますか？\n{}\n\n(ごみ箱に移動します)", &[tr(what), &name]));
    let r = unsafe { MessageBoxW(Some(owner), PCWSTR(msg.as_ptr()), PCWSTR(wide(tr("削除の確認")).as_ptr()), MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2 | MB_TOPMOST) };
    if r != IDYES { return; }
    library::delete_to_recycle(&path);
    let empty = PL.with(|pl| {
        let mut b = pl.borrow_mut();
        let Some(pl) = b.as_mut() else { return true };
        pl.list.remove(pl.idx);
        if pl.list.is_empty() { return true; }
        if pl.idx >= pl.list.len() { pl.idx = pl.list.len() - 1; }
        false
    });
    if empty { close(); } else { load_current(); }
}

fn reveal_current() {
    if let Some(path) = cur_path() {
        let arg = wide(&format!("/select,\"{}\"", path.to_string_lossy()));
        unsafe { ShellExecuteW(None, w!("open"), w!("explorer.exe"), PCWSTR(arg.as_ptr()), None, SW_SHOWNORMAL); }
    }
}

struct Geo { close: RECT, play: RECT, seek: RECT, time: RECT, spk: RECT, vol: RECT, folder: RECT, trash: RECT, bar_top: i32 }
fn geo(w: i32, h: i32) -> Geo {
    let top = h - bar_h();
    let cy = top + bar_h() / 2;
    let sq = |cx: i32, cy: i32, r: i32| RECT { left: cx - r, top: cy - r, right: cx + r, bottom: cy + r };
    Geo {
        close: sq(w - p(34), p(34), p(18)),
        play: sq(p(42), cy, p(18)),
        seek: RECT { left: p(84), top: cy - p(10), right: w - p(450), bottom: cy + p(10) },
        time: RECT { left: w - p(432), top: cy - p(12), right: w - p(320), bottom: cy + p(12) },
        spk: sq(w - p(286), cy, p(18)),
        vol: RECT { left: w - p(254), top: cy - p(10), right: w - p(166), bottom: cy + p(10) },
        folder: sq(w - p(86), cy, p(20)),
        trash: sq(w - p(40), cy, p(20)),
        bar_top: top,
    }
}
fn inside(r: &RECT, x: i32, y: i32, pad: i32) -> bool { x >= r.left - pad && x < r.right + pad && y >= r.top - pad && y < r.bottom + pad }
fn frac(r: &RECT, x: i32) -> f64 { ((x - r.left) as f64 / (r.right - r.left).max(1) as f64).clamp(0.0, 1.0) }

fn layout(hwnd: HWND) {
    unsafe {
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        let vh = rc.bottom - head_h() - bar_h();
        PL.with(|pl| if let Some(pl) = pl.borrow().as_ref() {
            if pl.is_img {
                let _ = ShowWindow(pl.vid, SW_HIDE);
                let _ = ShowWindow(pl.ctl[0], SW_HIDE);
                let mid = head_h() + vh / 2;
                let a = p(48);
                place_circle(pl.ctl[1], p(30), mid - a / 2, a);
                place_circle(pl.ctl[2], rc.right - p(30) - a, mid - a / 2, a);
                let multi = pl.list.len() > 1;
                let _ = ShowWindow(pl.ctl[1], if multi && pl.idx > 0 { SW_SHOW } else { SW_HIDE });
                let _ = ShowWindow(pl.ctl[2], if multi && pl.idx + 1 < pl.list.len() { SW_SHOW } else { SW_HIDE });
                return;
            }
            let (mut vw, mut vhh) = (0u32, 0u32);
            if pl.engine.GetNativeVideoSize(Some(&mut vw), Some(&mut vhh)).is_ok() && vw > 0 && vhh > 0 {
                // the video window is exactly the picture, so no white bars: the dark card shows around it
                let s = (rc.right as f64 / vw as f64).min(vh as f64 / vhh as f64);
                let (dw, dh) = (((vw as f64 * s) as i32).max(2), ((vhh as f64 * s) as i32).max(2));
                let _ = MoveWindow(pl.vid, (rc.right - dw) / 2, head_h() + (vh - dh) / 2, dw, dh, true);
                let dst = RECT { left: 0, top: 0, right: dw, bottom: dh };
                if let Ok(ex) = pl.engine.cast::<IMFMediaEngineEx>() { let _ = ex.UpdateVideoStream(None, Some(&dst), None); }
            } else {
                let _ = MoveWindow(pl.vid, 0, head_h(), rc.right, vh, true);
            }
            let mid = head_h() + vh / 2;
            let d = p(70);
            place_circle(pl.ctl[0], rc.right / 2 - d / 2, mid - d / 2, d);
            let a = p(48);
            place_circle(pl.ctl[1], p(30), mid - a / 2, a);
            place_circle(pl.ctl[2], rc.right - p(30) - a, mid - a / 2, a);
            let multi = pl.list.len() > 1;
            let _ = ShowWindow(pl.ctl[1], if multi && pl.idx > 0 { SW_SHOW } else { SW_HIDE });
            let _ = ShowWindow(pl.ctl[2], if multi && pl.idx + 1 < pl.list.len() { SW_SHOW } else { SW_HIDE });
            let playing = !pl.engine.IsPaused().as_bool() && !pl.ended;
            let _ = ShowWindow(pl.ctl[0], if playing { SW_HIDE } else { SW_SHOW });
        });
    }
}

unsafe fn place_circle(h: HWND, x: i32, y: i32, d: i32) {
    let _ = SetWindowPos(h, Some(HWND_TOP), x, y, d, d, SWP_NOACTIVATE);
    let rgn = CreateEllipticRgn(0, 0, d + 1, d + 1);
    SetWindowRgn(h, Some(rgn), true);
}

fn fmt(t: f64) -> String { let t = if t.is_finite() { t as u64 } else { 0 }; format!("{:02}:{:02}", t / 60, t % 60) }

unsafe fn mk_font(px: i32, weight: i32, face: &str) -> HFONT {
    CreateFontW(-px, 0, 0, 0, weight, 0, 0, 0, FONT_CHARSET(1), FONT_OUTPUT_PRECISION(0), FONT_CLIP_PRECISION(0), FONT_QUALITY(5), 0, PCWSTR(wide(face).as_ptr()))
}
unsafe fn draw_text(dc: HDC, s: &str, r: RECT, c: COLORREF, f: HFONT, fl: DRAW_TEXT_FORMAT) {
    if s.is_empty() { return; }
    let mut v: Vec<u16> = s.encode_utf16().collect();
    let of = SelectObject(dc, f.into());
    SetTextColor(dc, c); SetBkMode(dc, TRANSPARENT);
    let mut rr = r;
    DrawTextW(dc, &mut v, &mut rr, DRAW_TEXT_FORMAT(fl.0 | DT_SINGLELINE.0 | DT_NOPREFIX.0 | DT_END_ELLIPSIS.0));
    SelectObject(dc, of);
}
unsafe fn glyph(dc: HDC, g: char, r: RECT, c: COLORREF, px: i32) {
    let f = mk_font(px, 400, MDL);
    let mut b = [0u16; 2];
    let n = g.encode_utf16(&mut b).len();
    let of = SelectObject(dc, f.into());
    SetTextColor(dc, c); SetBkMode(dc, TRANSPARENT);
    let mut rr = r;
    DrawTextW(dc, &mut b[..n], &mut rr, DRAW_TEXT_FORMAT(DT_CENTER.0 | DT_VCENTER.0 | DT_SINGLELINE.0 | DT_NOPREFIX.0));
    SelectObject(dc, of);
    let _ = DeleteObject(f.into());
}
unsafe fn fill_rect(dc: HDC, r: RECT, c: COLORREF) { let b = CreateSolidBrush(c); FillRect(dc, &r, b); let _ = DeleteObject(b.into()); }
unsafe fn fill_round(dc: HDC, r: RECT, c: COLORREF, rad: i32) {
    let b = CreateSolidBrush(c); let pen = CreatePen(PS_NULL, 0, COLORREF(0));
    let o1 = SelectObject(dc, b.into()); let o2 = SelectObject(dc, pen.into());
    let _ = RoundRect(dc, r.left, r.top, r.right, r.bottom, rad, rad);
    SelectObject(dc, o1); SelectObject(dc, o2); let _ = DeleteObject(b.into()); let _ = DeleteObject(pen.into());
}
unsafe fn circle(dc: HDC, cx: i32, cy: i32, r: i32, c: COLORREF) { fill_round(dc, RECT { left: cx - r, top: cy - r, right: cx + r, bottom: cy + r }, c, r * 2); }

unsafe fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    let _ = GetClientRect(hwnd, &mut rc);
    let (w, h) = (rc.right, rc.bottom);
    let g = geo(w, h);
    let mem = CreateCompatibleDC(Some(hdc));
    let bmp = CreateCompatibleBitmap(hdc, w, h);
    let old = SelectObject(mem, bmp.into());
    fill_rect(mem, rc, BG);
    PL.with(|pl| {
        let b = pl.borrow();
        let Some(pl) = b.as_ref() else { return };
        let (cur, dur) = (pl.engine.GetCurrentTime(), pl.engine.GetDuration());
        let paused = pl.engine.IsPaused().as_bool();
        let path = &pl.list[pl.idx];
        let fname = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let game = library::game_of(&fname);
        let title = if !game.is_empty() { game } else if fname.starts_with("Replay_") { tr("リプレイ").to_string() } else if fname.starts_with("Rec_") { tr("録画").to_string() } else if pl.is_img { tr("スクリーンショット").to_string() } else { "LightReplay".to_string() };
        // header
        glyph(mem, '\u{E714}', RECT { left: p(20), top: p(18), right: p(50), bottom: p(46) }, FG, p(20));
        draw_text(mem, &title, RECT { left: p(58), top: p(16), right: w - p(420), bottom: p(46) }, FG, mk_font(p(19), 600, "Yu Gothic UI"), DT_LEFT | DT_VCENTER);
        draw_text(mem, &fname, RECT { left: p(24), top: p(52), right: w - p(420), bottom: p(76) }, FG, mk_font(p(15), 400, "Yu Gothic UI"), DT_LEFT | DT_VCENTER);
        let info = if pl.res.0 > 0 { format!("{}x{}   |   {:.2} MB", pl.res.0, pl.res.1, pl.size as f64 / 1_048_576.0) } else { format!("{:.2} MB", pl.size as f64 / 1_048_576.0) };
        draw_text(mem, &info, RECT { left: w - p(420), top: p(52), right: w - p(24), bottom: p(76) }, FG, mk_font(p(15), 400, "Yu Gothic UI"), DT_RIGHT | DT_VCENTER);
        let hov = |id: i32| pl.hover == id;
        if hov(0) { circle(mem, (g.close.left + g.close.right) / 2, (g.close.top + g.close.bottom) / 2, p(18), HOVER); }
        glyph(mem, '\u{E711}', g.close, FG, p(18));
        if pl.is_img {
            if let Some((hb, iw, ih)) = pl.bmp {
                let vh = h - head_h() - bar_h();
                let s = (w as f64 / iw as f64).min(vh as f64 / ih as f64);
                let (dw, dh) = (((iw as f64 * s) as i32).max(2), ((ih as f64 * s) as i32).max(2));
                let src = CreateCompatibleDC(Some(mem));
                let o = SelectObject(src, hb.into());
                SetStretchBltMode(mem, HALFTONE);
                let _ = SetBrushOrgEx(mem, 0, 0, None);
                let _ = StretchBlt(mem, (w - dw) / 2, head_h() + (vh - dh) / 2, dw, dh, Some(src), 0, 0, iw, ih, SRCCOPY);
                SelectObject(src, o); let _ = DeleteDC(src);
            }
            glyph(mem, '\u{E838}', g.folder, if pl.hover == 2 { ACCENT } else { FG }, p(22));
            glyph(mem, '\u{E74D}', g.trash, if pl.hover == 3 { RED } else { FG }, p(22));
            return;
        }
        // bottom bar
        glyph(mem, if pl.ended { '\u{E72C}' } else if paused { '\u{E768}' } else { '\u{E769}' }, g.play, if hov(1) { ACCENT } else { FG }, p(20));
        let f = if dur > 0.0 { (cur / dur).clamp(0.0, 1.0) } else { 0.0 };
        for (r, fr) in [(&g.seek, f), (&g.vol, pl.volume as f64 / 100.0)] {
            let mid = (r.top + r.bottom) / 2;
            let x = r.left + ((r.right - r.left) as f64 * fr) as i32;
            fill_round(mem, RECT { left: r.left, top: mid - p(2), right: r.right, bottom: mid + p(2) }, TRACK, p(4));
            fill_round(mem, RECT { left: r.left, top: mid - p(2), right: x.max(r.left + p(4)), bottom: mid + p(2) }, ACCENT, p(4));
            circle(mem, x, mid, p(7), ACCENT);
        }
        draw_text(mem, &format!("{} / {}", fmt(cur), fmt(dur)), g.time, FG, mk_font(p(15), 400, "Yu Gothic UI"), DT_RIGHT | DT_VCENTER);
        glyph(mem, if pl.volume == 0 { '\u{E74F}' } else { '\u{E767}' }, g.spk, FG, p(20));
        glyph(mem, '\u{E838}', g.folder, if hov(2) { ACCENT } else { FG }, p(22));
        glyph(mem, '\u{E74D}', g.trash, if hov(3) { RED } else { FG }, p(22));
    });
    let _ = BitBlt(hdc, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);
    SelectObject(mem, old); let _ = DeleteObject(bmp.into()); let _ = DeleteDC(mem);
    let _ = EndPaint(hwnd, &ps);
}

fn toggle_play() {
    PL.with(|pl| if let Some(pl) = pl.borrow_mut().as_mut() { unsafe {
        if pl.ended { let _ = pl.engine.SetCurrentTime(0.0); pl.ended = false; let _ = pl.engine.Play(); }
        else if pl.engine.IsPaused().as_bool() { let _ = pl.engine.Play(); } else { let _ = pl.engine.Pause(); }
    } });
}

fn change_volume(v: u32) {
    set_volume(v);
    let e = engine::get();
    let mut c = e.cfg.lock().unwrap(); c.player_volume = v; c.save();
}

fn hit_id(g: &Geo, x: i32, y: i32) -> i32 {
    if inside(&g.close, x, y, 0) { 9 } else if inside(&g.play, x, y, 4) { 1 } else if inside(&g.folder, x, y, 0) { 2 } else if inside(&g.trash, x, y, 0) { 3 } else { -1 }
}

/// The three round buttons over the video.
extern "system" fn ctl_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let kind = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
                let r = (rc.right - 1) / 2;
                if kind == 0 {
                    fill_rect(dc, rc, rgb(255, 255, 255));
                    glyph(dc, '\u{E768}', RECT { left: rc.left + p(4), top: rc.top, right: rc.right + p(4), bottom: rc.bottom }, rgb(20, 20, 20), p(34));
                } else {
                    fill_rect(dc, rc, rgb(34, 34, 34));
                    glyph(dc, if kind == 1 { '\u{E76B}' } else { '\u{E76C}' }, rc, FG, p(22));
                }
                let _ = r;
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_LBUTTONDOWN => {
                let kind = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
                match kind { 0 => toggle_play(), 1 => nav(-1), _ => nav(1) }
                let par = PL_HWND.load(Ordering::Relaxed);
                if par != 0 { layout(HWND(par as *mut _)); let _ = InvalidateRect(Some(HWND(par as *mut _)), None, false); }
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let (x, y) = ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32);
        match msg {
            WM_PAINT => { paint(hwnd); LRESULT(0) }
            WM_ERASEBKGND => LRESULT(1),
            WM_TIMER => {
                layout(hwnd);
                let mut rc = RECT::default(); let _ = GetClientRect(hwnd, &mut rc);
                rc.top = rc.bottom - bar_h();
                let _ = InvalidateRect(Some(hwnd), Some(&rc), false);
                LRESULT(0)
            }
            WM_ENGINE => {
                let ev = wp.0 as u32;
                if ev == MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA.0 as u32 {
                    PL.with(|pl| if let Some(pl) = pl.borrow_mut().as_mut() {
                        let (mut vw, mut vh) = (0u32, 0u32);
                        if pl.engine.GetNativeVideoSize(Some(&mut vw), Some(&mut vh)).is_ok() { pl.res = (vw, vh); }
                    });
                    layout(hwnd);
                }
                else if ev == MF_MEDIA_ENGINE_EVENT_ENDED.0 as u32 { PL.with(|pl| if let Some(pl) = pl.borrow_mut().as_mut() { pl.ended = true; }); layout(hwnd); }
                else if ev == MF_MEDIA_ENGINE_EVENT_PLAY.0 as u32 || ev == MF_MEDIA_ENGINE_EVENT_PAUSE.0 as u32 { layout(hwnd); }
                else if ev == MF_MEDIA_ENGINE_EVENT_ERROR.0 as u32 {
                    let path = cur_path().map(|q| q.to_string_lossy().into_owned()).unwrap_or_default();
                    log(&format!("media engine error while playing {path}"));
                }
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let mut rc = RECT::default(); let _ = GetClientRect(hwnd, &mut rc);
                let g = geo(rc.right, rc.bottom);
                let img = PL.with(|pl| pl.borrow().as_ref().map_or(false, |pl| pl.is_img));
                match hit_id(&g, x, y) {
                    9 => { close(); return LRESULT(0); }
                    1 if img => {}
                    _ if img && !inside(&g.folder, x, y, 0) && !inside(&g.trash, x, y, 0) => {}
                    1 => toggle_play(),
                    2 => reveal_current(),
                    3 => { delete_current(); layout(hwnd); let _ = InvalidateRect(Some(hwnd), None, false); return LRESULT(0); }
                    _ => {
                        if inside(&g.seek, x, y, 4) {
                            PL.with(|pl| if let Some(pl) = pl.borrow_mut().as_mut() { pl.drag = Drag::Seek; let d = pl.engine.GetDuration(); if d.is_finite() { let _ = pl.engine.SetCurrentTime(d * frac(&g.seek, x)); pl.ended = false; } });
                            SetCapture(hwnd);
                        } else if inside(&g.vol, x, y, 4) {
                            PL.with(|pl| if let Some(pl) = pl.borrow_mut().as_mut() { pl.drag = Drag::Vol; });
                            change_volume((frac(&g.vol, x) * 100.0).round() as u32); SetCapture(hwnd);
                        } else if inside(&g.spk, x, y, 2) {
                            let v = PL.with(|pl| pl.borrow().as_ref().map_or(50, |pl| pl.volume));
                            change_volume(if v == 0 { 50 } else { 0 });
                        } else if y > head_h() && y < g.bar_top { toggle_play(); } // click on the picture
                    }
                }
                layout(hwnd);
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let mut rc = RECT::default(); let _ = GetClientRect(hwnd, &mut rc);
                let g = geo(rc.right, rc.bottom);
                if wp.0 & 1 != 0 {
                    let d = PL.with(|pl| pl.borrow().as_ref().map_or(Drag::None, |pl| pl.drag));
                    if d == Drag::Seek {
                        PL.with(|pl| if let Some(pl) = pl.borrow().as_ref() {
                            let du = pl.engine.GetDuration();
                            if du.is_finite() { let _ = pl.engine.SetCurrentTime(du * frac(&g.seek, x)); }
                        });
                    }
                    if d == Drag::Vol { change_volume((frac(&g.vol, x) * 100.0).round() as u32); }
                    let _ = InvalidateRect(Some(hwnd), None, false);
                } else {
                    let id = hit_id(&g, x, y);
                    let ch = PL.with(|pl| pl.borrow_mut().as_mut().map_or(false, |pl| { let c = pl.hover != id; pl.hover = id; c }));
                    if ch { let _ = InvalidateRect(Some(hwnd), None, false); }
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => { PL.with(|pl| if let Some(pl) = pl.borrow_mut().as_mut() { pl.drag = Drag::None; }); let _ = ReleaseCapture(); LRESULT(0) }
            WM_MOUSEWHEEL => { let d = (wp.0 >> 16) as i16 as i32; let v = PL.with(|pl| pl.borrow().as_ref().map_or(50, |pl| pl.volume)) as i32; change_volume((v + d / 120 * 5).clamp(0, 100) as u32); let _ = InvalidateRect(Some(hwnd), None, false); LRESULT(0) }
            WM_KEYDOWN => {
                let k = wp.0 as u16;
                let vol = PL.with(|pl| pl.borrow().as_ref().map_or(50, |pl| pl.volume)) as i32;
                if k == VK_ESCAPE.0 { close(); return LRESULT(0); }
                else if k == VK_SPACE.0 { toggle_play(); }
                else if (k == VK_LEFT.0 || k == VK_RIGHT.0) && PL.with(|pl| pl.borrow().as_ref().map_or(false, |pl| pl.is_img)) { nav(if k == VK_LEFT.0 { -1 } else { 1 }); }
                else if k == VK_UP.0 { change_volume((vol + 5).clamp(0, 100) as u32); }
                else if k == VK_DOWN.0 { change_volume((vol - 5).clamp(0, 100) as u32); }
                else if k == VK_PRIOR.0 { nav(-1); }
                else if k == VK_NEXT.0 { nav(1); }
                else if k == VK_DELETE.0 { delete_current(); }
                else if k == VK_LEFT.0 || k == VK_RIGHT.0 {
                    if PL.with(|pl| pl.borrow().as_ref().map_or(false, |pl| pl.is_img)) { return LRESULT(0); }
                    PL.with(|pl| if let Some(pl) = pl.borrow().as_ref() { let t = pl.engine.GetCurrentTime() + if k == VK_LEFT.0 { -5.0 } else { 5.0 }; let _ = pl.engine.SetCurrentTime(t.max(0.0)); });
                }
                layout(hwnd);
                let _ = InvalidateRect(Some(hwnd), None, false);
                LRESULT(0)
            }
            WM_CLOSE => { let _ = DestroyWindow(hwnd); LRESULT(0) }
            WM_DESTROY => {
                let _ = KillTimer(Some(hwnd), 1);
                PL_HWND.store(0, Ordering::Relaxed);
                PL.with(|pl| if let Some(pl) = pl.borrow_mut().take() { if let Some((b, _, _)) = pl.bmp { let _ = DeleteObject(b.into()); } let _ = pl.engine.Shutdown(); });
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}
