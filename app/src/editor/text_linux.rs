//! Titoli su Linux: testo impaginato con cosmic-text (stesse regole del
//! DirectWrite di Windows: a capo oltre `WRAP_W`, larghezza stretta sulle
//! righe) e disegnato con tiny-skia. Font inclusi nell'app (Geist, Sora, IBM
//! Plex Sans) più quelli di sistema. Un renderer per thread.

use std::cell::RefCell;

use anyhow::Result;
use clipping_core::project::{Align, TextStyle};
use cosmic_text::{Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache, Weight};
use tiny_skia::{FillRule, Paint, PathBuilder, Pixmap, Rect, Transform};

/// Font inclusi nell'app, per nome di famiglia.
const BUNDLED: &[(&str, &[&[u8]])] = &[
    (
        "Geist",
        &[
            include_bytes!("../../assets/fonts/Geist-Regular.ttf"),
            include_bytes!("../../assets/fonts/Geist-SemiBold.ttf"),
            include_bytes!("../../assets/fonts/Geist-Bold.ttf"),
        ],
    ),
    (
        "Sora",
        &[
            include_bytes!("../../assets/fonts/Sora-Regular.ttf"),
            include_bytes!("../../assets/fonts/Sora-SemiBold.ttf"),
        ],
    ),
    (
        "IBM Plex Sans",
        &[
            include_bytes!("../../assets/fonts/IBMPlexSans-Regular.ttf"),
            include_bytes!("../../assets/fonts/IBMPlexSans-SemiBold.ttf"),
        ],
    ),
];

/// Font di sistema proposti, se ci sono (comuni sulle distro).
const COMMON: &[&str] = &[
    "Cantarell",
    "DejaVu Sans",
    "DejaVu Serif",
    "Fira Sans",
    "Inter",
    "Liberation Mono",
    "Liberation Sans",
    "Liberation Serif",
    "Noto Sans",
    "Noto Serif",
    "Open Sans",
    "Roboto",
    "Ubuntu",
];

/// Lato massimo di un titolo (px).
const MAX_SIDE: f32 = 8192.0;
/// Larghezza (px del canvas) oltre cui un titolo va a capo.
const WRAP_W: f32 = 4096.0;

struct Writer {
    fonts: FontSystem,
    cache: SwashCache,
}

thread_local! {
    static WRITER: RefCell<Option<Writer>> = const { RefCell::new(None) };
}

fn with_writer<R>(f: impl FnOnce(&mut Writer) -> Result<R>) -> Result<R> {
    WRITER.with(|cell| {
        let mut slot = cell.borrow_mut();
        let w = slot.get_or_insert_with(|| {
            let mut db = cosmic_text::fontdb::Database::new();
            db.load_system_fonts();
            for (_, files) in BUNDLED {
                for data in *files {
                    db.load_font_data(data.to_vec());
                }
            }
            Writer {
                fonts: FontSystem::new_with_locale_and_db("it-IT".into(), db),
                cache: SwashCache::new(),
            }
        });
        f(w)
    })
}

/// Famiglie disponibili: prima quelle incluse, poi quelle di sistema comuni.
pub fn font_names() -> Vec<String> {
    let mut out: Vec<String> = BUNDLED.iter().map(|(n, _)| n.to_string()).collect();
    let mut system = with_writer(|w| {
        let mut v: Vec<String> = w
            .fonts
            .db()
            .faces()
            .flat_map(|f| f.families.iter().map(|(n, _)| n.clone()))
            .filter(|n| COMMON.contains(&n.as_str()))
            .collect();
        v.sort_by_key(|n| n.to_lowercase());
        v.dedup();
        Ok(v)
    })
    .unwrap_or_default();
    system.retain(|n| !out.contains(n));
    out.append(&mut system);
    out
}

fn paint(c: [u8; 4]) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8(c[0], c[1], c[2], c[3]);
    p.anti_alias = true;
    p
}

/// Disegna il titolo con le misure moltiplicate per `k`. Restituisce
/// larghezza, altezza e BGRA non premoltiplicato.
pub fn render(style: &TextStyle, k: f32) -> Result<(u32, u32, Vec<u8>)> {
    let k = k.max(0.01);
    let size = (style.size * k).clamp(1.0, 2000.0);
    let text = if style.text.trim().is_empty() {
        " ".to_string()
    } else {
        style.text.clone()
    };
    with_writer(|wr| {
        let fonts = &mut wr.fonts;
        let mut buf = Buffer::new(fonts, Metrics::new(size, (size * 1.25).ceil()));
        let attrs = Attrs::new()
            .family(Family::Name(&style.font))
            .weight(if style.bold {
                Weight::BOLD
            } else {
                Weight::NORMAL
            });
        let align = match style.align {
            Align::Left => cosmic_text::Align::Left,
            Align::Center => cosmic_text::Align::Center,
            Align::Right => cosmic_text::Align::Right,
        };
        buf.set_size(fonts, Some((WRAP_W * k).clamp(size, MAX_SIDE)), None);
        buf.set_text(fonts, &text, &attrs, Shaping::Advanced);
        for line in buf.lines.iter_mut() {
            line.set_align(Some(align));
        }
        buf.shape_until_scroll(fonts, false);
        // Larghezza stretta sulle righe: l'allineamento vale fra le righe.
        let line_w = |b: &Buffer| {
            b.layout_runs()
                .map(|r| r.line_w)
                .fold(0.0f32, f32::max)
                .max(1.0)
        };
        let tw = line_w(&buf).ceil();
        buf.set_size(fonts, Some(tw), None);
        buf.shape_until_scroll(fonts, false);
        let th = buf
            .layout_runs()
            .map(|r| r.line_top + r.line_height)
            .fold(0.0f32, f32::max)
            .max(size);

        let outline = style.outline.map(|(c, w)| (c, (w * k).max(0.0)));
        let shadow = style.shadow.map(|(c, dx, dy)| (c, dx * k, dy * k));
        let ring = outline.map_or(0.0, |(_, w)| w);
        let bg_pad = if style.background.is_some() {
            size * 0.3
        } else {
            0.0
        };
        let reach = shadow.map_or(0.0, |(_, dx, dy)| dx.abs().max(dy.abs()));
        let pad = (ring + bg_pad + reach + 2.0).ceil();
        let w = (tw + 2.0 * pad).ceil().min(MAX_SIDE) as u32;
        let h = (th + 2.0 * pad).ceil().min(MAX_SIDE) as u32;
        let mut pix =
            Pixmap::new(w.max(1), h.max(1)).ok_or_else(|| anyhow::anyhow!("superficie {w}×{h}"))?;

        if let Some(bg) = style.background {
            let r = size * 0.15;
            let (l, t) = (pad - bg_pad, pad - bg_pad * 0.6);
            let (rt, b) = (pad + tw + bg_pad, pad + th + bg_pad * 0.6);
            if let Some(path) = rounded_rect(l, t, rt, b, r) {
                pix.fill_path(
                    &path,
                    &paint(bg),
                    FillRule::Winding,
                    Transform::identity(),
                    None,
                );
            }
        }
        let around = |r: f32| -> Vec<(f32, f32)> {
            if r <= 0.0 {
                return vec![(0.0, 0.0)];
            }
            let n = ((r * 4.0) as usize).clamp(12, 48);
            (0..n)
                .map(|i| {
                    let a = i as f32 / n as f32 * std::f32::consts::TAU;
                    (a.cos() * r, a.sin() * r)
                })
                .collect()
        };
        let mut draw = |pix: &mut Pixmap, dx: f32, dy: f32, c: [u8; 4]| {
            let color = Color::rgba(c[0], c[1], c[2], 255);
            let alpha = f32::from(c[3]) / 255.0;
            buf.draw(fonts, &mut wr.cache, color, |x, y, gw, gh, col| {
                let a = (f32::from(col.a()) * alpha).round() as u8;
                if a == 0 {
                    return;
                }
                let Some(rect) = Rect::from_xywh(
                    x as f32 + pad + dx,
                    y as f32 + pad + dy,
                    gw as f32,
                    gh as f32,
                ) else {
                    return;
                };
                pix.fill_rect(
                    rect,
                    &paint([col.r(), col.g(), col.b(), a]),
                    Transform::identity(),
                    None,
                );
            });
        };
        if let Some((c, sx, sy)) = shadow {
            for (ox, oy) in around(ring) {
                draw(&mut pix, sx + ox, sy + oy, c);
            }
        }
        if let Some((c, r)) = outline.filter(|(_, r)| *r > 0.0) {
            for (ox, oy) in around(r) {
                draw(&mut pix, ox, oy, c);
            }
        }
        draw(&mut pix, 0.0, 0.0, style.color);

        // RGBA premoltiplicato → BGRA con alpha dritta per il compositor.
        let mut out = pix.take();
        for px in out.chunks_exact_mut(4) {
            let a = u32::from(px[3]);
            let (r, g, b) = (px[0], px[1], px[2]);
            let un = |c: u8| -> u8 {
                if a > 0 && a < 255 {
                    ((u32::from(c) * 255 + a / 2) / a).min(255) as u8
                } else {
                    c
                }
            };
            px[0] = un(b);
            px[1] = un(g);
            px[2] = un(r);
        }
        Ok((w.max(1), h.max(1), out))
    })
}

fn rounded_rect(l: f32, t: f32, r: f32, b: f32, rad: f32) -> Option<tiny_skia::Path> {
    let rad = rad.min((r - l) / 2.0).min((b - t) / 2.0).max(0.0);
    let mut p = PathBuilder::new();
    p.move_to(l + rad, t);
    p.line_to(r - rad, t);
    p.quad_to(r, t, r, t + rad);
    p.line_to(r, b - rad);
    p.quad_to(r, b, r - rad, b);
    p.line_to(l + rad, b);
    p.quad_to(l, b, l, b - rad);
    p.line_to(l, t + rad);
    p.quad_to(l, t, l + rad, t);
    p.close();
    p.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_title() {
        let style = TextStyle::default();
        let (w, h, px) = render(&style, 0.5).unwrap();
        assert!(w > 10 && h > 10);
        assert_eq!(px.len(), (w * h * 4) as usize);
        // Qualche pixel bianco opaco (il testo).
        assert!(px.chunks_exact(4).any(|p| p == [255, 255, 255, 255]));
        assert!(font_names().contains(&"Sora".to_string()));
    }
}
