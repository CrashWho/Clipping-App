//! Finestra "Carica su Fireshare": titolo della clip e tag del server da
//! scegliere prima dell'upload. Invio carica, Esc chiude.

use clipping_core::library::{display_title, fmt_when_long};
use clipping_share::Tag;
use gpui::{
    AnyElement, AppContext, Context, Entity, Focusable, FontWeight, InteractiveElement,
    IntoElement, ParentElement, StatefulInteractiveElement, Styled, Subscription, Window, actions,
    deferred, div, prelude::FluentBuilder, px,
};

use super::fireshare_form::field;
use super::input::{InputEvent, TextInput};
use super::shell::Root;
use super::{Ui, theme};
use crate::library::Job;
use crate::ui_logic::upload_title;

actions!(library, [ConfirmUpload]);

enum Tags {
    Loading,
    Ready(Vec<Tag>),
    Failed(String),
}

pub struct UploadDlg {
    /// Clip da caricare: una o più, con gli stessi tag.
    ids: Vec<i64>,
    tags: Tags,
    chosen: Vec<i64>,
    /// Titoli modificabili, uno per clip.
    titles: Vec<Title>,
    /// Qualche clip è già su Fireshare: lì il titolo non cambia più.
    any_uploaded: bool,
    /// Il primo titolo prende il focus appena la finestra è disegnata.
    focus_title: bool,
}

struct Title {
    id: i64,
    /// Titolo mostrato all'apertura.
    was: String,
    /// Data della clip: tante clip hanno lo stesso titolo (il gioco).
    when: String,
    input: Entity<TextInput>,
    _sub: Subscription,
}

/// Colore `#rrggbb` di Fireshare, se valido.
fn tag_color(c: Option<&str>) -> Option<gpui::Rgba> {
    let hex = c?.trim().strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    u32::from_str_radix(hex, 16).ok().map(gpui::rgb)
}

impl Root {
    pub(super) fn open_upload_dialog(&mut self, id: i64, cx: &mut Context<Self>) {
        self.open_upload_dialog_for(vec![id], cx);
    }

    /// Finestra dei tag per più clip insieme.
    pub(super) fn open_upload_dialog_for(&mut self, ids: Vec<i64>, cx: &mut Context<Self>) {
        let key = ids.clone();
        // Nessun tag scelto in partenza (scelta utente).
        let chosen = Vec::new();
        let titles = self.upload_titles(&ids, cx);
        let any_uploaded = (cx.global::<Ui>().library.snapshot().iter())
            .any(|c| c.uploaded_url.is_some() && ids.contains(&c.id));
        self.upload_dlg = Some(UploadDlg {
            ids,
            tags: Tags::Loading,
            chosen,
            titles,
            any_uploaded,
            focus_title: true,
        });
        cx.notify();
        let cfg = clipping_core::config::Config::load(&crate::app::config_path());
        let Some(token) = crate::secret::token_get() else {
            return;
        };
        let url = cfg.fireshare_url;
        let task = cx
            .background_executor()
            .spawn(async move { clipping_share::Fireshare::new(&url, &token).tags() });
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |r, cx| {
                if let Some(d) = r.upload_dlg.as_mut().filter(|d| d.ids == key) {
                    d.tags = match res {
                        Ok(t) => {
                            // Tag spariti dal server: non si mandano.
                            d.chosen.retain(|c| t.iter().any(|x| x.id == *c));
                            Tags::Ready(t)
                        }
                        Err(e) => Tags::Failed(e.to_string()),
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Un campo per clip, con il titolo che ha in libreria.
    fn upload_titles(&self, ids: &[i64], cx: &mut Context<Self>) -> Vec<Title> {
        let all = cx.global::<Ui>().library.snapshot();
        let one = ids.len() == 1;
        ids.iter()
            .filter_map(|id| all.iter().find(|c| c.id == *id))
            .map(|c| {
                let was = display_title(c);
                let input = cx.new(|cx| {
                    let mut t = TextInput::new(was.clone(), cx);
                    // Una sola clip: titolo selezionato, si scrive e basta.
                    if one {
                        t.set_text(&was, cx);
                    } else {
                        t.replace_text(&was, cx);
                    }
                    t
                });
                let sub = cx.subscribe(&input, |this, _, ev: &InputEvent, cx| match ev {
                    InputEvent::Submit => this.confirm_upload_dialog(cx),
                    InputEvent::Cancel => {
                        this.close_upload_dialog(cx);
                    }
                    InputEvent::Changed => {}
                });
                Title {
                    id: c.id,
                    was,
                    when: fmt_when_long(c.created),
                    input,
                    _sub: sub,
                }
            })
            .collect()
    }

    pub(super) fn close_upload_dialog(&mut self, cx: &mut Context<Self>) -> bool {
        let open = self.upload_dlg.take().is_some();
        if open {
            self.upload_refocus = true;
            cx.notify();
        }
        open
    }

    fn confirm_upload_dialog(&mut self, cx: &mut Context<Self>) {
        let Some(d) = self.upload_dlg.take() else {
            return;
        };
        // Con i tag non ancora arrivati si carica senza: i preferiti si
        // mandano solo se il server li ha confermati.
        let tags = match d.tags {
            Tags::Ready(_) => d.chosen,
            _ => Vec::new(),
        };
        self.upload_refocus = true;
        let many = d.ids.len() > 1;
        for t in d.titles {
            let title = upload_title(t.input.read(cx).text(), &t.was);
            // Il titolo nuovo vale anche in libreria: così resta uguale a
            // quello su Fireshare e non si perde se l'upload va riprovato.
            if title != t.was {
                let job = Job::SetTitle(t.id, Some(title.clone()));
                cx.global::<Ui>().library.send(job);
            }
            self.send_upload(t.id, title, tags.clone(), cx);
        }
        if many {
            self.multi.clear();
            self.select_mode = false;
        }
    }

    pub(super) fn on_confirm_upload(
        &mut self,
        _: &ConfirmUpload,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Invio: conferma il caricamento se la finestra è aperta, altrimenti
        // apre la clip scelta nell'editor.
        if self.upload_dlg.is_some() {
            self.confirm_upload_dialog(cx);
        } else if let Some(id) = self.selected
            && self.menu.is_none()
            && self.props.is_none()
        {
            self.open_editor(id, window, cx);
        }
    }

    fn toggle_tag(&mut self, tag: i64, cx: &mut Context<Self>) {
        if let Some(d) = self.upload_dlg.as_mut() {
            if let Some(i) = d.chosen.iter().position(|t| *t == tag) {
                d.chosen.remove(i);
            } else {
                d.chosen.push(tag);
            }
            cx.notify();
        }
    }

    pub(super) fn render_upload_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        // La finestra si apre e si chiude anche da dove non c'è `Window`
        // (fine export, eventi del campo): il focus si sposta qui.
        let refocus = std::mem::take(&mut self.upload_refocus);
        let Some(d) = self.upload_dlg.as_mut() else {
            if refocus {
                window.focus(&self.focus);
            }
            return None;
        };
        let n = d.titles.len();
        let first = d.titles.first()?;
        if std::mem::take(&mut d.focus_title) {
            window.focus(&first.input.read(cx).focus_handle(cx));
        }
        let (title, title_label, tags_label, go): (String, &str, String, String) = if n == 1 {
            (
                "Carica su Fireshare".into(),
                "Titolo",
                "Tag".into(),
                "Carica".into(),
            )
        } else {
            (
                format!("Carica {n} clip su Fireshare"),
                "Titoli",
                format!("Tag, uguali per tutte e {n}"),
                format!("Carica {n} clip"),
            )
        };
        // Con tante clip i titoli scorrono, i tasti restano in vista.
        let titles = div()
            .id("upload-titles")
            .flex()
            .flex_col()
            .gap(px(8.))
            .max_h(px(232.))
            .overflow_y_scroll()
            .children(d.titles.iter().map(|t| {
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(12.))
                    .child(
                        field(t.input.clone())
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .font_family(theme::UI)
                            .text_size(px(13.)),
                    )
                    .when(n > 1, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .text_color(theme::muted())
                                .text_size(px(12.))
                                .child(t.when.clone()),
                        )
                    })
            }));
        let label = |text: String| {
            div()
                .text_color(theme::dim())
                .text_size(px(12.))
                .child(text)
        };
        let body: AnyElement = match &d.tags {
            Tags::Loading => div()
                .text_color(theme::muted())
                .child("Carico i tag da Fireshare…")
                .into_any_element(),
            Tags::Failed(e) => div()
                .text_color(theme::danger())
                .child(format!("Tag non disponibili. {e}"))
                .into_any_element(),
            Tags::Ready(tags) if tags.is_empty() => div()
                .text_color(theme::muted())
                .child("Su Fireshare non ci sono tag: puoi crearli lì.")
                .into_any_element(),
            Tags::Ready(tags) => {
                let mut wrap = div().flex().flex_wrap().gap(px(8.));
                for t in tags {
                    let on = d.chosen.contains(&t.id);
                    let tid = t.id;
                    let dot = tag_color(t.color.as_deref()).unwrap_or(theme::muted());
                    wrap = wrap.child(
                        div()
                            .id(("tag", tid as u64))
                            .h(px(30.))
                            .px(px(12.))
                            .flex()
                            .items_center()
                            .gap(px(7.))
                            .rounded_full()
                            .border_1()
                            .cursor_pointer()
                            .when(on, |s| {
                                s.bg(theme::bone())
                                    .text_color(theme::graphite())
                                    .border_color(theme::bone())
                            })
                            .when(!on, |s| {
                                s.border_color(theme::line_strong())
                                    .text_color(theme::bone())
                                    .hover(|h| h.bg(theme::hover_strong()))
                            })
                            .child(div().size(px(8.)).rounded_full().bg(dot))
                            .child(t.name.clone())
                            .on_click(cx.listener(move |this, _, _, cx| this.toggle_tag(tid, cx))),
                    );
                }
                wrap.into_any_element()
            }
        };
        let button = |id: &'static str, label: String, primary: bool| {
            div()
                .id(id)
                .h(px(34.))
                .px(px(14.))
                .flex()
                .items_center()
                .rounded_full()
                .font_weight(FontWeight::SEMIBOLD)
                .cursor_pointer()
                .when(primary, |s| {
                    s.bg(theme::bone())
                        .text_color(theme::graphite())
                        .hover(|h| h.opacity(0.9))
                })
                .when(!primary, |s| {
                    s.border_1()
                        .border_color(theme::line())
                        .text_color(theme::bone())
                        .hover(|h| h.bg(theme::hover_strong()))
                })
                .child(label)
        };
        Some(
            deferred(
                super::widgets::scrim("upload-scrim")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.close_upload_dialog(cx);
                    }))
                    .child(
                        super::widgets::dialog_box("upload-dlg", 480., 14.)
                            .child(
                                div()
                                    .font_family(theme::DISPLAY)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(16.))
                                    .child(title),
                            )
                            .child(label(title_label.into()))
                            .child(titles)
                            .when(d.any_uploaded, |b| {
                                b.child(label(
                                    "Le clip già caricate tengono il titolo che hanno su Fireshare."
                                        .into(),
                                ))
                            })
                            .child(label(tags_label))
                            .child(body)
                            .child(
                                div()
                                    .mt(px(6.))
                                    .flex()
                                    .justify_end()
                                    .gap(px(8.))
                                    .child(button("upload-no", "Annulla".into(), false).on_click(
                                        cx.listener(|this, _, _, cx| {
                                            this.close_upload_dialog(cx);
                                        }),
                                    ))
                                    .child(button("upload-yes", go, true).on_click(cx.listener(
                                        |this, _, _, cx| this.confirm_upload_dialog(cx),
                                    ))),
                            ),
                    ),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }
}
