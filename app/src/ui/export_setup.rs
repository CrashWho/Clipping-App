//! Finestra che precede l'export: titolo, qualità, risoluzione, fps, codec,
//! formato e peso stimato. Ricorda le ultime scelte. Invio esporta, Esc annulla, frecce per
//! scegliere.

use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;

use clipping_core::config::{Codec, Config, Container, EncoderDevice};
use clipping_core::export::{ExportPrefs, MBPS, Plan, Quality, Video, cost, height_label};
use clipping_core::library::{Clip, display_title, fmt_duration, fmt_size};
use clipping_core::project::{Project, Source};
use gpui::{
    AnyElement, App, AppContext, Bounds, Context, Entity, FocusHandle, Focusable, FontWeight,
    InteractiveElement, IntoElement, KeyBinding, MouseMoveEvent, ParentElement, Pixels,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Window, actions, deferred, div,
    prelude::FluentBuilder, px, relative,
};

use super::fireshare_form::field;
use super::input::{InputEvent, TextInput};
use super::shell::{Page, Root, tip};
use super::widgets::{fraction_at, slider_on};
use super::{Ui, theme};
use crate::editor::codecs;
use crate::editor::export::Output;
use crate::ui_logic::upload_title;

actions!(
    export_setup,
    [
        ExportGo,
        ExportCancel,
        ExportUp,
        ExportDown,
        ExportLeft,
        ExportRight
    ]
);

const KEYS: &str = "ExportSetup && !TextInput";
/// Anche mentre si scrive: portano dal titolo alle righe e viceversa.
const ROW_KEYS: &str = "ExportSetup";

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("enter", ExportGo, Some(KEYS)),
        KeyBinding::new("escape", ExportCancel, Some(KEYS)),
        KeyBinding::new("up", ExportUp, Some(ROW_KEYS)),
        KeyBinding::new("shift-tab", ExportUp, Some(ROW_KEYS)),
        KeyBinding::new("down", ExportDown, Some(ROW_KEYS)),
        KeyBinding::new("tab", ExportDown, Some(ROW_KEYS)),
        KeyBinding::new("left", ExportLeft, Some(KEYS)),
        KeyBinding::new("right", ExportRight, Some(KEYS)),
    ]);
}

/// Righe raggiungibili con le frecce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    Quality,
    Mbps,
    Height,
    Fps,
    Codec,
    Format,
}

pub struct ExportSetup {
    upload: bool,
    prefs: ExportPrefs,
    video: Video,
    /// Codec della registrazione: quello di partenza dell'export.
    recording: Codec,
    /// Formato della registrazione, come sopra.
    recorded_as: Container,
    /// "0:38".
    length: String,
    /// Titolo mostrato all'apertura: resta quello se il campo è vuoto.
    was: String,
    title: Entity<TextInput>,
    _title_sub: Subscription,
    /// Il titolo prende il focus appena è disegnato.
    focus_title: bool,
    free: Option<u64>,
    /// Riga scelta con la tastiera; `None` finché si usa il mouse.
    row: Option<Row>,
    focus: FocusHandle,
    /// Prende il focus appena è disegnata (si apre anche senza `Window`).
    take_focus: bool,
    track: Rc<Cell<Bounds<Pixels>>>,
    drag: bool,
    /// Il clic in corso è partito dentro il riquadro: lasciato fuori (slider,
    /// testo selezionato) non chiude.
    inside: bool,
    /// Confermato prima di sapere quali codec vanno: parte appena si sa.
    waiting: bool,
    typing: Option<(Entity<TextInput>, Subscription)>,
}

/// Codec con cui si registra: la CPU fa solo H.264.
fn recording(cfg: &Config) -> Codec {
    match cfg.encoder_device {
        EncoderDevice::Cpu => Codec::H264,
        EncoderDevice::Gpu => cfg.codec,
    }
}

/// Video di partenza: misure del progetto e la clip con più Mbps.
fn source_video(p: &Project, clips: &[Clip], cfg: &Config, montage: bool) -> Video {
    let of = |path: &Path, dur_us: i64| -> Option<(u32, Codec)> {
        if let Some(c) = clips.iter().find(|c| c.path == path) {
            let codec = match c.codec.as_str() {
                "h264" => Codec::H264,
                "av1" => Codec::Av1,
                _ => Codec::Hevc,
            };
            return Some((c.bitrate_kbps, codec));
        }
        // Video trascinato da fuori: il codec non si sa, di solito è H.264.
        let bits = std::fs::metadata(path).ok()?.len() * 8;
        let ms = u64::try_from(dur_us / 1000).ok().filter(|ms| *ms > 0)?;
        Some((u32::try_from(bits / ms).ok()?, Codec::H264))
    };
    let (kbps, codec) = p
        .tracks
        .iter()
        .flat_map(|t| &t.items)
        .filter_map(|i| match &i.source {
            Source::Video {
                path, src_dur_us, ..
            } => of(path, *src_dur_us),
            _ => None,
        })
        .filter(|(kbps, _)| *kbps > 0)
        // A parità di Mbps HEVC vale più di H.264.
        .max_by(|a, b| {
            let worth = |(kbps, codec): &(u32, Codec)| f64::from(*kbps) / cost(*codec);
            worth(a).total_cmp(&worth(b))
        })
        .unwrap_or((cfg.bitrate_mbps * 1000, recording(cfg)));
    Video {
        width: p.width,
        height: p.height,
        fps: p.fps.max(1),
        kbps,
        codec,
        dur_us: p.duration_us(),
        montage,
    }
}

/// Voce di una riga di scelte.
struct Opt<T> {
    value: T,
    label: SharedString,
    tip: Option<String>,
    off: bool,
}

impl ExportSetup {
    fn plan(&self) -> Plan {
        self.prefs
            .plan(&self.video, self.recording, &codecs::missing())
    }

    fn full(&self, plan: &Plan) -> bool {
        self.free.is_some_and(|f| plan.bytes > f)
    }

    fn rows(&self) -> Vec<Row> {
        let mut v = vec![Row::Quality];
        if self.prefs.quality == Quality::Custom {
            v.push(Row::Mbps);
        }
        v.extend([Row::Height, Row::Fps, Row::Codec, Row::Format]);
        v
    }

    fn qualities(&self, plan: &Plan) -> Vec<Opt<Quality>> {
        [
            (Quality::Light, "Leggera"),
            (Quality::Original, "Originale"),
            (Quality::High, "Alta"),
            (Quality::Custom, "Personalizzata"),
        ]
        .into_iter()
        .map(|(value, label)| {
            let off = self.prefs.redundant(value, &self.video, plan.codec);
            let tip = match value {
                Quality::Custom => "Scegli tu gli Mbps".to_string(),
                _ if off => "Uguale alla qualità sotto: siamo al massimo".to_string(),
                _ => format!(
                    "{} Mbps",
                    self.prefs.mbps_at(value, &self.video, plan.codec)
                ),
            };
            Opt {
                value,
                label: label.into(),
                tip: Some(tip),
                off,
            }
        })
        .collect()
    }

    fn heights(&self) -> Vec<Opt<u32>> {
        let label = |h: u32| match h {
            0 => "Originale".into(),
            h => height_label(h).into(),
        };
        self.video
            .heights()
            .into_iter()
            .map(|h| {
                let (w, real) = self.video.size_at(h);
                Opt {
                    value: h,
                    label: label(h),
                    tip: Some(format!("{w}×{real}")),
                    off: false,
                }
            })
            .collect()
    }

    fn rates(&self) -> Vec<Opt<u32>> {
        self.video
            .rates()
            .into_iter()
            .map(|f| Opt {
                value: f,
                label: match f {
                    0 => "Originale".into(),
                    f => f.to_string().into(),
                },
                tip: None,
                off: false,
            })
            .collect()
    }

    fn codecs(&self) -> Vec<Opt<Codec>> {
        [Codec::Hevc, Codec::H264, Codec::Av1]
            .into_iter()
            .map(|c| {
                let off = codecs::missing().contains(&c);
                Opt {
                    value: c,
                    label: c.label().into(),
                    tip: off.then(|| "La tua scheda video non lo supporta".to_string()),
                    off,
                }
            })
            .collect()
    }

    fn format(&self, plan: &Plan) -> Container {
        let want = self.prefs.container.unwrap_or(self.recorded_as);
        want.for_codec(plan.codec)
    }

    fn formats(&self, plan: &Plan) -> Vec<Opt<Container>> {
        Container::ALL
            .into_iter()
            .map(|c| {
                let off = !c.holds(plan.codec);
                Opt {
                    value: c,
                    label: c.label().into(),
                    tip: off.then(|| format!("{} non può contenere AV1", c.label())),
                    off,
                }
            })
            .collect()
    }

    fn format_hint(&self, plan: &Plan) -> String {
        match self.format(plan) {
            Container::Mp4 => "Va bene quasi ovunque",
            Container::Mkv if self.upload => "Su Fireshare va una copia in MP4",
            Container::Mkv => "Browser e telefoni spesso non lo aprono",
            Container::Mov => "Per Mac e programmi di montaggio",
        }
        .into()
    }

    fn set_quality(&mut self, q: Quality) {
        if q == Quality::Custom && self.prefs.quality != Quality::Custom {
            // Si parte dagli Mbps che si stavano usando.
            self.prefs.mbps = self.plan().mbps.clamp(MBPS.0, MBPS.1);
        }
        self.prefs.quality = q;
    }

    fn drag_to(&mut self, x: Pixels) {
        let f = fraction_at(self.track.get(), x);
        self.prefs.mbps = MBPS.0 + (f * (MBPS.1 - MBPS.0) as f32).round() as u32;
    }

    /// Freccia destra (`1`) o sinistra (`-1`) sulla riga scelta.
    fn step(&mut self, dir: isize) {
        self.typing = None;
        let plan = self.plan();
        match self.row {
            Some(Row::Quality) => {
                if let Some(q) = next(&self.qualities(&plan), plan.quality, dir) {
                    self.set_quality(q);
                }
            }
            Some(Row::Mbps) => {
                self.prefs.mbps = self
                    .prefs
                    .mbps
                    .saturating_add_signed(dir as i32)
                    .clamp(MBPS.0, MBPS.1);
            }
            Some(Row::Height) => {
                let cur = self.prefs.height_for(&self.video);
                if let Some(h) = next(&self.heights(), cur, dir) {
                    self.prefs.height = h;
                }
            }
            Some(Row::Fps) => {
                let cur = self.prefs.fps_for(&self.video);
                if let Some(f) = next(&self.rates(), cur, dir) {
                    self.prefs.fps = f;
                }
            }
            Some(Row::Codec) => {
                if let Some(c) = next(&self.codecs(), plan.codec, dir) {
                    self.prefs.codec = Some(c);
                }
            }
            Some(Row::Format) => {
                if let Some(c) = next(&self.formats(&plan), self.format(&plan), dir) {
                    self.prefs.container = Some(c);
                }
            }
            None => {}
        }
    }

    /// Qualcosa è diverso dalle scelte iniziali.
    fn changed(&self, plan: &Plan) -> bool {
        plan.quality != Quality::Original
            || self.prefs.height_for(&self.video) != 0
            || self.prefs.fps_for(&self.video) != 0
            || self.prefs.codec.is_some_and(|c| c != self.recording)
            || self.prefs.container.is_some_and(|c| c != self.recorded_as)
    }
}

/// Prossima voce attiva in quella direzione, senza girare in tondo.
fn next<T: Copy + PartialEq>(opts: &[Opt<T>], cur: T, dir: isize) -> Option<T> {
    let mut i = opts.iter().position(|o| o.value == cur)?;
    loop {
        i = i.checked_add_signed(dir)?;
        let o = opts.get(i)?;
        if !o.off {
            return Some(o.value);
        }
    }
}

impl Root {
    /// Apre la finestra sul progetto dell'editor. Le scelte sono le ultime.
    pub(super) fn open_export_setup(&mut self, upload: bool, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_ref() else {
            return;
        };
        let p = &e.doc.project;
        let montage = e.is_montage();
        let cfg = Config::load(&crate::app::config_path());
        let clips = cx.global::<Ui>().library.snapshot();
        let title = p
            .title
            .clone()
            .or_else(|| {
                clips
                    .iter()
                    .find(|c| c.path == e.clip_path())
                    .map(display_title)
            })
            .unwrap_or_else(|| crate::ui_logic::file_name(e.clip_path()));
        // Export non riuscito: si riparte dal titolo già scritto.
        let text = self
            .export_title
            .take()
            .filter(|(file, _)| file == e.file())
            .map_or_else(|| title.clone(), |(_, t)| t);
        let input = cx.new(|cx| {
            let mut t = TextInput::new(title.clone(), cx);
            t.set_text(&text, cx);
            t
        });
        let sub = cx.subscribe(&input, |this, _, ev: &InputEvent, cx| match ev {
            InputEvent::Submit => this.confirm_export_setup(cx),
            InputEvent::Cancel => this.close_export_setup(cx),
            InputEvent::Changed => {}
        });
        let video = source_video(p, &clips, &cfg, montage);
        let ms = u64::try_from(video.dur_us / 1000).unwrap_or(0);
        self.export_setup = Some(ExportSetup {
            upload,
            prefs: cfg.export,
            video,
            recording: recording(&cfg),
            recorded_as: cfg.container,
            length: fmt_duration(ms),
            was: title,
            title: input,
            _title_sub: sub,
            focus_title: true,
            free: crate::disk::free_bytes(e.clip_path()),
            row: None,
            focus: cx.focus_handle(),
            take_focus: false,
            track: Rc::default(),
            drag: false,
            inside: false,
            waiting: false,
            typing: None,
        });
        if codecs::needs_probe() {
            let probe = cx.background_executor().spawn(async { codecs::probe() });
            cx.spawn(async move |this, cx| {
                probe.await;
                let _ = this.update(cx, |this, cx| {
                    if this.export_setup.as_ref().is_some_and(|s| s.waiting) {
                        this.confirm_export_setup(cx);
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        cx.notify();
    }

    pub(super) fn close_export_setup(&mut self, cx: &mut Context<Self>) {
        if self.export_setup.take().is_some() {
            self.export_refocus = true;
            cx.notify();
        }
    }

    /// Salva le scelte e parte.
    fn confirm_export_setup(&mut self, cx: &mut Context<Self>) {
        let Some(s) = self.export_setup.as_mut() else {
            return;
        };
        // Mbps e peso dipendono dal codec che si può usare davvero.
        s.waiting = !codecs::known();
        if s.waiting {
            return;
        }
        let plan = s.plan();
        if s.full(&plan) {
            return;
        }
        let (prefs, upload) = (s.prefs, s.upload);
        let to = Output::new(plan, s.format(&plan));
        let title = upload_title(s.title.read(cx).text(), &s.was);
        self.export_title = (self.editor.as_ref()).map(|e| (e.file().to_path_buf(), title.clone()));
        let path = crate::app::config_path();
        let mut cfg = Config::load(&path);
        if cfg.export != prefs {
            cfg.export = prefs;
            if let Err(err) = cfg.save(&path) {
                crate::log_msg(&format!("config: salvataggio: {err}"));
            }
        }
        self.close_export_setup(cx);
        self.run_export(to, title, upload, cx);
    }

    fn edit_setup(&mut self, f: impl FnOnce(&mut ExportSetup), cx: &mut Context<Self>) {
        if let Some(s) = self.export_setup.as_mut() {
            f(s);
            cx.notify();
        }
    }

    /// Trascinamento dello slider: segue il mouse anche fuori dal riquadro.
    fn drag_export_mbps(&mut self, x: Pixels, pressed: bool, cx: &mut Context<Self>) {
        if self.export_setup.as_ref().is_some_and(|s| s.drag) {
            self.edit_setup(
                |s| {
                    s.drag = pressed;
                    if pressed {
                        s.drag_to(x);
                    }
                },
                cx,
            );
        }
    }

    fn move_row(&mut self, dir: isize, cx: &mut Context<Self>) {
        self.edit_setup(
            |s| {
                let rows = s.rows();
                let at = s.row.and_then(|r| rows.iter().position(|x| *x == r));
                s.typing = None;
                // Sopra la prima riga c'è il titolo.
                s.focus_title = dir < 0 && at.unwrap_or(0) == 0;
                s.take_focus = !s.focus_title;
                if s.focus_title {
                    s.row = None;
                    return;
                }
                s.row = Some(match at {
                    None => rows[0],
                    Some(i) => {
                        rows[i
                            .saturating_add_signed(dir)
                            .min(rows.len().saturating_sub(1))]
                    }
                });
            },
            cx,
        );
    }

    /// Clic sul numero: si scrivono gli Mbps.
    fn type_export_mbps(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.export_setup.as_ref() else {
            return;
        };
        let text = s.prefs.mbps.to_string();
        let input = cx.new(|cx| {
            let mut t = TextInput::new("", cx);
            t.set_text(&text, cx);
            t
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            |this, input, ev: &InputEvent, window, cx| {
                let typed = input.read(cx).text().trim().parse::<u32>().ok();
                let Some(s) = this.export_setup.as_mut() else {
                    return;
                };
                match ev {
                    // Il peso segue mentre si scrive.
                    InputEvent::Changed => {
                        if let Some(v) = typed {
                            s.prefs.mbps = v.clamp(MBPS.0, MBPS.1);
                        }
                    }
                    InputEvent::Submit | InputEvent::Cancel => {
                        s.typing = None;
                        window.focus(&s.focus);
                    }
                }
                cx.notify();
            },
        );
        window.focus(&input.read(cx).focus_handle(cx));
        self.edit_setup(|s| s.typing = Some((input, sub)), cx);
    }

    pub(super) fn render_export_setup(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.page != Page::Editor {
            self.export_setup = None;
        }
        if std::mem::take(&mut self.export_refocus)
            && let Some(e) = self.editor.as_ref()
        {
            window.focus(&e.focus);
        }
        let s = self.export_setup.as_mut()?;
        if std::mem::take(&mut s.take_focus) {
            window.focus(&s.focus);
        }
        if std::mem::take(&mut s.focus_title) {
            window.focus(&s.title.read(cx).focus_handle(cx));
        }
        let s = self.export_setup.as_ref()?;
        let plan = s.plan();
        let v = s.video;
        let full = s.full(&plan);
        let ring = |r: Row| s.row == Some(r);
        let title = match (s.upload, v.montage) {
            (true, _) => "Esporta e carica su Fireshare",
            (_, true) => "Esporta il montaggio",
            _ => "Esporta la clip",
        };
        let after = if s.upload {
            "Si salva nella libreria, poi si carica."
        } else {
            "Si salva nella libreria."
        };
        let missing = codecs::missing();
        let codec_hint = if missing.is_empty() {
            match plan.codec {
                Codec::Hevc => "Buona qualità, file piccolo".to_string(),
                Codec::H264 => "Si apre ovunque, pesa di più".to_string(),
                Codec::Av1 => "Il più leggero, solo PC recenti".to_string(),
            }
        } else {
            let names: Vec<&str> = missing.iter().map(|c| c.label()).collect();
            let verb = if names.len() == 1 { "va" } else { "vanno" };
            format!("{} non {verb} sulla tua scheda video", names.join(" e "))
        };

        let header = div()
            .flex()
            .items_start()
            .justify_between()
            .gap(px(16.))
            .child(
                div()
                    .min_w_0()
                    .child(
                        div()
                            .font_family(theme::DISPLAY)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(16.))
                            .child(title),
                    )
                    .child(
                        div()
                            .mt(px(3.))
                            .text_color(theme::muted())
                            .child(format!("Durata {}. {after}", s.length)),
                    ),
            )
            .when(s.changed(&plan), |d| {
                d.child(
                    small_button("export-reset", "Ripristina")
                        .tooltip(tip("Torna alle scelte iniziali"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.edit_setup(
                                |s| {
                                    s.prefs = ExportPrefs::default();
                                    s.typing = None;
                                    s.take_focus = true;
                                },
                                cx,
                            )
                        })),
                )
            });

        let title = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(label("Titolo"))
            .child(
                field(s.title.clone())
                    .h(px(36.))
                    .px(px(14.))
                    .overflow_hidden()
                    .font_family(theme::UI)
                    .text_size(px(13.)),
            );

        let quality = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .justify_between()
                    .gap(px(16.))
                    .child(label("Qualità"))
                    .child(hint(plan.quality_hint(&v))),
            )
            .child(pills(
                "export-q",
                s.qualities(&plan),
                plan.quality,
                true,
                ring(Row::Quality),
                |s, q| s.set_quality(q),
                cx,
            ))
            .when(plan.quality == Quality::Custom, |d| {
                d.child(mbps_row(s, ring(Row::Mbps), cx))
            });

        let rows = div()
            .flex()
            .flex_col()
            .gap(px(18.))
            .child(choice(
                "Risoluzione",
                plan.size_hint(&v),
                pills(
                    "export-h",
                    s.heights(),
                    s.prefs.height_for(&v),
                    false,
                    ring(Row::Height),
                    |s, h| s.prefs.height = h,
                    cx,
                ),
            ))
            .child(choice(
                "Fotogrammi al secondo",
                plan.fps_hint(&v),
                pills(
                    "export-fps",
                    s.rates(),
                    s.prefs.fps_for(&v),
                    false,
                    ring(Row::Fps),
                    |s, f| s.prefs.fps = f,
                    cx,
                ),
            ))
            .child(choice(
                "Codec",
                codec_hint,
                pills(
                    "export-codec",
                    s.codecs(),
                    plan.codec,
                    false,
                    ring(Row::Codec),
                    |s, c| s.prefs.codec = Some(c),
                    cx,
                ),
            ))
            .child(choice(
                "Formato",
                s.format_hint(&plan),
                pills(
                    "export-format",
                    s.formats(&plan),
                    s.format(&plan),
                    false,
                    ring(Row::Format),
                    |s, c| s.prefs.container = Some(c),
                    cx,
                ),
            ));

        let warning = (s.upload && plan.codec != Codec::H264).then(|| {
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.))
                .py(px(7.))
                .pl(px(14.))
                .pr(px(7.))
                .rounded(px(10.))
                .border_1()
                .border_color(theme::line_menu())
                .child(div().flex_1().min_w_0().child(format!(
                    "Alcuni browser non aprono {}. H.264 si vede ovunque.",
                    plan.codec.label()
                )))
                .child(
                    small_button("export-h264", "Usa H.264").on_click(cx.listener(
                        |this, _, _, cx| this.edit_setup(|s| s.prefs.codec = Some(Codec::H264), cx),
                    )),
                )
        });

        let footer = div()
            .pt(px(16.))
            .border_t_1()
            .border_color(theme::line_menu())
            .flex()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .flex_1()
                    .whitespace_nowrap()
                    .child(hint("Peso stimato".into()))
                    .child(
                        div()
                            .font_family(theme::DISPLAY)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(24.))
                            .line_height(px(30.))
                            .child(format!("circa {}", plan.size())),
                    )
                    .when(full, |d| {
                        d.child(div().text_size(px(12.)).text_color(theme::danger()).child(
                            format!("Sul disco restano {}", fmt_size(s.free.unwrap_or(0))),
                        ))
                    }),
            )
            .child(
                action("export-no", "Annulla", "Esc", false)
                    .on_click(cx.listener(|this, _, _, cx| this.close_export_setup(cx))),
            )
            .child(
                action(
                    "export-yes",
                    if s.upload {
                        "Esporta e carica"
                    } else {
                        "Esporta"
                    },
                    "Invio",
                    true,
                )
                .when(full, |d| d.opacity(0.45).cursor_default())
                .on_click(cx.listener(|this, _, _, cx| this.confirm_export_setup(cx))),
            );

        // Bordo alto fermo: aprendo Personalizzata cresce solo in basso.
        let height = f32::from(window.viewport_size().height);
        let top = ((height - 596.) / 2.).max(16.);
        Some(
            deferred(
                super::widgets::scrim("export-setup-scrim")
                    .items_start()
                    .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                        this.drag_export_mbps(ev.position.x, ev.dragging(), cx)
                    }))
                    .capture_any_mouse_down(cx.listener(|this, _, _, _| {
                        if let Some(s) = this.export_setup.as_mut() {
                            s.inside = false;
                        }
                    }))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.export_setup.as_ref().is_some_and(|s| !s.inside) {
                            this.close_export_setup(cx);
                        }
                    }))
                    .child(
                        super::widgets::dialog_box("export-setup", 540., 20.)
                            .key_context("ExportSetup")
                            .track_focus(&s.focus)
                            .capture_any_mouse_down(cx.listener(|this, _, _, _| {
                                if let Some(s) = this.export_setup.as_mut() {
                                    s.inside = true;
                                }
                            }))
                            .on_action(cx.listener(|this, _: &ExportGo, _, cx| {
                                this.confirm_export_setup(cx)
                            }))
                            .on_action(cx.listener(|this, _: &ExportCancel, _, cx| {
                                this.close_export_setup(cx)
                            }))
                            .on_action(
                                cx.listener(|this, _: &ExportUp, _, cx| this.move_row(-1, cx)),
                            )
                            .on_action(
                                cx.listener(|this, _: &ExportDown, _, cx| this.move_row(1, cx)),
                            )
                            .on_action(cx.listener(|this, _: &ExportLeft, _, cx| {
                                this.edit_setup(|s| s.step(-1), cx)
                            }))
                            .on_action(cx.listener(|this, _: &ExportRight, _, cx| {
                                this.edit_setup(|s| s.step(1), cx)
                            }))
                            .mt(px(top))
                            .max_h(px(height - top - 16.))
                            .overflow_y_scroll()
                            .child(header)
                            .child(title)
                            .child(quality)
                            .child(rows)
                            .children(warning)
                            .child(footer),
                    ),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }
}

fn label(text: &'static str) -> gpui::Div {
    div().font_weight(FontWeight::SEMIBOLD).child(text)
}

fn hint(text: String) -> gpui::Div {
    div()
        .text_size(px(12.))
        .text_color(theme::muted())
        .whitespace_nowrap()
        .child(text)
}

/// Riga: nome e spiegazione a sinistra, scelte a destra.
fn choice(name: &'static str, note: String, pills: AnyElement) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(16.))
        .child(div().child(label(name)).child(hint(note)))
        .child(pills)
}

/// Scelta a pillole sul fondo rialzato della finestra. `ring`: riga scelta
/// con la tastiera.
fn pills<T: Copy + PartialEq + 'static>(
    id: &'static str,
    opts: Vec<Opt<T>>,
    current: T,
    grow: bool,
    ring: bool,
    pick: impl Fn(&mut ExportSetup, T) + Copy + 'static,
    cx: &mut Context<Root>,
) -> AnyElement {
    let mut seg = div()
        .flex()
        .flex_none()
        .gap(px(2.))
        .p(px(2.))
        .rounded_full()
        .bg(theme::graphite())
        .border_1()
        .border_color(if ring {
            theme::bone()
        } else {
            theme::graphite()
        });
    for (i, o) in opts.into_iter().enumerate() {
        let on = o.value == current;
        let value = o.value;
        seg = seg.child(
            div()
                .id((id, i))
                .h(px(32.))
                .px(px(12.))
                .when(grow, |d| d.flex_1())
                .flex()
                .items_center()
                .justify_center()
                .whitespace_nowrap()
                .rounded_full()
                .font_weight(FontWeight::MEDIUM)
                .when_some(o.tip, |d, t| d.tooltip(tip(t)))
                .when(o.off, |d| d.text_color(theme::dim()).line_through())
                .when(on, |d| d.bg(theme::bone()).text_color(theme::graphite()))
                .when(!on && !o.off, |d| {
                    d.text_color(theme::muted())
                        .hover(|s| s.text_color(theme::bone()))
                })
                .when(!o.off, |d| {
                    d.cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.edit_setup(
                                |s| {
                                    s.row = None;
                                    if s.typing.take().is_some() {
                                        s.take_focus = true;
                                    }
                                    pick(s, value);
                                },
                                cx,
                            )
                        }))
                })
                .child(o.label),
        );
    }
    seg.into_any_element()
}

/// Mbps a mano: slider col segno della clip e numero da scrivere.
fn mbps_row(s: &ExportSetup, ring: bool, cx: &mut Context<Root>) -> AnyElement {
    let at = |v: u32| (v.clamp(MBPS.0, MBPS.1) - MBPS.0) as f32 / (MBPS.1 - MBPS.0) as f32;
    let clip = (s.video.kbps + 500) / 1000;
    let mark = at(clip);
    let number: AnyElement = match &s.typing {
        Some((input, _)) => div()
            .w(px(64.))
            .h(px(34.))
            .px(px(8.))
            .flex()
            .items_center()
            .rounded(px(8.))
            .bg(theme::graphite())
            .border_1()
            .border_color(theme::bone())
            .child(input.clone())
            .into_any_element(),
        None => div()
            .id("export-mbps")
            .h(px(34.))
            .px(px(6.))
            .rounded(px(8.))
            .border_1()
            .border_color(if ring {
                theme::bone()
            } else {
                gpui::transparent_black().into()
            })
            .cursor_text()
            .hover(|h| h.border_color(theme::line_menu()))
            .font_family(theme::DISPLAY)
            .font_weight(FontWeight::SEMIBOLD)
            .text_size(px(26.))
            .line_height(px(32.))
            .child(s.prefs.mbps.to_string())
            .tooltip(tip("Clic per scrivere il valore"))
            .on_click(cx.listener(|this, _, window, cx| this.type_export_mbps(window, cx)))
            .into_any_element(),
    };
    let small = || div().text_size(px(12.)).text_color(theme::muted());
    div()
        .mt(px(6.))
        .flex()
        .gap(px(18.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(slider_on(
                    "export-knob",
                    at(s.prefs.mbps),
                    s.track.clone(),
                    (theme::graphite(), theme::raised()),
                    |this, x, _, cx| {
                        this.edit_setup(
                            |s| {
                                s.typing = None;
                                s.drag = true;
                                s.drag_to(x);
                            },
                            cx,
                        )
                    },
                    cx,
                ))
                .child(
                    div()
                        .relative()
                        .h(px(18.))
                        .child(small().absolute().left_0().child(MBPS.0.to_string()))
                        .child(small().absolute().right_0().child(MBPS.1.to_string()))
                        // Il segno non copre gli estremi.
                        .when((0.12..0.88).contains(&mark), |d| {
                            d.child(
                                div()
                                    .absolute()
                                    .left(relative(mark))
                                    .ml(px(-40.))
                                    .w(px(80.))
                                    .flex()
                                    .justify_center()
                                    .child(
                                        small()
                                            .id("export-clip-mbps")
                                            .cursor_pointer()
                                            .hover(|h| h.text_color(theme::bone()))
                                            .child(format!("clip {clip}"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.edit_setup(
                                                    |s| {
                                                        if s.typing.take().is_some() {
                                                            s.take_focus = true;
                                                        }
                                                        s.prefs.mbps = clip;
                                                    },
                                                    cx,
                                                )
                                            })),
                                    ),
                            )
                        }),
                ),
        )
        .child(
            div()
                .flex_none()
                .w(px(112.))
                .flex()
                .items_center()
                .justify_end()
                .gap(px(4.))
                .child(number)
                .child(div().text_color(theme::muted()).child("Mbps")),
        )
        .into_any_element()
}

fn small_button(id: &'static str, text: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex_none()
        .h(px(30.))
        .px(px(12.))
        .flex()
        .items_center()
        .rounded_full()
        .bg(theme::graphite())
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(|s| s.bg(theme::line_strong()))
        .child(text)
}

/// Tasto in fondo, col tasto della tastiera che fa lo stesso.
fn action(
    id: &'static str,
    text: &'static str,
    key: &'static str,
    primary: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex_none()
        .h(px(38.))
        .px(px(16.))
        .flex()
        .items_center()
        .gap(px(8.))
        .whitespace_nowrap()
        .rounded_full()
        .font_weight(FontWeight::SEMIBOLD)
        .cursor_pointer()
        .when(primary, |s| {
            s.bg(theme::bone())
                .text_color(theme::graphite())
                .hover(|h| h.opacity(0.9))
        })
        .when(!primary, |s| s.hover(|h| h.bg(theme::hover_strong())))
        .child(text)
        .child(
            div()
                .font_family(theme::MONO)
                .text_size(px(11.))
                .opacity(0.7)
                .child(key),
        )
}
