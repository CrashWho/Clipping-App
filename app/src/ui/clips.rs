//! Elenco delle clip mostrato: scelto dal menu (Clip, Preferite, Caricate),
//! dal gioco e dalla ricerca. Si guarda una clip alla volta con la striscia
//! sotto (`stage`) o tutte insieme (`grid`).

use clipping_core::library::{Clip, Filter, Sort, games, query};
use gpui::{
    AnyElement, App, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    ScrollHandle, StatefulInteractiveElement, Styled, Window, deferred, div, point,
    prelude::FluentBuilder, px, svg,
};

use super::shell::{Page, Root, badge};
use super::{Ui, grid, stage, theme};
use crate::ui_logic::{columns, grid_rows, groups, step_in_rows};

/// Voce del menu che filtra le clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum List {
    All,
    Favorites,
    Uploaded,
}

/// Cosa si vede nella pagina Clip.
pub(super) struct ClipsView {
    pub list: List,
    /// Solo questo gioco (vale anche per i progetti).
    pub game: Option<String>,
    pub game_open: bool,
    /// Solo le clip in scadenza (pillola della griglia).
    pub expiring: bool,
    pub sort: Sort,
    /// Tutte in griglia invece di una alla volta.
    pub grid: bool,
    /// Griglia aperta dalla ricerca: si chiude svuotandola.
    pub from_search: bool,
    /// La ricerca è partita dalla Home: svuotandola si torna lì.
    pub from_home: bool,
    /// Clip mostrate, nell'ordine: per frecce e Maiusc+clic.
    pub nav: Vec<i64>,
    /// Righe della griglia; nella striscia una sola.
    pub rows: Vec<std::ops::Range<usize>>,
    /// Clip in primo piano: la scelta, o la prima dell'elenco.
    pub shown: Option<i64>,
    /// La prossima volta si porta in vista la clip in primo piano.
    pub follow: bool,
    pub strip_scroll: ScrollHandle,
    pub grid_scroll: ScrollHandle,
    pub home_scroll: ScrollHandle,
}

impl Default for ClipsView {
    fn default() -> Self {
        ClipsView {
            list: List::All,
            game: None,
            game_open: false,
            expiring: false,
            sort: Sort::Newest,
            grid: false,
            from_search: false,
            from_home: false,
            nav: Vec::new(),
            rows: Vec::new(),
            shown: None,
            follow: false,
            strip_scroll: ScrollHandle::new(),
            grid_scroll: ScrollHandle::new(),
            home_scroll: ScrollHandle::new(),
        }
    }
}

/// Scorrimento fino a `at` se l'intervallo `start..start + len` non si vede.
pub(super) fn follow(at: f32, view: f32, total: f32, start: f32, len: f32) -> f32 {
    let max = (total - view).max(0.0);
    let at = if start < at {
        start
    } else if start + len > at + view {
        start + len - view
    } else {
        at
    };
    at.clamp(0.0, max)
}

impl Root {
    /// Pagine dove i tasti agiscono sulla clip in primo piano.
    pub(super) fn on_clips(&self) -> bool {
        matches!(self.page, Page::Home | Page::Clips)
    }

    /// Una clip in grande, nella Home o nella pagina Clip.
    pub(super) fn on_stage(&self) -> bool {
        self.page == Page::Home || (self.page == Page::Clips && !self.clips.grid)
    }

    /// Tutte in griglia, anche partendo dalla Home.
    pub(super) fn open_grid(&mut self) {
        self.page = Page::Clips;
        self.clips.grid = true;
    }

    /// Le clip da mostrare, filtrate e in ordine.
    pub(super) fn clip_list<'a>(&self, all: &'a [Clip], cx: &App) -> Vec<&'a Clip> {
        let v = &self.clips;
        let filter = match v.list {
            List::All => Filter::All,
            List::Favorites => Filter::Favorites,
            List::Uploaded => Filter::Uploaded,
        };
        // La Home parte sempre dall'ultima clip.
        let sort = if self.page == Page::Home {
            Sort::Newest
        } else {
            v.sort
        };
        let mut out = query(all, &filter, &self.search_text(cx), sort);
        let expiring = v.grid && v.expiring;
        out.retain(|c| {
            v.game.as_ref().is_none_or(|g| *g == c.game)
                && (!expiring || c.expires.is_some())
                && !self.is_pending_delete(c.id)
        });
        out
    }

    /// Voce del menu. Sulla voce già aperta si torna alla clip in grande.
    pub(super) fn go_list(&mut self, list: List, cx: &mut Context<Self>) {
        if self.page == Page::Clips && self.clips.list == list {
            self.clips.grid = false;
        }
        self.clips.list = list;
        self.clips.expiring = false;
        self.clips.follow = true;
        self.go(Page::Clips, cx);
    }

    /// Home, sull'ultima clip. Lascia perdere ricerca ed elenco scelti prima.
    pub(super) fn go_home(&mut self, cx: &mut Context<Self>) {
        self.search.update(cx, |t, cx| t.replace_text("", cx));
        self.selected = None;
        self.anchor = None;
        self.reset_marks();
        self.home_view();
        self.go(Page::Home, cx);
    }

    fn home_view(&mut self) {
        self.clips.list = List::All;
        self.clips.expiring = false;
        self.clips.grid = false;
        self.clips.from_search = false;
        self.clips.follow = true;
    }

    /// Clip in grande, con la striscia sotto.
    pub(super) fn show_stage(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_multi(cx);
        self.selected = Some(id);
        self.anchor = Some(id);
        self.clips.grid = false;
        self.clips.from_home = false;
        self.clips.follow = true;
        self.page = Page::Clips;
        self.focus.focus(window);
        cx.notify();
    }

    pub(super) fn show_grid(&mut self, cx: &mut Context<Self>) {
        self.open_grid();
        self.clips.from_search = false;
        self.clips.from_home = false;
        self.clips.follow = true;
        cx.notify();
    }

    /// Testo cercato cambiato: i risultati si vedono in griglia. I progetti
    /// hanno la loro ricerca.
    pub(super) fn search_changed(&mut self, cx: &mut Context<Self>) {
        let empty = self.search_text(cx).trim().is_empty();
        if empty && self.clips.from_search {
            // Con più clip scelte si resta in griglia: lì si vede quali.
            if self.clips.from_home && self.clips.grid && !self.many() {
                self.home_view();
                self.go(Page::Home, cx);
            }
            self.clips.grid = self.many();
            self.clips.from_search = false;
            self.clips.from_home = false;
        } else if !empty && !matches!(self.page, Page::Projects | Page::Editor) {
            if self.page != Page::Clips {
                let home = self.page == Page::Home;
                self.go(Page::Clips, cx);
                self.clips.from_home = home;
            }
            if !self.clips.grid {
                self.clips.grid = true;
                self.clips.from_search = true;
            }
        }
        self.clips.follow = true;
        cx.notify();
    }

    /// Clip dopo una freccia.
    pub(super) fn step(&mut self, dx: i32, dy: i32, cx: &mut Context<Self>) {
        if !self.on_clips()
            || self.menu.is_some()
            || self.props.is_some()
            || self.upload_dlg.is_some()
            || self.rename.is_some()
        {
            return;
        }
        let v = &self.clips;
        let Some(cur) = v.shown.and_then(|id| v.nav.iter().position(|x| *x == id)) else {
            return;
        };
        let id = v.nav[step_in_rows(&v.rows, cur, dx, dy)];
        self.multi.clear();
        self.select_mode = false;
        self.selected = Some(id);
        self.anchor = Some(id);
        self.clips.follow = true;
        cx.notify();
    }

    pub(super) fn render_clips(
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
        // Tenute tutte: la pillola "In scadenza" non c'è più.
        if self.clips.expiring && all.iter().all(|c| c.expires.is_none()) {
            self.clips.expiring = false;
        }
        let list = self.clip_list(&all, cx);
        self.clips.nav = list.iter().map(|c| c.id).collect();
        self.clips.shown = self
            .selected
            .filter(|id| self.clips.nav.contains(id))
            .or(self.clips.nav.first().copied());
        // Un titolo che si stava scrivendo su una clip che non si vede più:
        // il campo è sparito, quindi si lascia perdere.
        if self.rename.as_ref().is_some_and(|r| {
            if self.clips.grid {
                !self.clips.nav.contains(&r.id)
            } else {
                self.clips.shown != Some(r.id)
            }
        }) {
            self.end_rename(window, cx);
        }
        // Per giorno solo se l'ordine è nel tempo.
        let days = if matches!(self.clips.sort, Sort::Newest | Sort::Oldest) {
            let days: Vec<_> = list.iter().map(|c| c.sort_time().date()).collect();
            groups(&days)
        } else {
            groups(&vec![(); list.len()])
        };
        if self.clips.grid {
            let cols = columns(super::shell::content_width(window));
            self.clips.rows = grid_rows(&days, cols);
            grid::render(self, &list, &days, cols, window, cx)
        } else {
            // Una riga sola: su e giù restano fermi.
            self.clips.rows.clear();
            self.clips.rows.push(0..list.len());
            stage::render(self, &list, &days, window, cx)
        }
    }

    /// "Tutti i giochi": pillola che si apre verso il basso.
    pub(super) fn game_pill(&mut self, narrow: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let all = cx.global::<Ui>().library.snapshot();
        let open = self.clips.game_open;
        let current = self.clips.game.clone();
        let label = current
            .clone()
            .unwrap_or_else(|| if narrow { "Giochi" } else { "Tutti i giochi" }.to_string());
        let head = div()
            .id("game")
            .h(px(34.))
            .px(px(15.))
            .flex()
            .items_center()
            .gap(px(8.))
            .rounded_full()
            .bg(theme::surf())
            .text_size(px(14.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(if current.is_some() {
                theme::bone()
            } else {
                theme::muted()
            })
            .cursor_pointer()
            .hover(|s| s.text_color(theme::bone()))
            .when_some(current.as_deref(), |d, g| d.child(badge(g, 18.)))
            .child(
                div()
                    .max_w(px(if narrow { 90. } else { 180. }))
                    .truncate()
                    .child(label),
            )
            .child(
                svg()
                    .path(theme::icon("chev"))
                    .size(px(14.))
                    .flex_none()
                    .text_color(theme::muted()),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.clips.game_open = !this.clips.game_open;
                cx.notify();
            }));
        let mut pill = div().relative().flex_none().child(head);
        if open {
            let mut opts = super::widgets::menu_panel("game-menu")
                .absolute()
                .top(px(40.))
                .left_0()
                .w(px(260.))
                .max_h(px(420.))
                .overflow_y_scroll()
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.clips.game_open = false;
                    cx.notify();
                }));
            let games = games(&all).into_iter().map(|(g, n)| (Some(g), n));
            for (i, (g, n)) in std::iter::once((None, all.len())).chain(games).enumerate() {
                let on = g == current;
                opts = opts.child(
                    div()
                        .id(("game-opt", i))
                        .flex_none()
                        .h(px(34.))
                        .px(px(10.))
                        .rounded(px(7.))
                        .flex()
                        .items_center()
                        .gap(px(10.))
                        .font_weight(FontWeight::MEDIUM)
                        .cursor_pointer()
                        .when(on, |d| d.bg(theme::hover_strong()))
                        .when(!on, |d| d.hover(|s| s.bg(theme::hover_strong())))
                        .when_some(g.as_deref(), |d, g| d.child(badge(g, 18.)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(g.clone().unwrap_or_else(|| "Tutti i giochi".into())),
                        )
                        .child(div().text_color(theme::dim()).child(n.to_string()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.clips.game = g.clone();
                            this.clips.game_open = false;
                            this.clips.follow = true;
                            cx.notify();
                        })),
                );
            }
            pill = pill.child(deferred(opts).with_priority(1));
        }
        pill
    }
}

/// Posizione attuale di uno scorrimento, da tenere fra 0 e `max`.
pub(super) fn scrolled(h: &ScrollHandle, vertical: bool) -> f32 {
    let o = h.offset();
    -f32::from(if vertical { o.y } else { o.x })
}

pub(super) fn scroll_to(h: &ScrollHandle, vertical: bool, at: f32) {
    h.set_offset(if vertical {
        point(px(0.), px(-at))
    } else {
        point(px(-at), px(0.))
    });
}

#[cfg(test)]
mod tests {
    use super::follow;

    #[test]
    fn follow_moves_only_when_hidden() {
        // Già in vista: fermo.
        assert_eq!(follow(100.0, 500.0, 2000.0, 200.0, 140.0), 100.0);
        // A sinistra o a destra: il minimo per vederla.
        assert_eq!(follow(300.0, 500.0, 2000.0, 200.0, 140.0), 200.0);
        assert_eq!(follow(0.0, 500.0, 2000.0, 600.0, 140.0), 240.0);
        // Elenco accorciato: mai oltre la fine.
        assert_eq!(follow(900.0, 500.0, 600.0, 550.0, 50.0), 100.0);
        assert_eq!(follow(50.0, 500.0, 300.0, 0.0, 140.0), 0.0);
    }
}
