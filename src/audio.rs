use crate::mux::{RecMsg, RecTx};
use crate::ring::{AudioRing, Chunk};
use crate::util::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::*;
use windows::Win32::System::Variant::VT_BLOB;
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

pub const RATE: u32 = 48_000;

/// (device id, friendly name) of every active microphone, for the settings dropdown.
pub fn list_mics() -> Vec<(String, String)> {
    
    let mut out = vec![];
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return out };
        let Ok(col) = en.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else { return out };
        let n = col.GetCount().unwrap_or(0);
        // PKEY_Device_FriendlyName {a45c254e-df1c-4efd-8020-67d146a850e0}, 14
        let key = PROPERTYKEY { fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0), pid: 14 };
        for i in 0..n {
            let Ok(d) = col.Item(i) else { continue };
            let Ok(id) = d.GetId() else { continue };
            let ids = id.to_string().unwrap_or_default();
            CoTaskMemFree(Some(id.0 as *const _));
            let mut name = String::new();
            if let Ok(store) = d.OpenPropertyStore(STGM_READ) {
                if let Ok(v) = store.GetValue(&key) {
                    let inner = &*v.Anonymous.Anonymous;
                    let p = inner.Anonymous.pwszVal;
                    if !p.is_null() { name = p.to_string().unwrap_or_default(); }
                }
            }
            if name.is_empty() { name = crate::i18n::trf("マイク {}", &[&(i + 1).to_string()]); }
            out.push((ids, name));
        }
    }
    out
}

/// Foreground window's (hwnd, pid), unless it belongs to LightReplay itself.
pub fn fg_info() -> Option<(HWND, u32)> {
    unsafe {
        let h = GetForegroundWindow();
        if h.0.is_null() { return None; }
        let mut pid = 0u32;
        GetWindowThreadProcessId(h, Some(&mut pid));
        if pid == 0 || pid == GetCurrentProcessId() { return None; }
        Some((h, pid))
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Handler { ev: isize }
impl IActivateAudioInterfaceCompletionHandler_Impl for Handler_Impl {
    fn ActivateCompleted(&self, _op: Ref<IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        unsafe { let _ = SetEvent(HANDLE(self.ev as *mut _)); }
        Ok(())
    }
}

/// Audio client that captures only one process (tree): the foreground application's own sound.
unsafe fn process_client(pid: u32) -> Result<IAudioClient> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS::default();
    params.ActivationType = AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK;
    params.Anonymous.ProcessLoopbackParams = AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS { TargetProcessId: pid, ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE };
    // never dropped: PROPVARIANT's destructor would CoTaskMemFree the blob, which points at our stack
    let mut pv = std::mem::ManuallyDrop::new(PROPVARIANT::default());
    {
        let inner = &mut *pv.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB { cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32, pBlobData: &mut params as *mut _ as *mut u8 };
    }
    let ev = CreateEventW(None, false, false, None)?;
    let handler: IActivateAudioInterfaceCompletionHandler = Handler { ev: ev.0 as isize }.into();
    let op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&*pv as *const PROPVARIANT), &handler)?;
    let _ = WaitForSingleObject(ev, 3000);
    let _ = CloseHandle(ev);
    let mut hr = HRESULT(0);
    let mut unk: Option<IUnknown> = None;
    op.GetActivateResult(&mut hr, &mut unk)?;
    hr.ok()?;
    unk.ok_or_else(|| Error::new(E_FAIL, "no audio client"))?.cast::<IAudioClient>()
}

/// Event-driven WASAPI capture (loopback = what you hear, otherwise the chosen mic).
/// Samples are stored as raw 16-bit PCM (192 KB/s); AAC encoding only happens at save time.
pub fn run(loopback: bool, ring: Arc<Mutex<AudioRing>>, stop: Arc<AtomicBool>, rec: RecTx, track: usize) {
    if let Err(e) = run_inner(loopback, &ring, &stop, &rec, track) {
        log(&format!("audio({}) stopped: {e}", if loopback { "loopback" } else { "mic" }));
    }
}

struct Clock { base: i64, emitted: i64, started: bool }
fn pts_of(base: i64, n: i64) -> i64 { base + n * 10_000_000 / RATE as i64 }

fn gain_of(loopback: bool) -> f32 {
    let c = crate::engine::get().cfg.lock().unwrap();
    if loopback { c.sys_vol as f32 / 100.0 }
    else { c.mic_vol as f32 / 100.0 * 10f32.powf(c.mic_boost as f32 / 100.0 * 24.0 / 20.0) }
}

type Live = (IAudioClient, IAudioCaptureClient, HANDLE);

unsafe fn start_client(client: IAudioClient, flags: u32, fmt: &WAVEFORMATEX) -> Option<Live> {
    client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 2_000_000, 0, fmt, None).ok()?;
    let ev = CreateEventW(None, false, false, None).ok()?;
    client.SetEventHandle(ev).ok()?;
    let cap = client.GetService::<IAudioCaptureClient>().ok()?;
    client.Start().ok()?;
    Some((client, cap, ev))
}

fn run_inner(loopback: bool, ring: &Arc<Mutex<AudioRing>>, stop: &Arc<AtomicBool>, rec: &RecTx, track: usize) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let mut clk = Clock { base: 0, emitted: 0, started: false };
        let fmt = WAVEFORMATEX {
            wFormatTag: 1, nChannels: 2, nSamplesPerSec: RATE, nAvgBytesPerSec: RATE * 4,
            nBlockAlign: 4, wBitsPerSample: 16, cbSize: 0,
        };
        let mut base_flags: u32 = AUDCLNT_STREAMFLAGS_EVENTCALLBACK as u32;
        if loopback { base_flags |= AUDCLNT_STREAMFLAGS_LOOPBACK as u32; }
        let conv: u32 = (AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY) as u32;
        let mut warned: Option<u32> = None;
        while !stop.load(Ordering::Relaxed) {
            // desktop capture off -> only the foreground application's audio (system-sound track)
            let window_only = loopback && !crate::engine::get().cfg.lock().unwrap().desktop_capture;
            let target = if window_only { fg_info().map(|x| x.1) } else { None };
            let mic_dev = if loopback { String::new() } else { crate::engine::get().cfg.lock().unwrap().mic_dev.clone() };

            let live: Option<Live> = if window_only {
                target.and_then(|pid| process_client(pid).ok()).and_then(|c| start_client(c, base_flags | conv, &fmt))
                    .or_else(|| target.and_then(|pid| process_client(pid).ok()).and_then(|c| start_client(c, base_flags, &fmt)))
            } else {
                let dev = if loopback { en.GetDefaultAudioEndpoint(eRender, eConsole).ok() }
                    else if !mic_dev.is_empty() { en.GetDevice(PCWSTR(wide(&mic_dev).as_ptr())).ok().or_else(|| en.GetDefaultAudioEndpoint(eCapture, eConsole).ok()) }
                    else { en.GetDefaultAudioEndpoint(eCapture, eConsole).ok() };
                dev.and_then(|d| d.Activate::<IAudioClient>(CLSCTX_ALL, None).ok()).and_then(|c| start_client(c, base_flags | conv, &fmt))
            };

            if window_only && live.is_some() { log(&format!("audio: capturing only pid {:?}", target)); }
            let Some((client, cap, ev)) = live else {
                // nothing to capture right now (no foreground app / device error): keep the timeline filled with silence
                if window_only && warned != target { warned = target; log(&format!("audio: no process capture for pid {:?}", target)); }
                std::thread::sleep(std::time::Duration::from_millis(250));
                pad_silence(ring, rec, track, &mut clk);
                continue;
            };

            let mut n_iter = 0u32;
            let mut gain = gain_of(loopback);
            loop {
                if stop.load(Ordering::Relaxed) { break; }
                let _ = WaitForSingleObject(ev, 100);
                n_iter += 1;
                if n_iter % 20 == 0 { gain = gain_of(loopback); }
                // foreground app changed (or the desktop-capture switch / mic device changed): rebuild the client
                if n_iter % 3 == 0 {
                    let (wo, md) = { let c = crate::engine::get().cfg.lock().unwrap(); (loopback && !c.desktop_capture, c.mic_dev.clone()) };
                    if wo != window_only { break; }
                    if window_only { if let Some((_, pid)) = fg_info() { if Some(pid) != target { break; } } }
                    if !loopback && md != mic_dev { break; }
                }
                loop {
                    let n = cap.GetNextPacketSize().unwrap_or(0);
                    if n == 0 { break; }
                    let mut data: *mut u8 = std::ptr::null_mut();
                    let (mut frames, mut fl, mut qpc) = (0u32, 0u32, 0u64);
                    if cap.GetBuffer(&mut data, &mut frames, &mut fl, None, Some(&mut qpc)).is_err() { break; }
                    let ts = qpc as i64; // WASAPI reports the QPC position already in 100 ns units
                    if !clk.started { clk.base = ts; clk.started = true; }
                    // fill any gap (device hiccup / discontinuity) with silence so A/V stays in sync
                    let expect = pts_of(clk.base, clk.emitted);
                    if ts - expect > 400_000 {
                        let gap = ((ts - expect) * RATE as i64 / 10_000_000) as usize;
                        push_silence(ring, rec, track, pts_of(clk.base, clk.emitted), gap);
                        clk.emitted += gap as i64;
                    }
                    let samples = frames as usize * 2;
                    let mut v = if fl & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 {
                        vec![0i16; samples]
                    } else {
                        std::slice::from_raw_parts(data as *const i16, samples).to_vec()
                    };
                    if (gain - 1.0).abs() > 0.001 { for s in v.iter_mut() { *s = (*s as f32 * gain).clamp(-32768.0, 32767.0) as i16; } }
                    publish(ring, rec, track, Chunk { pts: pts_of(clk.base, clk.emitted), data: v });
                    clk.emitted += frames as i64;
                    let _ = cap.ReleaseBuffer(frames);
                }
                // loopback delivers nothing while silent: pad with zeros based on the wall clock
                pad_silence(ring, rec, track, &mut clk);
            }
            let _ = client.Stop();
            let _ = CloseHandle(ev);
        }
    }
    Ok(())
}

fn pad_silence(ring: &Arc<Mutex<AudioRing>>, rec: &RecTx, track: usize, clk: &mut Clock) {
    if !clk.started { clk.base = qpc_100ns(); clk.started = true; }
    let now = qpc_100ns();
    let expect = pts_of(clk.base, clk.emitted);
    if now - expect > 1_500_000 {
        let gap = ((now - expect - 500_000) * RATE as i64 / 10_000_000) as usize;
        push_silence(ring, rec, track, expect, gap);
        clk.emitted += gap as i64;
    }
}

/// Store in the replay ring and (if a recording is running) forward to its writer thread.
/// Lock order: ring, then recorder slot (same as the video path).
fn publish(ring: &Arc<Mutex<AudioRing>>, rec: &RecTx, track: usize, c: Chunk) {
    let mut r = ring.lock().unwrap();
    let copy = rec.lock().unwrap().as_ref().map(|_| Chunk { pts: c.pts, data: c.data.clone() });
    r.push(c);
    if let Some(cp) = copy { if let Some(tx) = rec.lock().unwrap().as_ref() { let _ = tx.send(RecMsg::Audio(track, cp)); } }
}

fn push_silence(ring: &Arc<Mutex<AudioRing>>, rec: &RecTx, track: usize, pts: i64, frames: usize) {
    publish(ring, rec, track, Chunk { pts, data: vec![0i16; frames * 2] });
}
