//! Media library: file listing, lazy shell thumbnails (background, cached, bounded), recycle-bin delete.
use crate::config::Config;
use crate::i18n::tr;
use crate::util::wide;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone)]
pub struct Item { pub path: PathBuf, pub name: String, pub size: u64, pub video: bool }

pub fn scan(cfg: &Config) -> Vec<Item> {
    let mut v: Vec<(std::time::SystemTime, Item)> = vec![];
    for (dir, ext, video) in [(cfg.output_dir(), "mp4", true), (cfg.shots_dir(), "png", false)] {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()).map_or(true, |s| !s.eq_ignore_ascii_case(ext)) { continue; }
            let Ok(m) = e.metadata() else { continue };
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            v.push((m.modified().unwrap_or(std::time::UNIX_EPOCH), Item { path: p, name, size: m.len(), video }));
        }
    }
    v.sort_by(|a, b| b.0.cmp(&a.0));
    v.into_iter().take(400).map(|x| x.1).collect()
}

/// Every file this app created (for retention cleanup), oldest first.
fn scan_all(cfg: &Config) -> Vec<(std::time::SystemTime, PathBuf, u64)> {
    let mut v = vec![];
    for (dir, ext) in [(cfg.output_dir(), "mp4"), (cfg.shots_dir(), "png")] {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let n = p.file_name().unwrap().to_string_lossy().into_owned();
            if !(n.starts_with("Replay_") || n.starts_with("Rec_") || n.starts_with("Screenshot_")) { continue; }
            if p.extension().and_then(|s| s.to_str()).map_or(true, |s| !s.eq_ignore_ascii_case(ext)) { continue; }
            if let Ok(m) = e.metadata() { v.push((m.modified().unwrap_or(std::time::UNIX_EPOCH), p, m.len())); }
        }
    }
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

pub fn total_size(cfg: &Config) -> u64 { scan_all(cfg).iter().map(|x| x.2).sum() }

/// Opt-in retention: delete the oldest files this app created until the folder is under the cap (never `keep`).
pub fn cleanup(cfg: &Config, keep: &Path) {
    if cfg.max_gb == 0 { return; }
    let cap = cfg.max_gb as u64 * (1u64 << 30);
    let all = scan_all(cfg);
    let mut total: u64 = all.iter().map(|x| x.2).sum();
    for (_, p, sz) in all {
        if total <= cap * 9 / 10 { break; }
        if p == keep { continue; }
        if std::fs::remove_file(&p).is_ok() { total -= sz; forget(&p); }
    }
}

pub fn disk_free(dir: &Path) -> u64 {
    let _ = std::fs::create_dir_all(dir);
    let w = wide(&dir.to_string_lossy());
    let mut free = 0u64;
    unsafe { let _ = windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(PCWSTR(w.as_ptr()), Some(&mut free), None, None); }
    free
}

/// Put the file on the clipboard as a file drop, so it can be pasted into Discord / Explorer / mail.
pub fn copy_file_to_clipboard(path: &Path) -> bool {
    use windows::Win32::System::DataExchange::*;
    use windows::Win32::System::Memory::*;
    unsafe {
        let mut wp: Vec<u16> = path.to_string_lossy().encode_utf16().collect();
        wp.push(0); wp.push(0);
        let bytes = 20 + wp.len() * 2;
        let Ok(h) = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, bytes) else { return false };
        let p = GlobalLock(h) as *mut u8;
        if p.is_null() { return false; }
        *(p as *mut u32) = 20; // DROPFILES.pFiles
        *(p.add(16) as *mut u32) = 1; // fWide
        std::ptr::copy_nonoverlapping(wp.as_ptr() as *const u8, p.add(20), wp.len() * 2);
        let _ = GlobalUnlock(h);
        if OpenClipboard(None).is_err() { return false; }
        let _ = EmptyClipboard();
        let ok = SetClipboardData(15, Some(HANDLE(h.0))).is_ok(); // CF_HDROP
        let _ = CloseClipboard();
        ok
    }
}

/// "Replay_<game>_2026-..." -> "<game>"
pub fn game_of(name: &str) -> String {
    let stem = name.rsplit_once('.').map_or(name, |x| x.0);
    if stem.len() <= 20 { return String::new(); }
    let body = &stem[..stem.len() - 19];
    let body = body.trim_end_matches('_');
    body.split_once('_').map(|x| x.1.to_string()).unwrap_or_default()
}

pub fn kind_label(it: &Item) -> &'static str {
    if it.name.starts_with("Replay_") { tr("リプレイ") } else if it.name.starts_with("Rec_") { tr("録画") } else if it.video { tr("動画") } else { tr("写真") }
}

pub fn pretty_time(name: &str) -> String {
    let stem = name.rsplit_once('.').map_or(name, |x| x.0);
    if stem.len() >= 19 && stem.is_char_boundary(stem.len() - 19) {
        let t = &stem[stem.len() - 19..];
        let b = t.as_bytes();
        if b[4] == b'-' && b[10] == b'_' { return format!("{} {}", &t[..10], t[11..].replace('-', ":")); }
    }
    stem.to_string()
}

pub fn size_text(b: u64) -> String { if b >= 1 << 30 { format!("{:.2} GB", b as f64 / (1u64 << 30) as f64) } else { format!("{:.1} MB", b as f64 / 1_048_576.0) } }

/// Move to the Recycle Bin (recoverable).
pub fn delete_to_recycle(path: &Path) -> bool {
    let mut p: Vec<u16> = path.to_string_lossy().encode_utf16().collect();
    p.push(0); p.push(0);
    let mut op = SHFILEOPSTRUCTW { wFunc: FO_DELETE, pFrom: PCWSTR(p.as_ptr()), fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16, ..Default::default() };
    let r = unsafe { SHFileOperationW(&mut op) };
    forget(path);
    r == 0 && !op.fAnyOperationsAborted.as_bool()
}

// ---------------------------------------------------------------- thumbnails
struct Cache { map: HashMap<String, (isize, i32, i32)>, order: VecDeque<String>, pending: VecDeque<(String, PathBuf, i32, i32)>, running: bool }
static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
const MAX_CACHED: usize = 48;
pub const WM_THUMB: u32 = WM_APP + 20;

fn key(p: &Path, w: i32, h: i32) -> String { format!("{}|{}x{}", p.to_string_lossy(), w, h) }

pub fn forget(p: &Path) {
    let mut g = CACHE.lock().unwrap();
    if let Some(c) = g.as_mut() {
        let pre = p.to_string_lossy().to_string();
        let keys: Vec<String> = c.map.keys().filter(|k| k.starts_with(&pre)).cloned().collect();
        for k in keys { if let Some((h, _, _)) = c.map.remove(&k) { unsafe { let _ = DeleteObject(HGDIOBJ(h as *mut _)); } } c.order.retain(|x| x != &k); }
    }
}

/// Returns a cached thumbnail (bitmap, w, h) or queues a background request and returns None.
pub fn thumb(p: &Path, w: i32, h: i32, notify: isize) -> Option<(HBITMAP, i32, i32)> {
    let k = key(p, w, h);
    let mut g = CACHE.lock().unwrap();
    let c = g.get_or_insert_with(|| Cache { map: HashMap::new(), order: VecDeque::new(), pending: VecDeque::new(), running: false });
    if let Some((hb, bw, bh)) = c.map.get(&k) { return Some((HBITMAP(*hb as *mut _), *bw, *bh)); }
    if !c.pending.iter().any(|x| x.0 == k) {
        c.pending.push_back((k, p.to_path_buf(), w, h));
        if c.pending.len() > 24 { c.pending.pop_front(); }
    }
    if !c.running {
        c.running = true;
        std::thread::Builder::new().name("thumbs".into()).spawn(move || worker(notify)).ok();
    }
    None
}

fn worker(notify: isize) {
    unsafe { let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED); }
    loop {
        let job = { let mut g = CACHE.lock().unwrap(); let c = g.as_mut().unwrap(); match c.pending.pop_back() { Some(j) => Some(j), None => { c.running = false; None } } };
        let Some((k, path, w, h)) = job else { break };
        let res = unsafe {
            let wp = wide(&path.to_string_lossy());
            SHCreateItemFromParsingName::<_, _, IShellItemImageFactory>(PCWSTR(wp.as_ptr()), None)
                .and_then(|f| f.GetImage(SIZE { cx: w, cy: h }, SIIGBF_BIGGERSIZEOK))
        };
        let (hb, bw, bh) = match res {
            Ok(hb) => unsafe { let mut bm = BITMAP::default(); GetObjectW(hb.into(), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut _)); (hb.0 as isize, bm.bmWidth, bm.bmHeight) },
            Err(_) => (0, 0, 0),
        };
        {
            let mut g = CACHE.lock().unwrap();
            let c = g.as_mut().unwrap();
            c.map.insert(k.clone(), (hb, bw, bh));
            c.order.push_back(k);
            while c.order.len() > MAX_CACHED { if let Some(old) = c.order.pop_front() { if let Some((h, _, _)) = c.map.remove(&old) { if h != 0 { unsafe { let _ = DeleteObject(HGDIOBJ(h as *mut _)); } } } } }
        }
        if notify != 0 { unsafe { let _ = PostMessageW(Some(HWND(notify as *mut _)), WM_THUMB, WPARAM(0), LPARAM(0)); } }
    }
}

/// Release all cached bitmaps (called when the overlay closes, so nothing stays resident).
pub fn clear_cache() {
    let mut g = CACHE.lock().unwrap();
    if let Some(c) = g.as_mut() {
        for (_, (h, _, _)) in c.map.drain() { if h != 0 { unsafe { let _ = DeleteObject(HGDIOBJ(h as *mut _)); } } }
        c.order.clear(); c.pending.clear();
    }
}
