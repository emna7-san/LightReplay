//! Presented-frame rate of the foreground application, measured the way PresentMon does it:
//! a real-time ETW session on the Microsoft-Windows-DXGI provider counts every IDXGISwapChain::Present call per process.
//! (NVIDIA's overlay hooks Present inside the game; ETW sees the same calls without injecting anything into the game.)
//! Needs admin or "Performance Log Users" membership; otherwise `available()` stays false.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::Diagnostics::Etw::*;
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTOPRIMARY};
use std::sync::atomic::AtomicU32;

// --- fallback without admin: count new desktop frames (Desktop Duplication) on the monitor of the foreground window.
// For a game that is full-screen/borderless on that monitor this equals the rate it presents frames.
static DD_COUNT: AtomicU32 = AtomicU32::new(0);
static DD_RUN: AtomicBool = AtomicBool::new(false);
static DD_GEN: AtomicU32 = AtomicU32::new(0);
static DD_OK: AtomicBool = AtomicBool::new(false); // duplication currently open; otherwise show N/A instead of a misleading 0

fn dd_open() -> Option<(IDXGIOutputDuplication, isize)> {
    unsafe {
        let mon = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut ai = 0;
        while let Ok(a) = factory.EnumAdapters1(ai) {
            let mut oi = 0;
            while let Ok(out) = a.EnumOutputs(oi) {
                if out.GetDesc().ok()?.Monitor == mon {
                    let mut dev: Option<ID3D11Device> = None;
                    D3D11CreateDevice(&a, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut dev), None, None).map_err(|e| crate::util::log(&format!("fps: D3D11CreateDevice {:x}", e.code().0))).ok()?;
                    let d = match out.cast::<IDXGIOutput1>().ok()?.DuplicateOutput(&dev?) { Ok(d) => d, Err(e) => { let dc = out.GetDesc().map(|d| d.DesktopCoordinates).unwrap_or_default(); crate::util::log(&format!("fps: DuplicateOutput {:x} adapter {} out {} rect {},{} {},{}", e.code().0, ai, oi, dc.left, dc.top, dc.right, dc.bottom)); return None; } };
                    return Some((d, mon.0 as isize));
                }
                oi += 1;
            }
            ai += 1;
        }
        crate::util::log("fps: no output matches monitor");
        None
    }
}

fn dd_start() {
    if DD_RUN.swap(true, Ordering::Relaxed) { return; }
    let gen = DD_GEN.fetch_add(1, Ordering::Relaxed) + 1;
    std::thread::spawn(move || unsafe {
        let mut cur: Option<(IDXGIOutputDuplication, isize)> = None;
        while DD_RUN.load(Ordering::Relaxed) && DD_GEN.load(Ordering::Relaxed) == gen {
            // while the recorder runs it already watches the desktop (a second duplication of the same output can fail): use its counter
            if crate::util::CAP_RUN.load(Ordering::Relaxed) { cur = None; DD_OK.store(false, Ordering::Relaxed); std::thread::sleep(std::time::Duration::from_millis(300)); continue; }
            let want = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY).0 as isize;
            if cur.as_ref().map_or(true, |c| c.1 != want) { cur = dd_open(); DD_OK.store(cur.is_some(), Ordering::Relaxed); if cur.is_none() { std::thread::sleep(std::time::Duration::from_millis(500)); continue; } }
            let d = &cur.as_ref().unwrap().0;
            let (mut info, mut res): (DXGI_OUTDUPL_FRAME_INFO, Option<IDXGIResource>) = (Default::default(), None);
            match d.AcquireNextFrame(100, &mut info, &mut res) {
                Ok(()) => { if info.LastPresentTime != 0 { DD_COUNT.fetch_add(1, Ordering::Relaxed); } let _ = d.ReleaseFrame(); }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
                Err(e) => { crate::util::log(&format!("fps: dd acquire error {:x}", e.code().0)); cur = None; DD_OK.store(false, Ordering::Relaxed); std::thread::sleep(std::time::Duration::from_millis(300)); }
            }
        }
    });
}


static COUNTS: Mutex<Option<HashMap<u32, u32>>> = Mutex::new(None);
static HANDLE: AtomicU64 = AtomicU64::new(0);
static OK: AtomicBool = AtomicBool::new(false);
static LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);
const NAME: PCWSTR = w!("LightReplayFpsTrace");

pub fn available() -> bool { OK.load(Ordering::Relaxed) }

unsafe extern "system" fn cb(rec: *mut EVENT_RECORD) {
    let r = &*rec;
    // DXGI: 42 = Present::Start, 62 = PresentMultiplaneOverlay::Start
    if r.EventHeader.EventDescriptor.Id == 42 || r.EventHeader.EventDescriptor.Id == 62 {
        if let Ok(mut g) = COUNTS.lock() { *g.get_or_insert_with(HashMap::new).entry(r.EventHeader.ProcessId).or_insert(0) += 1; }
    }
}

fn props_buf() -> Vec<u64> {
    let size = std::mem::size_of::<EVENT_TRACE_PROPERTIES>() + 128;
    let mut b = vec![0u64; size / 8 + 1];
    let p = b.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES;
    unsafe {
        (*p).Wnode.BufferSize = size as u32;
        (*p).Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        (*p).Wnode.ClientContext = 1; // QPC timestamps
        (*p).LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
        (*p).LoggerNameOffset = std::mem::size_of::<EVENT_TRACE_PROPERTIES>() as u32;
    }
    b
}

pub fn start() {
    dd_start();
    if HANDLE.load(Ordering::Relaxed) != 0 { return; }
    std::thread::spawn(|| unsafe {
        // clear a stale session left by a crash
        let mut sb = props_buf();
        let _ = ControlTraceW(CONTROLTRACE_HANDLE { Value: 0 }, NAME, sb.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES, EVENT_TRACE_CONTROL_STOP);
        let mut b = props_buf();
        let mut h = CONTROLTRACE_HANDLE { Value: 0 };
        let e = StartTraceW(&mut h, NAME, b.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES);
        if e != ERROR_SUCCESS { crate::util::log(&format!("fps: StartTrace failed ({}), needs admin / Performance Log Users", e.0)); return; }
        let dxgi = GUID::from_u128(0xCA11C036_0102_4A2D_A6AD_F03CFED5D3C9);
        let e = EnableTraceEx2(h, &dxgi, EVENT_CONTROL_CODE_ENABLE_PROVIDER.0, TRACE_LEVEL_INFORMATION as u8, 0, 0, 0, None);
        if e != ERROR_SUCCESS { crate::util::log(&format!("fps: EnableTrace failed ({})", e.0)); let _ = ControlTraceW(h, NAME, b.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES, EVENT_TRACE_CONTROL_STOP); return; }
        HANDLE.store(h.Value, Ordering::Relaxed);
        let mut lf: EVENT_TRACE_LOGFILEA = std::mem::zeroed();
        let mut nm = *b"LightReplayFpsTrace\0";
        lf.LoggerName = PSTR(nm.as_mut_ptr());
        lf.Anonymous1.ProcessTraceMode = PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
        lf.Anonymous2.EventRecordCallback = Some(cb);
        let t = OpenTraceA(&mut lf);
        if t.Value == u64::MAX { crate::util::log("fps: OpenTrace failed"); stop(); return; }
        OK.store(true, Ordering::Relaxed);
        crate::util::log("fps: ETW DXGI present tracing on");
        let _ = ProcessTrace(&[t], None, None); // blocks until the session is stopped
        let _ = CloseTrace(t);
        OK.store(false, Ordering::Relaxed);
    });
}

pub fn stop() {
    DD_RUN.store(false, Ordering::Relaxed);
    DD_OK.store(false, Ordering::Relaxed);
    let h = HANDLE.swap(0, Ordering::Relaxed);
    if h == 0 { return; }
    unsafe {
        let mut b = props_buf();
        let _ = ControlTraceW(CONTROLTRACE_HANDLE { Value: h }, NAME, b.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES, EVENT_TRACE_CONTROL_STOP);
    }
    if let Ok(mut g) = COUNTS.lock() { *g = None; }
}

/// Present calls per second of the foreground window's process since the previous call; None if tracing is unavailable or nothing presented.
pub fn foreground_fps() -> Option<u32> {
    if !available() {
        if crate::util::CAP_RUN.load(Ordering::Relaxed) { return Some(crate::util::NEW_FPS.load(Ordering::Relaxed)); }
        if !DD_RUN.load(Ordering::Relaxed) || !DD_OK.load(Ordering::Relaxed) { return None; }
        let now = std::time::Instant::now();
        let dt = { let mut l = LAST.lock().ok()?; let d = l.map(|t| now.duration_since(t).as_secs_f64()).unwrap_or(1.0); *l = Some(now); d.max(0.2) };
        let n = DD_COUNT.swap(0, Ordering::Relaxed);
        return Some((n as f64 / dt).round() as u32);
    }
    let now = std::time::Instant::now();
    let dt = { let mut l = LAST.lock().ok()?; let d = l.map(|t| now.duration_since(t).as_secs_f64()).unwrap_or(1.0); *l = Some(now); d.max(0.2) };
    let map = COUNTS.lock().ok()?.take().unwrap_or_default();
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid)); }
    let n = *map.get(&pid)?;
    Some((n as f64 / dt).round() as u32)
}
