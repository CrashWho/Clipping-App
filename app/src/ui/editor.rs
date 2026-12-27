//! Pagina Editor: una sola barra in alto, anteprima grande, pannello a destra
//! (Media, Elemento, Colore, Audio), strumenti e timeline sotto. Il progetto vive in `<clip>.clipproj`; la clip originale
//! non viene mai toccata.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use clipping_core::keys::{Ease, Prop};
use clipping_core::library::{Clip, clip_label, display_title};
use clipping_core::playback::{PEAK_US, fmt_tc, vol_to_y, y_to_vol};
use clipping_core::project::{
    Align, Doc, Item, OpenError, Project, Source, TRANS_DEFAULT_US, TRANS_MAX_US, TRANS_MIN_US,
    TextStyle, TrackKind, TransKind, Transition, fit_rect, project_path, snap,
};
use clipping_core::scene::{hit_at, rotation_toward};
use clipping_core::timeline::{SPEED_SNAPS, speed_from_fraction, speed_label, speed_to_fraction};
use gpui::{
    AnyElement, App, AppContext, Bounds, ClipboardEntry, Context, CursorStyle, Entity,
    ExternalPaths, FocusHandle, FontWeight, InteractiveElement, IntoElement, KeyBinding,
    MouseButton, ObjectFit, ParentElement, Pixels, Point, Render, RenderImage, ScrollWheelEvent,
    SharedString, StatefulInteractiveElement, Styled, StyledImage, Window, actions, canvas, div,
    img, prelude::FluentBuilder, px, svg,
};

use super::input::{InputEvent, TextInput};
use super::player::primary_button;
use super::projects::ProjRef;
use super::ring::dial;
use super::shell::{Page, Root, tip};
use super::widgets::{dropdown, fraction_at, segmented_with, slider};
use super::{Ui, theme};
use crate::bridge::TrayCmd;
use crate::editor::preview::{Preview, preview_width};
use crate::ui_logic::{
    MediaKind, buffer_lines, clock, file_name, fit_zoom, media_kind, ruler_step_us, us_to_x,
    x_to_us,
};

actions!(
    editor,
    [
        EdPlay,
        EdSplit,
        EdDelete,
        EdDuplicate,
        EdUndo,
        EdRedo,
        EdPaste,
        EdPrevFrame,
        EdNextFrame,
        EdClose
    ]
);

pub fn bind_keys(cx: &mut App) {
    let c = Some("Editor && !TextInput");
    cx.bind_keys([
        KeyBinding::new("space", EdPlay, c),
        KeyBinding::new("s", EdSplit, c),
        KeyBinding::new("delete", EdDelete, c),
        KeyBinding::new("backspace", EdDelete, c),
        KeyBinding::new("ctrl-d", EdDuplicate, c),
        KeyBinding::new("ctrl-z", EdUndo, c),
        KeyBinding::new("ctrl-y", EdRedo, c),
        KeyBinding::new("ctrl-shift-z", EdRedo, c),
        KeyBinding::new("ctrl-v", EdPaste, c),
        KeyBinding::new("left", EdPrevFrame, c),
        KeyBinding::new("right", EdNextFrame, c),
        KeyBinding::new("escape", EdClose, c),
    ]);
}

const ROW_H: f32 = 34.0;
const ROW_GAP: f32 = 4.0;
const RULER_H: f32 = 22.0;
const HEAD_W: f32 = 118.0;
/// Margine laterale dell'editor.
const ED_PAD: f32 = 20.0;
/// Distanza dal bordo di un elemento che vale come presa per il trim.
const EDGE_PX: f32 = 7.0;
/// Margine sopra e sotto gli elementi nella loro traccia.
const ITEM_PAD: f32 = 2.0;
/// Distanza dalla linea del volume che vale come presa.
const VOL_GRAB_PX: f32 = 4.0;
/// Aggancio a bordi e testina.
const SNAP_PX: f32 = 8.0;
/// Segno della transizione sulla timeline: altezza e larghezza minima.
const TRANS_MARK_H: f32 = 10.0;
const TRANS_MARK_MIN_PX: f32 = 10.0;
/// Diamante di un keyframe sulla timeline.
const KEY_MARK_PX: f32 = 10.0;

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Knob {
    Scale,
    Rotation,
    Opacity,
    Volume,
    FadeIn,
    FadeOut,
    /// Volume della traccia dell'elemento selezionato.
    TrackVolume,
    Exposure,
    Contrast,
    Saturation,
    Temperature,
    Tint,
    Vignette,
    LutMix,
    TextSize,
    OutlineWidth,
    /// Durata della transizione in entrata.
    TransDur,
}

impl Knob {
    /// (minimo, massimo) nel valore mostrato.
    fn range(self) -> (f32, f32) {
        match self {
            Knob::Scale => (0.05, 3.0),
            Knob::Rotation => (-180.0, 180.0),
            Knob::Opacity => (0.0, 1.0),
            Knob::Volume | Knob::TrackVolume => (0.0, 2.0),
            Knob::FadeIn | Knob::FadeOut => (0.0, 3.0),
            Knob::Exposure => (-2.0, 2.0),
            Knob::Contrast | Knob::Saturation => (0.0, 2.0),
            Knob::Temperature | Knob::Tint => (-1.0, 1.0),
            Knob::Vignette | Knob::LutMix => (0.0, 1.0),
            Knob::TextSize => (12.0, 300.0),
            Knob::OutlineWidth => (1.0, 24.0),
            Knob::TransDur => (TRANS_MIN_US as f32 / 1e6, TRANS_MAX_US as f32 / 1e6),
        }
    }

    /// Valore neutro (doppio clic sul cursore).
    fn neutral(self) -> f32 {
        match self {
            Knob::Scale
            | Knob::Opacity
            | Knob::Volume
            | Knob::TrackVolume
            | Knob::Contrast
            | Knob::Saturation
            | Knob::LutMix => 1.0,
            Knob::Rotation
            | Knob::FadeIn
            | Knob::FadeOut
            | Knob::Exposure
            | Knob::Temperature
            | Knob::Tint
            | Knob::Vignette => 0.0,
            Knob::TextSize => TextStyle::default().size,
            Knob::OutlineWidth => 4.0,
            Knob::TransDur => TRANS_DEFAULT_US as f32 / 1e6,
        }
    }

    /// Proprietà animabile con i keyframe.
    fn prop(self) -> Option<Prop> {
        Some(match self {
            Knob::Scale => Prop::Scale,
            Knob::Rotation => Prop::Rotation,
            Knob::Opacity => Prop::Opacity,
            Knob::Volume => Prop::Volume,
            Knob::Exposure => Prop::Exposure,
            Knob::Contrast => Prop::Contrast,
            Knob::Saturation => Prop::Saturation,
            Knob::Temperature => Prop::Temperature,
            Knob::Tint => Prop::Tint,
            Knob::Vignette => Prop::Vignette,
            _ => return None,
        })
    }

    /// Valore per l'elemento `it` del progetto `p`, a `rel` dal suo inizio.
    fn get_in(self, p: &Project, it: &Item, rel: i64) -> f32 {
        match self {
            Knob::TrackVolume => p.track_of(it.id).map_or(1.0, |t| p.tracks[t].volume),
            k => k.get(it, rel),
        }
    }

    fn set_in(self, p: &mut Project, id: u64, v: f32, rel: i64) {
        match self {
            Knob::TrackVolume => {
                if let Some(t) = p.track_of(id) {
                    p.tracks[t].volume = v;
                }
            }
            // Entro il limite delle maniglie.
            Knob::TransDur => {
                if let Some(t) = p.item(id).and_then(|it| it.trans_in) {
                    let dur_us = ((v * 10.0).round() * 100_000.0) as i64;
                    p.set_transition(id, Some(Transition { dur_us, ..t }));
                }
            }
            k => {
                if let Some(it) = p.item_mut(id) {
                    k.set(it, v, rel);
                }
            }
        }
    }

    fn get(self, it: &Item, rel: i64) -> f32 {
        if let Some(p) = self.prop() {
            return it.value_at(p, rel);
        }
        match self {
            Knob::TrackVolume => 1.0,
            Knob::Scale => it.scale,
            Knob::Rotation => it.rotation,
            Knob::Opacity => it.opacity,
            Knob::Volume => it.volume,
            Knob::FadeIn => it.fade_in_us as f32 / 1e6,
            Knob::FadeOut => it.fade_out_us as f32 / 1e6,
            Knob::Exposure => it.grade.exposure,
            Knob::Contrast => it.grade.contrast,
            Knob::Saturation => it.grade.saturation,
            Knob::Temperature => it.grade.temperature,
            Knob::Tint => it.grade.tint,
            Knob::Vignette => it.grade.vignette,
            Knob::LutMix => it.grade.lut_mix,
            Knob::TextSize => match &it.source {
                Source::Text { style, .. } => style.size,
                _ => 0.0,
            },
            Knob::OutlineWidth => match &it.source {
                Source::Text { style, .. } => style.outline.map_or(0.0, |o| o.1),
                _ => 0.0,
            },
            Knob::TransDur => it.trans_in.map_or(0.0, |t| t.dur_us as f32 / 1e6),
        }
    }

    /// Con keyframe sulla proprietà scrive il key a `rel`.
    fn set(self, it: &mut Item, v: f32, rel: i64) {
        if let Some(p) = self.prop() {
            let v = match self {
                Knob::Scale => {
                    // Si scala dal centro.
                    it.set_scale_centered(rel, v);
                    return;
                }
                Knob::Rotation => v.round(),
                Knob::Opacity | Knob::Volume => v,
                // Due decimali: vicino al neutro si torna neutri davvero.
                _ => (v * 100.0).round() / 100.0,
            };
            it.set_value(p, rel, v);
            return;
        }
        match self {
            Knob::Scale => {
                // Si scala dal centro.
                let (w, h) = it.source.size();
                let (cx, cy) = (
                    it.x + w as f32 * it.scale / 2.0,
                    it.y + h as f32 * it.scale / 2.0,
                );
                it.scale = v;
                it.x = cx - w as f32 * v / 2.0;
                it.y = cy - h as f32 * v / 2.0;
            }
            Knob::Rotation => it.rotation = v.round(),
            Knob::Opacity => it.opacity = v,
            Knob::Volume => it.volume = v,
            Knob::TrackVolume | Knob::TransDur => {}
            Knob::FadeIn => it.fade_in_us = ((v * 1e6) as i64).min(it.dur_us / 2),
            Knob::FadeOut => it.fade_out_us = ((v * 1e6) as i64).min(it.dur_us / 2),
            // Due decimali: vicino al neutro si torna neutri davvero.
            Knob::Exposure => it.grade.exposure = (v * 100.0).round() / 100.0,
            Knob::Contrast => it.grade.contrast = (v * 100.0).round() / 100.0,
            Knob::Saturation => it.grade.saturation = (v * 100.0).round() / 100.0,
            Knob::Temperature => it.grade.temperature = (v * 100.0).round() / 100.0,
            Knob::Tint => it.grade.tint = (v * 100.0).round() / 100.0,
            Knob::Vignette => it.grade.vignette = (v * 100.0).round() / 100.0,
            Knob::LutMix => it.grade.lut_mix = (v * 100.0).round() / 100.0,
            Knob::TextSize => restyle(it, |s| s.size = v.round()),
            Knob::OutlineWidth => restyle(it, |s| {
                if let Some(o) = s.outline.as_mut() {
                    o.1 = v.round();
                }
            }),
        }
    }

    fn shown(self, v: f32) -> String {
        match self {
            Knob::Scale | Knob::Opacity | Knob::Volume | Knob::TrackVolume => {
                format!("{:.0}%", v * 100.0)
            }
            Knob::FadeIn | Knob::FadeOut | Knob::TransDur => format!("{v:.1} s"),
            Knob::Rotation => format!("{v:.0}°"),
            Knob::Exposure => format!("{v:+.1} EV"),
            Knob::Contrast | Knob::Saturation | Knob::Vignette | Knob::LutMix => {
                format!("{:.0}%", v * 100.0)
            }
            Knob::Temperature | Knob::Tint => format!("{:+.0}", v * 100.0),
            Knob::TextSize | Knob::OutlineWidth => format!("{v:.0} px"),
        }
    }
}

#[derive(Clone, Copy)]
enum Drag {
    Playhead,
    Move {
        id: u64,
        grab_us: i64,
    },
    TrimStart(u64),
    TrimEnd(u64),
    /// Riquadro nell'anteprima: distanza del clic dall'angolo, in px del canvas.
    Pip {
        id: u64,
        dx: f32,
        dy: f32,
    },
    Knob(Knob),
    /// Cursore della velocità.
    Speed,
    /// Maniglia di rotazione nell'anteprima.
    Rotate(u64),
    /// Angolo tirato nell'anteprima (-1 o 1 sui due lati), e distanza del
    /// clic da lì in px del canvas.
    Resize {
        id: u64,
        corner: (f32, f32),
        dx: f32,
        dy: f32,
    },
    /// Linea del volume di un elemento audio; `top` = bordo alto
    /// dell'elemento nella timeline.
    Volume {
        id: u64,
        top: f32,
    },
}

pub struct EditorView {
    /// Clip del progetto, o montaggio.
    owner: ProjRef,
    /// Per un montaggio la clip che avrebbe (vedi `montage::montage_clip`).
    clip_path: PathBuf,
    file: PathBuf,
    pub(super) doc: Doc,
    preview: Preview,
    pub(super) selected: Option<u64>,
    /// Altri elementi scelti con Ctrl+clic (tagli e Canc insieme).
    also: Vec<u64>,
    /// Risoluzione dell'anteprima (altezza), scelta dall'utente.
    preview_h: u32,
    pub(super) focus: FocusHandle,
    /// Frame mostrati: (versione, immagine) per elemento.
    /// Frame composto dell'anteprima (versione, immagine).
    frame_img: Option<(u64, Arc<RenderImage>)>,
    /// Errore dell'ultima LUT caricata (mostrato sotto il pulsante).
    lut_error: Option<String>,
    seen_version: u64,
    zoom: f32,
    scroll_us: i64,
    lanes: Rc<Cell<Bounds<Pixels>>>,
    stage: Rc<Cell<Bounds<Pixels>>>,
    knobs: HashMap<u8, Rc<Cell<Bounds<Pixels>>>>,
    /// Campo del testo del titolo scelto (id dell'elemento).
    text_input: Option<(u64, Entity<TextInput>, gpui::Subscription)>,
    /// Font per i titoli (letti alla prima apertura del menu).
    fonts: Vec<SharedString>,
    font_menu: bool,
    /// Menu della transizione in entrata aperto.
    trans_menu: bool,
    /// Scheda del pannello a destra.
    props_tab: PropsTab,
    /// Elemento per cui la scheda è già stata scelta: selezionandone un altro
    /// da Media si passa alle sue proprietà.
    tab_for: Option<u64>,
    /// Menu della risoluzione dell'anteprima aperto.
    res_menu: bool,
    /// Diamante scelto sulla timeline: elemento e tempo dal suo inizio.
    sel_key: Option<(u64, i64)>,
    /// Titolo per cui la scrittura ha già il suo passo di annulla.
    text_undo: Option<u64>,
    /// Forme d'onda per (file, traccia audio); `None` = in lettura.
    waves: HashMap<(PathBuf, usize), Option<Arc<Vec<u8>>>>,
    drag: Option<Drag>,
    changed_at: Option<Instant>,
    fitted: bool,
    /// Nomi delle clip del progetto che sono in libreria.
    names: HashMap<PathBuf, String>,
    /// Perché l'ultima velocità provata col cursore non va.
    speed_error: Option<String>,
}

impl EditorView {
    /// Elementi scelti: quello principale più quelli con Ctrl+clic.
    fn selection(&self) -> Vec<u64> {
        self.selected
            .into_iter()
            .chain(self.also.iter().copied())
            .collect()
    }

    pub(super) fn preview_pause(&mut self) {
        self.preview.pause();
    }

    /// Scrive subito le modifiche non ancora salvate.
    pub(super) fn save_now(&mut self) -> std::io::Result<()> {
        if self.changed_at.take().is_none() {
            return Ok(());
        }
        self.doc.project.save(&self.file)
    }

    pub(super) fn clip_path(&self) -> &Path {
        &self.clip_path
    }

    pub(super) fn is_montage(&self) -> bool {
        matches!(self.owner, ProjRef::Montage(_))
    }

    /// File del progetto.
    pub(super) fn file(&self) -> &Path {
        &self.file
    }

    /// Nome di un file: quello della clip in libreria, se lo è.
    fn name_of(&self, path: &Path) -> String {
        self.names
            .get(path)
            .cloned()
            .unwrap_or_else(|| file_name(path))
    }

    /// Nome di un elemento: il file, o la prima riga di un titolo.
    fn label(&self, it: &Item) -> String {
        match &it.source {
            Source::Text { style, .. } => style.text.lines().next().unwrap_or("").to_string(),
            s => self.name_of(s.path()),
        }
    }

    /// Avviso di un comando con i nomi delle clip al posto dei file.
    fn with_names(&self, msg: String) -> String {
        self.names.iter().fold(msg, |m, (path, name)| {
            m.replace(&format!("«{}»", file_name(path)), &format!("«{name}»"))
        })
    }

    fn read_names(&mut self, clips: &[Clip]) {
        let now = chrono::Local::now().naive_local();
        self.names = self
            .doc
            .project
            .media_files()
            .into_iter()
            .filter_map(|p| {
                let c = clips.iter().find(|c| c.path == p)?;
                Some((p, clip_label(c, now)))
            })
            .collect();
    }
}

const NEWER: &str = "Il progetto è stato creato con una versione più nuova di Clipping: \
                     aggiorna per aprirlo.";

/// Schede del pannello a destra.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PropsTab {
    Media,
    Element,
    Color,
    Audio,
}

/// Posto del cursore della velocità in `EditorView::knobs`.
const SPEED_KEY: u8 = u8::MAX;

fn knob_key(k: Knob) -> u8 {
    k as u8
}

/// Ordine delle righe: tracce video dalla più alta, poi le audio.
fn display_order(p: &Project) -> Vec<usize> {
    let mut v: Vec<usize> = (0..p.tracks.len())
        .filter(|&i| p.tracks[i].kind == TrackKind::Video)
        .rev()
        .collect();
    v.extend((0..p.tracks.len()).filter(|&i| p.tracks[i].kind == TrackKind::Audio));
    v
}

/// Colore dell'elemento per tipo (dal mockup).
/// Forma d'onda di un elemento audio: una barretta ogni 2 px, alta quanto
/// il picco per il volume dell'elemento.
///
/// `zoom` = px per secondo di file (con la velocità già dentro).
fn wave_canvas(peaks: Arc<Vec<u8>>, in_us: i64, volume: f32, zoom: f32) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |b: Bounds<Pixels>, _, window, _| {
            let w = f32::from(b.size.width);
            let h = f32::from(b.size.height);
            let mid = f32::from(b.origin.y) + h / 2.0;
            let color = gpui::white().opacity(0.28);
            let mut x = 0.0;
            while x < w {
                let a = in_us + (x / zoom * 1e6) as i64;
                let z = in_us + ((x + 2.0) / zoom * 1e6) as i64;
                let (i0, i1) = (
                    (a / PEAK_US) as usize,
                    ((z / PEAK_US) as usize).max((a / PEAK_US) as usize + 1),
                );
                let peak = peaks
                    .get(i0..i1.min(peaks.len()))
                    .and_then(|s| s.iter().max())
                    .copied()
                    .unwrap_or(0);
                let amp = (f32::from(peak) / 255.0 * volume).min(1.0) * (h / 2.0 - 1.0);
                if amp >= 0.5 {
                    window.paint_quad(gpui::fill(
                        Bounds::new(
                            gpui::point(b.origin.x + px(x), px(mid - amp)),
                            gpui::size(px(1.5), px(amp * 2.0)),
                        ),
                        color,
                    ));
                }
                x += 2.0;
            }
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// Vero se l'elemento suona (audio o video col suo audio).
fn has_audio(it: &Item) -> bool {
    matches!(
        it.source,
        Source::Audio { .. } | Source::Video { audio: true, .. }
    )
}

/// Misura di un titolo disegnato a scala canvas.
fn measure_text(style: &TextStyle) -> (u32, u32) {
    match crate::editor::text::render(style, 1.0) {
        Ok((w, h, _)) => (w, h),
        Err(e) => {
            crate::log_msg(&format!("titolo: {e:#}"));
            (
                (style.size * style.text.chars().count() as f32 * 0.6) as u32,
                style.size as u32,
            )
        }
    }
}

/// Cambia lo stile di un titolo, lo rimisura e lo tiene centrato.
fn restyle(it: &mut Item, f: impl FnOnce(&mut TextStyle)) {
    let Source::Text { style, w, h } = &mut it.source else {
        return;
    };
    let (cx, cy) = (
        it.x + *w as f32 * it.scale / 2.0,
        it.y + *h as f32 * it.scale / 2.0,
    );
    f(style);
    let (nw, nh) = measure_text(style);
    *w = nw.max(1);
    *h = nh.max(1);
    it.x = (cx - *w as f32 * it.scale / 2.0).round();
    it.y = (cy - *h as f32 * it.scale / 2.0).round();
}

/// Colori proposti per i titoli.
const TEXT_COLORS: [[u8; 4]; 8] = [
    [255, 255, 255, 255],
    [10, 10, 12, 255],
    [242, 236, 226, 255],
    [255, 214, 64, 255],
    [255, 82, 82, 255],
    [72, 196, 255, 255],
    [96, 220, 140, 255],
    [190, 120, 255, 255],
];

/// Pulsantino acceso/spento (bianco osso quando acceso, niente arancio).
fn chip(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    on: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .px(px(9.))
        .py(px(4.))
        .rounded(px(6.))
        .text_size(px(11.5))
        .cursor_pointer()
        .border_1()
        .border_color(theme::line_strong())
        .when(on, |d| d.bg(theme::bone()).text_color(theme::graphite()))
        .when(!on, |d| {
            d.text_color(theme::muted()).hover(|s| s.bg(theme::hover()))
        })
        .child(label)
}

/// Colore di un elemento; `main` = è del video principale del progetto.
fn item_color(it: &Item, main: bool) -> gpui::Rgba {
    match &it.source {
        Source::Video { .. } if main => gpui::rgb(0x344766),
        Source::Video { .. } => gpui::rgb(0x563f80),
        Source::Image { .. } => gpui::rgb(0x285e66),
        Source::Text { .. } => gpui::rgb(0x5e4a63),
        Source::Audio { stream: 0, .. } => gpui::rgb(0x2b5640),
        Source::Audio { .. } => gpui::rgb(0x5b4a2e),
    }
}

impl Root {
    pub(super) fn open_editor(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clip) = cx
            .global::<Ui>()
            .library
            .snapshot()
            .iter()
            .find(|c| c.id == id)
            .cloned()
        else {
            return;
        };
        if self.page == Page::Editor
            && self
                .editor
                .as_ref()
                .is_some_and(|e| e.owner == ProjRef::Clip(id))
        {
            return;
        }
        self.close_player(window, cx);
        self.close_editor(window, cx);
        clipping_core::project::adopt_old_project(&clip.path);
        let file = project_path(&clip.path);
        let project = match Project::open(&file) {
            Ok(Some(p)) => p,
            Ok(None) => Project::from_clip(
                &clip.path,
                clip.width,
                clip.height,
                clip.fps,
                clip.duration_ms as i64 * 1000,
                clip.audio_tracks as usize,
            ),
            // Mai aprire un progetto vuoto al suo posto: il salvataggio
            // automatico cancellerebbe quello vero.
            Err(OpenError::Newer) => {
                self.show_error(NEWER.into(), cx);
                return;
            }
            Err(OpenError::Unreadable(why)) => {
                crate::log_msg(&format!("progetto {}: {why}", file.display()));
                self.show_error_action(
                    "Il progetto di questa clip non si legge",
                    "Il file è rovinato e non l'ho toccato. Se ricominci, il vecchio resta \
                     accanto al nuovo, col nome che finisce in .rovinato."
                        .into(),
                    super::notice::Action::RestartProject(id),
                    cx,
                );
                return;
            }
        };
        self.selected = Some(id);
        self.show_editor(ProjRef::Clip(id), clip.path, file, project, window, cx);
    }

    /// Apre il montaggio salvato in `file`.
    pub(super) fn open_montage(
        &mut self,
        file: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let owner = ProjRef::Montage(file.clone());
        if self.page == Page::Editor && self.editor.as_ref().is_some_and(|e| e.owner == owner) {
            return;
        }
        let Some(clip) = clipping_core::montage::clip_of_project(&file) else {
            return;
        };
        self.close_player(window, cx);
        self.close_editor(window, cx);
        let project = match Project::open(&file) {
            Ok(Some(p)) => p,
            Ok(None) => {
                self.show_error("Il montaggio non c'è più.".into(), cx);
                return;
            }
            Err(OpenError::Newer) => {
                self.show_error(NEWER.into(), cx);
                return;
            }
            Err(OpenError::Unreadable(why)) => {
                crate::log_msg(&format!("progetto {}: {why}", file.display()));
                self.show_error(
                    "Il montaggio non si legge: il file è rovinato e non l'ho toccato.".into(),
                    cx,
                );
                return;
            }
        };
        self.show_editor(owner, clip, file, project, window, cx);
    }

    fn show_editor(
        &mut self,
        owner: ProjRef,
        clip_path: PathBuf,
        file: PathBuf,
        project: Project,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let missing = project.missing_sources();
        let preview_h =
            clipping_core::config::Config::load(&crate::app::config_path()).editor_preview;
        let preview = Preview::new(&project, preview_width(preview_h));
        let focus = cx.focus_handle();
        focus.focus(window);
        let mut view = EditorView {
            owner,
            clip_path,
            file,
            doc: Doc::new(project),
            preview,
            selected: None,
            also: Vec::new(),
            preview_h,
            focus,
            frame_img: None,
            lut_error: None,
            seen_version: 0,
            zoom: 60.0,
            scroll_us: 0,
            lanes: Rc::default(),
            stage: Rc::default(),
            knobs: HashMap::new(),
            text_input: None,
            fonts: Vec::new(),
            font_menu: false,
            trans_menu: false,
            props_tab: PropsTab::Media,
            tab_for: None,
            res_menu: false,
            sel_key: None,
            text_undo: None,
            waves: HashMap::new(),
            drag: None,
            changed_at: None,
            fitted: false,
            names: HashMap::new(),
            speed_error: None,
        };
        view.read_names(&cx.global::<Ui>().library.snapshot());
        self.editor = Some(view);
        self.menu = None;
        if self.page != Page::Editor {
            self.editor_from_home = self.page == Page::Home;
        }
        self.page = Page::Editor;
        if !missing.is_empty() {
            let names: Vec<String> = missing.iter().map(|p| file_name(p)).collect();
            self.show_error(
                format!("File mancanti nel progetto: {}", names.join(", ")),
                cx,
            );
        }
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(8))
                    .await;
                let alive = this
                    .update_in(cx, |r, window, cx| r.editor_tick(window, cx))
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }

    /// Il progetto illeggibile resta da parte e si comincia da capo.
    pub(super) fn restart_project(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let snap = cx.global::<Ui>().library.snapshot();
        let Some(clip) = snap.iter().find(|c| c.id == id) else {
            return;
        };
        match Project::set_aside(&clip.path) {
            Ok(()) => self.open_editor(id, window, cx),
            Err(e) => self.show_error(format!("Non riesco a spostare il progetto: {e}"), cx),
        }
    }

    /// Salva il progetto, ferma l'anteprima e libera i frame dalla GPU.
    pub(super) fn close_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut e) = self.editor.take() else {
            return;
        };
        let saved = e.save_now();
        // Immagini incollate e poi tolte: Ctrl+Z ormai non le rimette più.
        // Restano se il progetto su disco è ancora quello vecchio o se un
        // export le sta leggendo.
        if saved.is_ok() && !crate::editor::export::busy() {
            for f in clipping_core::project::orphan_media(&e.clip_path, &e.doc.project) {
                let _ = std::fs::remove_file(f);
            }
        }
        if let Err(err) = saved {
            self.show_error(format!("Progetto non salvato: {err}"), cx);
        }
        if let Some((_, img)) = e.frame_img.take() {
            cx.drop_image(img, Some(window));
        }
        if self.page == Page::Editor {
            self.page = if self.editor_from_home {
                Page::Home
            } else if e.is_montage() {
                Page::Projects
            } else {
                Page::Clips
            };
        }
        self.focus.focus(window);
        cx.notify();
    }

    fn editor_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.page != Page::Editor {
            self.close_editor(window, cx);
            return false;
        }
        let Some(e) = self.editor.as_mut() else {
            return false;
        };
        let wanted: Vec<(PathBuf, usize)> = e
            .doc
            .project
            .tracks
            .iter()
            .flat_map(|t| &t.items)
            .filter_map(|it| match &it.source {
                Source::Audio { path, stream, .. } => Some((path.clone(), *stream)),
                _ => None,
            })
            .filter(|k| !e.waves.contains_key(k))
            .collect();
        for key in wanted {
            e.waves.insert(key.clone(), None);
            cx.spawn(async move |this, cx| {
                let (path, stream) = key.clone();
                let peaks = cx
                    .background_executor()
                    .spawn(async move { crate::editor::waves::read_peaks(&path, stream) })
                    .await;
                let _ = this.update(cx, |r, cx| {
                    if let Some(e) = r.editor.as_mut() {
                        match peaks {
                            Ok(p) => {
                                e.waves.insert(key, Some(Arc::new(p)));
                            }
                            Err(err) => {
                                crate::log_msg(&format!("forma d'onda: {err:#}"));
                            }
                        }
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        let playing = e.preview.is_playing();
        e.preview.tick();
        // Frame nuovi dall'anteprima.
        let version = e.preview.version();
        let mut changed = playing;
        if version != e.seen_version {
            e.seen_version = version;
            if let Some(f) = e.preview.frame()
                && e.frame_img.as_ref().is_none_or(|(v, _)| *v != f.version)
                && let Some(buf) = image::RgbaImage::from_raw(f.w, f.h, (*f.bgra).clone())
            {
                let img = Arc::new(RenderImage::new(vec![image::Frame::new(buf)]));
                if let Some((_, old)) = e.frame_img.replace((f.version, img)) {
                    cx.drop_image(old, Some(window));
                }
            }
            changed = true;
        }
        if let Some(err) = e.preview.error() {
            self.show_error(format!("Anteprima: {err}"), cx);
        }
        let Some(e) = self.editor.as_mut() else {
            return false;
        };
        // Salvataggio automatico 1 s dopo l'ultima modifica.
        if e.drag.is_none()
            && e.changed_at
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(1))
            && let Err(err) = e.save_now()
        {
            self.show_error(format!("Progetto non salvato: {err}"), cx);
        }
        if changed {
            cx.notify();
        }
        true
    }

    /// Dopo una modifica: anteprima aggiornata e salvataggio in arrivo.
    fn ed_changed(&mut self, cx: &mut Context<Self>) {
        if let Some(e) = self.editor.as_mut() {
            e.read_names(&cx.global::<Ui>().library.snapshot());
            e.preview.set_project(&e.doc.project);
            e.changed_at = Some(Instant::now());
            if let Some(id) = e.selected
                && e.doc.project.item(id).is_none()
            {
                e.selected = None;
            }
            let p = &e.doc.project;
            e.also.retain(|id| p.item(*id).is_some());
        }
        cx.notify();
    }

    fn ed_edit(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut Project, Option<u64>, &[u64], i64) -> Result<(), &'static str>,
    ) {
        let Some(e) = self.editor.as_mut() else {
            return;
        };
        let (sel, pos) = (e.selected, e.preview.position_us());
        let all = e.selection();
        match e.doc.edit(|p| f(p, sel, &all, pos)) {
            Ok(()) => self.ed_changed(cx),
            Err(msg) => self.show_error(msg.to_string(), cx),
        }
    }

    /// Come `ed_edit`, per i comandi che spiegano da soli perché non vanno.
    fn ed_try<T>(
        &mut self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut Project) -> Result<T, String>,
    ) -> Option<T> {
        let e = self.editor.as_mut()?;
        match e.doc.edit(f) {
            Ok(v) => {
                self.ed_changed(cx);
                Some(v)
            }
            Err(msg) => {
                let msg = e.with_names(msg);
                self.show_error(msg, cx);
                None
            }
        }
    }

    fn on_ed_duplicate(&mut self, _: &EdDuplicate, _: &mut Window, cx: &mut Context<Self>) {
        let Some(sel) = self.editor.as_ref().map(EditorView::selection) else {
            return;
        };
        if sel.is_empty() {
            return;
        }
        let Some(new) = self.ed_try(cx, |p| p.duplicate(&sel)) else {
            return;
        };
        // Scelte le copie di ciò che era scelto (non gli audio aggiunti).
        if let Some(e) = self.editor.as_mut() {
            let mut new = new.into_iter().take(sel.len());
            e.selected = new.next();
            e.also = new.collect();
            e.sel_key = None;
        }
    }

    fn ed_close_gaps(&mut self, cx: &mut Context<Self>) {
        self.ed_try(cx, Project::close_gaps);
    }

    /// Velocità al punto `x` del cursore, sempre a partire da com'era il
    /// progetto prima di toccarlo.
    fn ed_drag_speed(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_mut() else {
            return;
        };
        let (Some(id), Some(b)) = (e.selected, e.knobs.get(&SPEED_KEY)) else {
            return;
        };
        let speed = speed_from_fraction(fraction_at(b.get(), x));
        let Some(mut p) = e.doc.before().cloned() else {
            return;
        };
        // Un export può essere finito mentre si trascina.
        p.exported.clone_from(&e.doc.project.exported);
        if p.item(id).is_some_and(|it| it.speed == speed) {
            // Tornato al punto di partenza: nessun passo di annulla.
            e.speed_error = None;
            e.doc.project = p;
        } else {
            match p.set_speed(id, speed) {
                Ok(lead) => {
                    // Audio più lungo del suo video: conta la parte sotto.
                    if p.item(id).is_none_or(|it| it.speed != speed) {
                        e.selected = Some(lead);
                    }
                    e.speed_error = None;
                    e.doc.project = p;
                }
                // Resta l'ultima velocità buona; il motivo si dice alla fine.
                Err(msg) => {
                    e.speed_error = Some(e.with_names(msg));
                    return;
                }
            }
        }
        e.preview.update_live(&e.doc.project);
        e.changed_at = Some(Instant::now());
        cx.notify();
    }

    fn ed_speed_section(&mut self, it: &Item, cx: &mut Context<Self>) -> AnyElement {
        let speed = it.speed;
        let Some(e) = self.editor.as_mut() else {
            return div().into_any_element();
        };
        let cell = e.knobs.entry(SPEED_KEY).or_default().clone();
        let id = it.id;
        let mut ticks = div()
            .relative()
            .h(px(16.))
            .text_size(px(11.))
            .text_color(theme::dim());
        for s in SPEED_SNAPS {
            let f = speed_to_fraction(s);
            // Etichette centrate sul loro punto, tranne ai due estremi.
            let t = div().absolute().w(px(40.));
            let t = if f <= 0.0 {
                t.left_0()
            } else if f >= 1.0 {
                t.right_0().text_right()
            } else {
                t.left(gpui::relative(f)).ml(px(-20.)).text_center()
            };
            ticks = ticks.child(t.child(speed_label(s)));
        }
        let mut col = div()
            .pt(px(4.))
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_end()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Velocità"))
                    .child(
                        div()
                            .font_family(theme::DISPLAY)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(28.))
                            .line_height(px(32.))
                            .child(speed_label(it.speed)),
                    ),
            )
            .child(slider(
                "ed-speed",
                speed_to_fraction(it.speed),
                cell,
                move |this: &mut Root, x, clicks, cx| {
                    if clicks >= 2 {
                        if let Some(e) = this.editor.as_mut() {
                            e.drag = None;
                        }
                        if speed != 1.0 {
                            this.ed_try(cx, |p| p.set_speed(id, 1.0));
                        }
                        return;
                    }
                    if let Some(e) = this.editor.as_mut() {
                        e.doc.checkpoint();
                        e.drag = Some(Drag::Speed);
                    }
                    this.ed_drag_speed(x, cx);
                },
                cx,
            ))
            .child(ticks);
        if !it.normal() {
            col = col.child(
                div()
                    .pt(px(8.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child("Audio")
                    .child(super::widgets::segmented(
                        "ed-speed-audio",
                        &[(false, "Naturale".into()), (true, "Muto".into())],
                        it.speed_mute,
                        move |this, mute, cx| {
                            this.ed_try(cx, |p| p.set_speed_mute(id, mute));
                        },
                        cx,
                    )),
            );
        }
        col.into_any_element()
    }

    fn on_ed_play(&mut self, _: &EdPlay, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(e) = self.editor.as_mut() {
            e.preview.toggle();
            cx.notify();
        }
    }

    fn on_ed_split(&mut self, _: &EdSplit, _: &mut Window, cx: &mut Context<Self>) {
        self.ed_edit(cx, |p, _, all, pos| {
            if p.split_at(pos, all) == 0 {
                Err("Niente da dividere sotto la testina.")
            } else {
                Ok(())
            }
        });
    }

    fn on_ed_delete(&mut self, _: &EdDelete, _: &mut Window, cx: &mut Context<Self>) {
        if self.editor.as_ref().is_none_or(|e| e.selected.is_none()) {
            return;
        }
        // Diamante scelto: si toglie solo quel keyframe.
        if let Some(e) = self.editor.as_mut()
            && let Some((id, t)) = e.sel_key.take()
            && e.selected == Some(id)
        {
            self.ed_edit(cx, move |p, _, _, _| {
                p.item_mut(id).ok_or("elemento sparito")?.remove_keys_at(t);
                Ok(())
            });
            return;
        }
        self.ed_edit(cx, move |p, _, all, _| {
            all.iter().try_for_each(|id| p.delete(*id))
        });
    }

    fn on_ed_undo(&mut self, _: &EdUndo, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(e) = self.editor.as_mut()
            && e.doc.undo()
        {
            self.ed_changed(cx);
        }
    }

    fn on_ed_redo(&mut self, _: &EdRedo, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(e) = self.editor.as_mut()
            && e.doc.redo()
        {
            self.ed_changed(cx);
        }
    }

    fn step_frame(&mut self, dir: i64, cx: &mut Context<Self>) {
        if let Some(e) = self.editor.as_mut() {
            e.preview.pause();
            let f = e.doc.project.frame_us();
            let pos = e.preview.position_us() + dir * f;
            e.preview.seek(pos);
            cx.notify();
        }
    }

    fn on_ed_prev(&mut self, _: &EdPrevFrame, _: &mut Window, cx: &mut Context<Self>) {
        self.step_frame(-1, cx);
    }

    fn on_ed_next(&mut self, _: &EdNextFrame, _: &mut Window, cx: &mut Context<Self>) {
        self.step_frame(1, cx);
    }

    fn on_ed_close(&mut self, _: &EdClose, window: &mut Window, cx: &mut Context<Self>) {
        if self.export_dialog_open() {
            return;
        }
        self.close_editor(window, cx);
    }

    /// Ctrl+V: immagine dagli appunti nella cartella media del progetto.
    fn on_ed_paste(&mut self, _: &EdPaste, _: &mut Window, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_ref() else {
            return;
        };
        let from_gpui = cx.read_from_clipboard().and_then(|item| {
            item.entries().iter().find_map(|en| match en {
                ClipboardEntry::Image(img) => Some(img.bytes.clone()),
                _ => None,
            })
        });
        let bytes = from_gpui.or_else(crate::shell_ops::clipboard_bitmap);
        let Some(bytes) = bytes else {
            self.show_error("Negli appunti non c'è un'immagine.".into(), cx);
            return;
        };
        let Ok(decoded) = image::load_from_memory(&bytes) else {
            self.show_error("Immagine degli appunti non leggibile.".into(), cx);
            return;
        };
        let dir = clipping_core::project::media_dir(&e.clip_path);
        let name = format!(
            "incollata-{}.png",
            chrono::Local::now().format("%Y-%m-%d_%H-%M-%S-%3f")
        );
        let path = dir.join(name);
        let saved = std::fs::create_dir_all(&dir)
            .map_err(|e| e.to_string())
            .and_then(|_| {
                decoded
                    .save_with_format(&path, image::ImageFormat::Png)
                    .map_err(|e| e.to_string())
            });
        if let Err(err) = saved {
            self.show_error(format!("Immagine non salvata: {err}"), cx);
            return;
        }
        let (w, h) = (decoded.width(), decoded.height());
        self.ed_edit(cx, move |p, _, _, pos| {
            p.paste_image(&path, w, h, pos);
            Ok(())
        });
    }

    /// File trascinati da Esplora risorse: alla testina, traccia libera.
    fn ed_drop_files(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        self.ed_drop_files_at(paths, None, cx);
    }

    /// Lasciati sul pannello Media: entrano solo nei media, non in timeline.
    fn ed_add_to_media(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        let (ok, skipped): (Vec<PathBuf>, Vec<PathBuf>) =
            paths.iter().cloned().partition(|p| media_kind(p).is_some());
        if !ok.is_empty() {
            self.ed_edit(cx, move |p, _, _, _| {
                for f in &ok {
                    p.add_media_file(f);
                }
                Ok(())
            });
        }
        if !skipped.is_empty() {
            let names: Vec<String> = skipped.iter().map(|p| file_name(p)).collect();
            self.show_error(format!("File non aggiunti: {}", names.join(", ")), cx);
        }
    }

    /// Lasciati col mouse sulla timeline: al tempo e sulla traccia sotto il mouse.
    fn ed_drop_on_lanes(
        &mut self,
        paths: &[PathBuf],
        mouse: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let Some(e) = self.editor.as_ref() else {
            return;
        };
        let b = e.lanes.get();
        let lx = f32::from(mouse.x - b.origin.x);
        let ly = f32::from(mouse.y - b.origin.y);
        let t = x_to_us(lx, e.zoom, e.scroll_us).max(0);
        let row = ((ly - RULER_H - ROW_GAP) / (ROW_H + ROW_GAP)).max(0.0) as usize;
        let track = (ly >= RULER_H)
            .then(|| display_order(&e.doc.project).get(row).copied())
            .flatten();
        self.ed_drop_files_at(paths, Some((t, track)), cx);
        // La testina va dove è stato lasciato il file.
        if let Some(e) = self.editor.as_mut() {
            e.preview.pause();
            e.preview.seek(t);
        }
    }

    fn ed_drop_files_at(
        &mut self,
        paths: &[PathBuf],
        target: Option<(i64, Option<usize>)>,
        cx: &mut Context<Self>,
    ) {
        let mut skipped = Vec::new();
        for path in paths {
            let Some(kind) = media_kind(path) else {
                skipped.push(file_name(path));
                continue;
            };
            let meta = match kind {
                MediaKind::Image => None,
                // probe vuole un video: per MP3/WAV basta la durata.
                MediaKind::Audio => match audio_meta(path) {
                    Some(m) => Some(m),
                    None => {
                        skipped.push(file_name(path));
                        continue;
                    }
                },
                MediaKind::Video => match clipping_media::probe(path) {
                    Ok(m) => Some(m),
                    Err(_) => {
                        skipped.push(file_name(path));
                        continue;
                    }
                },
            };
            let path = path.clone();
            let size = image::image_dimensions(&path).ok();
            self.ed_edit(cx, move |p, _, _, pos| {
                let (at, prefer) = target.unwrap_or((pos, None));
                add_media(p, &path, kind, meta.as_ref(), size, at, prefer)
            });
        }
        if !skipped.is_empty() {
            self.show_error(format!("File non aggiunti: {}", skipped.join(", ")), cx);
        }
    }

    pub(super) fn ed_set_knob(&mut self, k: Knob, x: Pixels, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_mut() else {
            return;
        };
        let Some(id) = e.selected else { return };
        let Some(b) = e.knobs.get(&knob_key(k)) else {
            return;
        };
        let f = fraction_at(b.get(), x);
        let (lo, hi) = k.range();
        let v = lo + f * (hi - lo);
        let rel = e
            .doc
            .project
            .item(id)
            .map_or(0, |it| it.rel(e.preview.position_us()));
        k.set_in(&mut e.doc.project, id, v, rel);
        e.preview.set_project(&e.doc.project);
        e.changed_at = Some(Instant::now());
        cx.notify();
    }

    /// Titolo nuovo alla testina, sopra gli altri, e selezionato.
    fn ed_add_text(&mut self, cx: &mut Context<Self>) {
        let style = TextStyle::default();
        let (w, h) = measure_text(&style);
        let mut added = None;
        self.ed_edit(cx, |p, _, _, pos| {
            added = Some(p.add_text(style, w, h, pos));
            Ok(())
        });
        if let (Some(id), Some(e)) = (added, self.editor.as_mut()) {
            e.selected = Some(id);
            e.also.clear();
        }
        cx.notify();
    }

    /// Cambia lo stile del titolo scelto (un passo di annulla).
    fn ed_style(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut TextStyle) + 'static) {
        self.ed_edit(cx, move |p, sel, _, _| {
            let id = sel.ok_or("nessun elemento")?;
            let it = p.item_mut(id).ok_or("elemento sparito")?;
            restyle(it, f);
            Ok(())
        });
    }

    /// Campo del testo per il titolo `id` (si crea quando lo si seleziona).
    fn ed_text_input(
        &mut self,
        id: u64,
        text: &str,
        cx: &mut Context<Self>,
    ) -> Option<Entity<TextInput>> {
        let e = self.editor.as_mut()?;
        if let Some((cur, input, _)) = &e.text_input
            && *cur == id
        {
            // Testo cambiato da fuori (annulla/ripeti): il campo lo segue.
            if input.read(cx).text() != text {
                let text = text.to_string();
                input.update(cx, |t, cx| t.replace_text(&text, cx));
            }
            return Some(input.clone());
        }
        let input = cx.new(|cx| {
            let mut t = TextInput::new("Testo del titolo", cx);
            t.set_text(text, cx);
            t
        });
        let sub = cx.subscribe(
            &input,
            move |this: &mut Root, input, ev: &InputEvent, cx| {
                if !matches!(ev, InputEvent::Changed) {
                    return;
                }
                let text = input.read(cx).text().to_string();
                let Some(e) = this.editor.as_mut() else {
                    return;
                };
                // Un passo di annulla per tutta la scrittura su questo titolo.
                if e.text_undo != Some(id) {
                    e.text_undo = Some(id);
                    e.doc.checkpoint();
                }
                if let Some(it) = e.doc.project.item_mut(id) {
                    restyle(it, |s| s.text = text);
                    e.preview.set_project(&e.doc.project);
                    e.changed_at = Some(Instant::now());
                    cx.notify();
                }
            },
        );
        e.text_input = Some((id, input.clone(), sub));
        e.text_undo = None;
        Some(input)
    }

    /// Proprietà di un titolo: testo, font, stile, colore, allineamento.
    /// "Transizione in entrata" dell'elemento scelto: tipo (o nessuna).
    fn ed_trans_section(&mut self, cur: Option<Transition>, cx: &mut Context<Self>) -> AnyElement {
        let open = self.editor.as_ref().is_some_and(|e| e.trans_menu);
        let options: Vec<SharedString> = std::iter::once("Nessuna")
            .chain(TransKind::ALL.iter().map(|k| k.label()))
            .map(SharedString::from)
            .collect();
        let current = cur.map_or(0, |t| {
            TransKind::ALL
                .iter()
                .position(|k| *k == t.kind)
                .map_or(0, |i| i + 1)
        });
        let menu = dropdown(
            "ed-trans",
            &options,
            current,
            open,
            |this, cx| {
                if let Some(e) = this.editor.as_mut() {
                    e.trans_menu = !e.trans_menu;
                }
                cx.notify();
            },
            move |this, i, cx| {
                if let Some(e) = this.editor.as_mut() {
                    e.trans_menu = false;
                }
                let kind = i
                    .checked_sub(1)
                    .and_then(|k| TransKind::ALL.get(k).copied());
                this.ed_edit(cx, move |p, sel, _, _| {
                    let id = sel.ok_or("nessun elemento")?;
                    let t = kind.map(|kind| Transition {
                        kind,
                        dur_us: p
                            .item(id)
                            .and_then(|it| it.trans_in)
                            .map_or(TRANS_DEFAULT_US, |t| t.dur_us),
                    });
                    if p.set_transition(id, t) {
                        Ok(())
                    } else {
                        Err("serve materiale oltre il taglio: accorcia un po' le due clip")
                    }
                });
            },
            cx,
        )
        .into_any_element();
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .mt(px(6.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Transizione in entrata"),
            )
            .child(menu)
            .into_any_element()
    }

    fn ed_text_section(
        &mut self,
        id: u64,
        style: &TextStyle,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let input = self.ed_text_input(id, &style.text, cx);
        let Some(e) = self.editor.as_mut() else {
            return div().into_any_element();
        };
        if e.fonts.is_empty() && e.font_menu {
            e.fonts = crate::editor::text::font_names()
                .into_iter()
                .map(SharedString::from)
                .collect();
        }
        let mut fonts = e.fonts.clone();
        let cur = match fonts.iter().position(|f| f.as_ref() == style.font) {
            Some(i) => i,
            None => {
                fonts.insert(0, style.font.clone().into());
                0
            }
        };
        let picked = fonts.clone();
        let font_menu = dropdown(
            "ed-font",
            &fonts,
            cur,
            e.font_menu,
            |this, cx| {
                if let Some(e) = this.editor.as_mut() {
                    e.font_menu = !e.font_menu;
                }
                cx.notify();
            },
            move |this, i, cx| {
                if let Some(e) = this.editor.as_mut() {
                    e.font_menu = false;
                }
                if let Some(name) = picked.get(i) {
                    let name = name.to_string();
                    this.ed_style(cx, move |s| s.font = name);
                }
            },
            cx,
        )
        .into_any_element();
        let mut swatches = div().flex().gap(px(6.));
        for (n, c) in TEXT_COLORS.into_iter().enumerate() {
            let on = style.color == c;
            swatches = swatches.child(
                div()
                    .id(("ed-tcol", n))
                    .size(px(20.))
                    .rounded_full()
                    .cursor_pointer()
                    .bg(gpui::rgba(
                        (u32::from(c[0]) << 24)
                            | (u32::from(c[1]) << 16)
                            | (u32::from(c[2]) << 8)
                            | 0xff,
                    ))
                    .border_2()
                    .border_color(if on {
                        theme::bone()
                    } else {
                        theme::line_strong()
                    })
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.ed_style(cx, move |s| s.color = c)),
                    ),
            );
        }
        let align = style.align;
        let mut aligns = div().flex().gap(px(6.));
        for (n, (a, label)) in [
            (Align::Left, "Sinistra"),
            (Align::Center, "Centro"),
            (Align::Right, "Destra"),
        ]
        .into_iter()
        .enumerate()
        {
            aligns = aligns.child(chip(("ed-align", n), label, align == a).on_click(
                cx.listener(move |this, _, _, cx| this.ed_style(cx, move |s| s.align = a)),
            ));
        }
        let (bold, outline, shadow, bg) = (
            style.bold,
            style.outline.is_some(),
            style.shadow.is_some(),
            style.background.is_some(),
        );
        let looks = div()
            .flex()
            .flex_wrap()
            .gap(px(6.))
            .child(chip("ed-bold", "Grassetto", bold).on_click(
                cx.listener(move |this, _, _, cx| this.ed_style(cx, move |s| s.bold = !bold)),
            ))
            .child(
                chip("ed-outline", "Contorno", outline).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.ed_style(cx, move |s| {
                            s.outline = (!outline).then_some(([0, 0, 0, 255], 4.0));
                        })
                    },
                )),
            )
            .child(chip("ed-shadow", "Ombra", shadow).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.ed_style(cx, move |s| {
                        s.shadow = (!shadow).then_some(([0, 0, 0, 160], 4.0, 4.0));
                    })
                },
            )))
            .child(
                chip("ed-bg", "Sfondo", bg).on_click(cx.listener(move |this, _, _, cx| {
                    this.ed_style(cx, move |s| {
                        s.background = (!bg).then_some([0, 0, 0, 150]);
                    })
                })),
            );
        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(div().font_weight(FontWeight::SEMIBOLD).child("Testo"));
        if let Some(input) = input {
            col = col.child(
                div()
                    .h(px(30.))
                    .px(px(8.))
                    .flex()
                    .items_center()
                    .rounded(px(6.))
                    .bg(theme::graphite())
                    .border_1()
                    .border_color(theme::line_strong())
                    .child(input),
            );
        }
        col.child(font_menu)
            .child(looks)
            .child(swatches)
            .child(aligns)
            .into_any_element()
    }

    /// Doppio clic su un cursore: valore neutro.
    fn ed_reset_knob(&mut self, k: Knob, cx: &mut Context<Self>) {
        if let Some(e) = self.editor.as_mut() {
            e.drag = None;
        }
        self.ed_edit(cx, move |p, sel, _, pos| {
            let id = sel.ok_or("nessun elemento")?;
            let rel = p.item(id).ok_or("elemento sparito")?.rel(pos);
            k.set_in(p, id, k.neutral(), rel);
            Ok(())
        });
    }

    /// "Carica LUT…": la LUT si controlla, si copia nei media del progetto
    /// (così il progetto resta valido) e si assegna all'elemento scelto.
    fn ed_pick_lut(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Carica LUT".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(src) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update(cx, |r, cx| r.ed_set_lut(&src, cx));
        })
        .detach();
    }

    fn ed_set_lut(&mut self, src: &Path, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_mut() else {
            return;
        };
        if let Err(err) = crate::editor::grade::load_cube(src) {
            e.lut_error = Some(format!("{}: {err}", file_name(src)));
            cx.notify();
            return;
        }
        let dir = clipping_core::project::media_dir(&e.clip_path);
        let dest = match copy_into(src, &dir) {
            Ok(d) => d,
            Err(err) => {
                e.lut_error = Some(format!("copia della LUT: {err}"));
                cx.notify();
                return;
            }
        };
        e.lut_error = None;
        self.ed_edit(cx, move |p, sel, _, _| {
            let id = sel.ok_or("nessun elemento")?;
            let it = p.item_mut(id).ok_or("elemento sparito")?;
            it.grade.lut = Some(dest);
            if it.grade.lut_mix <= 0.0 {
                it.grade.lut_mix = 1.0;
            }
            Ok(())
        });
    }

    /// Risoluzione dell'anteprima: si applica subito e resta per le prossime volte.
    fn ed_set_preview_res(&mut self, h: u32, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_mut() else {
            return;
        };
        if e.preview_h == h {
            return;
        }
        e.preview_h = h;
        e.preview.set_width(preview_width(h));
        let path = crate::app::config_path();
        let mut cfg = clipping_core::config::Config::load(&path);
        cfg.editor_preview = h;
        if let Err(err) = cfg.save(&path) {
            crate::log_msg(&format!("config: salvataggio: {err}"));
        }
        cx.notify();
    }

    /// Clic sulla timeline: testina, selezione, spostamento o trim.
    fn ed_lanes_down(&mut self, pos: Point<Pixels>, ctrl: bool, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_mut() else {
            return;
        };
        e.sel_key = None;
        let b = e.lanes.get();
        let lx = f32::from(pos.x - b.origin.x);
        let ly = f32::from(pos.y - b.origin.y);
        let t = x_to_us(lx, e.zoom, e.scroll_us);
        if ly < RULER_H {
            e.preview.pause();
            e.preview.seek(t);
            e.drag = Some(Drag::Playhead);
            cx.notify();
            return;
        }
        let order = display_order(&e.doc.project);
        let row = ((ly - RULER_H - ROW_GAP) / (ROW_H + ROW_GAP)).max(0.0) as usize;
        let hit = order.get(row).and_then(|&ti| {
            e.doc.project.tracks[ti].items.iter().find_map(|it| {
                let x0 = us_to_x(it.start_us, e.zoom, e.scroll_us);
                let x1 = us_to_x(it.end_us(), e.zoom, e.scroll_us);
                (lx >= x0 - EDGE_PX && lx <= x1 + EDGE_PX).then_some((it.id, it.start_us, x0, x1))
            })
        });
        match hit {
            // Ctrl+clic: aggiunge o toglie dalla selezione, niente trascinamento.
            Some((id, ..)) if ctrl => match e.selected {
                None => e.selected = Some(id),
                Some(s) if s == id => e.selected = e.also.pop(),
                Some(_) => {
                    if let Some(i) = e.also.iter().position(|x| *x == id) {
                        e.also.remove(i);
                    } else {
                        e.also.push(id);
                    }
                }
            },
            Some((id, start, x0, x1)) => {
                if e.selected != Some(id) && !e.also.contains(&id) {
                    e.also.clear();
                }
                e.selected = Some(id);
                e.doc.checkpoint();
                let top = RULER_H + ROW_GAP + row as f32 * (ROW_H + ROW_GAP) + ITEM_PAD;
                let on_line = e.doc.project.item(id).is_some_and(|it| {
                    has_audio(it)
                        && (ly - top - vol_to_y(it.volume, ROW_H - 2.0 * ITEM_PAD)).abs()
                            <= VOL_GRAB_PX
                });
                e.drag = Some(
                    if on_line && (lx - x0).abs() > EDGE_PX && (lx - x1).abs() > EDGE_PX {
                        Drag::Volume { id, top }
                    } else if (lx - x0).abs() <= EDGE_PX {
                        Drag::TrimStart(id)
                    } else if (lx - x1).abs() <= EDGE_PX {
                        Drag::TrimEnd(id)
                    } else {
                        Drag::Move {
                            id,
                            grab_us: t - start,
                        }
                    },
                );
            }
            None => {
                e.selected = None;
                e.also.clear();
                e.preview.pause();
                e.preview.seek(t);
                e.drag = Some(Drag::Playhead);
            }
        }
        cx.notify();
    }

    /// Clic nell'anteprima: seleziona l'elemento più in alto sotto il mouse.
    fn ed_stage_down(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_mut() else {
            return;
        };
        e.sel_key = None;
        let Some((ox, oy, k)) = stage_box(e) else {
            return;
        };
        let (cxp, cyp) = ((f32::from(pos.x) - ox) / k, (f32::from(pos.y) - oy) / k);
        let t = e.preview.position_us();
        // Maniglia di rotazione dell'elemento scelto.
        let on_handle = e.selected.and_then(|id| {
            let it = e.doc.project.items_at(t).into_iter().find(|i| i.id == id)?;
            let g = sel_geometry(it, k, it.rel(t));
            let (dx, dy) = (f32::from(pos.x) - ox - g.hx, f32::from(pos.y) - oy - g.hy);
            (dx * dx + dy * dy <= ROT_HANDLE * ROT_HANDLE).then_some(id)
        });
        if let Some(id) = on_handle {
            e.doc.checkpoint();
            e.drag = Some(Drag::Rotate(id));
            cx.notify();
            return;
        }
        // Angoli dell'elemento scelto: si ridimensiona.
        let on_corner = e.selected.and_then(|id| {
            let it = e.doc.project.items_at(t).into_iter().find(|i| i.id == id)?;
            let size = (
                e.doc.project.width as f32 * k,
                e.doc.project.height as f32 * k,
            );
            let (px, py) = (cxp * k, cyp * k);
            // Su un elemento piccolo resta posto al centro per spostarlo.
            let (w, h) = it.source.size();
            let side = w.min(h) as f32 * it.value_at(Prop::Scale, it.rel(t)) * k;
            let reach = CORNER_HANDLE.min(side / 3.0);
            CORNERS.into_iter().find_map(|corner| {
                let (hx, hy) = corner_handle(it, k, it.rel(t), corner, size);
                let near = (px - hx).abs().max((py - hy).abs()) <= reach;
                let (x, y) = it.corner_at(it.rel(t), corner);
                near.then_some(Drag::Resize {
                    id,
                    corner,
                    dx: cxp - x,
                    dy: cyp - y,
                })
            })
        });
        if let Some(drag) = on_corner {
            e.doc.checkpoint();
            e.drag = Some(drag);
            cx.notify();
            return;
        }
        let hit = hit_at(&e.doc.project, t, cxp, cyp);
        match hit {
            Some((id, dx, dy)) => {
                e.selected = Some(id);
                e.doc.checkpoint();
                e.drag = Some(Drag::Pip { id, dx, dy });
            }
            None => e.selected = None,
        }
        cx.notify();
    }

    pub(super) fn editor_mouse_move(
        &mut self,
        pos: Point<Pixels>,
        pressed: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(e) = self.editor.as_mut() else {
            return;
        };
        let Some(drag) = e.drag else { return };
        if !pressed {
            self.editor_mouse_up(cx);
            return;
        }
        let b = e.lanes.get();
        let lx = f32::from(pos.x - b.origin.x);
        let ly = f32::from(pos.y - b.origin.y);
        let t = x_to_us(lx, e.zoom, e.scroll_us);
        let tol = (SNAP_PX / e.zoom * 1e6) as i64;
        let playhead = e.preview.position_us();
        match drag {
            Drag::Playhead => {
                e.preview.seek(t);
            }
            Drag::Move { id, grab_us } => {
                let p = &mut e.doc.project;
                let Some(it) = p.item(id) else { return };
                let (dur, kind, cur) = (it.dur_us, it.source.kind(), p.track_of(id).unwrap_or(0));
                let targets = p.snap_targets(Some(id), playhead);
                let raw = (t - grab_us).max(0);
                let s = snap(raw, &targets, tol);
                let start = if s != raw {
                    s
                } else {
                    snap(raw + dur, &targets, tol) - dur
                };
                let order = display_order(p);
                let row = ((ly - RULER_H - ROW_GAP) / (ROW_H + ROW_GAP)).max(0.0) as usize;
                let track = order
                    .get(row)
                    .copied()
                    .filter(|&ti| p.tracks[ti].kind == kind)
                    .unwrap_or(cur);
                if p.move_item(id, track, start.max(0)).is_err() {
                    // Sovrapposto sulla traccia nuova: si prova solo il tempo.
                    let _ = p.move_item(id, cur, start.max(0));
                }
            }
            Drag::TrimStart(id) => {
                let targets = e.doc.project.snap_targets(Some(id), playhead);
                e.doc.project.trim_start(id, snap(t, &targets, tol));
            }
            Drag::TrimEnd(id) => {
                let targets = e.doc.project.snap_targets(Some(id), playhead);
                e.doc.project.trim_end(id, snap(t, &targets, tol));
            }
            Drag::Pip { id, dx, dy } => {
                let Some((ox, oy, k)) = stage_box(e) else {
                    return;
                };
                if let Some(it) = e.doc.project.item_mut(id) {
                    let rel = it.rel(playhead);
                    it.set_value(Prop::X, rel, ((f32::from(pos.x) - ox) / k - dx).round());
                    it.set_value(Prop::Y, rel, ((f32::from(pos.y) - oy) / k - dy).round());
                }
            }
            Drag::Knob(k) => {
                self.ed_set_knob(k, pos.x, cx);
                return;
            }
            Drag::Speed => {
                self.ed_drag_speed(pos.x, cx);
                return;
            }
            Drag::Rotate(id) => {
                let Some((ox, oy, k)) = stage_box(e) else {
                    return;
                };
                if let Some(it) = e.doc.project.item_mut(id) {
                    let rel = it.rel(playhead);
                    let v = |p| it.value_at(p, rel);
                    let (w, h) = it.source.size();
                    let cxp = ox + (v(Prop::X) + w as f32 * v(Prop::Scale) / 2.0) * k;
                    let cyp = oy + (v(Prop::Y) + h as f32 * v(Prop::Scale) / 2.0) * k;
                    let r = rotation_toward(cxp, cyp, f32::from(pos.x), f32::from(pos.y));
                    it.set_value(Prop::Rotation, rel, r);
                }
            }
            Drag::Resize { id, corner, dx, dy } => {
                let Some((ox, oy, k)) = stage_box(e) else {
                    return;
                };
                let (cw, ch) = (e.doc.project.width, e.doc.project.height);
                if let Some(it) = e.doc.project.item_mut(id) {
                    let rel = it.rel(playhead);
                    let to = (
                        (f32::from(pos.x) - ox) / k - dx,
                        (f32::from(pos.y) - oy) / k - dy,
                    );
                    let v = it.scale_toward(rel, corner, to);
                    // Aggancio alla misura che riempie il canvas.
                    let (w, h) = it.source.size();
                    let (full, _, _) = fit_rect(w, h, cw, ch);
                    let v = if (v - full).abs() * w as f32 * k < SNAP_PX {
                        full
                    } else {
                        v
                    };
                    let (min, max) = Knob::Scale.range();
                    it.set_scale_around(rel, v.clamp(min, max.max(full)), (-corner.0, -corner.1));
                }
            }
            Drag::Volume { id, top } => {
                if let Some(it) = e.doc.project.item_mut(id) {
                    let v = y_to_vol(ly - top, ROW_H - 2.0 * ITEM_PAD);
                    let rel = it.rel(playhead);
                    it.set_value(Prop::Volume, rel, v);
                }
            }
        }
        if !matches!(drag, Drag::Playhead) {
            e.preview.update_live(&e.doc.project);
            e.changed_at = Some(Instant::now());
        }
        cx.notify();
    }

    pub(super) fn editor_mouse_up(&mut self, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_mut() else {
            return;
        };
        if let Some(d) = e.drag.take()
            && !matches!(d, Drag::Playhead)
        {
            e.doc.drop_noop();
            let why = e.speed_error.take();
            self.ed_changed(cx);
            if let Some(why) = why {
                self.show_error(why, cx);
            }
        }
    }

    fn ed_wheel(&mut self, ev: &ScrollWheelEvent, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_mut() else {
            return;
        };
        // Qui la rotella muove il tempo; le tracce scorrono dalle intestazioni.
        cx.stop_propagation();
        let d = ev.delta.pixel_delta(px(20.));
        let dy = f32::from(d.y) + f32::from(d.x);
        if ev.modifiers.control {
            e.zoom = (e.zoom * if dy > 0.0 { 1.15 } else { 1.0 / 1.15 }).clamp(0.5, 400.0);
        } else {
            let us = (-dy / e.zoom * 1e6) as i64;
            e.scroll_us = (e.scroll_us + us).max(0);
        }
        cx.notify();
    }

    pub(super) fn render_editor(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(e) = self.editor.as_mut() else {
            return div().into_any_element();
        };
        // Primo giro: zoom che mostra tutto il progetto.
        let lanes_w = f32::from(e.lanes.get().size.width);
        if !e.fitted && lanes_w > 0.0 {
            e.zoom = fit_zoom(e.doc.project.duration_us(), lanes_w - 20.0);
            e.fitted = true;
        }
        let clip = cx
            .global::<Ui>()
            .library
            .snapshot()
            .iter()
            .find(|c| e.owner == ProjRef::Clip(c.id))
            .cloned();
        let Some(e) = self.editor.as_ref() else {
            return div().into_any_element();
        };
        let p = &e.doc.project;
        let montage = e.is_montage();
        let title = match &p.title {
            Some(t) => t.clone(),
            None => clip.as_ref().map(display_title).unwrap_or_default(),
        };
        let what = if montage {
            format!("{} clip", p.clip_count())
        } else {
            clip.as_ref().map(|c| c.game.clone()).unwrap_or_default()
        };
        // Il salvataggio parte da solo poco dopo l'ultima modifica.
        let saved = if e.changed_at.is_some() {
            "salvataggio…"
        } else {
            "salvato"
        };
        let sub = format!(
            "{what}, {}p{}, {}, {saved}",
            p.width.min(p.height),
            p.fps,
            clock(p.duration_us())
        );
        let wide = f32::from(window.viewport_size().width) >= 1100.0;
        let top = div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(4.))
            .h(px(60.))
            .px(px(ED_PAD))
            .child(
                ghost("ed-back", "back", None)
                    .ml(px(-10.))
                    .tooltip(tip(if self.editor_from_home {
                        "Torna alla Home (Esc). È già tutto salvato."
                    } else if montage {
                        "Torna ai progetti (Esc). Il montaggio è già salvato."
                    } else {
                        "Torna alle clip (Esc). Il progetto è già salvato."
                    }))
                    .on_click(cx.listener(|this, _, w, cx| this.close_editor(w, cx))),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .max_w(px(if wide { 480. } else { 300. }))
                    .overflow_hidden()
                    .mr(px(12.))
                    .line_height(px(18.))
                    .child(
                        div()
                            .font_family(theme::DISPLAY)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(15.))
                            .truncate()
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::muted())
                            .whitespace_nowrap()
                            .child(sub),
                    ),
            )
            .child(
                ghost("ed-undo", "undo", None)
                    .when(!e.doc.can_undo(), |d| d.opacity(0.4))
                    .tooltip(tip("Annulla (Ctrl+Z)"))
                    .on_click(cx.listener(|this, _, w, cx| this.on_ed_undo(&EdUndo, w, cx))),
            )
            .child(
                ghost("ed-redo", "redo", None)
                    .when(!e.doc.can_redo(), |d| d.opacity(0.4))
                    .tooltip(tip("Ripeti (Ctrl+Y)"))
                    .on_click(cx.listener(|this, _, w, cx| this.on_ed_redo(&EdRedo, w, cx))),
            )
            .child(div().flex_1())
            .child(self.ed_buffer(wide, cx))
            .child(
                secondary("ed-export", "Esporta")
                    .h(px(38.))
                    .mr(px(8.))
                    .on_click(cx.listener(|this, _, _, cx| this.start_export(false, cx))),
            )
            .child(
                primary_button("ed-export-up", "upload", "Esporta e carica")
                    .h(px(38.))
                    .flex_none()
                    .on_click(cx.listener(|this, _, _, cx| this.start_export(true, cx))),
            );

        let body = div()
            .flex_1()
            .min_h_0()
            .flex()
            .gap(px(14.))
            .px(px(ED_PAD))
            .child(self.ed_stage(cx))
            .child(self.ed_side(wide, cx));
        let tools = self.ed_tools(window, cx);

        let Some(e) = self.editor.as_ref() else {
            return div().into_any_element();
        };
        div()
            .key_context("Editor")
            .track_focus(&e.focus)
            .on_action(cx.listener(Self::on_ed_play))
            .on_action(cx.listener(Self::on_ed_split))
            .on_action(cx.listener(Self::on_ed_delete))
            .on_action(cx.listener(Self::on_ed_duplicate))
            .on_action(cx.listener(Self::on_ed_undo))
            .on_action(cx.listener(Self::on_ed_redo))
            .on_action(cx.listener(Self::on_ed_paste))
            .on_action(cx.listener(Self::on_ed_prev))
            .on_action(cx.listener(Self::on_ed_next))
            .on_action(cx.listener(Self::on_ed_close))
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(top)
            .child(body)
            .child(tools)
            .child(self.ed_timeline(cx))
            .into_any_element()
    }

    /// Stato del buffer nella barra dell'editor: anello e tempo. Il clic salva
    /// una clip, o fa ripartire il buffer in pausa.
    fn ed_buffer(&self, wide: bool, cx: &mut Context<Self>) -> AnyElement {
        let st = &self.buffer;
        let (title, sub) = buffer_lines(st, false);
        let can_save = st.game.is_some() && !st.paused;
        let can_resume = st.paused && !st.starting;
        let alarm = st.problem.is_some() || (st.audio_missing && st.game.is_some());
        let label = if st.just_saved {
            "Clip salvata".to_string()
        } else if can_save && !alarm {
            sub
        } else {
            title.clone()
        };
        let hint: SharedString = match &st.problem {
            Some(why) => format!("{why}. Clic per riprendere il buffer.").into(),
            None if can_save => {
                format!("{title}. Clic o {} per salvare.", self.settings.cfg.hotkey).into()
            }
            None if can_resume => "Buffer in pausa: clic per riprenderlo".into(),
            None => title.into(),
        };
        div()
            .id("ed-buffer")
            .flex()
            .flex_none()
            .items_center()
            .gap(px(10.))
            .h(px(38.))
            .px(px(8.))
            .mr(px(12.))
            .rounded_full()
            .child(dial(st, 30.))
            .when(wide || alarm, |d| {
                d.child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if alarm {
                            theme::danger()
                        } else if can_save {
                            theme::bone()
                        } else {
                            theme::muted()
                        })
                        .child(label),
                )
            })
            .when(can_save || can_resume, |d| {
                d.cursor_pointer()
                    .hover(|s| s.bg(theme::hover()))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.global::<Ui>().bridge.to_tray(if can_save {
                            TrayCmd::Save
                        } else {
                            TrayCmd::TogglePause
                        });
                    }))
            })
            .tooltip(move |_, cx| cx.new(|_| super::shell::Tip(hint.clone())).into())
            .into_any_element()
    }

    /// Pannello a destra: schede in alto, sotto i media o i valori
    /// dell'elemento scelto. I file trascinati qui entrano nei media.
    fn ed_side(&mut self, wide: bool, cx: &mut Context<Self>) -> AnyElement {
        let Some(e) = self.editor.as_mut() else {
            return div().into_any_element();
        };
        if e.selected != e.tab_for {
            e.tab_for = e.selected;
            if e.selected.is_some() && e.props_tab == PropsTab::Media {
                e.props_tab = PropsTab::Element;
            }
        }
        let it = e.selected.and_then(|id| e.doc.project.item(id));
        // Le schede che non valgono per l'elemento scelto sono spente.
        let mut disabled = Vec::new();
        if it.is_none_or(|it| matches!(it.source, Source::Audio { .. })) {
            disabled.push(PropsTab::Color);
        }
        if !it.is_some_and(has_audio) {
            disabled.push(PropsTab::Audio);
        }
        let tab = if disabled.contains(&e.props_tab) {
            PropsTab::Element
        } else {
            e.props_tab
        };
        let opts: [(PropsTab, SharedString); 4] = [
            (PropsTab::Media, "Media".into()),
            (PropsTab::Element, "Elemento".into()),
            (PropsTab::Color, "Colore".into()),
            (PropsTab::Audio, "Audio".into()),
        ];
        let tabs = segmented_with(
            "ed-tab",
            &opts,
            tab,
            &disabled,
            |this, t, cx| {
                if let Some(e) = this.editor.as_mut() {
                    e.props_tab = t;
                    e.font_menu = false;
                    e.trans_menu = false;
                }
                cx.notify();
            },
            cx,
        )
        .into_any_element();
        let inner = if tab == PropsTab::Media {
            self.ed_media(cx)
        } else {
            self.ed_props(tab, cx)
        };
        div()
            .id("ed-side")
            .w(px(if wide { 340. } else { 330. }))
            .flex_none()
            .h_full()
            .rounded(px(16.))
            .bg(theme::surf())
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(div().flex_none().flex().px(px(16.)).pt(px(14.)).child(tabs))
            .child(inner)
            .drag_over::<ExternalPaths>(|s, _, _, _| s.bg(theme::hover()))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                let v = paths.paths().to_vec();
                this.ed_add_to_media(&v, cx);
                if let Some(e) = this.editor.as_mut() {
                    e.props_tab = PropsTab::Media;
                }
            }))
            .into_any_element()
    }

    /// Scheda Media: i file del progetto e "+ Testo".
    fn ed_media(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(e) = self.editor.as_ref() else {
            return div().into_any_element();
        };
        let files: Vec<(PathBuf, &'static str)> = e
            .doc
            .project
            .media_files()
            .into_iter()
            .map(|p| {
                let kind = match media_kind(&p) {
                    Some(MediaKind::Image) => "immagine",
                    Some(MediaKind::Audio) => "audio",
                    _ => "video",
                };
                (p, kind)
            })
            .collect();
        let mut list = div().flex().flex_col().gap(px(6.));
        for (n, (path, kind)) in files.into_iter().enumerate() {
            let missing = !path.exists();
            let add = path.clone();
            let gone = path.clone();
            let label = e.name_of(&path);
            let name = label.clone();
            list = list.child(
                div()
                    .id(("ed-media-file", n))
                    .relative()
                    .group("ed-media-row")
                    .cursor(CursorStyle::OpenHand)
                    .hover(|s| s.bg(theme::hover()))
                    .tooltip(tip(
                        "Trascinalo nella timeline, o clic per metterlo alla testina",
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.ed_drop_files(std::slice::from_ref(&add), cx);
                        this.stay_on_media();
                    }))
                    .on_drag(MediaDrag(path.clone()), move |_, _, _, cx| {
                        let name = name.clone();
                        cx.new(|_| DragGhost(name))
                    })
                    .child(
                        div()
                            .id(("ed-media-del", n))
                            .absolute()
                            .top(px(4.))
                            .right(px(4.))
                            .px(px(5.))
                            .rounded(px(4.))
                            .text_size(px(11.))
                            .text_color(theme::dim())
                            .invisible()
                            .group_hover("ed-media-row", |s| s.visible())
                            .hover(|s| s.bg(theme::raised()).text_color(theme::bone()))
                            .cursor_pointer()
                            .py(px(4.))
                            .child(
                                svg()
                                    .path(theme::icon("x"))
                                    .size(px(11.))
                                    .text_color(theme::muted()),
                            )
                            .tooltip(tip("Togli dal progetto (anche dalla timeline)"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                let gone = gone.clone();
                                this.ed_edit(cx, move |p, _, _, _| {
                                    p.remove_media(&gone);
                                    Ok(())
                                });
                            })),
                    )
                    .flex()
                    .flex_col()
                    .px(px(8.))
                    .py(px(6.))
                    .rounded(px(10.))
                    .bg(theme::raised())
                    .child(
                        div()
                            .text_size(px(12.))
                            .pr(px(20.))
                            .line_clamp(2)
                            .text_color(if missing {
                                theme::danger()
                            } else {
                                theme::bone()
                            })
                            .child(label),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .text_color(theme::dim())
                            .child(if missing { "mancante" } else { kind }),
                    ),
            );
        }
        div()
            .flex_1()
            .min_h_0()
            .px(px(16.))
            .pt(px(14.))
            .pb(px(16.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .child(
                div().flex_none().flex().child(
                    secondary("ed-text", "+ Testo")
                        .tooltip(tip("Titolo alla testina"))
                        .on_click(cx.listener(|this, _, _, cx| this.ed_add_text(cx))),
                ),
            )
            .child(
                div()
                    .id("ed-media-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(list.flex_none())
            .child(
                div()
                    .flex_none()
                    .p(px(12.))
                    .rounded(px(12.))
                    .border_1()
                    .border_dashed()
                    .border_color(theme::line_strong())
                    .text_color(theme::muted())
                    .text_size(px(12.))
                    .text_center()
                    .child("Trascina qui video, immagini o audio, poi portali sulla timeline. Ctrl+V incolla un'immagine."),
            ),
            )
            .into_any_element()
    }

    /// Un media messo in timeline si seleziona da solo: la scheda resta
    /// Media, così se ne aggiungono altri di fila.
    fn stay_on_media(&mut self) {
        if let Some(e) = self.editor.as_mut() {
            e.tab_for = e.selected;
        }
    }

    fn ed_stage(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(e) = self.editor.as_ref() else {
            return div().into_any_element();
        };
        let p = &e.doc.project;
        let pos = e.preview.position_us();
        let cell = e.stage.clone();
        let mut canvas_box = div()
            .relative()
            .bg(gpui::black())
            .rounded(px(12.))
            .overflow_hidden();
        let (bw, bh) = match stage_box(e) {
            Some((_, _, k)) => (p.width as f32 * k, p.height as f32 * k),
            None => (0.0, 0.0),
        };
        canvas_box = canvas_box.w(px(bw)).h(px(bh));
        let k = if p.width > 0 {
            bw / p.width as f32
        } else {
            0.0
        };
        if let Some((_, image)) = &e.frame_img {
            canvas_box = canvas_box.child(
                img(image.clone())
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .rounded(px(12.))
                    .object_fit(ObjectFit::Fill),
            );
        }
        // Selezione: riquadro che contiene l'elemento (anche ruotato) e
        // maniglia di rotazione sopra.
        if let Some(it) = e
            .selected
            .and_then(|id| p.items_at(pos).into_iter().find(|i| i.id == id))
        {
            let g = sel_geometry(it, k, it.rel(pos));
            canvas_box = canvas_box
                .child(
                    div()
                        .absolute()
                        .left(px(g.bx))
                        .top(px(g.by))
                        .w(px(g.bw))
                        .h(px(g.bh))
                        .border_1()
                        .border_color(theme::bone()),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(g.hx - ROT_HANDLE / 2.0))
                        .top(px(g.hy - ROT_HANDLE / 2.0))
                        .size(px(ROT_HANDLE))
                        .rounded_full()
                        .border_2()
                        .border_color(theme::bone())
                        .bg(theme::graphite()),
                )
                .children(CORNERS.map(|corner| {
                    let (x, y) = corner_handle(it, k, it.rel(pos), corner, (bw, bh));
                    let (cx, cy) = (g.bx + g.bw / 2.0, g.by + g.bh / 2.0);
                    div()
                        .absolute()
                        .left(px(x - CORNER_HANDLE / 2.0))
                        .top(px(y - CORNER_HANDLE / 2.0))
                        .size(px(CORNER_HANDLE))
                        .rounded(px(2.))
                        .border_2()
                        .border_color(theme::bone())
                        .bg(theme::graphite())
                        .cursor(if (x - cx) * (y - cy) > 0.0 {
                            CursorStyle::ResizeUpLeftDownRight
                        } else {
                            CursorStyle::ResizeUpRightDownLeft
                        })
                }));
        }
        div()
            .id("ed-stage")
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        canvas(move |b, _, _| cell.set(b), |_, _, _, _| {})
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full(),
                    )
                    .child(canvas_box)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, ev: &gpui::MouseDownEvent, _, cx| {
                            this.ed_stage_down(ev.position, cx)
                        }),
                    ),
            )
            .into_any_element()
    }

    fn ed_props(&mut self, tab: PropsTab, cx: &mut Context<Self>) -> AnyElement {
        let Some(e) = self.editor.as_mut() else {
            return div().into_any_element();
        };
        let panel = div()
            .px(px(16.))
            .pt(px(14.))
            .pb(px(16.))
            .flex()
            .flex_col()
            .gap(px(12.));
        let Some(it) = e.selected.and_then(|id| e.doc.project.item(id)).cloned() else {
            return props_scroll(
                panel.child(
                    div()
                        .text_color(theme::muted())
                        .child("Seleziona un elemento sulla timeline o nell'anteprima."),
                ),
            );
        };
        let label = e.label(&it);
        let track = e
            .doc
            .project
            .track_of(it.id)
            .map(|t| e.doc.project.tracks[t].name.clone())
            .unwrap_or_default();
        let visual = !matches!(it.source, Source::Audio { .. });
        // Testina rispetto all'elemento, per i keyframe.
        let rel = it.rel(e.preview.position_us());
        let key_tol = e.doc.project.frame_us() / 2;
        let trans = visual
            .then(|| e.doc.project.partner(it.id).map(|_| it.trans_in))
            .flatten();
        let mut knobs: Vec<Knob> = Vec::new();
        match tab {
            PropsTab::Element => {
                if matches!(trans, Some(Some(_))) {
                    knobs.push(Knob::TransDur);
                }
                if let Source::Text { style, .. } = &it.source {
                    knobs.push(Knob::TextSize);
                    if style.outline.is_some() {
                        knobs.push(Knob::OutlineWidth);
                    }
                }
                if visual {
                    knobs.extend([Knob::Scale, Knob::Rotation, Knob::Opacity]);
                }
                knobs.extend([Knob::FadeIn, Knob::FadeOut]);
            }
            PropsTab::Color => {
                knobs.extend([
                    Knob::Exposure,
                    Knob::Contrast,
                    Knob::Saturation,
                    Knob::Temperature,
                    Knob::Tint,
                    Knob::Vignette,
                ]);
                if it.grade.lut.is_some() {
                    knobs.push(Knob::LutMix);
                }
            }
            PropsTab::Audio => knobs.extend([Knob::Volume, Knob::TrackVolume]),
            PropsTab::Media => {}
        }
        let mut col = panel
            .child(
                div()
                    .flex()
                    .gap(px(8.))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .child(label),
                    )
                    .child(div().text_color(theme::dim()).child(format!("su {track}"))),
            )
            .when(tab == PropsTab::Element, |d| {
                d.child(
                    div()
                        .flex()
                        .gap(px(8.))
                        .child(field("Inizio", fmt_tc(it.start_us)))
                        .child(field("Durata", fmt_tc(it.dur_us))),
                )
            });
        if visual && tab == PropsTab::Element {
            col = col.child(
                div()
                    .flex()
                    .gap(px(8.))
                    .items_center()
                    // Posizione: un diamante per X e Y insieme.
                    .child(key_diamond(&it, Prop::X, rel, key_tol, cx))
                    .child(field("X", format!("{:.0} px", it.value_at(Prop::X, rel))))
                    .child(field("Y", format!("{:.0} px", it.value_at(Prop::Y, rel)))),
            );
        }
        if tab == PropsTab::Element && Project::has_speed(&it) {
            col = col.child(self.ed_speed_section(&it, cx));
        }
        if tab == PropsTab::Element {
            if let Source::Text { style, .. } = &it.source {
                col = col.child(self.ed_text_section(it.id, style, cx));
            }
            if let Some(cur) = trans {
                col = col.child(self.ed_trans_section(cur, cx));
            }
        }
        let Some(e) = self.editor.as_mut() else {
            return props_scroll(col);
        };
        for k in knobs {
            let cell = e.knobs.entry(knob_key(k)).or_default().clone();
            let (lo, hi) = k.range();
            let v = k.get_in(&e.doc.project, &it, rel);
            let label = match k {
                Knob::Scale => "Scala",
                Knob::Rotation => "Rotazione",
                Knob::Opacity => "Opacità",
                Knob::Volume => "Volume",
                Knob::FadeIn => "Dissolvenza in entrata",
                Knob::FadeOut => "Dissolvenza in uscita",
                Knob::TrackVolume => "Volume traccia",
                Knob::Exposure => "Esposizione",
                Knob::Contrast => "Contrasto",
                Knob::Saturation => "Saturazione",
                Knob::Temperature => "Temperatura",
                Knob::Tint => "Tinta",
                Knob::Vignette => "Vignettatura",
                Knob::LutMix => "Intensità LUT",
                Knob::TextSize => "Dimensione",
                Knob::OutlineWidth => "Spessore contorno",
                Knob::TransDur => "Durata",
            };
            col = col.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .text_size(px(11.5))
                            .text_color(theme::muted())
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .when_some(k.prop(), |d, pr| {
                                        d.child(key_diamond(&it, pr, rel, key_tol, cx))
                                    })
                                    .child(label),
                            )
                            .child(
                                div()
                                    .font_family(theme::MONO)
                                    .text_color(theme::bone())
                                    .child(k.shown(v)),
                            ),
                    )
                    .child(slider(
                        ("knob", knob_key(k) as u64),
                        (v - lo) / (hi - lo),
                        cell,
                        move |this: &mut Root, x, clicks, cx| {
                            if clicks >= 2 {
                                this.ed_reset_knob(k, cx);
                                return;
                            }
                            if let Some(e) = this.editor.as_mut() {
                                e.doc.checkpoint();
                                e.drag = Some(Drag::Knob(k));
                            }
                            this.ed_set_knob(k, x, cx);
                        },
                        cx,
                    )),
            );
        }
        if tab == PropsTab::Color {
            let lut_name = it.grade.lut.as_deref().map(file_name);
            col = col.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        secondary("ed-lut", "Carica LUT…")
                            .on_click(cx.listener(|this, _, _, cx| this.ed_pick_lut(cx))),
                    )
                    .when_some(lut_name, |d, name| {
                        d.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(11.5))
                                .text_color(theme::muted())
                                .child(name),
                        )
                        .child(
                            ghost("ed-lut-off", "trash", None)
                                .tooltip(tip("Togli la LUT"))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.ed_edit(cx, |p, sel, _, _| {
                                        let id = sel.ok_or("nessun elemento")?;
                                        let it = p.item_mut(id).ok_or("elemento sparito")?;
                                        it.grade.lut = None;
                                        Ok(())
                                    })
                                })),
                        )
                    }),
            );
            if let Some(err) = &e.lut_error {
                col = col.child(
                    div()
                        .text_size(px(11.5))
                        .text_color(theme::danger())
                        .child(err.clone()),
                );
            }
        }
        if visual && tab == PropsTab::Element {
            col = col.child(
                secondary("ed-fit", "Adatta allo schermo").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.ed_edit(cx, |p, sel, _, pos| {
                            let id = sel.ok_or("nessun elemento")?;
                            let (cw, ch) = (p.width as f32, p.height as f32);
                            let it = p.item_mut(id).ok_or("elemento sparito")?;
                            let rel = it.rel(pos);
                            let (w, h) = it.source.size();
                            let s = (cw / w.max(1) as f32).min(ch / h.max(1) as f32);
                            it.set_scale_centered(rel, s);
                            it.set_value(Prop::X, rel, (cw - w as f32 * s) / 2.0);
                            it.set_value(Prop::Y, rel, (ch - h as f32 * s) / 2.0);
                            Ok(())
                        })
                    },
                )),
            );
        }
        props_scroll(col)
    }

    /// Strumenti fra anteprima e timeline: tagli a sinistra, riproduzione al
    /// centro, vista a destra.
    fn ed_tools(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let Some(e) = self.editor.as_ref() else {
            return div().into_any_element();
        };
        let p = &e.doc.project;
        let pos = e.preview.position_us();
        let playing = e.preview.is_playing();
        let main = p.tracks.iter().position(|x| x.kind == TrackKind::Video);
        let gaps = main.is_some_and(|t| !p.gaps(t).is_empty());
        // Finestra stretta: via i suggerimenti dei tasti, così la riga ci sta.
        let keys = f32::from(window.viewport_size().width) >= 1120.0;
        let time = |us: i64, color: gpui::Hsla| {
            div()
                .w(px(74.))
                .font_family(theme::MONO)
                .text_size(px(13.))
                .text_color(color)
                .child(fmt_tc(us))
        };
        let transport = div()
            .flex()
            .items_center()
            .flex_none()
            .gap(px(8.))
            .text_color(theme::muted())
            .child(time(pos, theme::bone().into()).text_right())
            .child(
                ghost("ed-prev", "prev", None)
                    .tooltip(tip("Frame prima (←)"))
                    .on_click(cx.listener(|this, _, _, cx| this.step_frame(-1, cx))),
            )
            .child(
                div()
                    .id("ed-play")
                    .size(px(38.))
                    .rounded_full()
                    .bg(theme::bone())
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .child(
                        svg()
                            .path(theme::icon(if playing { "pause" } else { "tri" }))
                            .size(px(15.))
                            .when(!playing, |s| s.ml(px(2.)))
                            .text_color(theme::graphite()),
                    )
                    .tooltip(tip("Riproduci (Spazio)"))
                    .on_click(cx.listener(|this, _, w, cx| this.on_ed_play(&EdPlay, w, cx))),
            )
            .child(
                ghost("ed-next", "next", None)
                    .tooltip(tip("Frame dopo (→)"))
                    .on_click(cx.listener(|this, _, _, cx| this.step_frame(1, cx))),
            )
            .child(time(p.duration_us(), theme::muted().into()));
        let left = div()
            .flex_1()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(
                secondary("ed-split", "Dividi")
                    .gap(px(8.))
                    .when(keys, |d| d.child(super::shell::kbd_plain("S")))
                    .on_click(cx.listener(|this, _, w, cx| this.on_ed_split(&EdSplit, w, cx))),
            )
            .child(
                secondary("ed-dup", "Duplica")
                    .gap(px(8.))
                    .when(keys, |d| d.child(super::shell::kbd_plain("Ctrl+D")))
                    .when(e.selected.is_none(), |d| d.opacity(0.4))
                    .on_click(
                        cx.listener(|this, _, w, cx| this.on_ed_duplicate(&EdDuplicate, w, cx)),
                    ),
            )
            .child(
                secondary("ed-del", "Elimina")
                    .gap(px(8.))
                    .when(keys, |d| d.child(super::shell::kbd_plain("Canc")))
                    .when(e.selected.is_none(), |d| d.opacity(0.4))
                    .on_click(cx.listener(|this, _, w, cx| this.on_ed_delete(&EdDelete, w, cx))),
            );
        let right = div()
            .flex_1()
            .flex()
            .items_center()
            .justify_end()
            .gap(px(8.))
            .child(
                secondary("ed-gaps", "Chiudi i buchi")
                    .when(!gaps, |d| d.opacity(0.4))
                    .when(gaps, |d| {
                        d.tooltip(tip("Toglie tutti gli spazi vuoti da V1"))
                            .on_click(cx.listener(|this, _, _, cx| this.ed_close_gaps(cx)))
                    }),
            )
            .child(
                secondary("ed-fitz", "Adatta")
                    .tooltip(tip("Tutta la timeline nella finestra"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(e) = this.editor.as_mut() {
                            e.fitted = false;
                            e.scroll_us = 0;
                        }
                        cx.notify();
                    })),
            )
            .child(self.res_pill(cx));
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .h(px(62.))
            .px(px(ED_PAD))
            .child(left)
            .child(transport)
            .child(right)
            .into_any_element()
    }

    /// Risoluzione dell'anteprima: pillola che si apre verso l'alto.
    fn res_pill(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(e) = self.editor.as_ref() else {
            return div().into_any_element();
        };
        let (cur, open) = (e.preview_h, e.res_menu);
        let head = div()
            .id("ed-res")
            .h(px(32.))
            .px(px(12.))
            .flex()
            .items_center()
            .gap(px(7.))
            .cursor_pointer()
            .font_weight(FontWeight::MEDIUM)
            .child(
                svg()
                    .path(theme::icon("eye"))
                    .size(px(15.))
                    .text_color(theme::muted()),
            )
            .child(format!("{cur}p"))
            .when(!open, |d| {
                d.tooltip(tip("Risoluzione dell'anteprima, l'export non cambia"))
            })
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some(e) = this.editor.as_mut() {
                    e.res_menu = !e.res_menu;
                }
                cx.notify();
            }));
        let mut pill = div()
            .id("ed-res-pill")
            .absolute()
            .bottom_0()
            .right_0()
            .w_full()
            .rounded(px(16.))
            .bg(theme::raised())
            .when(!open, |d| d.hover(|s| s.bg(theme::line_strong())))
            .flex()
            .flex_col();
        if open {
            let mut opts = div().flex().flex_col().p(px(4.));
            for h in clipping_core::config::EDITOR_PREVIEWS {
                let on = h == cur;
                opts = opts.child(
                    div()
                        .id(("ed-res-opt", h as usize))
                        .h(px(30.))
                        .px(px(10.))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .when(on, |d| d.bg(theme::bone()).text_color(theme::graphite()))
                        .when(!on, |d| {
                            d.text_color(theme::muted())
                                .hover(|s| s.bg(theme::hover_strong()).text_color(theme::bone()))
                        })
                        .child(format!("{h}p"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(e) = this.editor.as_mut() {
                                e.res_menu = false;
                            }
                            this.ed_set_preview_res(h, cx);
                        })),
                );
            }
            pill = pill
                .occlude()
                .shadow_lg()
                .child(opts)
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    if let Some(e) = this.editor.as_mut() {
                        e.res_menu = false;
                    }
                    cx.notify();
                }));
        }
        div()
            .relative()
            .flex_none()
            .w(px(94.))
            .h(px(32.))
            .child(gpui::deferred(pill.child(head)).with_priority(1))
            .into_any_element()
    }

    fn ed_timeline(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(e) = self.editor.as_ref() else {
            return div().into_any_element();
        };
        let p = &e.doc.project;
        let order = display_order(p);
        let pos = e.preview.position_us();
        let (zoom, scroll) = (e.zoom, e.scroll_us);
        let main = p.tracks.iter().position(|x| x.kind == TrackKind::Video);
        let add = div()
            .flex()
            .pl(px(HEAD_W + 8.0 - 12.0))
            .pt(px(4.))
            .child(
                ghost("ed-addv", "plus", Some("Traccia video")).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.ed_edit(cx, |p, _, _, _| {
                            p.add_track(TrackKind::Video);
                            Ok(())
                        })
                    },
                )),
            )
            .child(
                ghost("ed-adda", "plus", Some("Traccia audio")).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.ed_edit(cx, |p, _, _, _| {
                            p.add_track(TrackKind::Audio);
                            Ok(())
                        })
                    },
                )),
            );

        // Intestazioni delle tracce.
        let mut heads = div()
            .w(px(HEAD_W))
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(ROW_GAP))
            .pt(px(RULER_H + ROW_GAP));
        for &ti in &order {
            let t = &p.tracks[ti];
            let removable = Some(ti) != main;
            let (icon, off) = match t.kind {
                TrackKind::Video => ("eye", t.hidden),
                TrackKind::Audio => (if t.muted { "mute" } else { "vol" }, t.muted),
            };
            heads = heads.child(
                div()
                    .id(("track", ti as u64))
                    .group("ed-track-head")
                    .relative()
                    .h(px(ROW_H))
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .cursor_pointer()
                    .text_color(if off { theme::dim() } else { theme::muted() })
                    .child(
                        svg()
                            .path(theme::icon(icon))
                            .size(px(15.))
                            .text_color(if off { theme::dim() } else { theme::muted() }),
                    )
                    .child(div().flex_1().truncate().child(t.name.clone()))
                    .when((t.volume - 1.0).abs() > 0.005, |d| {
                        d.child(
                            div()
                                .text_size(px(10.5))
                                .font_family(theme::MONO)
                                .child(format!("{:.0}%", t.volume * 100.0)),
                        )
                    })
                    .when(removable, |d| {
                        d.child(
                            div()
                                .id(("track-del", ti as u64))
                                .mr(px(4.))
                                .px(px(5.))
                                .rounded(px(4.))
                                .text_size(px(11.))
                                .text_color(theme::dim())
                                .invisible()
                                .group_hover("ed-track-head", |s| s.visible())
                                .hover(|s| s.bg(theme::raised()).text_color(theme::bone()))
                                .py(px(4.))
                                .child(
                                    svg()
                                        .path(theme::icon("x"))
                                        .size(px(11.))
                                        .text_color(theme::muted()),
                                )
                                .tooltip(tip("Elimina la traccia (Ctrl+Z la rimette)"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.ed_edit(cx, move |p, _, _, _| p.remove_track(ti));
                                })),
                        )
                    })
                    .tooltip(tip(match t.kind {
                        TrackKind::Video => "Mostra o nascondi la traccia",
                        TrackKind::Audio => "Attiva o spegni l'audio",
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.ed_edit(cx, move |p, _, _, _| {
                            let t = p.tracks.get_mut(ti).ok_or("traccia sparita")?;
                            match t.kind {
                                TrackKind::Video => t.hidden = !t.hidden,
                                TrackKind::Audio => t.muted = !t.muted,
                            }
                            Ok(())
                        })
                    })),
            );
        }

        // Righello.
        let lanes_w = f32::from(e.lanes.get().size.width).max(1.0);
        let step = ruler_step_us(zoom);
        let mut ruler = div()
            .relative()
            .cursor(CursorStyle::ResizeLeftRight)
            .h(px(RULER_H))
            .w_full()
            .border_b_1()
            .border_color(theme::line());
        let first = scroll / step * step;
        let mut tk = first;
        while us_to_x(tk, zoom, scroll) < lanes_w {
            let x = us_to_x(tk, zoom, scroll);
            if x >= 0.0 {
                ruler = ruler.child(
                    div()
                        .absolute()
                        .left(px(x))
                        .top(px(2.))
                        .pl(px(3.))
                        .border_l_1()
                        .border_color(theme::line_strong())
                        .font_family(theme::MONO)
                        .text_size(px(10.))
                        .text_color(theme::dim())
                        .child(fmt_ruler(tk)),
                );
            }
            tk += step;
        }

        let mut lanes = div()
            .id("ed-lanes")
            .relative()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .gap(px(ROW_GAP))
            .child({
                let cell = e.lanes.clone();
                canvas(move |b, _, _| cell.set(b), |_, _, _, _| {})
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
            })
            .child(ruler);
        for &ti in &order {
            let t = &p.tracks[ti];
            let mut lane = div()
                .relative()
                .h(px(ROW_H))
                .w_full()
                .rounded(px(7.))
                .bg(theme::surf())
                // Serve un'area attiva perché la traccia si illumini nel trascinamento.
                .hover(|s| s)
                .drag_over::<MediaDrag>(|s, _, _, _| {
                    s.bg(theme::hover_strong())
                        .border_1()
                        .border_color(theme::bone())
                })
                .drag_over::<ExternalPaths>(|s, _, _, _| {
                    s.bg(theme::hover_strong())
                        .border_1()
                        .border_color(theme::bone())
                });
            for it in &t.items {
                let x0 = us_to_x(it.start_us, zoom, scroll);
                let x1 = us_to_x(it.end_us(), zoom, scroll);
                if x1 < 0.0 || x0 > lanes_w {
                    continue;
                }
                let sel = e.selected == Some(it.id) || e.also.contains(&it.id);
                let missing = it.source.file().is_some_and(|f| !f.exists());
                let wave = match &it.source {
                    Source::Audio { path, stream, .. } => e
                        .waves
                        .get(&(path.clone(), *stream))
                        .cloned()
                        .flatten()
                        .map(|peaks| wave_canvas(peaks, it.in_us, it.volume, zoom / it.speed)),
                    _ => None,
                };
                lane = lane.child(
                    div()
                        .absolute()
                        .top(px(2.))
                        .bottom(px(2.))
                        .left(px(x0))
                        .w(px((x1 - x0).max(3.0)))
                        .group("ed-item")
                        .rounded(px(6.))
                        .px(px(8.))
                        .flex()
                        .items_center()
                        .overflow_hidden()
                        .bg(item_color(
                            it,
                            it.source.file() == Some(&e.clip_path)
                                || (e.is_montage() && Some(ti) == main),
                        ))
                        .when(t.hidden || t.muted, |d| d.opacity(0.45))
                        .when(sel, |d| d.border_2().border_color(theme::bone()))
                        .when(missing, |d| {
                            d.border_2().border_dashed().border_color(theme::danger())
                        })
                        .text_size(px(11.))
                        .text_color(gpui::white())
                        .cursor(CursorStyle::OpenHand)
                        .when_some(wave, |d, w| d.child(w))
                        .child(div().flex_1().min_w_0().truncate().child(e.label(it)))
                        .when(!it.normal() && x1 - x0 >= 44.0, |d| {
                            d.child(
                                div()
                                    .flex_none()
                                    .ml(px(6.))
                                    .px(px(7.))
                                    .rounded_full()
                                    .bg(theme::bone())
                                    .text_color(theme::graphite())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .line_height(px(16.))
                                    .child(speed_label(it.speed)),
                            )
                        })
                        .when(has_audio(it), |d| {
                            // Linea del volume: si trascina su e giù.
                            let y = vol_to_y(it.volume, ROW_H - 2.0 * ITEM_PAD);
                            d.child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .right_0()
                                    .top(px(y - VOL_GRAB_PX))
                                    .h(px(2.0 * VOL_GRAB_PX))
                                    .flex()
                                    .items_center()
                                    .cursor(CursorStyle::ResizeUpDown)
                                    .child(
                                        div()
                                            .w_full()
                                            .h(px(1.5))
                                            .bg(gpui::white().opacity(0.85))
                                            .invisible()
                                            .group_hover("ed-item", |s| s.visible()),
                                    ),
                            )
                        })
                        // Bordi: si accorcia o si allunga trascinando.
                        .children([true, false].map(|left| {
                            div()
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .w(px(EDGE_PX))
                                .when(left, |d| d.left_0())
                                .when(!left, |d| d.right_0())
                                .cursor(CursorStyle::ResizeLeftRight)
                        })),
                );
            }
            // Buchi fra due elementi di una traccia video.
            if t.kind == TrackKind::Video {
                for (a, b) in p.gaps(ti).into_iter().filter(|g| g.0 > 0) {
                    let (x0, x1) = (us_to_x(a, zoom, scroll), us_to_x(b, zoom, scroll));
                    let w = x1 - x0 - 4.0;
                    if x1 < 0.0 || x0 > lanes_w || w < 8.0 {
                        continue;
                    }
                    lane = lane.child(
                        div()
                            .id(SharedString::from(format!("ed-gap-{ti}-{a}")))
                            .absolute()
                            .top(px(2.))
                            .bottom(px(2.))
                            .left(px(x0 + 2.0))
                            .w(px(w))
                            .rounded(px(6.))
                            .border_1()
                            .border_dashed()
                            .border_color(theme::line_strong())
                            .flex()
                            .items_center()
                            .justify_center()
                            .overflow_hidden()
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme::muted())
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::hover()).text_color(theme::bone()))
                            .when(w >= 74.0, |d| d.child("Chiudi buco"))
                            .when(w < 74.0, |d| d.tooltip(tip("Chiudi buco")))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.ed_try(cx, |p| p.close_gap(a, b));
                            })),
                    );
                }
            }
            // Segni delle transizioni sul taglio: clic = sceglie l'elemento B.
            for it in &t.items {
                let Some((_, tr)) = p.active_transition(it.id) else {
                    continue;
                };
                let half = tr.dur_us / 2;
                let x0 = us_to_x(it.start_us - half, zoom, scroll);
                let x1 = us_to_x(it.start_us + half, zoom, scroll);
                if x1 < 0.0 || x0 > lanes_w {
                    continue;
                }
                let w = (x1 - x0).max(TRANS_MARK_MIN_PX);
                let id = it.id;
                lane = lane.child(
                    div()
                        .id(("ed-trans", id))
                        .absolute()
                        .top(px(2.))
                        .h(px(TRANS_MARK_H))
                        .left(px((x0 + x1) / 2.0 - w / 2.0))
                        .w(px(w))
                        .rounded(px(4.))
                        .bg(gpui::black().opacity(0.45))
                        .border_1()
                        .border_color(theme::bone())
                        .cursor_pointer()
                        .tooltip(tip(tr.kind.label()))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                if let Some(e) = this.editor.as_mut() {
                                    e.selected = Some(id);
                                    e.also.clear();
                                }
                                cx.notify();
                            }),
                        ),
                );
            }
            // Keyframe dell'elemento scelto: clic = testina lì (Canc lo toglie).
            if let Some(it) = t.items.iter().find(|i| e.selected == Some(i.id)) {
                let mut times: Vec<i64> = it.visible_keys().map(|k| k.t_us).collect();
                times.sort_unstable();
                times.dedup();
                for kt in times {
                    let x = us_to_x(it.start_us + kt, zoom, scroll);
                    if x < 0.0 || x > lanes_w {
                        continue;
                    }
                    let on = e.sel_key == Some((it.id, kt));
                    let (id, at) = (it.id, it.start_us + kt);
                    lane = lane.child(
                        div()
                            .id(("ed-keymark", kt as u64))
                            .absolute()
                            .bottom(px(3.))
                            .left(px(x - KEY_MARK_PX / 2.0))
                            .size(px(KEY_MARK_PX))
                            .cursor_pointer()
                            .child(
                                gpui::svg()
                                    .path(theme::icon("key-on"))
                                    .size(px(KEY_MARK_PX))
                                    .text_color(if on { theme::bone() } else { theme::muted() }),
                            )
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    if let Some(e) = this.editor.as_mut() {
                                        e.preview.pause();
                                        e.preview.seek(at);
                                        e.sel_key = Some((id, kt));
                                    }
                                    cx.notify();
                                }),
                            ),
                    );
                }
            }
            lanes = lanes.child(lane);
        }
        // Testina.
        let hx = us_to_x(pos, zoom, scroll);
        if hx >= 0.0 && hx <= lanes_w {
            lanes = lanes.child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(px(hx))
                    .w(px(2.))
                    .ml(px(-1.))
                    .bg(theme::bone()),
            );
        }
        let lanes = lanes
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &gpui::MouseDownEvent, _, cx| {
                    let m = ev.modifiers;
                    this.ed_lanes_down(ev.position, m.control || m.shift, cx)
                }),
            )
            .on_scroll_wheel(
                cx.listener(|this, ev: &ScrollWheelEvent, _, cx| this.ed_wheel(ev, cx)),
            )
            // Media trascinati dal pannello o da Esplora risorse: dove li lasci
            // (la traccia sotto il mouse si illumina).
            .on_drop(cx.listener(|this, d: &MediaDrag, window, cx| {
                let m = window.mouse_position();
                this.ed_drop_on_lanes(std::slice::from_ref(&d.0), m, cx);
                this.stay_on_media();
            }))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                let m = window.mouse_position();
                let v = paths.paths().to_vec();
                this.ed_drop_on_lanes(&v, m, cx);
            }));

        // Con molte tracce la timeline prende al massimo metà finestra e scorre.
        div()
            .flex_none()
            .max_h(gpui::relative(0.42))
            .flex()
            .flex_col()
            .px(px(ED_PAD))
            .pb(px(12.))
            .child(
                div()
                    .id("ed-tracks")
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(div().flex().gap(px(8.)).child(heads).child(lanes))
                    .child(add),
            )
            .into_any_element()
    }
}

/// Angolo in alto a sinistra e scala (px schermo per px canvas) del canvas
/// dentro l'area dell'anteprima.
/// Copia `src` in `dir` col suo nome; se c'è già un file diverso con quel
/// nome si aggiunge " (2)", " (3)"… Un file uguale si riusa.
fn copy_into(src: &Path, dir: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let data = std::fs::read(src)?;
    let stem = src.file_stem().unwrap_or_default().to_string_lossy();
    let ext = src.extension().unwrap_or_default().to_string_lossy();
    for n in 1..1000 {
        let name = if n == 1 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem} ({n}).{ext}")
        };
        let dest = dir.join(name);
        match std::fs::read(&dest) {
            Ok(old) if old == data => return Ok(dest),
            Ok(_) => continue,
            Err(_) => {
                std::fs::write(&dest, &data)?;
                return Ok(dest);
            }
        }
    }
    Err(std::io::Error::other("troppe copie"))
}

/// Diametro della maniglia di rotazione (px).
const ROT_HANDLE: f32 = 12.0;
/// Distanza della maniglia dal bordo alto dell'elemento (px).
const ROT_GAP: f32 = 22.0;

/// Geometria della selezione nell'anteprima, in px dentro il canvas
/// mostrato (`k` = px per pixel del canvas).
struct SelGeometry {
    bx: f32,
    by: f32,
    bw: f32,
    bh: f32,
    /// Centro della maniglia di rotazione.
    hx: f32,
    hy: f32,
}

fn sel_geometry(it: &Item, k: f32, rel: i64) -> SelGeometry {
    let v = |p| it.value_at(p, rel);
    let (w, h) = it.source.size();
    let (w, h) = (w as f32 * v(Prop::Scale) * k, h as f32 * v(Prop::Scale) * k);
    let (cx, cy) = ((v(Prop::X) * k) + w / 2.0, (v(Prop::Y) * k) + h / 2.0);
    let (s, c) = v(Prop::Rotation).to_radians().sin_cos();
    // Riquadro che contiene il rettangolo ruotato.
    let (bw, bh) = (w * c.abs() + h * s.abs(), w * s.abs() + h * c.abs());
    // Maniglia: sopra il centro del lato alto, ruotata con l'elemento.
    let d = h / 2.0 + ROT_GAP;
    SelGeometry {
        bx: cx - bw / 2.0,
        by: cy - bh / 2.0,
        bw,
        bh,
        hx: cx + d * s,
        // Elemento a tutto schermo: la maniglia resterebbe fuori dal canvas
        // (che taglia), si porta dentro il bordo alto.
        hy: (cy - d * c).max(ROT_HANDLE + 4.0),
    }
}

/// Lato delle maniglie agli angoli (px).
const CORNER_HANDLE: f32 = 10.0;
const CORNERS: [(f32, f32); 4] = [(-1.0, -1.0), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)];

/// Centro della maniglia di un angolo, in px dentro il canvas mostrato grande
/// `size`. Fuori dal canvas non si vedrebbe: resta sul bordo.
fn corner_handle(it: &Item, k: f32, rel: i64, corner: (f32, f32), size: (f32, f32)) -> (f32, f32) {
    let (x, y) = it.corner_at(rel, corner);
    let r = CORNER_HANDLE / 2.0;
    (
        (x * k).min(size.0 - r).max(r),
        (y * k).min(size.1 - r).max(r),
    )
}

fn stage_box(e: &EditorView) -> Option<(f32, f32, f32)> {
    let b = e.stage.get();
    let (aw, ah) = (f32::from(b.size.width), f32::from(b.size.height));
    let p = &e.doc.project;
    if aw <= 0.0 || ah <= 0.0 || p.width == 0 || p.height == 0 {
        return None;
    }
    let k = (aw / p.width as f32).min(ah / p.height as f32);
    let (w, h) = (p.width as f32 * k, p.height as f32 * k);
    Some((
        f32::from(b.origin.x) + (aw - w) / 2.0,
        f32::from(b.origin.y) + (ah - h) / 2.0,
        k,
    ))
}

fn fmt_ruler(us: i64) -> String {
    let s = us / 1_000_000;
    format!("{}:{:02}", s / 60, s % 60)
}

/// File del pannello Media trascinato verso la timeline.
#[derive(Clone)]
struct MediaDrag(PathBuf);

/// Nome del file che segue il mouse durante il trascinamento.
struct DragGhost(String);

impl Render for DragGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(10.))
            .py(px(5.))
            .rounded(px(6.))
            .bg(theme::raised())
            .border_1()
            .border_color(theme::line_strong())
            .text_size(px(12.))
            .text_color(theme::bone())
            .child(self.0.clone())
    }
}

/// Durata di un file solo audio (prima traccia).
fn audio_meta(path: &Path) -> Option<clipping_core::index::ClipMeta> {
    use clipping_media::{AudioPick, Reader};
    let r = Reader::open_with(path, None, false, AudioPick::Only(0)).ok()?;
    (r.duration_us > 0).then(|| clipping_core::index::ClipMeta {
        duration_ms: (r.duration_us / 1000) as u64,
        audio_tracks: 1,
        ..Default::default()
    })
}

fn add_media(
    p: &mut Project,
    path: &Path,
    kind: MediaKind,
    meta: Option<&clipping_core::index::ClipMeta>,
    image_size: Option<(u32, u32)>,
    at: i64,
    prefer: Option<usize>,
) -> Result<(), &'static str> {
    match kind {
        MediaKind::Image => {
            let (w, h) = image_size.ok_or("immagine non leggibile")?;
            p.paste_image_on(path, w, h, at, prefer);
            Ok(())
        }
        MediaKind::Video => {
            let m = meta.ok_or("video non leggibile")?;
            let dur = m.duration_ms as i64 * 1000;
            let t = p.pick_track(TrackKind::Video, at, at + dur, prefer);
            let mut it = Item::new(
                Source::Video {
                    path: path.to_path_buf(),
                    src_dur_us: dur,
                    w: m.width,
                    h: m.height,
                    audio: m.audio_tracks > 0,
                },
                at,
                0,
                dur,
            );
            // Adattato al canvas; per un PiP si rimpicciolisce dalle proprietà.
            (it.scale, it.x, it.y) = fit_rect(m.width, m.height, p.width, p.height);
            p.add_item(t, it).map(|_| ())
        }
        MediaKind::Audio => {
            let m = meta.ok_or("audio non leggibile")?;
            let dur = m.duration_ms as i64 * 1000;
            let t = p.pick_track(TrackKind::Audio, at, at + dur, prefer);
            let it = Item::new(
                Source::Audio {
                    path: path.to_path_buf(),
                    stream: 0,
                    src_dur_us: dur,
                },
                at,
                0,
                dur,
            );
            p.add_item(t, it).map(|_| ())
        }
    }
}

/// Valore in sola lettura nel pannello proprietà.
fn field(label: &'static str, value: String) -> impl IntoElement {
    div()
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .text_size(px(11.5))
                .text_color(theme::muted())
                .child(label),
        )
        .child(
            div()
                .h(px(30.))
                .px(px(10.))
                .flex()
                .items_center()
                .rounded(px(7.))
                .bg(theme::surf())
                .border_1()
                .border_color(theme::line())
                .font_family(theme::MONO)
                .child(value),
        )
}

/// Tasto senza bordo con icona e testo facoltativo.
fn ghost(id: &'static str, icon: &str, label: Option<&'static str>) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(32.))
        .px(px(12.))
        .flex()
        .items_center()
        .gap(px(6.))
        .rounded_full()
        .text_color(theme::muted())
        .cursor_pointer()
        .hover(|s| s.bg(theme::hover()).text_color(theme::bone()))
        .child(
            svg()
                .path(theme::icon(icon))
                .size(px(15.))
                .text_color(theme::muted()),
        )
        .when_some(label, |d, l| d.child(l))
}

/// Tasto secondario: pillola piena.
pub(super) fn secondary(id: &'static str, label: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(32.))
        .px(px(14.))
        .flex()
        .items_center()
        .rounded_full()
        .bg(theme::raised())
        .text_color(theme::bone())
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(|s| s.bg(theme::line_strong()))
        .child(label)
}

/// Diamante accanto a un valore animabile: vuoto = nessun keyframe alla
/// testina (clic lo aggiunge), pieno = keyframe lineare, tondo = morbido
/// (clic lo toglie, tasto destro cambia l'andamento).
fn key_diamond(
    it: &Item,
    prop: Prop,
    rel: i64,
    tol: i64,
    cx: &mut Context<Root>,
) -> impl IntoElement {
    let ease = it
        .key_near(prop, rel, tol)
        .and_then(|t| it.keys.iter().find(|k| k.prop == prop && k.t_us == t))
        .map(|k| k.ease);
    let (icon, color, hint) = match ease {
        None => ("diamond", theme::dim(), "Aggiungi un keyframe alla testina"),
        Some(Ease::Linear) => (
            "key-on",
            theme::bone(),
            "Keyframe lineare: clic lo toglie, tasto destro lo rende morbido",
        ),
        Some(Ease::Smooth) => (
            "key-smooth",
            theme::bone(),
            "Keyframe morbido: clic lo toglie, tasto destro lo rende lineare",
        ),
    };
    div()
        .id(("ed-key", prop as u64))
        .cursor_pointer()
        .tooltip(tip(hint))
        .child(
            gpui::svg()
                .path(theme::icon(icon))
                .size(px(11.))
                .text_color(color),
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.ed_edit(cx, move |p, sel, _, pos| {
                    let id = sel.ok_or("nessun elemento")?;
                    let it = p.item_mut(id).ok_or("elemento sparito")?;
                    let rel = it.rel(pos);
                    it.toggle_key(prop, rel, tol);
                    Ok(())
                });
            }),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.ed_edit(cx, move |p, sel, _, pos| {
                    let id = sel.ok_or("nessun elemento")?;
                    let it = p.item_mut(id).ok_or("elemento sparito")?;
                    let t = it
                        .key_near(prop, it.rel(pos), tol)
                        .ok_or("nessun keyframe alla testina")?;
                    if let Some(k) = it.key_mut(prop, t) {
                        k.ease = match k.ease {
                            Ease::Linear => Ease::Smooth,
                            Ease::Smooth => Ease::Linear,
                        };
                    }
                    Ok(())
                });
            }),
        )
}

/// Valori dell'elemento scelto: scorre in verticale quando i valori non
/// ci stanno (non va mai sopra la timeline).
fn props_scroll(content: impl IntoElement) -> AnyElement {
    div()
        .id("ed-props")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .child(content)
        .into_any_element()
}
