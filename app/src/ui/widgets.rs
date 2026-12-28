//! Controlli delle impostazioni: riquadro, riga, slider, interruttore, scelta a segmenti.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    Bounds, Context, ElementId, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, Pixels, Rgba, SharedString, StatefulInteractiveElement, Styled, Window, canvas,
    div, prelude::FluentBuilder, px, relative, svg,
};

use super::shell::Root;
use super::theme;

/// Larghezza minima del controllo di una riga: sotto va a capo.
const CONTROL_MIN_W: Pixels = px(320.);

/// Riga del modulo: etichetta e nota a sinistra (260px), controllo a destra.
/// In finestra stretta (es. colonna di niri) il controllo va sotto.
pub fn row(label: &str, note: Option<&str>, control: impl IntoElement) -> impl IntoElement {
    div()
        .flex()
        .flex_wrap()
        .gap_x(px(24.))
        .gap_y(px(10.))
        .py(px(16.))
        .border_t_1()
        .border_color(theme::line())
        .child(
            div()
                .w(px(260.))
                .flex_none()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(px(14.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(label.to_string()),
                )
                .when_some(note, |d, n| {
                    d.child(
                        div()
                            .text_size(px(12.))
                            .text_color(theme::dim())
                            .child(n.to_string()),
                    )
                }),
        )
        .child(div().flex_1().min_w(CONTROL_MIN_W).child(control))
}

/// Riga di un riquadro: nome e nota a sinistra, controllo a destra; sotto se
/// non c'è posto.
pub fn option(label: &str, note: Option<&str>, control: impl IntoElement) -> gpui::AnyElement {
    option_with(
        label,
        note.map(|n| div().child(n.to_string()).into_any_element()),
        control,
    )
}

/// Come [`option`], con una nota fatta a mano.
pub fn option_with(
    label: &str,
    note: Option<gpui::AnyElement>,
    control: impl IntoElement,
) -> gpui::AnyElement {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(px(20.))
        .gap_y(px(10.))
        .py(px(13.))
        .border_t_1()
        .border_color(theme::line())
        .child(
            div()
                .flex_1()
                .min_w(px(150.))
                .child(
                    div()
                        .text_size(px(14.))
                        .line_height(px(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(label.to_string()),
                )
                .when_some(note, |d, n| {
                    d.child(div().text_color(theme::muted()).child(n))
                }),
        )
        .child(div().flex_none().child(control))
        .into_any_element()
}

/// Riquadro delle impostazioni con un titolo e le sue righe.
pub fn panel(title: Option<&str>, rows: Vec<gpui::AnyElement>) -> gpui::Div {
    div()
        .rounded(px(20.))
        .bg(theme::surf())
        .px(px(22.))
        .pt(px(if title.is_some() { 16. } else { 5. }))
        .pb(px(5.))
        .when_some(title, |d, t| {
            d.child(
                div()
                    .mb(px(4.))
                    .font_family(theme::DISPLAY)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(16.))
                    .line_height(px(24.))
                    .child(t.to_string()),
            )
        })
        // Le righe hanno una linea sopra: quella della prima finisce sotto il
        // bordo e non si vede.
        .child(
            div()
                .overflow_hidden()
                .child(div().mt(px(-1.)).flex().flex_col().children(rows)),
        )
}

/// Slider orizzontale. `track` riceve i limiti della barra a ogni frame, così
/// il trascinamento (gestito da [`Root`]) sa dove cade il mouse.
pub fn slider(
    id: impl Into<ElementId>,
    fraction: f32,
    track: Rc<Cell<Bounds<Pixels>>>,
    // (radice, x del mouse, clic consecutivi, contesto)
    on_down: impl Fn(&mut Root, Pixels, usize, &mut Context<Root>) + 'static,
    cx: &mut Context<Root>,
) -> impl IntoElement {
    slider_on(
        id,
        fraction,
        track,
        (theme::raised(), theme::surf()),
        on_down,
        cx,
    )
}

/// Come [`slider`], con i colori di barra e fondo (per le finestrelle, che
/// sono già sul colore rialzato).
pub fn slider_on(
    id: impl Into<ElementId>,
    fraction: f32,
    track: Rc<Cell<Bounds<Pixels>>>,
    (bar, surface): (Rgba, Rgba),
    on_down: impl Fn(&mut Root, Pixels, usize, &mut Context<Root>) + 'static,
    cx: &mut Context<Root>,
) -> impl IntoElement {
    let f = fraction.clamp(0.0, 1.0);
    let cell = track.clone();
    div()
        .id(id)
        .relative()
        .h(px(22.))
        .w_full()
        .cursor_pointer()
        .child(
            canvas(move |b, _, _| cell.set(b), |_, _, _, _| {})
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
        )
        .child(
            div()
                .absolute()
                .left_0()
                .right_0()
                .top(px(8.))
                .h(px(6.))
                .rounded_full()
                .bg(bar),
        )
        .child(
            div()
                .absolute()
                .left_0()
                .top(px(8.))
                .h(px(6.))
                .w(relative(f))
                .rounded_full()
                .bg(theme::bone()),
        )
        .child(
            div()
                .absolute()
                .top(px(0.))
                .left(relative(f))
                .ml(px(-11.))
                .size(px(22.))
                .rounded_full()
                .bg(theme::bone())
                .border_4()
                .border_color(surface),
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                on_down(this, ev.position.x, ev.click_count, cx)
            }),
        )
}

/// Frazione 0..1 di `x` sulla barra.
pub fn fraction_at(track: Bounds<Pixels>, x: Pixels) -> f32 {
    let w = f32::from(track.size.width);
    if w <= 0.0 {
        return 0.0;
    }
    ((f32::from(x) - f32::from(track.origin.x)) / w).clamp(0.0, 1.0)
}

/// Interruttore: avorio quando è acceso (l'arancio resta per il salvataggio).
pub fn toggle(
    id: impl Into<ElementId>,
    on: bool,
    label: &str,
    click: impl Fn(&mut Root, &mut Window, &mut Context<Root>) + 'static,
    cx: &mut Context<Root>,
) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(10.))
        .text_color(theme::muted())
        .cursor_pointer()
        .child(
            div()
                .relative()
                .w(px(34.))
                .h(px(20.))
                .flex_none()
                .rounded_full()
                .bg(if on { theme::bone() } else { theme::raised() })
                .border_1()
                .border_color(if on { theme::bone() } else { theme::line() })
                .child(
                    div()
                        .absolute()
                        .top(px(2.))
                        .when(on, |d| d.right(px(2.)))
                        .when(!on, |d| d.left(px(2.)))
                        .size(px(14.))
                        .rounded_full()
                        .bg(if on {
                            theme::graphite()
                        } else {
                            theme::muted()
                        }),
                ),
        )
        .when(!label.is_empty(), |d| d.child(label.to_string()))
        .on_click(cx.listener(move |this, _, window, cx| click(this, window, cx)))
}

/// Scelta a segmenti (HEVC / H.264 e simili).
pub fn segmented<T: Copy + PartialEq + 'static>(
    id: &str,
    options: &[(T, SharedString)],
    current: T,
    pick: impl Fn(&mut Root, T, &mut Context<Root>) + Clone + 'static,
    cx: &mut Context<Root>,
) -> impl IntoElement {
    segmented_with(id, options, current, &[], pick, cx)
}

/// Come [`segmented`], con le opzioni in `disabled` in grigio e non cliccabili.
pub fn segmented_with<T: Copy + PartialEq + 'static>(
    id: &str,
    options: &[(T, SharedString)],
    current: T,
    disabled: &[T],
    pick: impl Fn(&mut Root, T, &mut Context<Root>) + Clone + 'static,
    cx: &mut Context<Root>,
) -> impl IntoElement {
    segments(id, options, current, disabled, 14.0, pick, cx)
}

/// Come [`segmented`], più stretto: per i pannelli dell'editor.
pub fn segmented_small<T: Copy + PartialEq + 'static>(
    id: &str,
    options: &[(T, SharedString)],
    current: T,
    pick: impl Fn(&mut Root, T, &mut Context<Root>) + Clone + 'static,
    cx: &mut Context<Root>,
) -> impl IntoElement {
    div()
        .text_size(px(12.))
        .child(segments(id, options, current, &[], 10.0, pick, cx))
}

fn segments<T: Copy + PartialEq + 'static>(
    id: &str,
    options: &[(T, SharedString)],
    current: T,
    disabled: &[T],
    pad: f32,
    pick: impl Fn(&mut Root, T, &mut Context<Root>) + Clone + 'static,
    cx: &mut Context<Root>,
) -> impl IntoElement {
    let mut seg = div()
        .flex()
        .gap(px(2.))
        .p(px(3.))
        .rounded_full()
        .bg(theme::raised());
    for (i, (value, label)) in options.iter().enumerate() {
        let on = *value == current;
        let value = *value;
        let pick = pick.clone();
        let item = div()
            .id(SharedString::from(format!("{id}-{i}")))
            .px(px(pad))
            .py(px(6.))
            .rounded_full()
            .font_weight(FontWeight::MEDIUM);
        if disabled.contains(&value) {
            seg = seg.child(item.text_color(theme::dim()).child(label.clone()));
            continue;
        }
        seg = seg.child(
            item.cursor_pointer()
                .when(on, |d| d.bg(theme::bone()).text_color(theme::graphite()))
                .when(!on, |d| {
                    d.text_color(theme::muted())
                        .hover(|s| s.text_color(theme::bone()))
                })
                .child(label.clone())
                .on_click(cx.listener(move |this, _, _, cx| pick(this, value, cx))),
        );
    }
    div().flex().child(seg)
}

/// Menu a tendina: mostra la voce scelta; un clic apre l'elenco sopra il
/// resto della pagina, un clic su una voce (o fuori) lo chiude.
#[allow(clippy::too_many_arguments)]
pub fn dropdown(
    id: &'static str,
    options: &[SharedString],
    current: usize,
    open: bool,
    toggle: impl Fn(&mut Root, &mut Context<Root>) + Clone + 'static,
    pick: impl Fn(&mut Root, usize, &mut Context<Root>) + Clone + 'static,
    cx: &mut Context<Root>,
) -> impl IntoElement {
    use gpui::{Animation, AnimationExt, Transformation, ease_out_quint, percentage};
    use std::time::Duration;

    let label = options.get(current).cloned().unwrap_or_default();
    let t = toggle.clone();
    // Riga in testa: valore scelto e freccia (girata quando è aperto).
    let head = div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(10.))
        .px(px(14.))
        .py(px(7.))
        .rounded_full()
        .cursor_pointer()
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme::bone())
        .hover(|s| s.bg(theme::hover()))
        .child(div().flex_1().truncate().child(label))
        .child(
            gpui::svg()
                .path(theme::icon("chev"))
                .size(px(14.))
                .flex_none()
                .text_color(theme::muted())
                .when(open, |s| {
                    s.with_transformation(Transformation::rotate(percentage(0.5)))
                }),
        )
        .on_click(cx.listener(move |this, _, _, cx| t(this, cx)));

    // Il menu non si apre sopra: la pillola si allunga e le altre voci
    // compaiono dentro, spingendo giù quello che c'è sotto.
    let mut shell = div()
        .id(SharedString::from(format!("{id}-box")))
        .w(px(250.))
        .flex()
        .flex_col()
        .bg(theme::raised())
        .border_1()
        .border_color(if open {
            theme::line_strong()
        } else {
            theme::line()
        })
        .hover(|s| s.border_color(theme::line_strong()))
        .when(!open, |d| d.rounded_full())
        .when(open, |d| d.rounded(px(19.)).p(px(3.)))
        .child(head);
    if open {
        let close = toggle.clone();
        shell = shell.on_mouse_down_out(cx.listener(move |this, _, _, cx| close(this, cx)));
        let mut list = div()
            .flex()
            .flex_col()
            .gap(px(2.))
            .pt(px(4.))
            .mt(px(3.))
            .border_t_1()
            .border_color(theme::line());
        for (i, label) in options.iter().enumerate().filter(|(i, _)| *i != current) {
            let pick = pick.clone();
            let toggle = toggle.clone();
            list = list.child(
                div()
                    .id(SharedString::from(format!("{id}-{i}")))
                    .px(px(14.))
                    .py(px(7.))
                    .rounded_full()
                    .truncate()
                    .cursor_pointer()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme::muted())
                    .hover(|s| s.bg(theme::hover()).text_color(theme::bone()))
                    .child(label.clone())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        toggle(this, cx);
                        pick(this, i, cx);
                    })),
            );
        }
        shell = shell.child(list.with_animation(
            SharedString::from(format!("{id}-in")),
            Animation::new(Duration::from_millis(180)).with_easing(ease_out_quint()),
            |d, t| d.opacity(t).mt(px(3. - 6. * (1. - t))),
        ));
    }
    shell
}

/// Tasto secondario (Cambia…, Apri).
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .h(px(34.))
        .px(px(16.))
        .flex()
        .items_center()
        .rounded_full()
        .bg(theme::raised())
        .text_color(theme::bone())
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(|s| s.bg(theme::line_strong()))
        .child(label.into())
}

/// Contenitore dei menu tasto destro (libreria e progetti).
pub fn menu_panel(id: impl Into<ElementId>) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .p(px(5.))
        .rounded(px(11.))
        .bg(theme::raised())
        .border_1()
        .border_color(theme::line_menu())
        .shadow_lg()
        .flex()
        .flex_col()
        .font_family(theme::UI)
        .text_size(px(13.))
        .occlude()
}

/// Voce di menu: icona e testo, rossa se distruttiva, spenta se non
/// disponibile. Il clic lo aggiunge chi la usa.
pub fn menu_row(
    id: impl Into<ElementId>,
    icon: &str,
    label: impl Into<SharedString>,
    danger: bool,
    enabled: bool,
) -> gpui::Stateful<gpui::Div> {
    let (text, icon_color) = match (enabled, danger) {
        (false, _) => (theme::dim(), theme::dim()),
        (true, true) => (theme::danger(), theme::danger()),
        (true, false) => (theme::bone(), theme::muted()),
    };
    div()
        .id(id)
        .flex()
        .items_center()
        .px(px(10.))
        .py(px(7.))
        .rounded(px(7.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(text)
        .when(enabled, |d| {
            d.cursor_pointer().hover(|s| s.bg(theme::hover_strong()))
        })
        // Icona a larghezza fissa e margine invece del gap: col gap l'icona
        // si stringeva nelle voci con scorciatoia e il testo partiva storto
        // (stessa correzione della barra in home).
        .child(
            svg()
                .path(theme::icon(icon))
                .size(px(16.))
                .flex_none()
                .mr(px(10.))
                .text_color(icon_color),
        )
        .child(div().flex_none().whitespace_nowrap().child(label.into()))
}

/// Velo a tutta finestra dietro un dialogo: blocca i clic sotto e centra il
/// contenuto.
pub fn scrim(id: impl Into<ElementId>) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .bg(theme::scrim())
        .occlude()
        .flex()
        .items_center()
        .justify_center()
}

/// Riquadro di un dialogo, largo `width`. I clic dentro non arrivano al velo
/// (che di solito chiude).
pub fn dialog_box(id: impl Into<ElementId>, width: f32, gap: f32) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .w(px(width))
        .p(px(20.))
        .rounded(px(12.))
        .bg(theme::raised())
        .border_1()
        .border_color(theme::line_menu())
        .shadow_lg()
        .flex()
        .flex_col()
        .gap(px(gap))
        .on_click(|_, _, cx| cx.stop_propagation())
}
