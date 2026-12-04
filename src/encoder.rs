use crate::mux::{RecMsg, RecTx};
use crate::ring::{VideoInfo, VideoRing};
use crate::util::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::*;
use windows::Win32::System::Variant::VARIANT;

/// `fence`/`val`: the GPU colour conversion that produced `tex` is complete once the fence reaches `val`.
pub struct Frame { pub tex: ID3D11Texture2D, pub pts: i64, pub dur: i64, pub fence: ID3D11Fence, pub val: u64, pub repeat: bool }

pub struct Params { pub w: u32, pub h: u32, pub fps: u32, pub bitrate: u32, pub hevc: bool, pub quality: u32 }

/// State shared between capture thread (producer) and encoder thread.
pub struct Shared {
    pub frames: Mutex<VecDeque<Frame>>,
    pub wake: isize, // Win32 auto-reset event handle
    pub stop: AtomicBool,
}
impl Shared {
    pub fn new() -> Arc<Shared> {
        let h = unsafe { CreateEventW(None, false, false, None).unwrap() };
        Arc::new(Shared { frames: Mutex::new(VecDeque::new()), wake: h.0 as isize, stop: AtomicBool::new(false) })
    }
    pub fn signal(&self) { unsafe { let _ = SetEvent(HANDLE(self.wake as *mut _)); } }
}

pub fn pack(a: u32, b: u32) -> u64 { ((a as u64) << 32) | b as u64 }

fn set_u32(api: &ICodecAPI, name: &str, key: &GUID, v: u32) {
    unsafe { if let Err(e) = api.SetValue(key, &VARIANT::from(v)) { log(&format!("codecapi {name}={v} failed: {:?}", e.code())); } }
}

pub struct Encoder {
    mft: IMFTransform,
    is_async: bool,
    provides: bool,
    out_size: u32,
    ring: Arc<Mutex<VideoRing>>,
    rec: RecTx,
    out_bytes: u64,
    last_out_pts: i64,
    nonmono: u32,
    pi_ms: f64,
    pub name: String,
}

impl Encoder {
    pub fn new(device: &ID3D11Device, p: &Params, ring: Arc<Mutex<VideoRing>>, rec: RecTx) -> Result<Encoder> {
        unsafe {
            let sub = if p.hevc { MFVideoFormat_HEVC } else { MFVideoFormat_H264 };
            let mut token = 0u32;
            let mut mgr: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut token, &mut mgr)?;
            let mgr = mgr.unwrap();
            mgr.ResetDevice(device, token)?;

            let in_info = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_NV12 };
            let out_info = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: sub };
            let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
            let mut n = 0u32;
            MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                      Some(&in_info), Some(&out_info), &mut acts, &mut n)?;
            if n == 0 { return Err(Error::new(E_FAIL, "no hardware video encoder found")); }
            let list = std::slice::from_raw_parts(acts, n as usize);
            let mut last_err = Error::new(E_FAIL, "no usable encoder");
            let mut result = None;
            for a in list {
                let Some(a) = a else { continue };
                match Self::setup(a, &mgr, token, p, sub, ring.clone(), rec.clone()) {
                    Ok(e) => { result = Some(e); break; }
                    Err(e) => { log(&format!("encoder candidate failed: {e}")); last_err = e; }
                }
            }
            CoTaskMemFree(Some(acts as *const _));
            result.ok_or(last_err)
        }
    }

    unsafe fn setup(act: &IMFActivate, mgr: &IMFDXGIDeviceManager, _token: u32, p: &Params, sub: GUID, ring: Arc<Mutex<VideoRing>>, rec: RecTx) -> Result<Encoder> {
        let mut name = String::new();
        let mut buf = [0u16; 128]; let mut len = 0u32;
        if act.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buf, Some(&mut len)).is_ok() { name = String::from_utf16_lossy(&buf[..len as usize]); }
        let mft: IMFTransform = act.ActivateObject()?;
        let attrs = mft.GetAttributes()?;
        let is_async = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
        if is_async { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?; }
        let lowlat = std::env::var("LR_LOWLAT").map_or(false, |v| v == "1"); // OFF: lets the MFT keep several frames in flight (replay needs no low latency)
        if lowlat { let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1); }
        mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)?;

        // codec tuning (before types, as required by most MFTs)
        if let Ok(api) = mft.cast::<ICodecAPI>() {
            set_u32(&api, "AVEncCommonRateControlMode", &CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR.0 as u32);
            set_u32(&api, "AVEncCommonMeanBitRate", &CODECAPI_AVEncCommonMeanBitRate, p.bitrate);
            set_u32(&api, "AVEncMPVGOPSize", &CODECAPI_AVEncMPVGOPSize, p.fps);                // 1 s keyframe interval
            set_u32(&api, "AVEncCommonQualityVsSpeed", &CODECAPI_AVEncCommonQualityVsSpeed, p.quality);
            if !lowlat { /* allow the MFT to keep several frames in flight */ } else if let Err(e) = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true)) { log(&format!("LowLatencyMode failed {:?}", e.code())); }
        }

        let out_t = MFCreateMediaType()?;
        out_t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        out_t.SetGUID(&MF_MT_SUBTYPE, &sub)?;
        out_t.SetUINT32(&MF_MT_AVG_BITRATE, p.bitrate)?;
        out_t.SetUINT64(&MF_MT_FRAME_SIZE, pack(p.w, p.h))?;
        out_t.SetUINT64(&MF_MT_FRAME_RATE, pack(p.fps, 1))?;
        out_t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        out_t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        out_t.SetUINT32(&MF_MT_MPEG2_PROFILE, if p.hevc { 1 } else { 100 })?; // HEVC Main / H.264 High
        out_t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        out_t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        out_t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        out_t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        mft.SetOutputType(0, &out_t, 0)?;

        let in_t = MFCreateMediaType()?;
        in_t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        in_t.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        in_t.SetUINT64(&MF_MT_FRAME_SIZE, pack(p.w, p.h))?;
        in_t.SetUINT64(&MF_MT_FRAME_RATE, pack(p.fps, 1))?;
        in_t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
        in_t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        in_t.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        in_t.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        in_t.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        in_t.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
        mft.SetInputType(0, &in_t, 0)?;

        let osi = mft.GetOutputStreamInfo(0)?;
        let provides = osi.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;

        let mut info = VideoInfo { width: p.w, height: p.h, fps: p.fps, bitrate: p.bitrate, hevc: p.hevc, seq_header: None, encoder: name.clone() };
        if let Ok(t) = mft.GetOutputCurrentType(0) { info.seq_header = read_seq_header(&t); }
        ring.lock().unwrap().info = Some(info);
        log(&format!("encoder: {name} async={is_async} provides_samples={provides}"));
        Ok(Encoder { mft, is_async, provides, out_size: osi.cbSize.max(1 << 20), ring, rec, out_bytes: 0, last_out_pts: i64::MIN, nonmono: 0, pi_ms: 0.0, name })
    }

    /// Runs until `shared.stop`. Event-driven: sleeps on a kernel event, no polling.
    pub fn run(mut self, shared: Arc<Shared>) {
        let events: Arc<Mutex<VecDeque<u32>>> = Arc::new(Mutex::new(VecDeque::new()));
        if self.is_async {
            if let Ok(gen) = self.mft.cast::<IMFMediaEventGenerator>() {
                let gen = Sendable(gen); let ev = events.clone(); let wake = shared.wake;
                std::thread::Builder::new().name("mft-events".into()).spawn(move || unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                    let gen = gen;
                    while let Ok(e) = gen.0.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) {
                        if let Ok(t) = e.GetType() { ev.lock().unwrap().push_back(t); }
                        let _ = SetEvent(HANDLE(wake as *mut _));
                    }
                }).ok();
            }
        }
        let mut need_input = 0u32;
        let fence_ev = unsafe { CreateEventW(None, false, false, None).unwrap() };
        let (mut t_feed, mut t_drain, mut n_need, mut n_out, mut t_rep) = (0f64, 0f64, 0u32, 0u32, std::time::Instant::now());
        loop {
            unsafe { WaitForSingleObject(HANDLE(shared.wake as *mut _), INFINITE); }
            if shared.stop.load(Ordering::Relaxed) { break; }
            if t_rep.elapsed().as_secs() >= 5 { log(&format!("enc: need={n_need} out={n_out} feed_ms={:.0} (ProcessInput {:.0}) drain_ms={:.0} nonmono={}", t_feed*1e3, self.pi_ms, t_drain*1e3, self.nonmono)); t_feed=0.0; t_drain=0.0; self.pi_ms=0.0; n_need=0; n_out=0; t_rep = std::time::Instant::now(); }
            if self.is_async {
                loop {
                    let ev = events.lock().unwrap().pop_front();
                    let Some(t) = ev else { break };
                    if t == METransformNeedInput.0 as u32 { need_input += 1; n_need += 1; }
                    else if t == METransformHaveOutput.0 as u32 { let a = std::time::Instant::now(); self.drain(); t_drain += a.elapsed().as_secs_f64(); n_out += 1; }
                }
            } else {
                need_input = 1;
            }
            while need_input > 0 {
                let f = shared.frames.lock().unwrap().pop_front();
                let Some(f) = f else { break };
                // wait (here, not on the capture thread) until the GPU has finished converting this frame
                unsafe {
                    if f.fence.GetCompletedValue() < f.val && f.fence.SetEventOnCompletion(f.val, fence_ev).is_ok() { WaitForSingleObject(fence_ev, 2000); }
                }
                let a = std::time::Instant::now();
                if let Err(e) = self.feed(&f) { log(&format!("ProcessInput failed: {e}")); }
                t_feed += a.elapsed().as_secs_f64();
                need_input -= 1;
                if !self.is_async { self.drain(); need_input = 1; }
            }
        }
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0);
        }
        log(&format!("encoder stopped, total out {:.1} MB", self.out_bytes as f64 / 1e6));
    }

    fn feed(&mut self, f: &Frame) -> Result<()> {
        unsafe {
            let buf = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &f.tex, 0, false)?;
            if let Ok(b2) = buf.cast::<IMF2DBuffer>() { if let Ok(len) = b2.GetContiguousLength() { buf.SetCurrentLength(len)?; } }
            let s = MFCreateSample()?;
            s.AddBuffer(&buf)?;
            s.SetSampleTime(f.pts)?;
            s.SetSampleDuration(f.dur)?;
            let t = std::time::Instant::now();
            let r = self.mft.ProcessInput(0, &s, 0);
            self.pi_ms += t.elapsed().as_secs_f64() * 1e3;
            r
        }
    }

    fn drain(&mut self) {
        unsafe {
            loop {
                let own = if self.provides { None } else {
                    let s = MFCreateSample().ok();
                    if let (Some(s), Ok(b)) = (&s, MFCreateMemoryBuffer(self.out_size)) { let _ = s.AddBuffer(&b); }
                    s
                };
                let mut out = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: std::mem::ManuallyDrop::new(own), dwStatus: 0, pEvents: std::mem::ManuallyDrop::new(None) }];
                let mut status = 0u32;
                let r = self.mft.ProcessOutput(0, &mut out, &mut status);
                let sample = std::mem::ManuallyDrop::take(&mut out[0].pSample);
                let _ = std::mem::ManuallyDrop::take(&mut out[0].pEvents);
                match r {
                    Ok(()) => {
                        if let Some(s) = sample { self.store(&s); }
                        if self.is_async { return; } // one output per HaveOutput event
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return,
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        if let Ok(t) = self.mft.GetOutputAvailableType(0, 0) { let _ = self.mft.SetOutputType(0, &t, 0); }
                        if let Ok(t) = self.mft.GetOutputCurrentType(0) {
                            if let Some(h) = read_seq_header(&t) { if let Some(i) = self.ring.lock().unwrap().info.as_mut() { i.seq_header = Some(h); } }
                        }
                    }
                    Err(e) => { log(&format!("ProcessOutput: {e}")); return; }
                }
            }
        }
    }

    fn store(&mut self, s: &IMFSample) {
        unsafe {
            let Ok(buf) = s.ConvertToContiguousBuffer() else { return };
            let (mut p, mut max, mut len) = (std::ptr::null_mut(), 0u32, 0u32);
            if buf.Lock(&mut p, Some(&mut max), Some(&mut len)).is_err() { return; }
            let pts = s.GetSampleTime().unwrap_or(0);
            let key = s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0;
            {
                let mut r = self.ring.lock().unwrap();
                let pk = r.push_bytes(pts, key, std::slice::from_raw_parts(p, len as usize));
                if let Some(tx) = self.rec.lock().unwrap().as_ref() { let _ = tx.send(RecMsg::Video(pk)); }
            }
            let _ = buf.Unlock();
            self.out_bytes += len as u64;
            if pts < self.last_out_pts { self.nonmono += 1; }
            self.last_out_pts = pts;
        }
    }
}

pub fn read_seq_header(t: &IMFMediaType) -> Option<Vec<u8>> {
    unsafe {
        let n = t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).ok()?;
        let mut v = vec![0u8; n as usize];
        t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut v, None).ok()?;
        Some(v)
    }
}
