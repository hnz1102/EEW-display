// 強震モニタ (NIED Kyoshin Monitor) page: background fetch worker.
//
// While the KMONI page is on screen (and the screen is not idle), a worker
// thread fetches the monitor's realtime image once a second over plain HTTP,
// composites it (plus the P/S wave circles during an EEW) over the base map,
// scaled to IMG_W × IMG_H, and publishes the RGB565 result for the display
// thread. Nothing is fetched on any other page.
//
// Timing: the server's newest image time comes from latest.json (re-read every
// minute); the offset to the local NTP clock is kept, so each request asks for
// the newest image without probing. One keep-alive connection is reused.
//
// Replay: DOWN steps the position back 1 min, UP forward (up to live); 2 s
// after the last press it plays back from there at real speed, as far back as
// the server keeps images (~3 h). Back at live it carries on as live.
//
// Image handling (GIF decode, scaling, colour scale) is in kmoni_img.rs.
//
// SPDX-License-Identifier: MIT

use log::*;
use std::sync::{LazyLock, Mutex};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU8, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use embedded_svc::http::client::Client;
use embedded_svc::http::Method;
use esp_idf_svc::http::client::{Configuration, EspHttpConnection, FollowRedirectsPolicy};

use crate::kmoni_img::{self as img, Indexed, LAYERS};
pub use crate::kmoni_img::{IMG_W, IMG_H, LayerDef, Replay};
use crate::kmoni_img::{REPLAY_MAX_SECS, SEEK_STEP_SECS, SEEK_HOLD_MS};

// ─── Shared state (read by the display thread) ───────────────────────────────

/// Composited image, RGB565, IMG_W × IMG_H. `None` until the first frame
/// after the page was opened.
static PIXELS: LazyLock<Mutex<Option<Vec<u16>>>> = LazyLock::new(|| Mutex::new(None));
/// Bumped on every new frame / status change.
static VERSION: AtomicU32 = AtomicU32::new(0);
/// Index into `LAYERS`.
static LAYER: AtomicU8 = AtomicU8::new(0);
/// Set by `cycle_layer`, so the worker fetches the new layer at once.
static LAYER_CHANGED: AtomicBool = AtomicBool::new(false);

/// Server's newest image time minus our clock, seconds (from latest.json).
static OFFSET: AtomicI32 = AtomicI32::new(-2);

#[derive(Clone, Copy)]
enum Mode {
    Live,
    /// Waiting SEEK_HOLD_MS after the last press, at server time `pos`.
    Seek { pos: i64, at: Instant },
    /// Playing from server time `start`, begun at `at`.
    Play { start: i64, at: Instant },
}
static MODE: Mutex<Mode> = Mutex::new(Mode::Live);

fn live_now() -> i64 { unix_now() + OFFSET.load(Ordering::Relaxed) as i64 }

fn mode_pos(m: Mode, live: i64) -> i64 {
    match m {
        Mode::Live => live,
        Mode::Seek { pos, .. } => pos,
        Mode::Play { start, at } => start + at.elapsed().as_secs() as i64,
    }
}

/// UP (+1) / DOWN (−1) on the page: move the replay position by one step
/// from where it is now; reaching live returns to live.
pub fn seek(dir: i32) {
    let live = live_now();
    let mut m = MODE.lock().unwrap();
    let pos = mode_pos(*m, live) + dir as i64 * SEEK_STEP_SECS;
    *m = if pos >= live - 5 {
        Mode::Live
    } else {
        Mode::Seek { pos: pos.max(live - REPLAY_MAX_SECS), at: Instant::now() }
    };
    let behind = live - mode_pos(*m, live);
    drop(m);
    VERSION.fetch_add(1, Ordering::Relaxed);
    info!("[KMONI] seek {} -> {}", dir, if behind > 0 { img::fmt_behind(behind) } else { "live".into() });
}

/// Back to the newest image (an EEW / 震度速報 switching to the page).
pub fn go_live() {
    *MODE.lock().unwrap() = Mode::Live;
    VERSION.fetch_add(1, Ordering::Relaxed);
}

/// Replay state for the side panel.
pub fn replay() -> Replay {
    let live = live_now();
    match *MODE.lock().unwrap() {
        Mode::Live => Replay::Live,
        Mode::Seek { pos, at } => {
            let left = SEEK_HOLD_MS.saturating_sub(at.elapsed().as_millis() as u64);
            Replay::Seek { behind: live - pos, starts_in: left.div_ceil(1000) as u32 }
        }
        m @ Mode::Play { .. } => Replay::Play { behind: live - mode_pos(m, live) },
    }
}

/// What the side panel shows.
#[derive(Clone, Default)]
pub struct Status {
    /// JST time of the image on screen, "YYYY/MM/DD HH:MM:SS" (empty = none).
    pub time: String,
    /// Layer of the image on screen.
    pub layer: u8,
    /// Highest scale position (0..=1) among the stations, if any.
    pub max_p: Option<f32>,
    /// P/S wave circles are shown (an EEW is in progress).
    pub wave: bool,
    /// Problem to show instead of "LIVE" (empty = fine).
    pub note: String,
    /// Seconds since boot of the last new frame.
    pub ok_secs: u32,
}

static STATUS: Mutex<Status> = Mutex::new(Status {
    time: String::new(), layer: 0, max_p: None, wave: false, note: String::new(), ok_secs: 0,
});

fn now_secs() -> u32 { (unsafe { esp_idf_sys::esp_timer_get_time() } / 1_000_000) as u32 }

pub fn version() -> u32 { VERSION.load(Ordering::Relaxed) }
pub fn status() -> Status { STATUS.lock().unwrap().clone() }
pub fn layer() -> &'static LayerDef { &LAYERS[LAYER.load(Ordering::Relaxed) as usize % LAYERS.len()] }
pub fn layer_def(i: u8) -> &'static LayerDef { &LAYERS[i as usize % LAYERS.len()] }

/// Seconds since the last new frame arrived (u32::MAX = none yet).
pub fn age_secs() -> u32 {
    let st = STATUS.lock().unwrap();
    if st.time.is_empty() { u32::MAX } else { now_secs().saturating_sub(st.ok_secs) }
}

/// Next layer (Shindo → PGA → PGV → PGD → Shindo); the red button on the page.
pub fn cycle_layer() {
    let n = (LAYER.load(Ordering::Relaxed) + 1) % LAYERS.len() as u8;
    LAYER.store(n, Ordering::Relaxed);
    LAYER_CHANGED.store(true, Ordering::Relaxed);
    VERSION.fetch_add(1, Ordering::Relaxed);
    info!("[KMONI] layer -> {}", LAYERS[n as usize].name);
}

pub fn with_pixels<F: FnOnce(&[u16])>(f: F) {
    if let Some(ref px) = *PIXELS.lock().unwrap() { f(px.as_slice()); }
}

fn set_note(note: &str) {
    let mut st = STATUS.lock().unwrap();
    if st.note != note {
        st.note = note.to_string();
        VERSION.fetch_add(1, Ordering::Relaxed);
    }
}

// ─── Worker ──────────────────────────────────────────────────────────────────

/// Start the fetch worker. Call once at boot (only when the display is
/// enabled), early, while internal RAM is least fragmented — see
/// `map_display::start_fetch_worker`. It idles until the page is shown.
pub fn start_worker() {
    // Plain HTTP + GIF (LZW) decoding: no TLS, so a small stack will do. The
    // image buffers are on the heap (PSRAM).
    let r = thread::Builder::new()
        .name("kmoni".into())
        .stack_size(12288)
        .spawn(worker);
    if let Err(e) = r {
        warn!("[KMONI] failed to start worker thread ({:?}) — page disabled this boot", e);
    }
}

fn page_active() -> bool {
    crate::display::current_page() == crate::display::PAGE_KMONI && !crate::display::screen_off()
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// JST "YYYYMMDDHHMMSS" for a Unix time.
fn jst_stamp(t: i64) -> String {
    chrono::DateTime::from_timestamp(t + 9 * 3600, 0)
        .map(|d| d.format("%Y%m%d%H%M%S").to_string())
        .unwrap_or_default()
}

/// Unix time of a JST "YYYYMMDDHHMMSS" stamp.
fn stamp_to_unix(s: &str) -> Option<i64> {
    let t = chrono::NaiveDateTime::parse_from_str(s, "%Y%m%d%H%M%S").ok()?;
    Some(t.and_utc().timestamp() - 9 * 3600)
}

/// "20261219114615" → "2026/12/19 11:46:15"
fn pretty(s: &str) -> String {
    let g = |a: usize, b: usize| s.get(a..b).unwrap_or("");
    format!("{}/{}/{} {}:{}:{}", g(0, 4), g(4, 6), g(6, 8), g(8, 10), g(10, 12), g(12, 14))
}

type Http = Client<EspHttpConnection>;

fn new_client() -> Option<Http> {
    let cfg = Configuration {
        buffer_size: Some(2048),
        buffer_size_tx: Some(512),
        timeout: Some(Duration::from_secs(5)),
        // A missing image (e.g. no P/S wave outside an EEW) is a 302 to an
        // HTML page: report the 302 instead of following it.
        follow_redirects_policy: FollowRedirectsPolicy::FollowNone,
        ..Default::default()
    };
    EspHttpConnection::new(&cfg).map(Client::wrap)
        .map_err(|e| warn!("[KMONI] http client: {:?}", e)).ok()
}

/// GET `url`: Ok((status, body)), or Err on a transport error (the caller
/// then drops the connection). The body is always read to the end so the
/// keep-alive connection can be reused.
fn get(c: &mut Http, url: &str) -> Result<(u16, Vec<u8>), ()> {
    let headers = [("User-Agent", "eew-display/1.0")];
    let req = c.request(Method::Get, url, &headers)
        .map_err(|e| info!("[KMONI] req: {:?}", e))?;
    let mut resp = req.submit().map_err(|e| info!("[KMONI] submit: {:?}", e))?;
    let status = resp.status();
    let mut buf = Vec::new();
    let mut tmp = [0u8; 1024];
    loop {
        match resp.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => if buf.len() < 256 * 1024 { buf.extend_from_slice(&tmp[..n]); },
            Err(e) => { info!("[KMONI] read: {:?}", e); return Err(()); }
        }
    }
    Ok((status, buf))
}

/// GET a GIF: Ok(Some) if it is there and decodes, Ok(None) if not (non-200
/// or not a GIF), Err on a transport error.
fn get_gif(c: &mut Http, url: &str) -> Result<Option<Indexed>, ()> {
    let (status, body) = get(c, url)?;
    Ok(if status == 200 { img::decode_gif(&body) } else { None })
}

fn worker() {
    let mut http: Option<Http> = None;
    // Base map scaled to the screen: fetched once, kept for the whole session.
    let mut base: Option<Vec<u16>> = None;
    // Server's newest image time minus our clock, re-read every minute.
    let mut offset: i64 = -2;
    let mut offset_at: Option<Instant> = None;
    let mut last_t: i64 = 0;
    let mut was_active = false;
    let mut misses = 0u32;
    let mut wave_on = false;
    let mut wave_probe: Option<Instant> = None;

    loop {
        if !page_active() {
            if was_active {
                // Left the page: close the connection, free the frame, and
                // come back to live next time.
                was_active = false;
                *MODE.lock().unwrap() = Mode::Live;
                http = None;
                offset_at = None;
                *PIXELS.lock().unwrap() = None;
                *STATUS.lock().unwrap() = Status::default();
                VERSION.fetch_add(1, Ordering::Relaxed);
            }
            thread::sleep(Duration::from_millis(200));
            continue;
        }
        if !was_active {
            was_active = true;
            last_t = 0;
            set_note("Connecting...");
        }
        if !crate::wifi::net_up() {
            set_note("Waiting for WiFi");
            thread::sleep(Duration::from_secs(1));
            continue;
        }
        let now = unix_now();
        if now < 1_700_000_000 {
            set_note("Waiting for NTP");
            thread::sleep(Duration::from_secs(1));
            continue;
        }
        if http.is_none() {
            http = new_client();
            if http.is_none() { thread::sleep(Duration::from_secs(2)); continue; }
        }
        let c = http.as_mut().unwrap();

        if base.is_none() {
            match get_gif(c, img::BASE_URL) {
                Ok(Some(b)) => { base = Some(img::scale_base(&b)); info!("[KMONI] base map loaded"); }
                Ok(None) => { set_note("Base map error"); thread::sleep(Duration::from_secs(5)); continue; }
                Err(()) => { http = None; set_note("Connection error"); thread::sleep(Duration::from_secs(2)); continue; }
            }
        }

        if offset_at.map_or(true, |t| t.elapsed() >= Duration::from_secs(60)) {
            match get(c, img::LATEST_URL) {
                Ok((200, body)) => {
                    if let Some(t) = img::parse_latest(&body).as_deref().and_then(stamp_to_unix) {
                        let o = t - unix_now();
                        if o != offset { info!("[KMONI] server offset {} s", o); }
                        offset = o;
                        OFFSET.store(o.clamp(i32::MIN as i64, i32::MAX as i64) as i32, Ordering::Relaxed);
                    }
                }
                Ok(_) => {}
                Err(()) => { http = None; set_note("Connection error"); thread::sleep(Duration::from_secs(2)); continue; }
            }
            offset_at = Some(Instant::now());
        }

        if LAYER_CHANGED.swap(false, Ordering::Relaxed) { last_t = 0; }
        let live = unix_now() + offset;
        let (target, is_live) = {
            let mut m = MODE.lock().unwrap();
            match *m {
                Mode::Live => (live, true),
                Mode::Seek { pos, at } => {
                    if at.elapsed() < Duration::from_millis(SEEK_HOLD_MS) {
                        // Still choosing the position: hold the current frame.
                        drop(m);
                        thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                    *m = Mode::Play { start: pos, at: Instant::now() };
                    info!("[KMONI] replay from {}", pretty(&jst_stamp(pos)));
                    (pos, false)
                }
                Mode::Play { .. } => {
                    let p = mode_pos(*m, live);
                    if p >= live {
                        *m = Mode::Live;
                        info!("[KMONI] replay caught up: live");
                        (live, true)
                    } else {
                        (p, false)
                    }
                }
            }
        };
        // Live: never step back (a re-read offset can move it a second);
        // replay: any new position (it may jump back after a seek).
        if target == last_t || (is_live && target < last_t) {
            // Wait for the next second (plus a margin for the server).
            let ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_millis()).unwrap_or(0);
            thread::sleep(Duration::from_millis((1000 - ms as u64).min(1000) + 100));
            continue;
        }
        last_t = target;
        let stamp = jst_stamp(target);
        let layer_i = LAYER.load(Ordering::Relaxed);
        let layer = layer_def(layer_i);

        let rt = match get_gif(c, &img::realtime_url(layer, &stamp)) {
            Ok(Some(rt)) => rt,
            Ok(None) => {
                misses += 1;
                if misses >= 3 {
                    // Several in a row: our idea of the server time is off
                    // (live), or the server no longer keeps that time (replay).
                    set_note("No image");
                    if is_live { offset_at = None; }
                    misses = 0;
                }
                continue;
            }
            Err(()) => {
                http = None;
                set_note("Connection error");
                thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        misses = 0;

        // P/S wave circles: checked every 3 s, every second while present.
        let mut wave: Option<Indexed> = None;
        if wave_on || wave_probe.map_or(true, |t| t.elapsed() >= Duration::from_secs(3)) {
            wave_probe = Some(Instant::now());
            match get_gif(c, &img::pswave_url(&stamp)) {
                Ok(w) => wave = w,
                Err(()) => http = None,
            }
            if wave.is_some() != wave_on {
                wave_on = wave.is_some();
                info!("[KMONI] P/S wave {}", if wave_on { "shown" } else { "gone" });
            }
        }

        let Some(b) = base.as_ref() else { continue };
        let mut px = b.clone();
        img::overlay(&mut px, &rt);
        if let Some(w) = wave.as_ref() { img::overlay(&mut px, w); }
        let max_p = img::max_level(&rt);
        drop(rt);

        // The user may have left the page while this frame was in flight.
        if !page_active() { continue; }
        *PIXELS.lock().unwrap() = Some(px);
        {
            let mut st = STATUS.lock().unwrap();
            st.time = pretty(&stamp);
            st.layer = layer_i;
            st.max_p = max_p;
            st.wave = wave_on;
            st.note.clear();
            st.ok_secs = now_secs();
        }
        VERSION.fetch_add(1, Ordering::Relaxed);
    }
}
