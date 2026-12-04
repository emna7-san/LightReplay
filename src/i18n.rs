//! UI translations. Japanese is the source language: every UI string is written in Japanese in the code and
//! looked up in `lang_table.rs` (one row per string, one column per language). Unknown strings fall back to Japanese.
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

/// (code, native name). Index 0 is the source language; table columns are index-1.
pub const LANGS: [(&str, &str); 9] = [
    ("ja", "日本語"), ("en", "English"), ("zh", "简体中文"), ("ko", "한국어"), ("es", "Español"),
    ("fr", "Français"), ("de", "Deutsch"), ("pt", "Português"), ("ru", "Русский"),
];
static CUR: AtomicUsize = AtomicUsize::new(0);
include!("lang_table.rs"); // static TABLE: &[(&str, [&str; 8])]

fn map() -> &'static HashMap<&'static str, &'static [&'static str; 8]> {
    static M: OnceLock<HashMap<&'static str, &'static [&'static str; 8]>> = OnceLock::new();
    M.get_or_init(|| TABLE.iter().map(|(k, v)| (*k, v)).collect())
}

/// Language of the Windows UI, as an index into LANGS (English if unsupported).
fn system_index() -> usize {
    let id = unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() } & 0x3ff;
    match id { 0x11 => 0, 0x09 => 1, 0x04 => 2, 0x12 => 3, 0x0a => 4, 0x0c => 5, 0x07 => 6, 0x16 => 7, 0x19 => 8, _ => 1 }
}

/// `code` = "" selects the Windows UI language.
pub fn set(code: &str) {
    let i = LANGS.iter().position(|l| l.0 == code).unwrap_or_else(system_index);
    CUR.store(i, Ordering::Relaxed);
}
pub fn index() -> usize { CUR.load(Ordering::Relaxed) }

pub fn tr<'a>(s: &'a str) -> &'a str {
    let i = index();
    if i == 0 { return s; }
    match map().get(s) { Some(row) if !row[i - 1].is_empty() => row[i - 1], _ => s }
}

/// Translate a template and fill its `{}` placeholders in order.
pub fn trf(s: &str, args: &[&str]) -> String {
    let mut out = tr(s).to_string();
    for (i, a) in args.iter().enumerate() { out = out.replace(&format!("{{{i}}}"), a); } // indexed: {0} {1} ...
    for a in args { if let Some(p) = out.find("{}") { out.replace_range(p..p + 2, a); } }
    out
}
