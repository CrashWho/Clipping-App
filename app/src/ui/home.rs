//! Home: l'ultima clip in grande (o quella scelta) con le azioni sotto,
//! accanto le più recenti divise per giorno, in fondo quello che resta da
//! finire: progetti da esportare e clip in scadenza.

use clipping_core::cleanup::expiry_label;
use clipping_core::library::{Clip, display_title, fmt_day, fmt_duration};
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px, svg,
};

use super::card::{duration_chip, one_line, thumb};
use super::favorites::{empty_text, star_icon, star_tip};
use super::projects::Todo;
use super::shell::{PAD, Root, TOP_H, UPDATE_H, badge, content_width, tip, update_shown};
use super::stage::{heading, video, when_line};
use super::{Ui, grid, theme};
use crate::ui_logic::{FIRESHARE_MISSING, home_size, upload_label};

/// Clip nell'elenco accanto.
const RECENT: usize = 12;
/// Titolo e azioni sotto il video, spazi compresi.
const INFO_H: f32 = 80.0;
/// Fascia "Da finire", spazi compresi.
pub(super) const TODO_H: f32 = 156.0;
/// Spazio fra le cose da finire.
const TODO_GAP: f32 = 30.0;

/// Una cosa da finire: un progetto o le clip in scadenza.
enum Item {
    Project(Todo),
    Expiring { n: usize, first: Clip },
}

impl Root {
    pub(super) fn render_home(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let all = cx.global::<Ui>().library.snapshot();
        if all.is_empty() {
            self.clips.nav.clear();
            self.clips.shown = None;
            return grid::empty_library(self).into_any_element();
        }
        let list = self.clip_list(&all, cx);
        let recent = &list[..list.len().min(RECENT)];
        self.clips.nav = recent.iter().map(|c| c.id).collect();
        // Una per riga: su e giù scorrono l'elenco.
        self.clips.rows = (0..recent.len()).map(|i| i..i + 1).collect();
        let shown = (self.selected)
            .and_then(|id| recent.iter().find(|c| c.id == id).copied())
            .or(recent.first().copied());
        self.clips.shown = shown.map(|c| c.id);
        if (self.rename.as_ref()).is_some_and(|r| self.clips.shown != Some(r.id)) {
            self.end_rename(window, cx);
        }

        let width = content_width(window);
        let narrow = width < 1040.0;
        let now = chrono::Local::now().naive_local();
        let items = self.todo_items(&all, &list, if narrow { 2 } else { 3 }, now);
        let Some(clip) = shown else {
            // Il gioco scelto non ha clip, ma può avere cose da finire.
            return div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(grid::empty(empty_text(
                    self.clips.list,
                    self.clips.game.is_some(),
                )))
                .children(todo_band(items, narrow, width, cx))
                .into_any_element();
        };
        let taken = TOP_H + if update_shown(self) { UPDATE_H } else { 0.0 };
        let height = f32::from(window.viewport_size().height) - taken - 4.0;
        let below = INFO_H + if items.0.is_empty() { 12.0 } else { TODO_H };
        let s = home_size(width, height, below);
        let (w, h) = s.video;
        let rows = self.recent_rows(recent, list.len(), clip.id, cx);
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .h(px(h + INFO_H + 4.0))
                    .px(px(PAD))
                    .pt(px(4.))
                    .flex()
                    .gap(px(s.gap))
                    .child(
                        div()
                            .w(px(w))
                            .flex_none()
                            // Clic fuori dalla ricerca: i tasti tornano alla clip.
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(|this, _, window, _| this.leave_search(window)),
                            )
                            .child(
                                video(self, clip, s.video, cx)
                                    .group("home-video")
                                    .when(
                                        self.player.as_ref().is_none_or(|p| p.id != clip.id),
                                        |d| {
                                            d.child(
                                                duration_chip(clip).right(px(14.)).bottom(px(14.)),
                                            )
                                        },
                                    )
                                    .child(self.home_controls(clip, "home-video", cx)),
                            )
                            .child(info(self, clip, w, now, cx)),
                    )
                    .child(
                        div()
                            .id("home-list")
                            .w(px(s.side))
                            .flex_none()
                            .h_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.clips.home_scroll)
                            .children(rows),
                    ),
            )
            .children(todo_band(items, narrow, width, cx))
            .into_any_element()
    }

    /// Le cose da finire che ci stanno, e quanti progetti ci sono in tutto.
    fn todo_items(
        &self,
        all: &[Clip],
        list: &[&Clip],
        room: usize,
        now: chrono::NaiveDateTime,
    ) -> (Vec<Item>, usize) {
        let expiring = list.iter().filter(|c| c.expires.is_some());
        let n = expiring.clone().count();
        let first = expiring.min_by_key(|c| c.expires).map(|c| (*c).clone());
        let projects = self.unfinished(all, now);
        let total = projects.len();
        let mut items: Vec<Item> = projects
            .into_iter()
            .take(room - usize::from(n > 0))
            .map(Item::Project)
            .collect();
        items.extend(first.map(|first| Item::Expiring { n, first }));
        (items, total)
    }

    /// Righe dell'elenco, con il giorno sopra ogni gruppo.
    fn recent_rows(
        &mut self,
        recent: &[&Clip],
        total: usize,
        shown: i64,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let today = chrono::Local::now().date_naive();
        let follow = std::mem::take(&mut self.clips.follow);
        let mut rows = Vec::new();
        let mut day = None;
        for clip in recent {
            let d = clip.sort_time().date();
            if day != Some(d) {
                rows.push(day_row(
                    fmt_day(d, today),
                    day.is_none().then_some(total),
                    cx,
                ));
                day = Some(d);
            }
            if follow && clip.id == shown {
                // Sulla prima clip si vede anche il suo giorno.
                let at = if rows.len() == 1 { 0 } else { rows.len() };
                self.clips.home_scroll.scroll_to_item(at);
            }
            rows.push(self.recent_row(clip, clip.id == shown, cx));
        }
        rows
    }

    /// Una clip dell'elenco: clic = in grande, doppio clic = parte, tasto
    /// destro = menu. Stella e cestino si usano senza aprirla.
    fn recent_row(&self, clip: &Clip, on: bool, cx: &mut Context<Self>) -> AnyElement {
        let id = clip.id;
        let ui = cx.global::<Ui>();
        let upload = ui.uploads.states().get(&id).copied();
        let time = clip.sort_time().format("%-H:%M");
        let sub = if let Some(st) = upload {
            upload_label(st)
        } else if let Some(at) = clip.expires {
            expiry_label(at, chrono::Local::now().naive_local())
        } else if clip.uploaded_url.is_some() {
            format!("{time}, caricata")
        } else {
            format!("{time}, {}", fmt_duration(clip.duration_ms))
        };
        div()
            .id(("home-row", id as u64))
            .flex_none()
            .w_full()
            .p(px(7.))
            .rounded(px(14.))
            .flex()
            .items_center()
            .gap(px(12.))
            .cursor_pointer()
            .when(on, |d| d.bg(theme::raised()))
            .when(!on, |d| d.hover(|s| s.bg(theme::surf())))
            .child(thumb(clip, ui.library.thumbs_dir(), 104.0, 58.0, 9.0))
            .child(two_lines(display_title(clip), sub, theme::muted()))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .child(
                        row_icon(
                            format!("home-star-{id}"),
                            star_icon(clip.favorite),
                            star_tip(clip.favorite),
                            clip.favorite,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_favorite(vec![id], cx);
                            cx.stop_propagation();
                        })),
                    )
                    .child(
                        row_icon(format!("home-del-{id}"), "trash", "Elimina", false).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.delete_clips(vec![id], cx);
                                cx.stop_propagation();
                            }),
                        ),
                    ),
            )
            .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, window, cx| {
                this.click_card(id, ev.modifiers(), cx);
                if this.rename.as_ref().is_none_or(|r| r.id != id) {
                    window.focus(&this.focus);
                }
                if ev.click_count() >= 2 && !this.many() {
                    this.watch(id, window, cx);
                }
            }))
            .on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                    this.click_card(id, gpui::Modifiers::default(), cx);
                    this.open_menu(id, ev.position, cx);
                }),
            )
            .into_any_element()
    }
}

/// Giorno sopra le sue clip; sul primo c'è anche "Tutte, 38".
fn day_row(day: String, total: Option<usize>, cx: &mut Context<Root>) -> AnyElement {
    div()
        .flex_none()
        .h(px(32.))
        .mb(px(6.))
        .pl(px(7.))
        .flex()
        .items_center()
        .justify_between()
        .when(total.is_none(), |d| d.mt(px(8.)))
        .child(section_title(day))
        .children(total.map(|n| {
            link("home-all", format!("Tutte, {n}"))
                .tooltip(tip("Tutte le clip in griglia"))
                .on_click(cx.listener(|this, _, _, cx| this.show_grid(cx)))
        }))
        .into_any_element()
}

fn section_title(text: impl Into<SharedString>) -> gpui::Div {
    div()
        .text_size(px(15.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(text.into())
}

fn link(id: &'static str, text: String) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .py(px(6.))
        .text_size(px(14.))
        .text_color(theme::muted())
        .cursor_pointer()
        .hover(|s| s.text_color(theme::bone()))
        .child(text)
}

/// Titolo e, sotto, una riga più piccola.
fn two_lines(title: String, sub: String, color: gpui::Rgba) -> gpui::Div {
    div()
        .flex_1()
        .min_w_0()
        .child(
            one_line()
                .text_size(px(14.))
                .line_height(px(20.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        )
        .child(one_line().text_color(color).child(sub))
}

fn row_icon(id: String, icon: &str, text: &'static str, on: bool) -> gpui::Stateful<gpui::Div> {
    div()
        .id(SharedString::from(id))
        .size(px(32.))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .hover(|s| s.bg(theme::line_strong()))
        .child(
            svg()
                .path(theme::icon(icon))
                .size(px(16.))
                .text_color(if on { theme::bone() } else { theme::muted() }),
        )
        .tooltip(tip(text))
}

/// Sotto il video: titolo, gioco e momento, azioni.
fn info(
    root: &Root,
    clip: &Clip,
    w: f32,
    now: chrono::NaiveDateTime,
    cx: &mut Context<Root>,
) -> impl IntoElement {
    div()
        .w(px(w))
        .h(px(INFO_H))
        .pt(px(6.))
        .flex()
        .items_center()
        .gap(px(16.))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(div().flex().max_h(px(34.)).overflow_hidden().child(heading(
                    root,
                    clip,
                    if w < 640.0 { 21. } else { 26. },
                    1,
                )))
                .child(
                    div()
                        .mt(px(3.))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .text_size(px(14.))
                        .line_height(px(20.))
                        .text_color(theme::muted())
                        .child(badge(&clip.game, 16.))
                        .child(div().min_w_0().truncate().child(when_line(clip, now))),
                ),
        )
        .child(actions(clip, w >= 640.0, cx))
}

/// Stella, Modifica, Carica, Elimina. `words`: c'è posto per le parole.
fn actions(clip: &Clip, words: bool, cx: &mut Context<Root>) -> impl IntoElement {
    let id = clip.id;
    let ui = cx.global::<Ui>();
    let upload = ui.uploads.states().get(&id).copied();
    let act = |key: &'static str, icon: &str, label: Option<&'static str>, text: &'static str| {
        let label = label.filter(|_| words);
        let danger = key == "home-delete";
        div()
            .id(key)
            .h(px(42.))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .gap(px(8.))
            .rounded_full()
            .bg(theme::raised())
            .text_size(px(14.))
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
            .hover(|s| s.bg(theme::line_strong()))
            .child(
                svg()
                    .path(theme::icon(icon))
                    .size(px(17.))
                    .text_color(if danger {
                        theme::danger()
                    } else {
                        theme::bone()
                    }),
            )
            .map(|d| match label {
                Some(l) => d.px(px(17.)).child(l),
                None => d.w(px(42.)),
            })
            .tooltip(tip(text))
    };
    let send = if upload.is_some() {
        act("home-up", "x", Some("Annulla"), "Annulla caricamento")
            .on_click(cx.listener(move |_, _, _, cx| cx.global::<Ui>().uploads.cancel(id)))
    } else if let Some(url) = clip.uploaded_url.clone() {
        act("home-up", "link", Some("Copia link"), "Copia link").on_click(cx.listener(
            move |this, _, _, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(url.clone()));
                this.show_info("Link copiato negli appunti.".into(), cx);
            },
        ))
    } else if ui.fireshare_ready {
        act(
            "home-up",
            "upload",
            Some("Carica"),
            "Carica su Fireshare (U)",
        )
        .on_click(cx.listener(move |this, _, _, cx| this.start_upload(id, cx)))
    } else {
        act("home-up", "upload", Some("Carica"), FIRESHARE_MISSING)
            .opacity(0.5)
            .cursor_default()
    };
    div()
        .flex()
        .flex_none()
        .gap(px(8.))
        .child(
            act(
                "home-star",
                star_icon(clip.favorite),
                None,
                star_tip(clip.favorite),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_favorite(vec![id], cx))),
        )
        .child(
            act("home-edit", "edit", Some("Modifica"), "Modifica (E)")
                .on_click(cx.listener(move |this, _, window, cx| this.open_editor(id, window, cx))),
        )
        .child(send)
        .child(
            act("home-delete", "trash", None, "Elimina (Canc)")
                .on_click(cx.listener(move |this, _, _, cx| this.delete_clips(vec![id], cx))),
        )
}

/// "Da finire", in fondo: non c'è se non resta niente.
fn todo_band(
    (items, projects): (Vec<Item>, usize),
    narrow: bool,
    width: f32,
    cx: &mut Context<Root>,
) -> Option<impl IntoElement> {
    if items.is_empty() {
        return None;
    }
    let slots = if narrow { 2.0 } else { 3.0 };
    let w = ((width - TODO_GAP * (slots - 1.0)) / slots).floor();
    let seen = items
        .iter()
        .filter(|i| matches!(i, Item::Project(_)))
        .count();
    let more = (projects > seen).then(|| {
        link("home-projects", format!("Tutti i progetti, {projects}"))
            .on_click(cx.listener(|this, _, _, cx| this.go(super::shell::Page::Projects, cx)))
    });
    let thumbs = cx.global::<Ui>().library.thumbs_dir().to_path_buf();
    let tw = if narrow { 84.0 } else { 112.0 };
    let mut row = div().flex().gap(px(TODO_GAP));
    for item in items {
        let (cover, title, sub, color, button) = match item {
            Item::Project(t) => {
                let who = t.who.clone();
                (
                    t.cover,
                    t.name,
                    t.state,
                    if t.color == theme::bone() {
                        theme::muted()
                    } else {
                        t.color
                    },
                    todo_button(format!("home-todo-{}", t.who.key()), "Apri").on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.proj_open(who.clone(), false, false, window, cx)
                        }),
                    ),
                )
            }
            Item::Expiring { n, first } => {
                let label = first.expires.map(|at| {
                    expiry_label(at, chrono::Local::now().naive_local())
                        .replace("Eliminata", if n == 1 { "Eliminata" } else { "La prima" })
                });
                (
                    Some(first),
                    if n == 1 {
                        "1 clip in scadenza".to_string()
                    } else {
                        format!("{n} clip in scadenza")
                    },
                    label.unwrap_or_default(),
                    theme::muted(),
                    todo_button("home-expiring".into(), "Rivedi").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.show_grid(cx);
                            this.clips.expiring = true;
                        },
                    )),
                )
            }
        };
        let h = (tw * 9.0 / 16.0_f32).round();
        row = row.child(
            div()
                .w(px(w))
                .flex_none()
                .flex()
                .items_center()
                .gap(px(13.))
                .child(match cover {
                    Some(c) => thumb(&c, &thumbs, tw, h, 9.0),
                    None => div()
                        .w(px(tw))
                        .h(px(h))
                        .flex_none()
                        .rounded(px(9.))
                        .bg(theme::raised()),
                })
                .child(two_lines(title, sub, color))
                .child(button),
        );
    }
    Some(
        div()
            .flex_none()
            .h(px(TODO_H - 12.0))
            .mt(px(8.))
            .mx(px(PAD))
            .pt(px(10.))
            .border_t_1()
            .border_color(theme::line())
            .child(
                div()
                    .h(px(32.))
                    .mb(px(8.))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(section_title("Da finire"))
                    .children(more),
            )
            .child(row),
    )
}

fn todo_button(id: String, label: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(SharedString::from(id))
        .h(px(34.))
        .w(px(74.))
        .justify_center()
        .flex()
        .flex_none()
        .items_center()
        .rounded_full()
        .bg(theme::raised())
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(|s| s.bg(theme::line_strong()))
        .child(label)
}
