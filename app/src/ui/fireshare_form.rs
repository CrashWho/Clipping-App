//! Impostazioni › Fireshare: indirizzo, token (nel Credential Manager) e
//! prova della connessione.

use gpui::{
    AnyElement, AppContext, Context, Entity, FontWeight, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Subscription, div, prelude::FluentBuilder, px,
};

use super::input::{InputEvent, TextInput};
use super::shell::Root;
use super::widgets::{button, row};
use super::{Ui, theme};

/// Esito di "Prova connessione".
#[derive(Clone)]
enum Check {
    Idle,
    Running,
    Ok(String),
    Err(String),
}

pub struct FireshareForm {
    url: Option<(Entity<TextInput>, Subscription)>,
    token: Option<(Entity<TextInput>, Subscription)>,
    has_token: bool,
    check: Check,
}

impl FireshareForm {
    pub fn load() -> Self {
        FireshareForm {
            url: None,
            token: None,
            has_token: crate::secret::token_get().is_some(),
            check: Check::Idle,
        }
    }
}

/// Campo di testo con bordo, largo quanto la colonna.
pub(super) fn field(input: Entity<TextInput>) -> gpui::Div {
    div()
        .w_full()
        .h(px(32.))
        .px(px(10.))
        .flex()
        .items_center()
        .rounded_full()
        .bg(theme::graphite())
        .border_1()
        .border_color(theme::line_strong())
        .font_family(theme::MONO)
        .text_size(px(12.5))
        .child(input)
}

impl Root {
    fn refresh_ready(cx: &mut Context<Self>) {
        cx.global_mut::<Ui>().fireshare_ready = super::fireshare_ready();
    }

    fn save_token(&mut self, cx: &mut Context<Self>) {
        let Some((input, _)) = &self.settings.fs.token else {
            return;
        };
        let text = input.read(cx).text().trim().to_string();
        if text.is_empty() {
            self.show_error("Incolla prima il token.".into(), cx);
            return;
        }
        match crate::secret::token_set(&text) {
            Ok(()) => {
                self.settings.fs.has_token = true;
                self.settings.fs.token = None;
                self.settings.fs.check = Check::Idle;
                Self::refresh_ready(cx);
            }
            Err(e) => self.show_error(format!("Non riesco a salvare il token: {e}"), cx),
        }
        cx.notify();
    }

    fn remove_token(&mut self, cx: &mut Context<Self>) {
        crate::secret::token_clear();
        self.settings.fs.has_token = false;
        self.settings.fs.check = Check::Idle;
        Self::refresh_ready(cx);
        cx.notify();
    }

    fn test_connection(&mut self, cx: &mut Context<Self>) {
        let url = self.settings.cfg.fireshare_url.clone();
        let Some(token) = crate::secret::token_get() else {
            self.settings.fs.check = Check::Err("Salva prima il token.".into());
            cx.notify();
            return;
        };
        if url.is_empty() {
            self.settings.fs.check = Check::Err("Scrivi prima l'indirizzo.".into());
            cx.notify();
            return;
        }
        self.settings.fs.check = Check::Running;
        cx.notify();
        let task = cx
            .background_executor()
            .spawn(async move { clipping_share::Fireshare::new(&url, &token).check() });
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |r, cx| {
                r.settings.fs.check = match res {
                    Ok(user) if user.is_empty() => Check::Ok("Connesso".into()),
                    Ok(user) => Check::Ok(format!("Connesso come {user}")),
                    Err(e) => Check::Err(e.to_string()),
                };
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn fireshare_rows(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        if self.settings.fs.url.is_none() {
            let current = self.settings.cfg.fireshare_url.clone();
            let input = cx.new(|cx| {
                let mut t = TextInput::new("https://clip.example.org", cx);
                t.set_text(&current, cx);
                t
            });
            let sub = cx.subscribe(&input, |this, input, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Changed | InputEvent::Submit) {
                    let text = input.read(cx).text().to_string();
                    this.change(|c| c.fireshare_url = text, cx);
                    this.settings.fs.check = Check::Idle;
                }
            });
            self.settings.fs.url = Some((input, sub));
        }
        if !self.settings.fs.has_token && self.settings.fs.token.is_none() {
            let input = cx.new(|cx| {
                let mut t = TextInput::new("Incolla qui il token", cx);
                t.set_masked(true);
                t
            });
            let sub = cx.subscribe(&input, |this, _, ev: &InputEvent, cx| {
                if matches!(ev, InputEvent::Submit) {
                    this.save_token(cx);
                }
            });
            self.settings.fs.token = Some((input, sub));
        }
        let url_input = self.settings.fs.url.as_ref().map(|u| u.0.clone());
        let token_control: AnyElement = if self.settings.fs.has_token {
            div()
                .flex()
                .items_center()
                .gap(px(12.))
                .child(div().text_color(theme::muted()).child(if cfg!(windows) {
                    "Salvato nelle credenziali di Windows"
                } else {
                    "Salvato cifrato su questo PC"
                }))
                .child(
                    button("fs-token-del", "Rimuovi")
                        .on_click(cx.listener(|this, _, _, cx| this.remove_token(cx))),
                )
                .into_any_element()
        } else {
            let input = self.settings.fs.token.as_ref().map(|t| t.0.clone());
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .when_some(input, |d, i| d.child(div().flex_1().child(field(i))))
                .child(
                    button("fs-token-save", "Salva")
                        .on_click(cx.listener(|this, _, _, cx| this.save_token(cx))),
                )
                .into_any_element()
        };
        let (status, color): (SharedString, _) = match &self.settings.fs.check {
            Check::Idle => ("".into(), theme::muted()),
            Check::Running => ("Provo…".into(), theme::muted()),
            Check::Ok(m) => (m.clone().into(), theme::ok()),
            Check::Err(m) => (m.clone().into(), theme::danger()),
        };
        vec![
            row(
                "Indirizzo del server",
                // Con http il token di upload viaggia in chiaro.
                Some(if self.settings.cfg.fireshare_url.starts_with("http://") {
                    "Attenzione: senza https il token passa in chiaro sulla rete"
                } else {
                    "Il tuo Fireshare"
                }),
                div().when_some(url_input, |d, i| d.child(field(i))),
            )
            .into_any_element(),
            row(
                "Token di upload",
                Some("Crealo nel tuo Fireshare, tra i token di upload"),
                token_control,
            )
            .into_any_element(),
            row(
                "Connessione",
                None,
                div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(8.))
                    .child(
                        button("fs-check", "Prova connessione")
                            .on_click(cx.listener(|this, _, _, cx| this.test_connection(cx))),
                    )
                    .when(!status.is_empty(), |d| {
                        d.child(
                            div()
                                .text_color(color)
                                .font_weight(FontWeight::MEDIUM)
                                .child(status),
                        )
                    }),
            )
            .into_any_element(),
        ]
    }
}
