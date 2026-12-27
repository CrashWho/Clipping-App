//! Pagina Progetti: i `.clipproj` accanto alle clip, prima quelli da
//! esportare e poi gli esportati, con la timeline di ognuno in miniatura. Apri ed Esporta
//! passano per l'editor; elimina sposta il progetto nel Cestino.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use chrono::NaiveDateTime;
use clipping_core::library::{Clip, display_title, fmt_ago, fmt_duration, fmt_size, fmt_when};
use clipping_core::montage;
use clipping_core::projects::{
    Block, ExportState, Summary, Swatch, contents, summarize, summarize_montage,
};
use gpui::{
    AnyElement, AppContext, Context, Entity, Focusable, FontWeight, InteractiveElement,
    IntoElement, ObjectFit, ParentElement, PathBuilder, Pixels, Point, SharedString,
    StatefulInteractiveElement, Styled, StyledImage, Subscription, Window, anchored, canvas,
    deferred, div, img, point, prelude::FluentBuilder, px, relative, svg,
};

use super::card::thumb;
use super::input::{InputEvent, TextInput};
use super::shell::{Page, Root, badge, content_width};
use super::widgets::{menu_panel, menu_row};
use super::{Ui, theme};
use crate::shell_ops;
use crate::ui_logic::file_name;

/// Ogni quanto si rilegge il disco con la pagina aperta.
const REFRESH: Duration = Duration::from_secs(2);
/// Per quanto resta il tasto Annulla dopo un'eliminazione (come l'avviso).
const UNDO_FOR: Duration = super::notice::UNDO_FOR;
/// Altezza della miniatura e spazio fra le schede.
const THUMB_H: f32 = 120.0;
const GAP: f32 = 16.0;

/// Di chi è un progetto.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ProjRef {
    Clip(i64),
    /// Montaggio: il suo file.
    Montage(PathBuf),
}

impl ProjRef {
    /// Per gli id degli elementi disegnati.
    pub(super) fn key(&self) -> String {
        match self {
            ProjRef::Clip(id) => id.to_string(),
            ProjRef::Montage(f) => f.to_string_lossy().into_owned(),
        }
    }
}

/// Progetto eliminato, ripristinabile finché c'è il tasto Annulla.
struct Removed {
    file: PathBuf,
    data: Vec<u8>,
    at: Instant,
}

#[derive(Default)]
pub struct ProjectsState {
    /// Dall'ultima lettura, i più recenti prima.
    cache: Vec<(ProjRef, Summary)>,
    read_at: Option<Instant>,
    /// Lettura in corso (una alla volta).
    reading: bool,
    /// Cambia quando la cache non vale più: una lettura partita prima si butta.
    epoch: u64,
    menu: Option<(ProjRef, Point<Pixels>)>,
    picker: bool,
    removed: Option<Removed>,
    /// Montaggio che si sta rinominando.
    rename: Option<(PathBuf, Entity<TextInput>, Subscription)>,
}

impl ProjectsState {
    /// File del progetto che si può ancora ripristinare.
    pub(super) fn removed_file(&self) -> Option<&Path> {
        self.removed.as_ref().map(|r| r.file.as_path())
    }

    /// Da rileggere al prossimo disegno (dopo elimina o ripristina).
    fn invalidate(&mut self) {
        self.read_at = None;
        self.epoch += 1;
    }
}

/// Progetto da finire, come lo mostra la Home.
pub(super) struct Todo {
    pub who: ProjRef,
    pub name: String,
    /// Prima clip, per la miniatura.
    pub cover: Option<Clip>,
    pub state: String,
    pub color: gpui::Rgba,
}

fn to_export(s: &Summary) -> bool {
    !matches!(s.export, ExportState::Done { .. })
}

fn local(t: SystemTime) -> NaiveDateTime {
    chrono::DateTime::<chrono::Local>::from(t).naive_local()
}

/// Rilegge i progetti delle clip in libreria e i montaggi. Come la libreria,
/// anche quelli delle cartelle usate prima.
fn read_all(clips: &[Clip], root: &Path) -> Vec<(ProjRef, Summary)> {
    let mut v: Vec<(ProjRef, Summary)> = clips
        .iter()
        .filter_map(|c| Some((ProjRef::Clip(c.id), summarize(&c.path)?)))
        .collect();
    let mut roots: Vec<&Path> = clips
        .iter()
        .filter_map(|c| c.path.parent()?.parent())
        .chain([root])
        .collect();
    roots.sort_unstable();
    roots.dedup();
    v.extend(
        roots
            .into_iter()
            .flat_map(montage::list)
            .filter_map(|f| Some((ProjRef::Montage(f.clone()), summarize_montage(&f)?))),
    );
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
        let root = cx.global::<Ui>().root.clone();
        let read = cx
            .background_executor()
            .spawn(async move { read_all(&clips, &root) });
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

    pub(super) fn projects_changed(&mut self) {
        self.projects.invalidate();
    }

    /// In quanti progetti si usano le clip `ids`, oltre al loro (che va nel
    /// Cestino con la clip).
    pub(super) fn projects_using(&self, ids: &[i64], cx: &gpui::App) -> usize {
        let lib = cx.global::<Ui>().library.snapshot();
        let paths: Vec<&Path> = lib
            .iter()
            .filter(|c| ids.contains(&c.id))
            .map(|c| c.path.as_path())
            .collect();
        self.projects
            .cache
            .iter()
            .filter(|(who, _)| !matches!(who, ProjRef::Clip(id) if ids.contains(id)))
            .filter(|(_, s)| s.files.iter().any(|f| paths.contains(&f.as_path())))
            .count()
    }

    fn proj_rename(&mut self, file: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.projects.menu = None;
        let Some(title) = self
            .projects
            .cache
            .iter()
            .find(|(_, s)| s.file == file)
            .and_then(|(_, s)| s.title.clone())
        else {
            return;
        };
        let input = cx.new(|cx| {
            let mut t = TextInput::new("Nome del montaggio", cx);
            t.set_text(&title, cx);
            t
        });
        let target = file.clone();
        let sub = cx.subscribe_in(
            &input,
            window,
            move |this, input, ev: &InputEvent, window, cx| {
                match ev {
                    InputEvent::Changed => return,
                    InputEvent::Cancel => {}
                    InputEvent::Submit => {
                        let name = input.read(cx).text().trim().to_string();
                        if !name.is_empty()
                            && name != title
                            && let Err(e) =
                                montage::patch(&target, |p| p.title = Some(name.clone()))
                        {
                            this.show_error(format!("Montaggio non rinominato: {e}"), cx);
                        }
                        // Subito, senza aspettare la prossima lettura.
                        if !name.is_empty()
                            && let Some((_, s)) = this
                                .projects
                                .cache
                                .iter_mut()
                                .find(|(_, s)| s.file == target)
                        {
                            s.title = Some(name);
                        }
                        this.projects.invalidate();
                    }
                }
                this.projects.rename = None;
                window.focus(&this.focus);
                cx.notify();
            },
        );
        window.focus(&input.read(cx).focus_handle(cx));
        self.projects.rename = Some((file, input, sub));
        cx.notify();
    }

    pub(super) fn proj_open(
        &mut self,
        id: ProjRef,
        export: bool,
        upload: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.projects.menu = None;
        self.projects.picker = false;
        self.projects.rename = None;
        match id {
            ProjRef::Clip(id) => self.open_editor(id, window, cx),
            ProjRef::Montage(file) => self.open_montage(file, window, cx),
        }
        if export && self.editor.is_some() {
            self.start_export(upload, cx);
        }
    }

    /// Progetti mai esportati o cambiati dopo, i più recenti prima; col gioco
    /// scelto solo i suoi.
    pub(super) fn unfinished(&self, all: &[Clip], now: NaiveDateTime) -> Vec<Todo> {
        let game = self.clips.game.as_deref();
        (self.projects.cache.iter())
            .filter(|(_, s)| to_export(s))
            .filter_map(|(who, s)| {
                let (name, paths) = match who {
                    ProjRef::Clip(id) => {
                        let c = all.iter().find(|c| c.id == *id)?;
                        if self.is_pending_delete(*id) {
                            return None;
                        }
                        (display_title(c), std::slice::from_ref(&c.path))
                    }
                    ProjRef::Montage(_) => (s.title.clone()?, &s.clips[..]),
                };
                let clips: Vec<&Clip> = paths
                    .iter()
                    .filter_map(|p| all.iter().find(|c| c.path == *p))
                    .collect();
                if game.is_some_and(|g| clips.iter().all(|c| c.game != g)) {
                    return None;
                }
                let (state, color) = status(s, now);
                Some(Todo {
                    who: who.clone(),
                    name,
                    cover: clips.first().map(|c| (*c).clone()),
                    state,
                    color,
                })
            })
            .collect()
    }

    fn proj_delete(&mut self, id: &ProjRef, cx: &mut Context<Self>) {
        self.projects.menu = None;
        let Some((_, s)) = self.projects.cache.iter().find(|(c, _)| c == id) else {
            return;
        };
        let file = s.file.clone();
        let Ok(data) = std::fs::read(&file) else {
            return;
        };
        let name = match id {
            ProjRef::Clip(id) => clip_of(cx, *id).map(|c| display_title(&c)),
            ProjRef::Montage(_) => s.title.clone(),
        }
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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.projects_refresh(cx);
        let now = chrono::Local::now().naive_local();
        let all = cx.global::<Ui>().library.snapshot();
        let search = self.search_text(cx).trim().to_lowercase();
        let thumbs = cx.global::<Ui>().library.thumbs_dir().to_path_buf();
        let width = content_width(window);
        let cols = (((width + GAP) / (260.0 + GAP)).floor()).max(1.0);
        let card_w = ((width - GAP * (cols - 1.0)) / cols).floor();

        let (mut todo, mut done) = (Vec::new(), Vec::new());
        for (id, s) in &self.projects.cache {
            let clip = match id {
                ProjRef::Clip(id) => match all.iter().find(|c| c.id == *id) {
                    Some(c) => Some(c),
                    None => continue,
                },
                ProjRef::Montage(_) => None,
            };
            let Some(name) = clip.map(display_title).or_else(|| s.title.clone()) else {
                continue;
            };
            // Un montaggio si trova anche dal gioco delle sue clip.
            let games = clip.map(|c| vec![c.game.as_str()]).unwrap_or_else(|| {
                s.clips
                    .iter()
                    .filter_map(|p| Some(all.iter().find(|c| c.path == *p)?.game.as_str()))
                    .collect()
            });
            let found = search.is_empty()
                || name.to_lowercase().contains(&search)
                || games.iter().any(|g| g.to_lowercase().contains(&search));
            let of_game = (self.clips.game.as_deref()).is_none_or(|g| games.contains(&g));
            if !found || !of_game {
                continue;
            }
            let rename = self
                .projects
                .rename
                .as_ref()
                .filter(|(f, ..)| *f == s.file)
                .map(|(_, input, _)| input.clone());
            let card = card(id, clip, &name, rename, s, &thumbs, card_w, now, cx);
            if to_export(s) {
                todo.push(card);
            } else {
                done.push(card);
            }
        }

        let head = div()
            .flex()
            .flex_none()
            .items_center()
            .h(px(44.))
            .child(if todo.is_empty() {
                section("Progetti", 0)
            } else {
                section("Da esportare", todo.len())
            })
            .child(div().flex_1())
            .child(new_button(cx));
        let base = div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .px(px(super::shell::PAD));
        if self.projects.cache.is_empty() {
            return base.child(head).child(empty(cx)).into_any_element();
        }
        if todo.is_empty() && done.is_empty() {
            return base
                .child(head)
                .child(super::grid::empty("Nessun progetto trovato."))
                .into_any_element();
        }
        let cards = |v: Vec<AnyElement>| div().flex().flex_wrap().gap(px(GAP)).children(v);
        base.child(head)
            .child(
                div()
                    .id("proj-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .pt(px(10.))
                    .pb(px(24.))
                    .flex()
                    .flex_col()
                    .when(!todo.is_empty(), |d| d.child(cards(todo)))
                    .when(!done.is_empty(), |d| {
                        d.child(section("Esportati", done.len()).mt(px(28.)).mb(px(12.)))
                            .child(cards(done))
                    }),
            )
            .into_any_element()
    }

    /// Menu del tasto destro e scelta della clip per "Nuovo progetto".
    pub(super) fn render_projects_overlay(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.page != Page::Projects {
            return None;
        }
        if let Some((id, at)) = self.projects.menu.clone() {
            return Some(menu(
                &id,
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

/// Titolo di un gruppo col numero di progetti.
fn section(title: &'static str, n: usize) -> gpui::Div {
    div()
        .flex()
        .flex_none()
        .items_baseline()
        .gap(px(12.))
        .child(
            div()
                .font_family(theme::DISPLAY)
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(px(18.))
                .line_height(px(26.))
                .child(title),
        )
        .when(n > 0, |d| {
            d.child(
                div()
                    .text_size(px(14.))
                    .text_color(theme::muted())
                    .child(n.to_string()),
            )
        })
}

fn new_button(cx: &mut Context<Root>) -> impl IntoElement {
    div()
        .id("proj-new")
        .h(px(40.))
        .px(px(16.))
        .rounded_full()
        .bg(theme::raised())
        .flex()
        .items_center()
        .gap(px(8.))
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(|s| s.bg(theme::line_strong()))
        .child(
            svg()
                .path(theme::icon("plus"))
                .size(px(16.))
                .text_color(theme::bone()),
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

/// La timeline in miniatura: con tante tracce le righe si assottigliano, così
/// le schede restano alte uguali.
fn strip(s: &Summary) -> impl IntoElement {
    const H: f32 = 28.0;
    let n = s.lanes.len().clamp(1, 8) as f32;
    let gap = if n <= 3.0 { 3.0 } else { 1.5 };
    let h = ((H - gap * (n - 1.0)) / n).min(7.0);
    let mut lanes = div().h(px(H)).flex().flex_col().gap(px(gap));
    for lane in s.lanes.iter().take(8) {
        lanes = lanes.child(
            div()
                .relative()
                .flex_none()
                .h(px(h))
                .children(lane.iter().map(block)),
        );
    }
    lanes
}

/// Stato dell'export in una riga, con il suo colore.
fn status(s: &Summary, now: NaiveDateTime) -> (String, gpui::Rgba) {
    if !s.missing.is_empty() {
        let text = match s.missing.as_slice() {
            [one] => format!("Manca {}", file_name(one)),
            many => format!("Mancano {} file", many.len()),
        };
        return (text, theme::danger());
    }
    match &s.export {
        ExportState::Never => ("Mai esportato".into(), theme::bone()),
        ExportState::Done { at, bytes, .. } => (
            format!(
                "Esportato {}, {}",
                fmt_when(local(*at), now),
                fmt_size(*bytes)
            ),
            theme::ok(),
        ),
        ExportState::Stale { at } => (
            format!("Modificato dopo l'export {}", {
                let when = fmt_when(local(*at), now);
                if when.starts_with("oggi") || when.starts_with("ieri") {
                    format!("di {when}")
                } else {
                    format!("del {when}")
                }
            }),
            theme::bone(),
        ),
    }
}

/// `main`: il tasto chiaro della scheda.
fn act(id: String, label: &'static str, main: bool) -> gpui::Stateful<gpui::Div> {
    div()
        .id(SharedString::from(id))
        .h(px(36.))
        .px(px(16.))
        .flex_none()
        .rounded_full()
        .flex()
        .items_center()
        .cursor_pointer()
        .when(main, |d| {
            d.bg(theme::bone())
                .text_color(theme::graphite())
                .font_weight(FontWeight::SEMIBOLD)
                .hover(|s| s.opacity(0.9))
        })
        .when(!main, |d| {
            d.bg(theme::raised())
                .font_weight(FontWeight::MEDIUM)
                .hover(|s| s.bg(theme::line_strong()))
        })
        .child(label)
}

/// Le prime clip affiancate in cima alla scheda. Gli angoli tondi li fa ogni
/// immagine: GPUI non le taglia agli angoli di chi le contiene.
fn cover(clips: &[PathBuf], thumbs: &Path, w: f32) -> gpui::Div {
    const R: f32 = 16.0;
    let n = clips.len().clamp(1, 3);
    let one = (w - 2.0 * (n - 1) as f32) / n as f32;
    let slices = clips.iter().take(3).enumerate().map(|(i, clip)| {
        let file = clipping_core::index::thumb_path(thumbs, clip);
        let (l, r) = (i == 0, i + 1 == n);
        div()
            .w(px(one))
            .h_full()
            .flex_none()
            .overflow_hidden()
            .bg(theme::raised())
            .when(l, |d| d.rounded_tl(px(R)))
            .when(r, |d| d.rounded_tr(px(R)))
            .when(file.exists(), |d| {
                d.child(
                    img(file)
                        .size_full()
                        .object_fit(ObjectFit::Cover)
                        .when(l, |d| d.rounded_tl(px(R)))
                        .when(r, |d| d.rounded_tr(px(R))),
                )
            })
    });
    div()
        .w(px(w))
        .h(px(THUMB_H))
        .flex_none()
        .relative()
        .flex()
        .gap(px(2.))
        .children(slices)
        .when(n > 1, |d| d.child(corners(R)))
}

/// Copre gli angoli in alto col colore della pagina: un'immagine ritagliata
/// (più clip affiancate) ha gli angoli tondi fuori dal riquadro.
fn corners(r: f32) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |b, _, window, _| {
            let (y, k) = (b.origin.y, px(r * 0.448));
            for (x, dir) in [(b.origin.x, 1.0), (b.origin.x + b.size.width, -1.0)] {
                let mut p = PathBuilder::fill();
                p.move_to(point(x, y));
                p.line_to(point(x + px(r) * dir, y));
                p.cubic_bezier_to(point(x, y + px(r)), point(x + k * dir, y), point(x, y + k));
                p.close();
                if let Ok(path) = p.build() {
                    window.paint_path(path, theme::graphite());
                }
            }
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// Scheda di un progetto: doppio clic = apri, tasto destro = menu.
#[allow(clippy::too_many_arguments)]
fn card(
    id: &ProjRef,
    clip: Option<&Clip>,
    name: &str,
    rename: Option<Entity<TextInput>>,
    s: &Summary,
    thumbs: &Path,
    w: f32,
    now: NaiveDateTime,
    cx: &mut Context<Root>,
) -> AnyElement {
    let key = id.key();
    let missing = !s.missing.is_empty();
    let own;
    let covers = match clip {
        Some(c) => {
            own = [c.path.clone()];
            &own[..]
        }
        None => &s.clips[..],
    };
    let title = match rename {
        Some(input) => div()
            .id("proj-rename")
            .h(px(28.))
            .px(px(8.))
            .flex()
            .items_center()
            .rounded(px(6.))
            .bg(theme::graphite())
            .border_1()
            .border_color(theme::bone())
            // Il doppio clic qui sceglie una parola, non apre il progetto.
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(input)
            .into_any_element(),
        None => div()
            .h(px(28.))
            .flex()
            .items_center()
            .gap(px(8.))
            .when_some(clip, |d, c| d.child(badge(&c.game, 16.)))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(16.))
                    .line_height(px(24.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(name.to_string()),
            )
            .into_any_element(),
    };
    let dur = fmt_duration((s.dur_us / 1000).max(0) as u64);
    let sub = format!(
        "{}, {dur}, {}",
        contents(s.videos, s.images, s.audios),
        fmt_ago(local(s.modified), now)
    );
    let (state, color) = status(s, now);
    // Con più file mancanti la riga dice quanti: qui quali.
    let lost = (s.missing.len() > 1).then(|| {
        let names: Vec<String> = s.missing.iter().map(|p| file_name(p)).collect();
        SharedString::from(format!("Mancano: {}", names.join(", ")))
    });
    let export = match s.export {
        ExportState::Never => "Esporta",
        _ => "Esporta di nuovo",
    };
    let id = id.clone();
    let (exp, open, more, dbl) = (id.clone(), id.clone(), id.clone(), id.clone());
    let acts = div()
        .mt(px(12.))
        .flex()
        .items_center()
        .gap(px(6.))
        .child(
            act(format!("proj-open-{key}"), "Apri", true).on_click(cx.listener(
                move |this, _, window, cx| {
                    this.proj_open(open.clone(), false, false, window, cx);
                    cx.stop_propagation();
                },
            )),
        )
        // Con file mancanti l'export non parte: resta solo Apri, per toglierli.
        .when(!missing, |d| {
            d.child(
                act(format!("proj-exp-{key}"), export, false).on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.proj_open(exp.clone(), true, false, window, cx);
                        cx.stop_propagation();
                    },
                )),
            )
        })
        .child(div().flex_1())
        .child(
            div()
                .id(SharedString::from(format!("proj-more-{key}")))
                .size(px(36.))
                .flex_none()
                .rounded_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|st| st.bg(theme::raised()))
                .child(
                    svg()
                        .path(theme::icon("more"))
                        .size(px(18.))
                        .text_color(theme::muted()),
                )
                .tooltip(super::shell::tip("Altre azioni"))
                .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, _, cx| {
                    this.projects.menu = Some((more.clone(), ev.position()));
                    this.projects.picker = false;
                    cx.stop_propagation();
                    cx.notify();
                })),
        );
    let line = || div().truncate().line_height(px(20.));
    div()
        .id(SharedString::from(format!("proj-card-{key}")))
        .w(px(w))
        .flex_none()
        .rounded(px(16.))
        .bg(theme::surf())
        .child(cover(covers, thumbs, w))
        .child(
            div()
                .p(px(16.))
                .pt(px(14.))
                .flex()
                .flex_col()
                .child(strip(s))
                .child(div().mt(px(8.)).child(title))
                .child(line().text_color(theme::muted()).child(sub))
                .child(
                    line()
                        .id(SharedString::from(format!("proj-state-{key}")))
                        .text_color(color)
                        .child(state)
                        .when_some(lost, |d, names| {
                            d.tooltip(move |_, cx| {
                                cx.new(|_| super::shell::Tip(names.clone())).into()
                            })
                        }),
                )
                .child(acts),
        )
        .on_click(cx.listener(move |this, ev: &gpui::ClickEvent, window, cx| {
            if ev.click_count() >= 2 {
                this.proj_open(dbl.clone(), false, false, window, cx);
            }
        }))
        .on_mouse_down(
            gpui::MouseButton::Right,
            cx.listener(move |this, ev: &gpui::MouseDownEvent, _, cx| {
                this.projects.menu = Some((id.clone(), ev.position));
                this.projects.picker = false;
                cx.notify();
            }),
        )
        .into_any_element()
}

fn sep() -> impl IntoElement {
    div().h(px(1.)).mx(px(2.)).my(px(4.)).bg(theme::line())
}

fn menu(
    id: &ProjRef,
    at: Point<Pixels>,
    s: Option<&Summary>,
    cx: &mut Context<Root>,
) -> AnyElement {
    let can_export = s.is_some_and(|s| s.missing.is_empty());
    let ready = cx.global::<Ui>().fireshare_ready;
    let clip = match id {
        ProjRef::Clip(id) => clip_of(cx, *id),
        ProjRef::Montage(_) => None,
    };
    let montage = match id {
        ProjRef::Montage(f) => Some(f.clone()),
        ProjRef::Clip(_) => None,
    };
    let clip_id = clip.as_ref().map(|c| c.id);
    // Di un montaggio si apre la cartella dell'ultimo export, o del progetto.
    let path = match (&clip, s) {
        (Some(c), _) => Some(c.path.clone()),
        (None, Some(s)) => Some(match &s.export {
            ExportState::Done { file, .. } => file.clone(),
            _ => s.file.clone(),
        }),
        _ => None,
    };
    let (open, exp, up, del) = (id.clone(), id.clone(), id.clone(), id.clone());
    let list = menu_panel("proj-menu")
        .w(px(250.))
        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
            this.projects.menu = None;
            cx.notify();
        }))
        .child(
            menu_row("pm-open", "edit", "Apri nell'editor", false, true).on_click(cx.listener(
                move |this, _, window, cx| this.proj_open(open.clone(), false, false, window, cx),
            )),
        )
        .child(
            menu_row("pm-exp", "upload", "Esporta", false, can_export).when(can_export, |d| {
                d.on_click(cx.listener(move |this, _, window, cx| {
                    this.proj_open(exp.clone(), true, false, window, cx)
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
                    this.proj_open(up.clone(), true, true, window, cx)
                }))
            }),
        )
        .child(sep())
        .when_some(montage, |d, file| {
            d.child(
                menu_row("pm-ren", "rename", "Rinomina", false, true).on_click(cx.listener(
                    move |this, _, window, cx| this.proj_rename(file.clone(), window, cx),
                )),
            )
        })
        .when_some(clip_id, |d, id| {
            d.child(
                menu_row("pm-play", "tri", "Guarda la clip originale", false, true).on_click(
                    cx.listener(move |this, _, window, cx| {
                        this.projects.menu = None;
                        this.watch(id, window, cx);
                    }),
                ),
            )
        })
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
                .on_click(cx.listener(move |this, _, _, cx| this.proj_delete(&del, cx))),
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
                    this.proj_open(ProjRef::Clip(id), false, false, window, cx)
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
    deferred(
        div()
            .absolute()
            .top(px(super::shell::TOP_H + 48.))
            .right(px(super::shell::PAD))
            .child(list),
    )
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
                        .child("Un progetto nasce quando modifichi una clip: scegli una clip e premi Modifica, oppure usa Nuovo progetto."),
                )
                .child(
                    div().mt(px(8.)).flex().gap(px(8.)).child(
                        act("proj-go-lib".into(), "Vai alle clip", false)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.go(Page::Clips, cx);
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
