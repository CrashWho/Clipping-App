//! Anteprima dell'editor: un thread decodifica gli elementi visibili alla
//! testina (video ridotti alla larghezza dell'anteprima, immagini), li
//! compone su GPU con lo stesso compositor dell'export (`scene_at`) e mixa
//! l'audio di tutti gli elementi verso WASAPI (`mix_at`). Le sorgenti si aprono solo vicino alla testina e
//! si chiudono quando si allontana (RAM).

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clipping_audio::AudioOut;
use clipping_core::playback::{Clock, MIX_RATE, frames_before, us_to_frame};
use clipping_core::project::{Item, Project, Source, TextStyle, TrackKind};
use clipping_core::scene::{audio_items, mix_at, scene_at};
use clipping_core::stretch::Stretch;
use clipping_gfx::{Compositor, DrawLayer};
use clipping_media::{AudioPick, Reader, Sample};

use super::grade::Luts;
use super::text;

/// Larghezza massima dei frame dell'anteprima.
/// Larghezza dei frame per un'anteprima alta `h` (16:9).
pub fn preview_width(h: u32) -> u32 {
    h * 16 / 9
}
/// Le sorgenti si aprono entro questo margine dalla testina.
const OPEN_MARGIN_US: i64 = 2_000_000;
/// Audio tenuto pronto verso il dispositivo.
const AUDIO_AHEAD_US: i64 = 200_000;
/// Blocco di mix.
const CHUNK_US: i64 = 20_000;

/// Frame composto dell'anteprima.
#[derive(Clone)]
pub struct Frame {
    pub version: u64,
    pub w: u32,
    pub h: u32,
    pub bgra: Arc<Vec<u8>>,
}

#[derive(Default)]
struct Shared {
    frame: Option<Frame>,
    ack: u64,
    version: u64,
    error: Option<String>,
}

enum Cmd {
    /// Progetto nuovo; `true` se sono cambiati file o tempi (si rilegge).
    Project(Arc<Project>, bool),
    Seek(i64, u64),
    Play(bool),
    /// Nuova larghezza dei frame: i video si riaprono.
    Width(u32),
}

pub struct Preview {
    shared: Arc<Mutex<Shared>>,
    target: Arc<AtomicI64>,
    cmd: Option<Sender<Cmd>>,
    thread: Option<std::thread::JoinHandle<()>>,
    audio: Option<Arc<AudioOut>>,
    playing: bool,
    base_us: i64,
    played0: i64,
    started: Instant,
    /// Posizione liscia dietro all'audio, mossa da `tick`.
    clock: Clock,
    ticked: Instant,
    generation: u64,
    duration_us: i64,
    /// `Project::timing_key` dell'ultimo progetto mandato con `set_project`.
    timing: u64,
}

impl Preview {
    pub fn new(project: &Project, width: u32) -> Preview {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let target = Arc::new(AtomicI64::new(0));
        let audio = AudioOut::start().ok().map(Arc::new);
        if let Some(a) = &audio {
            a.pause();
        }
        let (tx, rx) = mpsc::channel();
        let p = Arc::new(project.clone());
        let (sh, tg, au) = (shared.clone(), target.clone(), audio.clone());
        let thread = std::thread::Builder::new()
            .name("clipping-preview".into())
            .spawn(move || worker(p, width, sh, tg, au, rx))
            .ok();
        Preview {
            shared,
            target,
            cmd: Some(tx),
            thread,
            audio,
            playing: false,
            base_us: 0,
            played0: 0,
            started: Instant::now(),
            clock: Clock::default(),
            ticked: Instant::now(),
            generation: 0,
            duration_us: project.duration_us(),
            timing: project.timing_key(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn send(&self, c: Cmd) {
        if let Some(tx) = &self.cmd {
            let _ = tx.send(c);
        }
    }

    /// Nuovo stato del progetto (dopo ogni modifica). Se cambiano solo
    /// volume, dissolvenze o aspetto non si riparte: niente scatti.
    pub fn set_project(&mut self, p: &Project) {
        let key = p.timing_key();
        let retime = key != self.timing;
        self.timing = key;
        self.duration_us = p.duration_us();
        self.send(Cmd::Project(Arc::new(p.clone()), retime));
        if retime {
            // L'audio già in coda è del progetto vecchio.
            let pos = self.position_us();
            self.seek(pos);
        }
    }

    /// Cambia la risoluzione dei frame (pixel di larghezza).
    pub fn set_width(&mut self, w: u32) {
        self.send(Cmd::Width(w));
    }

    /// Durante un trascinamento: il progetto cambia a ogni movimento, si
    /// rilegge tutto una volta sola a fine trascinamento (`set_project`).
    pub fn update_live(&mut self, p: &Project) {
        self.duration_us = p.duration_us();
        self.send(Cmd::Project(Arc::new(p.clone()), false));
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn error(&self) -> Option<String> {
        self.lock().error.take()
    }

    pub fn position_us(&self) -> i64 {
        if !self.playing {
            return self.base_us;
        }
        let pos = match &self.audio {
            Some(_) => self.base_us + self.clock.us(),
            None => self.base_us + self.started.elapsed().as_micros() as i64,
        };
        pos.min(self.duration_us)
    }

    pub fn play(&mut self) {
        if self.playing {
            return;
        }
        if self.base_us >= self.duration_us {
            self.seek(0);
        }
        self.playing = true;
        self.started = Instant::now();
        self.clock = Clock::default();
        self.ticked = self.started;
        if let Some(a) = &self.audio {
            self.played0 = if self.lock().ack == self.generation {
                a.played_us()
            } else {
                0
            };
            a.resume();
        }
        self.send(Cmd::Play(true));
    }

    pub fn pause(&mut self) {
        if !self.playing {
            return;
        }
        self.base_us = self.position_us();
        self.playing = false;
        if let Some(a) = &self.audio {
            a.pause();
        }
        self.send(Cmd::Play(false));
    }

    pub fn toggle(&mut self) {
        if self.playing {
            self.pause()
        } else {
            self.play()
        }
    }

    pub fn seek(&mut self, us: i64) {
        let us = us.clamp(0, self.duration_us.max(0));
        self.generation += 1;
        self.base_us = us;
        self.played0 = 0;
        self.started = Instant::now();
        self.clock = Clock::default();
        self.target.store(us, Ordering::Release);
        self.send(Cmd::Seek(us, self.generation));
    }

    /// Da chiamare a ogni giro della UI: aggiorna la testina per il thread e
    /// ferma la riproduzione in fondo. Restituisce la posizione.
    pub fn tick(&mut self) -> i64 {
        let now = Instant::now();
        let dt = (now - self.ticked).as_micros() as i64;
        self.ticked = now;
        // Dopo un salto l'audio vecchio non conta.
        if self.playing
            && let Some(a) = &self.audio
            && self.lock().ack == self.generation
        {
            self.clock.tick(a.played_us() - self.played0, dt);
        }
        let pos = self.position_us();
        self.target.store(pos, Ordering::Release);
        if self.playing && pos >= self.duration_us {
            self.pause();
            self.base_us = self.duration_us;
        }
        pos
    }

    /// Versione dei frame: cambia quando arriva qualcosa di nuovo.
    pub fn version(&self) -> u64 {
        self.lock().version
    }

    /// Ultimo frame composto.
    pub fn frame(&self) -> Option<Frame> {
        self.lock().frame.clone()
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.cmd = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Come è andata la riproduzione accelerata: una riga nel log quando finisce,
/// per capire dove si perde tempo sui PC degli altri.
#[derive(Default)]
struct FastStats {
    shown: u32,
    late: u32,
    wait: Duration,
    worst: Duration,
}

impl FastStats {
    fn add(&mut self, wait: Duration, late: bool) {
        self.shown += 1;
        self.late += u32::from(late);
        self.wait += wait;
        self.worst = self.worst.max(wait);
    }

    fn log(self) {
        if self.shown < 30 {
            return;
        }
        crate::log_msg(&format!(
            "anteprima accelerata: {} fotogrammi, {} in ritardo, attesa media {:.1} ms, massima {:.1} ms",
            self.shown,
            self.late,
            self.wait.as_secs_f32() * 1000.0 / self.shown as f32,
            self.worst.as_secs_f32() * 1000.0,
        ));
    }
}

struct VSrc {
    reader: Option<Reader>,
    /// Tempo nel file dell'ultimo frame dato.
    last: i64,
    frame_us: i64,
    image_done: bool,
    /// Stile del titolo già caricato (vedi `style_key`).
    text_key: Option<u64>,
    /// Aperto in anticipo e già posizionato qui (tempo nel file).
    primed_at: Option<i64>,
    /// Accelerato: il prossimo frame, già pronto.
    ahead: Option<Shot>,
}

/// Frame decodificato: tempo nel file, misura, pixel.
type Shot = (i64, u32, u32, Vec<u8>);

impl VSrc {
    fn new(frame_us: i64) -> VSrc {
        VSrc {
            reader: None,
            last: i64::MIN,
            frame_us,
            image_done: false,
            text_key: None,
            primed_at: None,
            ahead: None,
        }
    }

    /// Apre il video (senza audio) e lo porta a `at`.
    fn open(&mut self, path: &Path, at: i64, width: u32) -> anyhow::Result<()> {
        let mut r = Reader::open_with(path, Some(width), true, AudioPick::None)?;
        let _ = r.seek(at);
        self.frame_us = 1_000_000 / r.fps.max(1) as i64;
        self.reader = Some(r);
        self.primed_at = Some(at);
        self.ahead = None;
        Ok(())
    }

    /// Avanti fino al frame che copre `want`; quelli prima non si convertono.
    fn read_to(&mut self, want: i64) -> Option<Shot> {
        let r = self.reader.as_mut()?;
        r.skip_to(want);
        let mut got = None;
        loop {
            match r.read() {
                Ok(Some(Sample::Video { pts_us, bgra })) => {
                    got = Some((pts_us, r.width, r.height, bgra));
                    if pts_us + self.frame_us / 2 >= want {
                        break;
                    }
                }
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        got
    }
}

pub(super) struct ASrc {
    reader: Option<Reader>,
    stream: usize,
    buf: VecDeque<f32>,
    /// Tempo nel file del primo campione di `buf`.
    buf_at: i64,
    eof: bool,
    /// Elemento a velocità diversa da 1.
    slow: Option<Slow>,
}

/// Tratto in corso di un elemento rallentato o accelerato.
struct Slow {
    stretch: Stretch,
    speed: f32,
    /// Tempo nel file del prossimo campione da dare.
    next: f64,
    /// Tempo nel file del prossimo campione da leggere.
    read_at: f64,
}

fn frames_of(us: i64) -> usize {
    us_to_frame(us) as usize
}

impl ASrc {
    pub(super) fn new(stream: usize) -> ASrc {
        ASrc {
            reader: None,
            stream,
            buf: VecDeque::new(),
            buf_at: 0,
            eof: false,
            slow: None,
        }
    }

    /// Audio dell'elemento `it` dal tempo `from` del file: `n` frame stereo
    /// alla sua velocità, col tono di prima.
    pub(super) fn fill_item(&mut self, it: &Item, from: i64, n: usize) -> Vec<f32> {
        let path = it.source.path();
        if it.normal() {
            self.slow = None;
            return self.fill(path, from, n);
        }
        let step = 1e6 / MIX_RATE as f64;
        // Testina spostata, o velocità nuova: si ricomincia da lì.
        let mut s = self
            .slow
            .take()
            .filter(|s| {
                let far = 20_000.0 * f64::from(s.speed.min(1.0));
                s.speed == it.speed && (s.next - from as f64).abs() < far
            })
            .unwrap_or_else(|| Slow {
                stretch: Stretch::new(it.speed),
                speed: it.speed,
                next: from as f64,
                read_at: from as f64,
            });
        let mut at = s.read_at;
        let out = s.stretch.take(n, |k| {
            let pcm = self.fill(path, at.round() as i64, k);
            at += k as f64 * step;
            pcm
        });
        s.read_at = at;
        s.next += n as f64 * step * f64::from(it.speed);
        self.slow = Some(s);
        out
    }

    /// Solo la traccia audio che serve: niente video, niente device D3D11.
    fn open(&mut self, path: &Path, at: i64) -> bool {
        match Reader::open_with(path, None, false, AudioPick::Only(self.stream)) {
            Ok(mut r) => {
                let _ = r.seek(at);
                self.reader = Some(r);
                self.buf.clear();
                self.buf_at = at;
                self.eof = false;
                true
            }
            Err(_) => false,
        }
    }

    /// `n` frame stereo dal tempo `from` del file (silenzio dove manca).
    pub(super) fn fill(&mut self, path: &Path, from: i64, n: usize) -> Vec<f32> {
        if self.reader.is_none() && !self.open(path, from) {
            return vec![0.0; n * 2];
        }
        let end_at = self.buf_at + (self.buf.len() / 2) as i64 * 1_000_000 / MIX_RATE as i64;
        // Salto indietro o troppo avanti: si riposiziona il lettore.
        if from < self.buf_at - 1_000 || from > end_at + 500_000 {
            if let Some(r) = self.reader.as_mut() {
                let _ = r.seek(from);
            }
            self.buf.clear();
            self.buf_at = from;
            self.eof = false;
        }
        let drop = (frames_of(from - self.buf_at) * 2).min(self.buf.len());
        self.buf.drain(..drop);
        self.buf_at = from;
        while self.buf.len() < n * 2 && !self.eof {
            let Some(r) = self.reader.as_mut() else { break };
            match r.read() {
                Ok(Some(Sample::Audio {
                    stream,
                    pts_us,
                    pcm,
                })) if stream == self.stream => {
                    // Campioni prima del punto chiesto (il seek parte dal
                    // keyframe prima): si scartano.
                    let end =
                        self.buf_at + (self.buf.len() / 2) as i64 * 1_000_000 / MIX_RATE as i64;
                    let skip = frames_before(pts_us, end) * 2;
                    if skip >= pcm.len() {
                        continue;
                    }
                    let pcm = &pcm[skip..];
                    if self.buf.is_empty() && pts_us > self.buf_at {
                        // Buco prima del primo campione: silenzio.
                        self.buf.extend(std::iter::repeat_n(
                            0.0,
                            frames_of(pts_us - self.buf_at) * 2,
                        ));
                    }
                    self.buf.extend(pcm.iter().copied());
                }
                Ok(Some(_)) => {}
                _ => self.eof = true,
            }
        }
        let take = (n * 2).min(self.buf.len());
        let mut out: Vec<f32> = self.buf.drain(..take).collect();
        out.resize(n * 2, 0.0);
        self.buf_at = from + n as i64 * 1_000_000 / MIX_RATE as i64;
        out
    }
}

/// Uscita dell'anteprima: larghezza scelta, altezza con le proporzioni del
/// canvas (pari, per sicurezza con i driver).
fn out_size(p: &Project, width: u32) -> (u32, u32) {
    let h = (width as u64 * p.height.max(1) as u64 / p.width.max(1) as u64) as u32;
    (width.max(2), (h & !1).max(2))
}

/// Impronta di uno stile di titolo alla larghezza d'anteprima `width`.
pub(super) fn style_key(style: &TextStyle, width: u32) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    format!("{style:?}").hash(&mut h);
    width.hash(&mut h);
    h.finish()
}

/// Carica un frame nel compositor e ne ricorda la misura.
fn upload(
    comp: &mut Option<Compositor>,
    tex: &mut HashMap<u64, (u32, u32)>,
    id: u64,
    w: u32,
    h: u32,
    bgra: &[u8],
) {
    if let Some(c) = comp.as_mut()
        && c.upload(id, w, h, bgra).is_ok()
    {
        tex.insert(id, (w, h));
    }
}

pub(super) fn load_image(path: &Path, width: u32) -> Option<(u32, u32, Vec<u8>)> {
    let img = image::open(path).ok()?;
    let img = if img.width() > width {
        img.resize(width, u32::MAX, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let mut rgba = img.to_rgba8();
    // Il compositor vuole BGRA con alpha non premoltiplicata.
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    Some((rgba.width(), rgba.height(), rgba.into_raw()))
}

fn worker(
    mut project: Arc<Project>,
    mut width: u32,
    shared: Arc<Mutex<Shared>>,
    target: Arc<AtomicI64>,
    audio: Option<Arc<AudioOut>>,
    rx: Receiver<Cmd>,
) {
    let lock = || shared.lock().unwrap_or_else(|e| e.into_inner());
    let mut vsrc: HashMap<u64, VSrc> = HashMap::new();
    let mut asrc: HashMap<u64, ASrc> = HashMap::new();
    let mut playing = false;
    let mut audio_pos = 0i64;
    let mut dirty = true;
    let mut comp: Option<Compositor> = None;
    let mut comp_failed = false;
    // Misura delle texture caricate per elemento.
    let mut tex: HashMap<u64, (u32, u32)> = HashMap::new();
    let mut redraw = true;
    let mut drawn_at = i64::MIN;
    let mut late = false;
    let mut fast = FastStats::default();
    let mut luts = Luts::default();
    loop {
        // Comandi.
        loop {
            match rx.try_recv() {
                Ok(Cmd::Project(p, retime)) => {
                    if (p.width, p.height) != (project.width, project.height) {
                        comp = None;
                        tex.clear();
                        // Texture perse col compositor: le sorgenti ricaricano.
                        vsrc.clear();
                    }
                    project = p;
                    dirty |= retime;
                    redraw = true;
                }
                Ok(Cmd::Seek(us, g)) => {
                    if let Some(a) = &audio {
                        a.clear();
                    }
                    audio_pos = us;
                    for s in vsrc.values_mut() {
                        s.last = i64::MIN;
                    }
                    dirty = true;
                    redraw = true;
                    lock().ack = g;
                }
                Ok(Cmd::Play(on)) => {
                    playing = on;
                    std::mem::take(&mut fast).log();
                }
                Ok(Cmd::Width(w)) => {
                    width = w;
                    vsrc.clear();
                    // Si ricrea solo la destinazione; i frame si ricaricano
                    // alla nuova misura.
                    if let Some(c) = comp.as_mut() {
                        c.retain(|_| false);
                        let _ = c.set_out(out_size(&project, width));
                    }
                    tex.clear();
                    dirty = true;
                    redraw = true;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }
        let mut t = target.load(Ordering::Acquire);
        if playing {
            // I fotogrammi del progetto, come nell'export: su uno schermo
            // veloce quelli in più costerebbero senza vedersi.
            t -= t % project.frame_us().max(1);
        }
        let mut worked = false;

        // Sorgenti video da tenere aperte: vicine alla testina, tracce visibili.
        let near: Vec<&Item> = project
            .tracks
            .iter()
            .filter(|tr| tr.kind == TrackKind::Video && !tr.hidden)
            .flat_map(|tr| tr.items.iter())
            .filter(|i| i.near(t, OPEN_MARGIN_US))
            .collect();
        vsrc.retain(|id, _| near.iter().any(|i| i.id == *id));
        if comp.is_none() && !comp_failed {
            match Compositor::create(
                (project.width.max(1), project.height.max(1)),
                out_size(&project, width),
            ) {
                Ok(c) => comp = Some(c),
                Err(e) => {
                    comp_failed = true;
                    lock().error = Some(format!("compositor: {e:#}"));
                }
            }
        }
        // Livelli della scena: nelle transizioni anche A oltre la fine e B
        // prima dell'inizio, ciascuno al suo tempo nel file.
        let wanted: Vec<(u64, i64)> = scene_at(&project, t)
            .layers
            .iter()
            .map(|l| (l.item_id, l.src_us))
            .collect();
        let visible: Vec<u64> = wanted.iter().map(|w| w.0).collect();
        let before = tex.len();
        // La texture si toglie appena l'elemento esce dalla scena, ma la
        // sorgente resta aperta finché è vicino: rientrando va ricaricata.
        for (id, src) in vsrc.iter_mut() {
            if tex.contains_key(id) && !visible.contains(id) {
                src.last = i64::MIN;
                src.ahead = None;
                src.image_done = false;
                src.text_key = None;
            }
        }
        tex.retain(|id, _| visible.contains(id));
        if tex.len() != before {
            if let Some(c) = comp.as_mut() {
                c.retain(|id| visible.contains(&id));
            }
            redraw = true;
        }
        for &(id, want) in &wanted {
            let Some(it) = project.item(id) else {
                continue;
            };
            let src = vsrc
                .entry(it.id)
                .or_insert_with(|| VSrc::new(project.frame_us()));
            match &it.source {
                Source::Image { path, .. } => {
                    if !src.image_done || dirty {
                        src.image_done = true;
                        if let Some((w, h, bgra)) = load_image(path, width) {
                            upload(&mut comp, &mut tex, it.id, w, h, &bgra);
                            redraw = true;
                            worked = true;
                        }
                    }
                }
                Source::Text { style, .. } => {
                    let key = style_key(style, width);
                    if src.text_key != Some(key) {
                        src.text_key = Some(key);
                        let k = width as f32 / project.width.max(1) as f32;
                        match text::render(style, k) {
                            Ok((w, h, bgra)) => {
                                upload(&mut comp, &mut tex, it.id, w, h, &bgra);
                                redraw = true;
                                worked = true;
                            }
                            Err(e) => lock().error = Some(format!("titolo: {e:#}")),
                        }
                    }
                }
                Source::Video { path, .. } => {
                    if src.reader.is_none()
                        && let Err(e) = src.open(path, want, width)
                    {
                        lock().error = Some(format!("{}: {e}", path.display()));
                        continue;
                    }
                    let half = src.frame_us / 2;
                    if want <= src.last + half && src.last != i64::MIN && !dirty {
                        continue;
                    }
                    // Aperto in anticipo poco prima: è già al punto giusto.
                    let primed = src
                        .primed_at
                        .take()
                        .is_some_and(|p| (p..=p + 1_000_000).contains(&want));
                    let r = src.reader.as_mut().expect("lettore");
                    let jump = if src.last == i64::MIN {
                        !primed
                    } else {
                        // Un secondo di timeline: a 4x sono quattro del file.
                        let far = (1e6 * f64::from(it.speed.max(1.0))) as i64;
                        want < src.last - half || want > src.last + far
                    };
                    // Chi resta indietro recupera un po' alla volta: meglio
                    // un'immagine in ritardo che una ferma.
                    let step = (project.frame_us() * 3) as f64 * f64::from(it.speed);
                    let want = if playing && it.speed > 1.0 && !jump {
                        want.min(src.last + step as i64)
                    } else {
                        want
                    };
                    let ahead = src.ahead.take();
                    let started = Instant::now();
                    let ready = !jump && !dirty;
                    let got = match ahead {
                        Some(a) if ready && a.0 - src.frame_us <= want && want <= a.0 + half => {
                            Some(a)
                        }
                        // Il lettore è già oltre: per tornare serve il salto.
                        Some(a) if jump || want < a.0 => {
                            let _ = r.seek(want);
                            src.read_to(want)
                        }
                        _ => {
                            if jump {
                                let _ = r.seek(want);
                            }
                            src.read_to(want)
                        }
                    };
                    if playing && it.speed > 1.0 {
                        fast.add(started.elapsed(), late);
                    }
                    if let Some((pts, w, h, bgra)) = got {
                        src.last = pts;
                        upload(&mut comp, &mut tex, it.id, w, h, &bgra);
                        redraw = true;
                        worked = true;
                    } else {
                        src.last = want;
                    }
                }
                Source::Audio { .. } => {}
            }
        }
        dirty = false;

        // Composizione: a ogni frame nuovo, modifica o passo della testina
        // (le dissolvenze dipendono dal tempo).
        if t.abs_diff(drawn_at) >= project.frame_us().unsigned_abs() / 2 {
            redraw = true;
        }
        if redraw && let Some(c) = comp.as_mut() {
            redraw = false;
            // Fotogrammi saltati: non c'è tempo per prepararne altri.
            late = drawn_at != i64::MIN && t - drawn_at > project.frame_us() * 3 / 2;
            drawn_at = t;
            let layers: Vec<DrawLayer> = scene_at(&project, t)
                .layers
                .iter()
                .filter_map(|l| {
                    let &(tw, _) = tex.get(&l.item_id)?;
                    let it = project.item(l.item_id)?;
                    // File cancellato dal disco: l'ultimo frame non si mostra.
                    if it.source.file().is_some_and(|f| !f.exists()) {
                        return None;
                    }
                    let (nw, _) = it.source.size();
                    Some(DrawLayer {
                        slot: l.item_id,
                        x: l.x,
                        y: l.y,
                        scale: l.scale * nw as f32 / tw.max(1) as f32,
                        rotation_deg: l.rotation,
                        opacity: l.opacity,
                        grade: luts.draw_grade(&l.grade, c),
                        wipe: l.wipe(),
                    })
                })
                .collect();
            let mut out = Vec::new();
            match c.draw(&layers).and_then(|()| c.read_bgra(&mut out)) {
                Ok(()) => {
                    let (w, h) = c.out_size();
                    let mut s = lock();
                    s.version += 1;
                    s.frame = Some(Frame {
                        version: s.version,
                        w,
                        h,
                        bgra: Arc::new(out),
                    });
                }
                Err(e) => lock().error = Some(format!("compositor: {e:#}")),
            }
            worked = true;
        }

        // Apertura in anticipo (una per giro): ai tagli il lettore è già pronto.
        if !worked {
            let next = near.iter().find(|i| {
                i.start_us > t
                    && matches!(i.source, Source::Video { .. })
                    && !vsrc.contains_key(&i.id)
            });
            if let Some(it) = next {
                let src = vsrc
                    .entry(it.id)
                    .or_insert_with(|| VSrc::new(project.frame_us()));
                // Un file che non si apre lo segnala già l'elemento visibile.
                let _ = src.open(it.source.path(), it.in_us, width);
                worked = true;
            }
        }

        // Accelerato: mentre si aspetta si prepara il frame dopo, che ha
        // dietro parecchi frame da decodificare.
        if playing && !worked && !late {
            let next = scene_at(&project, t + project.frame_us());
            for l in &next.layers {
                let fast = project.item(l.item_id).is_some_and(|i| i.speed > 1.0);
                if let Some(src) = vsrc.get_mut(&l.item_id).filter(|s| {
                    fast && s.ahead.is_none()
                        && s.last != i64::MIN
                        && l.src_us > s.last + s.frame_us / 2
                }) {
                    src.ahead = src.read_to(l.src_us);
                    worked |= src.ahead.is_some();
                }
            }
        }

        // Audio: blocchi di 20 ms finché la coda è corta.
        if let (true, Some(a)) = (playing, &audio) {
            let items = audio_items(&project);
            asrc.retain(|id, _| {
                items
                    .iter()
                    .any(|(i, _, _)| i.id == *id && i.near(audio_pos, OPEN_MARGIN_US))
            });
            // Apertura in anticipo delle sorgenti audio in arrivo.
            if let Some((it, _, stream)) = items.iter().find(|(i, _, _)| {
                i.start_us > audio_pos
                    && i.near(audio_pos, OPEN_MARGIN_US)
                    && !asrc.contains_key(&i.id)
            }) {
                let mut src = ASrc::new(*stream);
                src.open(it.source.path(), it.in_us);
                asrc.insert(it.id, src);
            }
            let n = frames_of(CHUNK_US);
            while a.queued_us() < AUDIO_AHEAD_US {
                let mix = mix_at(&project, audio_pos, n, |it, at, len| {
                    let stream = match &it.source {
                        Source::Audio { stream, .. } => *stream,
                        _ => 0,
                    };
                    asrc.entry(it.id)
                        .or_insert_with(|| ASrc::new(stream))
                        .fill_item(it, at, len)
                });
                a.push(&mix);
                audio_pos += CHUNK_US;
                worked = true;
            }
        }
        if !worked {
            std::thread::sleep(Duration::from_millis(4));
        }
    }
}
