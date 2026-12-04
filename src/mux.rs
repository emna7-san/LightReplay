use crate::audio::RATE;
use crate::encoder::pack;
use crate::ring::*;
use crate::util::*;
use std::path::Path;
use std::sync::atomic::{AtomicI64, AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use windows::core::*;
use windows::Win32::Foundation::E_FAIL;
use windows::Win32::Media::MediaFoundation::*;

pub struct Meta { pub w: u32, pub h: u32, pub fps: u32, pub bitrate: u32, pub hevc: bool, pub seq: Option<Vec<u8>> }

impl Meta {
    pub fn from_ring(r: &VideoRing) -> Option<Meta> {
        r.info.as_ref().map(|i| Meta { w: i.width, h: i.height, fps: i.fps, bitrate: i.bitrate, hevc: i.hevc, seq: i.seq_header.clone() })
    }
}

/// MP4 writer. Video is a bit-exact passthrough of the encoder's packets (no re-encode);
/// audio is PCM that the sink writer turns into AAC 192 kbps.
pub struct MuxWriter {
    wr: IMFSinkWriter, vi: u32, aidx: Vec<u32>,
    t0: Option<i64>, pending: Option<Packet>, a_end: Vec<i64>, fps: u32,
}

impl MuxWriter {
    pub fn new(path: &Path, m: &Meta, n_audio: usize, fragmented: bool) -> Result<MuxWriter> {
        unsafe {
            let wide_path = wide(&path.to_string_lossy());
            let mut a: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut a, 2)?;
            let a = a.unwrap();
            a.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, if fragmented { &MFTranscodeContainerType_FMPEG4 } else { &MFTranscodeContainerType_MPEG4 })?;
            let wr = MFCreateSinkWriterFromURL(PCWSTR(wide_path.as_ptr()), None, &a)?;

            let vt = MFCreateMediaType()?;
            vt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            vt.SetGUID(&MF_MT_SUBTYPE, if m.hevc { &MFVideoFormat_HEVC } else { &MFVideoFormat_H264 })?;
            vt.SetUINT32(&MF_MT_AVG_BITRATE, m.bitrate)?;
            vt.SetUINT64(&MF_MT_FRAME_SIZE, pack(m.w, m.h))?;
            vt.SetUINT64(&MF_MT_FRAME_RATE, pack(m.fps, 1))?;
            vt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
            vt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            vt.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            vt.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            vt.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            vt.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            if let Some(s) = &m.seq { let _ = vt.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, s); }
            let vi = wr.AddStream(&vt)?;
            wr.SetInputMediaType(vi, &vt, None)?;

            let mut aidx = vec![];
            for _ in 0..n_audio {
                let at = MFCreateMediaType()?;
                at.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                at.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
                at.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                at.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
                at.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                at.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)?; // 192 kbps (AAC stereo max)
                at.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 1)?;
                at.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
                at.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)?;
                let idx = wr.AddStream(&at)?;
                let it = MFCreateMediaType()?;
                it.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                it.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
                it.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                it.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
                it.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
                it.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
                it.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE * 4)?;
                wr.SetInputMediaType(idx, &it, None)?;
                aidx.push(idx);
            }
            wr.BeginWriting()?;
            Ok(MuxWriter { wr, vi, aidx, t0: None, pending: None, a_end: vec![i64::MIN; n_audio], fps: m.fps })
        }
    }

    pub fn has_t0(&self) -> bool { self.t0.is_some() }
    pub fn t0(&self) -> Option<i64> { self.t0 }

    /// Packets must arrive in order; the first one must be a keyframe.
    pub fn write_video(&mut self, p: Packet) -> Result<()> {
        if self.t0.is_none() { self.t0 = Some(p.pts); }
        if let Some(prev) = self.pending.take() {
            let dur = (p.pts - prev.pts).max(1);
            self.emit(&prev, dur)?;
        }
        self.pending = Some(p);
        Ok(())
    }

    fn emit(&mut self, p: &Packet, dur: i64) -> Result<()> {
        unsafe {
            let n = p.data.len();
            let mb = MFCreateMemoryBuffer(n as u32)?;
            let mut d = std::ptr::null_mut();
            mb.Lock(&mut d, None, None)?;
            p.data.read_into(std::slice::from_raw_parts_mut(d, n));
            mb.Unlock()?;
            mb.SetCurrentLength(n as u32)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&mb)?;
            s.SetSampleTime(p.pts - self.t0.unwrap())?;
            s.SetSampleDuration(dur)?;
            if p.key { s.SetUINT32(&MFSampleExtension_CleanPoint, 1)?; }
            self.wr.WriteSample(self.vi, &s)
        }
    }

    /// Audio chunks may overlap / precede t0; they are trimmed so every track is gap-free and starts at the video start.
    pub fn write_audio(&mut self, ti: usize, c: &Chunk) -> Result<()> {
        let Some(t0) = self.t0 else { return Ok(()) };
        if ti >= self.aidx.len() { return Ok(()); }
        let frames = c.data.len() / 2;
        let end = c.pts + frames as i64 * 10_000_000 / RATE as i64;
        let min_start = t0.max(self.a_end[ti]);
        if end <= min_start { return Ok(()); }
        let skip = if c.pts < min_start { ((min_start - c.pts) * RATE as i64 / 10_000_000) as usize } else { 0 };
        if skip >= frames { return Ok(()); }
        let start = c.pts + skip as i64 * 10_000_000 / RATE as i64;
        let bytes = (frames - skip) * 4;
        unsafe {
            let mb = MFCreateMemoryBuffer(bytes as u32)?;
            let mut p = std::ptr::null_mut();
            mb.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(c.data[skip * 2..].as_ptr() as *const u8, p, bytes);
            mb.Unlock()?;
            mb.SetCurrentLength(bytes as u32)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&mb)?;
            s.SetSampleTime(start - t0)?;
            let dur = (frames - skip) as i64 * 10_000_000 / RATE as i64;
            s.SetSampleDuration(dur)?;
            self.a_end[ti] = start + dur;
            self.wr.WriteSample(self.aidx[ti], &s)
        }
    }

    pub fn finish(mut self) -> Result<()> {
        if let Some(p) = self.pending.take() { let d = 10_000_000 / self.fps.max(1) as i64; self.emit(&p, d)?; }
        unsafe { self.wr.Finalize() }
    }
}

pub struct AudioSrc { pub ring: Arc<Mutex<AudioRing>> }

/// Instant-replay save: last `secs` seconds, written from the ring on a background thread.
pub fn save(path: &Path, secs: u32, vring: &Arc<Mutex<VideoRing>>, audio: &[AudioSrc]) -> Result<String> {
    let (pkts, meta) = {
        let r = vring.lock().unwrap();
        let Some(m) = Meta::from_ring(&r) else { return Err(Error::new(E_FAIL, "not recording yet")) };
        (r.snapshot(secs), m)
    };
    if pkts.is_empty() { return Err(Error::new(E_FAIL, "buffer is empty")); }
    let t0 = pkts[0].pts;
    let t_end = pkts.last().unwrap().pts;
    let mut tracks: Vec<Vec<Chunk>> = vec![];
    for a in audio {
        let g = a.ring.lock().unwrap();
        tracks.push(g.chunks.iter()
            .filter(|c| c.pts + (c.data.len() as i64 / 2) * 10_000_000 / RATE as i64 > t0 && c.pts <= t_end)
            .map(|c| Chunk { pts: c.pts, data: c.data.clone() }).collect());
    }
    let mut w = MuxWriter::new(path, &meta, tracks.len(), false)?;
    let mut cur = vec![0usize; tracks.len()];
    for p in pkts {
        let ts = p.pts;
        w.write_video(p)?;
        for ti in 0..tracks.len() {
            while cur[ti] < tracks[ti].len() && tracks[ti][cur[ti]].pts <= ts { w.write_audio(ti, &tracks[ti][cur[ti]])?; cur[ti] += 1; }
        }
    }
    for ti in 0..tracks.len() { while cur[ti] < tracks[ti].len() { w.write_audio(ti, &tracks[ti][cur[ti]])?; cur[ti] += 1; } }
    w.finish()?;
    Ok(path.to_string_lossy().into_owned())
}

// ---------------------------------------------------------------- manual recording

pub enum RecMsg { Video(Packet), Audio(usize, Chunk), Stop }
pub type RecTx = Arc<Mutex<Option<Sender<RecMsg>>>>;

pub struct RecStats {
    pub first_pts: AtomicI64, pub last_pts: AtomicI64, pub failed: AtomicBool, pub error: Mutex<String>,
}

/// Writer thread for a manual recording: consumes the same encoded packets the ring gets (no second encode).
pub fn spawn_recorder(path: std::path::PathBuf, meta: Meta, n_audio: usize) -> (Sender<RecMsg>, Arc<RecStats>, std::thread::JoinHandle<Result<()>>) {
    let (tx, rx): (Sender<RecMsg>, Receiver<RecMsg>) = channel();
    let stats = Arc::new(RecStats { first_pts: AtomicI64::new(-1), last_pts: AtomicI64::new(0), failed: AtomicBool::new(false), error: Mutex::new(String::new()) });
    let st = stats.clone();
    let h = std::thread::Builder::new().name("recorder".into()).spawn(move || -> Result<()> {
        unsafe {
            use windows::Win32::System::Com::*;
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
        }
        let mut w = MuxWriter::new(&path, &meta, n_audio, true)?; // fragmented MP4: a crash or power loss cannot ruin the file
        let mut held: Vec<(usize, Chunk)> = vec![];
        let mut res: Result<()> = Ok(());
        while let Ok(m) = rx.recv() {
            if res.is_err() { if matches!(m, RecMsg::Stop) { break; } continue; } // drain after a failure
            let r = match m {
                RecMsg::Video(p) => {
                    if !w.has_t0() && !p.key { continue; }
                    let first = !w.has_t0();
                    let pts = p.pts;
                    let r = w.write_video(p);
                    if first {
                        st.first_pts.store(pts, Ordering::Relaxed);
                        for (ti, c) in held.drain(..) { let _ = w.write_audio(ti, &c); }
                    }
                    st.last_pts.store(pts, Ordering::Relaxed);
                    r
                }
                RecMsg::Audio(ti, c) => {
                    if w.has_t0() { w.write_audio(ti, &c) } else { if held.len() < 600 { held.push((ti, c)); } Ok(()) }
                }
                RecMsg::Stop => break,
            };
            if let Err(e) = r { st.failed.store(true, Ordering::Relaxed); *st.error.lock().unwrap() = e.to_string(); res = Err(e); }
        }
        let fin = w.finish();
        res.and(fin)
    }).unwrap();
    (tx, stats, h)
}
