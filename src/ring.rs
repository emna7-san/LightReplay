use std::collections::VecDeque;
use std::fs::File;
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::sync::Arc;

/// Where a compressed packet lives: process memory, or a slot in a temporary ring file.
/// The temp file is FILE_ATTRIBUTE_TEMPORARY | DELETE_ON_CLOSE, so Windows keeps it in the (reclaimable)
/// system file cache and normally never flushes it to the SSD; it costs the process ~0 private bytes.
#[derive(Clone)]
pub enum Data { Mem(Arc<[u8]>), Disk { file: Arc<File>, off: u64, len: u32 } }
impl Data {
    pub fn len(&self) -> usize { match self { Data::Mem(m) => m.len(), Data::Disk { len, .. } => *len as usize } }
    pub fn read_into(&self, dst: &mut [u8]) {
        match self {
            Data::Mem(m) => dst[..m.len()].copy_from_slice(m),
            Data::Disk { file, off, len } => {
                let mut done = 0usize;
                while done < *len as usize {
                    match file.seek_read(&mut dst[done..*len as usize], off + done as u64) { Ok(0) | Err(_) => break, Ok(n) => done += n }
                }
            }
        }
    }
}

pub struct Packet { pub pts: i64, pub key: bool, pub data: Data }

pub struct VideoInfo { pub width: u32, pub height: u32, pub fps: u32, pub bitrate: u32, pub hevc: bool, pub seq_header: Option<Vec<u8>>, pub encoder: String }

struct DiskStore { file: Arc<File>, cap: u64, head: u64 }

/// Ring of *compressed* packets. Eviction happens only on keyframes, so the ring always starts at a keyframe.
pub struct VideoRing {
    q: VecDeque<Packet>,
    window: i64,
    pub bytes: usize,
    pub info: Option<VideoInfo>,
    disk: Option<DiskStore>,
    pub enabled: bool,
}

impl VideoRing {
    pub fn new(window_secs: u32) -> Self {
        Self { q: VecDeque::with_capacity(8192), window: window_secs as i64 * 10_000_000, bytes: 0, info: None, disk: None, enabled: true }
    }

    /// Switch to the temp-file store. Returns false (and stays in RAM) if the file cannot be created.
    pub fn use_disk(&mut self, path: &std::path::Path, bitrate_bps: u32, window_secs: u32) -> bool {
        const DELETE_ON_CLOSE: u32 = 0x0400_0000;
        const ATTR_TEMPORARY: u32 = 0x100;
        let cap = ((bitrate_bps as u64 / 8) * (window_secs as u64 + 3) * 2).max(128 << 20);
        let f = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true)
            .custom_flags(DELETE_ON_CLOSE).attributes(ATTR_TEMPORARY).share_mode(3).open(path);
        match f {
            Ok(f) => { if f.set_len(cap).is_err() { return false; } self.disk = Some(DiskStore { file: Arc::new(f), cap, head: 0 }); true }
            Err(_) => false,
        }
    }

    pub fn clear(&mut self) { self.q.clear(); self.bytes = 0; }
    pub fn span_secs(&self) -> f64 { match (self.q.front(), self.q.back()) { (Some(a), Some(b)) => (b.pts - a.pts) as f64 / 1e7, _ => 0.0 } }

    /// Store a packet (if the replay buffer is enabled) and return a cheap handle for other consumers (the recorder).
    pub fn push_bytes(&mut self, pts: i64, key: bool, bytes: &[u8]) -> Packet {
        if !self.enabled { return Packet { pts, key, data: Data::Mem(Arc::from(bytes)) }; }
        // never let the write head catch up with live data (only possible if the bitrate wildly overshoots)
        if let Some(d) = &self.disk {
            while self.bytes + bytes.len() > (d.cap as usize) * 85 / 100 && self.q.len() > 1 {
                if let Some(o) = self.q.pop_front() { self.bytes -= o.data.len(); }
                while self.q.front().map_or(false, |p| !p.key) { if let Some(o) = self.q.pop_front() { self.bytes -= o.data.len(); } }
            }
        }
        let data = match &mut self.disk {
            Some(d) => {
                let len = bytes.len() as u64;
                if d.head + len > d.cap { d.head = 0; }
                let off = d.head;
                let mut written = 0usize;
                let ok = loop {
                    if written == bytes.len() { break true; }
                    match d.file.seek_write(&bytes[written..], off + written as u64) { Ok(n) if n > 0 => written += n, _ => break false }
                };
                if ok { d.head += len; Data::Disk { file: d.file.clone(), off, len: bytes.len() as u32 } } else { Data::Mem(Arc::from(bytes)) }
            }
            None => Data::Mem(Arc::from(bytes)),
        };
        let out = Packet { pts, key, data: data.clone() };
        self.push(Packet { pts, key, data });
        out
    }

    fn push(&mut self, p: Packet) {
        let newest = p.pts;
        let key = p.key;
        self.bytes += p.data.len();
        self.q.push_back(p);
        if key {
            // drop everything before the latest keyframe that is still older than the window
            let limit = newest - self.window;
            let mut cut = 0usize;
            for (i, pk) in self.q.iter().enumerate() {
                if pk.key && pk.pts <= limit { cut = i; }
                if pk.pts > limit { break; }
            }
            for _ in 0..cut {
                if let Some(old) = self.q.pop_front() { self.bytes -= old.data.len(); }
            }
        }
    }

    /// Packets from the most recent keyframe to now (pre-roll for a manual recording).
    pub fn since_last_key(&self) -> Vec<Packet> {
        let s = self.q.iter().rposition(|p| p.key).unwrap_or(self.q.len());
        self.q.iter().skip(s).map(|p| Packet { pts: p.pts, key: p.key, data: p.data.clone() }).collect()
    }

    /// Snapshot (handles only, no byte copies) of roughly the last `secs` seconds, starting at a keyframe.
    pub fn snapshot(&self, secs: u32) -> Vec<Packet> {
        let Some(last) = self.q.back() else { return vec![] };
        let want = last.pts - secs as i64 * 10_000_000;
        let mut start = None;
        for (i, p) in self.q.iter().enumerate() {
            if p.key { if p.pts <= want { start = Some(i); } else if start.is_none() { start = Some(i); break; } else { break; } }
        }
        let s = start.unwrap_or(0);
        self.q.iter().skip(s).map(|p| Packet { pts: p.pts, key: p.key, data: p.data.clone() }).collect()
    }
}

pub struct Chunk { pub pts: i64, pub data: Vec<i16> } // interleaved stereo 48k

pub struct AudioRing { pub chunks: VecDeque<Chunk>, window: i64, pub enabled: bool }
impl AudioRing {
    pub fn new(window_secs: u32) -> Self { Self { chunks: VecDeque::new(), window: (window_secs as i64 + 4) * 10_000_000, enabled: true } }
    pub fn clear(&mut self) { self.chunks.clear(); }
    pub fn push(&mut self, c: Chunk) {
        if !self.enabled { return; }
        let newest = c.pts;
        self.chunks.push_back(c);
        while let Some(f) = self.chunks.front() { if newest - f.pts > self.window { self.chunks.pop_front(); } else { break; } }
    }
}
