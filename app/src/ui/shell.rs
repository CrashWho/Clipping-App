//! Finestra principale: barra in alto (segno, pagine a parole, ricerca,
//! Impostazioni, anello del buffer, Salva) e contenuto.

use clipping_core::library::{Sort, game_badge};
use gpui::{
    AnyElement, AnyView, App, AppContext, Context, Entity, FocusHandle, Focusable, FontWeight,
    InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, deferred, div, img,
    prelude::FluentBuilder, px, svg,
};

use super::input::{InputEvent, TextInput};
use super::thumb_cache::ThumbCache;

use super::clips::List;
use super::menu::{OpenMenu, Renaming};
use super::ring::{dial, mark};
use super::settings::Settings;
use super::{Ui, theme};
use crate::bridge::{BufferStatus, TrayCmd};
use crate::library::InUse;
use crate::ui_logic::buffer_lines;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Page {
    Home,
    Clips,
    Projects,
    Settings,
    Editor,
}

pub struct Root {
    pub(super) page: Page,
    /// Elenco delle clip: filtri, ordine, scorrimento.
    pub(super) clips: super::clips::ClipsView,
    pub(super) search: Entity<TextInput>,
    pub(super) buffer: BufferStatus,
    /// Avvisi in basso a destra, il più recente in fondo.
    pub(super) notices: Vec<super::notice::Notice>,
    pub(super) notice_seq: u64,
    /// Export continuato in sottofondo: la finestra non copre l'editor.
    pub(super) export_hidden: bool,
    /// Finestra con le scelte dell'export, prima che parta.
    pub(super) export_setup: Option<super::export_setup::ExportSetup>,
    /// Finestra appena chiusa: il focus torna all'editor.
    pub(super) export_refocus: bool,
    /// Clip eliminate ma ancora annullabili: nascoste, nel Cestino allo scadere.
    pub(super) pending_delete: Vec<(u64, Vec<i64>)>,
    /// Per mandare al Cestino le clip in attesa se la finestra si chiude.
    library: std::sync::Arc<crate::library::LibraryService>,
    /// Clip selezionata (clic sulla card).
    pub(super) selected: Option<i64>,
    /// Motivo per cui la pulizia è ferma, già detto.
    pub(super) cleanup_problem: Option<String>,
    pub(super) menu: Option<OpenMenu>,
    pub(super) rename: Option<Renaming>,
    pub(super) rename_sub: Option<Subscription>,
    /// Scelta multipla (Ctrl/Maiusc+clic), nell'ordine di scelta.
    pub(super) multi: Vec<i64>,
    /// Modo selezione (dal menu): il clic semplice aggiunge o toglie.
    pub(super) select_mode: bool,
    /// Punto di partenza per Maiusc+clic.
    pub(super) anchor: Option<i64>,
    /// Pillola dell'ordine aperta.
    pub(super) sort_open: bool,
    /// Finestra "Proprietà" aperta su questa clip.
    pub(super) props: Option<i64>,
    /// Finestra "Carica su Fireshare" con titoli e tag.
    pub(super) upload_dlg: Option<super::upload_dialog::UploadDlg>,
    /// Finestra appena chiusa: il focus torna alla libreria.
    pub(super) upload_refocus: bool,
    /// Clip caricata nel player (play o taglio).
    pub(super) player: Option<super::player::PlayerView>,
    /// Volume, barra e maniglie del taglio.
    pub(super) controls: super::player::Controls,
    /// Editor aperto (pagina Editor).
    pub(super) editor: Option<super::editor::EditorView>,
    /// Editor aperto dalla Home: chiudendolo si torna lì.
    pub(super) editor_from_home: bool,
    pub(super) settings: Settings,
    /// Pagina Progetti: filtro, cache dei riassunti, menu, Annulla.
    pub(super) projects: super::projects::ProjectsState,
    /// Miniature decodificate: appartengono alla finestra e si liberano quando
    /// si chiude (la cache globale di GPUI non le libererebbe mai).
    thumbs: Entity<ThumbCache>,
    pub(super) focus: FocusHandle,
    _subs: Vec<Subscription>,
}

impl Root {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Root {
        let search = cx.new(|cx| TextInput::new("Cerca", cx));
        let subs = vec![cx.subscribe_in(
            &search,
            window,
            |this, input, ev: &InputEvent, window, cx| match ev {
                InputEvent::Changed => this.search_changed(cx),
                // Esc: ricerca vuota e di nuovo solo l'icona.
                InputEvent::Cancel => {
                    input.update(cx, |t, cx| t.set_text("", cx));
                    window.focus(&this.focus);
                }
                InputEvent::Submit => {}
            },
        )];
        let focus = cx.focus_handle();
        focus.focus(window);
        let warning = cx.global::<Ui>().library.warning().map(str::to_string);
        let mut root = Root {
            page: Page::Home,
            editor_from_home: false,
            clips: Default::default(),
            search,
            buffer: BufferStatus::default(),
            notices: Vec::new(),
            notice_seq: 0,
            pending_delete: Vec::new(),
            library: cx.global::<Ui>().library.clone(),
            selected: None,
            cleanup_problem: None,
            menu: None,
            rename: None,
            rename_sub: None,
            multi: Vec::new(),
            select_mode: false,
            anchor: None,
            sort_open: false,
            props: None,
            upload_dlg: None,
            upload_refocus: false,
            player: None,
            controls: super::player::Controls::load(),
            editor: None,
            export_hidden: false,
            export_setup: None,
            export_refocus: false,
            settings: Settings::load(
                cx.global::<Ui>().bridge.clone(),
                cx.global::<Ui>().library.cleanup().limit,
            ),
            projects: Default::default(),
            thumbs: ThumbCache::new(cx),
            focus,
            _subs: subs,
        };
        let note = cx.global::<Ui>().library.take_note();
        for w in warning.into_iter().chain(note) {
            root.show_error(w, cx);
        }
        root.check_cleanup(cx);
        #[cfg(target_os = "linux")]
        root.watch_matugen(cx);
        root
    }

    /// Tema matugen: quando matugen riscrive i colori (cambio sfondo) la
    /// finestra si ridisegna. Controllo leggero ogni 2 s, solo a finestra aperta.
    #[cfg(target_os = "linux")]
    fn watch_matugen(&self, cx: &mut Context<Self>) {
        use crate::linux::matugen;
        cx.spawn(async move |this, cx| {
            let mut last = matugen::stamp();
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(2))
                    .await;
                let now = matugen::stamp();
                if now == last {
                    continue;
                }
                last = now;
                let ok = this.update(cx, |r, cx| {
                    if r.settings.cfg.matugen_theme {
                        theme::set_custom(matugen::load());
                        cx.notify();
                    }
                });
                if ok.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    pub fn set_buffer(&mut self, st: BufferStatus, cx: &mut Context<Self>) {
        if self.buffer != st {
            if self.buffer.disk != st.disk {
                self.disk_notice(st.disk.clone(), cx);
            }
            self.buffer = st;
            cx.notify();
        }
    }

    pub(super) fn search_text(&self, cx: &App) -> String {
        self.search.read(cx).text().to_string()
    }

    pub(super) fn go(&mut self, page: Page, cx: &mut Context<Self>) {
        self.page = page;
        self.rename = None;
        self.rename_sub = None;
        self.settings.space.reload();
        self.multi.clear();
        self.select_mode = false;
        self.sort_open = false;
        self.clips.game_open = false;
        self.clips.from_home = false;
        cx.notify();
    }

    /// Elenchi a parole accanto al segno: quello aperto è chiaro.
    fn nav_words(&self, narrow: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let list = |l: List| self.page == Page::Clips && self.clips.list == l;
        let word = |id: &'static str, label: &'static str, on: bool| {
            div()
                .id(id)
                .h(px(40.))
                .px(px(if narrow { 9. } else { 12. }))
                .flex()
                .items_center()
                .cursor_pointer()
                .text_size(px(15.))
                .font_weight(if on {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(if on { theme::bone() } else { theme::muted() })
                .hover(|s| s.text_color(theme::bone()))
                .child(label)
        };
        div()
            .flex()
            .flex_none()
            .child(
                word("nav-home", "Home", self.page == Page::Home)
                    .on_click(cx.listener(|this, _, _, cx| this.go_home(cx))),
            )
            .child(
                word("nav-clips", "Clip", list(List::All))
                    .on_click(cx.listener(|this, _, _, cx| this.go_list(List::All, cx))),
            )
            .child(
                word("nav-fav", "Preferite", list(List::Favorites))
                    .on_click(cx.listener(|this, _, _, cx| this.go_list(List::Favorites, cx))),
            )
            .child(
                word("nav-proj", "Progetti", self.page == Page::Projects)
                    .on_click(cx.listener(|this, _, _, cx| this.go(Page::Projects, cx))),
            )
            .child(
                word("nav-up", "Caricate", list(List::Uploaded))
                    .on_click(cx.listener(|this, _, _, cx| this.go_list(List::Uploaded, cx))),
            )
    }

    /// Ricerca: un'icona che si apre in un campo quando ci si scrive.
    fn search_box(&self, open: bool, cx: &mut Context<Self>) -> AnyElement {
        if !open {
            return bar_icon("search-open", "search", "Cerca (Ctrl+F)", false)
                .on_click(cx.listener(|this, _, window, cx| {
                    window.focus(&this.search.read(cx).focus_handle(cx));
                    cx.notify();
                }))
                .into_any_element();
        }
        div()
            .id("search")
            .w(px(190.))
            .h(px(38.))
            .mr(px(4.))
            .overflow_hidden()
            .rounded_full()
            .bg(theme::surf())
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.))
            .px(px(14.))
            .child(
                svg()
                    .path(theme::icon("search"))
                    .size(px(16.))
                    .flex_none()
                    .text_color(theme::dim()),
            )
            .child(div().flex_1().min_w_0().child(self.search.clone()))
            .into_any_element()
    }

    /// Segno, elenchi e gioco a sinistra; ricerca, stato e Salva a destra. Se
    /// manca spazio lo stato va in forma corta ("0:42 / 1:00").
    fn top_bar(&mut self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        // Tiene viva la cache dei progetti (e la scadenza dell'Annulla).
        self.projects_refresh(cx);
        let width = f32::from(window.viewport_size().width);
        let st = self.buffer.clone();
        let recording = st.game.is_some() && !st.paused;
        let narrow = width < 1100.0;
        // Le frasi lunghe (in attesa, in pausa) solo se c'è posto.
        let wide = width
            >= if recording || st.problem.is_some() {
                1100.0
            } else {
                1240.0
            };
        let (title, sub) = buffer_lines(&st, wide);
        let alarm = st.problem.is_some() || (st.audio_missing && st.game.is_some());
        let text_w = match (wide, recording) {
            (true, false) => 200.0,
            (true, true) => 130.0,
            (false, _) => 110.0,
        };
        let just_saved = st.just_saved;
        let can_save = st.game.is_some() && !st.paused;
        let can_resume = st.paused && !st.starting;
        let searching = !self.search_text(cx).is_empty()
            || self.search.read(cx).focus_handle(cx).is_focused(window);
        // In finestra stretta il campo aperto prende il posto del testo; un
        // problema del buffer però si legge sempre.
        let show_text = !narrow || !searching || alarm;
        let crowded = narrow && searching && show_text;
        let game = (self.page != Page::Settings && !crowded)
            .then(|| self.game_pill(narrow, cx).into_any_element());
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(px(12.))
            .px(px(PAD))
            .h(px(TOP_H))
            .child(
                div()
                    .id("mark")
                    .size(px(28.))
                    .flex_none()
                    .cursor_pointer()
                    .child(mark(28.))
                    .tooltip(tip("Home"))
                    .on_click(cx.listener(|this, _, _, cx| this.go_home(cx))),
            )
            .child(self.nav_words(narrow, cx))
            .children(game)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .justify_end()
                    .child(self.search_box(searching, cx))
                    .child(
                        bar_icon(
                            "nav-gear",
                            "gear",
                            "Impostazioni",
                            self.page == Page::Settings,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.go(Page::Settings, cx))),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(px(10.))
                            .ml(px(8.))
                            .mr(px(14.))
                            .child(dial(&st, 34.))
                            .when(show_text, |d| {
                                d.child(
                                    div()
                                        .id("buffer-text")
                                        .when_some(st.problem.clone(), |d, why| {
                                            d.tooltip(move |_, cx| {
                                                cx.new(|_| Tip(why.clone().into())).into()
                                            })
                                        })
                                        .flex()
                                        .flex_col()
                                        .line_height(px(17.))
                                        .w(px(text_w))
                                        .overflow_hidden()
                                        .child(
                                            div()
                                                .truncate()
                                                .text_size(px(12.))
                                                .text_color(if alarm {
                                                    theme::danger()
                                                } else {
                                                    theme::muted()
                                                })
                                                .child(title),
                                        )
                                        .child(
                                            div()
                                                .truncate()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if recording {
                                                    theme::bone()
                                                } else {
                                                    theme::muted()
                                                })
                                                .child(sub),
                                        ),
                                )
                            }),
                    )
                    .child(if can_resume {
                        resume_button(cx).into_any_element()
                    } else {
                        save_button(can_save, just_saved, self.settings.cfg.hotkey.clone(), cx)
                            .into_any_element()
                    }),
            )
            .into_any_element()
    }

    /// Ordine della lista: pillola che si apre verso il basso con le opzioni
    /// (dentro la pillola stessa, sopra la griglia).
    pub(super) fn sort_pill(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let open = self.sort_open;
        let current = self.clips.sort;
        let head = div()
            .id("sort")
            .h(px(32.))
            .px(px(14.))
            .flex()
            .items_center()
            .gap(px(6.))
            .text_color(theme::muted())
            .cursor_pointer()
            .hover(|s| s.text_color(theme::bone()))
            .font_weight(FontWeight::MEDIUM)
            .child(div().flex_1().child(current.label()))
            .child(
                svg()
                    .path(theme::icon("chev"))
                    .size(px(14.))
                    .text_color(theme::dim()),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.sort_open = !this.sort_open;
                cx.notify();
            }));
        let mut pill = div()
            .id("sort-pill")
            .absolute()
            .top_0()
            .right_0()
            .when(open, |d| d.min_w(px(160.)))
            .bg(theme::surf())
            .rounded(px(if open { 18. } else { 16. }))
            .flex()
            .flex_col()
            .child(head);
        if open {
            let mut opts = div().flex().flex_col().px(px(4.)).pb(px(4.));
            for (i, s) in Sort::ALL.iter().copied().enumerate() {
                let on = s == current;
                opts = opts.child(
                    div()
                        .id(("sort-opt", i))
                        .h(px(32.))
                        .px(px(10.))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .cursor_pointer()
                        .when(on, |d| d.bg(theme::raised()).text_color(theme::bone()))
                        .when(!on, |d| {
                            d.text_color(theme::muted())
                                .hover(|st| st.bg(theme::hover_strong()).text_color(theme::bone()))
                        })
                        .child(s.label())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.clips.sort = s;
                            this.clips.follow = true;
                            this.sort_open = false;
                            cx.notify();
                        })),
                );
            }
            pill = pill
                .occlude()
                .border_1()
                .border_color(theme::line_menu())
                .shadow_lg()
                .child(opts)
                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                    this.sort_open = false;
                    cx.notify();
                }));
        }
        // Spazio fisso nella riga: la pillola aperta scende sopra la griglia.
        div()
            .relative()
            .flex_none()
            .w(px(126.))
            .h(px(32.))
            .child(deferred(pill).with_priority(1))
    }

    fn content(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        match self.page.clone() {
            Page::Settings => self.render_settings(window, cx),
            Page::Editor => self.render_editor(window, cx),
            Page::Home => self.render_home(window, cx),
            Page::Clips => self.render_clips(window, cx),
            Page::Projects => self.render_projects(window, cx),
        }
    }
}

/// Margine laterale delle pagine.
pub(super) const PAD: f32 = 32.0;

/// Altezza della barra in alto.
pub(super) const TOP_H: f32 = 68.0;

/// Larghezza utile del contenuto: finestra meno i margini.
pub(super) fn content_width(window: &Window) -> f32 {
    (f32::from(window.viewport_size().width) - 2.0 * PAD).max(300.0)
}

/// Tooltip di testo semplice.
pub(super) struct Tip(pub(super) SharedString);

impl Render for Tip {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(8.))
            .py(px(4.))
            .rounded(px(6.))
            .bg(theme::raised())
            .border_1()
            .border_color(theme::line())
            .text_color(theme::bone())
            .font_family(theme::UI)
            .text_size(px(12.))
            .child(self.0.clone())
    }
}

pub(super) fn tip(
    text: impl Into<SharedString>,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text = text.into();
    move |_, cx| cx.new(|_| Tip(text.clone())).into()
}

/// Tasto tondo a icona della barra in alto; `on` = pagina aperta.
fn bar_icon(
    id: &'static str,
    icon: &str,
    label: &'static str,
    on: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .size(px(40.))
        .flex_none()
        .rounded_full()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|s| s.bg(theme::raised()))
        .child(
            svg()
                .path(theme::icon(icon))
                .size(px(18.))
                .text_color(if on { theme::bone() } else { theme::muted() }),
        )
        .tooltip(tip(label))
}

/// Al posto di Salva quando il buffer è in pausa.
fn resume_button(cx: &mut Context<Root>) -> impl IntoElement {
    div()
        .id("resume")
        .h(px(40.))
        .flex_none()
        .px(px(18.))
        .rounded_full()
        .flex()
        .items_center()
        .font_weight(FontWeight::SEMIBOLD)
        .bg(theme::bone())
        .text_color(theme::graphite())
        .cursor_pointer()
        .hover(|s| s.opacity(0.9))
        .child("Riprendi buffer")
        .on_click(cx.listener(|_, _, _, cx| {
            cx.global::<Ui>().bridge.to_tray(TrayCmd::TogglePause);
        }))
}

/// Tasto Salva: avorio pieno a riposo, arancio solo quando la clip è salvata.
fn save_button(
    enabled: bool,
    saved: bool,
    key: String,
    cx: &mut Context<Root>,
) -> impl IntoElement {
    div()
        .id("save")
        .h(px(40.))
        .flex_none()
        .pl(px(18.))
        .pr(px(8.))
        .rounded_full()
        .border_1()
        .flex()
        .items_center()
        .gap(px(8.))
        .font_weight(FontWeight::SEMIBOLD)
        .when(saved, |d| {
            d.bg(theme::flame())
                .border_color(theme::flame())
                .text_color(theme::flame_ink())
        })
        .when(enabled && !saved, |d| {
            d.bg(theme::bone())
                .border_color(theme::bone())
                .text_color(theme::graphite())
                .hover(|s| s.opacity(0.9))
        })
        .when(enabled, |d| {
            d.cursor_pointer().on_click(cx.listener(|_, _, _, cx| {
                cx.global::<Ui>().bridge.to_tray(TrayCmd::Save);
            }))
        })
        .when(!enabled, |d| {
            d.border_color(theme::line()).text_color(theme::dim())
        })
        .child(if saved { "Clip salvata" } else { "Salva clip" })
        .child(kbd(&key, saved || enabled))
}

/// Chip di un tasto (es. F8). `on_flame`: sopra un tasto pieno.
pub(super) fn kbd(key: &str, on_flame: bool) -> impl IntoElement {
    div()
        .font_family(theme::MONO)
        .text_size(px(11.))
        .px(px(6.))
        .py(px(1.))
        .rounded(px(5.))
        .border_1()
        .border_b_2()
        .when(on_flame, |d| {
            // Il tasto pieno è chiaro nel tema scuro e scuro in quello chiaro.
            let ink = |a: f32| gpui::Rgba {
                a,
                ..theme::graphite()
            };
            d.border_color(ink(0.2))
                .bg(ink(0.1))
                .text_color(ink(0.75))
                .font_weight(FontWeight::MEDIUM)
        })
        .when(!on_flame, |d| {
            d.border_color(theme::line())
                .bg(theme::graphite())
                .text_color(theme::bone())
        })
        .child(key.to_string())
}

/// Scorciatoia scritta a destra di una voce di menu.
pub(super) fn kbd_plain(key: &str) -> impl IntoElement {
    div()
        .font_family(theme::MONO)
        .text_size(px(11.))
        .text_color(theme::dim())
        .child(key.to_string())
}

/// Badge del gioco: la sua icona se l'abbiamo presa dall'exe, altrimenti la
/// sigla su sfumatura.
pub(super) fn badge(game: &str, size: f32) -> gpui::AnyElement {
    static ICONS: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    let dir = ICONS.get_or_init(|| crate::app::local_data().join("icons"));
    let icon = clipping_core::index::icon_path(dir, game);
    if icon.exists() {
        return img(icon)
            .size(px(size))
            .flex_none()
            .rounded(px(size * 0.2))
            .into_any_element();
    }
    div()
        .size(px(size))
        .flex_none()
        .rounded(px(size * 0.27))
        .bg(theme::game_gradient(game))
        .flex()
        .items_center()
        .justify_center()
        .font_family(theme::DISPLAY)
        .font_weight(FontWeight::BOLD)
        .text_size(px(size * 0.45))
        .text_color(gpui::white())
        .child(game_badge(game))
        .into_any_element()
}

impl Root {
    /// Modifiche dell'editor non ancora scritte (finestra o app in chiusura).
    pub(super) fn save_editor(&mut self) {
        if let Some(e) = self.editor.as_mut()
            && let Err(err) = e.save_now()
        {
            crate::log_msg(&format!("progetto non salvato: {err}"));
        }
    }
}

impl Drop for Root {
    /// Finestra chiusa: si salvano le ultime modifiche dell'editor e le
    /// eliminazioni ancora annullabili valgono.
    fn drop(&mut self) {
        self.save_editor();
        for (_, ids) in self.pending_delete.drain(..) {
            for id in ids {
                self.library.send(crate::library::Job::Delete(id));
            }
        }
        if let Some(gb) = self.settings.new_limit(&self.library) {
            self.library.send(crate::library::Job::SetLimit(gb));
        }
        self.library.set_in_use(Default::default());
    }
}

impl Focusable for Root {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.library.set_in_use(InUse {
            editor: self.editor.is_some(),
            clip: self.player.as_ref().map(|p| p.id),
        });
        // L'editor ha la sua barra, con lo stato del buffer dentro.
        let top = (self.page != Page::Editor).then(|| self.top_bar(window, cx));
        let content = self.content(window, cx);
        let menu = self.render_menu(cx);
        let props = self.render_props(cx);
        let upload_dlg = self.render_upload_dialog(window, cx);
        let export_dlg = self.render_export_dialog(cx);
        let export_setup = self.render_export_setup(window, cx);
        let proj_overlay = self.render_projects_overlay(cx);
        let notice = self.render_notice(cx);
        let sel_bar = self.render_selection_bar(cx);
        let space_dlg = self.render_space_dialog(cx);
        div()
            .key_context("Library")
            .image_cache(self.thumbs.clone())
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::on_rename_key))
            .on_action(cx.listener(Self::on_delete_key))
            .on_action(cx.listener(Self::on_upload_key))
            .on_action(cx.listener(Self::on_props_key))
            .on_action(cx.listener(Self::on_favorite_key))
            .on_action(cx.listener(Self::on_confirm_upload))
            .on_action(cx.listener(Self::on_focus_search))
            .on_action(cx.listener(Self::on_dismiss))
            .on_action(cx.listener(Self::on_sel_left))
            .on_action(cx.listener(Self::on_sel_right))
            .on_action(cx.listener(Self::on_sel_up))
            .on_action(cx.listener(Self::on_sel_down))
            .on_action(cx.listener(Self::on_montage_key))
            .on_action(cx.listener(Self::on_edit_key))
            .on_action(cx.listener(Self::on_play_pause))
            .on_action(cx.listener(Self::on_seek_back))
            .on_action(cx.listener(Self::on_seek_fwd))
            .on_action(cx.listener(Self::on_mark_in))
            .on_action(cx.listener(Self::on_mark_out))
            .on_mouse_move(cx.listener(|this, ev: &gpui::MouseMoveEvent, _, cx| {
                this.settings_mouse_move(ev.position.x, ev.dragging(), cx);
                this.player_mouse_move(ev.position.x, ev.dragging(), cx);
                this.editor_mouse_move(ev.position, ev.dragging(), cx);
            }))
            .on_mouse_up(
                gpui::MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.settings_mouse_up();
                    this.player_mouse_up();
                    this.editor_mouse_up(cx);
                }),
            )
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme::graphite())
            .text_color(theme::bone())
            .font_family(theme::UI)
            .text_size(px(13.))
            .line_height(px(19.))
            .children(top)
            .when(update_shown(self), |d| d.child(update_bar(cx)))
            .child(content)
            .children(menu)
            .children(props)
            .children(upload_dlg)
            .children(export_dlg)
            .children(export_setup)
            .children(proj_overlay)
            .children(sel_bar)
            .children(space_dlg)
            .children(notice)
    }
}

/// Altezza della barra "Aggiornamento pronto", margine compreso.
pub(super) const UPDATE_H: f32 = 52.0;

pub(super) fn update_shown(root: &Root) -> bool {
    root.page != Page::Editor && crate::updater::ready_build().is_some()
}

/// Barra "Aggiornamento pronto" con il tasto Riavvia.
fn update_bar(cx: &mut Context<Root>) -> impl IntoElement {
    div()
        .mx(px(PAD))
        .mb(px(6.))
        .pl(px(16.))
        .pr(px(6.))
        .py(px(6.))
        .rounded_full()
        .bg(theme::surf())
        .flex()
        .items_center()
        .gap(px(12.))
        // Senza numero: la versione della build nuova la sa solo lei.
        .child(
            div()
                .flex_1()
                .child("Aggiornamento pronto. Si installa riavviando Clipping."),
        )
        .child(
            super::widgets::button("update-restart", "Riavvia ora").on_click(cx.listener(
                |this, _, _, cx| {
                    if super::busy(cx) {
                        this.show_error(
                            "Sto ancora esportando o caricando: riavvia appena ho finito.".into(),
                            cx,
                        );
                        return;
                    }
                    this.save_editor();
                    match crate::updater::apply_ready() {
                        Ok(()) => {
                            cx.global::<Ui>().bridge.to_tray(TrayCmd::Quit);
                            // La barra sparisce mentre l'app si chiude.
                            cx.notify();
                        }
                        Err(e) => this.show_error(format!("Aggiornamento non riuscito: {e}"), cx),
                    }
                },
            )),
        )
}
