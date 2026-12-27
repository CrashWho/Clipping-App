//! Preferite (stella, tasto P) e clip in scadenza per la pulizia automatica.

use clipping_core::cleanup::expiry_label;
use clipping_core::library::{Clip, display_title};
use gpui::{
    App, Context, FontWeight, IntoElement, KeyBinding, ParentElement, Styled, Window, actions, div,
    px, svg,
};

use super::clips::List;
use super::menu::LIB_KEYS;
use super::notice::Action;
use super::shell::{Page, Root};
use super::{Ui, theme};
use crate::library::Job;
use crate::ui_logic::star_on;

actions!(library, [ToggleFavorite]);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("p", ToggleFavorite, Some(LIB_KEYS))]);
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
            let on = star_on(&stars);
            lib.send(Job::SetFavorite(ids.clone(), on));
            // Le clip che escono dall'elenco: la scelta passa a quella
            // accanto, e una stella tolta per sbaglio si rimette.
            if self.page == Page::Clips && !on && self.clips.list == List::Favorites {
                self.leave_clips(&ids);
                if let [id] = ids[..] {
                    let name = all
                        .iter()
                        .find(|c| c.id == id)
                        .map(display_title)
                        .unwrap_or_default();
                    self.show_undo(
                        format!("«{name}» tolta dalle preferite"),
                        Action::Restar(id),
                        cx,
                    );
                }
            } else if on && self.clips.grid && self.clips.expiring {
                self.leave_clips(&ids);
            }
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
        let ids = if self.many() {
            self.multi.clone()
        } else {
            self.target().into_iter().collect()
        };
        self.toggle_favorite(ids, cx);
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

/// Elenco vuoto. `narrowed`: c'è anche un gioco scelto o una ricerca.
pub(super) fn empty_text(list: List, narrowed: bool) -> &'static str {
    match list {
        List::Uploaded if !narrowed => "Nessuna clip caricata.",
        List::Favorites if !narrowed => "Nessuna preferita. Scegli una clip e premi P.",
        _ => "Nessuna clip trovata.",
    }
}
