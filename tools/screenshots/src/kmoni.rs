//! Host stub of `kmoni`: same API as the firmware's fetch worker. `load`
//! fetches the newest real 強震モニタ images with curl (cached in
//! .kmoni-cache) and runs them through the firmware's own kmoni_img code.
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use crate::kmoni_img::{self as img, LAYERS};
pub use crate::kmoni_img::{IMG_W, IMG_H, LayerDef, Replay};

#[derive(Clone, Default)]
pub struct Status {
    pub time: String,
    pub layer: u8,
    pub max_p: Option<f32>,
    pub wave: bool,
    pub note: String,
    pub ok_secs: u32,
}

static PIXELS: Mutex<Option<Vec<u16>>> = Mutex::new(None);
static STATUS: Mutex<Option<Status>> = Mutex::new(None);
static VERSION: AtomicU32 = AtomicU32::new(0);
static LAYER: AtomicU8 = AtomicU8::new(0);
static REPLAY: Mutex<Replay> = Mutex::new(Replay::Live);

pub fn version() -> u32 { VERSION.load(Ordering::Relaxed) }
pub fn status() -> Status { STATUS.lock().unwrap().clone().unwrap_or_default() }
pub fn layer() -> &'static LayerDef { &LAYERS[LAYER.load(Ordering::Relaxed) as usize % LAYERS.len()] }
pub fn layer_def(i: u8) -> &'static LayerDef { &LAYERS[i as usize % LAYERS.len()] }
pub fn age_secs() -> u32 { if status().time.is_empty() { u32::MAX } else { 1 } }
pub fn with_pixels<F: FnOnce(&[u16])>(f: F) {
    if let Some(ref px) = *PIXELS.lock().unwrap() { f(px.as_slice()); }
}

pub fn replay() -> Replay { *REPLAY.lock().unwrap() }

// ── host-only ────────────────────────────────────────────────────────────────

pub fn set_replay(r: Replay) { *REPLAY.lock().unwrap() = r; }

pub fn clear(note: &str) {
    *PIXELS.lock().unwrap() = None;
    *STATUS.lock().unwrap() = Some(Status { note: note.into(), ..Default::default() });
    VERSION.fetch_add(1, Ordering::Relaxed);
}

fn fetch(url: &str, name: &str) -> Option<Vec<u8>> {
    let dir = std::path::PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/.kmoni-cache"));
    let file = dir.join(name);
    if let Ok(b) = std::fs::read(&file) { return Some(b); }
    if std::env::var("SCREENSHOTS_OFFLINE").map(|v| v == "1").unwrap_or(false) { return None; }
    let out = std::process::Command::new("curl").args(["-sSf", "--max-time", "20", url]).output().ok()?;
    if !out.status.success() { return None; }
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::write(&file, &out.stdout);
    Some(out.stdout)
}

/// Show `layer` at the server's newest time (or at `stamp`, JST
/// "YYYYMMDDHHMMSS", if given). Returns false if nothing could be fetched.
pub fn load(layer: u8, stamp: Option<&str>) -> bool {
    LAYER.store(layer, Ordering::Relaxed);
    let stamp = match stamp {
        Some(s) => s.to_string(),
        None => {
            let out = std::process::Command::new("curl").args(["-sSf", "--max-time", "20", img::LATEST_URL]).output();
            match out.ok().and_then(|o| img::parse_latest(&o.stdout)) { Some(s) => s, None => return false }
        }
    };
    let Some(base) = fetch(img::BASE_URL, "base.gif").and_then(|b| img::decode_gif(&b)) else { return false };
    let def = layer_def(layer);
    let Some(rt) = fetch(&img::realtime_url(def, &stamp), &format!("{}.{}.gif", stamp, def.key))
        .and_then(|b| img::decode_gif(&b)) else { return false };
    let mut px = img::scale_base(&base);
    img::overlay(&mut px, &rt);
    let max_p = img::max_level(&rt);
    let g = |a: usize, b: usize| stamp.get(a..b).unwrap_or("").to_string();
    let time = format!("{}/{}/{} {}:{}:{}", g(0, 4), g(4, 6), g(6, 8), g(8, 10), g(10, 12), g(12, 14));
    println!("kmoni {} {} max {:?}", def.name, time, max_p.map(|p| def.fmt_value(p)));
    *PIXELS.lock().unwrap() = Some(px);
    *STATUS.lock().unwrap() = Some(Status { time, layer, max_p, ..Default::default() });
    VERSION.fetch_add(1, Ordering::Relaxed);
    true
}

/// Show `status` with no image (the overview diagram draws its own stand-in).
pub fn set_sample(st: Status) {
    LAYER.store(st.layer, Ordering::Relaxed);
    *PIXELS.lock().unwrap() = None;
    *STATUS.lock().unwrap() = Some(st);
    VERSION.fetch_add(1, Ordering::Relaxed);
}
