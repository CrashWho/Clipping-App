//! Griglia delle clip: pagine Libreria, Caricate e Gioco, virtualizzata per righe.

use clipping_core::library::{Clip, Filter, fmt_size, games, query};
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px, svg, uniform_list,
};

use super::card::{self, PAD};
use super::favorites::empty_text;
use super::menu::Renaming;
use super::shell::{Page, Root, badge};
use super::{Ui, theme};
use crate::ui_logic::columns;

/// Spazio orizzontale fra le card, oltre al loro padding.
const GAP: f32 = 2.0;

/// Colonne e larghezza delle card per un contenuto largo `width`.
pub fn layout(width: f32) -> (usize, f32) {
    let cols = columns(width);
    let w = (width + PAD * 2.0 - GAP * (cols as f32 - 1.0)) / cols as f32;
    (cols, w.floor())
}

/// Una riga di card.
pub fn row(
    clips: &[&Clip],
    card_w: f32,
    highlighted: &[i64],
    rename: Option<&Renaming>,
    cx: &mut Context<Root>,
) -> AnyElement {
    let now = chrono::Local::now().naive_local();
    let ui = cx.global::<Ui>();
    let thumbs = ui.library.thumbs_dir().to_path_buf();
    let uploads = ui.uploads.states();
    let mut r = div().flex().gap(px(GAP));
    for c in clips {
        let editing = rename.filter(|r| r.id == c.id).map(|r| r.input.clone());
        r = r.child(card::card(
            c,
            card_w,
            highlighted.contains(&c.id),
            editing,
            now,
            &thumbs,
            uploads.get(&c.id).copied(),
            cx,
        ));
    }
    r.into_any_element()
}

/// Intestazione di sezione: titolo, "48 clip, 3,9 GB" e filtri opzionali.
pub fn rowhead(title: &str, clips: &[&Clip]) -> gpui::Div {
    let bytes: u64 = clips.iter().map(|c| c.size_bytes).sum();
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(12.))
        .child(
            div()
                .mr(px(6.))
                .font_family(theme::DISPLAY)
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(22.))
                .child(title.to_string()),
        )
        .child(
            div()
                .text_size(px(14.))
                .text_color(theme::dim())
                .child(format!("{} clip, {}", clips.len(), fmt_size(bytes))),
        )
}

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
                    .child("Il tasto si cambia in Impostazioni → Tasto e notifiche."),
            ),
    )
}

/// Pagine Libreria e Caricate.
pub fn render(root: &mut Root, window: &mut Window, cx: &mut Context<Root>) -> AnyElement {
    let all = cx.global::<Ui>().library.snapshot();
    // Tenute tutte: la pillola "In scadenza" non c'è più.
    if root.lib_filter == Filter::Expiring && all.iter().all(|c| c.expires.is_none()) {
        root.lib_filter = Filter::All;
    }
    let filter = root.filter();
    let search = root.search_text(cx);
    let mut list = query(&all, &filter, &search, root.sort);
    list.retain(|c| !root.is_pending_delete(c.id));
    root.nav = list.iter().map(|c| c.id).collect();
    let title = match &root.page {
        Page::Uploaded => "Caricate".to_string(),
        _ => "Libreria".to_string(),
    };
    let mut head = rowhead(&title, &list);
    if root.page == Page::Library && !all.is_empty() {
        // Spazio elastico e non `ml_auto`: col margine automatico il layout perde
        // i gap della riga e l'ordine finiva attaccato ai filtri.
        head = head.child(div().flex_1()).child(chips(root, &all, cx));
    } else {
        head = head.child(div().flex_1());
    }
    head = head.child(root.sort_pill(cx));
    let width = super::shell::content_width(window);
    let (cols, card_w) = layout(width);
    root.nav_cols = cols;
    let n = list.len();
    let rows = n.div_ceil(cols);
    let body: AnyElement = if all.is_empty() {
        empty_library(root).into_any_element()
    } else if n == 0 {
        empty(empty_text(&filter, !search.is_empty())).into_any_element()
    } else {
        uniform_list(
            "grid",
            rows,
            cx.processor(
                move |this: &mut Root, range: std::ops::Range<usize>, _, cx| {
                    let all = cx.global::<Ui>().library.snapshot();
                    let search = this.search_text(cx);
                    let mut list = query(&all, &this.filter(), &search, this.sort);
                    list.retain(|c| !this.is_pending_delete(c.id));
                    let hl = this.highlighted();
                    range
                        .map(|r| {
                            let end = ((r + 1) * cols).min(list.len());
                            let start = (r * cols).min(end);
                            row(&list[start..end], card_w, &hl, this.rename.as_ref(), cx)
                        })
                        .collect::<Vec<_>>()
                },
            ),
        )
        .track_scroll(root.grid_scroll.clone())
        // Le miniature si allineano al titolo: il padding delle card sta fuori.
        .mx(px(-PAD))
        .flex_1()
        .into_any_element()
    };
    div()
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .gap(px(18.))
        .px(px(super::shell::PAD))
        .pt(px(12.))
        .child(head)
        .child(body)
        .into_any_element()
}

/// Pillole filtro: "Tutti", preferite, in scadenza (se ce ne sono), giochi.
fn chips(root: &Root, all: &[Clip], cx: &mut Context<Root>) -> impl IntoElement {
    let mut row = div().flex().flex_wrap().gap(px(6.)).child(chip(
        "chip-all".into(),
        None,
        "Tutti".into(),
        root.lib_filter == Filter::All,
        pick(Filter::All, cx),
    ));
    let expiring = all.iter().any(|c| c.expires.is_some());
    for (id, icon, label, f, show) in [
        ("chip-fav", "star", "Preferite", Filter::Favorites, true),
        (
            "chip-exp",
            "clock",
            "In scadenza",
            Filter::Expiring,
            expiring,
        ),
    ] {
        if show {
            let on = root.lib_filter == f;
            let icon = svg()
                .path(theme::icon(icon))
                .size(px(14.))
                .flex_none()
                .text_color(if on {
                    theme::graphite()
                } else {
                    theme::muted()
                });
            row = row.child(chip(
                id.into(),
                Some(icon.into_any_element()),
                label.into(),
                on,
                pick(f, cx),
            ));
        }
    }
    for (g, _) in games(all) {
        let f = Filter::Game(g.clone());
        row = row.child(chip(
            format!("chip-{g}").into(),
            Some(badge(&g, 18.)),
            g.into(),
            root.lib_filter == f,
            pick(f, cx),
        ));
    }
    row
}

/// Clic su una pillola: sceglie il filtro.
fn pick(
    f: Filter,
    cx: &mut Context<Root>,
) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static {
    cx.listener(move |this, _, _, cx| {
        this.lib_filter = f.clone();
        cx.notify();
    })
}

fn chip(
    id: SharedString,
    icon: Option<AnyElement>,
    label: SharedString,
    on: bool,
    click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .h(px(30.))
        .flex()
        .items_center()
        .gap(px(8.))
        .pl(px(if icon.is_some() { 8. } else { 12. }))
        .pr(px(12.))
        .rounded_full()
        .text_size(px(13.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .when(on, |d| d.bg(theme::bone()).text_color(theme::graphite()))
        .when(!on, |d| {
            d.bg(theme::surf())
                .text_color(theme::muted())
                .hover(|s| s.text_color(theme::bone()))
        })
        .children(icon)
        .child(label)
        .on_click(click)
}
