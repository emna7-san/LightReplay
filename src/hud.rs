//! Statistics HUD (Alt+R): small text-only readout at the top-right of the screen showing FPS, GPU, CPU and RAM.
//! Click-through, no background (per-pixel alpha with a thin dark outline for legibility), excluded from screen capture.
//! The window and its 1 s timer exist only while it is switched on.
use crate::util::wide;
use std::sync::atomic::AtomicI32;
static FPSV: AtomicI32 = AtomicI32::new(-1);
use std::cell::RefCell;
use std::sync::atomic::{AtomicIsize, Ordering};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::GetSystemTimes;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::*;

static HUD: AtomicIsize = AtomicIsize::new(0);

struct Stats { cpu: i32, gpu: i32, ram: i32, last: (u64, u64, u64), nvml: Option<Nvml> }
struct Nvml { dev: usize, util: unsafe extern "C" fn(usize, *mut [u32; 2]) -> i32 }
thread_local! { static ST: RefCell<Option<Stats>> = const { RefCell::new(None) }; }

fn ft(f: FILETIME) -> u64 { (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64 }
fn times() -> (u64, u64, u64) {
    let (mut i, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
    unsafe { let _ = GetSystemTimes(Some(&mut i), Some(&mut k), Some(&mut u)); }
    (ft(i), ft(k), ft(u))
}

/// NVIDIA's NVML (ships with the driver): the cheapest way to read GPU load. Non-NVIDIA GPUs show N/A.
fn load_nvml() -> Option<Nvml> {
    unsafe {
        let m = LoadLibraryW(w!("nvml.dll")).ok()
            .or_else(|| LoadLibraryW(w!("C:\\Program Files\\NVIDIA Corporation\\NVSMI\\nvml.dll")).ok())?;
        let init: unsafe extern "C" fn() -> i32 = std::mem::transmute(GetProcAddress(m, s!("nvmlInit_v2"))?);
        let get: unsafe extern "C" fn(u32, *mut usize) -> i32 = std::mem::transmute(GetProcAddress(m, s!("nvmlDeviceGetHandleByIndex_v2"))?);
        let util: unsafe extern "C" fn(usize, *mut [u32; 2]) -> i32 = std::mem::transmute(GetProcAddress(m, s!("nvmlDeviceGetUtilizationRates"))?);
        if init() != 0 { return None; }
        let mut dev = 0usize;
        if get(0, &mut dev) != 0 { return None; }
        Some(Nvml { dev, util })
    }
}

pub fn is_on() -> bool { HUD.load(Ordering::Relaxed) != 0 }
pub fn toggle() { if is_on() { off(); } else { on(); } }
pub fn off() {
    let h = HUD.load(Ordering::Relaxed);
    if h != 0 { unsafe { let _ = DestroyWindow(HWND(h as *mut _)); } }
    crate::fps::stop();
}

fn on() {
    unsafe {
        let hi = GetModuleHandleW(None).unwrap();
        let cls = w!("LightReplayHud");
        let wc = WNDCLASSEXW { cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32, lpfnWndProc: Some(proc), hInstance: hi.into(), lpszClassName: cls, ..Default::default() };
        RegisterClassExW(&wc);
        let sc = GetDpiForSystem() as f32 / 96.0;
        let (w, h) = ((300.0 * sc) as i32, (26.0 * sc) as i32);
        let sw = GetSystemMetrics(SM_CXSCREEN);
        let hwnd = match CreateWindowExW(WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE, cls, w!("LightReplay HUD"), WS_POPUP,
            sw - w - (6.0 * sc) as i32, (4.0 * sc) as i32, w, h, None, None, Some(hi.into()), None) { Ok(h) => h, Err(_) => return };
        HUD.store(hwnd.0 as isize, Ordering::Relaxed);
        if std::env::var_os("LR_NO_EXCLUDE").is_none() { let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE); }
        ST.with(|s| *s.borrow_mut() = Some(Stats { cpu: 0, gpu: -1, ram: 0, last: times(), nvml: load_nvml() }));
        crate::fps::start();
        FPSV.store(-1, Ordering::Relaxed);
        sample();
        render(hwnd);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        SetTimer(Some(hwnd), 1, 1000, None);
    }
}

fn sample() {
    FPSV.store(crate::fps::foreground_fps().map_or(-1, |v| v as i32), Ordering::Relaxed);
    ST.with(|s| if let Some(st) = s.borrow_mut().as_mut() {
        let now = times();
        let (di, dk, du) = (now.0 - st.last.0, now.1 - st.last.1, now.2 - st.last.2);
        let tot = dk + du; // kernel time includes idle
        st.cpu = if tot > 0 { (100 - (di * 100 / tot) as i32).clamp(0, 100) } else { 0 };
        st.last = now;
        let mut ms = MEMORYSTATUSEX { dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
        unsafe { let _ = GlobalMemoryStatusEx(&mut ms); }
        st.ram = ms.dwMemoryLoad as i32;
        st.gpu = match &st.nvml { Some(n) => { let mut u = [0u32; 2]; if unsafe { (n.util)(n.dev, &mut u) } == 0 { u[0] as i32 } else { -1 } } None => -1 };
    });
}

/// Draw the text on black into a 32-bit DIB, then turn coverage into alpha (+ a dark outline) and push it with UpdateLayeredWindow.
unsafe fn render(hwnd: HWND) {
    let mut wr = RECT::default();
    let _ = GetClientRect(hwnd, &mut wr);
    let (w, h) = (wr.right, wr.bottom);
    if w <= 0 || h <= 0 { return; }
    let sc = GetDpiForSystem() as f32 / 96.0;
    let scr = GetDC(None);
    let dc = CreateCompatibleDC(Some(scr));
    let bmi = BITMAPINFO { bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, biCompression: 0, ..Default::default() }, ..Default::default() };
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    let bmp = match CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) { Ok(b) => b, Err(_) => { let _ = DeleteDC(dc); ReleaseDC(None, scr); return; } };
    let old = SelectObject(dc, bmp.into());
    let n = (w * h) as usize;
    std::ptr::write_bytes(bits as *mut u8, 0, n * 4);

    let mk = |wt: i32| CreateFontW(-((14.0 * sc) as i32), 0, 0, 0, wt, 0, 0, 0, FONT_CHARSET(1), FONT_OUTPUT_PRECISION(0), FONT_CLIP_PRECISION(0), FONT_QUALITY(4), 0, w!("Yu Gothic UI"));
    let (fl, fv) = (mk(400), mk(700));
    SetBkMode(dc, TRANSPARENT);
    let fps = FPSV.load(Ordering::Relaxed);
    let (cpu, gpu, ram) = ST.with(|s| s.borrow().as_ref().map_or((0, -1, 0), |st| (st.cpu, st.gpu, st.ram)));
    let na = "N/A".to_string();
    let items: [(&str, String); 4] = [
        ("FPS", if fps >= 0 { fps.to_string() } else { na.clone() }),
        ("GPU", if gpu >= 0 { format!("{gpu}%") } else { na.clone() }),
        ("CPU", format!("{cpu}%")),
        ("RAM", format!("{ram}%")),
    ];
    let measure = |f: HFONT, s: &str| -> i32 { let o = SelectObject(dc, f.into()); let mut sz = SIZE::default(); let v: Vec<u16> = s.encode_utf16().collect(); let _ = GetTextExtentPoint32W(dc, &v, &mut sz); SelectObject(dc, o); sz.cx };
    let gap = (5.0 * sc) as i32; let sep = (14.0 * sc) as i32;
    let total: i32 = items.iter().map(|(l, v)| measure(fl, l) + gap + measure(fv, v)).sum::<i32>() + sep * 3;
    let mut x = w - total - (6.0 * sc) as i32; // right-aligned
    for (i, (l, v)) in items.iter().enumerate() {
        for (f, s, col) in [(fl, *l, COLORREF(0x00_C4_C4_C4)), (fv, v.as_str(), COLORREF(0x00_FF_FF_FF))] {
            let tw = measure(f, s);
            let o = SelectObject(dc, f.into());
            SetTextColor(dc, col);
            let mut r = RECT { left: x, top: 0, right: x + tw + 4, bottom: h };
            let mut buf = wide(s); buf.pop();
            DrawTextW(dc, &mut buf, &mut r, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
            SelectObject(dc, o);
            x += tw + if f == fl { gap } else { 0 };
        }
        if i < 3 { x += sep; }
    }
    let _ = DeleteObject(fl.into()); let _ = DeleteObject(fv.into());
    let _ = GdiFlush();

    // coverage -> premultiplied ARGB with a soft dark outline
    let px = std::slice::from_raw_parts_mut(bits as *mut u32, n);
    let src: Vec<u32> = px.to_vec();
    let (wu, hu) = (w as usize, h as usize);
    for y in 0..hu {
        for xx in 0..wu {
            let p = src[y * wu + xx];
            let (r, g, b) = ((p >> 16) & 255, (p >> 8) & 255, p & 255);
            let a = r.max(g).max(b);
            let mut sh = 0u32;
            for dy in -1i32..=1 { for dx in -1i32..=1 {
                if dx == 0 && dy == 0 { continue; }
                let (nx, ny) = (xx as i32 + dx, y as i32 + dy);
                if nx < 0 || ny < 0 || nx >= w || ny >= h { continue; }
                let q = src[ny as usize * wu + nx as usize];
                sh = sh.max(((q >> 16) & 255).max((q >> 8) & 255).max(q & 255));
            } }
            let sa = sh * 200 / 255;
            let oa = a + sa * (255 - a) / 255;
            px[y * wu + xx] = (oa << 24) | (r << 16) | (g << 8) | b;
        }
    }
    let blend = BLENDFUNCTION { BlendOp: 0, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: 1 };
    let (pt, sz) = (POINT { x: 0, y: 0 }, SIZE { cx: w, cy: h });
    let _ = UpdateLayeredWindow(hwnd, Some(scr), None, Some(&sz), Some(dc), Some(&pt), COLORREF(0), Some(&blend), ULW_ALPHA);
    SelectObject(dc, old);
    let _ = DeleteObject(bmp.into());
    let _ = DeleteDC(dc);
    ReleaseDC(None, scr);
}

extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_TIMER => { sample(); render(hwnd); LRESULT(0) }
            WM_NCHITTEST => LRESULT(-1), // HTTRANSPARENT
            WM_DESTROY => { let _ = KillTimer(Some(hwnd), 1); HUD.store(0, Ordering::Relaxed); ST.with(|s| *s.borrow_mut() = None); LRESULT(0) }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}
