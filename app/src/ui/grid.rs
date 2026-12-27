//! Tutte le clip in griglia, divise per giorno; in basso la clip scelta con
//! le sue azioni. Si disegnano solo le righe in vista.

use std::ops::Range;

use clipping_core::library::{Clip, Sort, display_title, fmt_day, fmt_duration, fmt_size};
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px, svg,
};

use super::card::{self, thumb};
use super::clips::{follow, scroll_to, scrolled};
use super::favorites::{empty_text, star_icon, star_tip};
use super::shell::{PAD, Root, TOP_H, UPDATE_H, kbd, tip, update_shown};
use super::{Ui, theme};
use crate::ui_logic::{FIRESHARE_MISSING, upload_label};

/// Spazio fra le colonne.
const GAP: f32 = 16.0;
/// Titolo di un giorno fra le righe.
const DAY_H: f32 = 44.0;
/// Riga fissa in alto: il giorno in vista e le pillole.
const HEAD_H: f32 = 40.0;
/// Barra in basso con la clip scelta.
const DOCK_H: f32 = 76.0;

/// Testo per una lista vuota.
pub fn empty(text: &'static str) -> impl IntoElement {
    div()
        .flex_1()
        .flex()
        .items_center()
        .justify_center()
        .text_color(theme::muted())
        .text_size(px(14.))
        .child(text)
}

/// Libreria vuota: anello del buffer, cosa fare e il tasto vero per salvare.
pub fn empty_library(root: &Root) -> impl IntoElement {
    let st = &root.buffer;
    let (title, body) = match (&st.game, st.paused) {
        (Some(g), false) => (
            format!("Pronto: {g}"),
            "Il buffer si sta riempiendo. Tra pochi secondi puoi salvare il primo momento."
                .to_string(),
        ),
        (_, true) => (
            "Buffer in pausa".to_string(),
            "Riprendilo in alto, poi apri un gioco: Clipping inizia a tenere gli ultimi momenti."
                .to_string(),
        ),
        (None, false) => (
            "Ancora nessuna clip".to_string(),
            "Apri un gioco a schermo intero o senza bordi: Clipping lo riconosce da solo \
             e inizia a tenere gli ultimi momenti."
                .to_string(),
        ),
    };
    div().flex_1().flex().items_center().justify_center().child(
        div()
            .w(px(520.))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(18.))
            .child(super::ring::dial(st, 96.))
            .child(
                div()
                    .mt(px(6.))
                    .font_family(theme::DISPLAY)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(32.))
                    .line_height(px(38.))
                    .child(title),
            )
            .child(
                div()
                    .text_center()
                    .text_size(px(15.))
                    .line_height(px(23.))
                    .text_color(theme::muted())
                    .child(body),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .text_size(px(15.))
                    .text_color(theme::muted())
                    .child("Per salvare premi")
                    .child(super::shell::kbd(&root.settings.cfg.hotkey, false))
                    .child("anche dentro il gioco"),
            )
            .child(
                div()
                    .mt(px(6.))
                    .text_color(theme::dim())
                    .child("Il tasto si cambia in Impostazioni → Salvataggio."),
            ),
    )
}

/// Titolo di un giorno: "Oggi", "3 clip, 320 MB".
fn day_head(title: String, clips: &[&Clip]) -> gpui::Div {
    let bytes: u64 = clips.iter().map(|c| c.size_bytes).sum();
    div()
        .flex()
        .items_center()
        .gap(px(10.))
        .child(
            div()
                .font_family(theme::DISPLAY)
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(18.))
                .line_height(px(26.))
                .child(title),
        )
        .child(div().text_color(theme::muted()).child(format!(
            "{} clip, {}",
            clips.len(),
            fmt_size(bytes)
        )))
}

pub fn render(
    root: &mut Root,
    list: &[&Clip],
    days: &[Range<usize>],
    cols: usize,
    window: &mut Window,
    cx: &mut Context<Root>,
) -> AnyElement {
    let today = chrono::Local::now().date_naive();
    let by_day = matches!(root.clips.sort, Sort::Newest | Sort::Oldest);
    let title = |d: &Range<usize>| {
        if by_day {
            fmt_day(list[d.start].sort_time().date(), today)
        } else {
            "Tutte".to_string()
        }
    };
    let width = super::shell::content_width(window);
    let card_w = ((width - GAP * (cols as f32 - 1.0)) / cols as f32).floor();
    let row_h = card::height(card_w);
    // Altezza di ogni riga: la prima di un giorno ha il titolo sopra. Quello
    // del primo giorno sta nella riga fissa.
    let rows = root.clips.rows.clone();
    let day_of = |r: &Range<usize>| days.iter().position(|d| d.contains(&r.start)).unwrap_or(0);
    let headed = |r: &Range<usize>| r.start > 0 && days[day_of(r)].start == r.start;
    let mut tops = Vec::with_capacity(rows.len());
    // Il bordo della scelta esce dalla miniatura.
    let mut total = 6.0;
    for r in &rows {
        tops.push(total);
        total += row_h + if headed(r) { DAY_H } else { 0.0 };
    }
    // Sotto resta il posto per le barre che galleggiano.
    total += 24.0;
    let view = f32::from(window.viewport_size().height)
        - TOP_H
        - HEAD_H
        - DOCK_H
        - if update_shown(root) { UPDATE_H } else { 0.0 };
    let mut at = scrolled(&root.clips.grid_scroll, true).clamp(0.0, (total - view).max(0.0));
    if std::mem::take(&mut root.clips.follow)
        && let Some(i) = list.iter().position(|c| Some(c.id) == root.clips.shown)
        && let Some(r) = rows.iter().position(|r| r.contains(&i))
    {
        let h = row_h + if headed(&rows[r]) { DAY_H } else { 0.0 };
        at = follow(at, view, total, tops[r] - 6.0, h + 6.0);
        scroll_to(&root.clips.grid_scroll, true, at);
    }

    // Il giorno della prima riga in vista resta in alto.
    let first = tops.partition_point(|t| *t <= at + 1.0).saturating_sub(1);
    let head = div()
        .flex_none()
        .h(px(HEAD_H))
        .px(px(PAD))
        .flex()
        .items_center()
        .gap(px(10.))
        .children(rows.get(first).map(|r| {
            let d = &days[day_of(r)];
            day_head(title(d), &list[d.clone()])
        }))
        .child(div().flex_1())
        .children(expiring_pill(root, list, cx))
        .child(root.sort_pill(cx));

    let body: AnyElement = if list.is_empty() {
        let narrowed = root.clips.game.is_some()
            || root.clips.expiring
            || !root.search_text(cx).trim().is_empty();
        empty(empty_text(root.clips.list, narrowed)).into_any_element()
    } else {
        let now = chrono::Local::now().naive_local();
        let hl = if root.multi.is_empty() {
            root.clips.shown.into_iter().collect()
        } else {
            root.multi.clone()
        };
        let mut inner = div().relative().flex_none().w_full().h(px(total));
        for (r, top) in rows.iter().zip(&tops) {
            if top + row_h + DAY_H < at || *top > at + view + row_h {
                continue;
            }
            let mut y = *top;
            if headed(r) {
                let d = &days[day_of(r)];
                inner = inner.child(
                    day_head(title(d), &list[d.clone()])
                        .absolute()
                        .left(px(PAD))
                        .top(px(y + 5.)),
                );
                y += DAY_H;
            }
            for (col, clip) in list[r.clone()].iter().enumerate() {
                let x = PAD + col as f32 * (card_w + GAP);
                inner = inner.child(
                    div()
                        .absolute()
                        .left(px(x))
                        .top(px(y))
                        .child(card::card(root, clip, card_w, by_day, &hl, now, cx)),
                );
            }
        }
        div()
            .id("grid")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&root.clips.grid_scroll)
            .child(inner)
            .into_any_element()
    };
    let shown = root
        .clips
        .shown
        .filter(|_| !root.many())
        .and_then(|id| list.iter().find(|c| c.id == id).copied());
    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(head)
        .child(body)
        .children(shown.map(|c| dock(c, cx)))
        // Con più clip scelte qui sopra galleggia la loro barra.
        .when(root.many(), |d| d.child(div().flex_none().h(px(DOCK_H))))
        .into_any_element()
}

/// "In scadenza, 4": mostra in griglia solo quelle dell'elenco aperto; c'è
/// solo se la pulizia ne ha.
pub(super) fn expiring_pill(
    root: &Root,
    list: &[&Clip],
    cx: &mut Context<Root>,
) -> Option<gpui::Stateful<gpui::Div>> {
    let n = list.iter().filter(|c| c.expires.is_some()).count();
    let on = root.clips.grid && root.clips.expiring;
    let ink = if on {
        theme::graphite()
    } else {
        theme::muted()
    };
    (n > 0 || on).then(|| {
        div()
            .id("expiring")
            .h(px(32.))
            .px(px(14.))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .rounded_full()
            .bg(if on { theme::bone() } else { theme::surf() })
            .text_color(ink)
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
            .when(!on, |d| d.hover(|s| s.text_color(theme::bone())))
            .child(
                svg()
                    .path(theme::icon("clock"))
                    .size(px(14.))
                    .text_color(ink),
            )
            .child(format!("In scadenza, {n}"))
            .tooltip(tip(
                "Eliminate presto dalla pulizia: con la stella le tieni",
            ))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.clips.expiring = !on;
                this.open_grid();
                this.clips.from_search = false;
                this.clips.from_home = false;
                this.clips.follow = true;
                cx.notify();
            }))
    })
}

/// La clip scelta, in basso: miniatura, dati e azioni.
fn dock(clip: &Clip, cx: &mut Context<Root>) -> impl IntoElement {
    let id = clip.id;
    let ui = cx.global::<Ui>();
    let upload = ui.uploads.states().get(&id).copied();
    let ready = ui.fireshare_ready;
    let act = |key: &'static str, icon: &str, text: &'static str, color: gpui::Rgba| {
        div()
            .id(key)
            .size(px(40.))
            .flex_none()
            .rounded_full()
            .bg(theme::raised())
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|s| s.bg(theme::line_strong()))
            .child(
                svg()
                    .path(theme::icon(icon))
                    .size(px(17.))
                    .text_color(color),
            )
            .tooltip(tip(text))
    };
    let send = if upload.is_some() {
        act("dock-up", "x", "Annulla caricamento", theme::bone())
            .on_click(cx.listener(move |_, _, _, cx| cx.global::<Ui>().uploads.cancel(id)))
    } else if let Some(url) = clip.uploaded_url.clone() {
        act("dock-up", "link", "Copia link", theme::bone()).on_click(cx.listener(
            move |this, _, _, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(url.clone()));
                this.show_info("Link copiato negli appunti.".into(), cx);
            },
        ))
    } else if ready {
        act(
            "dock-up",
            "upload",
            "Carica su Fireshare (U)",
            theme::bone(),
        )
        .on_click(cx.listener(move |this, _, _, cx| this.start_upload(id, cx)))
    } else {
        act("dock-up", "upload", FIRESHARE_MISSING, theme::dim()).cursor_default()
    };
    let sub = match upload {
        Some(st) => upload_label(st),
        None => format!(
            "{}, {}",
            fmt_duration(clip.duration_ms),
            fmt_size(clip.size_bytes)
        ),
    };
    div()
        .flex_none()
        .h(px(DOCK_H))
        .px(px(PAD))
        .border_t_1()
        .border_color(theme::line())
        .bg(theme::surf())
        .flex()
        .items_center()
        .gap(px(10.))
        .child(thumb(clip, ui.library.thumbs_dir(), 92.0, 52.0, 8.0))
        .child(
            div()
                .ml(px(4.))
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .truncate()
                        .text_size(px(14.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(display_title(clip)),
                )
                .child(div().text_color(theme::muted()).child(sub)),
        )
        .child(
            act(
                "dock-star",
                star_icon(clip.favorite),
                star_tip(clip.favorite),
                theme::bone(),
            )
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_favorite(vec![id], cx))),
        )
        .child(
            act("dock-edit", "edit", "Modifica (E)", theme::bone())
                .on_click(cx.listener(move |this, _, window, cx| this.open_editor(id, window, cx))),
        )
        .child(send)
        .child(
            act("dock-delete", "trash", "Elimina (Canc)", theme::danger())
                .on_click(cx.listener(move |this, _, _, cx| this.delete_clips(vec![id], cx))),
        )
        .child(
            div()
                .id("dock-watch")
                .ml(px(4.))
                .h(px(40.))
                .pl(px(18.))
                .pr(px(10.))
                .flex()
                .flex_none()
                .items_center()
                .gap(px(9.))
                .rounded_full()
                .bg(theme::bone())
                .text_color(theme::graphite())
                .font_weight(FontWeight::SEMIBOLD)
                .cursor_pointer()
                .hover(|s| s.opacity(0.9))
                .child(
                    svg()
                        .path(theme::icon("tri"))
                        .size(px(12.))
                        .text_color(theme::graphite()),
                )
                .child("Guarda")
                .child(kbd("Invio", true))
                .on_click(cx.listener(move |this, _, window, cx| this.watch(id, window, cx))),
        )
}
