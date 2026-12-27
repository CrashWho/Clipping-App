//! Menu tasto destro della clip, rinomina inline, conferma di eliminazione
//! e scorciatoie da tastiera.

use clipping_core::library::{Clip, display_title};
use gpui::{
    AnyElement, App, AppContext, ClipboardItem, Context, Entity, Focusable, FontWeight,
    InteractiveElement, IntoElement, KeyBinding, ParentElement, Pixels, Point,
    StatefulInteractiveElement, Styled, Window, actions, anchored, deferred, div,
    prelude::FluentBuilder, px,
};

use super::input::{InputEvent, TextInput};
use super::shell::{Page, Root, kbd_plain, tip};
use super::{Ui, theme};
use crate::library::Job;
use crate::shell_ops;
use crate::ui_logic::{MenuItem, audio_line, menu_items, video_line};
use crate::upload::UploadReq;
use clipping_core::library::{fmt_duration, fmt_size, fmt_when_long};

actions!(
    library,
    [
        RenameClip,
        DeleteClip,
        UploadClip,
        ShowProps,
        FocusSearch,
        Dismiss,
        EditClip
    ]
);

/// Contesto delle scorciatoie della libreria fuori dai campi di testo;
/// non valgono nell'editor (Canc, Invio, U, F2 lì non devono toccare la clip).
pub(super) const LIB_KEYS: &str =
    "Library && !TextInput && !HotkeyCapture && !Editor && !ExportSetup";
/// Come [`LIB_KEYS`] ma anche dentro i campi di testo.
const LIB_ANY: &str = "Library && !HotkeyCapture && !Editor && !ExportSetup";

/// Scorciatoie della libreria. U vale solo fuori dai campi di testo, così
/// resta una lettera mentre si scrive nella ricerca.
pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("u", UploadClip, Some(LIB_KEYS)),
        KeyBinding::new("e", EditClip, Some(LIB_KEYS)),
        KeyBinding::new("alt-enter", ShowProps, Some(LIB_KEYS)),
        KeyBinding::new("enter", super::upload_dialog::ConfirmUpload, Some(LIB_KEYS)),
        KeyBinding::new("f2", RenameClip, Some(LIB_ANY)),
        KeyBinding::new("delete", DeleteClip, Some(LIB_ANY)),
        KeyBinding::new("ctrl-f", FocusSearch, Some(LIB_ANY)),
        KeyBinding::new("escape", Dismiss, Some(LIB_ANY)),
    ]);
}

/// Menu aperto: clip e punto del clic.
pub struct OpenMenu {
    pub id: i64,
    pub at: Point<Pixels>,
}

/// Rinomina in corso: clip e campo di testo.
#[derive(Clone)]
pub struct Renaming {
    pub id: i64,
    pub input: Entity<TextInput>,
}

pub(super) fn clip_by_id(cx: &App, id: i64) -> Option<Clip> {
    cx.global::<Ui>()
        .library
        .snapshot()
        .iter()
        .find(|c| c.id == id)
        .cloned()
}

impl Root {
    /// La clip su cui agiscono i tasti: quella in primo piano nella Home
    /// o nella pagina Clip. Con una finestra aperta sopra, nessuna.
    pub(super) fn target(&self) -> Option<i64> {
        self.clips
            .shown
            .filter(|_| self.on_clips() && self.props.is_none() && self.upload_dlg.is_none())
    }

    pub(super) fn on_edit_key(&mut self, _: &EditClip, w: &mut Window, cx: &mut Context<Self>) {
        if self.rename.is_none()
            && !self.many()
            && let Some(id) = self.target()
        {
            self.open_editor(id, w, cx);
        }
    }

    pub(super) fn open_menu(&mut self, id: i64, at: Point<Pixels>, cx: &mut Context<Self>) {
        self.menu = Some(OpenMenu { id, at });
        cx.notify();
    }

    fn close_menu(&mut self, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn start_rename(&mut self, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(clip) = clip_by_id(cx, id) else {
            return;
        };
        let input = cx.new(|cx| {
            let mut t = TextInput::new("Titolo della clip", cx);
            t.set_text(&display_title(&clip), cx);
            t
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            move |this, input, ev: &InputEvent, window, cx| match ev {
                InputEvent::Submit => {
                    let text = input.read(cx).text().trim().to_string();
                    let title = (!text.is_empty()).then_some(text);
                    cx.global::<Ui>().library.send(Job::SetTitle(id, title));
                    this.end_rename(window, cx);
                }
                InputEvent::Cancel => this.end_rename(window, cx),
                InputEvent::Changed => {}
            },
        );
        window.focus(&input.read(cx).focus_handle(cx));
        // Il campo si vede solo sulla clip in primo piano o in vista.
        self.selected = Some(id);
        self.anchor = Some(id);
        self.clips.follow = true;
        self.rename = Some(Renaming { id, input });
        self.rename_sub = Some(sub);
        cx.notify();
    }

    pub(super) fn end_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.rename = None;
        self.rename_sub = None;
        window.focus(&self.focus);
        cx.notify();
    }

    /// Mette la clip in coda per Fireshare (ignorato se già in coda).
    /// Apre la finestra "Carica su Fireshare" (tag), se Fireshare è configurato.
    pub(super) fn start_upload(&mut self, id: i64, cx: &mut Context<Self>) {
        if clip_by_id(cx, id).is_none() {
            return;
        }
        if !cx.global::<Ui>().fireshare_ready {
            self.show_error(crate::ui_logic::FIRESHARE_MISSING.into(), cx);
            return;
        }
        if cx.global::<Ui>().uploads.states().contains_key(&id) {
            return;
        }
        self.open_upload_dialog(id, cx);
    }

    /// Mette la clip in coda con il titolo e i tag scelti.
    pub(super) fn send_upload(
        &mut self,
        id: i64,
        title: String,
        tags: Vec<i64>,
        cx: &mut Context<Self>,
    ) {
        let Some(clip) = clip_by_id(cx, id) else {
            return;
        };
        cx.global::<Ui>().uploads.send(UploadReq {
            id,
            path: clip.path.clone(),
            title,
            // "Montaggi" è una cartella, non un gioco.
            game: Some(clip.game.clone())
                .filter(|g| !g.is_empty() && g != clipping_core::montage::MONTAGES_DIR),
            tags,
        });
        cx.notify();
    }

    pub(super) fn on_props_key(&mut self, _: &ShowProps, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.target() {
            self.close_menu(cx);
            self.props = Some(id);
            cx.notify();
        }
    }

    pub(super) fn on_upload_key(&mut self, _: &UploadClip, _: &mut Window, cx: &mut Context<Self>) {
        // Riaprire la finestra perderebbe i titoli già scritti.
        if self.upload_dlg.is_some() {
            return;
        }
        if self.many() {
            self.close_menu(cx);
            self.upload_many(cx);
        } else if let Some(id) = self.target() {
            self.close_menu(cx);
            self.start_upload(id, cx);
        }
    }

    fn ask_delete(&mut self, id: i64, cx: &mut Context<Self>) {
        // Niente dialogo: sparisce subito e l'avviso offre Annulla.
        self.delete_clips(vec![id], cx);
    }

    fn run_item(&mut self, item: MenuItem, id: i64, window: &mut Window, cx: &mut Context<Self>) {
        self.close_menu(cx);
        let Some(clip) = clip_by_id(cx, id) else {
            return;
        };
        match item {
            MenuItem::CopyLink => {
                if let Some(url) = clip.uploaded_url {
                    cx.write_to_clipboard(ClipboardItem::new_string(url));
                }
            }
            MenuItem::Favorite | MenuItem::Unfavorite => {
                let ids = if self.many() && self.multi.contains(&id) {
                    self.multi.clone()
                } else {
                    vec![id]
                };
                self.toggle_favorite(ids, cx)
            }
            MenuItem::Rename => self.start_rename(id, window, cx),
            MenuItem::OpenFolder => shell_ops::reveal(&clip.path),
            MenuItem::Delete => self.ask_delete(id, cx),
            MenuItem::SelectMany => self.start_select_mode(id, cx),
            MenuItem::Upload => self.start_upload(id, cx),
            MenuItem::CancelUpload => cx.global::<Ui>().uploads.cancel(id),
            MenuItem::Properties => {
                self.props = Some(id);
                cx.notify();
            }
            MenuItem::Edit => self.open_editor(id, window, cx),
        }
    }

    pub(super) fn on_rename_key(
        &mut self,
        _: &RenameClip,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = self.target() {
            self.close_menu(cx);
            self.start_rename(id, window, cx);
        }
    }

    pub(super) fn on_delete_key(&mut self, _: &DeleteClip, _: &mut Window, cx: &mut Context<Self>) {
        if self.many() {
            self.close_menu(cx);
            self.delete_clips(self.multi.clone(), cx);
        } else if let Some(id) = self.target() {
            self.close_menu(cx);
            self.ask_delete(id, cx);
        }
    }

    pub(super) fn on_focus_search(
        &mut self,
        _: &FocusSearch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.search.read(cx).focus_handle(cx));
    }

    pub(super) fn on_dismiss(&mut self, _: &Dismiss, window: &mut Window, cx: &mut Context<Self>) {
        if self.menu.is_some() {
            self.close_menu(cx);
        } else if self.rename.is_some() {
            self.end_rename(window, cx);
        } else if self.props.take().is_some()
            || std::mem::take(&mut self.settings.space.ask)
            || self.close_upload_dialog(cx)
        {
            cx.notify();
        } else if !self.clear_multi(cx)
            && !std::mem::take(&mut self.sort_open)
            && !std::mem::take(&mut self.clips.game_open)
            && !self.leave_player(window, cx)
            && !self.close_notice(cx)
            && self.page == Page::Clips
            && self.clips.grid
            && let Some(id) = self.clips.shown
        {
            // Ultimo: dalla griglia si torna alla clip in grande.
            self.show_stage(id, window, cx);
        } else {
            cx.notify();
        }
    }

    /// Menu tasto destro, sopra tutto il resto.
    pub(super) fn render_menu(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let OpenMenu { id, at } = self.menu.as_ref()?;
        let (id, at) = (*id, *at);
        let clip = clip_by_id(cx, id)?;
        let mut list = super::widgets::menu_panel("menu")
            .w(px(240.))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_menu(cx)));
        let ui = cx.global::<Ui>();
        let ready = ui.fireshare_ready;
        let busy = ui.uploads.states().contains_key(&id);
        for (item, enabled) in menu_items(&clip, ready, busy) {
            if matches!(item, MenuItem::Rename | MenuItem::Delete) {
                list = list.child(div().h(px(1.)).mx(px(2.)).my(px(4.)).bg(theme::line()));
            }
            list = list.child(menu_row(item, enabled, disabled_reason(ready), id, cx));
        }
        Some(
            deferred(
                anchored()
                    .position(at)
                    .snap_to_window_with_margin(px(8.))
                    .child(list),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }

    /// Finestra "Proprietà": tutti i dati della clip.
    pub(super) fn render_props(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let id = self.props?;
        let clip = clip_by_id(cx, id)?;
        let file = clip
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let folder = clip
            .path
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        let mut facts = div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(fact("Gioco", clip.game.clone(), false))
            .child(fact("Salvata", fmt_when_long(clip.created), false))
            .when_some(clip.edited, |d, e| {
                d.child(fact("Modificata", fmt_when_long(e), false))
            })
            .child(fact("Durata", fmt_duration(clip.duration_ms), true))
            .child(fact("Video", video_line(&clip), false))
            .child(fact("Audio", audio_line(&clip), false))
            .child(fact("Peso", fmt_size(clip.size_bytes), true))
            .child(fact("File", file, true))
            .child(fact("Cartella", folder, true));
        if let Some(at) = clip.expires {
            facts = facts.child(fact("Scade", fmt_when_long(at), false));
        }
        if let Some(url) = clip.uploaded_url.clone() {
            facts = facts.child(fact("Link", url, true));
        }
        let close = cx.listener(|this, _, _, cx| {
            this.props = None;
            cx.notify();
        });
        Some(
            deferred(
                super::widgets::scrim("props-scrim")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.props = None;
                        cx.notify();
                    }))
                    .child(
                        super::widgets::dialog_box("props", 560., 14.)
                            .child(
                                div()
                                    .font_family(theme::DISPLAY)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(16.))
                                    .truncate()
                                    .child(display_title(&clip)),
                            )
                            .child(facts)
                            .child(div().flex().justify_end().child(
                                dialog_button("props-close", "Chiudi", false).on_click(close),
                            )),
                    ),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }
}

/// Riga "etichetta, valore" delle proprietà.
fn fact(label: &'static str, value: String, mono: bool) -> impl IntoElement {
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

fn menu_row(
    item: MenuItem,
    enabled: bool,
    reason: &'static str,
    id: i64,
    cx: &mut Context<Root>,
) -> impl IntoElement {
    let danger = item == MenuItem::Delete;
    super::widgets::menu_row(item.label(), item.icon(), item.label(), danger, enabled)
        .when_some(item.shortcut(), |d, k| {
            d.child(div().flex_none().ml_auto().pl(px(16.)).child(kbd_plain(k)))
        })
        .when(enabled, |d| {
            d.on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.run_item(item, id, window, cx)
            }))
        })
        .when(!enabled, |d| d.tooltip(tip(reason)))
}

/// Perché "Carica su Fireshare" è spenta (l'unica voce che può esserlo).
fn disabled_reason(fireshare_ready: bool) -> &'static str {
    if fireshare_ready {
        "La clip è già in caricamento"
    } else {
        crate::ui_logic::FIRESHARE_MISSING
    }
}

fn dialog_button(id: &'static str, label: &'static str, danger: bool) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(34.))
        .px(px(14.))
        .flex()
        .items_center()
        .rounded_full()
        .border_1()
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .when(danger, |d| {
            d.bg(theme::danger())
                .border_color(theme::danger())
                .text_color(theme::flame_ink())
                .font_weight(FontWeight::SEMIBOLD)
        })
        .when(!danger, |d| {
            d.bg(theme::surf())
                .border_color(theme::line())
                .text_color(theme::bone())
                .hover(|s| s.border_color(theme::line_strong()))
        })
        .child(label)
}
