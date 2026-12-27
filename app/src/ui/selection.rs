//! Selezione nella griglia: frecce per muoversi, Ctrl+clic e Maiusc+clic per
//! sceglierne più di una, barra in basso con le azioni sulle clip scelte.

use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{
    AnyElement, App, Context, FontWeight, InteractiveElement, IntoElement, KeyBinding, Modifiers,
    ParentElement, ScrollStrategy, StatefulInteractiveElement, Styled, Window, actions, div,
    prelude::FluentBuilder, px, svg,
};

use clipping_core::library::Clip;
use clipping_core::montage::{self, Piece};
use clipping_core::project::{Project, project_path};

use super::shell::{Page, Root};
use super::{Ui, theme};
use crate::ui_logic::{grid_step, id_range, toggle_id};

actions!(library, [SelLeft, SelRight, SelUp, SelDown, MakeMontage]);

/// Come le altre scorciatoie della libreria: fuori dai campi di testo.
const KEYS: &str = "Library && !TextInput && !HotkeyCapture && !Player && !Editor && !ExportSetup";

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("left", SelLeft, Some(KEYS)),
        KeyBinding::new("right", SelRight, Some(KEYS)),
        KeyBinding::new("up", SelUp, Some(KEYS)),
        KeyBinding::new("down", SelDown, Some(KEYS)),
        KeyBinding::new("m", MakeMontage, Some(KEYS)),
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

    pub(super) fn on_montage_key(
        &mut self,
        _: &MakeMontage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.page, Page::Home | Page::Library | Page::Uploaded)
            || self.upload_dlg.is_some()
            || self.props.is_some()
            || self.rename.is_some()
        {
            return;
        }
        if self.multi.len() < 2 {
            self.show_info(
                "Per un montaggio scegli almeno due clip: Ctrl+clic le aggiunge.".into(),
                cx,
            );
            return;
        }
        self.make_montage(window, cx);
    }

    /// Le clip scelte in fila, dalla più vecchia, in un progetto nuovo.
    fn make_montage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let ui = cx.global::<Ui>();
        let root = ui.root.clone();
        let mut clips: Vec<Clip> = ui
            .library
            .snapshot()
            .iter()
            .filter(|c| self.multi.contains(&c.id))
            .cloned()
            .collect();
        clips.sort_by_key(|c| (c.created, c.id));
        let pieces: Vec<Piece> = clips
            .iter()
            .filter(|c| c.duration_ms > 0 && c.path.exists())
            .map(|c| Piece {
                path: c.path.clone(),
                width: c.width,
                height: c.height,
                fps: c.fps,
                dur_us: c.duration_ms as i64 * 1000,
                audio_tracks: c.audio_tracks as usize,
            })
            .collect();
        if pieces.len() < 2 {
            self.show_error(
                "Per un montaggio servono almeno due clip ancora sul disco.".into(),
                cx,
            );
            return;
        }
        let root = montage::root_for(&pieces, &root);
        let name = montage::new_name(
            &root,
            chrono::Local::now().date_naive(),
            self.projects.removed_file(),
        );
        let file = project_path(&montage::montage_clip(&root, &name));
        if let Err(e) = Project::montage(&name, &pieces).save(&file) {
            self.show_error(format!("Montaggio non salvato: {e}"), cx);
            return;
        }
        self.menu = None;
        self.clear_multi(cx);
        self.projects_changed();
        self.open_montage(file, window, cx);
    }

    /// Barra in basso con il numero di clip scelte e le azioni.
    pub(super) fn render_selection_bar(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.many() {
            return None;
        }
        let n = self.multi.len();
        let ready = cx.global::<Ui>().fireshare_ready;
        let montage = n >= 2;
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
                .when(id == "sel-montage", |d| {
                    d.child(
                        svg()
                            .path(theme::icon("columns"))
                            .size(px(16.))
                            .flex_none()
                            .text_color(theme::graphite()),
                    )
                })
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
                        .when(montage, |d| {
                            d.child(
                                action("sel-montage", "Crea montaggio", "M", true)
                                    .bg(theme::bone())
                                    .text_color(theme::graphite())
                                    .hover(|s| s.opacity(0.9))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.make_montage(window, cx)
                                    })),
                            )
                        })
                        .when(ready, |d| {
                            d.child(
                                // Un solo tasto chiaro: il montaggio, se si può.
                                action("sel-upload", "Carica", "U", !montage)
                                    .when(!montage, |d| {
                                        d.bg(theme::bone())
                                            .text_color(theme::graphite())
                                            .hover(|s| s.opacity(0.9))
                                    })
                                    .when(montage, |d| {
                                        d.bg(theme::surf()).hover(|s| s.bg(theme::line()))
                                    })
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
