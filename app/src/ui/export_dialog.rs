//! Esportazione dall'editor: controlli, avanzamento con Annulla, e "Esporta e carica"
//! che a fine export apre la finestra dei tag di Fireshare.

use std::path::PathBuf;
use std::time::Duration;

use clipping_core::config::video_exists;
use clipping_core::montage;
use clipping_core::playback::unique_name;
use gpui::{
    AnyElement, App, Context, FontWeight, IntoElement, ParentElement, StatefulInteractiveElement,
    Styled, deferred, div, px, relative,
};

use super::editor::secondary;
use super::shell::{Page, Root};
use super::{Ui, theme};
use crate::editor::export::{self, ExportJob, Output};
use crate::library::Job;
use crate::ui_logic::file_name;

impl Root {
    /// Controlla che si possa esportare, poi apre la finestra con le scelte.
    pub(super) fn start_export(&mut self, upload: bool, cx: &mut Context<Self>) {
        if upload && !cx.global::<Ui>().fireshare_ready {
            self.show_error(crate::ui_logic::FIRESHARE_MISSING.into(), cx);
            return;
        }
        if self.editor.is_none() {
            return;
        }
        if export::current().is_some() {
            self.show_error(
                "C'è già un'esportazione in corso: aspetta che finisca o annullala.".into(),
                cx,
            );
            return;
        }
        let Some(e) = self.editor.as_mut() else {
            return;
        };
        e.preview_pause();
        let p = &e.doc.project;
        let missing = p.missing_sources();
        if !missing.is_empty() {
            let names: Vec<String> = missing
                .iter()
                .map(|m| {
                    m.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                })
                .collect();
            self.show_error(
                format!(
                    "Non posso esportare: mancano {}. Toglili dalla timeline.",
                    names.join(", ")
                ),
                cx,
            );
            return;
        }
        if p.duration_us() <= 0 {
            self.show_error("La timeline è vuota.".into(), cx);
            return;
        }
        self.open_export_setup(upload, cx);
    }

    /// Esporta il progetto aperto come dice `to`, col titolo scelto.
    pub(super) fn run_export(
        &mut self,
        to: Output,
        title: String,
        upload: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(e) = self.editor.as_ref() else {
            return;
        };
        let p = e.doc.project.clone();
        let of_montage = e.is_montage().then(|| e.file().to_path_buf());
        let src = e.clip_path().to_path_buf();
        let dir = src.parent().map(PathBuf::from).unwrap_or_default();
        let out = match &of_montage {
            Some(_) => {
                let dir = p.montage_dir(dir.parent().unwrap_or(&dir));
                let stem = montage::file_stem(&title);
                let first = dir.join(format!("{stem}.{}", to.container.ext()));
                if let Err(err) = std::fs::create_dir_all(&dir) {
                    self.show_error(format!("Non riesco a creare {}: {err}", dir.display()), cx);
                    return;
                }
                if video_exists(&first) {
                    unique_name(&dir, &stem, "modifica", to.container)
                } else {
                    first
                }
            }
            None => {
                let stem = src
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "clip".into());
                unique_name(&dir, &stem, "modifica", to.container)
            }
        };
        // Un titolo uguale al gioco non è un titolo: la clip mostra già quello.
        let game = out.parent().and_then(|d| d.file_name());
        let title =
            Some(title).filter(|t| of_montage.is_some() || game.is_none_or(|g| g != t.as_str()));
        if ExportJob::start(p, out, to, upload, title, of_montage).is_some() {
            self.export_hidden = false;
            watch(cx);
        }
        cx.notify();
    }

    /// La finestra dell'export copre l'editor.
    pub(super) fn export_dialog_open(&self) -> bool {
        self.page == Page::Editor && !self.export_hidden && export::current().is_some()
    }

    fn exported(&mut self, job: &ExportJob, res: Result<(), String>, cx: &mut Context<Self>) {
        match res {
            Ok(()) => {
                self.export_title = None;
                // L'editor riscrive il progetto: deve saperlo anche lui.
                if let Some(e) = self.editor.as_mut()
                    && job.montage.as_ref().is_some_and(|f| f == e.file())
                {
                    e.doc.project.exported = Some(job.out.clone());
                }
                self.show_info(format!("Esportata: {}", file_name(&job.out)), cx);
                if job.upload {
                    self.upload_when_indexed(job.out.clone(), cx);
                }
            }
            Err(err) if err == "annullato" => {}
            Err(err) => self.show_error_action(
                "Esportazione non riuscita",
                err,
                super::notice::Action::RetryExport(job.upload),
                cx,
            ),
        }
    }

    /// Aspetta che la libreria abbia la clip esportata, poi apre i tag.
    pub(super) fn upload_when_indexed(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            for _ in 0..75 {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                let found = this
                    .update(cx, |r, cx| {
                        let id = cx
                            .global::<Ui>()
                            .library
                            .snapshot()
                            .iter()
                            .find(|c| c.path == path)
                            .map(|c| c.id);
                        if let Some(id) = id {
                            // I tag si scelgono in libreria: nell'editor Invio
                            // ed Esc andrebbero all'editor sotto la finestra.
                            if r.page == Page::Editor {
                                r.page = Page::Library;
                            }
                            r.open_upload_dialog(id, cx);
                        }
                        id.is_some()
                    })
                    .unwrap_or(true);
                if found {
                    return;
                }
            }
        })
        .detach();
    }

    pub(super) fn render_export_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let job = export::current()?;
        let f = job.fraction();
        let name = file_name(&job.out);
        if !self.export_dialog_open() {
            return Some(self.export_pill(&job, cx));
        }
        Some(
            deferred(
                super::widgets::scrim("export-scrim").child(
                    super::widgets::dialog_box("export-dlg", 440., 12.)
                        .child(
                            div()
                                .font_family(theme::DISPLAY)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_size(px(16.))
                                .child(if job.upload {
                                    "Esporto, poi carico su Fireshare"
                                } else {
                                    "Esporto la clip"
                                }),
                        )
                        .child(div().text_color(theme::muted()).truncate().child(name))
                        .child(
                            div()
                                .h(px(6.))
                                .w_full()
                                .rounded_full()
                                .bg(theme::line())
                                .child(
                                    div()
                                        .h_full()
                                        .w(relative(f))
                                        .rounded_full()
                                        .bg(theme::bone()),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .child(
                                    div()
                                        .flex_1()
                                        .font_family(theme::MONO)
                                        .text_color(theme::dim())
                                        .child(job.status()),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .gap(px(8.))
                                        .child(
                                            secondary("export-hide", "Continua a lavorare")
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.export_hidden = true;
                                                    cx.notify();
                                                })),
                                        )
                                        .child(secondary("export-cancel", "Annulla").on_click(
                                            cx.listener(|_, _, _, cx| {
                                                cancel_export();
                                                cx.notify();
                                            }),
                                        )),
                                ),
                        ),
                ),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }

    /// Export in sottofondo: una riga in basso con quanto manca.
    fn export_pill(&self, job: &ExportJob, cx: &mut Context<Self>) -> AnyElement {
        div()
            .absolute()
            .left(px(96.))
            .bottom(px(28.))
            .h(px(40.))
            .max_w(px(420.))
            .pl(px(18.))
            .pr(px(6.))
            .rounded_full()
            .border_1()
            .border_color(theme::line_menu())
            .bg(theme::raised())
            .flex()
            .items_center()
            .gap(px(12.))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .child(format!("Esporto {}", file_name(&job.out))),
            )
            .child(
                div()
                    .flex_none()
                    .font_family(theme::MONO)
                    .text_color(theme::muted())
                    .child(job.status()),
            )
            .child(
                secondary("export-pill-cancel", "Annulla").on_click(cx.listener(|_, _, _, cx| {
                    cancel_export();
                    cx.notify();
                })),
            )
            .into_any_element()
    }
}

fn cancel_export() {
    if let Some(j) = export::current() {
        j.cancel();
    }
}

/// Segue l'export fino alla fine, anche se nel frattempo la finestra si
/// chiude: la clip va comunque in libreria.
fn watch(cx: &mut Context<Root>) {
    // Legato all'app, non alla finestra.
    let app: &mut App = cx;
    app.spawn(async move |cx| {
        loop {
            cx.background_executor()
                .timer(Duration::from_millis(120))
                .await;
            let done = cx.update(|cx| {
                let end = export::take_finished();
                let root = super::root_entity(cx);
                let Some((job, res)) = end else {
                    if let Some(r) = root {
                        r.update(cx, |_, cx| cx.notify());
                    }
                    return export::current().is_none();
                };
                if res.is_ok() {
                    let add = match &job.title {
                        Some(title) => Job::AddTitled(job.out.clone(), title.clone()),
                        None => Job::Add(job.out.clone()),
                    };
                    cx.global::<Ui>().library.send(add);
                    if let Some(file) = &job.montage
                        && let Err(e) = montage::patch(file, |p| p.exported = Some(job.out.clone()))
                    {
                        crate::log_msg(&format!("montaggio: export non segnato: {e}"));
                    }
                }
                match root {
                    Some(r) => r.update(cx, |r, cx| r.exported(&job, res, cx)),
                    // A finestra chiusa i tag si scelgono alla riapertura.
                    None if res.is_ok() && job.upload => {
                        cx.global_mut::<Ui>().upload_later = Some(job.out.clone());
                    }
                    None => {}
                }
                true
            });
            if done.unwrap_or(true) {
                break;
            }
        }
    })
    .detach();
}
