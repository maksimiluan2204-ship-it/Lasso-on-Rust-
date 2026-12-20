//! Lasso — "Circle to Search" for Windows, rewritten in Rust.
//!
//! One executable, two roles:
//!   * `lasso.exe`                      -> tray icon + global hotkeys (the "host")
//!   * `lasso.exe --overlay select|translate` -> the frozen-screen overlay (spawned by the host)
//!
//! Original project (MIT): https://github.com/alienware377/Lasso-Circle-to-Search-Windows
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
#![allow(deprecated)]

use eframe::egui::{self, Color32, Pos2, Rect, Vec2};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ───────────────────────────── config ─────────────────────────────

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Config {
    /// Hotkey for "Select" mode, e.g. "Control+Shift+Space". Empty = disabled.
    pub hotkey_select: String,
    /// Hotkey for "Translate" mode. Empty = disabled.
    pub hotkey_translate: String,
    /// Target translation language (Google code: en, ru, uk, de, ja, zh-CN ...).
    pub target: String,
    /// google | bing | duckduckgo | yandex | perplexity
    pub engine: String,
    /// Has the first-run autostart default been applied already?
    pub autostart_initialized: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            hotkey_select: "Control+Shift+Space".into(),
            hotkey_translate: "Control+Shift+T".into(),
            target: plat::default_target_lang(),
            engine: "google".into(),
            autostart_initialized: false,
        }
    }
}

fn config_dir() -> std::path::PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    base.join("Lasso")
}

fn config_path() -> std::path::PathBuf {
    config_dir().join("config.json")
}

impl Config {
    pub fn load() -> Config {
        std::fs::read_to_string(config_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    pub fn save(&self) {
        let _ = std::fs::create_dir_all(config_dir());
        if let Ok(s) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(config_path(), s);
        }
    }
    fn ru(&self) -> bool {
        self.target.starts_with("ru") || self.target.starts_with("uk") || self.target.starts_with("be")
    }
}

fn log(msg: &str) {
    use std::io::Write;
    let _ = std::fs::create_dir_all(config_dir());
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(config_dir().join("lasso.log")) {
        let _ = writeln!(f, "{msg}");
    }
}

// ───────────────────────────── text model ─────────────────────────────

/// One OCR line as delivered by a platform OCR engine: text + word boxes (x, y, w, h in image pixels).
#[derive(Clone, Debug)]
pub struct RawLine {
    pub text: String,
    pub words: Vec<(String, [f32; 4])>,
}

#[derive(Clone, Debug)]
pub struct Word {
    pub text: String,
    pub rect: Rect,
    pub line: usize,
}

#[derive(Clone, Debug)]
pub struct Line {
    pub text: String,
    pub rect: Rect,
    pub para: usize,
}

#[derive(Clone, Debug)]
pub struct Para {
    pub lines: Vec<usize>,
    pub rect: Rect,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub struct Doc {
    pub words: Vec<Word>,
    pub lines: Vec<Line>,
    pub paras: Vec<Para>,
}

pub fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF)
}

fn join_pieces(a: &str, b: &str) -> String {
    let (ac, bc) = (a.chars().last(), b.chars().next());
    match (ac, bc) {
        (Some(x), Some(y)) if is_cjk(x) && is_cjk(y) => format!("{a}{b}"),
        (Some('-'), Some(y)) if y.is_lowercase() => format!("{}{}", &a[..a.len() - 1], b),
        _ => format!("{a} {b}"),
    }
}

pub fn build_doc(raw: Vec<RawLine>) -> Doc {
    let mut doc = Doc::default();
    for rl in raw {
        if rl.words.is_empty() {
            continue;
        }
        let li = doc.lines.len();
        let mut rect = Rect::NOTHING;
        for (t, b) in &rl.words {
            let r = Rect::from_min_size(Pos2::new(b[0], b[1]), Vec2::new(b[2].max(1.0), b[3].max(1.0)));
            rect = rect.union(r);
            doc.words.push(Word { text: t.clone(), rect: r, line: li });
        }
        doc.lines.push(Line { text: rl.text, rect, para: 0 });
    }

    // Group lines into paragraphs: a line joins the paragraph whose last line sits just above it
    // with similar height and overlapping / left-aligned horizontal extent.
    let mut order: Vec<usize> = (0..doc.lines.len()).collect();
    order.sort_by(|a, b| doc.lines[*a].rect.top().partial_cmp(&doc.lines[*b].rect.top()).unwrap_or(std::cmp::Ordering::Equal));
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for &li in &order {
        let l = &doc.lines[li].rect;
        let h = l.height().max(1.0);
        let mut best: Option<(usize, f32)> = None;
        for (gi, g) in groups.iter().enumerate() {
            let last = &doc.lines[*g.last().unwrap()].rect;
            let lh = last.height().max(1.0);
            let gap = l.top() - last.bottom();
            let ratio = h / lh;
            let ov = l.right().min(last.right()) - l.left().max(last.left());
            let left_close = (l.left() - last.left()).abs() < 2.0 * h;
            let enough_ov = ov > 0.5 * l.width().min(last.width());
            if gap > -0.3 * h && gap < 0.9 * h && ratio > 0.65 && ratio < 1.55 && ov > 0.0 && (left_close || enough_ov) {
                let score = gap.abs();
                if best.map_or(true, |(_, s)| score < s) {
                    best = Some((gi, score));
                }
            }
        }
        match best {
            Some((gi, _)) => groups[gi].push(li),
            None => groups.push(vec![li]),
        }
    }
    // paragraphs in reading order (by first line index in OCR order)
    groups.sort_by_key(|g| *g.iter().min().unwrap());
    for g in groups {
        let pi = doc.paras.len();
        let mut lines = g.clone();
        lines.sort();
        let mut rect = Rect::NOTHING;
        let mut text = String::new();
        for &li in &lines {
            rect = rect.union(doc.lines[li].rect);
            doc.lines[li].para = pi;
            let t = doc.lines[li].text.trim().to_string();
            text = if text.is_empty() { t } else { join_pieces(&text, &t) };
        }
        doc.paras.push(Para { lines, rect, text });
    }
    doc
}

impl Doc {
    pub fn word_at(&self, p: Pos2) -> Option<usize> {
        self.words.iter().position(|w| w.rect.expand2(Vec2::new(3.0, 3.0)).contains(p))
    }
    pub fn nearest_word(&self, p: Pos2, max_d: f32) -> Option<usize> {
        let mut best: Option<(usize, f32)> = None;
        for (i, w) in self.words.iter().enumerate() {
            let c = w.rect.clamp(p);
            let d = c.distance(p);
            if d <= max_d && best.map_or(true, |(_, bd)| d < bd) {
                best = Some((i, d));
            }
        }
        best.map(|b| b.0)
    }
    pub fn para_words(&self, para: usize) -> Vec<usize> {
        self.words.iter().enumerate().filter(|(_, w)| self.lines[w.line].para == para).map(|(i, _)| i).collect()
    }
    pub fn words_in(&self, r: Rect) -> Vec<usize> {
        self.words.iter().enumerate().filter(|(_, w)| r.contains(w.rect.center())).map(|(i, _)| i).collect()
    }
    pub fn text_of(&self, idx: &[usize]) -> String {
        let mut s = String::new();
        let mut prev: Option<usize> = None;
        for &i in idx {
            let w = &self.words[i];
            if let Some(p) = prev {
                let pw = &self.words[p];
                if pw.line != w.line {
                    if self.lines[pw.line].para == self.lines[w.line].para {
                        s = join_pieces(&s, &w.text);
                        prev = Some(i);
                        continue;
                    }
                    s.push('\n');
                } else if !(pw.text.chars().last().map_or(false, is_cjk) && w.text.chars().next().map_or(false, is_cjk)) {
                    s.push(' ');
                }
            }
            s.push_str(&w.text);
            prev = Some(i);
        }
        s
    }
    pub fn bounds_of(&self, idx: &[usize]) -> Option<Rect> {
        idx.iter().map(|&i| self.words[i].rect).reduce(|a, b| a.union(b))
    }
}

// ───────────────────────────── network ─────────────────────────────

pub fn urlencode(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => o.push(b as char),
            _ => o.push_str(&format!("%{b:02X}")),
        }
    }
    o
}

pub fn search_url(engine: &str, q: &str) -> String {
    let base = match engine {
        "bing" => "https://www.bing.com/search?q=",
        "duckduckgo" => "https://duckduckgo.com/?q=",
        "yandex" => "https://yandex.com/search/?text=",
        "perplexity" => "https://www.perplexity.ai/search?q=",
        _ => "https://www.google.com/search?q=",
    };
    format!("{base}{}", urlencode(q))
}

fn http_agent() -> ureq::Agent {
    #[allow(unused_mut)]
    let mut b = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(12)))
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) Lasso/2.0");
    #[cfg(windows)]
    {
        use ureq::tls::{TlsConfig, TlsProvider};
        b = b.tls_config(TlsConfig::builder().provider(TlsProvider::NativeTls).build());
    }
    ureq::Agent::new_with_config(b.build())
}

/// Parse the answer of Google's free `translate_a/single` endpoint -> (translation, detected source language).
pub fn parse_google(body: &str) -> Result<(String, String), String> {
    let v: serde_json::Value = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let segs = v.get(0).and_then(|x| x.as_array()).ok_or("bad reply")?;
    let mut out = String::new();
    for s in segs {
        if let Some(t) = s.get(0).and_then(|x| x.as_str()) {
            out.push_str(t);
        }
    }
    let src = v.get(2).and_then(|x| x.as_str()).unwrap_or("").to_string();
    if out.is_empty() {
        return Err("empty translation".into());
    }
    Ok((out, src))
}

pub fn translate(text: &str, target: &str) -> Result<(String, String), String> {
    #[cfg(not(windows))]
    if std::env::var_os("LASSO_FAKE_TR").is_some() {
        return Ok((format!("Перевод: {text}"), "en".into()));
    }
    let text: String = text.chars().take(1800).collect();
    let url = format!(
        "https://translate.googleapis.com/translate_a/single?client=gtx&sl=auto&tl={}&dt=t&q={}",
        urlencode(target),
        urlencode(&text)
    );
    let mut resp = http_agent().get(&url).call().map_err(|e| e.to_string())?;
    let body = resp.body_mut().read_to_string().map_err(|e| e.to_string())?;
    parse_google(&body)
}

fn same_lang(detected: &str, target: &str) -> bool {
    let d = detected.to_lowercase();
    let t = target.to_lowercase();
    d == t || d.split('-').next() == t.split('-').next()
}

fn worth_translating(t: &str) -> bool {
    t.chars().filter(|c| c.is_alphabetic()).count() >= 2
}

// ───────────────────────────── platform layer ─────────────────────────────

pub struct Shot {
    pub rgba: Vec<u8>,
    pub w: u32,
    pub h: u32,
    pub x: i32,
    pub y: i32,
    pub scale: f32,
}

#[cfg(windows)]
mod plat {
    use super::{RawLine, Shot};

    pub fn prepare_dpi() {
        use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
    }

    pub fn default_target_lang() -> String {
        use windows::Win32::Globalization::GetUserDefaultLocaleName;
        let mut buf = [0u16; 85];
        let n = unsafe { GetUserDefaultLocaleName(&mut buf) };
        if n > 1 {
            let s = String::from_utf16_lossy(&buf[..(n as usize - 1)]);
            let code = s.split('-').next().unwrap_or("en").to_lowercase();
            if s.starts_with("zh-") {
                return "zh-CN".into();
            }
            if !code.is_empty() {
                return code;
            }
        }
        "en".into()
    }

    /// Capture the monitor that currently holds the mouse cursor.
    pub fn capture() -> Result<Shot, String> {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut pt = POINT::default();
        unsafe { GetCursorPos(&mut pt) }.map_err(|e| e.to_string())?;
        let mon = xcap::Monitor::from_point(pt.x, pt.y)
            .or_else(|_| {
                xcap::Monitor::all().and_then(|v| v.into_iter().next().ok_or(xcap::XCapError::new("no monitor")))
            })
            .map_err(|e| e.to_string())?;
        let img = mon.capture_image().map_err(|e| e.to_string())?;
        let (w, h) = (img.width(), img.height());
        Ok(Shot {
            rgba: img.into_raw(),
            w,
            h,
            x: mon.x().unwrap_or(0),
            y: mon.y().unwrap_or(0),
            scale: mon.scale_factor().unwrap_or(1.0),
        })
    }

    /// Windows.Media.Ocr — built in, zero downloads. Reads the languages of the user's profile
    /// (falls back to en-US).
    pub fn ocr(rgba: &[u8], w: u32, h: u32) -> Result<Vec<RawLine>, String> {
        use windows::core::HSTRING;
        use windows::Globalization::Language;
        use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
        use windows::Media::Ocr::OcrEngine;
        use windows::Storage::Streams::DataWriter;
        use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

        let s = |e: windows::core::Error| e.to_string();
        unsafe {
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
        }
        let engine = OcrEngine::TryCreateFromUserProfileLanguages().or_else(|_| {
            let lang = Language::CreateLanguage(&HSTRING::from("en-US"))?;
            OcrEngine::TryCreateFromLanguage(&lang)
        });
        let engine = engine.map_err(s)?;
        let max = OcrEngine::MaxImageDimension().map_err(s)?;
        if w > max || h > max {
            return Err(format!("screen too large for Windows OCR ({w}x{h} > {max})"));
        }
        // RGBA -> BGRA
        let mut bgra = rgba.to_vec();
        for px in bgra.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        let writer = DataWriter::new().map_err(s)?;
        writer.WriteBytes(&bgra).map_err(s)?;
        let buffer = writer.DetachBuffer().map_err(s)?;
        let bmp = SoftwareBitmap::CreateCopyFromBuffer(&buffer, BitmapPixelFormat::Bgra8, w as i32, h as i32).map_err(s)?;
        let result = engine.RecognizeAsync(&bmp).map_err(s)?.join().map_err(s)?;
        let mut out = Vec::new();
        for line in result.Lines().map_err(s)? {
            let text = line.Text().map_err(s)?.to_string();
            let mut words = Vec::new();
            for word in line.Words().map_err(s)? {
                let r = word.BoundingRect().map_err(s)?;
                words.push((word.Text().map_err(s)?.to_string(), [r.X, r.Y, r.Width, r.Height]));
            }
            out.push(RawLine { text, words });
        }
        Ok(out)
    }

    const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const RUN_NAME: &str = "Lasso";

    fn exe_value() -> String {
        format!("\"{}\"", std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default())
    }

    pub fn autostart_get() -> bool {
        use winreg::{enums::HKEY_CURRENT_USER, RegKey};
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(RUN_KEY)
            .and_then(|k| k.get_value::<String, _>(RUN_NAME))
            .is_ok()
    }

    /// Value stored in the registry matches the exe that is running now?
    pub fn autostart_current() -> bool {
        use winreg::{enums::HKEY_CURRENT_USER, RegKey};
        RegKey::predef(HKEY_CURRENT_USER)
            .open_subkey(RUN_KEY)
            .and_then(|k| k.get_value::<String, _>(RUN_NAME))
            .map(|v| v == exe_value())
            .unwrap_or(false)
    }

    pub fn autostart_set(on: bool) -> Result<(), String> {
        use winreg::{enums::HKEY_CURRENT_USER, RegKey};
        let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN_KEY).map_err(|e| e.to_string())?;
        if on {
            key.set_value(RUN_NAME, &exe_value()).map_err(|e| e.to_string())
        } else {
            match key.delete_value(RUN_NAME) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e.to_string()),
            }
        }
    }

    /// System fonts used as fallbacks so translated CJK / Arabic text is drawn instead of boxes.
    pub fn fallback_fonts() -> Vec<Vec<u8>> {
        let dir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
        ["segoeui.ttf", "msyh.ttc", "YuGothR.ttc", "malgun.ttf", "arial.ttf"]
            .iter()
            .filter_map(|f| std::fs::read(format!("{dir}\\Fonts\\{f}")).ok())
            .collect()
    }
}

/// Linux/macOS stand-ins so the whole UI can be developed and tested without Windows.
#[cfg(not(windows))]
mod plat {
    use super::{RawLine, Shot};

    pub fn prepare_dpi() {}
    pub fn default_target_lang() -> String {
        "ru".into()
    }

    const DEMO: [&str; 9] = [
        "Circle to Search for Windows",
        "Freeze the screen, read every word on it,",
        "then tap or drag anything to translate it.",
        "Rust rewrite with a native overlay",
        "Tap a word to select the paragraph below",
        "Drag across text to pick exact words",
        "Circle any region to search it",
        "Привет мир, это тест перевода",
        "Hello world, this is a translation test",
    ];

    pub fn capture() -> Result<Shot, String> {
        let (w, h) = (1280u32, 720u32);
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                let g = (40 + (x * 90 / w) + (y * 40 / h)) as u8;
                rgba[i..i + 4].copy_from_slice(&[g / 2, g, 200u8.saturating_sub(g / 2), 255]);
            }
        }
        // light "text bars" so the dim/bright difference is visible
        for (li, t) in DEMO.iter().enumerate() {
            let (x0, y0) = line_pos(li);
            let mut x = x0;
            for wd in t.split(' ') {
                let ww = wd.chars().count() as u32 * 11;
                for yy in y0 + 6..y0 + 20 {
                    for xx in x..x + ww {
                        let i = ((yy * w + xx) * 4) as usize;
                        rgba[i..i + 4].copy_from_slice(&[235, 235, 235, 255]);
                    }
                }
                x += ww + 12;
            }
        }
        Ok(Shot { rgba, w, h, x: 0, y: 0, scale: 1.0 })
    }

    fn line_pos(li: usize) -> (u32, u32) {
        match li {
            0 => (120, 90),
            1..=2 => (120, 190 + (li as u32 - 1) * 28),
            3 => (120, 300),
            4 => (120, 400),
            5 => (120, 428),
            6 => (700, 400),
            7 => (700, 520),
            _ => (700, 560),
        }
    }

    pub fn ocr(_rgba: &[u8], _w: u32, _h: u32) -> Result<Vec<RawLine>, String> {
        std::thread::sleep(std::time::Duration::from_millis(600));
        let mut out = Vec::new();
        for (li, t) in DEMO.iter().enumerate() {
            let (x0, y0) = line_pos(li);
            let mut x = x0;
            let mut words = Vec::new();
            for wd in t.split(' ') {
                let ww = wd.chars().count() as u32 * 11;
                words.push((wd.to_string(), [x as f32, y0 as f32, ww as f32, 26.0]));
                x += ww + 12;
            }
            out.push(RawLine { text: t.to_string(), words });
        }
        Ok(out)
    }

    pub fn autostart_get() -> bool {
        false
    }
    pub fn autostart_current() -> bool {
        false
    }
    pub fn autostart_set(_on: bool) -> Result<(), String> {
        Ok(())
    }
    pub fn fallback_fonts() -> Vec<Vec<u8>> {
        Vec::new()
    }
}

// ───────────────────────────── overlay (egui) ─────────────────────────────

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Mode {
    Select,
    Translate,
}

#[derive(Default, Clone)]
struct Sel {
    words: Vec<usize>,
    /// Region in image pixels (lasso / box).
    region: Option<Rect>,
}

enum DragKind {
    Text { anchor: usize },
    Lasso { trail: Vec<Pos2> },
    Handle { fixed: Pos2 },
}

enum TrMsg {
    Para { idx: usize, res: Result<(String, String), String> },
    Sel(Result<(String, String), String>),
}

struct ParaTr {
    text: String,
    bg: Color32,
    fg: Color32,
}

enum Phase {
    Reading,
    Ready,
    Failed(String),
}

struct Popup {
    text: Option<Result<String, String>>,
}

struct Overlay {
    cfg: Config,
    mode: Mode,
    tex: egui::TextureHandle,
    rgba: Arc<Vec<u8>>,
    img_w: f32,
    img_h: f32,
    phys_pos: (i32, i32),
    phys_size: (u32, u32),
    fit_frames: u32,
    phase: Phase,
    doc: Doc,
    ocr_rx: Receiver<Result<Doc, String>>,
    tr_tx: Sender<TrMsg>,
    tr_rx: Receiver<TrMsg>,
    para_tr: Vec<Option<ParaTr>>,
    tr_pending: usize,
    sel: Sel,
    drag: Option<DragKind>,
    popup: Option<Popup>,
    toast: Option<String>,
    quit_at: Option<Instant>,
    was_focused: bool,
    font_cache: HashMap<usize, f32>,
    shot_out: Option<(String, u32)>,
    demo: Option<String>,
}

const ACCENT: Color32 = Color32::from_rgb(66, 133, 244);

fn trail_color(i: usize) -> Color32 {
    [
        Color32::from_rgb(66, 133, 244),
        Color32::from_rgb(234, 67, 53),
        Color32::from_rgb(251, 188, 5),
        Color32::from_rgb(52, 168, 83),
    ][(i / 6) % 4]
}

fn sample_bg(rgba: &[u8], w: usize, h: usize, r: Rect) -> Color32 {
    let mut rs = Vec::new();
    let mut gs = Vec::new();
    let mut bs = Vec::new();
    let mut take = |x: f32, y: f32| {
        let (x, y) = (x.clamp(0.0, w as f32 - 1.0) as usize, y.clamp(0.0, h as f32 - 1.0) as usize);
        let i = (y * w + x) * 4;
        rs.push(rgba[i]);
        gs.push(rgba[i + 1]);
        bs.push(rgba[i + 2]);
    };
    let r = r.expand(2.0);
    let n = 24;
    for k in 0..=n {
        let t = k as f32 / n as f32;
        take(r.left() + t * r.width(), r.top());
        take(r.left() + t * r.width(), r.bottom());
        take(r.left(), r.top() + t * r.height());
        take(r.right(), r.top() + t * r.height());
    }
    let med = |v: &mut Vec<u8>| {
        v.sort_unstable();
        v[v.len() / 2]
    };
    Color32::from_rgb(med(&mut rs), med(&mut gs), med(&mut bs))
}

fn luminance(c: Color32) -> f32 {
    0.299 * c.r() as f32 + 0.587 * c.g() as f32 + 0.114 * c.b() as f32
}

impl Overlay {
    fn new(cc: &eframe::CreationContext<'_>, cfg: Config, mode: Mode, shot: Shot) -> Self {
        // fonts: add Windows fonts as fallback (CJK etc.)
        let mut fonts = egui::FontDefinitions::default();
        for (i, bytes) in plat::fallback_fonts().into_iter().enumerate() {
            let name = format!("sys{i}");
            fonts.font_data.insert(name.clone(), Arc::new(egui::FontData::from_owned(bytes)));
            for fam in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts.families.entry(fam).or_default().push(name.clone());
            }
        }
        cc.egui_ctx.set_fonts(fonts);
        let mut style = (*cc.egui_ctx.global_style()).clone();
        style.visuals = egui::Visuals::dark();
        style.visuals.window_corner_radius = egui::CornerRadius::same(14);
        style.visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(10);
        style.visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(10);
        style.visuals.widgets.active.corner_radius = egui::CornerRadius::same(10);
        style.spacing.button_padding = Vec2::new(14.0, 9.0);
        style.spacing.item_spacing = Vec2::new(8.0, 8.0);
        cc.egui_ctx.set_global_style(style);

        let image = egui::ColorImage::from_rgba_unmultiplied([shot.w as usize, shot.h as usize], &shot.rgba);
        let tex = cc.egui_ctx.load_texture("shot", image, egui::TextureOptions::LINEAR);
        let rgba = Arc::new(shot.rgba);

        let (ocr_tx, ocr_rx) = channel();
        {
            let rgba = rgba.clone();
            let ctx = cc.egui_ctx.clone();
            let (w, h) = (shot.w, shot.h);
            std::thread::spawn(move || {
                let res = plat::ocr(&rgba, w, h).map(build_doc);
                let _ = ocr_tx.send(res);
                ctx.request_repaint();
            });
        }
        let (tr_tx, tr_rx) = channel();
        Overlay {
            cfg,
            mode,
            tex,
            rgba,
            img_w: shot.w as f32,
            img_h: shot.h as f32,
            phys_pos: (shot.x, shot.y),
            phys_size: (shot.w, shot.h),
            fit_frames: 0,
            phase: Phase::Reading,
            doc: Doc::default(),
            ocr_rx,
            tr_tx,
            tr_rx,
            para_tr: Vec::new(),
            tr_pending: 0,
            sel: Sel::default(),
            drag: None,
            popup: None,
            toast: None,
            quit_at: None,
            was_focused: false,
            font_cache: HashMap::new(),
            shot_out: None,
            demo: None,
        }
    }

    fn t<'a>(&self, en: &'a str, ru: &'a str) -> &'a str {
        if self.cfg.ru() {
            ru
        } else {
            en
        }
    }

    fn start_translating_all(&mut self, ctx: &egui::Context) {
        self.para_tr = (0..self.doc.paras.len()).map(|_| None).collect();
        let jobs: Vec<(usize, String)> = self
            .doc
            .paras
            .iter()
            .enumerate()
            .filter(|(_, p)| worth_translating(&p.text))
            .map(|(i, p)| (i, p.text.clone()))
            .collect();
        self.tr_pending = jobs.len();
        let queue = Arc::new(Mutex::new(jobs));
        for _ in 0..6 {
            let q = queue.clone();
            let tx = self.tr_tx.clone();
            let ctx = ctx.clone();
            let target = self.cfg.target.clone();
            std::thread::spawn(move || loop {
                let job = q.lock().unwrap().pop();
                let Some((idx, text)) = job else { break };
                let res = translate(&text, &target);
                let _ = tx.send(TrMsg::Para { idx, res });
                ctx.request_repaint();
            });
        }
    }

    fn translate_selection(&mut self, ctx: &egui::Context) {
        let text = self.sel_text();
        if text.trim().is_empty() {
            return;
        }
        self.popup = Some(Popup { text: None });
        let tx = self.tr_tx.clone();
        let ctx = ctx.clone();
        let target = self.cfg.target.clone();
        std::thread::spawn(move || {
            let _ = tx.send(TrMsg::Sel(translate(&text, &target)));
            ctx.request_repaint();
        });
    }

    fn sel_text(&self) -> String {
        self.doc.text_of(&self.sel.words)
    }

    fn has_selection(&self) -> bool {
        !self.sel.words.is_empty() || self.sel.region.is_some()
    }

    fn sel_bounds(&self) -> Option<Rect> {
        self.sel.region.or_else(|| self.doc.bounds_of(&self.sel.words))
    }

    fn crop_image(&self, r: Rect) -> Option<(usize, usize, Vec<u8>)> {
        let (w, h) = (self.img_w as usize, self.img_h as usize);
        let x0 = r.left().max(0.0) as usize;
        let y0 = r.top().max(0.0) as usize;
        let x1 = (r.right().min(self.img_w) as usize).min(w);
        let y1 = (r.bottom().min(self.img_h) as usize).min(h);
        if x1 <= x0 + 1 || y1 <= y0 + 1 {
            return None;
        }
        let mut out = Vec::with_capacity((x1 - x0) * (y1 - y0) * 4);
        for y in y0..y1 {
            out.extend_from_slice(&self.rgba[(y * w + x0) * 4..(y * w + x1) * 4]);
        }
        Some((x1 - x0, y1 - y0, out))
    }

    fn copy_text(&mut self, text: String) {
        match arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
            Ok(()) => self.finish(self.t("Copied", "Скопировано").to_string()),
            Err(e) => self.toast = Some(format!("{e}")),
        }
    }

    fn copy_image(&mut self, open_lens: bool) {
        let Some(r) = self.sel.region else { return };
        let Some((w, h, bytes)) = self.crop_image(r) else { return };
        let ok = arboard::Clipboard::new()
            .and_then(|mut c| c.set_image(arboard::ImageData { width: w, height: h, bytes: bytes.into() }))
            .is_ok();
        if !ok {
            self.toast = Some(self.t("Clipboard unavailable", "Буфер обмена недоступен").to_string());
            return;
        }
        if open_lens {
            let _ = open::that("https://lens.google.com/");
            self.finish(self.t("Image copied — press Ctrl+V on the page", "Картинка скопирована — нажми Ctrl+V на странице").to_string());
        } else {
            self.finish(self.t("Image copied", "Картинка скопирована").to_string());
        }
    }

    fn search_text(&mut self, text: String) {
        let _ = open::that(search_url(&self.cfg.engine, &text));
        self.quit_at = Some(Instant::now());
    }

    fn finish(&mut self, msg: String) {
        self.toast = Some(msg);
        self.quit_at = Some(Instant::now() + Duration::from_millis(1100));
    }

    fn set_words(&mut self, words: Vec<usize>, region: Option<Rect>) {
        self.sel = Sel { words, region };
        self.popup = None;
    }

    fn handle_rects(&self, k: f32, origin: Pos2) -> Option<[Pos2; 4]> {
        let r = self.sel.region?;
        let m = |p: Pos2| origin + p.to_vec2() * k;
        Some([m(r.left_top()), m(r.right_top()), m(r.right_bottom()), m(r.left_bottom())])
    }

    fn handle_update(&mut self, ctx: &egui::Context, resp: &egui::Response, screen: Rect) {
        let k = screen.width() / self.img_w;
        let to_img = |p: Pos2| Pos2::new((p.x - screen.left()) / k, (p.y - screen.top()) / k);
        let ready = matches!(self.phase, Phase::Ready);

        if resp.drag_started() {
            if let Some(p0) = ctx.input(|i| i.pointer.press_origin()) {
                // corner handle?
                let mut kind = None;
                if let Some(hs) = self.handle_rects(k, screen.min) {
                    for (i, h) in hs.iter().enumerate() {
                        if h.distance(p0) < 30.0 {
                            kind = Some(DragKind::Handle { fixed: self.sel.region.map(|r| [r.right_bottom(), r.left_bottom(), r.left_top(), r.right_top()][i]).unwrap() });
                        }
                    }
                }
                if kind.is_none() {
                    let ip = to_img(p0);
                    kind = Some(match self.doc.word_at(ip) {
                        Some(a) if ready => DragKind::Text { anchor: a },
                        _ => DragKind::Lasso { trail: vec![p0] },
                    });
                }
                if matches!(kind, Some(DragKind::Lasso { .. })) {
                    self.set_words(Vec::new(), None);
                }
                self.drag = kind;
            }
        }
        if resp.dragged() {
            if let Some(pos) = ctx.pointer_latest_pos() {
                let ip = to_img(pos);
                match &mut self.drag {
                    Some(DragKind::Text { anchor }) => {
                        if let Some(cur) = self.doc.nearest_word(ip, 90.0) {
                            let (a, b) = (*anchor.min(&mut cur.clone()), (*anchor).max(cur));
                            self.sel = Sel { words: (a..=b).collect(), region: None };
                        }
                    }
                    Some(DragKind::Lasso { trail }) => {
                        if trail.last().map_or(true, |l| l.distance(pos) > 3.0) {
                            trail.push(pos);
                        }
                    }
                    Some(DragKind::Handle { fixed }) => {
                        let r = Rect::from_two_pos(*fixed, ip);
                        let words = self.doc.words_in(r);
                        self.sel = Sel { words, region: Some(r) };
                    }
                    None => {}
                }
            }
        }
        if resp.drag_stopped() {
            if let Some(DragKind::Lasso { trail }) = self.drag.take() {
                let bb = trail.iter().fold(Rect::NOTHING, |r, p| r.union(Rect::from_min_max(*p, *p)));
                if bb.width() > 16.0 && bb.height() > 16.0 {
                    let r = Rect::from_min_max(to_img(bb.min), to_img(bb.max));
                    let words = self.doc.words_in(r);
                    self.set_words(words, Some(r));
                }
            }
            self.drag = None;
        }
        if resp.clicked() {
            if let Some(pos) = resp.interact_pointer_pos() {
                let ip = to_img(pos);
                if let (Some(wi), true) = (self.doc.word_at(ip), ready) {
                    let para = self.doc.lines[self.doc.words[wi].line].para;
                    let words = self.doc.para_words(para);
                    self.set_words(words, None);
                } else if !self.sel.region.map_or(false, |r| r.contains(ip)) {
                    self.set_words(Vec::new(), None);
                }
            }
        }
    }

    fn paint_translation(&mut self, ui: &egui::Ui, screen: Rect, k: f32) {
        let p = ui.painter();
        for (i, para) in self.doc.paras.iter().enumerate() {
            let Some(Some(tr)) = self.para_tr.get(i) else { continue };
            let r = Rect::from_min_max(
                screen.min + para.rect.min.to_vec2() * k,
                screen.min + para.rect.max.to_vec2() * k,
            )
            .expand(3.0);
            p.rect_filled(r, 3.0, tr.bg);
            let avg_line_h = (para.rect.height() * k / para.lines.len().max(1) as f32).max(8.0);
            let size = *self.font_cache.entry(i).or_insert_with(|| {
                let mut s = (avg_line_h * 0.82).min(40.0);
                while s > 7.0 {
                    let g = p.layout(tr.text.clone(), egui::FontId::proportional(s), tr.fg, r.width());
                    if g.size().y <= r.height() + 2.0 {
                        break;
                    }
                    s *= 0.92;
                }
                s
            });
            let galley = p.layout(tr.text.clone(), egui::FontId::proportional(size), tr.fg, r.width());
            p.with_clip_rect(r.expand(1.0)).galley(r.min, galley, tr.fg);
        }
    }

    fn toolbar(&mut self, ctx: &egui::Context, screen: Rect, k: f32) {
        let Some(b) = self.sel_bounds() else { return };
        if self.quit_at.is_some() {
            return;
        }
        let sb = Rect::from_min_max(screen.min + b.min.to_vec2() * k, screen.min + b.max.to_vec2() * k);
        let want_w = 380.0;
        let mut pos = Pos2::new((sb.center().x - want_w / 2.0).clamp(8.0, (screen.right() - want_w - 8.0).max(8.0)), sb.bottom() + 14.0);
        if pos.y + 60.0 > screen.bottom() {
            pos.y = (sb.top() - 64.0).max(8.0);
        }
        let has_text = !self.sel.words.is_empty();
        let is_region = self.sel.region.is_some();
        let (l_search, l_copy, l_tr, l_img, l_cimg) = (
            self.t("Search", "Поиск").to_string(),
            self.t("Copy", "Копировать").to_string(),
            self.t("Translate", "Перевод").to_string(),
            self.t("Search image", "Искать фото").to_string(),
            self.t("Copy image", "Копия фото").to_string(),
        );
        let mut act: Option<&'static str> = None;
        egui::Area::new(egui::Id::new("toolbar")).fixed_pos(pos).order(egui::Order::Foreground).show(ctx, |ui| {
            egui::Frame::popup(ui.style()).corner_radius(egui::CornerRadius::same(16)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    if has_text {
                        if ui.button(&l_search).clicked() {
                            act = Some("search");
                        }
                        if ui.button(&l_copy).clicked() {
                            act = Some("copy");
                        }
                        if ui.button(&l_tr).clicked() {
                            act = Some("translate");
                        }
                    }
                    if is_region {
                        if ui.button(&l_img).clicked() {
                            act = Some("lens");
                        }
                        if !has_text && ui.button(&l_cimg).clicked() {
                            act = Some("copyimg");
                        }
                    }
                });
            });
        });
        match act {
            Some("search") => self.search_text(self.sel_text()),
            Some("copy") => self.copy_text(self.sel_text()),
            Some("translate") => self.translate_selection(ctx),
            Some("lens") => self.copy_image(true),
            Some("copyimg") => self.copy_image(false),
            _ => {}
        }
    }

    fn popup_ui(&mut self, ctx: &egui::Context, screen: Rect) {
        let Some(pop) = &self.popup else { return };
        let (text, loading) = match &pop.text {
            None => (self.t("Translating…", "Перевожу…").to_string(), true),
            Some(Ok(t)) => (t.clone(), false),
            Some(Err(e)) => (format!("{}: {e}", self.t("Translation failed", "Не удалось перевести")), false),
        };
        let (l_copy, l_close) = (self.t("Copy", "Копировать").to_string(), self.t("Close", "Закрыть").to_string());
        let mut copy = false;
        let mut close = false;
        egui::Area::new(egui::Id::new("popup")).anchor(egui::Align2::CENTER_BOTTOM, Vec2::new(0.0, -40.0)).order(egui::Order::Foreground).show(ctx, |ui| {
            egui::Frame::popup(ui.style()).corner_radius(egui::CornerRadius::same(16)).show(ui, |ui| {
                ui.set_max_width((screen.width() - 60.0).min(560.0));
                ui.label(egui::RichText::new(text.clone()).size(17.0));
                ui.horizontal(|ui| {
                    if !loading && ui.button(&l_copy).clicked() {
                        copy = true;
                    }
                    if ui.button(&l_close).clicked() {
                        close = true;
                    }
                });
            });
        });
        if copy {
            self.copy_text(text);
        }
        if close {
            self.popup = None;
        }
    }

    fn pump_channels(&mut self, ctx: &egui::Context) {
        if let Ok(res) = self.ocr_rx.try_recv() {
            match res {
                Ok(doc) => {
                    self.doc = doc;
                    self.phase = Phase::Ready;
                    if let Some(d) = self.demo.take() {
                        if let Some(n) = d.strip_prefix("para:").and_then(|n| n.parse::<usize>().ok()) {
                            if n < self.doc.paras.len() {
                                let w = self.doc.para_words(n);
                                self.set_words(w, None);
                            }
                        } else if d == "region" {
                            let r = Rect::from_min_max(Pos2::new(100.0, 380.0), Pos2::new(600.0, 470.0));
                            let w = self.doc.words_in(r);
                            self.set_words(w, Some(r));
                        }
                    }
                    if self.mode == Mode::Translate {
                        self.start_translating_all(ctx);
                    }
                }
                Err(e) => {
                    log(&format!("ocr failed: {e}"));
                    self.phase = Phase::Failed(e);
                }
            }
        }
        while let Ok(m) = self.tr_rx.try_recv() {
            match m {
                TrMsg::Para { idx, res } => {
                    self.tr_pending = self.tr_pending.saturating_sub(1);
                    if let Ok((text, src)) = res {
                        if !same_lang(&src, &self.cfg.target) && idx < self.para_tr.len() {
                            let r = self.doc.paras[idx].rect;
                            let bg = sample_bg(&self.rgba, self.img_w as usize, self.img_h as usize, r);
                            let fg = if luminance(bg) > 140.0 { Color32::from_gray(20) } else { Color32::from_gray(245) };
                            self.para_tr[idx] = Some(ParaTr { text, bg, fg });
                        }
                    }
                }
                TrMsg::Sel(res) => {
                    if self.popup.is_some() {
                        self.popup = Some(Popup { text: Some(res.map(|r| r.0)) });
                    }
                }
            }
        }
    }

    fn fit_window(&mut self, ctx: &egui::Context) {
        // Make the borderless window cover exactly the captured monitor (physical pixels -> points).
        if self.fit_frames < 8 {
            let ppp = ctx.pixels_per_point();
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(Pos2::new(self.phys_pos.0 as f32 / ppp, self.phys_pos.1 as f32 / ppp)));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(Vec2::new(self.phys_size.0 as f32 / ppp, self.phys_size.1 as f32 / ppp)));
            if self.fit_frames == 1 {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            self.fit_frames += 1;
            ctx.request_repaint();
        }
    }
}

impl eframe::App for Overlay {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.fit_window(&ctx);
        self.pump_channels(&ctx);

        // close conditions
        let esc = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(true));
        if focused {
            self.was_focused = true;
        }
        if esc || (self.was_focused && !focused && self.fit_frames >= 8 && cfg!(windows)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if let Some(t) = self.quit_at {
            if Instant::now() >= t {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                ctx.request_repaint_after(Duration::from_millis(60));
            }
        }

        let screen = ctx.content_rect();
        let k = screen.width() / self.img_w;
        let to_s = |r: Rect| Rect::from_min_max(screen.min + r.min.to_vec2() * k, screen.min + r.max.to_vec2() * k);
        let (iw, ih) = (self.img_w, self.img_h);
        let uv = move |r: Rect| {
            let r = r.intersect(Rect::from_min_size(Pos2::ZERO, Vec2::new(iw, ih)));
            Rect::from_min_max(Pos2::new(r.min.x / iw, r.min.y / ih), Pos2::new(r.max.x / iw, r.max.y / ih))
        };

        // translation boxes need &mut self (font cache) -> do them before the immutable painting block
        let resp = ui.allocate_rect(screen, egui::Sense::click_and_drag());
        {
            let p = ui.painter();
            p.image(self.tex.id(), screen, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
            let dim = if self.mode == Mode::Translate { 25 } else { 120 };
            p.rect_filled(screen, 0.0, Color32::from_black_alpha(dim));
        }
        if self.mode == Mode::Translate {
            self.paint_translation(ui, screen, k);
        }
        {
            let p = ui.painter();
            // bright patches for the selection
            let mut patches: Vec<Rect> = self.sel.words.iter().map(|&i| self.doc.words[i].rect.expand(2.0)).collect();
            if let Some(r) = self.sel.region {
                patches.push(r);
            }
            for r in &patches {
                p.image(self.tex.id(), to_s(*r), uv(*r), Color32::WHITE);
            }
            for &i in &self.sel.words {
                let r = to_s(self.doc.words[i].rect.expand(2.0));
                p.rect_filled(r, 3.0, Color32::from_rgba_unmultiplied(66, 133, 244, 70));
            }
            if let Some(r) = self.sel.region {
                p.rect_stroke(to_s(r), 4.0, egui::Stroke::new(2.5, ACCENT), egui::StrokeKind::Outside);
                if let Some(hs) = self.handle_rects(k, screen.min) {
                    for h in hs {
                        p.circle(h, 9.0, Color32::WHITE, egui::Stroke::new(3.0, ACCENT));
                    }
                }
            }
            // lasso trail with the four Google colours
            if let Some(DragKind::Lasso { trail }) = &self.drag {
                for (i, w) in trail.windows(2).enumerate() {
                    p.line_segment([w[0], w[1]], egui::Stroke::new(5.0, trail_color(i)));
                }
            }
            // status pill
            let status = match &self.phase {
                Phase::Reading => Some(self.t("Reading text…", "Читаю текст…").to_string()),
                Phase::Failed(e) => Some(format!("OCR: {e}")),
                Phase::Ready if self.mode == Mode::Translate && self.tr_pending > 0 => {
                    Some(format!("{} {}", self.t("Translating…", "Перевожу…"), self.tr_pending))
                }
                Phase::Ready if !self.has_selection() && self.mode == Mode::Select => {
                    Some(self.t("Tap text · drag over words · circle anything · Esc to close", "Тап по тексту · проведи по словам · обведи что угодно · Esc — выход").to_string())
                }
                _ => None,
            };
            let status = self.toast.clone().or(status);
            if let Some(s) = status {
                let font = egui::FontId::proportional(16.0);
                let g = p.layout_no_wrap(s, font, Color32::WHITE);
                let r = Rect::from_center_size(Pos2::new(screen.center().x, screen.top() + 40.0), g.size() + Vec2::new(32.0, 18.0));
                p.rect_filled(r, 20.0, Color32::from_black_alpha(215));
                p.galley(r.min + Vec2::new(16.0, 9.0), g, Color32::WHITE);
            }
        }

        self.handle_update(&ctx, &resp, screen);
        if resp.secondary_clicked() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.toolbar(&ctx, screen, k);
        self.popup_ui(&ctx, screen);

        // optional self-test screenshot (used on Linux for development)
        if let Some((path, frames)) = self.shot_out.take() {
            if frames > 0 {
                let settled = matches!(self.phase, Phase::Ready) && self.tr_pending == 0;
                self.shot_out = Some((path, if settled { frames - 1 } else { frames }));
                ctx.request_repaint();
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |img| {
                    let bytes: Vec<u8> = img.pixels().iter().flat_map(|c| c.to_array()).collect();
                    let _ = image::save_buffer(&path, &bytes, img.width() as u32, img.height() as u32, image::ColorType::Rgba8);
                    std::process::exit(0);
                })));
            }
        }
        if matches!(self.phase, Phase::Reading) || self.tr_pending > 0 {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

fn run_overlay(mode: Mode) {
    plat::prepare_dpi();
    let cfg = Config::load();
    let shot = match plat::capture() {
        Ok(s) => s,
        Err(e) => {
            log(&format!("capture failed: {e}"));
            return;
        }
    };
    let scale = shot.scale.max(0.5);
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Lasso")
            .with_decorations(false)
            .with_resizable(false)
            .with_always_on_top()
            .with_taskbar(false)
            .with_position(Pos2::new(shot.x as f32 / scale, shot.y as f32 / scale))
            .with_inner_size(Vec2::new(shot.w as f32 / scale, shot.h as f32 / scale)),
        ..Default::default()
    };
    let test_shot = std::env::var("LASSO_SHOT").ok();
    let demo_sel = std::env::var("LASSO_DEMO").ok();
    let res = eframe::run_native(
        "Lasso",
        opts,
        Box::new(move |cc| {
            let mut o = Overlay::new(cc, cfg, mode, shot);
            if let Some(p) = test_shot {
                o.shot_out = Some((p, 10));
            }
            if let Some(d) = demo_sel {
                o.demo = Some(d);
            }
            Ok(Box::new(o))
        }),
    );
    if let Err(e) = res {
        log(&format!("overlay error: {e}"));
    }
}

// ───────────────────────────── host: tray + hotkeys (Windows) ─────────────────────────────

#[cfg(windows)]
mod host {
    use super::*;
    use global_hotkey::hotkey::HotKey;
    use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
    use std::process::{Child, Command};
    use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
    use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
    use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, GetMessageW, TranslateMessage, MSG};

    const LANGS: &[(&str, &str)] = &[
        ("en", "English"), ("ru", "Русский"), ("uk", "Українська"), ("de", "Deutsch"), ("fr", "Français"),
        ("es", "Español"), ("it", "Italiano"), ("pt", "Português"), ("pl", "Polski"), ("tr", "Türkçe"),
        ("ja", "日本語"), ("ko", "한국어"), ("zh-CN", "中文"), ("ar", "العربية"),
    ];
    const ENGINES: &[(&str, &str)] = &[
        ("google", "Google"), ("bing", "Bing"), ("duckduckgo", "DuckDuckGo"), ("yandex", "Yandex"), ("perplexity", "Perplexity"),
    ];

    fn tray_icon() -> Icon {
        let n = 32usize;
        let mut px = vec![0u8; n * n * 4];
        for y in 0..n {
            for x in 0..n {
                let (dx, dy) = (x as f32 - 15.5, y as f32 - 15.5);
                let d = (dx * dx + dy * dy).sqrt();
                let i = (y * n + x) * 4;
                let c: Option<[u8; 4]> = if d < 15.0 && d > 11.0 {
                    Some([66, 133, 244, 255])
                } else if d <= 11.0 && d > 8.0 {
                    Some([234, 67, 53, 255])
                } else if d <= 8.0 && d > 5.0 {
                    Some([251, 188, 5, 255])
                } else if d <= 5.0 {
                    Some([52, 168, 83, 255])
                } else {
                    None
                };
                if let Some(c) = c {
                    px[i..i + 4].copy_from_slice(&c);
                }
            }
        }
        Icon::from_rgba(px, n as u32, n as u32).expect("icon")
    }

    fn spawn_overlay(child: &mut Option<Child>, mode: &str) {
        if let Some(c) = child.as_mut() {
            match c.try_wait() {
                Ok(None) => {
                    // already open -> pressing the trigger again closes it
                    let _ = c.kill();
                    let _ = c.wait();
                    *child = None;
                    return;
                }
                _ => *child = None,
            }
        }
        match std::env::current_exe().and_then(|exe| Command::new(exe).arg("--overlay").arg(mode).spawn()) {
            Ok(c) => *child = Some(c),
            Err(e) => log(&format!("spawn overlay failed: {e}")),
        }
    }

    pub fn run() {
        let mut cfg = Config::load();

        // single instance: a loopback port that only one process can own
        let _guard = match std::net::TcpListener::bind("127.0.0.1:47831") {
            Ok(l) => l,
            Err(_) => return,
        };

        // autostart: on by default at first run, kept pointing at the current exe afterwards
        if !cfg.autostart_initialized {
            if let Err(e) = plat::autostart_set(true) {
                log(&format!("autostart: {e}"));
            }
            cfg.autostart_initialized = true;
            cfg.save();
        } else if plat::autostart_get() && !plat::autostart_current() {
            let _ = plat::autostart_set(true);
        }

        // hotkeys
        let manager = GlobalHotKeyManager::new().expect("hotkey manager");
        let mut hotkey_modes: HashMap<u32, &'static str> = HashMap::new();
        for (s, mode) in [(cfg.hotkey_select.as_str(), "select"), (cfg.hotkey_translate.as_str(), "translate")] {
            if s.trim().is_empty() {
                continue;
            }
            match s.parse::<HotKey>() {
                Ok(hk) => match manager.register(hk) {
                    Ok(()) => {
                        hotkey_modes.insert(hk.id(), mode);
                    }
                    Err(e) => log(&format!("hotkey {s}: {e}")),
                },
                Err(e) => log(&format!("hotkey {s}: {e}")),
            }
        }

        // tray menu
        let menu = Menu::new();
        let m_select = MenuItem::new(format!("Select  ({})", cfg.hotkey_select), true, None);
        let m_translate = MenuItem::new(format!("Translate  ({})", cfg.hotkey_translate), true, None);
        let m_auto = CheckMenuItem::new("Start with Windows", true, plat::autostart_get(), None);
        let lang_menu = Submenu::new("Translate to", true);
        let mut lang_items: Vec<(String, CheckMenuItem)> = Vec::new();
        for (code, name) in LANGS {
            let it = CheckMenuItem::new(format!("{name} ({code})"), true, cfg.target == *code, None);
            let _ = lang_menu.append(&it);
            lang_items.push((code.to_string(), it));
        }
        let eng_menu = Submenu::new("Search engine", true);
        let mut eng_items: Vec<(String, CheckMenuItem)> = Vec::new();
        for (code, name) in ENGINES {
            let it = CheckMenuItem::new(*name, true, cfg.engine == *code, None);
            let _ = eng_menu.append(&it);
            eng_items.push((code.to_string(), it));
        }
        let m_cfg = MenuItem::new("Open settings file", true, None);
        let m_quit = MenuItem::new("Quit", true, None);
        let sep1 = PredefinedMenuItem::separator();
        let sep2 = PredefinedMenuItem::separator();
        let _ = menu.append_items(&[&m_select, &m_translate, &sep1, &m_auto, &lang_menu, &eng_menu, &m_cfg, &sep2, &m_quit]);

        let _tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("Lasso")
            .with_icon(tray_icon())
            .build()
            .expect("tray icon");

        let mut child: Option<Child> = None;
        let mut msg = MSG::default();
        loop {
            let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if r.0 <= 0 {
                break;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            while let Ok(ev) = GlobalHotKeyEvent::receiver().try_recv() {
                if ev.state == HotKeyState::Pressed {
                    if let Some(m) = hotkey_modes.get(&ev.id) {
                        spawn_overlay(&mut child, m);
                    }
                }
            }
            while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
                if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = ev {
                    spawn_overlay(&mut child, "select");
                }
            }
            while let Ok(ev) = MenuEvent::receiver().try_recv() {
                let id = ev.id;
                if id == *m_select.id() {
                    spawn_overlay(&mut child, "select");
                } else if id == *m_translate.id() {
                    spawn_overlay(&mut child, "translate");
                } else if id == *m_quit.id() {
                    if let Some(c) = child.as_mut() {
                        let _ = c.kill();
                    }
                    return;
                } else if id == *m_cfg.id() {
                    cfg.save();
                    let _ = open::that(config_path());
                } else if id == *m_auto.id() {
                    let want = m_auto.is_checked();
                    if let Err(e) = plat::autostart_set(want) {
                        log(&format!("autostart: {e}"));
                        m_auto.set_checked(plat::autostart_get());
                    }
                } else if let Some((code, _)) = lang_items.iter().find(|(_, it)| *it.id() == id) {
                    cfg.target = code.clone();
                    cfg.save();
                    for (c, it) in &lang_items {
                        it.set_checked(*c == cfg.target);
                    }
                } else if let Some((code, _)) = eng_items.iter().find(|(_, it)| *it.id() == id) {
                    cfg.engine = code.clone();
                    cfg.save();
                    for (c, it) in &eng_items {
                        it.set_checked(*c == cfg.engine);
                    }
                }
            }
        }
    }
}

// ───────────────────────────── entry ─────────────────────────────

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(i) = args.iter().position(|a| a == "--overlay") {
        let mode = match args.get(i + 1).map(|s| s.as_str()) {
            Some("translate") => Mode::Translate,
            _ => Mode::Select,
        };
        run_overlay(mode);
        return;
    }
    #[cfg(windows)]
    host::run();
    #[cfg(not(windows))]
    {
        eprintln!("Lasso host (tray + hotkeys) is Windows-only. Try: lasso --overlay select|translate");
    }
}

// ───────────────────────────── tests ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str, x: f32, y: f32) -> RawLine {
        let mut words = Vec::new();
        let mut cx = x;
        for w in text.split(' ') {
            let ww = w.chars().count() as f32 * 10.0;
            words.push((w.to_string(), [cx, y, ww, 20.0]));
            cx += ww + 8.0;
        }
        RawLine { text: text.to_string(), words }
    }

    #[test]
    fn groups_paragraphs() {
        let d = build_doc(vec![
            line("Hello world this is", 100.0, 100.0),
            line("a paragraph of text", 100.0, 124.0),
            line("Another block far away", 100.0, 300.0),
            line("Right column text", 700.0, 100.0),
        ]);
        assert_eq!(d.paras.len(), 3);
        assert_eq!(d.paras[0].text, "Hello world this is a paragraph of text");
        assert_eq!(d.lines[0].para, d.lines[1].para);
        assert_ne!(d.lines[0].para, d.lines[2].para);
        assert_ne!(d.lines[0].para, d.lines[3].para);
    }

    #[test]
    fn selection_text() {
        let d = build_doc(vec![line("one two three", 10.0, 10.0), line("four five", 10.0, 34.0)]);
        assert_eq!(d.text_of(&[1, 2]), "two three");
        assert_eq!(d.text_of(&[1, 2, 3, 4]), "two three four five");
        let w = d.word_at(d.words[3].rect.center()).unwrap();
        assert_eq!(d.words[w].text, "four");
        assert_eq!(d.para_words(0).len(), 5);
    }

    #[test]
    fn cjk_joins_without_space() {
        let d = build_doc(vec![RawLine {
            text: "日本語".into(),
            words: vec![("日".into(), [0.0, 0.0, 10.0, 10.0]), ("本".into(), [10.0, 0.0, 10.0, 10.0])],
        }]);
        assert_eq!(d.text_of(&[0, 1]), "日本");
    }

    #[test]
    fn region_words() {
        let d = build_doc(vec![line("aa bb cc", 0.0, 0.0)]);
        let sel = d.words_in(Rect::from_min_max(Pos2::new(-1.0, -1.0), Pos2::new(40.0, 30.0)));
        assert_eq!(sel, vec![0, 1]);
    }

    #[test]
    fn urls() {
        assert_eq!(urlencode("a b&я"), "a%20b%26%D1%8F");
        assert_eq!(search_url("bing", "x y"), "https://www.bing.com/search?q=x%20y");
        assert!(search_url("nope", "q").starts_with("https://www.google.com"));
    }

    #[test]
    fn google_reply() {
        let body = r#"[[["Привет, ","Hello, ",null,null,10],["мир","world",null,null,10]],null,"en"]"#;
        assert_eq!(parse_google(body).unwrap(), ("Привет, мир".to_string(), "en".to_string()));
        assert!(parse_google("[]").is_err());
        assert!(same_lang("zh-CN", "zh"));
        assert!(!same_lang("en", "ru"));
    }

    #[test]
    fn config_defaults_roundtrip() {
        let c: Config = serde_json::from_str(r#"{"target":"de"}"#).unwrap();
        assert_eq!(c.target, "de");
        assert_eq!(c.hotkey_select, "Control+Shift+Space");
    }
}
