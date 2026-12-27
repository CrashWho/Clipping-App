//! Avvisi in basso a destra, impilati: errori (restano finché chiusi),
//! conferme (spariscono) e "Annulla" dopo un'eliminazione. Un avviso può
//! avere un'azione (Riprova, Annulla).

use std::time::Duration;

use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, prelude::FluentBuilder, px, svg,
};

use super::shell::{PAD, Root, tip};
use super::{Ui, theme};
use crate::library::Job;

/// Quanto resta una conferma.
const INFO_FOR: Duration = Duration::from_secs(3);
/// Quanto resta "Annulla" dopo un'eliminazione.
pub(super) const UNDO_FOR: Duration = Duration::from_secs(8);
/// Avvisi visibili al massimo: oltre, sparisce il più vecchio.
const MAX: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Error,
    Info,
    Undo,
    /// Disco quasi pieno: uno solo, sparisce quando torna spazio.
    Disk,
}

/// Cosa fa il tasto dell'avviso.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Action {
    /// Ricarica la clip su Fireshare.
    RetryUpload(i64),
    /// Rifà l'esportazione dall'editor (`true` = anche carica).
    RetryExport(bool),
    /// Rifà il taglio rapido di quella clip, con quei tempi.
    RetryTrim { id: i64, start_us: i64, end_us: i64 },
    /// Rimette la stella tolta.
    Restar(i64),
    /// Rimette le clip eliminate (gettone in `pending_delete`).
    UndoClips(u64),
    /// Ripristina il progetto eliminato.
    UndoProject,
    /// Mette da parte il progetto illeggibile della clip e ne apre uno nuovo.
    RestartProject(i64),
}

impl Action {
    fn label(self) -> &'static str {
        match self {
            Action::UndoClips(_) | Action::UndoProject | Action::Restar(_) => "Annulla",
            Action::RestartProject(_) => "Ricomincia",
            _ => "Riprova",
        }
    }
}

#[derive(Clone)]
pub(super) struct Notice {
    id: u64,
    kind: Kind,
    title: Option<SharedString>,
    msg: SharedString,
    action: Option<Action>,
}

impl Root {
    /// Errore: resta finché l'utente non lo chiude.
    pub fn show_error(&mut self, msg: String, cx: &mut Context<Self>) {
        self.push_notice(Kind::Error, None, msg, None, cx);
    }

    /// Errore con titolo e tasto (Riprova).
    pub(super) fn show_error_action(
        &mut self,
        title: &str,
        msg: String,
        action: Action,
        cx: &mut Context<Self>,
    ) {
        self.push_notice(Kind::Error, Some(title.to_string()), msg, Some(action), cx);
    }

    /// Errore di un upload, con "Riprova" per quella clip.
    pub fn show_upload_error(&mut self, id: i64, msg: String, cx: &mut Context<Self>) {
        self.show_error_action("Caricamento non riuscito", msg, Action::RetryUpload(id), cx);
    }

    /// Conferma (es. "Link copiato"): sparisce dopo qualche secondo. Se c'è
    /// un errore aperto si mette sotto, senza coprirlo.
    pub fn show_info(&mut self, msg: String, cx: &mut Context<Self>) {
        let id = self.push_notice(Kind::Info, None, msg, None, cx);
        self.expire_notice(id, INFO_FOR, cx);
    }

    /// Disco quasi pieno (titolo e testo), o di nuovo a posto.
    pub(super) fn disk_notice(&mut self, alert: Option<(String, String)>, cx: &mut Context<Self>) {
        self.notices.retain(|n| n.kind != Kind::Disk);
        if let Some((title, msg)) = alert {
            self.push_notice(Kind::Disk, Some(title), msg, None, cx);
        }
        cx.notify();
    }

    /// "… spostata nel Cestino · Annulla" per [`UNDO_FOR`].
    pub(super) fn show_undo(&mut self, msg: String, action: Action, cx: &mut Context<Self>) -> u64 {
        let id = self.push_notice(Kind::Undo, None, msg, Some(action), cx);
        self.expire_notice(id, UNDO_FOR, cx);
        id
    }

    fn push_notice(
        &mut self,
        kind: Kind,
        title: Option<String>,
        msg: String,
        action: Option<Action>,
        cx: &mut Context<Self>,
    ) -> u64 {
        let msg: SharedString = msg.into();
        // Lo stesso errore due volte non si impila.
        if let Some(n) = self
            .notices
            .iter()
            .find(|n| n.kind == kind && n.msg == msg && n.action == action)
        {
            return n.id;
        }
        self.notice_seq += 1;
        let id = self.notice_seq;
        self.notices.push(Notice {
            id,
            kind,
            title: title.map(Into::into),
            msg,
            action,
        });
        while self.notices.len() > MAX {
            // Prima le conferme, poi il più vecchio.
            let i = self
                .notices
                .iter()
                .position(|n| n.kind == Kind::Info)
                .unwrap_or(0);
            let gone = self.notices.remove(i);
            self.notice_gone(&gone, cx);
        }
        cx.notify();
        id
    }

    fn expire_notice(&mut self, id: u64, after: Duration, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(after).await;
            let _ = this.update(cx, |r, cx| r.close_notice_id(id, cx));
        })
        .detach();
    }

    /// Toglie un avviso; per un "Annulla" delle clip vuol dire confermare
    /// l'eliminazione.
    pub(super) fn close_notice_id(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(i) = self.notices.iter().position(|n| n.id == id) {
            let gone = self.notices.remove(i);
            self.notice_gone(&gone, cx);
            cx.notify();
        }
    }

    fn notice_gone(&mut self, n: &Notice, cx: &mut Context<Self>) {
        if let Some(Action::UndoClips(token)) = n.action {
            self.commit_delete(token, cx);
        }
    }

    /// Esc: chiude l'ultimo avviso. `true` se ce n'era uno.
    pub(super) fn close_notice(&mut self, cx: &mut Context<Self>) -> bool {
        match self.notices.last().map(|n| n.id) {
            Some(id) => {
                self.close_notice_id(id, cx);
                true
            }
            None => false,
        }
    }

    fn run_notice(&mut self, id: u64, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        // Senza passare da `notice_gone`: Annulla non deve confermare.
        self.notices.retain(|n| n.id != id);
        match action {
            Action::RetryUpload(clip) => self.start_upload(clip, cx),
            Action::RetryExport(upload) => self.start_export(upload, cx),
            Action::RetryTrim {
                id,
                start_us,
                end_us,
            } => {
                if let Some(clip) = super::menu::clip_by_id(cx, id) {
                    self.trim(id, clip.path, start_us, end_us, cx);
                }
            }
            Action::Restar(clip) => {
                let lib = &cx.global::<Ui>().library;
                lib.send(Job::SetFavorite(vec![clip], true));
                self.selected = Some(clip);
                self.clips.follow = true;
            }
            Action::UndoClips(token) => {
                self.pending_delete.retain(|(t, _)| *t != token);
            }
            Action::UndoProject => self.proj_undo(cx),
            Action::RestartProject(clip) => self.restart_project(clip, window, cx),
        }
        cx.notify();
    }

    /// Elimina subito dalla vista, nel Cestino solo allo scadere di Annulla.
    pub(super) fn delete_clips(&mut self, ids: Vec<i64>, cx: &mut Context<Self>) {
        if ids.is_empty() {
            return;
        }
        let msg = match ids.as_slice() {
            [id] => {
                let name = cx
                    .global::<Ui>()
                    .library
                    .snapshot()
                    .iter()
                    .find(|c| c.id == *id)
                    .map(clipping_core::library::display_title)
                    .unwrap_or_default();
                format!("«{name}» spostata nel Cestino")
            }
            _ => format!("{} clip spostate nel Cestino", ids.len()),
        };
        let msg = match (self.projects_using(&ids, cx), ids.len()) {
            (0, _) => msg,
            (1, 1) => format!("{msg}. Un altro progetto la usa: lì mancherà."),
            (n, 1) => format!("{msg}. Altri {n} progetti la usano: lì mancherà."),
            (1, _) => format!("{msg}. Un altro progetto ne usa qualcuna: lì mancherà."),
            (n, _) => format!("{msg}. Altri {n} progetti ne usano qualcuna: lì mancherà."),
        };
        self.leave_clips(&ids);
        // Il gettone è l'id dell'avviso che verrà creato.
        let token = self.notice_seq + 1;
        self.pending_delete.push((token, ids));
        self.show_undo(msg, Action::UndoClips(token), cx);
    }

    /// `ids` escono dall'elenco: se c'è quella in primo piano tocca alla clip
    /// dopo, o a quella prima.
    pub(super) fn leave_clips(&mut self, ids: &[i64]) {
        if let Some(i) = (self.clips.shown.filter(|s| ids.contains(s)))
            .and_then(|s| self.clips.nav.iter().position(|x| *x == s))
        {
            let (before, after) = self.clips.nav.split_at(i);
            self.selected = after
                .iter()
                .chain(before.iter().rev())
                .find(|x| !ids.contains(x))
                .copied();
            self.clips.follow = true;
        }
        self.multi.retain(|m| !ids.contains(m));
    }

    fn commit_delete(&mut self, token: u64, cx: &mut Context<Self>) {
        if let Some(i) = self.pending_delete.iter().position(|(t, _)| *t == token) {
            let (_, ids) = self.pending_delete.remove(i);
            for id in ids {
                cx.global::<Ui>().library.send(Job::Delete(id));
            }
        }
    }

    /// Clip in attesa di Cestino: le pagine non le mostrano.
    pub(super) fn is_pending_delete(&self, id: i64) -> bool {
        self.pending_delete.iter().any(|(_, ids)| ids.contains(&id))
    }

    pub(super) fn render_notice(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.notices.is_empty() {
            return None;
        }
        let mut stack = div()
            .absolute()
            .right(px(PAD))
            // Sopra la striscia delle clip o la barra della griglia.
            .bottom(px(match self.page {
                super::shell::Page::Home => super::home::TODO_H + 12.,
                super::shell::Page::Clips if self.clips.grid => 92.,
                super::shell::Page::Clips => super::stage::STRIP_H + 12.,
                _ => 28.,
            }))
            .w(px(440.))
            .flex()
            .flex_col()
            .gap(px(10.));
        for n in self.notices.clone() {
            stack = stack.child(self.notice_card(n, cx));
        }
        Some(stack.into_any_element())
    }

    fn notice_card(&mut self, n: Notice, cx: &mut Context<Self>) -> impl IntoElement {
        let (border, icon, icon_color) = match n.kind {
            Kind::Error | Kind::Disk => (theme::danger(), "alert", theme::danger()),
            Kind::Info => (theme::ok(), "check", theme::ok()),
            Kind::Undo if matches!(n.action, Some(Action::Restar(_))) => {
                (theme::line_menu(), "star", theme::muted())
            }
            Kind::Undo => (theme::line_menu(), "trash", theme::muted()),
        };
        let id = n.id;
        let inline = n.kind == Kind::Undo;
        let action = n.action.map(|a| {
            super::widgets::button(("notice-act", id), a.label())
                .when(inline, |d| d.flex_none())
                .on_click(cx.listener(move |this, _, w, cx| this.run_notice(id, a, w, cx)))
        });
        // "Annulla" sta sulla riga; "Riprova" sotto il messaggio.
        let (side_action, below_action) = if inline {
            (action, None)
        } else {
            (None, action)
        };
        let body = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(2.))
            .when_some(n.title.clone(), |d, t| {
                d.child(div().font_weight(FontWeight::SEMIBOLD).child(t))
            })
            .child(
                div()
                    .when(inline, |d| d.line_clamp(2))
                    .text_color(if n.title.is_some() {
                        theme::muted()
                    } else {
                        theme::bone()
                    })
                    .child(n.msg.clone()),
            )
            .when_some(below_action, |d, a| d.child(div().pt(px(8.)).child(a)));
        div()
            .id(("notice", id))
            .occlude()
            .pl(px(16.))
            .pr(px(8.))
            .py(px(if inline { 8. } else { 12. }))
            .rounded(px(16.))
            .bg(theme::raised())
            .border_1()
            .border_color(border)
            .shadow_lg()
            .flex()
            .when(inline, |d| d.items_center())
            .when(!inline, |d| d.items_start())
            .gap(px(12.))
            .child(
                svg()
                    .path(theme::icon(icon))
                    .size(px(18.))
                    .when(!inline, |d| d.mt(px(1.)))
                    .flex_none()
                    .text_color(icon_color),
            )
            .child(body)
            .children(side_action)
            .when(matches!(n.kind, Kind::Error | Kind::Disk), |d| {
                d.child(
                    div()
                        .id(("notice-close", id))
                        .size(px(28.))
                        .flex_none()
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::hover_strong()))
                        .child(
                            svg()
                                .path(theme::icon("x"))
                                .size(px(16.))
                                .text_color(theme::muted()),
                        )
                        .tooltip(tip("Chiudi"))
                        .on_click(cx.listener(move |this, _, _, cx| this.close_notice_id(id, cx))),
                )
            })
    }
}
