//! Legend images: a swatch per category or class, or a color bar with ticks.

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use ab_glyph::{Font, FontRef, PxScale, ScaleFont, point};
use axum::body::Bytes;
use gulfo_browse::Display;
use gulfo_render::style::Entry;
use gulfo_render::{Frame, Painter};
use serde_json::{Value, json};

use super::draw::{Look, encode, over};
use super::view::View;
use crate::{ApiResult, Snapshot};

/// Noto Sans Regular with Latin, Greek and common symbols, by the Noto Project Authors
/// (SIL Open Font License, `font/OFL.txt`).
static FONT: &[u8] = include_bytes!("../../font/NotoSans-subset.ttf");

const TEXT: f32 = 15.0;
const INK: [u8; 3] = [0x22; 3];
const PAD: usize = 6;
const ROW: usize = 20;
const SWATCH: [usize; 2] = [22, 14];
const BAR: [usize; 2] = [20, 160];
/// Room for a color bar's labels, whatever its values: capabilities give a legend's size,
/// and finding the values means reading data.
const TICKS: usize = 90;
const WIDEST: usize = 480;
/// The most swatches drawn.
const MOST: usize = 100;

fn font() -> &'static FontRef<'static> {
    static F: OnceLock<FontRef<'static>> = OnceLock::new();
    F.get_or_init(|| FontRef::try_from_slice(FONT).expect("the font in the binary"))
}

/// The characters drawn for `s`: the font has no relations, which classes' labels often use.
fn drawn(s: &str) -> impl Iterator<Item = char> + '_ {
    s.chars().flat_map(|c| {
        let own = [c, '\0'];
        let pair = match c {
            '≤' => ['<', '='],
            '≥' => ['>', '='],
            '→' => ['-', '>'],
            '≈' => ['~', '\0'],
            _ => own,
        };
        pair.into_iter().filter(|c| *c != '\0')
    })
}

/// The width of a line of text in pixels.
fn width(s: &str) -> usize {
    let f = font().as_scaled(PxScale::from(TEXT));
    drawn(s).map(|c| f.h_advance(f.glyph_id(c))).sum::<f32>().ceil() as usize
}

/// `s`, cut to fit in `room` pixels.
fn fit(s: &str, room: usize) -> String {
    if width(s) <= room {
        return s.to_string();
    }
    let mut t: Vec<char> = s.chars().take(500).collect();
    while !t.is_empty() && width(&format!("{}…", t.iter().collect::<String>())) > room {
        t.pop();
    }
    format!("{}…", t.iter().collect::<String>().trim_end())
}

/// `#rrggbb`, or `#rrggbbaa` for one that isn't opaque.
fn hex([r, g, b, a]: [u8; 4]) -> String {
    if a == 255 { format!("#{r:02x}{g:02x}{b:02x}") } else { format!("#{r:02x}{g:02x}{b:02x}{a:02x}") }
}

struct Canvas {
    pixels: Vec<[u8; 4]>,
    width: usize,
    height: usize,
}

impl Canvas {
    fn put(&mut self, x: usize, y: usize, c: [u8; 4]) {
        if x < self.width && y < self.height {
            let p = &mut self.pixels[y * self.width + x];
            *p = over(c, *p);
        }
    }

    fn fill(&mut self, [x, y]: [usize; 2], [w, h]: [usize; 2], c: [u8; 4]) {
        (y..y + h).for_each(|y| (x..x + w).for_each(|x| self.put(x, y, c)));
    }

    /// A box's outline, drawn inside it.
    fn outline(&mut self, [x, y]: [usize; 2], [w, h]: [usize; 2]) {
        let c = [0x66, 0x66, 0x66, 255];
        self.fill([x, y], [w, 1], c);
        self.fill([x, y + h - 1], [w, 1], c);
        self.fill([x, y + 1], [1, h - 2], c);
        self.fill([x + w - 1, y + 1], [1, h - 2], c);
    }

    /// Text whose middle is at height `y`.
    fn text(&mut self, x: usize, y: usize, s: &str) {
        let f = font().as_scaled(PxScale::from(TEXT));
        let base = y as f32 + (f.ascent() + f.descent()) / 2.0;
        let mut at = x as f32;
        for c in drawn(s) {
            let g = f.glyph_id(c);
            if let Some(o) = font().outline_glyph(g.with_scale_and_position(TEXT, point(at, base))) {
                let b = o.px_bounds();
                o.draw(|gx, gy, a| {
                    let (px, py) = (b.min.x + gx as f32, b.min.y + gy as f32);
                    if px >= 0.0 && py >= 0.0 {
                        self.put(px as usize, py as usize, [INK[0], INK[1], INK[2], (a.min(1.0) * 255.0) as u8]);
                    }
                });
            }
            at += f.h_advance(g);
        }
    }
}

/// Round values from `lo` to `hi`, and how many decimals they need.
fn ticks(lo: f64, hi: f64) -> (Vec<f64>, usize) {
    let raw = (hi - lo) / 5.0;
    if !(raw > 0.0 && raw.is_finite()) {
        return (vec![], 0);
    }
    let p = 10f64.powf(raw.log10().floor());
    let step = [1.0, 2.0, 5.0, 10.0].into_iter().map(|k| k * p).find(|s| *s >= raw * 0.999).unwrap_or(raw);
    let (a, b) = ((lo / step - 1e-9).ceil(), (hi / step + 1e-9).floor());
    let n = (b - a).clamp(0.0, 10.0) as usize;
    ((0..=n).map(|i| (a + i as f64) * step).collect(), (-step.log10().floor()).clamp(0.0, 12.0) as usize)
}

/// The values to mark from `lo` to `hi`, as they're stored, at round numbers of the units
/// they're shown in, with their labels.
fn marks(lo: f64, hi: f64, shown: &Display) -> Vec<(f64, String)> {
    let (at, decimals) = ticks(shown.shown(lo), shown.shown(hi));
    at.into_iter().map(|x| (shown.stored(x), number(x, decimals))).collect()
}

/// A tick's label.
fn number(x: f64, decimals: usize) -> String {
    let x = if x == 0.0 { 0.0 } else { x };
    let t = if x != 0.0 && !(1e-4..1e7).contains(&x.abs()) { format!("{x:.2e}") } else { format!("{x:.decimals$}") };
    t.replace('-', "−")
}

/// An image that says `text`, for errors; empty for none.
pub fn message(text: &str, width: usize, height: usize, background: Option<[u8; 3]>) -> ApiResult<Bytes> {
    let mut c = Canvas { pixels: vec![[0; 4]; width * height], width, height };
    let room = width.saturating_sub(2 * PAD);
    let mut lines: Vec<String> = vec![];
    for w in text.split_whitespace() {
        let full = (lines.len() + 1) * ROW > height;
        match lines.last_mut() {
            Some(l) if self::width(&format!("{l} {w}")) <= room => {
                l.push(' ');
                l.push_str(w);
            }
            _ if full => break,
            _ => lines.push(fit(w, room)),
        }
    }
    lines.iter().enumerate().for_each(|(i, l)| c.text(PAD, i * ROW + ROW / 2, l));
    let f = Frame { bbox: [0.0, 0.0, 1.0, 1.0], width, height };
    encode(Some(c.pixels), &f, background)
}

/// What a legend shows besides its title.
enum Key<'a> {
    Swatches(&'a [Entry]),
    Bar,
}

/// The entries of categories or classes to draw: once each, as several values may share a
/// label and color. None for a ramp.
fn swatches(p: &Painter) -> Option<Vec<Entry>> {
    let (Painter::Categories { entries, .. } | Painter::Classes { entries, .. }) = p else { return None };
    let mut seen = HashSet::new();
    Some(entries.iter().filter(|e| seen.insert((&e.label, e.color))).cloned().collect())
}

/// A legend's width and height, which don't depend on the data's values.
fn size(title: &str, key: &Key) -> [usize; 2] {
    let (w, h) = match key {
        Key::Swatches(e) => {
            let label = e.iter().take(MOST).map(|e| width(&e.label)).max().unwrap_or(0);
            (SWATCH[0] + PAD + label, e.len().min(MOST) * ROW + if e.len() > MOST { ROW } else { 0 })
        }
        Key::Bar => (BAR[0] + PAD + TICKS, BAR[1] + ROW),
    };
    [w.max(width(title)).min(WIDEST) + 2 * PAD, h + ROW + 2 * PAD]
}

fn paint(title: &str, painter: &Painter, shown: &Display) -> Canvas {
    let entries = swatches(painter);
    let key = entries.as_deref().map_or(Key::Bar, Key::Swatches);
    let stops = if let Painter::Ramp { stops, .. } = painter { &stops[..] } else { &[] };
    let [w, h] = size(title, &key);
    let mut c = Canvas { pixels: vec![[0; 4]; w * h], width: w, height: h };
    c.text(PAD, PAD + ROW / 2 - 2, &fit(title, w - 2 * PAD));
    let top = PAD + ROW;
    match key {
        Key::Swatches(entries) => {
            let room = w - SWATCH[0] - 3 * PAD;
            for (i, e) in entries.iter().take(MOST).enumerate() {
                let y = top + i * ROW;
                c.fill([PAD, y + (ROW - SWATCH[1]) / 2], SWATCH, e.color);
                c.outline([PAD, y + (ROW - SWATCH[1]) / 2], SWATCH);
                c.text(SWATCH[0] + 2 * PAD, y + ROW / 2, &fit(&e.label, room));
            }
            if entries.len() > MOST {
                c.text(PAD, top + MOST * ROW + ROW / 2, &format!("… and {} more", entries.len() - MOST));
            }
        }
        Key::Bar => {
            let (lo, hi) = (stops.first().map_or(0.0, |s| s.0), stops.last().map_or(1.0, |s| s.0));
            let (top, len) = (top + ROW / 2, BAR[1] - 1);
            for y in 0..=len {
                let v = hi + (lo - hi) * y as f64 / len as f64;
                c.fill([PAD, top + y], [BAR[0], 1], painter.color(v.clamp(lo.min(hi), hi.max(lo))));
            }
            c.outline([PAD, top], BAR);
            for (v, label) in marks(lo, hi, shown) {
                let y = top + ((hi - v) / (hi - lo) * len as f64).round() as usize;
                c.fill([PAD + BAR[0], y], [3, 1], [0x66, 0x66, 0x66, 255]);
                c.text(BAR[0] + 2 * PAD, y, &label);
            }
        }
    }
    c
}

impl Snapshot {
    /// A PNG of the legend of a view.
    pub(super) fn legend(&self, v: &Arc<View>, look: &Look) -> ApiResult<Bytes> {
        let c = paint(&v.array_title(), &self.painter(v, look)?, &v.display);
        let f = Frame { bbox: [0.0, 0.0, 1.0, 1.0], width: c.width, height: c.height };
        encode(Some(c.pixels), &f, look.background)
    }

    /// The legend of a view as data: colors by the values as they're stored, and labels in the
    /// units they're shown in.
    pub(super) fn legend_json(&self, v: &Arc<View>, look: &Look) -> ApiResult<Value> {
        let mut d = json!({"title": v.array_title(), "name": v.array_name()});
        if let Some(u) = v.units() {
            d["units"] = u.into();
        }
        if v.display.scale != 1.0 {
            d["scale"] = v.display.scale.into();
        }
        if let Some(n) = v.display.decimals {
            d["decimals"] = n.into();
        }
        let classes = |e: &[Entry], of: &dyn Fn(usize) -> Value| {
            let one = |(i, e): (usize, &Entry)| {
                let mut c = of(i);
                (c["label"], c["color"]) = (e.label.clone().into(), hex(e.color).into());
                c
            };
            e.iter().enumerate().map(one).collect::<Vec<_>>()
        };
        match self.painter(v, look)? {
            Painter::Categories { values, entries, .. } => {
                d["type"] = "categories".into();
                d["entries"] = classes(&entries, &|i| json!({"value": values[i]})).into();
            }
            Painter::Classes { breaks, entries } => {
                d["type"] = "classes".into();
                d["entries"] = classes(&entries, &|i| json!({"min": breaks[i], "max": breaks[i + 1]})).into();
            }
            Painter::Ramp { stops, clip } => {
                let (lo, hi) = (stops.first().map_or(0.0, |s| s.0), stops.last().map_or(1.0, |s| s.0));
                d["type"] = "ramp".into();
                d["stops"] = stops.iter().map(|(x, c)| json!({"value": x, "color": hex(*c)})).collect::<Vec<_>>().into();
                d["clip"] = clip.into();
                d["ticks"] = marks(lo, hi, &v.display).into_iter().map(|(x, t)| json!({"value": x, "label": t})).collect::<Vec<_>>().into();
            }
        }
        Ok(d)
    }

    /// The legend's width and height, without reading data.
    pub(super) fn legend_size(&self, v: &View, look: &Look) -> [usize; 2] {
        let painter = Painter::new(look.style(v), None);
        let entries = swatches(&painter);
        let key = entries.as_deref().map_or(Key::Bar, Key::Swatches);
        size(&v.array_title(), &key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_ticks() {
        let of = |a, b| {
            let (t, d) = ticks(a, b);
            t.into_iter().map(|x| number(x, d)).collect::<Vec<_>>()
        };
        assert_eq!(of(0.0, 100.0), ["0", "20", "40", "60", "80", "100"]);
        assert_eq!(of(-0.31, 0.29), ["−0.2", "0.0", "0.2"]);
        assert_eq!(of(3.0, 3.0001).len(), 6);
        assert_eq!(of(0.0, 5e9)[1], "1.00e9");
        assert!(of(1.0, 1.0).is_empty() && of(f64::NAN, 1.0).is_empty());
    }

    #[test]
    fn text_fits() {
        assert_eq!(fit("short", 100), "short");
        let t = fit(&"wide ".repeat(100), 100);
        assert!(t.ends_with('…') && width(&t) <= 100, "{t}");
        // what titles and labels are likely to hold is in the font
        for c in drawn("aZ0 é ü ñ ° µ μ ² ³ – − … ≤ ≥ → ≈ ± Δ") {
            assert_ne!(font().glyph_id(c).0, 0, "{c}");
        }
    }
}
