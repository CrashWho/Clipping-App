//! Anello del buffer, spesso e con i capi tagliati come il segno del logo:
//! si riempie di avorio, dopo F8 diventa arancio. C'è anche il segno stesso.
//! Al centro l'icona del gioco registrato, o il segno di pausa.

use std::f32::consts::TAU;

use gpui::{
    IntoElement, ParentElement, PathBuilder, Pixels, Styled, canvas, div, point,
    prelude::FluentBuilder, px,
};

use super::theme;
use crate::bridge::BufferStatus;
use crate::ui_logic::fill_fraction;

/// Quadrante completo: anello più contenuto al centro.
pub fn dial(status: &BufferStatus, size: f32) -> impl IntoElement {
    let center = size * 0.42;
    div()
        .relative()
        .size(px(size))
        .flex_none()
        .child(ring(status, px(size)))
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size(px(size))
                .flex()
                .items_center()
                .justify_center()
                .when(status.paused, |d| {
                    let bar = || {
                        div()
                            .w(px(3.))
                            .h(px(10.))
                            .rounded(px(1.))
                            .bg(theme::muted())
                    };
                    d.child(div().flex().gap(px(3.)).child(bar()).child(bar()))
                })
                .when(!status.paused, |d| {
                    d.when_some(status.game.as_deref(), |d, g| {
                        d.child(super::shell::badge(g, center))
                    })
                }),
        )
}

fn ring(status: &BufferStatus, size: Pixels) -> impl IntoElement {
    let frac = if status.just_saved {
        1.0
    } else if status.paused || status.game.is_none() {
        0.0
    } else {
        fill_fraction(status.filled_secs, status.total_secs)
    };
    let color = if status.just_saved {
        theme::flame()
    } else {
        theme::bone()
    };
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            // Coordinate in un quadrato 40×40, scalate alla dimensione.
            let s = f32::from(bounds.size.width) / 40.0;
            let o = bounds.origin;
            let at = |r: f32, a: f32| {
                point(
                    o.x + px((20.0 + r * a.cos()) * s),
                    o.y + px((20.0 + r * a.sin()) * s),
                )
            };
            const R: f32 = 17.5;
            const W: f32 = 4.5;
            // Arco da ore 12 in senso orario, spezzato in segmenti fini.
            let arc = |from: f32, to: f32| {
                let start = -TAU / 4.0;
                let steps = ((to - from) * 120.0).ceil().max(1.0) as usize;
                let mut b = PathBuilder::stroke(px(W * s));
                for k in 0..=steps {
                    let a = start + (from + (to - from) * k as f32 / steps as f32) * TAU;
                    if k == 0 {
                        b.move_to(at(R, a));
                    } else {
                        b.line_to(at(R, a));
                    }
                }
                b.build().ok()
            };
            if let Some(track) = arc(0.0, 1.0) {
                window.paint_path(track, theme::line());
            }
            if frac > 0.0
                && let Some(p) = arc(0.0, frac)
            {
                window.paint_path(p, color);
            }
        },
    )
    .size(size)
    .flex_none()
}

/// Segno del logo: arco avorio aperto a destra e il taglio arancio in alto.
pub fn mark(size: f32) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let s = f32::from(bounds.size.width) / 24.0;
            let o = bounds.origin;
            const R: f32 = 8.0;
            const W: f32 = 4.4;
            // Angoli in gradi, senso orario da ore 3 (come lo schermo).
            let arc = |from: f32, to: f32| {
                let steps = ((to - from).abs() / 3.0).ceil().max(1.0) as usize;
                let mut b = PathBuilder::stroke(px(W * s));
                for k in 0..=steps {
                    let a = (from + (to - from) * k as f32 / steps as f32).to_radians();
                    let p = point(
                        o.x + px((12.0 + R * a.cos()) * s),
                        o.y + px((12.0 + R * a.sin()) * s),
                    );
                    if k == 0 {
                        b.move_to(p);
                    } else {
                        b.line_to(p);
                    }
                }
                b.build().ok()
            };
            if let Some(p) = arc(-108.0, -320.0) {
                window.paint_path(p, theme::bone());
            }
            if let Some(p) = arc(-84.0, -40.0) {
                window.paint_path(p, theme::flame());
            }
        },
    )
    .size(px(size))
    .flex_none()
}
