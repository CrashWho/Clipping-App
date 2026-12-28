//! Preferite (stella, tasto P) e clip in scadenza per la pulizia automatica.

use clipping_core::cleanup::expiry_label;
use clipping_core::library::{Clip, Filter};
use gpui::{
    AnyElement, App, Context, FontWeight, InteractiveElement, IntoElement, KeyBinding,
    ParentElement, StatefulInteractiveElement, Styled, Window, actions, div,
    prelude::FluentBuilder, px, svg,
};

use super::menu::LIB_KEYS;
use super::shell::{Page, Root};
use super::{Ui, theme};
use crate::library::Job;
use crate::ui_logic::star_on;

actions!(library, [ToggleFavorite]);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("p", ToggleFavorite, Some(LIB_KEYS)),
        KeyBinding::new("p", ToggleFavorite, Some("Player")),
    ]);
}

pub(super) fn star_icon(on: bool) -> &'static str {
    if on { "star-on" } else { "star" }
}

pub(super) fn star_tip(on: bool) -> &'static str {
    if on {
        "Togli dalle preferite (P)"
    } else {
        "Aggiungi alle preferite (P)"
    }
}

/// "Eliminata tra 5 giorni" in alto a sinistra sulla miniatura.
pub(super) fn expiry_chip(clip: &Clip, now: chrono::NaiveDateTime) -> Option<impl IntoElement> {
    let at = clip.expires?;
    Some(
        div()
            .absolute()
            .left(px(8.))
            .top(px(8.))
            .flex()
            .items_center()
            .gap(px(5.))
            .pl(px(7.))
            .pr(px(9.))
            .py(px(2.))
            .rounded_full()
            .bg(gpui::rgba(0x000000aa))
            .text_color(gpui::white())
            .text_size(px(11.))
            .font_weight(FontWeight::SEMIBOLD)
            .child(
                svg()
                    .path(theme::icon("clock"))
                    .size(px(12.))
                    .text_color(gpui::white()),
            )
            .child(expiry_label(at, now)),
    )
}

impl Root {
    /// Mette o toglie la stella a tutte: miste = tutte preferite.
    pub(super) fn toggle_favorite(&mut self, ids: Vec<i64>, cx: &mut Context<Self>) {
        let lib = &cx.global::<Ui>().library;
        let all = lib.snapshot();
        let stars: Vec<bool> = all
            .iter()
            .filter(|c| ids.contains(&c.id))
            .map(|c| c.favorite)
            .collect();
        if !stars.is_empty() {
            lib.send(Job::SetFavorite(ids, star_on(&stars)));
        }
    }

    pub(super) fn on_favorite_key(
        &mut self,
        _: &ToggleFavorite,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.upload_dlg.is_some() || self.props.is_some() {
            return;
        }
        let ids = match (&self.page, &self.player) {
            (Page::Player, Some(p)) => vec![p.id],
            (Page::Home | Page::Library | Page::Uploaded, _) if self.many() => self.multi.clone(),
            (Page::Home | Page::Library | Page::Uploaded, _) => self.selected.into_iter().collect(),
            _ => return,
        };
        self.toggle_favorite(ids, cx);
    }

    /// Clip in scadenza da segnalare in fondo alla Libreria.
    pub(super) fn expiring_shown(&self, cx: &App) -> usize {
        if self.page != Page::Library || self.many() || self.lib_filter == Filter::Expiring {
            return 0;
        }
        cx.global::<Ui>()
            .library
            .snapshot()
            .iter()
            .filter(|c| c.expires.is_some() && !self.is_pending_delete(c.id))
            .count()
    }

    /// Barra "3 clip in scadenza. Con la stella le tieni."
    pub(super) fn render_expiring_bar(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let n = self.expiring_shown(cx);
        if n == 0 {
            return None;
        }
        Some(
            div()
                .absolute()
                .bottom(px(28.))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .id("expiring-bar")
                        .occlude()
                        .h(px(52.))
                        .pl(px(18.))
                        .pr(px(6.))
                        .rounded_full()
                        .bg(theme::raised())
                        .border_1()
                        .border_color(theme::line_menu())
                        .shadow_lg()
                        .flex()
                        .items_center()
                        .gap(px(12.))
                        .child(
                            svg()
                                .path(theme::icon("clock"))
                                .size(px(16.))
                                .text_color(theme::bone()),
                        )
                        .child(
                            div()
                                .flex()
                                .gap(px(5.))
                                .child(
                                    div()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(format!("{n} clip in scadenza.")),
                                )
                                .child(div().text_color(theme::muted()).child(if n == 1 {
                                    "Con la stella la tieni."
                                } else {
                                    "Con la stella le tieni."
                                })),
                        )
                        .child(
                            div()
                                .id("expiring-show")
                                .h(px(40.))
                                .px(px(16.))
                                .rounded_full()
                                .flex()
                                .items_center()
                                .cursor_pointer()
                                .bg(theme::bone())
                                .text_color(theme::graphite())
                                .font_weight(FontWeight::SEMIBOLD)
                                .hover(|s| s.opacity(0.9))
                                .child("Mostra")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.lib_filter = Filter::Expiring;
                                    cx.notify();
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    /// Pulizia ferma: lo si dice una volta per motivo.
    pub(super) fn check_cleanup(&mut self, cx: &mut Context<Self>) {
        let problem = cx.global::<Ui>().library.cleanup().problem;
        if problem != self.cleanup_problem {
            self.cleanup_problem = problem.clone();
            if let Some(p) = problem {
                self.show_error(p, cx);
            }
        }
    }
}

/// Stella nell'angolo della miniatura: sempre visibile se accesa.
pub(super) fn star_button(clip: &Clip, cx: &mut Context<Root>) -> impl IntoElement {
    let id = clip.id;
    super::card::quick(
        format!("star-{id}"),
        star_icon(clip.favorite),
        star_tip(clip.favorite),
        cx.listener(move |this, _, _, cx| {
            this.toggle_favorite(vec![id], cx);
            cx.stop_propagation();
        }),
    )
}

/// Vuota: dipende dal filtro scelto.
pub(super) fn empty_text(filter: &Filter, searching: bool) -> &'static str {
    match filter {
        Filter::Uploaded if !searching => "Nessuna clip caricata.",
        Filter::Favorites if !searching => "Nessuna preferita. Scegli una clip e premi P.",
        _ => "Nessuna clip trovata.",
    }
}

/// Stella piccola accanto al titolo (elenco della Home).
pub(super) fn star_mark(on: bool) -> impl IntoElement {
    div().when(on, |d| {
        d.flex_none().child(
            svg()
                .path(theme::icon("star-on"))
                .size(px(13.))
                .text_color(theme::bone()),
        )
    })
}
