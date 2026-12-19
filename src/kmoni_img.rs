//! 強震モニタ (NIED Kyoshin Monitor, http://www.kmoni.bosai.go.jp/) image
//! handling: GIF decoding, scaling the 352×400 images to the TFT, compositing
//! the realtime layer over the base map, and reading values back from the
//! colour scale.
//!
//! No ESP-IDF dependency, so `tools/screenshots` compiles this same file on
//! the host. The network side (fetch worker) is in `kmoni.rs`.
//!
//! Image source: 防災科学技術研究所 (NIED) 強震モニタ. The image URLs are not a
//! documented API and may change without notice.
//
// SPDX-License-Identifier: MIT

/// Server that hosts the images (plain HTTP).
pub const HOST: &str = "http://www.kmoni.bosai.go.jp";
/// Japan base map the realtime layers are drawn over (352×400, fetched once).
pub const BASE_URL: &str = "http://www.kmoni.bosai.go.jp/data/map_img/CommonImg/base_map_w.gif";
/// Server time of the newest available image ("latest_time", JST).
pub const LATEST_URL: &str = "http://www.kmoni.bosai.go.jp/webservice/server/pros/latest.json";

/// Size the TFT shows the images at: 352×400 scaled by 0.8 to the screen height.
pub const IMG_W: usize = 282;
pub const IMG_H: usize = 320;

/// One realtime layer of the monitor (all observed at the surface).
pub struct LayerDef {
    /// Image key in the URL, e.g. "jma_s".
    pub key: &'static str,
    /// Short name for the panel.
    pub name: &'static str,
    /// Unit of the value read back from the colour scale ("" for intensity).
    pub unit: &'static str,
    /// Value at scale position p (0..=1): intensity = 10p − 3 when `log10_min`
    /// is NaN, else 10^(5p + log10_min).
    log10_min: f32,
    /// Tick labels under the colour bar: (scale position, label).
    pub ticks: &'static [(f32, &'static str)],
}

/// Realtime layers, cycled by the red button: JMA seismic intensity, peak
/// ground acceleration / velocity / displacement.
pub const LAYERS: [LayerDef; 4] = [
    LayerDef { key: "jma_s", name: "Shindo", unit: "", log10_min: f32::NAN,
        ticks: &[(0.0, "-3"), (0.3, "0"), (0.4, "1"), (0.5, "2"), (0.6, "3"),
                 (0.7, "4"), (0.8, "5"), (0.9, "6"), (1.0, "7")] },
    LayerDef { key: "acmap_s", name: "PGA", unit: "gal", log10_min: -2.0,
        ticks: &[(0.0, ".01"), (0.2, ".1"), (0.4, "1"), (0.6, "10"), (0.8, "100"), (1.0, "1k")] },
    LayerDef { key: "vcmap_s", name: "PGV", unit: "cm/s", log10_min: -3.0,
        ticks: &[(0.0, ".001"), (0.2, ".01"), (0.4, ".1"), (0.6, "1"), (0.8, "10"), (1.0, "100")] },
    LayerDef { key: "dcmap_s", name: "PGD", unit: "cm", log10_min: -4.0,
        ticks: &[(0.0, "1e-4"), (0.4, ".01"), (0.6, ".1"), (0.8, "1"), (1.0, "10")] },
];

impl LayerDef {
    /// Physical value at scale position `p`.
    pub fn value(&self, p: f32) -> f32 {
        if self.log10_min.is_nan() { 10.0 * p - 3.0 } else { 10f32.powf(5.0 * p + self.log10_min) }
    }

    /// The value at `p` as text: "2.3 (2)" for intensity (with the JMA class),
    /// "12.5 gal" for the others.
    pub fn fmt_value(&self, p: f32) -> String {
        let v = self.value(p);
        if self.log10_min.is_nan() {
            return format!("{:.1} ({})", v, shindo_class(v));
        }
        let num = if v >= 100.0 { format!("{:.0}", v) }
                  else if v >= 10.0 { format!("{:.1}", v) }
                  else if v >= 0.1 { format!("{:.2}", v) }
                  else if v >= 0.001 { format!("{:.3}", v) }
                  else { format!("{:.0e}", v) };
        format!("{} {}", num, self.unit)
    }
}

/// JMA seismic intensity class for an instrumental intensity.
pub fn shindo_class(i: f32) -> &'static str {
    match i {
        i if i < 0.5 => "0",
        i if i < 1.5 => "1",
        i if i < 2.5 => "2",
        i if i < 3.5 => "3",
        i if i < 4.5 => "4",
        i if i < 5.0 => "5-",
        i if i < 5.5 => "5+",
        i if i < 6.0 => "6-",
        i if i < 6.5 => "6+",
        _ => "7",
    }
}

/// Path of a realtime image, `stamp` = JST "YYYYMMDDHHMMSS".
pub fn realtime_url(layer: &LayerDef, stamp: &str) -> String {
    format!("{}/data/map_img/RealTimeImg/{}/{}/{}.{}.gif",
            HOST, layer.key, stamp.get(..8).unwrap_or(""), stamp, layer.key)
}

/// P/S wave front circles, present only while an EEW is in progress (the
/// server answers with a redirect otherwise).
pub fn pswave_url(stamp: &str) -> String {
    format!("{}/data/map_img/PSWaveImg/eew/{}/{}.eew.gif", HOST, stamp.get(..8).unwrap_or(""), stamp)
}

/// "latest_time" from latest.json as a JST stamp "YYYYMMDDHHMMSS".
pub fn parse_latest(json: &[u8]) -> Option<String> {
    let s = core::str::from_utf8(json).ok()?;
    let i = s.find("\"latest_time\"")?;
    let rest = &s[i + 13..];
    let q0 = rest.find('"')? + 1;
    let q1 = q0 + rest[q0..].find('"')?;
    let digits: String = rest[q0..q1].chars().filter(|c| c.is_ascii_digit()).collect();
    (digits.len() == 14).then_some(digits)
}

// ─── GIF decoding ────────────────────────────────────────────────────────────

/// A decoded single-frame GIF: palette indices plus the palette.
pub struct Indexed {
    pub w: usize,
    pub h: usize,
    pub px: Vec<u8>,
    /// RGB triples.
    pub pal: Vec<u8>,
    pub trans: Option<u8>,
}

impl Indexed {
    fn rgb(&self, i: u8) -> (u8, u8, u8) {
        let k = i as usize * 3;
        match self.pal.get(k..k + 3) {
            Some(c) => (c[0], c[1], c[2]),
            None => (0, 0, 0),
        }
    }
}

/// Decode the first frame of a GIF. `None` if `data` is not a GIF (e.g. an
/// HTML error page) or is truncated.
pub fn decode_gif(data: &[u8]) -> Option<Indexed> {
    if data.len() < 6 || &data[..3] != b"GIF" { return None; }
    let mut opts = gif::DecodeOptions::new();
    opts.set_color_output(gif::ColorOutput::Indexed);
    let mut dec = opts.read_info(data).ok()?;
    let (w, h) = (dec.width() as usize, dec.height() as usize);
    if w == 0 || h == 0 || w > 1024 || h > 1024 { return None; }
    let global = dec.global_palette().map(|p| p.to_vec());
    let frame = dec.read_next_frame().ok()??;
    let pal = frame.palette.clone().or(global)?;
    let trans = frame.transparent;
    let mut px = vec![trans.unwrap_or(0); w * h];
    let (fl, ft) = (frame.left as usize, frame.top as usize);
    let (fw, fh) = (frame.width as usize, frame.height as usize);
    if frame.buffer.len() < fw * fh { return None; }
    for y in 0..fh.min(h.saturating_sub(ft)) {
        let n = fw.min(w.saturating_sub(fl));
        let dst = (ft + y) * w + fl;
        px[dst..dst + n].copy_from_slice(&frame.buffer[y * fw..y * fw + n]);
    }
    Some(Indexed { w, h, px, pal, trans })
}

pub fn rgb565(r: u8, g: u8, b: u8) -> u16 {
    ((r as u16 & 0xF8) << 8) | ((g as u16 & 0xFC) << 3) | (b as u16 >> 3)
}

// ─── Scaling and compositing ─────────────────────────────────────────────────

/// Base map scaled to IMG_W × IMG_H (nearest neighbour), RGB565; transparent
/// pixels become white.
pub fn scale_base(b: &Indexed) -> Vec<u16> {
    let mut out = Vec::with_capacity(IMG_W * IMG_H);
    for y in 0..IMG_H {
        let row = (y * b.h / IMG_H) * b.w;
        for x in 0..IMG_W {
            let i = b.px[row + x * b.w / IMG_W];
            out.push(if Some(i) == b.trans { 0xFFFF } else { let (r, g, bb) = b.rgb(i); rgb565(r, g, bb) });
        }
    }
    out
}

/// Draw `o` over `dst` (IMG_W × IMG_H). Each screen pixel covers up to 2×2
/// source pixels; it takes the first opaque one, so the 2–3 px station dots
/// survive the 0.8 downscale instead of losing every fifth row and column.
pub fn overlay(dst: &mut [u16], o: &Indexed) {
    let mut lut = [0u16; 256];
    for (i, c) in lut.iter_mut().enumerate() {
        let (r, g, b) = o.rgb(i as u8);
        *c = rgb565(r, g, b);
    }
    let span = |d: usize, dn: usize, sn: usize| {
        let s0 = d * sn / dn;
        (s0, ((d + 1) * sn / dn).clamp(s0 + 1, sn))
    };
    for y in 0..IMG_H {
        let (sy0, sy1) = span(y, IMG_H, o.h);
        for x in 0..IMG_W {
            let (sx0, sx1) = span(x, IMG_W, o.w);
            'fp: for sy in sy0..sy1 {
                for sx in sx0..sx1 {
                    let i = o.px[sy * o.w + sx];
                    if Some(i) != o.trans {
                        dst[y * IMG_W + x] = lut[i as usize];
                        break 'fp;
                    }
                }
            }
        }
    }
}

// ─── Colour scale ────────────────────────────────────────────────────────────

/// The monitor's colour scale, sampled from its legend image
/// (ScaleImg/nied_jma_s_w_scale.gif) with the tick marks removed: entry k is
/// scale position k / (len − 1), blue (low) to dark red (high). The same scale
/// serves every layer; only the value mapping differs (see `LayerDef::value`).
const SCALE: [[u8; 3]; 128] = [
    [0,3,207], [0,11,212], [0,11,212], [0,20,218], [0,26,221], [0,34,226], [0,34,226], [0,44,233],
    [0,44,233], [0,55,240], [0,60,242], [0,65,246], [0,68,248], [0,79,244], [0,91,234], [0,104,224],
    [0,113,216], [0,124,208], [0,130,202], [0,140,194], [0,153,184], [0,167,173], [0,179,162],
    [0,187,156], [0,196,149], [0,201,145], [5,211,132], [10,215,125], [12,216,122], [18,220,114],
    [25,224,105], [30,228,98], [34,230,93], [39,234,86], [45,238,77], [49,240,73], [52,242,68],
    [58,247,61], [68,250,52], [76,250,50], [84,251,47], [91,251,44], [100,251,42], [109,252,38],
    [122,252,34], [134,253,30], [140,253,28], [149,253,25], [163,254,20], [172,254,17], [187,255,13],
    [187,255,13], [195,255,10], [204,255,9], [204,255,9], [211,255,8], [219,255,6], [219,255,6],
    [227,255,5], [227,255,5], [235,255,3], [242,255,2], [242,255,2], [253,252,0], [253,252,0],
    [253,252,0], [255,245,0], [255,245,0], [255,242,0], [255,242,0], [255,237,0], [255,237,0],
    [255,233,0], [255,229,0], [255,226,0], [255,226,0], [255,222,0], [255,217,0], [255,210,0],
    [255,206,0], [255,197,0], [255,193,0], [255,189,0], [255,183,0], [255,173,0], [255,169,0],
    [255,161,0], [255,158,0], [255,153,0], [255,146,0], [255,137,0], [255,133,0], [255,126,0],
    [255,121,0], [255,117,0], [255,109,0], [255,102,0], [255,97,0], [255,93,0], [255,85,0], [255,81,0],
    [255,77,0], [255,71,0], [254,61,0], [253,57,0], [253,53,0], [252,49,0], [251,41,0], [251,37,0],
    [250,30,0], [249,25,0], [249,21,0], [248,17,0], [247,9,0], [247,5,0], [246,2,0], [241,0,0],
    [233,0,0], [229,0,0], [221,0,0], [214,0,0], [209,0,0], [204,0,0], [197,0,0], [194,0,0], [185,0,0],
    [181,0,0], [175,0,0],
];

/// Scale position (0..=1) of a colour, or `None` if it is not on the scale
/// (caption text, outlines).
pub fn color_to_p(r: u8, g: u8, b: u8) -> Option<f32> {
    let mut best = (u32::MAX, 0usize);
    for (k, c) in SCALE.iter().enumerate() {
        let d = |a: u8, b: u8| { let x = a as i32 - b as i32; (x * x) as u32 };
        let dist = d(r, c[0]) + d(g, c[1]) + d(b, c[2]);
        if dist < best.0 { best = (dist, k); }
    }
    (best.0 <= 1200).then(|| best.1 as f32 / (SCALE.len() - 1) as f32)
}

/// Colour of scale position `p` (0..=1), as (r, g, b).
pub fn p_to_rgb(p: f32) -> (u8, u8, u8) {
    let k = (p.clamp(0.0, 1.0) * (SCALE.len() - 1) as f32).round() as usize;
    (SCALE[k][0], SCALE[k][1], SCALE[k][2])
}

/// Highest scale position among the station dots of a realtime image, or
/// `None` if it has none. The caption in the top-left corner is skipped.
pub fn max_level(img: &Indexed) -> Option<f32> {
    let mut p_of = [None::<f32>; 256];
    for (i, p) in p_of.iter_mut().enumerate() {
        if Some(i as u8) == img.trans || i * 3 + 3 > img.pal.len() { continue; }
        let (r, g, b) = img.rgb(i as u8);
        *p = color_to_p(r, g, b);
    }
    let mut best: Option<f32> = None;
    for y in 0..img.h {
        for x in 0..img.w {
            if y < 40 && x < 240 { continue; } // "Realtime Sindo (Surface)" + time
            if let Some(p) = p_of[img.px[y * img.w + x] as usize] {
                if best.map_or(true, |b| p > b) { best = Some(p); }
            }
        }
    }
    best
}

// ─── Replay ──────────────────────────────────────────────────────────────────

/// How far back the server keeps images (measured: ~3 h).
pub const REPLAY_MAX_SECS: i64 = 180 * 60;
/// One UP / DOWN press moves the replay position this far.
pub const SEEK_STEP_SECS: i64 = 60;
/// Playback starts this long after the last UP / DOWN press.
pub const SEEK_HOLD_MS: u64 = 2000;

/// Replay state as the side panel shows it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Replay {
    /// The newest image, every second.
    Live,
    /// UP / DOWN pressed: `behind` seconds before live, playback starts in
    /// `starts_in` seconds (rounded up).
    Seek { behind: i64, starts_in: u32 },
    /// Playing back at real speed, `behind` seconds before live.
    Play { behind: i64 },
}

/// "-12 min" / "-1:05 h" for a replay position `behind` seconds before live.
pub fn fmt_behind(behind: i64) -> String {
    let m = (behind + 30) / 60;
    if m < 60 { format!("-{} min", m) } else { format!("-{}:{:02} h", m / 60, m % 60) }
}
