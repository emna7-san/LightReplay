use crate::audio;
use crate::capture;
use crate::config::Config;
use crate::mux::*;
use crate::ring::*;
use crate::util::*;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::Instant;
use windows::Win32::System::Com::*;
use windows::Win32::Media::MediaFoundation::{MFStartup, MF_VERSION, MFSTARTUP_FULL};

struct Pipeline {
    video: Arc<Mutex<VideoRing>>,
    sys: Arc<Mutex<AudioRing>>,
    mic: Arc<Mutex<AudioRing>>,
    stop: Arc<AtomicBool>,
    rec_tx: RecTx,
    threads: Vec<JoinHandle<()>>,
}

struct Rec { stats: Arc<RecStats>, handle: JoinHandle<windows::core::Result<()>>, path: PathBuf, _started: Instant }

#[derive(Default, Clone)]
pub struct Status {
    pub running: bool, pub replay_on: bool, pub recording: bool,
    pub rec_secs: f64, pub rec_bytes: u64, pub rec_error: String,
    pub encoder: String, pub width: u32, pub height: u32, pub fps: u32, pub bitrate: u32, pub hevc: bool,
    pub ring_secs: f64, pub ring_bytes: usize, pub last_msg: String, pub out_dir: String,
    pub cap_fps: u32, pub dropped: u64,
}

pub struct Engine {
    pub cfg: Mutex<Config>,
    pipe: Mutex<Option<Pipeline>>,
    rec: Mutex<Option<Rec>>,
    saving: AtomicBool,
    last_msg: Mutex<String>,
}

static ENGINE: OnceLock<Engine> = OnceLock::new();
pub static NOTIFIER: OnceLock<fn(bool, String, String)> = OnceLock::new();

pub fn init(cfg: Config) -> &'static Engine {
    ENGINE.get_or_init(|| Engine { cfg: Mutex::new(cfg), pipe: Mutex::new(None), rec: Mutex::new(None), saving: AtomicBool::new(false), last_msg: Mutex::new(String::new()) })
}
pub fn get() -> &'static Engine { ENGINE.get().expect("engine") }

fn notify(ok: bool, title: &str, msg: &str) { if let Some(f) = NOTIFIER.get() { f(ok, title.to_string(), msg.to_string()); } }

fn path_str_for_note(cfg: &Config) -> String { cfg.output_dir().to_string_lossy().into_owned() }

fn timestamp() -> String {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    let t = unsafe { GetLocalTime() };
    format!("{:04}-{:02}-{:02}_{:02}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

fn start_pipeline(cfg: &Config) -> Pipeline {
    let video = Arc::new(Mutex::new(VideoRing::new(cfg.duration_secs)));
    let sys = Arc::new(Mutex::new(AudioRing::new(cfg.duration_secs)));
    let mic = Arc::new(Mutex::new(AudioRing::new(cfg.duration_secs)));
    video.lock().unwrap().enabled = cfg.replay_on;
    sys.lock().unwrap().enabled = cfg.replay_on;
    mic.lock().unwrap().enabled = cfg.replay_on;
    let stop = Arc::new(AtomicBool::new(false));
    let rec_tx: RecTx = Arc::new(Mutex::new(None));
    let mut threads = vec![];
    {
        let (c, v, s, r) = (cfg.clone(), video.clone(), stop.clone(), rec_tx.clone());
        threads.push(std::thread::Builder::new().name("capture".into()).spawn(move || capture::run(c, v, s, r)).unwrap());
    }
    if cfg.audio_system {
        let (r, s, t) = (sys.clone(), stop.clone(), rec_tx.clone());
        threads.push(std::thread::Builder::new().name("audio-sys".into()).spawn(move || audio::run(true, r, s, t, 0)).unwrap());
    }
    if cfg.audio_mic {
        let (r, s, t) = (mic.clone(), stop.clone(), rec_tx.clone());
        let track = if cfg.audio_system { 1 } else { 0 };
        threads.push(std::thread::Builder::new().name("audio-mic".into()).spawn(move || audio::run(false, r, s, t, track)).unwrap());
    }
    Pipeline { video, sys, mic, stop, rec_tx, threads }
}

fn stop_pipeline(p: Pipeline) {
    p.stop.store(true, Ordering::SeqCst);
    for t in p.threads { let _ = t.join(); }
}

impl Engine {
    fn set_msg(&self, m: &str) { *self.last_msg.lock().unwrap() = m.to_string(); }

    /// Run the pipeline exactly when something needs it (replay on, or a recording is active).
    pub fn reconcile(&self) {
        let cfg = self.cfg.lock().unwrap().clone();
        let recording = self.rec.lock().unwrap().is_some();
        let mut pipe = self.pipe.lock().unwrap();
        let want = cfg.replay_on || recording;
        if want && pipe.is_none() { *pipe = Some(start_pipeline(&cfg)); }
        else if !want { if let Some(p) = pipe.take() { stop_pipeline(p); } }
        if let Some(p) = pipe.as_ref() {
            { let mut v = p.video.lock().unwrap(); v.enabled = cfg.replay_on; if !cfg.replay_on { v.clear(); } }
            for a in [&p.sys, &p.mic] { let mut g = a.lock().unwrap(); g.enabled = cfg.replay_on; if !cfg.replay_on { g.clear(); } }
        }
    }

    pub fn set_replay(&self, on: bool) {
        { let mut c = self.cfg.lock().unwrap(); c.replay_on = on; c.save(); }
        self.reconcile();
        self.set_msg(if on { "リプレイ: ON" } else { "リプレイ: OFF" });
    }

    pub fn toggle_replay(&self) { let on = !self.cfg.lock().unwrap().replay_on; self.set_replay(on); notify(true, "LightReplay", if on { "リプレイ ON" } else { "リプレイ OFF" }); }

    pub fn is_recording(&self) -> bool { self.rec.lock().unwrap().is_some() }

    pub fn toggle_record(&'static self) {
        if self.is_recording() { self.stop_recording(); } else if let Err(e) = self.start_recording() { self.set_msg(&e); notify(false, "録画を開始できません", &e); }
    }

    pub fn start_recording(&self) -> Result<(), String> {
        if self.is_recording() { return Ok(()); }
        let cfg = self.cfg.lock().unwrap().clone();
        {
            let mut pipe = self.pipe.lock().unwrap();
            if pipe.is_none() { *pipe = Some(start_pipeline(&cfg)); }
        }
        // wait (briefly) for the encoder to come up
        let t = Instant::now();
        loop {
            let ready = self.pipe.lock().unwrap().as_ref().map_or(false, |p| p.video.lock().unwrap().info.is_some());
            if ready { break; }
            if t.elapsed().as_secs() >= 4 { self.reconcile(); return Err("エンコーダを初期化できません (log.txt 参照)".into()); }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let pipe = self.pipe.lock().unwrap();
        let p = pipe.as_ref().unwrap();
        let _ = std::fs::create_dir_all(cfg.output_dir());
        let path = cfg.output_dir().join(format!("Rec_{}{}.mp4", game_tag(cfg.name_game), timestamp()));
        let n_audio = cfg.audio_system as usize + cfg.audio_mic as usize;

        let v = p.video.lock().unwrap();
        let Some(meta) = Meta::from_ring(&v) else { return Err("エンコーダ未初期化".into()) };
        let (tx, stats, handle) = spawn_recorder(path.clone(), meta, n_audio);
        // pre-roll: start from the most recent keyframe (up to 1 s before the button press) when the replay buffer has data
        let pre = v.since_last_key();
        let t0 = pre.first().map(|p| p.pts);
        for pk in pre { let _ = tx.send(RecMsg::Video(pk)); }
        if let Some(t0) = t0 {
            let mut tracks: Vec<&Arc<Mutex<AudioRing>>> = vec![];
            if cfg.audio_system { tracks.push(&p.sys); }
            if cfg.audio_mic { tracks.push(&p.mic); }
            for (ti, r) in tracks.iter().enumerate() {
                let g = r.lock().unwrap();
                for c in g.chunks.iter().filter(|c| c.pts + (c.data.len() as i64 / 2) * 10_000_000 / audio::RATE as i64 > t0) {
                    let _ = tx.send(RecMsg::Audio(ti, Chunk { pts: c.pts, data: c.data.clone() }));
                }
            }
        }
        *p.rec_tx.lock().unwrap() = Some(tx);
        drop(v);
        *self.rec.lock().unwrap() = Some(Rec { stats, handle, path, _started: Instant::now() });
        self.set_msg("録画中");
        log("recording started");
        notify(true, "録画を開始しました", &path_str_for_note(&cfg));
        Ok(())
    }

    pub fn stop_recording(&'static self) {
        let Some(rec) = self.rec.lock().unwrap().take() else { return };
        if let Some(p) = self.pipe.lock().unwrap().as_ref() {
            if let Some(tx) = p.rec_tx.lock().unwrap().take() { let _ = tx.send(RecMsg::Stop); }
        }
        std::thread::Builder::new().name("rec-finish".into()).spawn(move || {
            let r = rec.handle.join();
            let path = rec.path.to_string_lossy().into_owned();
            match r {
                Ok(Ok(())) => { crate::library::cleanup(&self.cfg.lock().unwrap().clone(), &rec.path); self.set_msg(&format!("録画を保存: {path}")); notify(true, "録画を保存しました", &path); }
                Ok(Err(e)) => { self.set_msg(&format!("録画保存エラー: {e}")); notify(false, "録画の保存に失敗", &e.to_string()); }
                Err(_) => { self.set_msg("録画スレッドが異常終了しました"); }
            }
            log(&format!("recording finished: {path}"));
            self.reconcile();
        }).unwrap();
    }

    /// Save the instant replay in the background.
    pub fn save_replay(&'static self, done: impl FnOnce(Result<String, String>) + Send + 'static) { self.save_replay_len(0, done) }

    /// `len_secs` = 0 uses the configured buffer length.
    pub fn save_replay_len(&'static self, len_secs: u32, done: impl FnOnce(Result<String, String>) + Send + 'static) {
        let mut cfg = self.cfg.lock().unwrap().clone();
        if len_secs > 0 { cfg.duration_secs = len_secs.min(cfg.duration_secs); }
        if !cfg.replay_on { let e = "リプレイがOFFです".to_string(); self.set_msg(&e); notify(false, "保存できません", &e); done(Err(e)); return; }
        let (video, sys, mic) = {
            let pipe = self.pipe.lock().unwrap();
            match pipe.as_ref() { Some(p) => (p.video.clone(), p.sys.clone(), p.mic.clone()), None => { done(Err("not running".into())); return; } }
        };
        if self.saving.swap(true, Ordering::SeqCst) { return; }
        std::thread::Builder::new().name("save".into()).spawn(move || {
            unsafe { let _ = CoInitializeEx(None, COINIT_MULTITHREADED); let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL); }
            if cfg.post_roll > 0 { std::thread::sleep(std::time::Duration::from_secs(cfg.post_roll as u64)); }
            let _ = std::fs::create_dir_all(cfg.output_dir());
            let path = cfg.output_dir().join(format!("Replay_{}{}.mp4", game_tag(cfg.name_game), timestamp()));
            let mut srcs = vec![];
            if cfg.audio_system { srcs.push(AudioSrc { ring: sys }); }
            if cfg.audio_mic { srcs.push(AudioSrc { ring: mic }); }
            let t = Instant::now();
            // with a post-roll the clip must also cover the extra seconds
            let r = save(&path, cfg.duration_secs, &video, &srcs).map_err(|e| e.to_string());
            if r.is_ok() { crate::library::cleanup(&cfg, &path); }
            log(&format!("save -> {:?} in {:?}", r, t.elapsed()));
            self.saving.store(false, Ordering::SeqCst);
            match &r {
                Ok(p) => { self.set_msg(&format!("リプレイを保存: {p}")); notify(true, "リプレイを保存しました", p); }
                Err(e) => { self.set_msg(&format!("保存失敗: {e}")); notify(false, "保存に失敗しました", e); }
            }
            done(r);
        }).unwrap();
    }

    /// Lossless PNG screenshot of the configured monitor, on a short-lived thread.
    pub fn screenshot(&'static self) {
        let cfg = self.cfg.lock().unwrap().clone();
        std::thread::Builder::new().name("shot".into()).spawn(move || {
            match crate::shot::capture(&cfg) {
                Ok(p) => { if cfg.shot_clip { crate::library::copy_file_to_clipboard(std::path::Path::new(&p)); } crate::library::cleanup(&cfg, std::path::Path::new(&p)); self.set_msg(&format!("スクリーンショット: {p}")); notify(true, "スクリーンショットを保存しました", &p); }
                Err(e) => { self.set_msg(&format!("スクリーンショット失敗: {e}")); notify(false, "スクリーンショットに失敗", &e.to_string()); }
            }
        }).ok();
    }

    /// Apply edited settings. Encoding settings rebuild the pipeline (this resets the replay buffer).
    pub fn apply(&self, new: Config) -> Result<(), String> {
        let changed = self.cfg.lock().unwrap().pipeline_key() != new.pipeline_key();
        if changed && self.is_recording() { return Err("録画中はエンコード設定を変更できません".into()); }
        new.save();
        *self.cfg.lock().unwrap() = new;
        if changed {
            if let Some(p) = self.pipe.lock().unwrap().take() { stop_pipeline(p); }
            self.reconcile();
            self.set_msg("設定を適用しました (バッファをリセット)");
        } else { self.reconcile(); self.set_msg("設定を保存しました"); }
        Ok(())
    }

    pub fn status(&self) -> Status {
        let cfg = self.cfg.lock().unwrap().clone();
        let mut s = Status { replay_on: cfg.replay_on, out_dir: cfg.output_dir().to_string_lossy().into_owned(), last_msg: self.last_msg.lock().unwrap().clone(), ..Default::default() };
        if let Some(p) = self.pipe.lock().unwrap().as_ref() {
            s.running = true;
            let v = p.video.lock().unwrap();
            if let Some(i) = &v.info { s.encoder = i.encoder.clone(); s.width = i.width; s.height = i.height; s.fps = i.fps; s.bitrate = i.bitrate; s.hevc = i.hevc; }
            s.ring_secs = v.span_secs(); s.ring_bytes = v.bytes;
            s.cap_fps = CAP_FPS.load(Ordering::Relaxed); s.dropped = CAP_DROPPED.load(Ordering::Relaxed);
        }
        if let Some(r) = self.rec.lock().unwrap().as_ref() {
            s.recording = true;
            let f = r.stats.first_pts.load(Ordering::Relaxed);
            if f >= 0 { s.rec_secs = (r.stats.last_pts.load(Ordering::Relaxed) - f) as f64 / 1e7; }
            s.rec_bytes = std::fs::metadata(&r.path).map(|m| m.len()).unwrap_or(0);
            if r.stats.failed.load(Ordering::Relaxed) { s.rec_error = r.stats.error.lock().unwrap().clone(); }
        }
        s
    }

    pub fn shutdown(&'static self) {
        if self.is_recording() {
            let rec = self.rec.lock().unwrap().take();
            if let (Some(rec), Some(p)) = (rec, self.pipe.lock().unwrap().as_ref()) {
                if let Some(tx) = p.rec_tx.lock().unwrap().take() { let _ = tx.send(RecMsg::Stop); }
                let _ = rec.handle.join();
            }
        }
        if let Some(p) = self.pipe.lock().unwrap().take() { stop_pipeline(p); }
    }
}
