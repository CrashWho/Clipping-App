//! Token di Gesso: grafite, avorio e fiamma in scuro, e la
//! variante chiara opzionale. L'arancio resta solo per il salvataggio.

use std::borrow::Cow;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{
    App, AssetSource, Background, Rgba, SharedString, linear_color_stop, linear_gradient, rgb, rgba,
};

pub const DISPLAY: &str = "Geist";
pub const UI: &str = "Geist";
pub const MONO: &str = "JetBrains Mono";

static LIGHT: AtomicBool = AtomicBool::new(false);

/// Sceglie il tema: `true` = chiaro. Vale dal prossimo disegno.
pub fn set_light(on: bool) {
    LIGHT.store(on, Ordering::Relaxed);
}

pub fn is_light() -> bool {
    LIGHT.load(Ordering::Relaxed)
}

/// Colori dati da fuori (matugen su Linux): vincono su scuro e chiaro.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub graphite: u32,
    pub surf: u32,
    pub raised: u32,
    pub line: u32,
    pub line_menu: u32,
    pub line_strong: u32,
    pub bone: u32,
    pub muted: u32,
    pub dim: u32,
    pub flame: u32,
    pub flame_ink: u32,
    pub ok: u32,
    pub danger: u32,
}

static CUSTOM: RwLock<Option<Palette>> = RwLock::new(None);

/// Imposta (o toglie) i colori esterni. Vale dal prossimo disegno.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn set_custom(p: Option<Palette>) {
    *CUSTOM.write().unwrap_or_else(|e| e.into_inner()) = p;
}

fn custom() -> Option<Palette> {
    *CUSTOM.read().unwrap_or_else(|e| e.into_inner())
}

/// Colore del tema scuro o di quello chiaro, o di quello esterno.
fn pick(f: fn(&Palette) -> u32, dark: u32, light: u32) -> Rgba {
    if let Some(p) = custom() {
        return rgb(f(&p));
    }
    rgb(if is_light() { light } else { dark })
}

/// Velo semitrasparente: col tema esterno, testo principale con `alpha`.
fn pick_a(alpha: u8, dark: u32, light: u32) -> Rgba {
    if let Some(p) = custom() {
        return rgba((p.bone << 8) | u32::from(alpha));
    }
    rgba(if is_light() { light } else { dark })
}

/// Fondo della finestra (grafite).
pub fn graphite() -> Rgba {
    pick(|p| p.graphite, 0x111216, 0xf6f7f9)
}
/// Pannelli e blocchi.
pub fn surf() -> Rgba {
    pick(|p| p.surf, 0x18191e, 0xffffff)
}
/// Pillole e superfici rialzate.
pub fn raised() -> Rgba {
    pick(|p| p.raised, 0x23252b, 0xeceef2)
}
pub fn line() -> Rgba {
    pick(|p| p.line, 0x2c2e35, 0xe1e4e9)
}
/// Bordo di menu e dialoghi sopra le superfici rialzate.
pub fn line_menu() -> Rgba {
    pick(|p| p.line_menu, 0x3d404b, 0xd3d7de)
}
pub fn line_strong() -> Rgba {
    pick(|p| p.line_strong, 0x3a3d45, 0xc9ced6)
}
/// Testo principale (avorio) e tasti pieni.
pub fn bone() -> Rgba {
    pick(|p| p.bone, 0xf2ece4, 0x14171c)
}
pub fn muted() -> Rgba {
    pick(|p| p.muted, 0xa29d96, 0x5b616c)
}
/// Testo secondario piccolo: almeno 4.5:1 su fondo, superfici e pillole.
pub fn dim() -> Rgba {
    pick(|p| p.dim, 0x908b83, 0x666c77)
}
/// Blu del logo, solo nel segno (col tema esterno, il suo colore principale).
pub fn logo() -> Rgba {
    pick(|p| p.flame, 0x8aa6ff, 0x2f5bea)
}
/// Fiamma: solo dove una clip viene salvata (col tema esterno, il suo
/// colore principale).
pub fn flame() -> Rgba {
    pick(|p| p.flame, 0xff6a1a, 0xff6a1a)
}
pub fn flame_ink() -> Rgba {
    pick(|p| p.flame_ink, 0x1f0c02, 0x1f0c02)
}
pub fn flame_soft() -> Rgba {
    match custom() {
        Some(p) => rgba((p.flame << 8) | 0x24),
        None => rgba(0xff6a1a24),
    }
}
pub fn ok() -> Rgba {
    pick(|p| p.ok, 0x5ccb8f, 0x1f8a52)
}
pub fn danger() -> Rgba {
    pick(|p| p.danger, 0xff6470, 0xd2333f)
}
pub fn hover() -> Rgba {
    pick_a(0x0a, 0xffffff08, 0x14171c0a)
}
pub fn hover_strong() -> Rgba {
    pick_a(0x12, 0xffffff10, 0x14171c12)
}
pub fn scrim() -> Rgba {
    match custom() {
        Some(p) => rgba((p.graphite << 8) | 0xaa),
        None => pick_a(0, 0x000000aa, 0x14171c66),
    }
}

/// Sfumatura del badge di un gioco: tinta presa dal nome, così ogni gioco ha
/// il suo colore senza un elenco di nomi dentro l'app.
pub fn game_gradient(game: &str) -> Background {
    let h = game_hue(game);
    linear_gradient(
        140.,
        linear_color_stop(gpui::hsla(h, 0.35, 0.24, 1.), 0.),
        linear_color_stop(gpui::hsla((h + 30.0 / 360.0).fract(), 0.5, 0.52, 1.), 1.),
    )
}

/// Tinta (0..1) stabile per un nome: stesso gioco, stesso colore.
pub fn game_hue(game: &str) -> f32 {
    let h = game
        .chars()
        .fold(0u32, |h, c| h.wrapping_mul(31).wrapping_add(c as u32));
    (h % 360) as f32 / 360.0
}

/// Registra i font incorporati.
pub fn register_fonts(cx: &mut App) {
    let fonts: Vec<Cow<'static, [u8]>> = vec![
        Cow::Borrowed(include_bytes!("../../assets/fonts/Geist-Regular.ttf")),
        Cow::Borrowed(include_bytes!("../../assets/fonts/Geist-Medium.ttf")),
        Cow::Borrowed(include_bytes!("../../assets/fonts/Geist-SemiBold.ttf")),
        Cow::Borrowed(include_bytes!("../../assets/fonts/Geist-Bold.ttf")),
        Cow::Borrowed(include_bytes!(
            "../../assets/fonts/JetBrainsMono-Regular.ttf"
        )),
        Cow::Borrowed(include_bytes!(
            "../../assets/fonts/JetBrainsMono-Medium.ttf"
        )),
    ];
    if let Err(e) = cx.text_system().add_fonts(fonts) {
        crate::log_msg(&format!("ui: font: {e:#}"));
    }
}

/// Icone e logo incorporati, letti da GPUI per `svg()` e `img()`.
pub struct Assets;

macro_rules! icons {
    ($($name:literal),* $(,)?) => {
        &[$( (concat!("icons/", $name, ".svg"), include_bytes!(concat!("../../assets/icons/", $name, ".svg")) as &[u8]) ),*]
    };
}

const FILES: &[(&str, &[u8])] = icons!(
    "lib",
    "cloud",
    "gear",
    "search",
    "edit",
    "upload",
    "link",
    "scissor",
    "folder",
    "trash",
    "rename",
    "check",
    "chev",
    "tri",
    "more",
    "eye",
    "back",
    "vol",
    "mute",
    "pause",
    "prev",
    "next",
    "undo",
    "redo",
    "split",
    "text",
    "diamond",
    "plus",
    "key-on",
    "key-smooth",
    "ban",
    "x",
    "alert",
);

const LOGO: &[u8] = include_bytes!("../../assets/logo-64.png");

impl AssetSource for Assets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        if path == "logo.png" {
            return Ok(Some(Cow::Borrowed(LOGO)));
        }
        Ok(FILES
            .iter()
            .find(|(p, _)| *p == path)
            .map(|(_, b)| Cow::Borrowed(*b)))
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        Ok(FILES
            .iter()
            .filter(|(p, _)| p.starts_with(path))
            .map(|(p, _)| SharedString::from(*p))
            .collect())
    }
}

/// Percorso di un'icona per `svg().path(...)`.
pub fn icon(name: &str) -> SharedString {
    format!("icons/{name}.svg").into()
}
