//! Scheda Meme del pannello a sinistra: la raccolta dell'utente, uguale in
//! ogni progetto. Miniature e durate si leggono solo per i file che si vedono.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

use clipping_core::memes;
use clipping_core::project::Chroma;

use super::super::widgets::segmented_small;
use super::online::Online;
use super::*;
use crate::editor::memes::{Listen, read_info, read_moving};

/// Miniature e durate tenute in memoria oltre a quelle a schermo.
const CAP: usize = 60;
/// Il mouse deve fermarsi prima che parta l'animazione.
const HOVER_WAIT: Duration = Duration::from_millis(120);
/// Ogni quanto si guarda se la cartella è cambiata.
const LOOK_EVERY: Duration = Duration::from_secs(1);
pub(super) const THUMB_H: f32 = 60.0;
const NOT_READABLE: &str = "Non riesco a leggere questo file";

#[derive(Clone, Copy, PartialEq)]
enum Show {
    All,
    See,
    Hear,
}

/// Quello che si sa di un file della raccolta.
#[derive(Default)]
struct Thumb {
    image: Option<Arc<RenderImage>>,
    dur_us: i64,
    gif: bool,
    green: Option<[u8; 3]>,
    failed: bool,
}

/// File sotto il mouse e la sua animazione, quando è pronta.
struct Moving {
    path: PathBuf,
    image: Option<Arc<RenderImage>>,
}

pub(super) struct MemePanel {
    /// Scheda aperta (se no, i media del progetto).
    open: bool,
    pub(super) dir: PathBuf,
    /// `None` = cartella non ancora letta.
    files: Option<Vec<PathBuf>>,
    stamp: Option<SystemTime>,
    looked: Instant,
    show: Show,
    search: Entity<TextInput>,
    _search_sub: gpui::Subscription,
    thumbs: HashMap<PathBuf, Thumb>,
    /// File a schermo nell'ultimo disegno.
    pub(super) seen: Rc<RefCell<HashSet<PathBuf>>>,
    /// Lettura in corso (una alla volta).
    loading: bool,
    moving: Option<Moving>,
    listen: Option<(PathBuf, Listen)>,
    /// Copie nella raccolta in corso.
    adding: bool,
    /// Immagini da togliere dalla GPU: serve la finestra, ce l'ha il giro
    /// dell'editor.
    trash: Vec<Arc<RenderImage>>,
    pub(super) online: Online,
}

impl MemePanel {
    pub(super) fn new(root: &Path, window: &mut Window, cx: &mut Context<Root>) -> MemePanel {
        let search = cx.new(|cx| TextInput::new("Cerca", cx));
        let sub = cx.subscribe_in(
            &search,
            window,
            |this: &mut Root, input, ev: &InputEvent, window, cx| match ev {
                InputEvent::Changed => cx.notify(),
                InputEvent::Cancel => {
                    input.update(cx, |t, cx| t.set_text("", cx));
                    if let Some(e) = &this.editor {
                        window.focus(&e.focus);
                    }
                    cx.notify();
                }
                InputEvent::Submit => {}
            },
        );
        MemePanel {
            open: false,
            dir: memes::memes_dir(root),
            files: None,
            stamp: None,
            looked: Instant::now(),
            show: Show::All,
            search,
            _search_sub: sub,
            thumbs: HashMap::new(),
            seen: Rc::default(),
            loading: false,
            moving: None,
            listen: None,
            adding: false,
            trash: Vec::new(),
            online: Online::new(window, cx),
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    /// File della raccolta (gli altri sono media del progetto).
    pub(super) fn owns(&self, path: &Path) -> bool {
        path.parent() == Some(self.dir.as_path())
    }

    /// Rilegge la cartella.
    fn list(&mut self) {
        self.looked = Instant::now();
        self.stamp = dir_stamp(&self.dir);
        let files = memes::list(&self.dir, |p| media_kind(p).is_some()).unwrap_or_else(|e| {
            crate::log_msg(&format!("meme: {e}"));
            Vec::new()
        });
        // I file spariti si dimenticano; quelli illeggibili si riprovano
        // (forse si stavano ancora copiando).
        self.forget(|p, t| !t.failed && files.contains(p));
        self.files = Some(files);
    }

    /// Tiene solo le miniature che passano `keep` e libera le altre.
    fn forget(&mut self, keep: impl Fn(&PathBuf, &Thumb) -> bool) {
        let trash = &mut self.trash;
        self.thumbs.retain(|p, t| {
            let stay = keep(p, t);
            if !stay {
                trash.extend(t.image.take());
            }
            stay
        });
    }

    fn stop_moving(&mut self) {
        self.trash.extend(self.moving.take().and_then(|m| m.image));
    }

    /// L'anteprima parte: gli ascolti si fermano.
    pub(super) fn quiet(&mut self) {
        self.listen = None;
        self.online.stop_listening();
    }

    /// Lascia andare tutto (scheda o editor chiusi).
    pub(super) fn clear(&mut self) {
        self.stop_moving();
        self.forget(|_, _| false);
        self.listen = None;
        self.online.clear();
    }

    /// Passa dalla raccolta alla ricerca online o torna indietro: quello che
    /// si lascia non occupa più memoria.
    pub(super) fn show_online(&mut self, on: bool) {
        self.clear();
        self.online.open = on;
        if !on {
            self.list();
        }
    }

    /// Toglie dalla GPU le immagini lasciate andare.
    pub(super) fn sweep(&mut self, window: &mut Window, cx: &mut App) {
        for img in self.trash.drain(..).chain(self.online.take_trash()) {
            cx.drop_image(img, Some(window));
        }
    }
}

fn dir_stamp(dir: &Path) -> Option<SystemTime> {
    std::fs::metadata(dir).and_then(|m| m.modified()).ok()
}

/// "0:03", mai 0:00.
pub(super) fn length(us: i64) -> String {
    let s = ((us + 500_000) / 1_000_000).max(1);
    format!("{}:{:02}", s / 60, s % 60)
}

/// Il nome contiene il testo cercato, senza badare alle maiuscole.
fn matches(name: &str, query: &str) -> bool {
    name.to_lowercase().contains(&query.trim().to_lowercase())
}

/// Campo di ricerca in cima al pannello.
pub(super) fn search_box(input: Entity<TextInput>) -> impl IntoElement {
    div()
        .flex_none()
        .h(px(34.))
        .px(px(12.))
        .rounded_full()
        .bg(theme::surf())
        .overflow_hidden()
        .flex()
        .items_center()
        .gap(px(8.))
        .child(
            svg()
                .path(theme::icon("search"))
                .size(px(15.))
                .flex_none()
                .text_color(theme::dim()),
        )
        .child(div().flex_1().min_w_0().child(input))
}

/// Segna `path` come visto quando l'elemento è davvero a schermo.
fn seen_mark(seen: &Rc<RefCell<HashSet<PathBuf>>>, path: &Path) -> impl IntoElement {
    let (seen, path) = (seen.clone(), path.to_path_buf());
    canvas(
        move |b, window, _| {
            if b.intersects(&window.content_mask().bounds) {
                seen.borrow_mut().insert(path);
            }
        },
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

impl Root {
    /// "Media | Meme".
    pub(super) fn ed_left_tabs(&self, meme: bool, cx: &mut Context<Self>) -> AnyElement {
        segmented(
            "ed-left",
            &[(false, "Media".into()), (true, "Meme".into())],
            meme,
            |this, meme, cx| {
                let Some(e) = this.editor.as_mut() else {
                    return;
                };
                e.memes.open = meme;
                if !meme {
                    e.memes.clear();
                } else if e.memes.online.open {
                    this.online_search(Duration::ZERO, cx);
                } else {
                    e.memes.list();
                }
                cx.notify();
            },
            cx,
        )
        .into_any_element()
    }

    /// A ogni giro dell'editor: cartella cambiata, miniature da leggere,
    /// suono finito.
    pub(super) fn meme_tick(&mut self, cx: &mut Context<Self>) {
        let Some(m) = self.editor.as_mut().map(|e| &mut e.memes) else {
            return;
        };
        if !m.open {
            return;
        }
        if m.listen.as_ref().is_some_and(|(_, l)| l.finished()) {
            m.listen = None;
            cx.notify();
        }
        if m.online.open {
            if m.online.tick() {
                cx.notify();
            }
            return;
        }
        if m.looked.elapsed() >= LOOK_EVERY {
            m.looked = Instant::now();
            if dir_stamp(&m.dir) != m.stamp {
                m.list();
                cx.notify();
            }
        }
        if m.thumbs.len() > CAP {
            let seen = m.seen.clone();
            m.forget(|p, _| seen.borrow().contains(p));
        }
        if m.loading {
            return;
        }
        let next = m
            .seen
            .borrow()
            .iter()
            .filter(|p| !m.thumbs.contains_key(*p))
            .min()
            .cloned();
        let Some(path) = next else { return };
        m.loading = true;
        let panel = m.seen.clone();
        cx.spawn(async move |this, cx| {
            let file = path.clone();
            let info = cx
                .background_executor()
                .spawn(async move { read_info(&file) })
                .await;
            let _ = this.update(cx, |r, cx| {
                // Intanto l'editor può essere un altro.
                let Some(e) = r
                    .editor
                    .as_mut()
                    .filter(|e| Rc::ptr_eq(&e.memes.seen, &panel))
                else {
                    return;
                };
                e.memes.loading = false;
                if !e.memes.open {
                    return;
                }
                let thumb = match info {
                    Ok(i) => Thumb {
                        image: i
                            .image
                            .map(|b| Arc::new(RenderImage::new(vec![image::Frame::new(b)]))),
                        dur_us: i.dur_us,
                        gif: i.gif,
                        green: i.green,
                        failed: false,
                    },
                    Err(err) => {
                        crate::log_msg(&format!("meme {}: {err:#}", path.display()));
                        Thumb {
                            failed: true,
                            ..Default::default()
                        }
                    }
                };
                if let Some(old) = e.memes.thumbs.insert(path, thumb) {
                    e.memes.trash.extend(old.image);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Mouse su una miniatura: dopo un attimo si muove.
    fn meme_hover(&mut self, path: &Path, on: bool, cx: &mut Context<Self>) {
        let Some(m) = self.editor.as_mut().map(|e| &mut e.memes) else {
            return;
        };
        if !on {
            if m.moving.as_ref().is_some_and(|v| v.path == path) {
                m.stop_moving();
                cx.notify();
            }
            return;
        }
        m.stop_moving();
        // Le immagini ferme (durata 0) non hanno niente da mostrare.
        if m.thumbs.get(path).is_none_or(|t| t.dur_us == 0) {
            return;
        }
        m.moving = Some(Moving {
            path: path.to_path_buf(),
            image: None,
        });
        let path = path.to_path_buf();
        let waits = move |r: &Root| {
            let e = r.editor.as_ref()?;
            let v = e.memes.moving.as_ref()?;
            (v.image.is_none()).then(|| v.path.clone())
        };
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(HOVER_WAIT).await;
            let still = this.read_with(cx, |r, _| waits(r)).ok().flatten();
            if still.as_ref() != Some(&path) {
                return;
            }
            let file = path.clone();
            let frames = cx
                .background_executor()
                .spawn(async move { read_moving(&file) })
                .await;
            let _ = this.update(cx, |r, cx| {
                if waits(r).as_ref() != Some(&path) {
                    return;
                }
                if let (Ok(f), Some(e)) = (frames, r.editor.as_mut())
                    && !f.is_empty()
                    && let Some(v) = e.memes.moving.as_mut()
                {
                    v.image = Some(Arc::new(RenderImage::new(f)));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn meme_listen(&mut self, path: &Path, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_mut() else {
            return;
        };
        let same = e.memes.listen.take().is_some_and(|(p, _)| p == path);
        if !same {
            e.preview.pause();
            match Listen::start(path) {
                Ok(l) => e.memes.listen = Some((path.to_path_buf(), l)),
                Err(err) => crate::log_msg(&format!("ascolto: {err}")),
            }
        }
        cx.notify();
    }

    fn meme_pick_files(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Aggiungi ai meme".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let _ = this.update(cx, |r, cx| r.meme_add_files(paths, cx));
            }
        })
        .detach();
    }

    /// Copia i file nella raccolta, senza bloccare la finestra.
    pub(super) fn meme_add_files(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_mut() else {
            return;
        };
        let (ok, bad): (Vec<PathBuf>, Vec<PathBuf>) =
            paths.into_iter().partition(|p| media_kind(p).is_some());
        let mut failed: Vec<String> = bad.iter().map(|p| file_name(p)).collect();
        e.memes.adding = true;
        let dir = e.memes.dir.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let failed = cx
                .background_executor()
                .spawn(async move {
                    for p in &ok {
                        if let Err(err) = memes::add(p, &dir) {
                            crate::log_msg(&format!("meme {}: {err}", p.display()));
                            failed.push(file_name(p));
                        }
                    }
                    failed
                })
                .await;
            let _ = this.update(cx, |r, cx| {
                if let Some(e) = r.editor.as_mut() {
                    let m = &mut e.memes;
                    m.adding = false;
                    if m.online.open {
                        m.show_online(false);
                    } else if m.open {
                        m.list();
                    }
                    // Quelli nuovi si devono vedere.
                    m.show = Show::All;
                    let search = m.search.clone();
                    search.update(cx, |t, cx| t.set_text("", cx));
                }
                if !failed.is_empty() {
                    r.show_error(format!("File non aggiunti: {}", failed.join(", ")), cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn meme_open_dir(&mut self, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_ref() else {
            return;
        };
        match std::fs::create_dir_all(&e.memes.dir) {
            Ok(()) => crate::shell_ops::open_file(&e.memes.dir),
            Err(err) => self.show_error(format!("Cartella dei meme: {err}"), cx),
        }
    }

    /// Telo verde del meme `path`, se la miniatura è già stata letta.
    pub(super) fn meme_green(&self, path: &Path) -> Option<[u8; 3]> {
        self.editor.as_ref()?.memes.thumbs.get(path)?.green
    }

    /// Meme messo prima che si leggesse la sua miniatura: il telo si cerca
    /// adesso, senza bloccare la finestra, e si toglie appena trovato.
    pub(super) fn meme_find_green(&mut self, id: u64, path: &Path, cx: &mut Context<Self>) {
        let Some(m) = self.editor.as_ref().map(|e| &e.memes) else {
            return;
        };
        if m.thumbs.contains_key(path) {
            return;
        }
        let (panel, path) = (m.seen.clone(), path.to_path_buf());
        cx.spawn(async move |this, cx| {
            let file = path.clone();
            let info = cx
                .background_executor()
                .spawn(async move { read_info(&file) })
                .await;
            let Some(color) = info.ok().and_then(|i| i.green) else {
                return;
            };
            let _ = this.update(cx, |r, cx| {
                // Fa parte dell'aggiunta: nessun passo di annulla in più.
                if let Some(e) = r.editor.as_mut()
                    && Rc::ptr_eq(&e.memes.seen, &panel)
                    && let Some(it) = e.doc.project.item_mut(id)
                    && it.source.file() == Some(&path)
                    && it.chroma.is_none()
                {
                    it.chroma = Some(Chroma {
                        color,
                        ..Default::default()
                    });
                    r.ed_changed(cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn ed_meme_panel(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(e) = self.editor.as_ref() else {
            return div().into_any_element();
        };
        let m = &e.memes;
        m.seen.borrow_mut().clear();
        let online = m.online.open;
        let body = match &m.files {
            _ if online => self.online_body(&m.online, cx),
            Some(f) if f.is_empty() && !m.adding => self.meme_empty(cx),
            Some(f) => self.meme_list(m, f, cx),
            None => div().flex_1().into_any_element(),
        };
        left_panel(self.ed_left_tabs(true, cx))
            .child(self.online_tabs(online, cx))
            .child(body)
            .drag_over::<ExternalPaths>(|s, _, _, _| s.bg(theme::hover()))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.meme_add_files(paths.paths().to_vec(), cx);
            }))
            .into_any_element()
    }

    /// Prima volta: come si riempie la raccolta.
    fn meme_empty(&self, cx: &mut Context<Self>) -> AnyElement {
        let small = |t: &'static str| div().text_size(px(12.5)).line_height(px(19.)).child(t);
        div()
            .flex_1()
            .min_h_0()
            .px(px(16.))
            .py(px(20.))
            .rounded(px(14.))
            .border_1()
            .border_dashed()
            .border_color(theme::line_strong())
            .flex()
            .flex_col()
            .justify_center()
            .gap(px(14.))
            .child(
                div()
                    .text_size(px(16.))
                    .line_height(px(20.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Trascina qui i tuoi meme"),
            )
            .child(
                small(
                    "Immagini, GIF, video e suoni. Li ritrovi in ogni progetto, \
                     non solo in questo.",
                )
                .text_color(theme::muted()),
            )
            .child(
                div()
                    .id("ed-meme-first")
                    .h(px(36.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .bg(theme::bone())
                    .text_color(theme::graphite())
                    .font_weight(FontWeight::SEMIBOLD)
                    .cursor_pointer()
                    .hover(|s| s.opacity(0.9))
                    .child("Scegli i file")
                    .on_click(cx.listener(|this, _, _, cx| this.meme_pick_files(cx))),
            )
            .child(
                small(
                    "Vengono copiati nella cartella Meme accanto alle clip. \
                     Se cancelli l'originale non si perde nulla.",
                )
                .text_color(theme::dim()),
            )
            .into_any_element()
    }

    fn meme_list(&self, m: &MemePanel, files: &[PathBuf], cx: &mut Context<Self>) -> AnyElement {
        let query = m.search.read(cx).text().to_string();
        let sound = |p: &PathBuf| media_kind(p) == Some(MediaKind::Audio);
        let (hear, see): (Vec<&PathBuf>, Vec<&PathBuf>) = files
            .iter()
            .filter(|p| matches(&memes::title(p), &query))
            .filter(|p| match m.show {
                Show::All => true,
                Show::See => !sound(p),
                Show::Hear => sound(p),
            })
            .partition(|p| sound(p));
        let nothing = hear.is_empty() && see.is_empty();
        let mut grid = div().flex().flex_col().gap(px(12.));
        for (row, two) in see.chunks(2).enumerate() {
            let mut line = div().flex().gap(px(10.));
            for (n, path) in two.iter().enumerate() {
                line = line.child(self.meme_tile(m, path, row * 2 + n, cx));
            }
            // Da solo nella riga resta largo mezza colonna.
            grid = grid.child(line.when(two.len() == 1, |d| d.child(div().flex_1())));
        }
        let mut sounds = div().flex().flex_col().gap(px(4.));
        for (n, path) in hear.iter().enumerate() {
            sounds = sounds.child(self.meme_sound(m, path, n, cx));
        }
        let list = div()
            .id("ed-meme-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                div()
                    .p(px(2.))
                    .flex()
                    .flex_col()
                    .gap(px(16.))
                    .when(!see.is_empty(), |d| d.child(grid))
                    .when(!hear.is_empty(), |d| d.child(sounds))
                    .when(nothing && !files.is_empty(), |d| {
                        d.child(
                            div()
                                .px(px(8.))
                                .py(px(22.))
                                .text_center()
                                .text_size(px(12.5))
                                .text_color(theme::muted())
                                .child(if query.trim().is_empty() {
                                    "Qui non c'è ancora niente."
                                } else {
                                    "Nessun meme si chiama così."
                                }),
                        )
                    }),
            );
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(search_box(m.search.clone()))
            .child(segmented_small(
                "ed-meme-show",
                &[
                    (Show::All, "Tutti".into()),
                    (Show::See, "Da vedere".into()),
                    (Show::Hear, "Da sentire".into()),
                ],
                m.show,
                |this, show, cx| {
                    if let Some(e) = this.editor.as_mut() {
                        e.memes.show = show;
                    }
                    cx.notify();
                },
                cx,
            ))
            .child(list)
            .child(
                div()
                    .flex_none()
                    .flex()
                    .gap(px(6.))
                    .child(
                        secondary(
                            "ed-meme-add",
                            if m.adding {
                                "Copio i file…"
                            } else {
                                "+ Aggiungi file"
                            },
                        )
                        .flex_1()
                        .justify_center()
                        .tooltip(tip(
                            "Copia i file nella raccolta. Puoi anche trascinarli qui.",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.meme_pick_files(cx))),
                    )
                    .child(
                        div()
                            .id("ed-meme-dir")
                            .size(px(32.))
                            .flex_none()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .bg(theme::raised())
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::line_strong()))
                            .child(
                                svg()
                                    .path(theme::icon("folder"))
                                    .size(px(15.))
                                    .text_color(theme::bone()),
                            )
                            .tooltip(tip("Apri la cartella dei meme"))
                            .on_click(cx.listener(|this, _, _, cx| this.meme_open_dir(cx))),
                    ),
            )
            .into_any_element()
    }

    /// Miniatura: clic = alla testina, trascinata = dove la lasci.
    fn meme_tile(
        &self,
        m: &MemePanel,
        path: &Path,
        n: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let name = memes::title(path);
        let thumb = m.thumbs.get(path);
        let badge = thumb.and_then(|t| {
            if t.gif {
                Some("GIF".to_string())
            } else {
                (t.dur_us > 0).then(|| length(t.dur_us))
            }
        });
        let moving = m
            .moving
            .as_ref()
            .filter(|v| v.path == path)
            .and_then(|v| v.image.clone());
        let picture = match (moving, thumb.and_then(|t| t.image.clone())) {
            // L'id tiene il conto dei fotogrammi: uno per animazione.
            (Some(i), _) => Some(
                img(i.clone())
                    .id(("ed-meme-moving", i.id.0))
                    .absolute()
                    .top_0()
                    .left_0()
                    .w_full()
                    .h(px(THUMB_H))
                    .rounded(px(8.))
                    .object_fit(ObjectFit::Contain)
                    .into_any_element(),
            ),
            (None, Some(i)) => Some(
                img(i)
                    .absolute()
                    .top_0()
                    .left_0()
                    .w_full()
                    .h(px(THUMB_H))
                    .rounded(px(8.))
                    .object_fit(ObjectFit::Contain)
                    .into_any_element(),
            ),
            (None, None) => None,
        };
        let failed = thumb.is_some_and(|t| t.failed);
        let (add, over, ghost_name) = (path.to_path_buf(), path.to_path_buf(), name.clone());
        div()
            .id(("ed-meme", n))
            .group("ed-meme")
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(5.))
            .cursor(CursorStyle::OpenHand)
            .child(
                div()
                    .relative()
                    .h(px(THUMB_H))
                    .rounded(px(8.))
                    .overflow_hidden()
                    .bg(theme::raised())
                    .child(seen_mark(&m.seen, path))
                    .children(picture)
                    .when(failed, |d| {
                        d.child(
                            div()
                                .size_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(11.))
                                .text_color(theme::danger())
                                .child("illeggibile"),
                        )
                    })
                    .when_some(badge, |d, b| {
                        d.child(
                            div()
                                .absolute()
                                .right(px(5.))
                                .bottom(px(5.))
                                .px(px(5.))
                                .py(px(1.))
                                .rounded(px(4.))
                                .bg(gpui::rgba(0x111216db))
                                .text_color(gpui::rgb(0xf2ece4))
                                .font_family(theme::MONO)
                                .text_size(px(10.5))
                                .child(b),
                        )
                    })
                    // Bordo sopra l'immagine, che lo coprirebbe.
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left_0()
                            .size_full()
                            .rounded(px(8.))
                            .border_2()
                            .border_color(gpui::transparent_black())
                            .group_hover("ed-meme", |s| s.border_color(theme::bone())),
                    ),
            )
            .child(
                // Il suggerimento sta sul nome: sopra la miniatura coprirebbe
                // l'animazione.
                div()
                    .id(("ed-meme-name", n))
                    .w_full()
                    .text_size(px(12.))
                    .line_clamp(1)
                    .text_ellipsis()
                    .child(name.clone())
                    .tooltip(tip(if failed {
                        format!("{name}: {NOT_READABLE}")
                    } else {
                        format!(
                            "{name}: clic per metterlo alla testina, o trascinalo sulla timeline"
                        )
                    })),
            )
            .on_hover(cx.listener(move |this, on: &bool, _, cx| this.meme_hover(&over, *on, cx)))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.ed_drop_files(std::slice::from_ref(&add), cx);
            }))
            .on_drag(MediaDrag(path.to_path_buf()), move |_, _, _, cx| {
                let name = ghost_name.clone();
                cx.new(|_| DragGhost(name))
            })
    }

    /// Riga di un suono, con l'ascolto.
    fn meme_sound(
        &self,
        m: &MemePanel,
        path: &Path,
        n: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let name = memes::title(path);
        let thumb = m.thumbs.get(path);
        let playing = m.listen.as_ref().is_some_and(|(p, _)| p == path);
        let failed = thumb.is_some_and(|t| t.failed);
        let (add, hear, ghost_name) = (path.to_path_buf(), path.to_path_buf(), name.clone());
        div()
            .id(("ed-meme-sound", n))
            .relative()
            .h(px(38.))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(4.))
            .rounded(px(8.))
            .bg(theme::surf())
            .hover(|s| s.bg(theme::hover()))
            .cursor(CursorStyle::OpenHand)
            .child(seen_mark(&m.seen, path))
            .child(
                div()
                    .id(("ed-meme-listen", n))
                    .size(px(36.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::raised()))
                    .child(
                        svg()
                            .path(theme::icon(if playing { "pause" } else { "tri" }))
                            .size(px(13.))
                            .text_color(theme::bone()),
                    )
                    .tooltip(tip(if playing { "Ferma" } else { "Ascolta" }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.meme_listen(&hear, cx);
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(12.))
                    .line_clamp(1)
                    .text_ellipsis()
                    .when(failed, |d| d.text_color(theme::danger()))
                    .child(name.clone()),
            )
            .child(
                div()
                    .pr(px(10.))
                    .flex_none()
                    .font_family(theme::MONO)
                    .text_size(px(11.))
                    .text_color(theme::dim())
                    .children(thumb.filter(|t| t.dur_us > 0).map(|t| length(t.dur_us))),
            )
            .tooltip(tip(if failed {
                format!("{name}: {NOT_READABLE}")
            } else {
                format!("{name}: clic per metterlo alla testina, o trascinalo sulla timeline")
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.ed_drop_files(std::slice::from_ref(&add), cx);
            }))
            .on_drag(MediaDrag(path.to_path_buf()), move |_, _, _, cx| {
                let name = ghost_name.clone();
                cx.new(|_| DragGhost(name))
            })
    }

    /// "Quando la GIF finisce".
    pub(super) fn ed_gif_section(&self, it: &Item, cx: &mut Context<Self>) -> AnyElement {
        props_box("Quando la GIF finisce")
            .child(segmented_small(
                "ed-gif-end",
                &[(false, "Ricomincia".into()), (true, "Si ferma".into())],
                it.gif_once,
                |this, once, cx| {
                    this.ed_edit(cx, move |p, sel, _, _| {
                        let it = sel.and_then(|id| p.item_mut(id)).ok_or(NO_ITEM)?;
                        it.gif_once = once;
                        Ok(())
                    });
                },
                cx,
            ))
            .child(hint(if it.gif_once {
                "Resta ferma sull'ultimo fotogramma."
            } else {
                "Riparte finché dura sulla timeline."
            }))
            .into_any_element()
    }

    /// "Sfondo verde": tolto o visibile, colore e regolazioni.
    pub(super) fn ed_green_section(
        &mut self,
        it: &Item,
        rel: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = it.chroma.filter(|c| c.on);
        let picking = self.editor.as_ref().is_some_and(|e| e.picking.is_some());
        let mut col = props_box("Sfondo verde").child(segmented_small(
            "ed-green",
            &[(true, "Tolto".into()), (false, "Visibile".into())],
            key.is_some(),
            |this, on, cx| {
                this.ed_edit(cx, move |p, sel, _, _| {
                    let it = sel.and_then(|id| p.item_mut(id)).ok_or(NO_ITEM)?;
                    // Colore e regolazioni restano per quando si riaccende.
                    if on || it.chroma.is_some() {
                        it.chroma.get_or_insert_default().on = on;
                    }
                    Ok(())
                });
            },
            cx,
        ));
        let Some(key) = key else {
            return col
                .child(hint("Si vede intero, col suo sfondo."))
                .into_any_element();
        };
        let [r, g, b] = key.color.map(|v| f32::from(v) / 255.0);
        col = col.child(
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(
                    div()
                        .size(px(22.))
                        .flex_none()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme::line_strong())
                        .bg(gpui::Rgba { r, g, b, a: 1.0 }),
                )
                .child(
                    div()
                        .flex_1()
                        .text_size(px(12.5))
                        .text_color(theme::muted())
                        .child("Colore tolto"),
                )
                .child(
                    secondary(
                        "ed-green-pick",
                        if picking {
                            "Annulla"
                        } else {
                            "Prendi dal video"
                        },
                    )
                    .h(px(28.))
                    .px(px(11.))
                    .text_size(px(12.))
                    .tooltip(tip("Clicca il colore da togliere nell'anteprima"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if picking {
                            this.ed_pick_cancel(cx);
                        } else {
                            this.ed_pick_start(cx);
                        }
                    })),
                ),
        );
        if picking {
            col = col.child(hint("Clicca nell'anteprima il colore da togliere."));
        }
        for k in [Knob::KeyAmount, Knob::KeySoft] {
            col = col.child(self.ed_knob(k, it, rel, cx));
        }
        col.into_any_element()
    }

    /// Contagocce: l'anteprima mostra l'elemento com'è nel file, col suo
    /// sfondo, finché non si sceglie il colore.
    fn ed_pick_start(&mut self, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_mut() else {
            return;
        };
        let Some(id) = e.selected else { return };
        let mut p = e.doc.project.clone();
        if let Some(it) = p.item_mut(id) {
            it.chroma = None;
            it.grade = Default::default();
            it.opacity = 1.0;
            (it.fade_in_us, it.fade_out_us) = (0, 0);
            it.trans_in = None;
            // Solo i keyframe che lo spostano: gli altri cambiano i colori.
            it.keys
                .retain(|k| matches!(k.prop, Prop::X | Prop::Y | Prop::Scale | Prop::Rotation));
        }
        e.preview.pause();
        e.preview.set_project(&p);
        e.picking = Some(id);
        cx.notify();
    }

    pub(super) fn ed_pick_cancel(&mut self, cx: &mut Context<Self>) {
        if let Some(e) = self.editor.as_mut()
            && e.picking.take().is_some()
        {
            e.preview.set_project(&e.doc.project);
            cx.notify();
        }
    }

    /// Clic nell'anteprima col contagocce, in px del canvas. Fuori
    /// dall'elemento non succede niente.
    pub(super) fn ed_pick_at(&mut self, id: u64, x: f32, y: f32, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_ref() else {
            return;
        };
        let p = &e.doc.project;
        let on_it = hit_at(p, e.preview.position_us(), x, y).is_some_and(|h| h.0 == id);
        let color = e
            .preview
            .frame()
            .filter(|_| on_it)
            .and_then(|f| color_at(&f.bgra, f.w, f.h, x / p.width as f32, y / p.height as f32));
        let Some(color) = color else { return };
        self.ed_edit(cx, move |p, _, _, _| {
            let it = p.item_mut(id).ok_or(NO_ITEM)?;
            it.chroma = Some(Chroma {
                on: true,
                color,
                ..it.chroma.unwrap_or_default()
            });
            Ok(())
        });
    }
}

const NO_ITEM: &str = "nessun elemento";

/// Colore medio (RGB) di 3×3 punti attorno a (`fx`, `fy`), da 0 a 1.
fn color_at(bgra: &[u8], w: u32, h: u32, fx: f32, fy: f32) -> Option<[u8; 3]> {
    if !(0.0..1.0).contains(&fx) || !(0.0..1.0).contains(&fy) {
        return None;
    }
    let (cx, cy) = ((fx * w as f32) as i64, (fy * h as f32) as i64);
    let mut sum = [0u32; 3];
    let mut n = 0;
    for y in (cy - 1).max(0)..=(cy + 1).min(i64::from(h) - 1) {
        for x in (cx - 1).max(0)..=(cx + 1).min(i64::from(w) - 1) {
            let i = (y * i64::from(w) + x) as usize * 4;
            let px = bgra.get(i..i + 3)?;
            sum = [
                sum[0] + u32::from(px[2]),
                sum[1] + u32::from(px[1]),
                sum[2] + u32::from(px[0]),
            ];
            n += 1;
        }
    }
    (n > 0).then(|| sum.map(|s| (s / n) as u8))
}

/// Riquadro con titolo nelle Proprietà.
fn props_box(title: &'static str) -> gpui::Div {
    div()
        .p(px(12.))
        .rounded(px(12.))
        .bg(theme::surf())
        .flex()
        .flex_col()
        .gap(px(9.))
        .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
}

fn hint(text: &'static str) -> gpui::Div {
    div()
        .text_size(px(12.5))
        .text_color(theme::muted())
        .child(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_lengths() {
        assert!(matches("Gatto che Balla", " balla "));
        assert!(matches("Però", "PERÒ"));
        assert!(matches("x", ""));
        assert!(!matches("gatto", "cane"));
        assert_eq!(length(200_000), "0:01");
        assert_eq!(length(3_400_000), "0:03");
        assert_eq!(length(75_000_000), "1:15");
    }

    #[test]
    fn picks_the_color_under_the_click() {
        // 4×2: metà sinistra verde, metà destra rossa.
        let bgra: Vec<u8> = (0..8)
            .flat_map(|i| {
                if i % 4 < 2 {
                    [64, 177, 0, 255]
                } else {
                    [0, 0, 255, 255]
                }
            })
            .collect();
        assert_eq!(color_at(&bgra, 4, 2, 0.0, 0.1), Some([0, 177, 64]));
        assert_eq!(color_at(&bgra, 4, 2, 0.9, 0.9), Some([255, 0, 0]));
        assert_eq!(color_at(&bgra, 4, 2, 1.2, 0.5), None);
    }
}
