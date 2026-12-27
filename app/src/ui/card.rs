//! Card di una clip: miniatura 16:9, durata, badge "Caricata", titolo e ora.

use std::path::Path;

use chrono::NaiveDateTime;
use clipping_core::index::thumb_path;
use clipping_core::library::{Clip, display_title, fmt_duration, fmt_when};
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ObjectFit, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, StyledImage, div, img,
    prelude::FluentBuilder, px, svg,
};

use super::favorites::{expiry_chip, star_button};
use super::shell::{Root, badge};
use super::{Ui, theme};
use crate::shell_ops;
use crate::ui_logic::{upload_fraction, upload_label};
use crate::upload::UploadState;

/// Sotto la miniatura: titolo e ora, più lo spazio fino alla riga dopo.
const TEXT_H: f32 = 48.0;

/// Altezza di una riga di card larghe `width`, spazio sotto compreso.
pub fn height(width: f32) -> f32 {
    thumb_h(width) + TEXT_H
}

pub fn thumb_h(width: f32) -> f32 {
    (width * 9.0 / 16.0).round()
}

/// Miniatura della clip, o un riquadro grafite se non c'è ancora.
pub fn thumb(clip: &Clip, thumbs: &Path, w: f32, h: f32, radius: f32) -> gpui::Div {
    let file = thumb_path(thumbs, &clip.path);
    let base = div()
        .relative()
        .w(px(w))
        .h(px(h))
        .flex_none()
        .rounded(px(radius))
        .overflow_hidden()
        .bg(theme::surf());
    if file.exists() {
        base.child(
            img(file)
                .absolute()
                .top_0()
                .left_0()
                .w(px(w))
                .h(px(h))
                // Il ritaglio del contenitore è quadrato: gli angoli li fa lei.
                .rounded(px(radius))
                .object_fit(ObjectFit::Cover),
        )
    } else {
        base.bg(theme::game_gradient(&clip.game))
    }
}

/// Una riga che finisce coi puntini. `truncate()` dentro una riga flessibile li
/// perde: GPUI misura il testo una volta sola, quando non sa ancora il posto.
pub fn one_line() -> gpui::Div {
    div().overflow_hidden().line_clamp(1).text_ellipsis()
}

/// Durata nell'angolo in basso a destra della miniatura.
pub fn duration_chip(clip: &Clip) -> gpui::Div {
    div()
        .absolute()
        .right(px(6.))
        .bottom(px(6.))
        .px(px(6.))
        .py(px(1.))
        .rounded(px(5.))
        .bg(gpui::rgba(0x000000aa))
        .text_color(gpui::white())
        .font_family(theme::MONO)
        .text_size(px(11.))
        .child(fmt_duration(clip.duration_ms))
}

/// Stato dell'upload sulla miniatura: etichetta in alto a sinistra e barra
/// di 4 px in fondo.
pub fn progress(st: UploadState, w: f32) -> impl IntoElement {
    let fill = (w * upload_fraction(st)).round();
    div()
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .child(
            div()
                .absolute()
                .left(px(8.))
                .top(px(8.))
                .px(px(8.))
                .py(px(2.))
                .rounded_full()
                .bg(gpui::rgba(0x000000aa))
                .text_color(theme::bone())
                .text_size(px(11.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(upload_label(st)),
        )
        .child(
            div()
                .absolute()
                .left_0()
                .bottom_0()
                .w(px(w))
                .h(px(4.))
                .bg(gpui::rgba(0x00000088))
                .child(div().h_full().w(px(fill)).bg(theme::bone())),
        )
}

/// `timed`: sotto un titolo col giorno basta l'ora.
pub fn card(
    root: &Root,
    clip: &Clip,
    width: f32,
    timed: bool,
    highlighted: &[i64],
    now: NaiveDateTime,
    cx: &mut Context<Root>,
) -> AnyElement {
    let id = clip.id;
    let selected = highlighted.contains(&id);
    let ui = cx.global::<Ui>();
    let upload = ui.uploads.states().get(&id).copied();
    let editing = root
        .rename
        .as_ref()
        .filter(|r| r.id == id)
        .map(|r| r.input.clone());
    let path = clip.path.clone();
    let tw = width;
    let group: SharedString = format!("card-{id}").into();
    let th = thumb(clip, ui.library.thumbs_dir(), tw, thumb_h(tw), 12.0)
        .when_some(upload, |d, st| d.child(progress(st, tw)))
        .when(clip.uploaded_url.is_some() && upload.is_none(), |d| {
            d.child(
                div()
                    .absolute()
                    .left(px(8.))
                    .top(px(8.))
                    .flex()
                    .items_center()
                    .gap(px(4.))
                    .pl(px(6.))
                    .pr(px(8.))
                    .py(px(2.))
                    .rounded_full()
                    .bg(gpui::rgba(0x000000aa))
                    .text_color(theme::ok())
                    .text_size(px(11.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(
                        svg()
                            .path(theme::icon("check"))
                            .size(px(12.))
                            .text_color(theme::ok()),
                    )
                    .child("Caricata"),
            )
        })
        .child(duration_chip(clip))
        .child(
            // Azioni rapide, visibili al passaggio del mouse; la stella
            // accesa si vede sempre.
            div()
                .absolute()
                .right(px(44.))
                .top(px(8.))
                .flex()
                .gap(px(6.))
                .opacity(0.)
                .group_hover(group.clone(), |s| s.opacity(1.))
                .child(quick(
                    format!("reveal-{id}"),
                    "folder",
                    "Apri cartella",
                    cx.listener(move |_, _, _, cx| {
                        shell_ops::reveal(&path);
                        cx.stop_propagation();
                    }),
                ))
                .child(quick(
                    format!("more-{id}"),
                    "more",
                    "Altre azioni",
                    cx.listener(move |this, ev: &gpui::ClickEvent, _, cx| {
                        this.open_menu(id, ev.position(), cx);
                        cx.stop_propagation();
                    }),
                )),
        )
        .child(
            div()
                .absolute()
                .right(px(8.))
                .top(px(8.))
                .when(!clip.favorite, |d| {
                    d.opacity(0.).group_hover(group.clone(), |s| s.opacity(1.))
                })
                .child(star_button(clip, cx)),
        )
        .when(upload.is_none(), |d| d.children(expiry_chip(clip, now)));
    let when = if timed {
        clip.sort_time().format("%-H:%M").to_string()
    } else {
        fmt_when(clip.sort_time(), now)
    };
    div()
        .id(("card", id as u64))
        .group(group)
        .w(px(width))
        .cursor_pointer()
        .child(
            // Il bordo della scelta sta fuori dalla miniatura.
            div()
                .m(px(-5.))
                .p(px(3.))
                .border_2()
                .border_color(if selected {
                    theme::bone()
                } else {
                    gpui::rgba(0x00000000)
                })
                .rounded(px(17.))
                .child(th),
        )
        .child(match editing {
            Some(input) => div()
                .mt(px(6.))
                .h(px(24.))
                .px(px(6.))
                .rounded(px(6.))
                .bg(theme::graphite())
                .border_1()
                .border_color(theme::bone())
                .child(input)
                .into_any_element(),
            None => div()
                .mt(px(8.))
                .flex()
                .items_center()
                .gap(px(7.))
                .text_size(px(14.))
                .line_height(px(20.))
                .child(badge(&clip.game, 15.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .child(display_title(clip)),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(px(13.))
                        .text_color(theme::muted())
                        .child(when),
                )
                .into_any_element(),
        })
        .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, window, cx| {
            this.click_card(id, ev.modifiers(), cx);
            if this.rename.as_ref().is_none_or(|r| r.id != id) {
                window.focus(&this.focus);
            }
            if ev.click_count() >= 2 {
                this.watch(id, window, cx);
            }
        }))
        .on_mouse_down(
            gpui::MouseButton::Right,
            cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                if !this.multi.contains(&id) {
                    this.click_card(id, gpui::Modifiers::default(), cx);
                }
                this.open_menu(id, ev.position, cx);
            }),
        )
        .into_any_element()
}

pub(super) fn quick(
    id: String,
    icon: &str,
    tip: &'static str,
    on_click: impl Fn(&gpui::ClickEvent, &mut gpui::Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    div()
        .id(SharedString::from(id))
        .size(px(30.))
        .rounded(px(8.))
        .bg(gpui::rgba(0x000000bb))
        .flex()
        .items_center()
        .justify_center()
        .child(
            svg()
                .path(theme::icon(icon))
                .size(px(15.))
                .text_color(gpui::white()),
        )
        .tooltip(super::shell::tip(tip))
        .on_click(on_click)
}
