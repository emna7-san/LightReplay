use crate::util::*;
use windows::core::*;
use windows::Win32::System::Com::*;

/// Decode-side check of a saved file (writes a report to the log).
pub fn verify(path: &str) {
    use windows::Win32::Media::MediaFoundation::*;
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
        let p = wide(path);
        let rd = match MFCreateSourceReaderFromURL(PCWSTR(p.as_ptr()), None) { Ok(r) => r, Err(e) => { log(&format!("verify open failed: {e}")); return; } };
        let (mut v, mut a) = (0u32, 0u32);
        let (mut vfirst, mut vlast, mut afirst, mut alast) = (-1i64, 0i64, -1i64, 0i64);
        let mut keyframes = 0u32;
        let mut done = [false; 2];
        let _ = rd.SetStreamSelection(0xFFFFFFFE, false);
        // read raw (compressed) samples from the first video and first audio stream
        for (i, idx) in [MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32].iter().enumerate() {
            let _ = rd.SetStreamSelection(*idx, true);
            let _ = i;
        }
        while !(done[0] && done[1]) {
            let (mut si, mut fl, mut ts) = (0u32, 0u32, 0i64);
            let mut s: Option<IMFSample> = None;
            if rd.ReadSample(MF_SOURCE_READER_ANY_STREAM.0 as u32, 0, Some(&mut si), Some(&mut fl), Some(&mut ts), Some(&mut s)).is_err() { break; }
            if fl & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 { if si == 0 { done[0] = true } else { done[1] = true }; if si > 1 || (done[0] && si != 0) { done[1] = true; } if done[0] && done[1] { break; } continue; }
            let Some(s) = s else { continue };
            let is_video = rd.GetCurrentMediaType(si).ok().and_then(|t| t.GetGUID(&MF_MT_MAJOR_TYPE).ok()) == Some(MFMediaType_Video);
            if is_video { v += 1; if vfirst < 0 { vfirst = ts; } vlast = ts; if s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0 { keyframes += 1; } }
            else { a += 1; if afirst < 0 { afirst = ts; } alast = ts; }
            if fl & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 { break; }
        }
        let dur = (vlast - vfirst) as f64 / 1e7;
        log(&format!("verify: video samples={v} keyframes={keyframes} span={dur:.2}s avg_fps={:.1} | audio samples={a} span={:.2}s (start v={:.3}s a={:.3}s)",
            if dur > 0.0 { v as f64 / dur } else { 0.0 }, (alast - afirst) as f64 / 1e7, vfirst as f64 / 1e7, afirst as f64 / 1e7));
    }
}
