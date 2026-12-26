//! Titoli: testo disegnato con DirectWrite + Direct2D su una superficie
//! GDI 32 bpp, poi passato al compositor come BGRA (alpha non
//! premoltiplicata). Font inclusi nell'app (Geist, Sora, IBM Plex Sans) caricati in
//! memoria, poi quelli di sistema. Un renderer per thread (anteprima, export,
//! interfaccia).

use std::cell::RefCell;

use anyhow::{Context, Result};
use clipping_core::project::{Align, TextStyle};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_RENDER_TARGET_USAGE_NONE,
    D2D1_ROUNDED_RECT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1DCRenderTarget,
    ID2D1Factory,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_METRICS,
    DWRITE_WORD_WRAPPING_WRAP, DWriteCreateFactory, IDWriteFactory, IDWriteFactory5,
    IDWriteFontCollection,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, HBITMAP, HDC, HGDIOBJ, SelectObject,
};
use windows::core::{Interface, PCWSTR, w};
use windows_numerics::Vector2;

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

/// Font di sistema proposti, se ci sono.
const COMMON: &[&str] = &[
    "Arial",
    "Bahnschrift",
    "Calibri",
    "Comic Sans MS",
    "Consolas",
    "Georgia",
    "Impact",
    "Segoe UI",
    "Segoe UI Black",
    "Tahoma",
    "Times New Roman",
    "Trebuchet MS",
    "Verdana",
];

/// Lato massimo di un titolo (px).
const MAX_SIDE: f32 = 8192.0;
/// Larghezza (px del canvas) oltre cui un titolo va a capo. Uguale per
/// misura, anteprima ed export, così le proporzioni restano giuste.
const WRAP_W: f32 = 4096.0;

struct Writer {
    dwrite: IDWriteFactory,
    /// Tiene viva la factory del render target.
    _d2d: ID2D1Factory,
    target: ID2D1DCRenderTarget,
    /// Font inclusi; assente su Windows troppo vecchi (si usa il sistema).
    bundled: Option<IDWriteFontCollection>,
}

thread_local! {
    static WRITER: RefCell<Option<Writer>> = const { RefCell::new(None) };
}

fn with_writer<R>(f: impl FnOnce(&Writer) -> Result<R>) -> Result<R> {
    WRITER.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            *slot = Some(Writer::new()?);
        }
        f(slot.as_ref().expect("renderer"))
    })
}

impl Writer {
    fn new() -> Result<Writer> {
        // SAFETY: factory e render target DirectWrite/Direct2D standard.
        unsafe {
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            let target = d2d.CreateDCRenderTarget(&props)?;
            target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            let bundled = match load_bundled(&dwrite) {
                Ok(c) => Some(c),
                Err(e) => {
                    crate::log_msg(&format!("titoli: font inclusi non caricati: {e:#}"));
                    None
                }
            };
            Ok(Writer {
                dwrite,
                _d2d: d2d,
                target,
                bundled,
            })
        }
    }
}

/// Collezione coi font inclusi (IDWriteFactory5, Windows 10 1703+).
unsafe fn load_bundled(dwrite: &IDWriteFactory) -> Result<IDWriteFontCollection> {
    unsafe {
        let f5: IDWriteFactory5 = dwrite.cast().context("IDWriteFactory5")?;
        let loader = f5.CreateInMemoryFontFileLoader()?;
        f5.RegisterFontFileLoader(&loader)?;
        let builder = f5.CreateFontSetBuilder()?;
        for (_, files) in BUNDLED {
            for data in *files {
                // I dati sono `'static`: nessun proprietario da tenere vivo.
                let file = loader.CreateInMemoryFontFileReference(
                    dwrite,
                    data.as_ptr().cast(),
                    data.len() as u32,
                    None,
                )?;
                builder.AddFontFile(&file)?;
            }
        }
        let set = builder.CreateFontSet()?;
        let coll = f5.CreateFontCollectionFromFontSet(&set)?;
        Ok(coll.cast()?)
    }
}

/// Famiglie disponibili: prima quelle incluse, poi quelle di sistema.
pub fn font_names() -> Vec<String> {
    let mut out: Vec<String> = BUNDLED.iter().map(|(n, _)| n.to_string()).collect();
    let system = with_writer(|wr| unsafe {
        let mut coll = None;
        wr.dwrite.GetSystemFontCollection(&mut coll, false)?;
        let coll = coll.context("font di sistema")?;
        let mut v = Vec::new();
        for i in 0..coll.GetFontFamilyCount() {
            let Ok(fam) = coll.GetFontFamily(i) else {
                continue;
            };
            let Ok(names) = fam.GetFamilyNames() else {
                continue;
            };
            let (mut idx, mut found) = (0u32, Default::default());
            let _ = names.FindLocaleName(w!("en-us"), &mut idx, &mut found);
            if !found.as_bool() {
                idx = 0;
            }
            let len = names.GetStringLength(idx).unwrap_or(0) as usize;
            let mut buf = vec![0u16; len + 1];
            if names.GetString(idx, &mut buf).is_ok() {
                v.push(String::from_utf16_lossy(&buf[..len]));
            }
        }
        Ok(v)
    })
    .unwrap_or_default();
    // Solo i font comuni di Windows presenti: il menu resta corto.
    let mut system: Vec<String> = system
        .into_iter()
        .filter(|n| COMMON.contains(&n.as_str()))
        .collect();
    system.sort_by_key(|n| n.to_lowercase());
    system.dedup();
    out.extend(system);
    out
}

fn color(c: [u8; 4]) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: f32::from(c[0]) / 255.0,
        g: f32::from(c[1]) / 255.0,
        b: f32::from(c[2]) / 255.0,
        a: f32::from(c[3]) / 255.0,
    }
}

/// Superficie GDI 32 bpp top-down con i suoi pixel.
struct Surface {
    dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    w: i32,
    h: i32,
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: oggetti GDI creati da `Surface::new`.
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

impl Surface {
    fn new(w: i32, h: i32) -> Result<Surface> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: DC e bitmap restano di proprietà di `Surface`.
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                anyhow::bail!("CreateCompatibleDC");
            }
            let mut bits = std::ptr::null_mut();
            let bitmap = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            {
                Ok(b) => b,
                Err(e) => {
                    let _ = DeleteDC(dc);
                    return Err(e).context("CreateDIBSection");
                }
            };
            let old = SelectObject(dc, bitmap.into());
            Ok(Surface {
                dc,
                bitmap,
                old,
                bits: bits.cast(),
                w,
                h,
            })
        }
    }
}

/// Disegna il titolo con le misure moltiplicate per `k` (1 = pixel del
/// canvas; l'anteprima usa la sua scala). Le righe vanno a capo oltre
/// `WRAP_W`. Restituisce larghezza, altezza e BGRA non premoltiplicato.
pub fn render(style: &TextStyle, k: f32) -> Result<(u32, u32, Vec<u8>)> {
    let k = k.max(0.01);
    let size = (style.size * k).clamp(1.0, 2000.0);
    let text: Vec<u16> = if style.text.trim().is_empty() {
        " ".encode_utf16().collect()
    } else {
        style.text.encode_utf16().collect()
    };
    let family: Vec<u16> = style.font.encode_utf16().chain(Some(0)).collect();
    with_writer(|wr| unsafe {
        let coll = wr
            .bundled
            .as_ref()
            .filter(|_| BUNDLED.iter().any(|(n, _)| *n == style.font));
        let format = wr.dwrite.CreateTextFormat(
            PCWSTR(family.as_ptr()),
            coll,
            if style.bold {
                DWRITE_FONT_WEIGHT_BOLD
            } else {
                DWRITE_FONT_WEIGHT_NORMAL
            },
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            w!("it-it"),
        )?;
        format.SetTextAlignment(match style.align {
            Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
            Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
            Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
        })?;
        format.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)?;
        let layout = wr.dwrite.CreateTextLayout(
            &text,
            &format,
            (WRAP_W * k).clamp(size, MAX_SIDE),
            MAX_SIDE,
        )?;
        // Larghezza stretta sulle righe: l'allineamento vale fra le righe.
        let mut m = DWRITE_TEXT_METRICS::default();
        layout.GetMetrics(&mut m)?;
        layout.SetMaxWidth(m.widthIncludingTrailingWhitespace.max(1.0))?;
        layout.GetMetrics(&mut m)?;
        let (tw, th) = (m.widthIncludingTrailingWhitespace, m.height);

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
        let w = (tw + 2.0 * pad).ceil().min(MAX_SIDE) as i32;
        let h = (th + 2.0 * pad).ceil().min(MAX_SIDE) as i32;
        let surface = Surface::new(w, h)?;
        let rt = &wr.target;
        rt.BindDC(
            surface.dc,
            &RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            },
        )?;
        rt.BeginDraw();
        rt.Clear(Some(&color([0, 0, 0, 0])));
        if let Some(bg) = style.background {
            let r = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: pad - bg_pad,
                    top: pad - bg_pad * 0.6,
                    right: pad + tw + bg_pad,
                    bottom: pad + th + bg_pad * 0.6,
                },
                radiusX: size * 0.15,
                radiusY: size * 0.15,
            };
            let brush = rt.CreateSolidColorBrush(&color(bg), None)?;
            rt.FillRoundedRectangle(&r, &brush);
        }
        // Contorno: il testo ripetuto attorno, in tondo.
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
        let draw = |dx: f32, dy: f32, c: [u8; 4]| -> Result<()> {
            let brush = rt.CreateSolidColorBrush(&color(c), None)?;
            rt.DrawTextLayout(
                Vector2::new(pad + dx, pad + dy),
                &layout,
                &brush,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
            );
            Ok(())
        };
        if let Some((c, sx, sy)) = shadow {
            for (ox, oy) in around(ring) {
                draw(sx + ox, sy + oy, c)?;
            }
        }
        if let Some((c, r)) = outline.filter(|(_, r)| *r > 0.0) {
            for (ox, oy) in around(r) {
                draw(ox, oy, c)?;
            }
        }
        draw(0.0, 0.0, style.color)?;
        rt.EndDraw(None, None)?;

        // Pixel premoltiplicati della DIB → alpha dritta per il compositor.
        let n = (surface.w * surface.h * 4) as usize;
        let mut out = std::slice::from_raw_parts(surface.bits, n).to_vec();
        for px in out.chunks_exact_mut(4) {
            let a = u32::from(px[3]);
            if a > 0 && a < 255 {
                for c in &mut px[..3] {
                    *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
                }
            }
        }
        Ok((w as u32, h as u32, out))
    })
}
