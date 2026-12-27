//! Player dentro la schermata Clip: il video si carica solo quando serve
//! (play o taglio) e si libera cambiando clip. Il taglio rapido salva una
//! nuova clip senza ricodifica.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use clipping_core::config::Config;
use clipping_core::library::Clip;
use clipping_core::playback::{MIN_CUT_US, Marks, seek_by, trim_args, unique_name};
use gpui::{
    AnyElement, App, Bounds, Context, FontWeight, InteractiveElement, IntoElement, KeyBinding,
    MouseButton, ParentElement, Pixels, RenderImage, StatefulInteractiveElement, Styled, Window,
    actions, canvas, div, prelude::FluentBuilder, px, relative, svg,
};

use super::clips::List;
use super::menu::{LIB_KEYS, clip_by_id};
use super::shell::{Page, Root, tip};
use super::widgets::fraction_at;
use super::{Ui, theme};
use crate::library::Job;
use crate::player::Playback;
use crate::ui_logic::clock;

actions!(player, [PlayPause, SeekBack, SeekFwd, MarkIn, MarkOut]);

/// Passo di Maiusc+←/→.
const STEP_US: i64 = 5_000_000;
/// Larghezza delle maniglie del taglio.
const HANDLE: f32 = 12.0;

/// Valgono sulla clip in grande: fuori da lì i tasti non fanno nulla.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("space", PlayPause, Some(LIB_KEYS)),
        KeyBinding::new("shift-left", SeekBack, Some(LIB_KEYS)),
        KeyBinding::new("shift-right", SeekFwd, Some(LIB_KEYS)),
        KeyBinding::new("i", MarkIn, Some(LIB_KEYS)),
        KeyBinding::new("o", MarkOut, Some(LIB_KEYS)),
    ]);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Drag {
    Seek,
    Start,
    End,
    Volume,
}

/// Comandi sotto il video: ci sono anche a player chiuso.
pub struct Controls {
    volume: f32,
    muted: bool,
    track: Rc<Cell<Bounds<Pixels>>>,
    vol_track: Rc<Cell<Bounds<Pixels>>>,
    drag: Option<Drag>,
}

impl Controls {
    pub fn load() -> Controls {
        Controls {
            volume: Config::load(&crate::app::config_path()).player_volume,
            muted: false,
            track: Rc::default(),
            vol_track: Rc::default(),
            drag: None,
        }
    }

    fn level(&self) -> f32 {
        if self.muted { 0.0 } else { self.volume }
    }
}

pub struct PlayerView {
    pub id: i64,
    path: PathBuf,
    pb: Playback,
    pub frame: Option<Arc<RenderImage>>,
    marks: Marks,
    /// Taglio in corso: si annulla alzando il flag.
    saving: Option<Arc<AtomicBool>>,
}

impl Root {
    /// Carica la clip in grande, ferma all'inizio. `false` se non si apre.
    fn load_player(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.clips.shown.filter(|_| self.on_stage()) else {
            return false;
        };
        if self.player.as_ref().is_some_and(|p| p.id == id) {
            return true;
        }
        self.close_player(window, cx);
        let Some(clip) = clip_by_id(cx, id) else {
            return false;
        };
        let mut pb = match Playback::open(&clip.path) {
            Ok(p) => p,
            Err(e) => {
                self.show_error(format!("Impossibile aprire la clip: {e}"), cx);
                return false;
            }
        };
        pb.seek(0);
        pb.set_volume(self.controls.level());
        self.player = Some(PlayerView {
            id,
            path: clip.path.clone(),
            marks: Marks::full(pb.duration_us()),
            pb,
            frame: None,
            saving: None,
        });
        // Una clip nuova appena salvata non deve prendere il posto di questa.
        self.selected = Some(id);
        cx.notify();
        // Giro di aggiornamento: finisce quando il player si chiude.
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(8))
                    .await;
                let alive = this
                    .update_in(cx, |r, window, cx| r.player_tick(id, window, cx))
                    .unwrap_or(false);
                if !alive {
                    break;
                }
            }
        })
        .detach();
        true
    }

    /// Clip in grande e subito in riproduzione.
    pub(super) fn watch(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        // Dai progetti la clip può non essere nell'elenco filtrato.
        // Nella Home la clip parte lì dov'è.
        let home = self.page == Page::Home && self.clips.nav.contains(&id);
        if !self.clips.nav.contains(&id) || !self.on_clips() {
            self.clips.list = List::All;
            self.clips.game = None;
            self.search.update(cx, |t, cx| t.replace_text("", cx));
        }
        self.show_stage(id, window, cx);
        if home {
            self.page = Page::Home;
        }
        self.clips.shown = Some(id);
        if self.load_player(window, cx)
            && let Some(p) = self.player.as_mut()
        {
            p.pb.play();
        }
    }

    /// Chiude il player e libera il frame dalla GPU.
    pub(super) fn close_player(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(mut p) = self.player.take() {
            if let Some(f) = p.frame.take() {
                cx.drop_image(f, Some(window));
            }
            cx.notify();
        }
    }

    fn player_tick(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let shown = self.clips.shown.filter(|_| self.on_stage());
        let Some(p) = self.player.as_mut() else {
            return false;
        };
        if p.id != id {
            return false;
        }
        if shown != Some(id) {
            // Altra clip o altra pagina: si libera tutto. Un taglio già
            // avviato finisce lo stesso.
            self.close_player(window, cx);
            return false;
        }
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

    /// Sulla clip in grande, caricandola se serve.
    fn with_player(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut PlayerView),
    ) {
        let covered = self.menu.is_some()
            || self.props.is_some()
            || self.upload_dlg.is_some()
            || self.rename.is_some();
        if !covered
            && self.load_player(window, cx)
            && let Some(p) = self.player.as_mut()
        {
            f(p);
            cx.notify();
        }
    }

    pub(super) fn toggle_play(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.with_player(window, cx, |p| p.pb.toggle());
    }

    pub(super) fn on_play_pause(
        &mut self,
        _: &PlayPause,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_play(window, cx);
    }

    fn jump(&mut self, by: i64, window: &mut Window, cx: &mut Context<Self>) {
        self.with_player(window, cx, |p| {
            let to = seek_by(p.pb.position_us(), by, p.pb.duration_us());
            p.pb.seek(to);
        });
    }

    pub(super) fn on_seek_back(&mut self, _: &SeekBack, w: &mut Window, cx: &mut Context<Self>) {
        self.jump(-STEP_US, w, cx);
    }

    pub(super) fn on_seek_fwd(&mut self, _: &SeekFwd, w: &mut Window, cx: &mut Context<Self>) {
        self.jump(STEP_US, w, cx);
    }

    pub(super) fn on_mark_in(&mut self, _: &MarkIn, w: &mut Window, cx: &mut Context<Self>) {
        self.leave_home(cx);
        self.with_player(w, cx, |p| {
            let d = p.pb.duration_us();
            p.marks.set_start(p.pb.position_us(), d);
        });
    }

    pub(super) fn on_mark_out(&mut self, _: &MarkOut, w: &mut Window, cx: &mut Context<Self>) {
        self.leave_home(cx);
        self.with_player(w, cx, |p| {
            let d = p.pb.duration_us();
            p.marks.set_end(p.pb.position_us(), d);
        });
    }

    /// Maniglie al loro posto: nella Home non si vedono.
    pub(super) fn reset_marks(&mut self) {
        if let Some(p) = self.player.as_mut().filter(|p| p.saving.is_none()) {
            p.marks = Marks::full(p.pb.duration_us());
        }
    }

    /// Il taglio si fa nella pagina Clip, dove ci sono le maniglie.
    fn leave_home(&mut self, cx: &mut Context<Self>) {
        if self.page == Page::Home
            && self.target().is_some()
            && self.menu.is_none()
            && self.rename.is_none()
        {
            self.selected = self.clips.shown;
            self.clips.follow = true;
            self.go(Page::Clips, cx);
        }
    }

    /// Esc: prima toglie il taglio, poi ferma il video. `false` se non c'era
    /// niente da chiudere.
    pub(super) fn leave_player(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.on_stage() {
            return false;
        }
        match self.player.as_mut() {
            Some(p) if p.saving.is_some() && self.page != Page::Home => true,
            Some(p) if !p.marks.is_full(p.pb.duration_us()) => {
                p.marks = Marks::full(p.pb.duration_us());
                cx.notify();
                true
            }
            Some(_) => {
                self.close_player(window, cx);
                true
            }
            None => false,
        }
    }

    /// Mouse mosso sulla finestra: barra, maniglie del taglio o volume.
    pub(super) fn player_mouse_move(&mut self, x: Pixels, pressed: bool, cx: &mut Context<Self>) {
        let Some(drag) = self.controls.drag else {
            return;
        };
        if !pressed {
            return self.player_mouse_up();
        }
        self.drag_controls(drag, x, cx);
    }

    /// Clic fuori dalla ricerca: i tasti tornano alla clip.
    pub(super) fn leave_search(&self, window: &mut Window) {
        if self.rename.is_none() {
            window.focus(&self.focus);
        }
    }

    fn drag_controls(&mut self, drag: Drag, x: Pixels, cx: &mut Context<Self>) {
        cx.notify();
        if drag == Drag::Volume {
            self.controls.volume = fraction_at(self.controls.vol_track.get(), x);
            self.controls.muted = false;
            self.apply_volume();
            return;
        }
        let Some(p) = self.player.as_mut() else {
            return;
        };
        let dur = p.pb.duration_us();
        let us = (f64::from(fraction_at(self.controls.track.get(), x)) * dur as f64) as i64;
        // Il video segue la maniglia: si vede dove cade il taglio.
        let at = match drag {
            Drag::Start => {
                p.marks.start_us = us.min(p.marks.end_us - MIN_CUT_US).max(0);
                p.marks.start_us
            }
            Drag::End => {
                p.marks.end_us = us.max(p.marks.start_us + MIN_CUT_US).min(dur);
                p.marks.end_us
            }
            _ => us,
        };
        p.pb.seek(at);
    }

    fn apply_volume(&self) {
        if let Some(p) = &self.player {
            p.pb.set_volume(self.controls.level());
        }
    }

    pub(super) fn player_mouse_up(&mut self) {
        if self.controls.drag.take() == Some(Drag::Volume) {
            // Lo stesso volume alla prossima clip.
            let path = crate::app::config_path();
            let mut cfg = Config::load(&path);
            cfg.player_volume = self.controls.volume;
            if let Err(e) = cfg.save(&path) {
                crate::log_msg(&format!("config: salvataggio: {e}"));
            }
        }
    }

    pub(super) fn save_trim(&mut self, cx: &mut Context<Self>) {
        let Some(p) = self.player.as_ref() else {
            return;
        };
        if p.saving.is_some() {
            return;
        }
        let dur = p.pb.duration_us();
        if p.marks.is_full(dur) {
            self.show_error(
                "Scegli inizio e fine del taglio con le maniglie sotto il video, o con I e O."
                    .into(),
                cx,
            );
            return;
        }
        let (id, src, m) = (p.id, p.path.clone(), p.marks);
        self.trim(id, src, m.start_us, m.end_us, cx);
    }

    /// Taglia `src` senza ricomprimere, in un file nuovo accanto.
    pub(super) fn trim(
        &mut self,
        id: i64,
        src: PathBuf,
        start_us: i64,
        end_us: i64,
        cx: &mut Context<Self>,
    ) {
        let dir = src.parent().map(|d| d.to_path_buf()).unwrap_or_default();
        let stem = src
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "clip".into());
        let dst = unique_name(&dir, &stem, "taglio");
        let args = trim_args(&src, &dst, start_us, end_us);
        let cancel = Arc::new(AtomicBool::new(false));
        if let Some(p) = self.player.as_mut().filter(|p| p.id == id) {
            p.saving = Some(cancel.clone());
        }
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
                if let Some(p) = r.player.as_mut().filter(|p| p.id == id) {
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
                        super::notice::Action::RetryTrim {
                            id,
                            start_us,
                            end_us,
                        },
                        cx,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Sopra il video della Home: play, e a clip aperta tempo e barra. Mentre
    /// va si vede solo passandoci sopra col mouse.
    pub(super) fn home_controls(
        &self,
        clip: &Clip,
        group: &'static str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let p = self.player.as_ref().filter(|p| p.id == clip.id);
        let playing = p.is_some_and(|p| p.pb.is_playing());
        let dragging = self.controls.drag.is_some();
        let muted = self.controls.level() == 0.0;
        let bar = p.map(|p| {
            let (dur, pos) = (p.pb.duration_us(), p.pb.position_us());
            let frac = (pos as f64 / dur.max(1) as f64).clamp(0.0, 1.0) as f32;
            let cell = self.controls.track.clone();
            div()
                .id("home-bar")
                .flex_1()
                .min_w_0()
                .h(px(36.))
                .px(px(14.))
                .flex()
                .items_center()
                .gap(px(12.))
                .rounded_full()
                .bg(gpui::rgba(0x000000b8))
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .h(px(4.))
                        .rounded_full()
                        .bg(gpui::rgba(0xffffff55))
                        .child(
                            canvas(move |b, _, _| cell.set(b), |_, _, _, _| {})
                                .absolute()
                                .top_0()
                                .left_0()
                                .size_full(),
                        )
                        .child(
                            div()
                                .h_full()
                                .w(relative(frac))
                                .rounded_full()
                                .bg(gpui::white()),
                        ),
                )
                .child(
                    div()
                        .flex_none()
                        .font_family(theme::MONO)
                        .text_size(px(12.))
                        .text_color(gpui::white())
                        .child(format!("{} / {}", clock(pos), clock(dur))),
                )
                .child(
                    div()
                        .id("home-mute")
                        .child(
                            svg()
                                .path(theme::icon(if muted { "mute" } else { "vol" }))
                                .size(px(17.))
                                .text_color(gpui::white()),
                        )
                        .tooltip(tip(if muted {
                            "Riattiva l'audio"
                        } else {
                            "Togli l'audio"
                        }))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _, window, cx| {
                                cx.stop_propagation();
                                this.leave_search(window);
                                this.controls.muted = !this.controls.muted;
                                this.apply_volume();
                                cx.notify();
                            }),
                        ),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, ev: &gpui::MouseDownEvent, window, cx| {
                        // Non deve arrivare al video, che metterebbe in pausa.
                        cx.stop_propagation();
                        this.leave_search(window);
                        this.controls.drag = Some(Drag::Seek);
                        this.drag_controls(Drag::Seek, ev.position.x, cx);
                    }),
                )
        });
        div()
            .absolute()
            .left(px(18.))
            .right(px(18.))
            .bottom(px(18.))
            .flex()
            .items_center()
            .gap(px(12.))
            .when(playing && !dragging, |d| {
                d.opacity(0.).group_hover(group, |s| s.opacity(1.))
            })
            .child(
                // Il clic lo prende il video intero.
                div()
                    .size(px(52.))
                    .flex_none()
                    .rounded_full()
                    .bg(gpui::rgb(0xf2ece4))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        svg()
                            .path(theme::icon(if playing { "pause" } else { "tri" }))
                            .size(px(18.))
                            .when(!playing, |s| s.ml(px(2.)))
                            .text_color(gpui::rgb(0x111216)),
                    ),
            )
            .children(bar)
    }

    /// Riga sotto il video: play, tempo, barra con le maniglie del taglio e
    /// volume, o i tasti del taglio quando le maniglie sono state spostate.
    pub(super) fn render_controls(&mut self, clip: &Clip, cx: &mut Context<Self>) -> AnyElement {
        let p = self.player.as_ref().filter(|p| p.id == clip.id);
        let dur = p.map_or(clip.duration_ms as i64 * 1000, |p| p.pb.duration_us());
        let pos = p.map_or(0, |p| p.pb.position_us());
        let playing = p.is_some_and(|p| p.pb.is_playing());
        let saving = p.is_some_and(|p| p.saving.is_some());
        let marks = p.map_or(Marks::full(dur), |p| p.marks);
        // Finché si trascina la barra resta com'è: cambiando larghezza la
        // maniglia scapperebbe da sotto il mouse.
        let cutting = !marks.is_full(dur) && self.controls.drag.is_none();
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(14.))
            .h(px(40.))
            .child(play_button(playing, cx))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .gap(px(7.))
                    .font_family(theme::MONO)
                    .text_size(px(13.))
                    .text_color(theme::muted())
                    .child(div().text_color(theme::bone()).child(clock(if cutting {
                        marks.end_us - marks.start_us
                    } else {
                        pos
                    })))
                    .child(if cutting {
                        "di taglio".to_string()
                    } else {
                        format!("/ {}", clock(dur))
                    }),
            )
            .child(self.track(dur, pos, marks, cx))
            .child(if cutting || saving {
                trim_buttons(saving, cx).into_any_element()
            } else {
                self.volume(cx).into_any_element()
            })
            .into_any_element()
    }

    /// Barra alta: il tratto che resta è chiaro, con una maniglia per parte.
    fn track(&self, dur: i64, pos: i64, marks: Marks, cx: &mut Context<Self>) -> impl IntoElement {
        let frac = |us: i64| (us as f64 / dur.max(1) as f64).clamp(0.0, 1.0) as f32;
        let (ms, me) = (frac(marks.start_us), frac(marks.end_us));
        let cell = self.controls.track.clone();
        let handle = |id: &'static str, text: &'static str| {
            div()
                .id(id)
                .w(px(HANDLE))
                .h_full()
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .bg(theme::bone())
                .cursor_ew_resize()
                .child(
                    div()
                        .w(px(2.))
                        .h(px(12.))
                        .rounded_full()
                        .bg(theme::graphite()),
                )
                .tooltip(tip(text))
        };
        div()
            .id("track")
            .relative()
            .flex_1()
            .min_w_0()
            .h(px(40.))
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
                    .top(px(4.))
                    .h(px(32.))
                    .rounded(px(9.))
                    .bg(theme::surf()),
            )
            .child(
                div()
                    .absolute()
                    .top(px(4.))
                    .h(px(32.))
                    .left(relative(ms))
                    .w(relative((me - ms).max(0.0)))
                    .rounded(px(9.))
                    .border_2()
                    .border_color(theme::bone())
                    .bg(theme::line_strong())
                    .flex()
                    .justify_between()
                    .child(handle("trim-in", "Inizio del taglio (I)").rounded_l(px(6.)))
                    .child(handle("trim-out", "Fine del taglio (O)").rounded_r(px(6.))),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left(relative(frac(pos)))
                    .ml(px(-2.5))
                    .w(px(5.))
                    .h_full()
                    .rounded_full()
                    .bg(theme::bone())
                    .border_1()
                    .border_color(theme::graphite()),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, ev: &gpui::MouseDownEvent, window, cx| {
                    let b = this.controls.track.get();
                    let x = f32::from(ev.position.x - b.origin.x);
                    let w = f32::from(b.size.width);
                    let (start, end) = (ms * w, me * w);
                    let on_start = (start - 6.0..=start + HANDLE).contains(&x);
                    let on_end = (end - HANDLE..=end + 6.0).contains(&x);
                    // Taglio corto: le due prese si coprono, vale la più vicina.
                    let drag = match (on_start, on_end) {
                        (true, true) if x > (start + end) / 2.0 => Drag::End,
                        (true, _) => Drag::Start,
                        (false, true) => Drag::End,
                        (false, false) => Drag::Seek,
                    };
                    if !this.load_player(window, cx) {
                        return;
                    }
                    this.controls.drag = Some(drag);
                    if drag == Drag::Seek {
                        this.drag_controls(drag, ev.position.x, cx);
                    }
                }),
            )
    }

    fn volume(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let vol = self.controls.level();
        let cell = self.controls.vol_track.clone();
        div()
            .flex()
            .flex_none()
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
                    .tooltip(tip(if vol == 0.0 {
                        "Riattiva l'audio"
                    } else {
                        "Togli l'audio"
                    }))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.controls.muted = !this.controls.muted;
                        this.apply_volume();
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .id("player-vol")
                    .relative()
                    .w(px(72.))
                    .h(px(20.))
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
                            .top(px(8.))
                            .h(px(4.))
                            .rounded_full()
                            .bg(theme::line_strong()),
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
                            this.controls.drag = Some(Drag::Volume);
                            this.drag_controls(Drag::Volume, ev.position.x, cx);
                        }),
                    ),
            )
    }
}

fn play_button(playing: bool, cx: &mut Context<Root>) -> impl IntoElement {
    div()
        .id("player-play")
        .size(px(40.))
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
        .tooltip(tip(if playing {
            "Pausa (Spazio)"
        } else {
            "Riproduci (Spazio). Maiusc+frecce: 5 secondi avanti o indietro"
        }))
        .on_click(cx.listener(|this, _, window, cx| this.toggle_play(window, cx)))
}

/// Maniglie spostate: si salva il taglio o si torna alla clip intera.
fn trim_buttons(saving: bool, cx: &mut Context<Root>) -> impl IntoElement {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(px(8.))
        .when(!saving, |d| {
            d.child(
                div()
                    .id("trim-reset")
                    .size(px(40.))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::raised()))
                    .child(
                        svg()
                            .path(theme::icon("x"))
                            .size(px(17.))
                            .text_color(theme::muted()),
                    )
                    .tooltip(tip("Lascia perdere il taglio (Esc)"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.with_player(window, cx, |p| {
                            p.marks = Marks::full(p.pb.duration_us());
                        })
                    })),
            )
            .child(
                primary_button("trim-save", "scissor", "Salva taglio")
                    .h(px(40.))
                    .tooltip(tip(
                        "Salva il tratto scelto come nuova clip, senza ricodificare",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.save_trim(cx))),
            )
        })
        .when(saving, |d| {
            d.child(
                super::widgets::button("trim-cancel", "Annulla salvataggio").on_click(cx.listener(
                    |this, _, _, cx| {
                        if let Some(s) = this.player.as_ref().and_then(|p| p.saving.as_ref()) {
                            s.store(true, Ordering::Release);
                        }
                        cx.notify();
                    },
                )),
            )
        })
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
