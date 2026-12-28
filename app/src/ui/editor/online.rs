//! "Online" nella scheda Meme: suoni e immagini liberi da Openverse, più i
//! siti dei meme famosi da aprire nel browser.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use clipping_core::memes;
use clipping_share::openverse::{Found, Kind, Openverse, SearchError};

use super::super::widgets::segmented_small;
use super::memes::{THUMB_H, length, search_box};
use super::*;
use crate::editor::memes::{Listen, read_thumb};

/// Si cerca quando si smette di scrivere.
const TYPING: Duration = Duration::from_millis(600);
const MIN_CHARS: usize = 2;
/// Miniature scaricate insieme.
const AT_ONCE: usize = 3;
/// Parole pronte, prima di cercare.
fn ideas(kind: Kind) -> [&'static str; 7] {
    match kind {
        Kind::Sound => [
            "boom",
            "laugh",
            "applause",
            "sad trombone",
            "crickets",
            "buzzer",
            "drum roll",
        ],
        Kind::Image => [
            "bomb",
            "clown",
            "skull",
            "money",
            "sunglasses",
            "fire",
            "thumbs up",
        ],
    }
}

/// Uno solo per tutta l'app: tiene il token. La chiave arriva dalla CI
/// (segreti del repo); senza, Openverse concede poche ricerche al giorno.
static OPENVERSE: LazyLock<Openverse> = LazyLock::new(|| {
    let id = option_env!("CLIPPING_OPENVERSE_ID").unwrap_or_default();
    let secret = option_env!("CLIPPING_OPENVERSE_SECRET").unwrap_or_default();
    Openverse::new((!id.is_empty() && !secret.is_empty()).then_some((id, secret)))
});

enum Results {
    /// Niente da cercare.
    Idle,
    Busy,
    Done(Vec<Found>),
    Failed(&'static str),
}

pub(super) struct Online {
    /// Voce scelta (se no, la raccolta).
    pub(super) open: bool,
    kind: Kind,
    search: Entity<TextInput>,
    _search_sub: gpui::Subscription,
    results: Results,
    /// Cambia a ogni ricerca: le risposte di quelle vecchie si buttano.
    turn: u64,
    /// `None` = miniatura non arrivata.
    thumbs: HashMap<String, Option<Arc<RenderImage>>>,
    /// Già copiati nella raccolta da quando l'editor è aperto.
    saved: HashMap<String, PathBuf>,
    /// In scaricamento.
    busy: HashSet<String>,
    listen: Option<(String, Listen)>,
    /// Suoni già scaricati per ascoltarli.
    heard: HashMap<String, Fetched>,
    /// Ultimo suono da ascoltare: vale solo questo quando arriva.
    wanted: Option<String>,
    trash: Vec<Arc<RenderImage>>,
}

impl Online {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Root>) -> Online {
        let search = cx.new(|cx| TextInput::new("Cerca online, in inglese", cx));
        let sub = cx.subscribe_in(
            &search,
            window,
            |this: &mut Root, input, ev: &InputEvent, window, cx| match ev {
                InputEvent::Changed => this.online_search(TYPING, cx),
                InputEvent::Submit => this.online_search(Duration::ZERO, cx),
                InputEvent::Cancel => {
                    input.update(cx, |t, cx| t.set_text("", cx));
                    if let Some(e) = &this.editor {
                        window.focus(&e.focus);
                    }
                    this.online_search(Duration::ZERO, cx);
                }
            },
        );
        Online {
            open: false,
            kind: Kind::Sound,
            search,
            _search_sub: sub,
            results: Results::Idle,
            turn: next(),
            thumbs: HashMap::new(),
            saved: HashMap::new(),
            busy: HashSet::new(),
            listen: None,
            heard: HashMap::new(),
            wanted: None,
            trash: Vec::new(),
        }
    }

    /// Lascia andare suono, risultati e file di passaggio. Il testo cercato
    /// resta scritto.
    pub(super) fn clear(&mut self) {
        self.stop_listening();
        self.turn = next();
        self.results = Results::Idle;
        self.trash
            .extend(self.thumbs.drain().filter_map(|(_, i)| i));
        self.heard.clear();
    }

    pub(super) fn stop_listening(&mut self) {
        self.listen = None;
        self.wanted = None;
    }

    /// Il suono è finito: vero se c'è da ridisegnare.
    pub(super) fn tick(&mut self) -> bool {
        let ended = self.listen.as_ref().is_some_and(|(_, l)| l.finished());
        if ended {
            self.listen = None;
        }
        ended
    }

    pub(super) fn take_trash(&mut self) -> Vec<Arc<RenderImage>> {
        std::mem::take(&mut self.trash)
    }
}

/// Numero mai usato prima in questo avvio.
fn next() -> u64 {
    static N: AtomicU64 = AtomicU64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

/// Cartella dei file di passaggio. La prima volta butta quelle rimaste da
/// avvii precedenti.
static TMP: LazyLock<PathBuf> = LazyLock::new(|| {
    const NAME: &str = "clipping-online-";
    let tmp = std::env::temp_dir();
    for old in std::fs::read_dir(&tmp).into_iter().flatten().flatten() {
        if old.file_name().to_string_lossy().starts_with(NAME) {
            let _ = std::fs::remove_dir_all(old.path());
        }
    }
    tmp.join(format!("{NAME}{}", std::process::id()))
});

/// File scaricato, in una cartella tutta sua che sparisce con lui: ascolto e
/// aggiunta non si pestano i piedi.
struct Fetched {
    dir: PathBuf,
    path: PathBuf,
}

impl Drop for Fetched {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Scarica `f`. Da chiamare fuori dal thread della finestra.
fn fetch(f: &Found) -> Result<Fetched, String> {
    let dir = TMP.join(next().to_string());
    let got = Fetched {
        path: dir.join(memes::file_name(&f.title, &f.ext)),
        dir,
    };
    OPENVERSE
        .download(f, &got.path)
        .map_err(|e| e.to_string())?;
    Ok(got)
}

fn message(e: &SearchError) -> &'static str {
    match e {
        SearchError::TooMany => "Troppe ricerche: Openverse chiede di riprovare più tardi.",
        SearchError::Network(_) => "Openverse non risponde. Controlla la connessione e riprova.",
    }
}

/// Testo pronto per un indirizzo web.
fn encoded(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// GIPHY si apre già sulla ricerca; SoundboardGuys non ha una pagina di
/// ricerca con indirizzo proprio.
fn giphy_url(text: &str) -> String {
    match text.trim() {
        "" => "https://giphy.com/".into(),
        t => format!("https://giphy.com/search/{}", encoded(t)),
    }
}

impl Root {
    fn online(&mut self) -> Option<&mut Online> {
        self.editor.as_mut().map(|e| &mut e.memes.online)
    }

    /// "Raccolta | Online".
    pub(super) fn online_tabs(&self, open: bool, cx: &mut Context<Self>) -> AnyElement {
        segmented_small(
            "ed-meme-from",
            &[(false, "Raccolta".into()), (true, "Online".into())],
            open,
            |this, open, cx| {
                if let Some(e) = this.editor.as_mut() {
                    e.memes.show_online(open);
                }
                if open {
                    this.online_search(Duration::ZERO, cx);
                }
                cx.notify();
            },
            cx,
        )
        .into_any_element()
    }

    /// Cerca il testo scritto, dopo `wait`.
    pub(super) fn online_search(&mut self, wait: Duration, cx: &mut Context<Self>) {
        let Some(o) = self.online() else { return };
        o.stop_listening();
        o.turn = next();
        o.trash.extend(o.thumbs.drain().filter_map(|(_, i)| i));
        let (turn, kind) = (o.turn, o.kind);
        let text = o.search.read(cx).text().trim().to_string();
        cx.notify();
        let Some(o) = self.online() else { return };
        if text.chars().count() < MIN_CHARS {
            o.results = Results::Idle;
            return;
        }
        o.results = Results::Busy;
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let still = |r: &Root| {
                r.editor
                    .as_ref()
                    .is_some_and(|e| e.memes.online.turn == turn)
            };
            if !this.read_with(cx, |r, _| still(r)).unwrap_or(false) {
                return;
            }
            let found = cx
                .background_executor()
                .spawn(async move {
                    let found = OPENVERSE.search(kind, &text);
                    if let Some(why) = OPENVERSE.key_problem() {
                        crate::log_msg(&format!("openverse, chiave non accettata: {why}"));
                    }
                    found
                })
                .await;
            let _ = this.update(cx, |r, cx| {
                if !still(r) {
                    return;
                }
                let results = match found {
                    Ok(v) => {
                        let thumbs: Vec<Found> =
                            v.iter().filter(|f| f.thumb.is_some()).cloned().collect();
                        // Dall'alto in basso, un po' per uno.
                        for n in 0..AT_ONCE.min(thumbs.len()) {
                            let some = thumbs.iter().skip(n).step_by(AT_ONCE).cloned();
                            r.online_thumbs(turn, some.collect(), cx);
                        }
                        Results::Done(v)
                    }
                    Err(e) => {
                        crate::log_msg(&format!("openverse: {e}"));
                        Results::Failed(message(&e))
                    }
                };
                if let Some(o) = r.online() {
                    o.results = results;
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Scarica le miniature una dopo l'altra.
    fn online_thumbs(&self, turn: u64, list: Vec<Found>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            for f in list {
                let id = f.id.clone();
                let img = cx
                    .background_executor()
                    .spawn(async move {
                        let read = |url: &str| {
                            let bytes = OPENVERSE.thumb(url).map_err(|e| e.to_string())?;
                            read_thumb(&bytes).map_err(|e| format!("{e:#}"))
                        };
                        // Openverse non ha tutte le miniature: allora il file.
                        read(f.thumb.as_deref().unwrap_or(&f.url)).or_else(|_| read(&f.url))
                    })
                    .await;
                let going = this.update(cx, |r, cx| {
                    let Some(o) = r.online().filter(|o| o.turn == turn) else {
                        return false;
                    };
                    let img = match img {
                        Ok(b) => Some(Arc::new(RenderImage::new(vec![image::Frame::new(b)]))),
                        Err(e) => {
                            crate::log_msg(&format!("openverse, miniatura: {e}"));
                            None
                        }
                    };
                    o.thumbs.insert(id, img);
                    cx.notify();
                    true
                });
                if !going.unwrap_or(false) {
                    return;
                }
            }
        })
        .detach();
    }

    fn online_listen(&mut self, f: &Found, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_mut() else {
            return;
        };
        let o = &mut e.memes.online;
        let playing = o.listen.take().is_some_and(|(id, _)| id == f.id);
        let loading = o.wanted.take().is_some_and(|id| id == f.id);
        cx.notify();
        if playing || loading {
            return;
        }
        if o.heard.contains_key(&f.id) {
            self.online_play(f, cx);
            return;
        }
        e.preview.pause();
        o.wanted = Some(f.id.clone());
        let f = f.clone();
        cx.spawn(async move |this, cx| {
            let file = f.clone();
            let got = cx
                .background_executor()
                .spawn(async move { fetch(&file) })
                .await;
            let _ = this.update(cx, |r, cx| {
                let Some(o) = r
                    .online()
                    .filter(|o| o.wanted.as_deref() == Some(f.id.as_str()))
                else {
                    return;
                };
                o.wanted = None;
                match got {
                    Ok(file) => {
                        o.heard.insert(f.id.clone(), file);
                        r.online_play(&f, cx);
                    }
                    Err(e) => {
                        crate::log_msg(&format!("openverse, ascolto: {e}"));
                        r.show_error(format!("\"{}\" non si scarica. Riprova.", f.title), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Fa sentire un suono già scaricato.
    fn online_play(&mut self, f: &Found, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_mut() else {
            return;
        };
        let o = &mut e.memes.online;
        let Some(file) = o.heard.get(&f.id) else {
            return;
        };
        // Nel frattempo l'anteprima può essere ripartita.
        e.preview.pause();
        match Listen::start(&file.path) {
            Ok(l) => o.listen = Some((f.id.clone(), l)),
            Err(e) => crate::log_msg(&format!("openverse, ascolto: {e}")),
        }
        cx.notify();
    }

    /// Copia nella raccolta e mette alla testina.
    fn online_add(&mut self, f: &Found, cx: &mut Context<Self>) {
        let Some(e) = self.editor.as_mut() else {
            return;
        };
        let o = &mut e.memes.online;
        if let Some(p) = o.saved.get(&f.id).filter(|p| p.exists()).cloned() {
            self.ed_drop_files(&[p], cx);
            return;
        }
        if !o.busy.insert(f.id.clone()) {
            return;
        }
        let (dir, panel, f) = (e.memes.dir.clone(), e.memes.seen.clone(), f.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let file = f.clone();
            let got = cx
                .background_executor()
                .spawn(async move {
                    let tmp = fetch(&file)?;
                    memes::add(&tmp.path, &dir).map_err(|e| e.to_string())
                })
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
                e.memes.online.busy.remove(&f.id);
                match got {
                    Ok(p) => {
                        e.memes.online.saved.insert(f.id.clone(), p.clone());
                        r.ed_drop_files(&[p], cx);
                    }
                    Err(e) => {
                        crate::log_msg(&format!("openverse, scaricamento: {e}"));
                        r.show_error(format!("\"{}\" non si scarica. Riprova.", f.title), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn online_body(&self, o: &Online, cx: &mut Context<Self>) -> AnyElement {
        let text = o.search.read(cx).text().to_string();
        let results =
            match &o.results {
                Results::Idle => self.online_ideas(o.kind, cx),
                Results::Busy => note(None, "Cerco…"),
                Results::Failed(why) => div()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap(px(10.))
                    .child(note(None, why))
                    .child(secondary("ed-online-again", "Riprova").on_click(
                        cx.listener(|this, _, _, cx| this.online_search(Duration::ZERO, cx)),
                    ))
                    .into_any_element(),
                Results::Done(v) if v.is_empty() => note(
                    Some("Niente di libero con questo nome"),
                    "Prova una parola inglese, o cerca sui siti qui sotto.",
                ),
                Results::Done(v) if o.kind == Kind::Sound => {
                    let mut col = div().flex().flex_col().gap(px(4.));
                    for (n, f) in v.iter().enumerate() {
                        col = col.child(self.online_sound(o, f, n, cx));
                    }
                    col.into_any_element()
                }
                Results::Done(v) => {
                    let mut grid = div().flex().flex_col().gap(px(12.));
                    for (row, two) in v.chunks(2).enumerate() {
                        let mut line = div().flex().gap(px(10.));
                        for (n, f) in two.iter().enumerate() {
                            line = line.child(self.online_image(o, f, row * 2 + n, cx));
                        }
                        grid = grid.child(line.when(two.len() == 1, |d| d.child(div().flex_1())));
                    }
                    grid.into_any_element()
                }
            };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(search_box(o.search.clone()))
            .child(segmented_small(
                "ed-online-kind",
                &[
                    (Kind::Sound, "Suoni".into()),
                    (Kind::Image, "Immagini".into()),
                ],
                o.kind,
                |this, kind, cx| {
                    if let Some(o) = this.online().filter(|o| o.kind != kind) {
                        o.kind = kind;
                        this.online_search(Duration::ZERO, cx);
                    }
                },
                cx,
            ))
            .child(
                div()
                    // Una lista nuova parte dall'alto.
                    .id(("ed-online-list", o.turn))
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(div().p(px(2.)).child(results)),
            )
            .child(online_sites(&text, !matches!(o.results, Results::Idle)))
            .into_any_element()
    }

    fn online_ideas(&self, kind: Kind, cx: &mut Context<Self>) -> AnyElement {
        let mut row = div().flex().flex_wrap().gap(px(6.));
        for (n, word) in ideas(kind).into_iter().enumerate() {
            row = row.child(
                secondary(("ed-online-idea", n), word)
                    .h(px(30.))
                    .px(px(12.))
                    .text_size(px(12.5))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(o) = this.online() {
                            let search = o.search.clone();
                            // Senza avviso: si cerca subito, non a fine scrittura.
                            search.update(cx, |t, cx| t.replace_text(word, cx));
                        }
                        this.online_search(Duration::ZERO, cx);
                    })),
            );
        }
        row.into_any_element()
    }

    fn online_sound(
        &self,
        o: &Online,
        f: &Found,
        n: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let playing = o.listen.as_ref().is_some_and(|(id, _)| *id == f.id);
        let loading = o.wanted.as_deref() == Some(f.id.as_str());
        let (hear, add) = (f.clone(), f.clone());
        div()
            .id(("ed-online-sound", n))
            .h(px(38.))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(4.))
            .rounded(px(8.))
            .bg(theme::surf())
            .cursor_pointer()
            .hover(|s| s.bg(theme::hover()))
            .child(
                div()
                    .id(("ed-online-listen", n))
                    .size(px(36.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .hover(|s| s.bg(theme::raised()))
                    .child(
                        svg()
                            .path(theme::icon(if playing || loading {
                                "pause"
                            } else {
                                "tri"
                            }))
                            .size(px(13.))
                            .text_color(if loading { theme::dim() } else { theme::bone() }),
                    )
                    .tooltip(tip(if playing || loading {
                        "Ferma"
                    } else {
                        "Ascolta"
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.online_listen(&hear, cx);
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(12.))
                    .line_clamp(1)
                    .text_ellipsis()
                    .child(f.title.clone()),
            )
            .children(state_mark(o, f))
            .child(
                div()
                    .pr(px(10.))
                    .flex_none()
                    .font_family(theme::MONO)
                    .text_size(px(11.))
                    .text_color(theme::dim())
                    .child(length(f.dur_us)),
            )
            .tooltip(tip(add_tip(o, f)))
            .on_click(cx.listener(move |this, _, _, cx| this.online_add(&add, cx)))
    }

    fn online_image(
        &self,
        o: &Online,
        f: &Found,
        n: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let add = f.clone();
        let thumb = o.thumbs.get(&f.id);
        div()
            .id(("ed-online-image", n))
            .group("ed-online")
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(5.))
            .cursor_pointer()
            .child(
                div()
                    .relative()
                    .h(px(THUMB_H))
                    .rounded(px(8.))
                    .overflow_hidden()
                    .bg(theme::raised())
                    .children(thumb.cloned().flatten().map(|i| {
                        img(i)
                            .absolute()
                            .top_0()
                            .left_0()
                            .w_full()
                            .h(px(THUMB_H))
                            .rounded(px(8.))
                            .object_fit(ObjectFit::Contain)
                    }))
                    .when(matches!(thumb, Some(None)), |d| {
                        d.child(
                            div()
                                .size_full()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(11.))
                                .text_color(theme::muted())
                                .child("senza anteprima"),
                        )
                    })
                    .children(state_mark(o, f).map(|m| {
                        div()
                            .absolute()
                            .right(px(5.))
                            .bottom(px(5.))
                            .p(px(2.))
                            .rounded(px(4.))
                            .bg(gpui::rgba(0x111216db))
                            .child(m)
                    }))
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
                            .group_hover("ed-online", |s| s.border_color(theme::bone())),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .text_size(px(12.))
                    .line_clamp(1)
                    .text_ellipsis()
                    .child(f.title.clone()),
            )
            .tooltip(tip(add_tip(o, f)))
            .on_click(cx.listener(move |this, _, _, cx| this.online_add(&add, cx)))
    }
}

/// Tasti che aprono i siti dei meme famosi; `small` = senza spiegazioni, per
/// lasciare posto ai risultati.
fn online_sites(text: &str, small: bool) -> impl IntoElement + use<> {
    let site = |id: &'static str, name: &'static str, url: String| {
        secondary(id, name)
            .h(px(30.))
            .px(px(11.))
            .gap(px(6.))
            .text_size(px(12.))
            .child(
                svg()
                    .path(theme::icon("ext"))
                    .size(px(12.))
                    .flex_none()
                    .text_color(theme::muted()),
            )
            .tooltip(tip(format!(
                "Meme famosi: apri {name} nel browser, scarica e trascina qui"
            )))
            .on_click(move |_, _, cx| cx.open_url(&url))
    };
    div()
        .flex_none()
        .pt(px(10.))
        .border_t_1()
        .border_color(theme::line())
        .flex()
        .flex_col()
        .gap(px(7.))
        .when(!small, |d| {
            d.child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Meme famosi"),
            )
        })
        .child(
            div()
                .flex()
                .gap(px(6.))
                .child(site(
                    "ed-online-sg",
                    "SoundboardGuys",
                    "https://soundboardguys.com/categories/meme".into(),
                ))
                .child(site("ed-online-giphy", "GIPHY", giphy_url(text))),
        )
        .when(!small, |d| {
            d.child(
                div()
                    .text_size(px(11.5))
                    .text_color(theme::dim())
                    .child("Scarichi dal browser e trascini qui."),
            )
        })
}

/// Spunta "nella raccolta", o puntini mentre si scarica.
fn state_mark(o: &Online, f: &Found) -> Option<AnyElement> {
    if o.busy.contains(&f.id) {
        return Some(
            div()
                .flex_none()
                .text_size(px(11.))
                .text_color(gpui::rgb(0xf2ece4))
                .child("…")
                .into_any_element(),
        );
    }
    o.saved.contains_key(&f.id).then(|| {
        svg()
            .path(theme::icon("check"))
            .size(px(13.))
            .flex_none()
            .text_color(gpui::rgb(0xf2ece4))
            .into_any_element()
    })
}

fn add_tip(o: &Online, f: &Found) -> String {
    if o.busy.contains(&f.id) {
        format!("{}: lo scarico…", f.title)
    } else if o.saved.contains_key(&f.id) {
        format!(
            "{}: è nella raccolta. Clic per metterlo alla testina",
            f.title
        )
    } else {
        format!("{}: clic per scaricarlo e metterlo alla testina", f.title)
    }
}

fn note(title: Option<&'static str>, text: &'static str) -> AnyElement {
    div()
        .px(px(4.))
        .py(px(12.))
        .flex()
        .flex_col()
        .gap(px(4.))
        .text_size(px(12.5))
        .line_height(px(19.))
        .text_color(theme::muted())
        .children(title.map(|t| {
            div()
                .text_color(theme::bone())
                .font_weight(FontWeight::SEMIBOLD)
                .child(t)
        }))
        .child(text)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_addresses() {
        assert_eq!(giphy_url("  "), "https://giphy.com/");
        assert_eq!(
            giphy_url(" gatto & perché "),
            "https://giphy.com/search/gatto%20%26%20perch%C3%A9"
        );
    }
}
