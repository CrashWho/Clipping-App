//! Selezione nella griglia: frecce per muoversi, Ctrl+clic e Maiusc+clic per
//! sceglierne più di una, barra in basso con le azioni sulle clip scelte.

use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{
    AnyElement, App, Context, FontWeight, InteractiveElement, IntoElement, KeyBinding, Modifiers,
    ParentElement, ScrollStrategy, StatefulInteractiveElement, Styled, Window, actions, div,
    prelude::FluentBuilder, px,
};

use super::shell::{Page, Root};
use super::{Ui, theme};
use crate::ui_logic::{grid_step, id_range, toggle_id};

actions!(library, [SelLeft, SelRight, SelUp, SelDown]);

/// Come le altre scorciatoie della libreria: fuori dai campi di testo.
const KEYS: &str = "Library && !TextInput && !HotkeyCapture && !Player && !Editor";

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("left", SelLeft, Some(KEYS)),
        KeyBinding::new("right", SelRight, Some(KEYS)),
        KeyBinding::new("up", SelUp, Some(KEYS)),
        KeyBinding::new("down", SelDown, Some(KEYS)),
    ]);
}

impl Root {
    /// Clic su una card: semplice = una sola; Ctrl = aggiunge/toglie;
    /// Maiusc = tutte fra l'ultima scelta e questa.
    pub(super) fn click_card(&mut self, id: i64, m: Modifiers, cx: &mut Context<Self>) {
        if m.shift
            && let Some(a) = self.anchor
        {
            self.multi = id_range(&self.nav, a, id);
            self.selected = Some(id);
        } else if m.control || self.select_mode {
            if self.multi.is_empty()
                && let Some(s) = self.selected
                && s != id
            {
                self.multi.push(s);
            }
            toggle_id(&mut self.multi, id);
            self.selected = Some(id);
            self.anchor = Some(id);
            if self.multi.is_empty() {
                self.select_mode = false;
            }
        } else {
            self.multi.clear();
            self.selected = Some(id);
            self.anchor = Some(id);
        }
        if self.many() {
            self.selection_hint(cx);
        }
        cx.notify();
    }

    /// "Seleziona più clip" dal menu: da qui il clic semplice aggiunge.
    pub(super) fn start_select_mode(&mut self, id: i64, cx: &mut Context<Self>) {
        self.select_mode = true;
        if !self.multi.contains(&id) {
            self.multi.push(id);
        }
        self.selected = Some(id);
        self.anchor = Some(id);
        self.selection_hint(cx);
        cx.notify();
    }

    /// Una volta per sessione: come si sceglie senza il menu.
    fn selection_hint(&mut self, cx: &mut Context<Self>) {
        static SHOWN: AtomicBool = AtomicBool::new(false);
        if !SHOWN.swap(true, Ordering::Relaxed) {
            self.show_info(
                "Ctrl+clic aggiunge o toglie una clip, Maiusc+clic prende un intervallo.".into(),
                cx,
            );
        }
    }

    /// Clip evidenziate: quelle scelte, o la sola selezionata.
    pub(super) fn highlighted(&self) -> Vec<i64> {
        if self.multi.is_empty() {
            self.selected.into_iter().collect()
        } else {
            self.multi.clone()
        }
    }

    /// Più di una clip scelta (o modo selezione): le azioni valgono per tutte.
    pub(super) fn many(&self) -> bool {
        self.multi.len() > 1 || (self.select_mode && !self.multi.is_empty())
    }

    /// Toglie la scelta multipla. `true` se c'era.
    pub(super) fn clear_multi(&mut self, cx: &mut Context<Self>) -> bool {
        self.select_mode = false;
        if self.multi.is_empty() {
            return false;
        }
        self.multi.clear();
        cx.notify();
        true
    }

    fn step(&mut self, dx: i32, dy: i32, cx: &mut Context<Self>) {
        if self.menu.is_some() || self.upload_dlg.is_some() || self.rename.is_some() {
            return;
        }
        // La Home senza ricerca è una colonna, non una griglia: si parte dalla
        // clip in grande, che c'è anche senza averne scelta una.
        let home = self.page == Page::Home && self.search_text(cx).trim().is_empty();
        let from = if home {
            self.selected.or(self.nav.first().copied())
        } else {
            self.selected
        };
        let Some(id) = grid_step(&self.nav, self.nav_cols, from, dx, dy) else {
            return;
        };
        self.multi.clear();
        self.select_mode = false;
        self.selected = Some(id);
        self.anchor = Some(id);
        if let Some(i) = self.nav.iter().position(|x| *x == id) {
            if home {
                if let Some(row) = self.home_rows.get(i) {
                    self.home_scroll.scroll_to_item(*row);
                }
            } else {
                self.grid_scroll
                    .scroll_to_item(i / self.nav_cols.max(1), ScrollStrategy::Top);
            }
        }
        cx.notify();
    }

    pub(super) fn on_sel_left(&mut self, _: &SelLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.step(-1, 0, cx);
    }
    pub(super) fn on_sel_right(&mut self, _: &SelRight, _: &mut Window, cx: &mut Context<Self>) {
        self.step(1, 0, cx);
    }
    pub(super) fn on_sel_up(&mut self, _: &SelUp, _: &mut Window, cx: &mut Context<Self>) {
        self.step(0, -1, cx);
    }
    pub(super) fn on_sel_down(&mut self, _: &SelDown, _: &mut Window, cx: &mut Context<Self>) {
        self.step(0, 1, cx);
    }

    /// Carica tutte le clip scelte: stessa finestra dei tag, per tutte.
    pub(super) fn upload_many(&mut self, cx: &mut Context<Self>) {
        if !cx.global::<Ui>().fireshare_ready {
            self.show_error(crate::ui_logic::FIRESHARE_MISSING.into(), cx);
            return;
        }
        let busy = cx.global::<Ui>().uploads.states();
        let ids: Vec<i64> = self
            .multi
            .iter()
            .copied()
            .filter(|id| !busy.contains_key(id))
            .collect();
        if ids.is_empty() {
            return;
        }
        self.open_upload_dialog_for(ids, cx);
    }

    /// Barra in basso con il numero di clip scelte e le azioni.
    pub(super) fn render_selection_bar(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.many() {
            return None;
        }
        let n = self.multi.len();
        let ready = cx.global::<Ui>().fireshare_ready;
        let action = |id: &'static str, label: &'static str, key: &'static str, on_light: bool| {
            div()
                .id(id)
                .h(px(40.))
                .px(px(16.))
                .rounded_full()
                .flex()
                .items_center()
                .gap(px(8.))
                .cursor_pointer()
                .font_weight(FontWeight::MEDIUM)
                .child(label)
                .child(
                    div()
                        .font_family(theme::MONO)
                        .text_size(px(11.))
                        .when(on_light, |d| d.text_color(theme::graphite()).opacity(0.7))
                        .when(!on_light, |d| d.text_color(theme::dim()))
                        .child(key),
                )
        };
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
                        .id("sel-bar")
                        .occlude()
                        .h(px(52.))
                        .pl(px(20.))
                        .pr(px(6.))
                        .rounded_full()
                        .bg(theme::raised())
                        .border_1()
                        .border_color(theme::line_menu())
                        .shadow_lg()
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(div().mr(px(8.)).font_weight(FontWeight::SEMIBOLD).child(
                            if n == 1 {
                                "1 clip scelta".to_string()
                            } else {
                                format!("{n} clip scelte")
                            },
                        ))
                        .when(ready, |d| {
                            d.child(
                                action("sel-upload", "Carica", "U", true)
                                    .bg(theme::bone())
                                    .text_color(theme::graphite())
                                    .hover(|s| s.opacity(0.9))
                                    .on_click(cx.listener(|this, _, _, cx| this.upload_many(cx))),
                            )
                        })
                        .child(
                            action("sel-star", "Preferite", "P", false)
                                .bg(theme::surf())
                                .hover(|s| s.bg(theme::line()))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let ids = this.multi.clone();
                                    this.toggle_favorite(ids, cx);
                                })),
                        )
                        .child(
                            action("sel-delete", "Elimina", "Canc", false)
                                .bg(theme::surf())
                                .text_color(theme::danger())
                                .hover(|s| s.bg(theme::line()))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let ids = this.multi.clone();
                                    this.delete_clips(ids, cx);
                                    this.select_mode = false;
                                })),
                        )
                        .child(
                            action("sel-clear", "Deseleziona", "Esc", false)
                                .text_color(theme::muted())
                                .hover(|s| s.text_color(theme::bone()))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.clear_multi(cx);
                                })),
                        ),
                )
                .into_any_element(),
        )
    }
}
