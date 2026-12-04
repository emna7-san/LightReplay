use crate::util::config_dir;
use std::path::PathBuf;
use windows::Win32::UI::Input::KeyboardAndMouse::*;

/// Set by the headless self-test so it never rewrites the user's config.ini.
pub static NO_PERSIST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[derive(Clone, Copy, PartialEq)]
pub enum Codec { H264, Hevc }

pub fn vk_name(vk: u32) -> Option<String> {
    Some(match vk {
        0x70..=0x87 => format!("F{}", vk - 0x6F),
        0x30..=0x39 | 0x41..=0x5A => (vk as u8 as char).to_string(),
        0x60..=0x69 => format!("Num{}", vk - 0x60),
        0x20 => "Space".into(), 0x2D => "Insert".into(), 0x2E => "Delete".into(), 0x24 => "Home".into(), 0x23 => "End".into(),
        0x21 => "PageUp".into(), 0x22 => "PageDown".into(), 0x26 => "Up".into(), 0x28 => "Down".into(), 0x25 => "Left".into(),
        0x27 => "Right".into(), 0x2C => "PrintScreen".into(), 0x13 => "Pause".into(), 0x09 => "Tab".into(), 0x0D => "Enter".into(),
        _ => return None,
    })
}
pub fn name_vk(n: &str) -> u32 {
    let u = n.to_ascii_uppercase();
    for vk in (0x08u32..=0x87).chain(0x00..0x01) { if vk_name(vk).map_or(false, |x| x.to_ascii_uppercase() == u) { return vk; } }
    0
}
pub fn is_fkey(vk: u32) -> bool { (0x70..=0x87).contains(&vk) }
pub fn hk_text(alt: bool, ctrl: bool, shift: bool, win: bool, vk: u32) -> String {
    let mut v: Vec<String> = vec![];
    if ctrl { v.push("Ctrl".into()); } if alt { v.push("Alt".into()); } if shift { v.push("Shift".into()); } if win { v.push("Win".into()); }
    v.push(vk_name(vk).unwrap_or_default());
    v.join("+")
}

#[derive(Clone, Default)]
pub struct Hk { pub text: String, pub mods: u32, pub vk: u32 }
impl Hk {
    pub fn parse(s: &str) -> Hk {
        let mut mods = MOD_NOREPEAT.0;
        let mut vk = 0u32;
        for part in s.split('+').map(|p| p.trim().to_ascii_uppercase()) {
            match part.as_str() {
                "ALT" => mods |= MOD_ALT.0,
                "CTRL" | "CONTROL" => mods |= MOD_CONTROL.0,
                "SHIFT" => mods |= MOD_SHIFT.0,
                "WIN" => mods |= MOD_WIN.0,
                "" => {}
                p => vk = name_vk(p),
            }
        }
        Hk { text: s.to_string(), mods, vk }
    }
}

#[derive(Clone)]
pub struct Config {
    pub hk_save: Hk,
    pub hk_overlay: Hk,
    pub hk_record: Hk,
    pub hk_replay: Hk,
    pub duration_secs: u32,
    pub codec: Codec,
    pub bitrate_mbps: u32, // 0 = auto
    pub fps: u32,          // 0 = monitor refresh rate
    pub monitor: u32,
    pub ring_disk: bool,
    pub quality_vs_speed: u32,
    pub output_dir_raw: String,
    pub audio_system: bool,
    pub audio_mic: bool,
    pub replay_on: bool,
    pub hk_shot: Hk,
    pub hk_stats: Hk,
    pub player_volume: u32,
    pub notify: bool,
    pub sound: bool,
    pub game_detect: bool,
    pub bg_start: bool,
    pub lang: String,
    pub post_roll: u32,
    pub shot_clip: bool,
    pub max_gb: u32,
    pub name_game: bool,
    pub desktop_capture: bool,
    pub sys_vol: u32,
    pub mic_vol: u32,
    pub mic_boost: u32,
    pub mic_dev: String,
    pub n_rep_saved: bool,
    pub n_rec_saved: bool,
    pub n_shot_saved: bool,
    pub n_rep_toggle: bool,
    pub n_rec_start: bool,
}

impl Config {
    pub fn shots_dir(&self) -> PathBuf { self.output_dir().join("Screenshots") }

    pub fn output_dir(&self) -> PathBuf {
        if !self.output_dir_raw.is_empty() { return PathBuf::from(&self.output_dir_raw); }
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default();
        home.join("Videos").join("LightReplay")
    }

    /// Settings that need the capture/encode pipeline to be rebuilt when changed.
    pub fn pipeline_key(&self) -> String {
        format!("{}|{}|{}|{}|{}|{}|{}|{}|{}|{}", self.duration_secs, self.codec == Codec::Hevc, self.bitrate_mbps, self.fps,
                self.monitor, self.ring_disk, self.quality_vs_speed, self.audio_system, self.audio_mic, self.desktop_capture)
    }

    fn path() -> PathBuf { config_dir().join("config.ini") }

    pub fn load() -> Config {
        let mut c = Config {
            hk_save: Hk::parse("Alt+F10"), hk_overlay: Hk::parse("Alt+X"), hk_record: Hk::parse("Alt+F9"), hk_replay: Hk::parse("Alt+F11"),
            duration_secs: 30, codec: Codec::H264, bitrate_mbps: 0, fps: 60, monitor: 0, ring_disk: true,
            quality_vs_speed: 80, output_dir_raw: String::new(), audio_system: true, audio_mic: false, replay_on: true,
            hk_shot: Hk::parse("Alt+F8"), hk_stats: Hk::parse("Alt+R"), player_volume: 50,
            notify: true, sound: true, game_detect: false, bg_start: true, lang: String::new(), post_roll: 0, shot_clip: false, max_gb: 0, name_game: true,
            desktop_capture: true, sys_vol: 100, mic_vol: 100, mic_boost: 0, mic_dev: String::new(),
            n_rep_saved: true, n_rec_saved: true, n_shot_saved: true, n_rep_toggle: true, n_rec_start: true,
        };
        let text = std::fs::read_to_string(Self::path()).unwrap_or_default();
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with(';') || line.starts_with('#') { continue; }
            let Some((k, v)) = line.split_once('=') else { continue };
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
            match k.as_str() {
                "hotkey" => c.hk_save = Hk::parse(v),
                "overlay_hotkey" => c.hk_overlay = Hk::parse(v),
                "record_hotkey" => c.hk_record = Hk::parse(v),
                "replay_toggle_hotkey" => c.hk_replay = Hk::parse(v),
                "duration" => c.duration_secs = v.parse().unwrap_or(30).clamp(5, 600),
                "codec" => c.codec = if v.eq_ignore_ascii_case("hevc") { Codec::Hevc } else { Codec::H264 },
                "bitrate_mbps" => c.bitrate_mbps = v.parse().unwrap_or(0),
                "fps" => c.fps = v.parse().unwrap_or(0),
                "monitor" => c.monitor = v.parse().unwrap_or(0),
                "ring_storage" => c.ring_disk = !v.eq_ignore_ascii_case("ram"),
                "quality" => c.quality_vs_speed = v.parse().unwrap_or(80).min(100),
                "output_dir" => c.output_dir_raw = v.to_string(),
                "audio_system" => c.audio_system = v != "0",
                "audio_mic" => c.audio_mic = v != "0",
                "replay_on" => c.replay_on = v != "0",
                "screenshot_hotkey" => c.hk_shot = Hk::parse(v),
                "stats_hotkey" => c.hk_stats = Hk::parse(v),
                "notify" => c.notify = v != "0",
                "sound" => c.sound = v != "0",
                "game_detect" => c.game_detect = v != "0",
                "bg_start" => c.bg_start = v != "0",
                "language" => c.lang = v.to_string(),
                "post_roll" => c.post_roll = v.parse().unwrap_or(0).min(60),
                "shot_clip" => c.shot_clip = v != "0",
                "max_gb" => c.max_gb = v.parse().unwrap_or(0),
                "name_game" => c.name_game = v != "0",
                "desktop_capture" => c.desktop_capture = v != "0",
                "sys_vol" => c.sys_vol = v.parse().unwrap_or(100).min(100),
                "mic_vol" => c.mic_vol = v.parse().unwrap_or(100).min(100),
                "mic_boost" => c.mic_boost = v.parse().unwrap_or(0).min(100),
                "mic_device" => c.mic_dev = v.to_string(),
                "n_rep_saved" => c.n_rep_saved = v != "0",
                "n_rec_saved" => c.n_rec_saved = v != "0",
                "n_shot_saved" => c.n_shot_saved = v != "0",
                "n_rep_toggle" => c.n_rep_toggle = v != "0",
                "n_rec_start" => c.n_rec_start = v != "0",
                "player_volume" => c.player_volume = v.parse().unwrap_or(50).min(100),
                _ => {}
            }
        }
        if !Self::path().exists() { c.save(); }
        c
    }

    pub fn save(&self) {
        if NO_PERSIST.load(std::sync::atomic::Ordering::Relaxed) { return; }
        let s = format!(
"; LightReplay 設定 (オーバーレイの設定画面からも変更できます。ホットキーはここで編集して再起動)\r\n\
hotkey = {}\r\n\
overlay_hotkey = {}\r\n\
record_hotkey = {}\r\n\
replay_toggle_hotkey = {}\r\n\
; リプレイとして遡る秒数\r\n\
duration = {}\r\n\
; h264 (互換性重視) または hevc (同画質で約35%小さい)\r\n\
codec = {}\r\n\
; 0 = 自動 (解像度×fps から高画質になるよう算出)。数値で固定も可 (Mbps)\r\n\
bitrate_mbps = {}\r\n\
; 0 = モニターのリフレッシュレートそのまま\r\n\
fps = {}\r\n\
monitor = {}\r\n\
; 0-100 エンコーダの品質/速度バランス (大きいほど高画質)\r\n\
quality = {}\r\n\
; disk = 一時ファイル(OSキャッシュ上、プロセスのメモリをほぼ使わない) / ram = プロセス内メモリ\r\n\
ring_storage = {}\r\n\
; 空なら ビデオフォルダ内の LightReplay (スクリーンショットはその中の Screenshots)\r\n\
output_dir = {}\r\n\
audio_system = {}\r\n\
audio_mic = {}\r\n\
replay_on = {}\r\n\
screenshot_hotkey = {}\r\n\
; ライブラリの動画を再生するときの音量 0-100\r\n\
player_volume = {}\r\n\
; 通知バルーン / 効果音\r\n\
notify = {}\r\n\
sound = {}\r\n\
; 1 = フルスクリーンのゲームを検出した時だけリプレイを動かす (それ以外は完全停止)\r\n\
game_detect = {}\r\n\
; 保存ボタンを押してから、さらに何秒録ってから保存するか (その瞬間の少し後まで含めたい時)\r\n\
post_roll = {}\r\n\
; スクリーンショットをクリップボードにもコピー\r\n\
shot_clip = {}\r\n\
; 保存フォルダの容量上限(GB)。超えると古いファイルから自動削除。0 = 無制限\r\n\
max_gb = {}\r\n\
; ファイル名にゲーム(アプリ)名を入れる\r\n\
name_game = {}\r\n\
; 1 = デスクトップ全体を録画 / 0 = 前面のウィンドウだけ録画 (音もそのアプリのみ)\r\n\
desktop_capture = {}\r\n\
; 音量 0-100 / マイクのブースト 0-100 / マイクのデバイスID (空 = 既定)\r\n\
sys_vol = {}\r\n\
mic_vol = {}\r\n\
mic_boost = {}\r\n\
mic_device = {}\r\n\
; 通知ごとのオン/オフ\r\n\
n_rep_saved = {}\r\n\
n_rec_saved = {}\r\n\
n_shot_saved = {}\r\n\
n_rep_toggle = {}\r\n\
n_rec_start = {}\r\n\
; 統計情報(FPS/GPU/CPU/RAM)を画面右上に出す\r\n\
stats_hotkey = {}\r\n\
; 1 = start quietly in the tray / 0 = open the overlay at launch\r\n\
bg_start = {}\r\n\
; ui language: empty = follow Windows, or ja en zh ko es fr de pt ru\r\n\
language = {}\r\n",
            self.hk_save.text, self.hk_overlay.text, self.hk_record.text, self.hk_replay.text, self.duration_secs,
            if self.codec == Codec::Hevc { "hevc" } else { "h264" }, self.bitrate_mbps, self.fps, self.monitor, self.quality_vs_speed,
            if self.ring_disk { "disk" } else { "ram" }, self.output_dir_raw, self.audio_system as u8, self.audio_mic as u8, self.replay_on as u8, self.hk_shot.text, self.player_volume,
            self.notify as u8, self.sound as u8, self.game_detect as u8, self.post_roll, self.shot_clip as u8, self.max_gb, self.name_game as u8,
            self.desktop_capture as u8, self.sys_vol, self.mic_vol, self.mic_boost, self.mic_dev,
            self.n_rep_saved as u8, self.n_rec_saved as u8, self.n_shot_saved as u8, self.n_rep_toggle as u8, self.n_rec_start as u8, self.hk_stats.text, self.bg_start as u8, self.lang);
        let _ = std::fs::write(Self::path(), s.as_bytes());
    }
}
