//! Home: la clip scelta (all'inizio l'ultima) in grande e, accanto, l'elenco
//! delle più recenti diviso per giorno.

use clipping_core::library::{
    Clip, Filter, Sort, display_title, fmt_ago, fmt_day, fmt_duration, fmt_size, fmt_when_long,
    query,
};
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px, svg,
};

use super::card::{progress, quick, thumb};
use super::favorites::{expiry_chip, star_icon, star_mark, star_tip};
use super::grid;
use super::shell::{Page, Root, tip};
use super::{Ui, theme};
use crate::ui_logic::{HOME_GAP, audio_line, stage_width, upload_label};
use crate::upload::UploadState;

/// Clip nell'elenco accanto a quella grande.
const RECENT: usize = 10;
/// Altezza di titolo, tasti e numeri sotto la clip grande, spazi compresi.
const BELOW: f32 = 170.0;
/// Miniatura di una riga dell'elenco.
const ROW_THUMB: (f32, f32) = (112.0, 63.0);

pub fn render(root: &mut Root, window: &mut Window, cx: &mut Context<Root>) -> AnyElement {
    // Con una ricerca in corso la Home mostra i risultati su tutta la libreria.
    if !root.search_text(cx).trim().is_empty() {
        return grid::render(root, window, cx);
    }
    let all = cx.global::<Ui>().library.snapshot();
    let mut list = query(&all, &Filter::All, "", Sort::Newest);
    list.retain(|c| !root.is_pending_delete(c.id));
    let Some(latest) = list.first().copied() else {
        return grid::empty_library(root).into_any_element();
    };
    // In grande l'ultima clip, oppure quella cliccata.
    let shown = root
        .selected
        .and_then(|id| list.iter().find(|c| c.id == id).copied())
        .unwrap_or(latest);
    list.truncate(RECENT);
    root.nav = list.iter().map(|c| c.id).collect();
    root.nav_cols = 1;

    let width = super::shell::content_width(window);
    let height = f32::from(window.viewport_size().height) - super::shell::TOP_H;
    let side = stage_width(width, height, BELOW);
    let stage = stage(shown, side.unwrap_or(width), cx);
    let (rows, index) = queue_rows(&list, shown.id, root, cx);
    root.home_rows = index;
    let base = div()
        .id("home")
        .flex_1()
        .min_h_0()
        .flex()
        .px(px(super::shell::PAD))
        .pt(px(4.));
    match side {
        Some(w) => base
            .gap(px(HOME_GAP))
            .child(
                div()
                    .id("stage")
                    .w(px(w))
                    .flex_none()
                    .h_full()
                    .overflow_y_scroll()
                    .pb(px(20.))
                    .child(stage),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .id("queue")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&root.home_scroll)
                            .children(rows),
                    )
                    .child(see_all(cx)),
            )
            .into_any_element(),
        // Finestra stretta: una colonna sola che scorre tutta.
        None => {
            root.home_rows.clear();
            base.flex_col()
                .overflow_y_scroll()
                .child(stage)
                .child(div().flex_none().h(px(28.)))
                .children(rows)
                .child(see_all(cx))
                .into_any_element()
        }
    }
}

/// La clip scelta in grande, con titolo, tasti e numeri sotto.
fn stage(clip: &Clip, w: f32, cx: &mut Context<Root>) -> gpui::Div {
    let now = chrono::Local::now().naive_local();
    let ui = cx.global::<Ui>();
    let thumbs = ui.library.thumbs_dir().to_path_buf();
    let upload = ui.uploads.states().get(&clip.id).copied();
    let ready = ui.fireshare_ready;
    let h = (w * 9.0 / 16.0).round();
    let id = clip.id;
    let play = div()
        .id("hero-play")
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .flex()
        .items_end()
        .justify_start()
        .p(px(22.))
        .cursor_pointer()
        .child(
            div()
                .size(px(60.))
                .rounded_full()
                .bg(gpui::rgb(0xf2ece4))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    svg()
                        .path(theme::icon("tri"))
                        .size(px(20.))
                        .ml(px(3.))
                        .text_color(gpui::rgb(0x111216)),
                ),
        )
        .tooltip(tip("Riproduci"))
        .on_click(cx.listener(move |this, _, window, cx| this.open_player(id, false, window, cx)));
    let mbps = (clip.bitrate_kbps as f32 / 1000.0).round() as u32;
    div()
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(18.))
        .child(
            thumb(clip, &thumbs, w, h, 20.0)
                .when_some(upload, |d, st| d.child(progress(st, w)))
                .when(upload.is_none(), |d| d.children(expiry_chip(clip, now)))
                .child(play),
        )
        .child(
            div()
                .w(px(w))
                .flex_none()
                .flex()
                .gap(px(16.))
                .when(w < 560.0, |d| d.flex_col())
                .when(w >= 560.0, |d| d.items_center())
                .child(
                    div()
                        .when(w >= 560.0, |d| d.flex_1())
                        .min_w_0()
                        .child(
                            div()
                                .font_family(theme::DISPLAY)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(32.))
                                .line_height(px(38.))
                                .line_clamp(2)
                                .child(display_title(clip)),
                        )
                        .child(
                            div()
                                .mt(px(4.))
                                .text_size(px(15.))
                                .line_height(px(21.))
                                .text_color(theme::muted())
                                .child(when_line(clip, now)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .gap(px(8.))
                        .child(
                            div()
                                .id("hero-star")
                                .size(px(42.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .bg(theme::raised())
                                .cursor_pointer()
                                .hover(|s| s.bg(theme::line_strong()))
                                .child(
                                    svg()
                                        .path(theme::icon(star_icon(clip.favorite)))
                                        .size(px(17.))
                                        .text_color(theme::bone()),
                                )
                                .tooltip(tip(star_tip(clip.favorite)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_favorite(vec![id], cx)
                                })),
                        )
                        .child(hero_button("hero-edit", "edit", "Modifica").on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.open_editor(id, window, cx)
                            }),
                        ))
                        .child(share_button(clip, upload, ready, cx)),
                ),
        )
        .child(
            // Larghezza fissa: senza, in finestra stretta la riga spariva.
            div()
                .w(px(w))
                .flex_none()
                .flex()
                .flex_wrap()
                .gap(px(44.))
                .child(big_fact(fmt_duration(clip.duration_ms), "Durata".into()))
                .child(big_fact(
                    format!("{}p{}", clip.height, clip.fps),
                    format!("{}, {mbps} Mbps", crate::ui_logic::codec_label(&clip.codec)),
                ))
                .child(big_fact(fmt_size(clip.size_bytes), audio_line(clip))),
        )
}

/// "Salvata 3 minuti fa", dopo un giorno "16 dic alle 22:02". Con un titolo
/// scelto a mano davanti c'è il gioco.
fn when_line(clip: &Clip, now: chrono::NaiveDateTime) -> String {
    let (verb, at) = match clip.edited {
        Some(e) => ("modificata", e),
        None => ("salvata", clip.created),
    };
    let when = if (now - at).num_hours() < 24 {
        format!("{verb} {}", fmt_ago(at, now))
    } else {
        fmt_when_long(at)
    };
    if display_title(clip) != clip.game {
        return format!("{}, {when}", clip.game);
    }
    let mut c = when.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

/// Righe dell'elenco, con il giorno sopra ogni gruppo, e la posizione di ogni
/// clip fra le righe (per portarla in vista con le frecce).
fn queue_rows(
    list: &[&Clip],
    shown: i64,
    root: &Root,
    cx: &mut Context<Root>,
) -> (Vec<AnyElement>, Vec<usize>) {
    let today = chrono::Local::now().date_naive();
    let mut hl = root.highlighted();
    if root.multi.is_empty() {
        hl = vec![shown];
    }
    let (mut rows, mut index) = (Vec::new(), Vec::new());
    let mut day = None;
    for clip in list {
        let d = clip.created.date();
        if day != Some(d) {
            rows.push(
                div()
                    .flex_none()
                    .when(day.is_some(), |h| h.pt(px(20.)))
                    .pb(px(6.))
                    .px(px(8.))
                    .text_size(px(14.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::muted())
                    .child(fmt_day(d, today))
                    .into_any_element(),
            );
            day = Some(d);
        }
        index.push(rows.len());
        rows.push(queue_row(clip, hl.contains(&clip.id), root, cx));
    }
    (rows, index)
}

/// Una clip dell'elenco: clic = in grande, doppio clic = player, tasto destro
/// = menu, come le card della Libreria.
fn queue_row(clip: &Clip, on: bool, root: &Root, cx: &mut Context<Root>) -> AnyElement {
    let id = clip.id;
    let ui = cx.global::<Ui>();
    let thumbs = ui.library.thumbs_dir().to_path_buf();
    let upload = ui.uploads.states().get(&id).copied();
    let (tw, th) = ROW_THUMB;
    let title = display_title(clip);
    let time = clip.created.format("%-H:%M");
    let sub = if let Some(st) = upload {
        upload_label(st)
    } else if clip.uploaded_url.is_some() {
        format!("{time}, caricata")
    } else if let Some(at) = clip.expires {
        let now = chrono::Local::now().naive_local();
        clipping_core::cleanup::expiry_label(at, now)
    } else if title != clip.game {
        format!("{time}, {}", clip.game)
    } else {
        format!("{time}, durata {}", fmt_duration(clip.duration_ms))
    };
    let editing = root
        .rename
        .as_ref()
        .filter(|r| r.id == id)
        .map(|r| r.input.clone());
    let group: SharedString = format!("queue-{id}").into();
    div()
        .id(("queue-row", id as u64))
        .relative()
        .group(group.clone())
        .flex_none()
        .w_full()
        .p(px(8.))
        .rounded(px(14.))
        .flex()
        .items_center()
        .gap(px(14.))
        .cursor_pointer()
        .when(on, |d| d.bg(theme::raised()))
        .when(!on, |d| d.hover(|s| s.bg(theme::surf())))
        .child(thumb(clip, &thumbs, tw, th, 9.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(match editing {
                    Some(input) => div()
                        .h(px(22.))
                        .px(px(6.))
                        .rounded(px(6.))
                        .bg(theme::graphite())
                        .border_1()
                        .border_color(theme::bone())
                        .child(input)
                        .into_any_element(),
                    None => div()
                        .w_full()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(15.))
                                .line_height(px(22.))
                                .font_weight(FontWeight::MEDIUM)
                                .child(title),
                        )
                        .child(star_mark(clip.favorite))
                        .into_any_element(),
                })
                .child(
                    div()
                        .w_full()
                        .truncate()
                        .text_size(px(14.))
                        .line_height(px(20.))
                        .text_color(theme::muted())
                        .child(sub),
                ),
        )
        .child(
            div()
                .absolute()
                .right(px(8.))
                .top(px(24.))
                .opacity(0.)
                .group_hover(group, |s| s.opacity(1.))
                .child(quick(
                    format!("queue-more-{id}"),
                    "more",
                    "Altre azioni",
                    cx.listener(move |this, ev: &gpui::ClickEvent, _, cx| {
                        this.open_menu(id, ev.position(), cx);
                        cx.stop_propagation();
                    }),
                )),
        )
        .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, window, cx| {
            this.click_card(id, ev.modifiers(), cx);
            if this.rename.as_ref().is_none_or(|r| r.id != id) {
                window.focus(&this.focus);
            }
            if ev.click_count() >= 2 {
                this.open_player(id, false, window, cx);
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

/// "Vedi tutte le clip", fisso sotto l'elenco: porta alla Libreria.
fn see_all(cx: &mut Context<Root>) -> impl IntoElement {
    div()
        .id("see-all")
        .flex_none()
        .px(px(8.))
        .pt(px(12.))
        .pb(px(24.))
        .text_size(px(15.))
        .line_height(px(21.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(|s| s.text_color(theme::muted()))
        .child("Vedi tutte le clip")
        .on_click(cx.listener(|this, _, _, cx| this.go(Page::Library, cx)))
}

/// Numero grande con una riga sotto (Durata, codec, tracce).
fn big_fact(value: String, label: String) -> impl IntoElement {
    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .child(
            div()
                .font_family(theme::DISPLAY)
                .font_weight(FontWeight::MEDIUM)
                .text_size(px(28.))
                .line_height(px(30.))
                .child(value),
        )
        .child(
            div()
                .text_size(px(13.))
                .text_color(theme::muted())
                .child(label),
        )
}

/// Tasto principale dell'hero: carica, stato dell'upload o copia link.
fn share_button(
    clip: &Clip,
    upload: Option<UploadState>,
    ready: bool,
    cx: &mut Context<Root>,
) -> AnyElement {
    let id = clip.id;
    if let Some(st) = upload {
        return hero_button("hero-up", "x", "Annulla")
            .child(div().text_color(theme::muted()).child(upload_label(st)))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.global::<Ui>().uploads.cancel(id);
            }))
            .into_any_element();
    }
    if let Some(url) = clip.uploaded_url.clone() {
        return primary("hero-link", "link", "Copia link")
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(url.clone()));
                this.show_info("Link copiato negli appunti.".into(), cx);
            }))
            .into_any_element();
    }
    if !ready {
        return div()
            .id("hero-up-off")
            .child(disabled("upload", "Carica su Fireshare"))
            .tooltip(tip(
                "Aggiungi indirizzo e token di Fireshare nelle impostazioni",
            ))
            .into_any_element();
    }
    primary("hero-up", "upload", "Carica su Fireshare")
        .on_click(cx.listener(move |this, _, _, cx| this.start_upload(id, cx)))
        .into_any_element()
}

/// Tasto pieno avorio (l'arancio resta solo per il salvataggio).
fn primary(id: &'static str, icon: &str, label: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(42.))
        .px(px(20.))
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
                .size(px(16.))
                .text_color(theme::graphite()),
        )
        .child(label)
}

pub(super) fn fact(label: &'static str, value: String, mono: bool) -> impl IntoElement {
    let v = div().text_color(theme::bone()).child(value);
    let v = if mono {
        v.font_family(theme::MONO).text_size(px(12.5))
    } else {
        v
    };
    div()
        .flex()
        .gap(px(16.))
        .child(div().w(px(56.)).text_color(theme::dim()).child(label))
        .child(v)
}

/// Tasto secondario dell'hero.
fn hero_button(id: &'static str, icon: &str, label: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(42.))
        .px(px(20.))
        .flex()
        .items_center()
        .gap(px(8.))
        .rounded_full()
        .bg(theme::raised())
        .text_color(theme::bone())
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(|s| s.bg(theme::line_strong()))
        .child(
            svg()
                .path(theme::icon(icon))
                .size(px(16.))
                .text_color(theme::muted()),
        )
        .child(label)
}

/// Aspetto di un tasto spento.
fn disabled(icon: &str, label: &'static str) -> gpui::Div {
    div()
        .h(px(42.))
        .px(px(20.))
        .flex()
        .items_center()
        .gap(px(8.))
        .rounded_full()
        .bg(theme::surf())
        .text_color(theme::dim())
        .font_weight(FontWeight::MEDIUM)
        .child(
            svg()
                .path(theme::icon(icon))
                .size(px(16.))
                .text_color(theme::dim()),
        )
        .child(label)
}
