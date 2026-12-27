//! Una clip alla volta: il video in grande con il taglio sotto, titolo e
//! azioni accanto, in basso la striscia delle altre clip divisa per giorno.

use std::ops::Range;

use clipping_core::library::{
    Clip, display_title, fmt_ago, fmt_day, fmt_duration, fmt_size, fmt_when,
};
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ObjectFit, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, StyledImage, Window, div, img,
    linear_color_stop, linear_gradient, prelude::FluentBuilder, px, svg,
};

use super::card::{duration_chip, progress, thumb};
use super::clips::{follow, scroll_to, scrolled};
use super::favorites::{empty_text, expiry_chip, star_icon};
use super::shell::{
    PAD, Root, TOP_H, UPDATE_H, badge, content_width, kbd_plain, tip, update_shown,
};
use super::{Ui, grid, theme};
use crate::ui_logic::{Stage, codec_label, stage_size, upload_label};

/// Altezza della striscia in basso, linea compresa.
pub(super) const STRIP_H: f32 = 154.0;
/// Miniatura della striscia, spazio fra due clip e fra due giorni.
const TILE: (f32, f32) = (140.0, 79.0);
const TILE_GAP: f32 = 10.0;
const DAY_GAP: f32 = 26.0;
/// Posto tenuto a destra per il tasto "Tutte".
const ALL_W: f32 = 170.0;

pub fn render(
    root: &mut Root,
    list: &[&Clip],
    days: &[Range<usize>],
    window: &mut Window,
    cx: &mut Context<Root>,
) -> AnyElement {
    let Some(clip) = root
        .clips
        .shown
        .and_then(|id| list.iter().find(|c| c.id == id).copied())
    else {
        let narrowed = root.clips.game.is_some() || !root.search_text(cx).trim().is_empty();
        return grid::empty(empty_text(root.clips.list, narrowed)).into_any_element();
    };
    let taken = TOP_H + if update_shown(root) { UPDATE_H } else { 0.0 };
    let height = f32::from(window.viewport_size().height) - taken - 4.0;
    let s = stage_size(content_width(window), height);
    let controls = root.render_controls(clip, cx);
    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(
            div()
                .flex_1()
                .min_h_0()
                .px(px(PAD))
                .pt(px(4.))
                .flex()
                .gap(px(s.gap))
                .child(
                    div()
                        .w(px(s.video.0))
                        .flex_none()
                        .flex()
                        .flex_col()
                        .gap(px(16.))
                        // Clic fuori dalla ricerca: i tasti tornano alla clip.
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|this, _, window, _| {
                                if this.rename.is_none() {
                                    window.focus(&this.focus);
                                }
                            }),
                        )
                        .child(video(root, clip, s.video, cx))
                        .child(controls),
                )
                .child(side(root, clip, s, cx)),
        )
        .child(strip(root, list, days, window, cx))
        .into_any_element()
}

/// Il fotogramma del player, o la miniatura finché non serve caricarlo.
pub(super) fn video(
    root: &Root,
    clip: &Clip,
    (w, h): (f32, f32),
    cx: &mut Context<Root>,
) -> gpui::Stateful<gpui::Div> {
    let now = chrono::Local::now().naive_local();
    let ui = cx.global::<Ui>();
    let upload = ui.uploads.states().get(&clip.id).copied();
    let id = clip.id;
    let frame = root
        .player
        .as_ref()
        .filter(|p| p.id == id)
        .and_then(|p| p.frame.clone());
    let base = match frame {
        Some(f) => div()
            .relative()
            .w(px(w))
            .h(px(h))
            .flex_none()
            .rounded(px(16.))
            .bg(gpui::rgb(0x0d0e11))
            .child(
                img(f)
                    .size_full()
                    .rounded(px(16.))
                    .object_fit(ObjectFit::Contain),
            ),
        None => thumb(clip, ui.library.thumbs_dir(), w, h, 16.0),
    };
    base.when_some(upload, |d, st| d.child(progress(st, w)))
        .when(upload.is_none(), |d| d.children(expiry_chip(clip, now)))
        .id("stage-video")
        .cursor_pointer()
        .on_click(cx.listener(|this, _, window, cx| this.toggle_play(window, cx)))
        .on_mouse_down(
            gpui::MouseButton::Right,
            cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                this.open_menu(id, ev.position, cx)
            }),
        )
}

/// Titolo della clip in grande, o il campo per cambiarlo.
pub(super) fn heading(root: &Root, clip: &Clip, size: f32, lines: usize) -> AnyElement {
    let id = clip.id;
    let editing = root
        .rename
        .as_ref()
        .filter(|r| r.id == id)
        .map(|r| r.input.clone());
    match editing {
        Some(input) => div()
            .flex_1()
            .min_w_0()
            .h(px(34.))
            .px(px(10.))
            .flex()
            .items_center()
            .rounded(px(9.))
            .bg(theme::surf())
            .border_1()
            .border_color(theme::bone())
            .text_size(px(16.))
            .child(input)
            .into_any_element(),
        None => div()
            .flex_1()
            .min_w_0()
            .font_family(theme::DISPLAY)
            .font_weight(FontWeight::SEMIBOLD)
            .text_size(px(size))
            .line_height(px(size * 1.23))
            .overflow_hidden()
            .line_clamp(lines)
            .text_ellipsis()
            .child(display_title(clip))
            .into_any_element(),
    }
}

/// Titolo, dati e azioni accanto al video.
fn side(root: &Root, clip: &Clip, s: Stage, cx: &mut Context<Root>) -> impl IntoElement {
    let now = chrono::Local::now().naive_local();
    let id = clip.id;
    let audio = match clip.audio_tracks {
        3 => "Mix, gioco, microfono".to_string(),
        _ => crate::ui_logic::audio_line(clip),
    };
    let facts = [
        ("Durata", fmt_duration(clip.duration_ms)),
        (
            "Video",
            format!("{}p{}, {}", clip.height, clip.fps, codec_label(&clip.codec)),
        ),
        ("Peso", fmt_size(clip.size_bytes)),
        ("Audio", audio),
    ];
    // In finestra bassa i dati lasciano il posto alle azioni.
    let roomy = s.video.1 >= 440.0;
    div()
        .w(px(s.side))
        .h(px(s.video.1))
        .flex_none()
        .flex()
        .flex_col()
        .child(
            div()
                .flex()
                .items_start()
                .gap(px(8.))
                .child(heading(root, clip, 26., 2))
                .child(
                    div()
                        .id("stage-more")
                        .size(px(32.))
                        .flex_none()
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|st| st.bg(theme::raised()))
                        .child(
                            svg()
                                .path(theme::icon("more"))
                                .size(px(18.))
                                .text_color(theme::muted()),
                        )
                        .tooltip(tip("Altre azioni"))
                        .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, _, cx| {
                            this.open_menu(id, ev.position(), cx)
                        })),
                ),
        )
        .child(
            div()
                .mt(px(6.))
                .flex()
                .items_center()
                .gap(px(8.))
                .text_size(px(14.))
                .line_height(px(20.))
                .text_color(theme::muted())
                .child(badge(&clip.game, 16.))
                .child(div().min_w_0().line_clamp(2).child(when_line(clip, now))),
        )
        .when(roomy, |d| {
            let mut rows = div().mt(px(18.)).flex().flex_col();
            for (label, value) in facts {
                rows = rows.child(
                    div()
                        .h(px(33.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(12.))
                        .border_t_1()
                        .border_color(theme::line())
                        .text_size(px(14.))
                        .child(div().flex_none().text_color(theme::muted()).child(label))
                        .child(div().min_w_0().truncate().child(value)),
                );
            }
            d.child(rows.border_b_1().border_color(theme::line()))
        })
        .child(div().flex_1())
        .child(actions(clip, s.side < 280.0, cx))
}

/// Le quattro azioni, una sotto l'altra, col tasto a destra.
fn actions(clip: &Clip, short: bool, cx: &mut Context<Root>) -> impl IntoElement {
    let id = clip.id;
    let ui = cx.global::<Ui>();
    let upload = ui.uploads.states().get(&id).copied();
    let ready = ui.fireshare_ready;
    let star = match (clip.favorite, short) {
        (true, _) => "Preferita",
        (false, true) => "Preferisci",
        (false, false) => "Aggiungi alle preferite",
    };
    let up = "Carica su Fireshare";
    let send = if let Some(st) = upload {
        action("act-up", "x", format!("Annulla, {}", upload_label(st)), "")
            .on_click(cx.listener(move |_, _, _, cx| cx.global::<Ui>().uploads.cancel(id)))
    } else if let Some(url) = clip.uploaded_url.clone() {
        action("act-up", "link", "Copia link", "").on_click(cx.listener(move |this, _, _, cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(url.clone()));
            this.show_info("Link copiato negli appunti.".into(), cx);
        }))
    } else if ready {
        action("act-up", "upload", up, "U")
            .on_click(cx.listener(move |this, _, _, cx| this.start_upload(id, cx)))
    } else {
        action("act-up", "upload", up, "U")
            .text_color(theme::dim())
            .cursor_default()
            .tooltip(tip(
                "Aggiungi indirizzo e token di Fireshare nelle impostazioni",
            ))
    };
    div()
        .flex()
        .flex_none()
        .flex_col()
        .gap(px(8.))
        .child(
            action("act-star", star_icon(clip.favorite), star, "P")
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_favorite(vec![id], cx))),
        )
        .child(
            action("act-edit", "edit", "Modifica", "E")
                .on_click(cx.listener(move |this, _, window, cx| this.open_editor(id, window, cx))),
        )
        .child(send)
        .child(
            action_in("act-delete", "trash", "Elimina", "Canc", theme::danger())
                .on_click(cx.listener(move |this, _, _, cx| this.delete_clips(vec![id], cx))),
        )
}

fn action(
    id: &'static str,
    icon: &str,
    label: impl Into<SharedString>,
    key: &'static str,
) -> gpui::Stateful<gpui::Div> {
    action_in(id, icon, label, key, theme::bone())
}

fn action_in(
    id: &'static str,
    icon: &str,
    label: impl Into<SharedString>,
    key: &'static str,
    color: gpui::Rgba,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(44.))
        .px(px(16.))
        .flex()
        .items_center()
        .gap(px(10.))
        .rounded_full()
        .bg(theme::raised())
        .text_color(color)
        .text_size(px(14.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(|s| s.bg(theme::line_strong()))
        .child(
            svg()
                .path(theme::icon(icon))
                .size(px(17.))
                .flex_none()
                .text_color(color),
        )
        .child(div().flex_1().min_w_0().truncate().child(label.into()))
        .when(!key.is_empty(), |d| d.child(kbd_plain(key)))
}

/// "Rainbow Six Siege, 3 minuti fa", più tardi "oggi 21:04" o "16 dic". Con
/// il titolo uguale al gioco resta solo il momento.
pub(super) fn when_line(clip: &Clip, now: chrono::NaiveDateTime) -> String {
    let at = clip.sort_time();
    let when = if (now - at).num_minutes() < 60 {
        fmt_ago(at, now)
    } else if (now - at).num_days() < 1 {
        fmt_when(at, now)
    } else {
        clipping_core::library::fmt_when_long(at)
    };
    let verb = if clip.edited.is_some() {
        "modificata "
    } else {
        ""
    };
    if display_title(clip) == clip.game {
        let mut c = format!("{verb}{when}").chars().collect::<Vec<_>>();
        if let Some(f) = c.first_mut() {
            *f = f.to_uppercase().next().unwrap_or(*f);
        }
        return c.into_iter().collect();
    }
    format!("{}, {verb}{when}", clip.game)
}

/// Striscia delle clip: si disegnano solo quelle in vista.
fn strip(
    root: &mut Root,
    list: &[&Clip],
    days: &[Range<usize>],
    window: &Window,
    cx: &mut Context<Root>,
) -> impl IntoElement {
    let today = chrono::Local::now().date_naive();
    let by_day = matches!(
        root.clips.sort,
        clipping_core::library::Sort::Newest | clipping_core::library::Sort::Oldest
    );
    let step = TILE.0 + TILE_GAP;
    // Inizio di ogni giorno, e fine dell'ultimo.
    let mut starts = Vec::with_capacity(days.len());
    let mut x = PAD;
    for d in days {
        starts.push(x);
        x += d.len() as f32 * step - TILE_GAP + DAY_GAP;
    }
    let total = x - DAY_GAP + ALL_W;
    let view = f32::from(window.viewport_size().width);
    let mut at = scrolled(&root.clips.strip_scroll, false).clamp(0.0, (total - view).max(0.0));
    let at_of = |i: usize| {
        let d = days.iter().position(|d| d.contains(&i)).unwrap_or(0);
        starts[d] + (i - days[d].start) as f32 * step
    };
    if std::mem::take(&mut root.clips.follow)
        && let Some(i) = list.iter().position(|c| Some(c.id) == root.clips.shown)
    {
        // Con un margine: a destra c'è il tasto "Tutte".
        let from = at_of(i) - PAD;
        at = follow(at, view, total, from, TILE.0 + PAD + ALL_W);
        scroll_to(&root.clips.strip_scroll, false, at);
    }
    let seen = at - TILE.0 - step..at + view + step;
    let mut row = div().relative().flex_none().w(px(total)).h_full();
    for (d, start) in days.iter().zip(&starts) {
        let end = start + d.len() as f32 * step;
        if end < seen.start || *start > seen.end {
            continue;
        }
        if by_day {
            // Il giorno resta leggibile anche con le sue prime clip fuori vista.
            let label = (at + PAD).clamp(*start, (end - step).max(*start));
            row = row.child(
                div()
                    .absolute()
                    .left(px(label))
                    .top(px(12.))
                    .text_color(theme::muted())
                    .child(fmt_day(list[d.start].sort_time().date(), today)),
            );
        }
        for i in d.clone() {
            let x = start + (i - d.start) as f32 * step;
            if seen.contains(&x) {
                row = row.child(tile(root, list[i], x, cx));
            }
        }
    }
    let clear = gpui::Rgba {
        a: 0.0,
        ..theme::graphite()
    };
    div()
        .relative()
        .flex_none()
        .h(px(STRIP_H))
        .border_t_1()
        .border_color(theme::line())
        .child(
            div()
                .id("strip")
                .size_full()
                .overflow_x_scroll()
                .track_scroll(&root.clips.strip_scroll)
                .child(row),
        )
        .child(
            div()
                .absolute()
                .right_0()
                .top(px(28.))
                .bottom_0()
                .w(px(ALL_W))
                .bg(linear_gradient(
                    90.,
                    linear_color_stop(clear, 0.),
                    linear_color_stop(theme::graphite(), 0.35),
                )),
        )
        .child(
            div()
                .id("show-all")
                .occlude()
                .absolute()
                .right(px(PAD))
                .top(px(57.))
                .h(px(40.))
                .px(px(16.))
                .flex()
                .items_center()
                .gap(px(9.))
                .rounded_full()
                .bg(theme::raised())
                .text_size(px(14.))
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .hover(|s| s.bg(theme::line_strong()))
                .child(
                    svg()
                        .path(theme::icon("grid"))
                        .size(px(16.))
                        .text_color(theme::bone()),
                )
                .child(format!("Tutte, {}", list.len()))
                .tooltip(tip("Tutte le clip in griglia"))
                .on_click(cx.listener(|this, _, _, cx| this.show_grid(cx))),
        )
        .children(
            grid::expiring_pill(root, list, cx)
                .map(|p| p.occlude().absolute().right(px(PAD)).top(px(7.)).h(px(28.))),
        )
}

/// Una clip della striscia: clic = in grande, doppio clic = parte.
fn tile(root: &Root, clip: &Clip, x: f32, cx: &mut Context<Root>) -> impl IntoElement {
    let id = clip.id;
    let on = root.clips.shown == Some(id);
    let ui = cx.global::<Ui>();
    let upload = ui.uploads.states().get(&id).copied();
    let mark = |icon: &'static str, color: gpui::Rgba| {
        div()
            .size(px(22.))
            .rounded_full()
            .bg(gpui::rgba(0x000000aa))
            .flex()
            .items_center()
            .justify_center()
            .child(
                svg()
                    .path(theme::icon(icon))
                    .size(px(12.))
                    .text_color(color),
            )
    };
    let title = display_title(clip);
    div()
        .id(("tile", id as u64))
        .absolute()
        // Il bordo della scelta sta fuori dalla miniatura.
        .left(px(x - 5.))
        .top(px(33.))
        .p(px(3.))
        .border_2()
        .border_color(if on {
            theme::bone()
        } else {
            gpui::rgba(0x00000000)
        })
        .rounded(px(14.))
        .cursor_pointer()
        .child(
            thumb(clip, ui.library.thumbs_dir(), TILE.0, TILE.1, 9.0)
                .when_some(upload, |d, st| d.child(progress(st, TILE.0)))
                .child(
                    div()
                        .absolute()
                        .left(px(6.))
                        .top(px(6.))
                        .flex()
                        .gap(px(4.))
                        .when(clip.favorite, |d| {
                            d.child(mark("star-on", gpui::rgb(0xffffff)))
                        })
                        .when(clip.uploaded_url.is_some() && upload.is_none(), |d| {
                            d.child(mark("check", theme::ok()))
                        })
                        .when(clip.expires.is_some() && upload.is_none(), |d| {
                            d.child(mark("clock", gpui::rgb(0xffffff)))
                        }),
                )
                .child(duration_chip(clip)),
        )
        .tooltip(tip(format!(
            "{title}, {}",
            clip.sort_time().format("%-H:%M")
        )))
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
}
