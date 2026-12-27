//! Impostazioni → Spazio: quanto pesano le clip, gioco per gioco, e la
//! pulizia automatica.

use std::sync::Arc;

use clipping_core::cleanup::{GB, Plan, Used, plan};
use clipping_core::library::{Clip, fmt_day, fmt_size};
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, deferred, div, prelude::FluentBuilder, px, relative,
};

use super::settings::Knob;
use super::shell::Root;
use super::widgets::{button, dialog_box, scrim, toggle};
use super::{Ui, theme};
use crate::library::Job;
use crate::ui_logic::{by_game, limit_note};

/// Dati della sezione, letti in sottofondo.
#[derive(Default)]
pub struct SpaceView {
    /// Clip per cui valgono `used` e `free` (`None` = da rileggere).
    seen: Option<Arc<Vec<Clip>>>,
    /// Clip usate nei progetti, o perché non si possono sapere.
    used: Option<Result<Used, String>>,
    free: Option<u64>,
    /// Conferma "Accendere la pulizia?" aperta.
    pub ask: bool,
}

impl SpaceView {
    pub fn reload(&mut self) {
        self.seen = None;
    }
}

impl Root {
    /// Rilegge progetti e spazio libero se le clip sono cambiate.
    fn space_refresh(&mut self, cx: &mut Context<Self>) {
        let ui = cx.global::<Ui>();
        let (clips, root) = (ui.library.snapshot(), ui.root.clone());
        let view = &mut self.settings.space;
        if view.seen.as_ref().is_some_and(|s| Arc::ptr_eq(s, &clips)) {
            return;
        }
        view.seen = Some(clips.clone());
        let read = cx.background_executor().spawn(async move {
            let used = Used::read(&clips, &root).map_err(|e| e.to_string());
            (used, crate::disk::free_bytes(&root))
        });
        cx.spawn(async move |this, cx| {
            let (used, free) = read.await;
            let _ = this.update(cx, |r, cx| {
                r.settings.space.used = Some(used);
                r.settings.space.free = free;
                cx.notify();
            });
        })
        .detach();
    }

    /// Cosa farebbe la pulizia col limite scelto.
    fn space_plan(&self, clips: &[Clip]) -> Option<Plan> {
        let used = self.settings.space.used.as_ref()?.as_ref().ok()?;
        let limit = u64::from(self.settings.cfg.cleanup_gb) * GB;
        Some(plan(clips, used, limit, chrono::Local::now().naive_local()))
    }

    /// Peso totale, barra per gioco e legenda.
    pub(super) fn space_usage(&mut self, cx: &mut Context<Self>) -> AnyElement {
        self.space_refresh(cx);
        let clips = cx.global::<Ui>().library.snapshot();
        let games = by_game(&clips, 5);
        let total: u64 = games.iter().map(|(_, b)| b).sum();
        let mut bar = div().h(px(14.)).w_full().flex().gap(px(3.));
        let mut legend = div().flex().flex_wrap().gap_x(px(28.)).gap_y(px(8.));
        for (game, bytes) in &games {
            let color: gpui::Hsla = match game {
                Some(g) => gpui::hsla(theme::game_hue(g), 0.45, 0.58, 1.),
                None => theme::dim().into(),
            };
            bar = bar.child(
                div()
                    .h_full()
                    .w(relative(*bytes as f32 / total.max(1) as f32))
                    .min_w(px(6.))
                    .rounded(px(5.))
                    .bg(color),
            );
            legend = legend.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(div().size(px(10.)).flex_none().rounded(px(3.)).bg(color))
                    .child(game.clone().unwrap_or_else(|| "Altri giochi".into()))
                    .child(div().text_color(theme::dim()).child(fmt_size(*bytes))),
            );
        }
        let free = self
            .settings
            .space
            .free
            .map(|f| format!("di clip. Sul disco restano liberi {}.", fmt_size(f)));
        div()
            .mb(px(14.))
            .p(px(24.))
            .rounded(px(22.))
            .bg(theme::surf())
            .flex()
            .flex_col()
            .gap(px(16.))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_baseline()
                    .gap_x(px(12.))
                    .child(
                        div()
                            .font_family(theme::DISPLAY)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(52.))
                            .line_height(px(56.))
                            .whitespace_nowrap()
                            .child(fmt_size(total)),
                    )
                    .child(
                        div()
                            .pb(px(8.))
                            .text_size(px(14.))
                            .text_color(theme::muted())
                            .child(free.unwrap_or_else(|| "di clip.".into())),
                    ),
            )
            .when(total > 0, |d| d.child(bar).child(legend))
            .into_any_element()
    }

    pub(super) fn space_rows(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let lib = cx.global::<Ui>().library.clone();
        let (clips, state) = (lib.snapshot(), lib.cleanup());
        let on = state.limit.is_some();
        let plan = self.space_plan(&clips);
        let problem = match (&state.problem, &self.settings.space.used) {
            (Some(p), _) => Some(p.clone()),
            (None, Some(Err(p))) => Some(p.clone()),
            _ => None,
        };
        let today = chrono::Local::now().date_naive();
        let first = clips.iter().filter_map(|c| c.expires).min().map(|t| {
            if t.date() <= today {
                "oggi".to_string()
            } else {
                format!("il {}", fmt_day(t.date(), today))
            }
        });
        let gb = self.settings.cfg.cleanup_gb;
        let note = plan
            .as_ref()
            .map(|p| limit_note(p, u64::from(gb) * GB, on, first.as_deref()))
            .unwrap_or_default();
        let kept = plan
            .as_ref()
            .map_or("…".into(), |p| format!("{} clip", p.kept));
        let knob = self.knob(Knob::Cleanup, cx);
        let value: AnyElement = match &self.settings.editing {
            Some((Knob::Cleanup, input, _)) => div()
                .w(px(84.))
                .h(px(34.))
                .px(px(10.))
                .flex()
                .items_center()
                .rounded(px(10.))
                .bg(theme::graphite())
                .border_1()
                .border_color(theme::bone())
                .text_size(px(18.))
                .child(input.clone())
                .into_any_element(),
            _ => div()
                .id("value-cleanup")
                .cursor_text()
                .child(big(format!("{gb} GB")))
                .tooltip(super::shell::tip("Clic per scrivere il valore"))
                .on_click(
                    cx.listener(|this, _, window, cx| this.start_typing(Knob::Cleanup, window, cx)),
                )
                .into_any_element(),
        };
        vec![
            line(
                "Pulizia automatica",
                match problem {
                    Some(p) => div().text_color(theme::danger()).child(p),
                    None => div().child(
                        "Oltre il limite, le clip più vecchie vanno in scadenza. \
                         Dopo 7 giorni sono eliminate per sempre.",
                    ),
                },
                // Il margine interno del toggle non sposta il bordo destro.
                div().mr(px(-10.)).child(toggle(
                    "cleanup-on",
                    on,
                    "",
                    move |this, _, cx| this.toggle_cleanup(on, cx),
                    cx,
                )),
            ),
            line(
                "Limite",
                div().child(note),
                div()
                    .flex()
                    .items_center()
                    .gap(px(16.))
                    .child(div().w(px(200.)).child(knob))
                    .child(
                        div()
                            .w(px(104.))
                            .flex()
                            .justify_end()
                            .child(div().child(value)),
                    ),
            ),
            line(
                "Mai eliminate",
                div().child(
                    "Preferite, rinominate, caricate su Fireshare, usate in un progetto, tagli, \
                     export e video non registrati da Clipping",
                ),
                big(kept),
            ),
        ]
    }

    fn toggle_cleanup(&mut self, on: bool, cx: &mut Context<Self>) {
        if on {
            cx.global::<Ui>().library.send(Job::SetCleanup(None));
            return;
        }
        let clips = cx.global::<Ui>().library.snapshot();
        match self.space_plan(&clips) {
            Some(p) if p.over.is_empty() => self.start_cleanup(cx),
            Some(_) => {
                self.settings.space.ask = true;
                cx.notify();
            }
            // Un progetto non si legge: accesa resterebbe ferma.
            None => {
                if let Some(Err(why)) = &self.settings.space.used {
                    let why = why.clone();
                    self.show_error(why, cx);
                }
            }
        }
    }

    fn start_cleanup(&mut self, cx: &mut Context<Self>) {
        self.settings.space.ask = false;
        let gb = self.settings.cfg.cleanup_gb;
        cx.global::<Ui>().library.send(Job::SetCleanup(Some(gb)));
        cx.notify();
    }

    /// "Accendere la pulizia automatica?" con quante clip andrebbero via.
    pub(super) fn render_space_dialog(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.settings.space.ask {
            return None;
        }
        let clips = cx.global::<Ui>().library.snapshot();
        let p = self.space_plan(&clips)?;
        let n = p.over.len();
        let text = format!(
            "{n} clip ({}) {} in scadenza adesso. Tra 7 giorni {} per sempre, senza \
             passare dal Cestino. Fino ad allora le tieni con la stella.",
            fmt_size(p.over_bytes),
            if n == 1 { "va" } else { "vanno" },
            if n == 1 {
                "è eliminata"
            } else {
                "sono eliminate"
            },
        );
        let close = |this: &mut Root, cx: &mut Context<Root>| {
            this.settings.space.ask = false;
            cx.notify();
        };
        Some(
            deferred(
                scrim("space-scrim")
                    .on_click(cx.listener(move |this, _, _, cx| close(this, cx)))
                    .child(
                        dialog_box("space-ask", 460., 14.)
                            .child(
                                div()
                                    .font_family(theme::DISPLAY)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(18.))
                                    .line_height(px(24.))
                                    .child("Accendere la pulizia automatica?"),
                            )
                            .child(
                                div()
                                    .text_size(px(14.))
                                    .line_height(px(21.))
                                    .text_color(theme::muted())
                                    .child(text),
                            )
                            .child(
                                div()
                                    .mt(px(4.))
                                    .flex()
                                    .justify_end()
                                    .gap(px(8.))
                                    .child(button("space-no", "Annulla").on_click(
                                        cx.listener(move |this, _, _, cx| close(this, cx)),
                                    ))
                                    .child(
                                        super::player::primary_button(
                                            "space-yes",
                                            "clock",
                                            "Accendi",
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.start_cleanup(cx)),
                                        ),
                                    ),
                            ),
                    ),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }
}

fn big(text: String) -> gpui::Div {
    div()
        .font_family(theme::DISPLAY)
        .font_weight(FontWeight::SEMIBOLD)
        .text_size(px(24.))
        .line_height(px(30.))
        .whitespace_nowrap()
        .child(text)
}

/// Riga: nome e nota a sinistra, controllo a destra.
fn line(label: &'static str, note: gpui::Div, control: impl IntoElement) -> AnyElement {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(px(24.))
        .gap_y(px(10.))
        .py(px(18.))
        .border_t_1()
        .border_color(theme::line())
        .child(
            div()
                .flex_1()
                .min_w(px(260.))
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(label),
                )
                .child(
                    div()
                        .mt(px(2.))
                        .text_size(px(13.))
                        .text_color(theme::muted())
                        .child(note),
                ),
        )
        .child(div().flex_none().child(control))
        .into_any_element()
}
