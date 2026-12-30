//! Pagina Player: riproduzione interna della clip e taglio rapido (senza
//! ricodifica, salvato come nuova clip).

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clipping_core::config::{Config, Container};
use clipping_core::library::display_title;
use clipping_core::playback::{Marks, fmt_tc, seek_by, trim_args, unique_name};
use gpui::{
    AnyElement, App, Bounds, Context, FocusHandle, FontWeight, InteractiveElement, IntoElement,
    KeyBinding, MouseButton, ObjectFit, ParentElement, Pixels, RenderImage,
    StatefulInteractiveElement, Styled, StyledImage, Window, actions, canvas, div, img,
    prelude::FluentBuilder, px, relative, svg,
};

use super::shell::{Page, Root, tip};
use super::widgets::fraction_at;
use super::{Ui, theme};
use crate::library::Job;
use crate::player::Playback;

actions!(
    player,
    [PlayPause, SeekBack, SeekFwd, MarkIn, MarkOut, ClosePlayer]
);

/// Passo di ←/→.
const STEP_US: i64 = 5_000_000;

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("space", PlayPause, Some("Player")),
        KeyBinding::new("left", SeekBack, Some("Player")),
        KeyBinding::new("right", SeekFwd, Some("Player")),
        KeyBinding::new("i", MarkIn, Some("Player")),
        KeyBinding::new("o", MarkOut, Some("Player")),
        KeyBinding::new("escape", ClosePlayer, Some("Player")),
    ]);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Drag {
    Seek,
    Volume,
}

pub struct PlayerView {
    pub id: i64,
    path: PathBuf,
    pb: Playback,
    frame: Option<Arc<RenderImage>>,
    marks: Marks,
    trim: bool,
    volume: f32,
    muted: bool,
    focus: FocusHandle,
    track: Rc<Cell<Bounds<Pixels>>>,
    vol_track: Rc<Cell<Bounds<Pixels>>>,
    drag: Option<Drag>,
    /// Taglio in corso: si annulla alzando il flag.
    saving: Option<Arc<AtomicBool>>,
}

impl Root {
    /// Apre la clip nel player; con `trim` mostra subito il taglio rapido.
    pub(super) fn open_player(
        &mut self,
        id: i64,
        trim: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
        self.close_player(window, cx);
        let pb = match Playback::open(&clip.path) {
            Ok(p) => p,
            Err(e) => {
                self.show_error(format!("Impossibile aprire la clip: {e}"), cx);
                return;
            }
        };
        let dur = pb.duration_us();
        let focus = cx.focus_handle();
        focus.focus(window);
        let mut pb = pb;
        pb.seek(0);
        let volume = Config::load(&crate::app::config_path()).player_volume;
        pb.set_volume(volume);
        self.player = Some(PlayerView {
            id,
            path: clip.path.clone(),
            pb,
            frame: None,
            marks: Marks::full(dur),
            trim,
            volume,
            muted: false,
            focus,
            track: Rc::default(),
            vol_track: Rc::default(),
            drag: None,
            saving: None,
        });
        self.selected = Some(id);
        self.menu = None;
        self.page = Page::Player;
        cx.notify();
        // Giro di aggiornamento: finisce quando il player si chiude.
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(8))
                    .await;
                let alive = this
                    .update_in(cx, |r, window, cx| r.player_tick(window, cx))
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }

    /// Chiude il player e libera il frame dalla GPU.
    pub(super) fn close_player(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(mut p) = self.player.take() {
            if let Some(s) = &p.saving {
                s.store(true, Ordering::Release);
            }
            if let Some(f) = p.frame.take() {
                cx.drop_image(f, Some(window));
            }
            if self.page == Page::Player {
                self.page = Page::Library;
            }
            self.focus.focus(window);
            cx.notify();
        }
    }

    fn player_tick(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.page != Page::Player {
            // Uscita dalla pagina (es. dalla sidebar): si libera tutto.
            self.close_player(window, cx);
            return false;
        }
        let Some(p) = self.player.as_mut() else {
            return false;
        };
        let (w, h) = p.pb.size();
        let mut changed = p.pb.is_playing();
        if let Some((_, bgra)) = p.pb.poll()
            && let Some(buf) = image::RgbaImage::from_raw(w, h, bgra)
        {
            let img = Arc::new(RenderImage::new(vec![image::Frame::new(buf)]));
            if let Some(old) = p.frame.replace(img) {
                cx.drop_image(old, Some(window));
            }
            changed = true;
        }
        if let Some(e) = p.pb.error() {
            self.show_error(format!("Errore di riproduzione: {e}"), cx);
            self.close_player(window, cx);
            return false;
        }
        if changed {
            cx.notify();
        }
        true
    }

    fn with_player(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut PlayerView)) {
        if let Some(p) = self.player.as_mut() {
            f(p);
            cx.notify();
        }
    }

    pub(super) fn on_play_pause(&mut self, _: &PlayPause, _: &mut Window, cx: &mut Context<Self>) {
        self.with_player(cx, |p| p.pb.toggle());
    }

    pub(super) fn on_seek_back(&mut self, _: &SeekBack, _: &mut Window, cx: &mut Context<Self>) {
        self.with_player(cx, |p| {
            let to = seek_by(p.pb.position_us(), -STEP_US, p.pb.duration_us());
            p.pb.seek(to);
        });
    }

    pub(super) fn on_seek_fwd(&mut self, _: &SeekFwd, _: &mut Window, cx: &mut Context<Self>) {
        self.with_player(cx, |p| {
            let to = seek_by(p.pb.position_us(), STEP_US, p.pb.duration_us());
            p.pb.seek(to);
        });
    }

    pub(super) fn on_mark_in(&mut self, _: &MarkIn, _: &mut Window, cx: &mut Context<Self>) {
        self.with_player(cx, |p| {
            p.trim = true;
            let d = p.pb.duration_us();
            p.marks.set_start(p.pb.position_us(), d);
        });
    }

    pub(super) fn on_mark_out(&mut self, _: &MarkOut, _: &mut Window, cx: &mut Context<Self>) {
        self.with_player(cx, |p| {
            p.trim = true;
            let d = p.pb.duration_us();
            p.marks.set_end(p.pb.position_us(), d);
        });
    }

    pub(super) fn on_close_player(
        &mut self,
        _: &ClosePlayer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_player(window, cx);
    }

    /// Mouse mosso sulla finestra: trascinamento di barra o volume.
    pub(super) fn player_mouse_move(&mut self, x: Pixels, pressed: bool, cx: &mut Context<Self>) {
        let Some(p) = self.player.as_mut() else {
            return;
        };
        match (p.drag, pressed) {
            (Some(Drag::Seek), true) => {
                let f = fraction_at(p.track.get(), x);
                p.pb.seek((f as f64 * p.pb.duration_us() as f64) as i64);
                cx.notify();
            }
            (Some(Drag::Volume), true) => {
                p.volume = fraction_at(p.vol_track.get(), x);
                p.muted = false;
                p.pb.set_volume(p.volume);
                cx.notify();
            }
            (Some(_), false) => self.player_mouse_up(),
            _ => {}
        }
    }

    pub(super) fn player_mouse_up(&mut self) {
        if let Some(p) = self.player.as_mut()
            && matches!(p.drag.take(), Some(Drag::Volume))
        {
            // Lo stesso volume alla prossima clip.
            let path = crate::app::config_path();
            let mut cfg = Config::load(&path);
            cfg.player_volume = p.volume;
            if let Err(e) = cfg.save(&path) {
                crate::log_msg(&format!("config: salvataggio: {e}"));
            }
        }
    }

    pub(super) fn save_trim(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.player.as_mut() else {
            return;
        };
        if p.saving.is_some() {
            return;
        }
        let dur = p.pb.duration_us();
        if p.marks.is_full(dur) {
            self.show_error(
                "Scegli inizio e fine del taglio con I e O (o con i tasti sotto la barra).".into(),
                cx,
            );
            return;
        }
        let src = p.path.clone();
        let dir = src.parent().map(|d| d.to_path_buf()).unwrap_or_default();
        let stem = src
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "clip".into());
        // Dall'MKV si passa all'MP4: senza edit list il taglio partirebbe dal
        // keyframe prima del punto scelto.
        let from = Container::of(&src).unwrap_or_default();
        let to = match from {
            Container::Mkv => Container::Mp4,
            c => c,
        };
        let dst = unique_name(&dir, &stem, "taglio", to);
        let hvc1 = from == Container::Mkv && crate::ffmpeg::is_hevc(&src);
        let args = trim_args(&src, &dst, p.marks.start_us, p.marks.end_us, hvc1);
        let cancel = Arc::new(AtomicBool::new(false));
        p.saving = Some(cancel.clone());
        cx.notify();
        let task = cx.background_executor().spawn({
            let dst = dst.clone();
            async move {
                let r = crate::ffmpeg::run(&args, |_| {}, &cancel);
                if r.is_err() {
                    // Mai un file a metà in libreria.
                    let _ = std::fs::remove_file(&dst);
                }
                r
            }
        });
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |r, cx| {
                if let Some(p) = r.player.as_mut() {
                    p.saving = None;
                }
                match res {
                    Ok(()) => {
                        cx.global::<Ui>().library.send(Job::Add(dst.clone()));
                        let name = dst
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        r.show_info(format!("Taglio salvato: {name}"), cx);
                    }
                    Err(e) if e == "annullato" => {}
                    Err(e) => r.show_error_action(
                        "Taglio non riuscito",
                        e.to_string(),
                        super::notice::Action::RetryTrim,
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_player(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(p) = self.player.as_ref() else {
            return div().into_any_element();
        };
        let clip = cx
            .global::<Ui>()
            .library
            .snapshot()
            .iter()
            .find(|c| c.id == p.id)
            .cloned();
        let title = clip.as_ref().map(display_title).unwrap_or_default();
        let sub = clip.as_ref().map(|c| c.game.clone()).unwrap_or_default();
        let star_id = p.id;
        let star_label = if clip.as_ref().is_some_and(|c| c.favorite) {
            "Preferita"
        } else {
            "Aggiungi alle preferite"
        };
        let dur = p.pb.duration_us();
        let pos = p.pb.position_us();
        let playing = p.pb.is_playing();
        let frac = |us: i64| {
            if dur > 0 {
                (us as f32 / dur as f32).clamp(0.0, 1.0)
            } else {
                0.0
            }
        };

        let video = div()
            .flex_1()
            .min_h_0()
            .rounded(px(12.))
            .bg(gpui::rgb(0x0d0e11))
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
            .when_some(p.frame.clone(), |d, f| {
                d.child(img(f).size_full().object_fit(ObjectFit::Contain))
            })
            .id("player-video")
            .on_click(cx.listener(|this, _, _, cx| {
                this.with_player(cx, |p| p.pb.toggle());
            }));

        // Barra: tratto del taglio in bianco osso tenue, avanzamento pieno.
        let cell = p.track.clone();
        let (ms, me) = (frac(p.marks.start_us), frac(p.marks.end_us));
        let bar = div()
            .id("player-bar")
            .relative()
            .h(px(26.))
            .w_full()
            .cursor_pointer()
            .child(
                canvas(move |b, _, _| cell.set(b), |_, _, _, _| {})
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full(),
            )
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right_0()
                    .top(px(11.))
                    .h(px(4.))
                    .rounded_full()
                    .bg(theme::line()),
            )
            .when(p.trim, |d| {
                d.child(
                    div()
                        .absolute()
                        .top(px(5.))
                        .h(px(16.))
                        .left(relative(ms))
                        .w(relative((me - ms).max(0.0)))
                        .rounded(px(4.))
                        .bg(gpui::rgba(0xf2ece433))
                        .border_x_2()
                        .border_color(theme::bone()),
                )
            })
            .child(
                div()
                    .absolute()
                    .left_0()
                    .top(px(11.))
                    .h(px(4.))
                    .w(relative(frac(pos)))
                    .rounded_full()
                    .bg(theme::bone()),
            )
            .child(
                div()
                    .absolute()
                    .top(px(5.))
                    .left(relative(frac(pos)))
                    .ml(px(-8.))
                    .size(px(16.))
                    .rounded_full()
                    .bg(theme::bone())
                    .border_2()
                    .border_color(theme::graphite()),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &gpui::MouseDownEvent, _, cx| {
                    if let Some(p) = this.player.as_mut() {
                        p.drag = Some(Drag::Seek);
                        let f = fraction_at(p.track.get(), ev.position.x);
                        p.pb.seek((f as f64 * p.pb.duration_us() as f64) as i64);
                        cx.notify();
                    }
                }),
            );

        let play = div()
            .id("player-play")
            .size(px(38.))
            .flex_none()
            .rounded_full()
            .bg(theme::bone())
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|s| s.opacity(0.9))
            .child(
                svg()
                    .path(theme::icon(if playing { "pause" } else { "tri" }))
                    .size(px(15.))
                    .when(!playing, |s| s.ml(px(2.)))
                    .text_color(theme::graphite()),
            )
            .tooltip(tip("Riproduci o metti in pausa (Spazio)"))
            .on_click(cx.listener(|this, _, _, cx| this.with_player(cx, |p| p.pb.toggle())));

        let vol_cell = p.vol_track.clone();
        let vol = if p.muted { 0.0 } else { p.volume };
        let volume = div()
            .flex()
            .items_center()
            .gap(px(8.))
            .child(
                div()
                    .id("player-mute")
                    .cursor_pointer()
                    .child(
                        svg()
                            .path(theme::icon(if vol == 0.0 { "mute" } else { "vol" }))
                            .size(px(18.))
                            .text_color(theme::muted()),
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.with_player(cx, |p| {
                            p.muted = !p.muted;
                            p.pb.set_volume(if p.muted { 0.0 } else { p.volume });
                        })
                    })),
            )
            .child(
                div()
                    .id("player-vol")
                    .relative()
                    .w(px(90.))
                    .h(px(20.))
                    .cursor_pointer()
                    .child(
                        canvas(move |b, _, _| vol_cell.set(b), |_, _, _, _| {})
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full(),
                    )
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .right_0()
                            .top(px(8.))
                            .h(px(4.))
                            .rounded_full()
                            .bg(theme::line()),
                    )
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .top(px(8.))
                            .h(px(4.))
                            .w(relative(vol))
                            .rounded_full()
                            .bg(theme::muted()),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, ev: &gpui::MouseDownEvent, _, cx| {
                            if let Some(p) = this.player.as_mut() {
                                p.drag = Some(Drag::Volume);
                                p.volume = fraction_at(p.vol_track.get(), ev.position.x);
                                p.muted = false;
                                p.pb.set_volume(p.volume);
                                cx.notify();
                            }
                        }),
                    ),
            );

        let time = div()
            .font_family(theme::MONO)
            .text_size(px(12.))
            .text_color(theme::dim())
            .flex()
            .child(div().text_color(theme::bone()).child(fmt_tc(pos)))
            .child(format!(" / {}", fmt_tc(dur)));

        let trim_box: AnyElement = if p.trim {
            let saving = p.saving.is_some();
            let len = p.marks.end_us - p.marks.start_us;
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .font_family(theme::MONO)
                        .text_size(px(12.))
                        .text_color(theme::muted())
                        .mr(px(6.))
                        .child(format!(
                            "{} → {}  ({})",
                            fmt_tc(p.marks.start_us),
                            fmt_tc(p.marks.end_us),
                            fmt_tc(len)
                        )),
                )
                .child(
                    small_button("trim-in", "Inizio qui", "I")
                        .on_click(cx.listener(|this, _, w, cx| this.on_mark_in(&MarkIn, w, cx))),
                )
                .child(
                    small_button("trim-out", "Fine qui", "O")
                        .on_click(cx.listener(|this, _, w, cx| this.on_mark_out(&MarkOut, w, cx))),
                )
                .child(if saving {
                    small_button("trim-cancel", "Annulla salvataggio", "")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(s) = this.player.as_ref().and_then(|p| p.saving.as_ref()) {
                                s.store(true, Ordering::Release);
                            }
                            cx.notify();
                        }))
                        .into_any_element()
                } else {
                    primary_button("trim-save", "scissor", "Salva taglio")
                        .tooltip(tip(
                            "Salva il tratto scelto come nuova clip, senza ricodificare",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.save_trim(cx)))
                        .into_any_element()
                })
                .into_any_element()
        } else {
            small_button("trim-open", "Taglio rapido", "")
                .on_click(cx.listener(|this, _, _, cx| this.with_player(cx, |p| p.trim = true)))
                .into_any_element()
        };

        let back = div()
            .id("player-back")
            .h(px(32.))
            .px(px(10.))
            .flex()
            .items_center()
            .gap(px(6.))
            .rounded_full()
            .text_color(theme::muted())
            .cursor_pointer()
            .hover(|s| s.bg(theme::hover()).text_color(theme::bone()))
            .child(
                svg()
                    .path(theme::icon("back"))
                    .size(px(15.))
                    .text_color(theme::muted()),
            )
            .child("Libreria")
            .tooltip(tip("Torna alla libreria (Esc)"))
            .on_click(cx.listener(|this, _, w, cx| this.close_player(w, cx)));

        div()
            .key_context("Player")
            .track_focus(&p.focus)
            .on_action(cx.listener(Self::on_play_pause))
            .on_action(cx.listener(Self::on_seek_back))
            .on_action(cx.listener(Self::on_seek_fwd))
            .on_action(cx.listener(Self::on_mark_in))
            .on_action(cx.listener(Self::on_mark_out))
            .on_action(cx.listener(Self::on_close_player))
            .flex_1()
            .min_h_0()
            .px(px(super::shell::PAD))
            .pt(px(10.))
            .pb(px(16.))
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.))
                    .child(back)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .line_height(px(18.))
                            .child(
                                div()
                                    .font_family(theme::DISPLAY)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(15.))
                                    .truncate()
                                    .child(title),
                            )
                            .child(div().text_size(px(12.)).text_color(theme::dim()).child(sub)),
                    )
                    .child(div().flex_1())
                    .child(small_button("player-star", star_label, "P").on_click(
                        cx.listener(move |this, _, _, cx| this.toggle_favorite(vec![star_id], cx)),
                    )),
            )
            .child(video)
            .child(bar)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(16.))
                    .child(play)
                    .child(time)
                    .child(volume)
                    .child(div().flex_1())
                    .child(trim_box),
            )
            .into_any_element()
    }
}

/// Tasto secondario piccolo con eventuale scorciatoia.
fn small_button(
    id: &'static str,
    label: &'static str,
    key: &'static str,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(32.))
        .px(px(12.))
        .flex()
        .items_center()
        .gap(px(8.))
        .rounded_full()
        .border_1()
        .border_color(theme::line_strong())
        .text_color(theme::bone())
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(|s| s.bg(theme::hover_strong()))
        .child(label)
        .when(!key.is_empty(), |d| d.child(super::shell::kbd_plain(key)))
}

/// Tasto principale in bianco osso (l'arancio resta solo per il salvataggio F8).
pub(super) fn primary_button(
    id: &'static str,
    icon: &str,
    label: &'static str,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(34.))
        .px(px(16.))
        .flex()
        .items_center()
        .gap(px(8.))
        .rounded_full()
        .bg(theme::bone())
        .text_color(theme::graphite())
        .font_weight(FontWeight::SEMIBOLD)
        .cursor_pointer()
        .hover(|s| s.opacity(0.9))
        .child(
            svg()
                .path(theme::icon(icon))
                .size(px(15.))
                .text_color(theme::graphite()),
        )
        .child(label)
}
