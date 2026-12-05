use crate::config::{Codec, Config};
use crate::encoder::*;
use crate::mux::RecTx;
use crate::ring::VideoRing;
use crate::util::*;
use std::mem::ManuallyDrop;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Threading::*;

const POOL: usize = 10;

pub struct Dup { pub dup: IDXGIOutputDuplication, pub w: u32, pub h: u32, pub fps: u32, pub ox: i32, pub oy: i32 }

pub fn open_output(cfg: &Config) -> Result<(ID3D11Device, ID3D11DeviceContext, Dup)> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut idx = 0u32;
        let mut ai = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(ai) {
            let mut oi = 0u32;
            while let Ok(out) = adapter.EnumOutputs(oi) {
                if idx == cfg.monitor {
                    let desc = out.GetDesc()?;
                    let mut device: Option<ID3D11Device> = None;
                    let mut ctx: Option<ID3D11DeviceContext> = None;
                    D3D11CreateDevice(&adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT, None, D3D11_SDK_VERSION,
                        Some(&mut device), None, Some(&mut ctx))?;
                    let (device, ctx) = (device.unwrap(), ctx.unwrap());
                    if let Ok(mt) = device.cast::<ID3D11Multithread>() { let _ = mt.SetMultithreadProtected(true); }
                    let out1: IDXGIOutput1 = out.cast()?;
                    let dup = out1.DuplicateOutput(&device)?;
                    let w = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left) as u32 & !1;
                    let h = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top) as u32 & !1;
                    let mut dm = DEVMODEW::default();
                    dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
                    let _ = EnumDisplaySettingsW(PCWSTR(desc.DeviceName.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm);
                    let mut fps = if cfg.fps > 0 { cfg.fps } else { dm.dmDisplayFrequency.max(30) };
                    fps = fps.clamp(24, 360);
                    return Ok((device, ctx, Dup { dup, w, h, fps, ox: desc.DesktopCoordinates.left, oy: desc.DesktopCoordinates.top }));
                }
                idx += 1; oi += 1;
            }
            ai += 1;
        }
        Err(Error::new(E_FAIL, "monitor not found"))
    }
}

fn reopen_dup(device: &ID3D11Device, cfg: &Config) -> Result<IDXGIOutputDuplication> {
    unsafe {
        let dxgi: IDXGIDevice = device.cast()?;
        let adapter = dxgi.GetAdapter()?;
        // monitor index is global; re-find the output on this adapter by matching position among all
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut idx = 0u32; let mut ai = 0u32;
        while let Ok(a) = factory.EnumAdapters1(ai) {
            let mut oi = 0u32;
            while let Ok(out) = a.EnumOutputs(oi) {
                if idx == cfg.monitor { let _ = &adapter; return out.cast::<IDXGIOutput1>()?.DuplicateOutput(device); }
                idx += 1; oi += 1;
            }
            ai += 1;
        }
        Err(Error::new(E_FAIL, "monitor not found"))
    }
}

pub fn auto_bitrate(w: u32, h: u32, fps: u32, hevc: bool) -> u32 {
    // High-quality default: ~0.20 bits/pixel/frame for H.264, ~0.13 for HEVC (same visual quality)
    let bpp = if hevc { 0.13 } else { 0.20 };
    let bps = w as f64 * h as f64 * fps as f64 * bpp;
    bps.clamp(15e6, 200e6) as u32
}

pub fn run(cfg: Config, ring: Arc<Mutex<VideoRing>>, stop: Arc<std::sync::atomic::AtomicBool>, rec: RecTx) {
    if let Err(e) = run_inner(&cfg, ring, &stop, rec) { log(&format!("capture stopped: {e}")); }
}

fn run_inner(cfg: &Config, ring: Arc<Mutex<VideoRing>>, stop: &Arc<std::sync::atomic::AtomicBool>, rec: RecTx) -> Result<()> {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
        let (device, ctx, mut dup) = open_output(cfg)?;
        let (w, h, fps) = (dup.w, dup.h, dup.fps);
        let hevc = cfg.codec == Codec::Hevc;
        let bitrate = if cfg.bitrate_mbps > 0 { cfg.bitrate_mbps * 1_000_000 } else { auto_bitrate(w, h, fps, hevc) };
        log(&format!("capture {w}x{h}@{fps} {} {:.1} Mbps", if hevc { "HEVC" } else { "H.264" }, bitrate as f64 / 1e6));

        // --- GPU colour conversion: BGRA -> NV12 via the fixed-function video processor ---
        let vdev: ID3D11VideoDevice = device.cast()?;
        let vctx: ID3D11VideoContext = ctx.cast()?;
        let cd = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 }, InputWidth: w, InputHeight: h,
            OutputFrameRate: DXGI_RATIONAL { Numerator: fps, Denominator: 1 }, OutputWidth: w, OutputHeight: h,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let venum = vdev.CreateVideoProcessorEnumerator(&cd)?;
        let vproc = vdev.CreateVideoProcessor(&venum, 0)?;
        // input: full-range RGB (bitfield 0); output: BT.709, limited range 16-235
        vctx.VideoProcessorSetStreamColorSpace(&vproc, 0, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 });
        vctx.VideoProcessorSetOutputColorSpace(&vproc, &D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: (1 << 2) | (1 << 4) });

        let td = D3D11_TEXTURE2D_DESC {
            Width: w, Height: h, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32, CPUAccessFlags: 0, MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
        };
        let mut pool: Vec<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)> = vec![];
        for _ in 0..POOL {
            let mut t: Option<ID3D11Texture2D> = None;
            device.CreateTexture2D(&td, None, Some(&mut t))?;
            let t = t.unwrap();
            let vd = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC { ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D, ..Default::default() };
            let mut ov: Option<ID3D11VideoProcessorOutputView> = None;
            vdev.CreateVideoProcessorOutputView(&t, &venum, &vd, Some(&mut ov))?;
            pool.push((t, ov.unwrap()));
        }

        if cfg.ring_disk {
            let path = std::env::temp_dir().join(format!("LightReplay_ring_{}.tmp", std::process::id()));
            let ok = ring.lock().unwrap().use_disk(&path, bitrate, cfg.duration_secs);
            log(&format!("ring storage: {}", if ok { "temp file (OS cache)" } else { "RAM (temp file unavailable)" }));
        }
        let shared = Shared::new();
        let enc = Encoder::new(&device, &Params { w, h, fps, bitrate, hevc, quality: cfg.quality_vs_speed }, ring, rec)?;
        let sh2 = shared.clone();
        let enc_thread = std::thread::Builder::new().name("encoder".into()).spawn({
            let enc = Sendable(enc);
            move || { let enc = enc; enc.0.run(sh2); }
        }).unwrap();

        let interval = 10_000_000i64 / fps as i64;
        let dev5: ID3D11Device5 = device.cast()?;
        let ctx4: ID3D11DeviceContext4 = ctx.cast()?;
        let mut fence_o: Option<ID3D11Fence> = None; dev5.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut fence_o)?; let fence = fence_o.unwrap();
        let mut fval = 0u64;
        let mut slot_fence = [0u64; POOL];
        // GPU executes in order: wait for each conversion before acquiring the next DWM frame, otherwise the encoder's
        // input copy gets queued behind a blit that is itself waiting for the next desktop composition (~1 refresh).
        let fev = CreateEventW(None, false, false, None)?;
        let mut slot = 0usize;
        let mut last_pts = 0i64;
        let mut last_new = qpc_100ns();
        let mut have_frame = false;
        let mut dropped = 0u64;
        let mut next_due = 0i64; // frame-rate cap: the display may refresh faster (144 Hz) than the recording fps
        let (mut px_n, mut px_t) = (0u32, qpc_100ns());
        let mut held = false;    // a newer frame was skipped by the cap and still sits un-sent in `slot`
        let (ox, oy) = (dup.ox, dup.oy);
        let mut win_rects: Option<(RECT, RECT)> = None; // (source, destination) while recording a single window
        let mut sent = 0u64;
        let mut new_total = 0u64;
        let mut last_report = qpc_100ns();
        let (mut last_fps_t, mut sent_prev) = (qpc_100ns(), 0u64);
        CAP_DROPPED.store(0, Ordering::Relaxed);
        CAP_RUN.store(true, Ordering::Relaxed);

        while !stop.load(Ordering::Relaxed) {
            let idle = qpc_100ns() - last_new > 2_500_000;
            let timeout_ms = if idle { 50 } else { (interval / 10_000).max(1) as u32 + 2 };
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut res: Option<IDXGIResource> = None;
            let mut new_pixels = false;
            let mut skipped = false; // frame arrived before the target-fps grid wants it: don't spend GPU time converting it
            match dup.dup.AcquireNextFrame(timeout_ms, &mut info, &mut res) {
                Ok(()) => {
                    new_pixels = info.LastPresentTime != 0;
                    if new_pixels && have_frame {
                        let pp0 = qpc_ticks_to_100ns(info.LastPresentTime).min(qpc_100ns());
                        skipped = pp0 < next_due - interval / 4;
                    }
                    if new_pixels && !skipped {
                        if let Some(r) = &res {
                            let src: ID3D11Texture2D = r.cast()?;
                            let mut iv: Option<ID3D11VideoProcessorInputView> = None;
                            let ivd = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC { FourCC: 0, ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D, ..Default::default() };
                            vdev.CreateVideoProcessorInputView(&src, &venum, &ivd, Some(&mut iv))?;
                            if !cfg.desktop_capture {
                                let nr = window_rects(ox, oy, w as i32, h as i32);
                                if let Some(nr) = nr {
                                    if win_rects.map_or(true, |o| o.0.left != nr.0.left || o.0.top != nr.0.top || o.0.right != nr.0.right || o.0.bottom != nr.0.bottom) {
                                        log(&format!("window capture: src {},{},{},{} -> dst {},{},{},{}", nr.0.left, nr.0.top, nr.0.right, nr.0.bottom, nr.1.left, nr.1.top, nr.1.right, nr.1.bottom));
                                    }
                                    win_rects = Some(nr);
                                }
                                match &win_rects {
                                    Some((sr, dr)) => {
                                        vctx.VideoProcessorSetStreamSourceRect(&vproc, 0, true, Some(sr));
                                        vctx.VideoProcessorSetStreamDestRect(&vproc, 0, true, Some(dr));
                                        vctx.VideoProcessorSetOutputTargetRect(&vproc, true, Some(&RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 }));
                                    }
                                    None => {}
                                }
                            }
                            let stream = D3D11_VIDEO_PROCESSOR_STREAM { Enable: true.into(), pInputSurface: ManuallyDrop::new(iv), ..Default::default() };
                            let r = vctx.VideoProcessorBlt(&vproc, &pool[slot].1, 0, &[stream.clone()]);
                            drop(ManuallyDrop::into_inner(stream.pInputSurface));
                            r?;
                            fval += 1; ctx4.Signal(&fence, fval)?; ctx.Flush(); slot_fence[slot] = fval;
                            fence.SetEventOnCompletion(fval, fev)?; WaitForSingleObject(fev, 1000);
                        }
                    }
                    let _ = dup.dup.ReleaseFrame();
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => {
                    // mode change / secure desktop: re-create the duplication
                    loop {
                        if stop.load(Ordering::Relaxed) { break; }
                        std::thread::sleep(std::time::Duration::from_millis(200));
                        if let Ok(d) = reopen_dup(&device, cfg) { dup.dup = d; break; }
                    }
                    continue;
                }
                Err(e) => return Err(e),
            }

            let now = qpc_100ns();
            if new_pixels { px_n += 1; }
            if now - px_t >= 10_000_000 { NEW_FPS.store(((px_n as f64) * 1e7 / (now - px_t) as f64).round() as u32, Ordering::Relaxed); px_n = 0; px_t = now; }
            let pp = if new_pixels && info.LastPresentTime != 0 { qpc_ticks_to_100ns(info.LastPresentTime).min(now) } else { now };
            let mut fresh = new_pixels;
            if new_pixels {
                last_new = now;
                if skipped { fresh = false; } // too early for the target fps (e.g. 144 Hz display, 60 fps recording)
            }
            // repeat the last frame only if the source is genuinely slower than the target (nothing new for a whole interval)
            let due_repeat = have_frame && !fresh && now - last_pts >= if idle { 500_000 } else { interval } && (idle || now - last_new >= interval);
            if !(fresh || due_repeat) { continue; }
            let send_new = fresh || held;
            let pts = if fresh { pp } else { now };
            let pts = pts.max(last_pts + 1);
            let dur = (pts - last_pts).clamp(1, interval * 4);

            if send_new { have_frame = true; new_total += 1; } // `slot` already holds the converted frame
            let use_slot = if send_new { slot } else { (slot + POOL - 1) % POOL };
            {
                let mut q = shared.frames.lock().unwrap();
                // Duplicates (static screen) are only worth sending when the encoder is idle; a real new frame
                // evicts a queued duplicate instead of being dropped.
                if !send_new && !q.is_empty() { /* encoder busy: skip the duplicate */ }
                else {
                    if q.len() >= 4 {
                        if let Some(i) = q.iter().position(|f| f.repeat) { q.remove(i); } else { dropped += 1; }
                    }
                    if q.len() < 4 {
                        q.push_back(Frame { tex: pool[use_slot].0.clone(), pts, dur: if last_pts == 0 { interval } else { dur },
                                            fence: fence.clone(), val: slot_fence[use_slot], repeat: !send_new });
                        sent += 1; last_pts = pts;
                        if send_new { slot = (slot + 1) % POOL; held = false; next_due = (next_due + interval).max(pts - interval / 2); }
                    }
                }
            }
            shared.signal();

            if now - last_fps_t >= 10_000_000 {
                CAP_FPS.store(((sent - sent_prev) as f64 * 1e7 / (now - last_fps_t) as f64) as u32, Ordering::Relaxed);
                CAP_DROPPED.store(dropped, Ordering::Relaxed);
                sent_prev = sent; last_fps_t = now;
            }
            if now - last_report > 600_000_000 {
                last_report = now;
                log(&format!("video: sent={sent} dropped={dropped} new_px={new_total}"));
            }
        }
        NEW_FPS.store(0, Ordering::Relaxed);
        CAP_RUN.store(false, Ordering::Relaxed);
        shared.stop.store(true, Ordering::Relaxed);
        shared.signal();
        let _ = enc_thread.join();
        let _ = MFShutdown();
    }
    Ok(())
}

/// Foreground window (not LightReplay) -> (source rect on the monitor, letterboxed destination rect in the output).
fn window_rects(ox: i32, oy: i32, w: i32, h: i32) -> Option<(RECT, RECT)> {
    use windows::Win32::Graphics::Dwm::DwmGetWindowAttribute;
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic};
    let (hwnd, _) = crate::audio::fg_info()?;
    unsafe {
        if IsIconic(hwnd).as_bool() { return None; }
        let mut r = RECT::default();
        if DwmGetWindowAttribute(hwnd, windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(9), &mut r as *mut _ as *mut _, std::mem::size_of::<RECT>() as u32).is_err() {
            GetWindowRect(hwnd, &mut r).ok()?;
        }
        let (l, t, rr, b) = ((r.left - ox).clamp(0, w), (r.top - oy).clamp(0, h), (r.right - ox).clamp(0, w), (r.bottom - oy).clamp(0, h));
        let (sw, sh) = ((rr - l) & !1, (b - t) & !1);
        if sw < 64 || sh < 64 { return None; }
        let src = RECT { left: l & !1, top: t & !1, right: (l & !1) + sw, bottom: (t & !1) + sh };
        let s = (w as f64 / sw as f64).min(h as f64 / sh as f64);
        let (dw, dh) = (((sw as f64 * s) as i32) & !1, ((sh as f64 * s) as i32) & !1);
        let dx = ((w - dw) / 2) & !1; let dy = ((h - dh) / 2) & !1;
        Some((src, RECT { left: dx, top: dy, right: dx + dw, bottom: dy + dh }))
    }
}
