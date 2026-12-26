//! Pagina Progetti: un elenco dei `.clipproj` accanto alle clip, con la
//! timeline di ognuno in miniatura e lo stato dell'export. Apri ed Esporta
//! passano per l'editor; elimina sposta il progetto nel Cestino.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use chrono::NaiveDateTime;
use clipping_core::library::{Clip, display_title, fmt_ago, fmt_duration, fmt_size, fmt_when};
use clipping_core::projects::{Block, ExportState, Summary, Swatch, contents, summarize};
use gpui::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, Pixels, Point,
    SharedString, StatefulInteractiveElement, Styled, Window, anchored, deferred, div,
    prelude::FluentBuilder, px, relative, svg,
};

use super::card::thumb;
use super::shell::{Page, Root, badge};
use super::widgets::{menu_panel, menu_row};
use super::{Ui, theme};
use crate::shell_ops;
use crate::ui_logic::file_name;

/// Ogni quanto si rilegge il disco con la pagina aperta.
const REFRESH: Duration = Duration::from_secs(2);
/// Per quanto resta il tasto Annulla dopo un'eliminazione (come l'avviso).
const UNDO_FOR: Duration = super::notice::UNDO_FOR;
const THUMB_W: f32 = 136.0;
const THUMB_H: f32 = 76.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjFilter {
    All,
    ToExport,
    Exported,
}

/// Progetto eliminato, ripristinabile finché c'è il tasto Annulla.
struct Removed {
    file: PathBuf,
    data: Vec<u8>,
    at: Instant,
}

#[derive(Default)]
pub struct ProjectsState {
    filter: Option<ProjFilter>,
    /// (clip, riassunto) dall'ultima lettura, i più recenti prima.
    cache: Vec<(i64, Summary)>,
    read_at: Option<Instant>,
    /// Lettura in corso (una alla volta).
    reading: bool,
    /// Cambia quando la cache non vale più: una lettura partita prima si butta.
    epoch: u64,
    menu: Option<(i64, Point<Pixels>)>,
    picker: bool,
    removed: Option<Removed>,
}

impl ProjectsState {
    fn filter(&self) -> ProjFilter {
        self.filter.unwrap_or(ProjFilter::All)
    }

    /// Da rileggere al prossimo disegno (dopo elimina o ripristina).
    fn invalidate(&mut self) {
        self.read_at = None;
        self.epoch += 1;
    }
}

fn to_export(s: &Summary) -> bool {
    !matches!(s.export, ExportState::Done { .. })
}

fn local(t: SystemTime) -> NaiveDateTime {
    chrono::DateTime::<chrono::Local>::from(t).naive_local()
}

/// Rilegge i progetti delle clip in libreria.
fn read_all(clips: &[Clip]) -> Vec<(i64, Summary)> {
    let mut v: Vec<(i64, Summary)> = clips
        .iter()
        .filter_map(|c| Some((c.id, summarize(&c.path)?)))
        .collect();
    v.sort_by_key(|p| std::cmp::Reverse(p.1.modified));
    v
}

impl Root {
    /// Rilegge i progetti in sottofondo se la cache è vecchia (la chiama
    /// ogni disegno della barra in alto: mai toccare il disco qui).
    pub(super) fn projects_refresh(&mut self, cx: &mut Context<Self>) {
        let st = &mut self.projects;
        if let Some(r) = st.removed.take_if(|r| r.at.elapsed() >= UNDO_FOR) {
            forget_removed(r);
        }
        if st.reading || st.read_at.is_some_and(|t| t.elapsed() < REFRESH) {
            return;
        }
        st.reading = true;
        let epoch = st.epoch;
        let clips = cx.global::<Ui>().library.snapshot();
        let read = cx
            .background_executor()
            .spawn(async move { read_all(&clips) });
        cx.spawn(async move |this, cx| {
            let found = read.await;
            let _ = this.update(cx, |r, cx| {
                let st = &mut r.projects;
                st.reading = false;
                if st.epoch != epoch {
                    // Cambiato intanto: si rilegge al prossimo disegno.
                    cx.notify();
                    return;
                }
                st.read_at = Some(Instant::now());
                if st.cache != found {
                    st.cache = found;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn proj_open(
        &mut self,
        id: i64,
        export: bool,
        upload: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.projects.menu = None;
        self.projects.picker = false;
        self.open_editor(id, window, cx);
        if export && self.editor.is_some() {
            self.start_export(upload, cx);
        }
    }

    fn proj_delete(&mut self, id: i64, cx: &mut Context<Self>) {
        self.projects.menu = None;
        let Some((_, s)) = self.projects.cache.iter().find(|(c, _)| *c == id) else {
            return;
        };
        let file = s.file.clone();
        let Ok(data) = std::fs::read(&file) else {
            return;
        };
        let name = clip_of(cx, id)
            .map(|c| display_title(&c))
            .unwrap_or_default();
        if !crate::library::move_to_trash(&file) {
            self.show_error(
                "Non ho spostato il progetto nel Cestino: il file è aperto in un altro programma."
                    .into(),
                cx,
            );
            return;
        }
        if let Some(old) = self.projects.removed.take() {
            forget_removed(old);
        }
        self.show_undo(
            format!("«{name}» spostato nel Cestino"),
            super::notice::Action::UndoProject,
            cx,
        );
        self.projects.removed = Some(Removed {
            file,
            data,
            at: Instant::now(),
        });
        self.projects.invalidate();
        cx.notify();
        // Il tasto Annulla sparisce da solo.
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(UNDO_FOR).await;
            let _ = this.update(cx, |r, cx| {
                if r.projects
                    .removed
                    .as_ref()
                    .is_some_and(|x| x.at.elapsed() >= UNDO_FOR)
                {
                    if let Some(x) = r.projects.removed.take() {
                        forget_removed(x);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn proj_undo(&mut self, cx: &mut Context<Self>) {
        // Le immagini del progetto restano finché si può annullare: vedi
        // `forget_removed`.
        if let Some(r) = self.projects.removed.take() {
            if let Err(e) = clipping_core::fsutil::write_atomic(&r.file, &r.data) {
                self.show_error(format!("Non ho ripristinato il progetto: {e}"), cx);
            }
            self.projects.invalidate();
            cx.notify();
        }
    }

    pub(super) fn render_projects(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.projects_refresh(cx);
        let now = chrono::Local::now().naive_local();
        let all = cx.global::<Ui>().library.snapshot();
        let search = self.search_text(cx).to_lowercase();
        let filter = self.projects.filter();
        let total = self.projects.cache.len();
        let todo = self
            .projects
            .cache
            .iter()
            .filter(|(_, s)| to_export(s))
            .count();

        let mut head = div().flex().flex_wrap().items_center().gap(px(16.)).child(
            div()
                .font_family(theme::DISPLAY)
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(22.))
                .child("Progetti"),
        );
        if total > 0 {
            head = head
                .child(
                    div()
                        .text_size(px(14.))
                        .text_color(theme::dim())
                        .child(format!(
                            "{total} {}, {todo} da esportare",
                            if total == 1 { "progetto" } else { "progetti" }
                        )),
                )
                .child(
                    div()
                        .ml_auto()
                        .child(seg(filter, [total, todo, total - todo], cx)),
                );
        }
        head = head.child(
            div()
                .when(total == 0, |d| d.ml_auto())
                .child(new_button(cx)),
        );

        let thumbs = cx.global::<Ui>().library.thumbs_dir().to_path_buf();
        let rows: Vec<AnyElement> = self
            .projects
            .cache
            .iter()
            .filter(|(_, s)| match filter {
                ProjFilter::All => true,
                ProjFilter::ToExport => to_export(s),
                ProjFilter::Exported => !to_export(s),
            })
            .filter_map(|(id, s)| {
                let clip = all.iter().find(|c| c.id == *id)?;
                let name = display_title(clip);
                if !search.is_empty()
                    && !name.to_lowercase().contains(&search)
                    && !clip.game.to_lowercase().contains(&search)
                {
                    return None;
                }
                Some(row(clip, &name, s, &thumbs, now, cx))
            })
            .collect();

        let body: AnyElement = if total == 0 {
            empty(cx).into_any_element()
        } else if rows.is_empty() {
            super::grid::empty(if search.is_empty() {
                "Nessun progetto in questo elenco."
            } else {
                "Nessun progetto trovato."
            })
            .into_any_element()
        } else {
            div()
                .id("proj-list")
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .pb(px(24.))
                .child(
                    div()
                        .rounded(px(22.))
                        .bg(theme::surf())
                        .p(px(8.))
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .children(rows),
                )
                .into_any_element()
        };

        div()
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(18.))
            .px(px(super::shell::PAD))
            .pt(px(12.))
            .child(head)
            .child(body)
            .into_any_element()
    }

    /// Menu del tasto destro e scelta della clip per "Nuovo progetto".
    pub(super) fn render_projects_overlay(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.page != Page::Projects {
            return None;
        }
        if let Some((id, at)) = self.projects.menu {
            return Some(menu(
                id,
                at,
                self.projects
                    .cache
                    .iter()
                    .find(|(c, _)| *c == id)
                    .map(|x| &x.1),
                cx,
            ));
        }
        if self.projects.picker {
            return Some(picker(cx));
        }
        None
    }
}

fn clip_of(cx: &gpui::App, id: i64) -> Option<Clip> {
    cx.global::<Ui>()
        .library
        .snapshot()
        .iter()
        .find(|c| c.id == id)
        .cloned()
}

/// Filtro: Tutti, Da esportare, Esportati, con i conteggi.
fn seg(on: ProjFilter, counts: [usize; 3], cx: &mut Context<Root>) -> impl IntoElement {
    let opts = [
        (ProjFilter::All, "Tutti"),
        (ProjFilter::ToExport, "Da esportare"),
        (ProjFilter::Exported, "Esportati"),
    ];
    let mut s = div()
        .flex()
        .gap(px(2.))
        .p(px(3.))
        .rounded_full()
        .bg(theme::surf());
    for ((f, label), n) in opts.into_iter().zip(counts) {
        let sel = f == on;
        s = s.child(
            div()
                .id(SharedString::from(format!("proj-f-{label}")))
                .h(px(30.))
                .px(px(14.))
                .rounded_full()
                .flex()
                .items_center()
                .gap(px(7.))
                .text_size(px(13.))
                .font_weight(FontWeight::MEDIUM)
                .cursor_pointer()
                .when(sel, |d| d.bg(theme::bone()).text_color(theme::graphite()))
                .when(!sel, |d| {
                    d.text_color(theme::muted())
                        .hover(|s| s.text_color(theme::bone()))
                })
                .child(label)
                .child(div().opacity(0.6).child(n.to_string()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.projects.filter = Some(f);
                    cx.notify();
                })),
        );
    }
    s
}

fn new_button(cx: &mut Context<Root>) -> impl IntoElement {
    div()
        .id("proj-new")
        .h(px(36.))
        .px(px(16.))
        .rounded_full()
        .bg(theme::bone())
        .text_color(theme::graphite())
        .flex()
        .items_center()
        .gap(px(8.))
        .font_weight(FontWeight::SEMIBOLD)
        .cursor_pointer()
        .hover(|s| s.opacity(0.9))
        .child(
            svg()
                .path(theme::icon("plus"))
                .size(px(16.))
                .text_color(theme::graphite()),
        )
        .child("Nuovo progetto")
        .on_click(cx.listener(|this, _, _, cx| {
            this.projects.picker = !this.projects.picker;
            this.projects.menu = None;
            cx.stop_propagation();
            cx.notify();
        }))
}

/// Colori della miniatura: quelli dell'editor, un po' più chiari perché le
/// righe sono alte 6 px.
fn swatch_color(s: Swatch) -> gpui::Rgba {
    match s {
        Swatch::Main => gpui::rgb(0x4a6390),
        Swatch::Video => gpui::rgb(0x7656ad),
        Swatch::Image => gpui::rgb(0x36828c),
        Swatch::Audio => gpui::rgb(0x3a7656),
        Swatch::Mic => gpui::rgb(0x7d6640),
    }
}

fn block(b: &Block) -> impl IntoElement {
    div()
        .absolute()
        .top_0()
        .bottom_0()
        .left(relative(b.start.clamp(0.0, 1.0)))
        .w(relative(b.len.clamp(0.0, 1.0)))
        .pr(px(1.))
        .child(
            div()
                .size_full()
                .rounded(px(2.))
                .when(!b.missing, |d| d.bg(swatch_color(b.swatch)))
                .when(b.missing, |d| {
                    d.bg(gpui::rgba(0xff647055))
                        .border_1()
                        .border_color(theme::danger())
                }),
        )
}

/// La timeline in miniatura con contenuto e durata sotto.
fn strip(s: &Summary) -> impl IntoElement {
    let mut lanes = div()
        .flex()
        .flex_col()
        .gap(px(2.))
        .p(px(5.))
        .rounded(px(7.))
        .bg(theme::graphite())
        .border_1()
        .border_color(gpui::rgba(0xffffff0a));
    for lane in &s.lanes {
        lanes = lanes.child(div().relative().h(px(6.)).children(lane.iter().map(block)));
    }
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(5.))
        .child(lanes)
        .child(
            div()
                .flex()
                .justify_between()
                .gap(px(8.))
                .text_size(px(11.))
                .text_color(theme::dim())
                .child(
                    div()
                        .truncate()
                        .child(contents(s.videos, s.images, s.audios)),
                )
                .child(
                    div()
                        .font_family(theme::MONO)
                        .text_color(theme::muted())
                        .child(fmt_duration((s.dur_us / 1000).max(0) as u64)),
                ),
        )
}

/// Stato a destra: pallino, frase e dettaglio.
fn status(s: &Summary, now: NaiveDateTime) -> impl IntoElement {
    // (frase, dettaglio, colore della frase, pallino pieno di questo colore o vuoto)
    let (title, sub, color, dot): (String, String, gpui::Rgba, Option<gpui::Rgba>) =
        if !s.missing.is_empty() {
            let names: Vec<String> = s.missing.iter().map(|p| file_name(p)).collect();
            (
                if names.len() == 1 {
                    "Manca un file".into()
                } else {
                    format!("Mancano {} file", names.len())
                },
                format!("{} non trovato", names.join(", ")),
                theme::danger(),
                Some(theme::danger()),
            )
        } else {
            match &s.export {
                ExportState::Never => (
                    "Da esportare".into(),
                    "Mai esportato".into(),
                    theme::bone(),
                    None,
                ),
                ExportState::Done { at, bytes, .. } => (
                    "Esportato".into(),
                    format!("{}, {}", fmt_when(local(*at), now), fmt_size(*bytes)),
                    theme::ok(),
                    Some(theme::ok()),
                ),
                ExportState::Stale { at } => (
                    "Modificato dopo l'esportazione".into(),
                    format!("Esportato {}", fmt_when(local(*at), now)),
                    theme::bone(),
                    None,
                ),
            }
        };
    let stale = matches!(s.export, ExportState::Stale { .. }) && s.missing.is_empty();
    div()
        .w(px(172.))
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(2.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(7.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(color)
                .child(
                    div()
                        .size(px(8.))
                        .flex_none()
                        .rounded_full()
                        .border_1()
                        .border_color(dot.unwrap_or(if stale {
                            theme::bone()
                        } else {
                            theme::muted()
                        }))
                        .when_some(dot, |d, c| d.bg(c))
                        // Mezzo pieno: c'è un export, ma vecchio.
                        .when(stale, |d| {
                            d.child(div().w(px(3.)).h_full().rounded_l_full().bg(theme::bone()))
                        }),
                )
                .child(div().truncate().child(title)),
        )
        .child(
            div()
                .pl(px(15.))
                .text_size(px(12.))
                .text_color(theme::dim())
                .truncate()
                .child(sub),
        )
}

fn act(id: String, icon: &'static str, label: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(SharedString::from(id))
        .h(px(30.))
        .px(px(12.))
        .rounded_full()
        .bg(theme::surf())
        .flex()
        .items_center()
        .gap(px(7.))
        .text_size(px(12.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(|s| s.border_color(theme::line_strong()))
        .child(
            svg()
                .path(theme::icon(icon))
                .size(px(14.))
                .text_color(theme::bone()),
        )
        .child(label)
}

fn row(
    clip: &Clip,
    name: &str,
    s: &Summary,
    thumbs: &std::path::Path,
    now: NaiveDateTime,
    cx: &mut Context<Root>,
) -> AnyElement {
    let id = clip.id;
    let group: SharedString = format!("proj-{id}").into();
    let missing = !s.missing.is_empty();
    let th = thumb(clip, thumbs, THUMB_W, THUMB_H, 12.0).child(
        div()
            .absolute()
            .right(px(6.))
            .bottom(px(6.))
            .px(px(5.))
            .py(px(1.))
            .rounded(px(4.))
            .bg(gpui::rgba(0x000000aa))
            .text_color(gpui::white())
            .font_family(theme::MONO)
            .text_size(px(10.5))
            .child(fmt_duration((s.dur_us / 1000).max(0) as u64)),
    );
    let name_col = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(px(3.))
        .child(
            div()
                .text_size(px(16.))
                .font_weight(FontWeight::MEDIUM)
                .truncate()
                .child(name.to_string()),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(7.))
                .text_size(px(12.))
                .text_color(theme::muted())
                .child(badge(&clip.game, 14.))
                .child(div().truncate().child(clip.game.clone())),
        )
        .child(
            div()
                .text_size(px(12.))
                .text_color(theme::dim())
                .child(format!("Modificato {}", fmt_ago(local(s.modified), now))),
        );
    // Con file mancanti l'export non parte: resta solo Apri, per toglierli.
    let acts = div()
        .absolute()
        .right(px(12.))
        .top_0()
        .bottom_0()
        .flex()
        .items_center()
        .opacity(0.)
        .group_hover(group.clone(), |st| st.opacity(1.))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(4.))
                .p(px(4.))
                .rounded_full()
                .bg(theme::raised())
                .when(!missing, |d| {
                    let stale = matches!(s.export, ExportState::Stale { .. });
                    d.child(
                        act(
                            format!("proj-exp-{id}"),
                            "upload",
                            if stale { "Esporta di nuovo" } else { "Esporta" },
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.proj_open(id, true, false, window, cx);
                                cx.stop_propagation();
                            },
                        )),
                    )
                })
                .child(
                    act(format!("proj-open-{id}"), "edit", "Apri").on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.proj_open(id, false, false, window, cx);
                            cx.stop_propagation();
                        },
                    )),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("proj-more-{id}")))
                        .size(px(28.))
                        .rounded_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|st| st.bg(theme::hover_strong()))
                        .child(
                            svg()
                                .path(theme::icon("more"))
                                .size(px(14.))
                                .text_color(theme::muted()),
                        )
                        .tooltip(super::shell::tip("Altre azioni"))
                        .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, _, cx| {
                            this.projects.menu = Some((id, ev.position()));
                            this.projects.picker = false;
                            cx.stop_propagation();
                            cx.notify();
                        })),
                ),
        );
    div()
        .id(("proj", id as u64))
        .group(group)
        .relative()
        .flex()
        .items_center()
        .gap(px(20.))
        .p(px(12.))
        .rounded(px(16.))
        .hover(|st| st.bg(theme::hover_strong()))
        .child(th)
        .child(name_col)
        .child(strip(s))
        .child(status(s, now))
        .child(acts)
        .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, window, cx| {
            if ev.click_count() >= 2 {
                this.proj_open(id, false, false, window, cx);
            }
        }))
        .on_mouse_down(
            gpui::MouseButton::Right,
            cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                this.projects.menu = Some((id, ev.position));
                this.projects.picker = false;
                cx.notify();
            }),
        )
        .into_any_element()
}

fn sep() -> impl IntoElement {
    div().h(px(1.)).mx(px(2.)).my(px(4.)).bg(theme::line())
}

fn menu(id: i64, at: Point<Pixels>, s: Option<&Summary>, cx: &mut Context<Root>) -> AnyElement {
    let can_export = s.is_some_and(|s| s.missing.is_empty());
    let ready = cx.global::<Ui>().fireshare_ready;
    let clip = clip_of(cx, id);
    let path = clip.as_ref().map(|c| c.path.clone());
    let list =
        menu_panel("proj-menu")
            .w(px(250.))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.projects.menu = None;
                cx.notify();
            }))
            .child(
                menu_row("pm-open", "edit", "Apri nell'editor", false, true).on_click(cx.listener(
                    move |this, _, window, cx| this.proj_open(id, false, false, window, cx),
                )),
            )
            .child(
                menu_row("pm-exp", "upload", "Esporta", false, can_export).when(can_export, |d| {
                    d.on_click(cx.listener(move |this, _, window, cx| {
                        this.proj_open(id, true, false, window, cx)
                    }))
                }),
            )
            .child(
                menu_row(
                    "pm-exp-up",
                    "cloud",
                    "Esporta e carica",
                    false,
                    can_export && ready,
                )
                .when(can_export && ready, |d| {
                    d.on_click(cx.listener(move |this, _, window, cx| {
                        this.proj_open(id, true, true, window, cx)
                    }))
                }),
            )
            .child(sep())
            .child(
                menu_row("pm-play", "tri", "Guarda la clip originale", false, true).on_click(
                    cx.listener(move |this, _, window, cx| {
                        this.projects.menu = None;
                        this.open_player(id, false, window, cx);
                    }),
                ),
            )
            .child(
                menu_row(
                    "pm-folder",
                    "folder",
                    "Apri cartella",
                    false,
                    path.is_some(),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(p) = &path {
                        shell_ops::reveal(p);
                    }
                    this.projects.menu = None;
                    cx.notify();
                })),
            )
            .child(sep())
            .child(
                menu_row("pm-del", "trash", "Elimina progetto", true, true)
                    .on_click(cx.listener(move |this, _, _, cx| this.proj_delete(id, cx))),
            );
    deferred(
        anchored()
            .position(at)
            .snap_to_window_with_margin(px(8.))
            .child(list),
    )
    .with_priority(1)
    .into_any_element()
}

/// "Nuovo progetto": le clip recenti che non hanno ancora un progetto.
fn picker(cx: &mut Context<Root>) -> AnyElement {
    let mut clips: Vec<Clip> = cx
        .global::<Ui>()
        .library
        .snapshot()
        .iter()
        .filter(|c| !clipping_core::project::project_path(&c.path).exists())
        .cloned()
        .collect();
    clips.sort_by_key(|c| std::cmp::Reverse(c.created));
    clips.truncate(6);
    let thumbs = cx.global::<Ui>().library.thumbs_dir().to_path_buf();
    let now = chrono::Local::now().naive_local();
    let mut list = menu_panel("proj-picker")
        .w(px(340.))
        .p(px(10.))
        .gap(px(2.))
        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
            this.projects.picker = false;
            cx.notify();
        }))
        .child(
            div()
                .px(px(6.))
                .pb(px(6.))
                .font_family(theme::DISPLAY)
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(14.))
                .child("Parti da una clip"),
        );
    if clips.is_empty() {
        list = list.child(
            div()
                .px(px(6.))
                .py(px(8.))
                .text_color(theme::muted())
                .child("Tutte le clip hanno già un progetto."),
        );
    }
    for c in &clips {
        let id = c.id;
        list = list.child(
            div()
                .id(("pick", id as u64))
                .flex()
                .items_center()
                .gap(px(10.))
                .p(px(6.))
                .rounded(px(8.))
                .cursor_pointer()
                .hover(|s| s.bg(theme::hover_strong()))
                .child(thumb(c, &thumbs, 72.0, 40.0, 5.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .truncate()
                                .child(display_title(c)),
                        )
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme::dim())
                                .truncate()
                                .child(format!("{}, {}", c.game, fmt_when(c.created, now))),
                        ),
                )
                .child(
                    div()
                        .font_family(theme::MONO)
                        .text_size(px(11.))
                        .text_color(theme::muted())
                        .child(fmt_duration(c.duration_ms)),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.proj_open(id, false, false, window, cx)
                })),
        );
    }
    list = list.child(
        div()
            .mt(px(6.))
            .mx(px(6.))
            .pt(px(10.))
            .border_t_1()
            .border_color(theme::line())
            .text_size(px(12.))
            .text_color(theme::dim())
            .child("Il progetto si salva accanto alla clip. Altre clip, immagini e audio si aggiungono poi dall'editor."),
    );
    // In alto a destra, sotto il tasto "Nuovo progetto".
    deferred(div().absolute().top(px(130.)).right(px(22.)).child(list))
        .with_priority(1)
        .into_any_element()
}

/// Nessun progetto: da dove nascono e due tasti.
fn empty(cx: &mut Context<Root>) -> impl IntoElement {
    let ghost = |l: f32, w: f32, c: gpui::Rgba| {
        div()
            .absolute()
            .top_0()
            .bottom_0()
            .left(relative(l))
            .w(relative(w))
            .rounded(px(3.))
            .bg(c)
    };
    let lane = || div().relative().h(px(12.));
    let (grey, blue) = (theme::raised(), gpui::rgba(0x4a639055));
    div()
        .flex_1()
        .flex()
        .items_center()
        .gap(px(36.))
        .pl(px(20.))
        .pb(px(40.))
        .child(
            div()
                .w(px(300.))
                .flex_none()
                .flex()
                .flex_col()
                .gap(px(4.))
                .p(px(10.))
                .rounded(px(10.))
                .border_1()
                .border_dashed()
                .border_color(theme::line_strong())
                .child(lane().child(ghost(0.4, 0.18, grey)))
                .child(lane().child(ghost(0.0, 0.62, blue)).child(ghost(0.63, 0.37, blue)))
                .child(lane().child(ghost(0.0, 0.62, grey)).child(ghost(0.63, 0.37, grey)))
                .child(lane().child(ghost(0.06, 0.8, grey))),
        )
        .child(
            div()
                .max_w(px(380.))
                .flex()
                .flex_col()
                .gap(px(8.))
                .child(
                    div()
                        .font_family(theme::DISPLAY)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(20.))
                        .child("Nessun progetto"),
                )
                .child(
                    div()
                        .text_size(px(14.))
                        .text_color(theme::muted())
                        .child("Un progetto nasce quando modifichi una clip: in libreria fai clic destro su una clip e scegli Modifica, oppure usa Nuovo progetto."),
                )
                .child(
                    div().mt(px(8.)).flex().gap(px(8.)).child(
                        act("proj-go-lib".into(), "lib", "Apri la libreria")
                            .h(px(34.))
                            .px(px(13.))
                            .text_size(px(13.))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.page = Page::Library;
                                cx.notify();
                            })),
                    ),
                ),
        )
}

/// Eliminazione non più annullabile: via anche la cartella delle immagini
/// del progetto (`<nome>.media`) e la cartella del gioco se resta vuota.
fn forget_removed(r: Removed) {
    let media = r.file.with_extension("media");
    if media.exists() {
        crate::library::move_to_trash(&media);
    }
    if let Some(dir) = r.file.parent() {
        // Riesce solo se è vuota.
        let _ = std::fs::remove_dir(dir);
    }
}
