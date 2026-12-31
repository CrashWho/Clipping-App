//! Motore di registrazione: cattura video e audio, codifica continua nel ring
//! di pacchetti e salvataggio delle clip senza ricodifica.
//!
//! La logica è indipendente dalla piattaforma: cattura, encoder e mux arrivano
//! come oggetti dei trait qui sotto (`Engine::with_parts`), così i test girano
//! anche su Linux con parti finte. Gli adattatori reali (WGC/DXGI, encoder
//! FFmpeg, WASAPI, `write_mp4`) sono in `win` e costruiscono `Engine::start`.
//!
//! Tutti i tempi sono in µs sull'orologio QPC (quello di
//! `clipping_capture::now_us`), sia per il video sia per l'audio.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clipping_core::config::{AudioMode, Codec, Config, video_exists};
use clipping_core::media_math::{codec_fallback, mix_into};
use clipping_core::naming::clip_path;
use clipping_core::ring::{AUDIO_PREROLL_US, Packet, PacketRing};

mod audio_watch;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod win;
#[cfg(target_os = "linux")]
pub use linux::portal_token_file;

/// Stream del video nei pacchetti; le tracce audio sono gli stream `1..`.
pub const VIDEO_STREAM: usize = 0;
/// Formato audio di cattura e codifica: 48 kHz stereo f32 interleaved.
pub const SAMPLE_RATE: i64 = 48_000;
pub const CHANNELS: usize = 2;
/// Campioni per canale di ogni blocco del mixer (un frame AAC).
pub const MIX_FRAMES: usize = 1024;
/// Ritardo oltre il quale una sorgente audio è considerata muta e il mixer
/// procede riempiendola di zeri (200 ms).
const MAX_LAG_FRAMES: usize = SAMPLE_RATE as usize / 5;
/// Scarto tollerato tra l'istante dichiarato dei campioni audio e quello
/// atteso: oltre, si inseriscono zeri (buco) o si scartano campioni (sovrapposizione).
const AUDIO_TOLERANCE_US: i64 = 5_000;
/// Buco oltre il quale l'audio non viene riempito di silenzio ma la linea
/// temporale riparte dal nuovo istante (es. ripresa dalla sospensione): così
/// non si codificano di colpo ore di silenzio.
const RESYNC_GAP_US: i64 = 5_000_000;
/// Periodo del thread audio.
const AUDIO_TICK: Duration = Duration::from_millis(10);
/// Attesa massima del thread video prima di ricontrollare lo stop.
const MAX_VIDEO_WAIT_US: i64 = 50_000;
/// Distanza minima tra un frame reale in ritardo e la ripetizione prima di
/// lui: 1 ms, così nel file (timebase 90 kHz) non finiscono sullo stesso tick.
const MIN_FRAME_GAP_US: i64 = 1_000;
/// Codifiche video fallite di fila (circa due secondi) dopo cui l'encoder è
/// considerato perso.
const VIDEO_FAIL_LIMIT: u32 = 60;

/// Video nuovo minimo perché valga la pena una clip dopo l'altra (due F8
/// attaccati ne darebbero una di pochi frame).
const MIN_CLIP_US: i64 = 1_000_000;

/// Tracce audio di una clip, nell'ordine degli stream (`1..`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioTrack {
    Mix,
    System,
    Mic,
}

/// Tracce del file secondo le sorgenti accese (uscita del PC, microfono).
/// `Separate` → [mix, sistema, mic] solo con entrambe; con una sola sorgente
/// basta il mix; con nessuna, niente audio.
pub fn audio_tracks(cfg: &Config) -> Vec<AudioTrack> {
    let (out, mic) = (cfg.output_choice().is_on(), cfg.mic_choice().is_on());
    match (cfg.audio_mode, out, mic) {
        (_, false, false) => vec![],
        (AudioMode::Separate, true, true) => {
            vec![AudioTrack::Mix, AudioTrack::System, AudioTrack::Mic]
        }
        _ => vec![AudioTrack::Mix],
    }
}

/// `%USERPROFILE%\Videos\Clipping`. Su Linux la cartella Video
/// dell'utente (`XDG_VIDEOS_DIR`, es. `~/Video` in italiano) + `Clipping`.
pub fn default_save_root() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_default();
    let old = home.join("Videos").join("Clipping");
    // Le versioni precedenti salvavano sempre in `~/Videos/Clipping`: se
    // c'è solo quella si tiene, così le clip vecchie restano in libreria.
    #[cfg(target_os = "linux")]
    if let Some(v) = xdg_videos_dir(&home) {
        let new = v.join("Clipping");
        if new != old && !new.exists() && old.is_dir() {
            return old;
        }
        return new;
    }
    old
}

/// `XDG_VIDEOS_DIR` da `user-dirs.dirs` (`"$HOME/Video"`).
#[cfg(target_os = "linux")]
fn xdg_videos_dir(home: &std::path::Path) -> Option<PathBuf> {
    let conf = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let text = std::fs::read_to_string(conf.join("user-dirs.dirs")).ok()?;
    parse_videos_dir(&text, home)
}

/// Valore di `XDG_VIDEOS_DIR`; `None` se manca o è la home (cartella
/// disattivata).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_videos_dir(text: &str, home: &std::path::Path) -> Option<PathBuf> {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("XDG_VIDEOS_DIR="))?;
    let v = line["XDG_VIDEOS_DIR=".len()..].trim().trim_matches('"');
    let path = if let Some(rest) = v.strip_prefix("$HOME") {
        home.join(rest.trim_start_matches('/'))
    } else if v.starts_with('/') {
        PathBuf::from(v)
    } else {
        return None;
    };
    (path != home).then_some(path)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineStatus {
    /// Backend di cattura (es. `Wgc`).
    pub backend: String,
    /// Encoder video (es. `hevc_amf`).
    pub encoder: String,
    /// Codec chiesto (AV1 o HEVC) quando l'encoder aperto ne fa un altro:
    /// ripiego vero, non scelta.
    pub codec_fallback: Option<Codec>,
    /// Byte attualmente nel ring.
    pub ram_bytes: u64,
    pub buffer_secs: u32,
    /// Ultimo errore del motore (codifica, microfono non aperto), se c'è stato.
    pub last_error: Option<String>,
    /// Salute della cattura video (backend, frame consegnati, errori).
    pub capture: String,
    /// Errore di ciascuna sorgente audio che ora non dà audio.
    pub audio_errors: Vec<String>,
    /// La scheda video si è persa o l'encoder fallisce di continuo: il
    /// buffer non registra più e il motore va riavviato.
    pub video_lost: Option<String>,
    /// Il gioco in primo piano non manda più immagini, nemmeno riaprendo la
    /// cattura: le clip sarebbero un fotogramma fermo.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub video_stalled: bool,
    /// Statistiche del thread video (frame nuovi/ripetuti, tempi di codifica).
    pub video: String,
    /// Dispositivo audio mancante o sostituito dal predefinito, buffer su
    /// disco non disponibile: da mostrare nelle impostazioni.
    pub audio_note: Option<String>,
}

impl std::fmt::Display for EngineStatus {
    /// Una riga per il log.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} / {}, buffer {} s, RAM {:.1} MB; cattura: {}; video: {}; errore motore: {}; audio: {}",
            self.backend,
            self.encoder,
            self.buffer_secs,
            self.ram_bytes as f64 / 1_048_576.0,
            self.capture,
            self.video,
            self.last_error.as_deref().unwrap_or("nessuno"),
            if self.audio_errors.is_empty() {
                "ok".to_string()
            } else {
                self.audio_errors.join("; ")
            }
        )
    }
}

/// Clip scritta da [`Engine::save_clip`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedClip {
    pub path: PathBuf,
    /// Durata reale del video salvato (µs), anche se il buffer non era pieno.
    pub duration_us: i64,
}

/// Orologio in µs (QPC in produzione).
pub(crate) type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Frame video opaco con il suo istante di cattura.
pub(crate) trait TimedFrame: Clone + Send + 'static {
    fn time_us(&self) -> i64;
    /// Lo stesso frame con un altro istante (ripetizione a fps costante).
    fn at(&self, time_us: i64) -> Self;
}

/// Cattura video attiva; si ferma quando viene rilasciata.
pub(crate) trait VideoSource: Send {
    fn backend(&self) -> String;
    /// Stato della cattura in una riga (frame consegnati, errori).
    fn health(&self) -> String;
    /// Cattura la finestra `hwnd` (`None` = niente).
    fn set_window(&self, _hwnd: Option<isize>) {}
    /// Finestra catturata ora (`None` = nessuna).
    fn window(&self) -> Option<isize> {
        None
    }
    /// Motivo per cui la cattura non può più funzionare (scheda video
    /// scollegata o driver riavviato): serve un motore nuovo.
    fn lost(&self) -> Option<String> {
        None
    }
    /// Vedi `EngineStatus::video_stalled`.
    fn stalled(&self) -> bool {
        false
    }
    /// Riapre la sessione di cattura della finestra, senza svuotare il buffer.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn restart_window(&self) {}
    /// Sospende i frame senza cambiare gioco (gioco non a fuoco ma aperto):
    /// il buffer resta e l'encoder ripete l'ultimo frame del gioco.
    #[cfg_attr(windows, allow(dead_code))]
    fn hold(&self, _on: bool) {}
}

pub(crate) trait VideoEncode<F>: Send {
    fn name(&self) -> String;
    /// Deve aver finito di leggere `frame` al ritorno.
    fn encode(&mut self, frame: &F) -> Result<Vec<Packet>>;
}

/// Cattura audio attiva; si ferma quando viene rilasciata.
pub(crate) trait AudioSource: Send + Sync {
    /// Perché ora non dà audio (es. device scollegato), per il log.
    fn last_error(&self) -> Option<String>;
    /// Cosa dire all'utente su questa sorgente, se c'è qualcosa.
    fn note(&self) -> Option<String>;
}

pub(crate) trait AudioEncode: Send {
    fn encode(&mut self, interleaved: &[f32], time_us: i64) -> Result<Vec<Packet>>;
}

pub(crate) trait Muxer: Send + Sync {
    /// `start_us` = inizio della clip (lo zero del file), a o dopo il primo keyframe.
    fn write(&self, path: &Path, packets: &[Packet], start_us: i64) -> Result<()>;
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Ultimo frame consegnato e non ancora codificato: uno solo, il più recente
/// vince (la cattura non deve mai accodare texture del suo pool).
struct FrameSlot<F> {
    frame: Mutex<Option<F>>,
    ready: Condvar,
}

/// Ingresso dei frame catturati verso il thread di codifica.
pub(crate) struct FrameSink<F> {
    slot: Arc<FrameSlot<F>>,
}

impl<F> FrameSink<F> {
    pub fn push(&self, frame: F) {
        *lock(&self.slot.frame) = Some(frame);
        self.slot.ready.notify_one();
    }
}

fn frames_to_us(frames: i64) -> i64 {
    frames * 1_000_000 / SAMPLE_RATE
}

fn us_to_frames(us: i64) -> i64 {
    us * SAMPLE_RATE / 1_000_000
}

/// Tratto di una coda audio: campioni veri (dal frame `offset` in poi) o
/// silenzio rappresentato solo dalla durata, così un buco lungo non alloca.
enum Segment {
    Audio { samples: Vec<f32>, offset: usize },
    Silence(usize),
}

impl Segment {
    fn frames(&self) -> usize {
        match self {
            Segment::Audio { samples, offset } => samples.len() / CHANNELS - offset,
            Segment::Silence(n) => *n,
        }
    }
}

/// Coda di una sorgente audio con la sua linea temporale: la posizione di
/// ogni campione è `anchor_us + indice / SAMPLE_RATE`, mantenuta allineata
/// agli istanti QPC dichiarati (silenzio nei buchi, scarto delle sovrapposizioni).
#[derive(Default)]
struct AudioQueue {
    segments: VecDeque<Segment>,
    /// Campioni per canale in coda.
    frames: usize,
    /// Istante del primo campione ricevuto; `None` finché la sorgente tace.
    anchor_us: Option<i64>,
    /// Campioni per canale tra l'ancora e il primo in coda.
    consumed: i64,
}

impl AudioQueue {
    fn frames(&self) -> usize {
        self.frames
    }

    /// Istante del primo campione in coda (o del prossimo atteso, se vuota).
    fn head_us(&self) -> Option<i64> {
        self.anchor_us.map(|a| a + frames_to_us(self.consumed))
    }

    fn push_back(&mut self, segment: Segment) {
        let n = segment.frames();
        if n > 0 {
            self.frames += n;
            self.segments.push_back(segment);
        }
    }

    fn push(&mut self, interleaved: &[f32], time_us: i64) {
        let audio = |offset| Segment::Audio {
            samples: interleaved.to_vec(),
            offset,
        };
        let Some(anchor) = self.anchor_us else {
            self.anchor_us = Some(time_us);
            self.push_back(audio(0));
            return;
        };
        let end = anchor + frames_to_us(self.consumed + self.frames as i64);
        let gap = time_us - end;
        if gap > RESYNC_GAP_US {
            // Risincronizzazione: si riparte da qui (il mixer segue, vedi
            // `AudioLoop::take_blocks`); i pochi campioni non ancora miscelati si perdono.
            *self = AudioQueue::default();
            self.anchor_us = Some(time_us);
            self.push_back(audio(0));
        } else if gap > AUDIO_TOLERANCE_US {
            self.push_back(Segment::Silence(us_to_frames(gap) as usize));
            self.push_back(audio(0));
        } else if gap < -AUDIO_TOLERANCE_US {
            let overlap = (us_to_frames(-gap) as usize).min(interleaved.len() / CHANNELS);
            self.push_back(audio(overlap));
        } else {
            self.push_back(audio(0));
        }
    }

    /// Toglie dalla testa fino a `n` campioni per canale, copiandoli in `out`
    /// se dato. Restituisce quanti ne ha tolti.
    fn take_front(&mut self, n: usize, mut out: Option<&mut Vec<f32>>) -> usize {
        let mut left = n;
        while left > 0 {
            let Some(segment) = self.segments.front_mut() else {
                break;
            };
            let k = left.min(segment.frames());
            match segment {
                Segment::Audio { samples, offset } => {
                    if let Some(out) = out.as_deref_mut() {
                        out.extend_from_slice(
                            &samples[*offset * CHANNELS..(*offset + k) * CHANNELS],
                        );
                    }
                    *offset += k;
                }
                Segment::Silence(s) => {
                    if let Some(out) = out.as_deref_mut() {
                        out.resize(out.len() + k * CHANNELS, 0.0);
                    }
                    *s -= k;
                }
            }
            if segment.frames() == 0 {
                self.segments.pop_front();
            }
            self.frames -= k;
            left -= k;
        }
        n - left
    }

    /// Porta il primo campione in coda all'istante `t`: silenzio davanti se la
    /// sorgente è partita dopo, scarto se è indietro.
    fn align_head(&mut self, t: i64) {
        let Some(head) = self.head_us() else { return };
        let delta = head - t;
        if delta > AUDIO_TOLERANCE_US {
            let n = us_to_frames(delta);
            self.segments.push_front(Segment::Silence(n as usize));
            self.frames += n as usize;
            self.consumed -= n;
        } else if delta < -AUDIO_TOLERANCE_US {
            let n = us_to_frames(-delta);
            self.take_front(n as usize, None);
            // Anche oltre la coda: la linea temporale si porta comunque a `t`.
            self.consumed += n;
        }
    }

    /// Estrae `MIX_FRAMES` campioni, con zeri per quelli mancanti; la linea
    /// temporale avanza comunque di un blocco intero.
    fn pop_block(&mut self) -> Vec<f32> {
        let mut block = Vec::with_capacity(MIX_FRAMES * CHANNELS);
        self.take_front(MIX_FRAMES, Some(&mut block));
        block.resize(MIX_FRAMES * CHANNELS, 0.0);
        if self.anchor_us.is_some() {
            self.consumed += MIX_FRAMES as i64;
        }
        block
    }
}

/// Ingresso dei campioni (48 kHz stereo f32 interleaved) di una sorgente audio.
#[derive(Clone)]
pub(crate) struct AudioSink {
    queue: Arc<Mutex<AudioQueue>>,
}

impl AudioSink {
    /// `time_us` è l'istante QPC del primo campione: un buco rispetto ai
    /// campioni precedenti diventa silenzio, una sovrapposizione viene scartata.
    pub fn push(&self, interleaved: &[f32], time_us: i64) {
        lock(&self.queue).push(interleaved, time_us);
    }
}

/// Ingressi che le sorgenti create da `with_parts` devono alimentare.
pub(crate) struct Sinks<F> {
    pub video: FrameSink<F>,
    /// Assente se l'audio del PC è disattivato.
    pub system: Option<AudioSink>,
    /// Assente se il microfono è disattivato.
    pub mic: Option<AudioSink>,
}

/// Parti concrete di una pipeline.
pub(crate) struct Parts<F> {
    pub video_source: Box<dyn VideoSource>,
    pub video_encoder: Box<dyn VideoEncode<F>>,
    pub audio_sources: Vec<Box<dyn AudioSource>>,
    /// Uno per traccia di `audio_tracks(cfg)`; l'i-esimo emette sullo stream `i + 1`.
    pub audio_encoders: Vec<Box<dyn AudioEncode>>,
    pub muxer: Arc<dyn Muxer>,
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    /// Nessun gioco: niente frame né pacchetti nel ring (vedi `follow_window`).
    idle: AtomicBool,
    last_error: Mutex<Option<String>>,
    /// Codifiche video fallite di fila (0 dopo una riuscita).
    video_failures: AtomicU32,
    video: VideoStats,
}

/// Contatori del thread video, per capire nel log dove si perdono frame.
#[derive(Default)]
struct VideoStats {
    /// Frame nuovi dalla cattura.
    captured: AtomicU64,
    /// Ripetizioni dell'ultimo frame (schermo fermo o cattura lenta).
    repeated: AtomicU64,
    /// Somma e massimo del tempo di `encode` (µs).
    encode_total_us: AtomicU64,
    encode_max_us: AtomicU64,
}

impl VideoStats {
    fn record(&self, repeat: bool, encode_us: u64) {
        if repeat {
            self.repeated.fetch_add(1, Ordering::Relaxed);
        } else {
            self.captured.fetch_add(1, Ordering::Relaxed);
        }
        self.encode_total_us.fetch_add(encode_us, Ordering::Relaxed);
        self.encode_max_us.fetch_max(encode_us, Ordering::Relaxed);
    }

    fn summary(&self) -> String {
        let captured = self.captured.load(Ordering::Relaxed);
        let repeated = self.repeated.load(Ordering::Relaxed);
        let n = (captured + repeated).max(1);
        format!(
            "{captured} frame nuovi, {repeated} ripetuti, codifica media {:.1} ms, max {:.1} ms",
            self.encode_total_us.load(Ordering::Relaxed) as f64 / n as f64 / 1000.0,
            self.encode_max_us.load(Ordering::Relaxed) as f64 / 1000.0
        )
    }
}

impl Shared {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    fn idle(&self) -> bool {
        self.idle.load(Ordering::Acquire)
    }

    fn record_error(&self, e: anyhow::Error) {
        *lock(&self.last_error) = Some(format!("{e:#}"));
    }
}

/// Costruttore delle parti di una pipeline (vedi `Engine::with_parts`).
type Builder<F> = dyn Fn(&Config, Sinks<F>) -> Result<Parts<F>> + Send + Sync;

/// Blocchi del mixer: istante del primo campione e un blocco per sorgente.
type Blocks = (i64, Vec<(AudioTrack, Vec<f32>)>);

/// Cartella dei segmenti del buffer su disco:
/// `%LOCALAPPDATA%\Clipping\buffer` (la cache temporanea altrove).
pub fn spool_dir() -> std::path::PathBuf {
    #[cfg(target_os = "linux")]
    if let Some(cache) = std::env::var_os("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".cache")))
    {
        return cache.join("clipping").join("buffer");
    }
    std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Clipping")
        .join("buffer")
}

type PipelineStarter = Box<dyn Fn(&Config) -> Result<Pipeline> + Send + Sync>;

/// Pipeline in esecuzione: sorgenti, thread di codifica e ring.
struct Pipeline {
    ring: Arc<Mutex<PacketRing>>,
    shared: Arc<Shared>,
    video_source: Mutex<Option<Box<dyn VideoSource>>>,
    audio_sources: Vec<Box<dyn AudioSource>>,
    encoder: String,
    /// Problema trovato all'avvio (vedi `EngineStatus::audio_note`).
    note: Option<String>,
    muxer: Arc<dyn Muxer>,
    /// Fine (pts video) dell'ultima clip salvata, se `reset_after_save`.
    cutoff_us: Mutex<Option<i64>>,
    /// Sveglia il thread video (per lo stop).
    wake: Box<dyn Fn() + Send + Sync>,
    threads: Vec<JoinHandle<()>>,
}

impl Pipeline {
    fn start<F: TimedFrame>(cfg: &Config, clock: Clock, build: &Builder<F>) -> Result<Pipeline> {
        let tracks = audio_tracks(cfg);
        let slot = Arc::new(FrameSlot {
            frame: Mutex::new(None),
            ready: Condvar::new(),
        });
        let sink = || AudioSink {
            queue: Arc::default(),
        };
        let system = cfg.output_choice().is_on().then(sink);
        let mic = cfg.mic_choice().is_on().then(sink);
        let mut queues = Vec::new();
        if let Some(s) = &system {
            queues.push((AudioTrack::System, s.queue.clone()));
        }
        if let Some(m) = &mic {
            queues.push((AudioTrack::Mic, m.queue.clone()));
        }
        let parts = build(
            cfg,
            Sinks {
                video: FrameSink { slot: slot.clone() },
                system,
                mic,
            },
        )?;
        if parts.audio_encoders.len() != tracks.len() {
            bail!(
                "encoder audio: {} invece di {} tracce",
                parts.audio_encoders.len(),
                tracks.len()
            );
        }

        let mut ring = PacketRing::new(VIDEO_STREAM, i64::from(cfg.buffer_secs) * 1_000_000);
        // Se la cartella non si crea il buffer resta in RAM (e lo si dice).
        let mut note = None;
        if cfg.buffer_on_disk {
            match clipping_core::spool::Spool::new(&spool_dir()) {
                Ok(s) => ring.set_spool(s),
                Err(e) => note = Some(format!("Buffer su disco non disponibile, uso la RAM: {e}")),
            }
        }
        let ring = Arc::new(Mutex::new(ring));
        let shared = Arc::new(Shared::default());
        let wake_slot = slot.clone();
        let mut pipeline = Pipeline {
            ring: ring.clone(),
            shared: shared.clone(),
            video_source: Mutex::new(Some(parts.video_source)),
            audio_sources: parts.audio_sources,
            encoder: parts.video_encoder.name(),
            note,
            muxer: parts.muxer,
            cutoff_us: Mutex::new(None),
            wake: Box::new(move || wake_slot.ready.notify_all()),
            threads: Vec::new(),
        };
        // In caso d'errore `Drop` ferma quanto già avviato.
        let video = VideoLoop {
            slot,
            encoder: parts.video_encoder,
            ring: ring.clone(),
            shared: shared.clone(),
            clock,
            interval_us: 1_000_000 / i64::from(cfg.fps.max(1)),
        };
        pipeline.threads.push(
            thread::Builder::new()
                .name("clipping-video".into())
                // Gli encoder CPU (Kvazaar) usano molto stack.
                .stack_size(16 << 20)
                .spawn(move || video.run())
                .context("avvio thread video")?,
        );
        let audio = AudioLoop {
            queues,
            tracks,
            encoders: parts.audio_encoders,
            ring,
            shared,
            mix_anchor_us: None,
            mix_blocks: 0,
        };
        if !audio.tracks.is_empty() {
            pipeline.threads.push(
                thread::Builder::new()
                    .name("clipping-audio".into())
                    .spawn(move || audio.run())
                    .context("avvio thread audio")?,
            );
        }
        Ok(pipeline)
    }

    fn notes(&self) -> Option<String> {
        let notes: Vec<String> = self
            .audio_sources
            .iter()
            .filter_map(|s| s.note())
            .chain(self.note.clone())
            .collect();
        (!notes.is_empty()).then(|| notes.join("\n"))
    }

    fn video_lost(&self) -> Option<String> {
        if let Some(e) = lock(&self.video_source).as_ref().and_then(|s| s.lost()) {
            return Some(e);
        }
        let failing = self.shared.video_failures.load(Ordering::Relaxed) >= VIDEO_FAIL_LIMIT;
        failing.then(|| {
            lock(&self.shared.last_error)
                .clone()
                .unwrap_or_else(|| "codifica video".into())
        })
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // Prima le sorgenti (niente più callback), poi i thread di codifica.
        lock(&self.video_source).take();
        self.audio_sources.clear();
        self.shared.stop.store(true, Ordering::Release);
        (self.wake)();
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// Taglio esatto della clip: lo snapshot parte dal keyframe prima del limite
/// (fino a un GOP in più, es. 1:01 invece di 1:00), quindi l'inizio vero è
/// `fine - durata`, mai prima del primo frame né di `since` (fine della clip
/// precedente). Ritorna (inizio, durata) in µs
/// e toglie l'audio che sta prima dell'inizio (oltre al preroll AAC).
fn clip_window(packets: &mut Vec<Packet>, duration_us: i64, since: Option<i64>) -> (i64, i64) {
    let video = packets.iter().filter(|p| p.stream == VIDEO_STREAM);
    let first = video.clone().map(|p| p.pts).min();
    let end = video.map(|p| p.pts + p.duration).max();
    let (Some(first), Some(end)) = (first, end) else {
        return (0, 0);
    };
    let start = end
        .saturating_sub(duration_us)
        .max(first)
        .max(since.unwrap_or(i64::MIN));
    let audio_from = start - AUDIO_PREROLL_US;
    packets.retain(|p| p.stream == VIDEO_STREAM || p.pts >= audio_from);
    (start, end - start)
}

fn push_all(ring: &Mutex<PacketRing>, packets: Vec<Packet>) {
    if packets.is_empty() {
        return;
    }
    let mut ring = lock(ring);
    for p in packets {
        ring.push(p);
    }
}

/// Thread di codifica video a fps costante: codifica ogni frame nuovo e, se
/// entro `1/fps` (più mezzo intervallo di tolleranza) non ne arriva uno,
/// ricodifica l'ultimo con l'istante successivo della griglia.
struct VideoLoop<F> {
    slot: Arc<FrameSlot<F>>,
    encoder: Box<dyn VideoEncode<F>>,
    ring: Arc<Mutex<PacketRing>>,
    shared: Arc<Shared>,
    clock: Clock,
    interval_us: i64,
}

impl<F: TimedFrame> VideoLoop<F> {
    fn run(mut self) {
        let mut last: Option<F> = None;
        let mut next_tick = 0i64;
        while let Some(new) = self.wait(last.is_some(), next_tick) {
            if self.shared.idle() {
                // Nessun gioco: niente ripetizioni dell'ultimo frame.
                last = None;
                continue;
            }
            let repeat = new.is_none();
            let frame = match new {
                Some(f) => {
                    // Un frame catturato prima di una ripetizione già codificata
                    // ma arrivato dopo va subito dopo di essa (l'encoder
                    // scarta i tempi non crescenti).
                    let f = match &last {
                        Some(l) if f.time_us() <= l.time_us() => {
                            f.at(l.time_us() + MIN_FRAME_GAP_US)
                        }
                        _ => f,
                    };
                    next_tick = f.time_us() + self.interval_us;
                    f
                }
                None => {
                    // Schermo fermo: ripete l'ultimo frame. Dopo uno stallo si
                    // riallinea invece di recuperare a raffica.
                    let t = next_tick.max((self.clock)() - self.interval_us);
                    next_tick = t + self.interval_us;
                    last.as_ref().expect("ripetizione senza frame").at(t)
                }
            };
            let started = std::time::Instant::now();
            let result = self.encoder.encode(&frame);
            self.shared
                .video
                .record(repeat, started.elapsed().as_micros() as u64);
            match result {
                // Gioco chiuso durante la codifica: il ring è già stato svuotato.
                Ok(_) if self.shared.idle() => {}
                Ok(packets) => {
                    self.shared.video_failures.store(0, Ordering::Relaxed);
                    push_all(&self.ring, packets);
                }
                Err(e) => {
                    self.shared.video_failures.fetch_add(1, Ordering::Relaxed);
                    self.shared.record_error(e.context("codifica video"));
                }
            }
            last = Some(frame);
        }
    }

    /// `Some(Some(f))`: frame nuovo; `Some(None)`: va ripetuto l'ultimo;
    /// `None`: stop.
    fn wait(&self, has_last: bool, next_tick: i64) -> Option<Option<F>> {
        let mut slot = lock(&self.slot.frame);
        loop {
            if self.shared.stopped() {
                return None;
            }
            if let Some(f) = slot.take() {
                return Some(Some(f));
            }
            let wait_us = if has_last {
                let due = next_tick + self.interval_us / 2 - (self.clock)();
                if due <= 0 {
                    return Some(None);
                }
                due.min(MAX_VIDEO_WAIT_US)
            } else {
                MAX_VIDEO_WAIT_US
            };
            slot = self
                .slot
                .ready
                .wait_timeout(slot, Duration::from_micros(wait_us as u64))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

/// Thread audio: ogni `MIX_FRAMES` campioni miscela le sorgenti nella traccia
/// mix e, in modalità separata, codifica ogni sorgente nella propria traccia.
struct AudioLoop {
    queues: Vec<(AudioTrack, Arc<Mutex<AudioQueue>>)>,
    tracks: Vec<AudioTrack>,
    encoders: Vec<Box<dyn AudioEncode>>,
    ring: Arc<Mutex<PacketRing>>,
    shared: Arc<Shared>,
    /// Istante del primo blocco del mix; i successivi sono contigui.
    mix_anchor_us: Option<i64>,
    /// Blocchi del mix già prodotti.
    mix_blocks: i64,
}

impl AudioLoop {
    fn run(mut self) {
        while !self.shared.stopped() {
            thread::sleep(AUDIO_TICK);
            while let Some(blocks) = self.take_blocks() {
                self.encode(blocks);
            }
        }
    }

    /// Istante del prossimo blocco del mix.
    fn next_mix_us(&self) -> Option<i64> {
        self.mix_anchor_us
            .map(|a| a + frames_to_us(self.mix_blocks * MIX_FRAMES as i64))
    }

    /// Un blocco per sorgente, allineato all'istante del mix, quando tutte ne
    /// hanno uno pieno o quando una è in ritardo di oltre `MAX_LAG_FRAMES`
    /// (le mancanti diventano zeri).
    fn take_blocks(&mut self) -> Option<Blocks> {
        let mut queues: Vec<_> = self.queues.iter().map(|(t, q)| (*t, lock(q))).collect();
        if let Some(t) = self.next_mix_us() {
            // Una sorgente ripartita molto più avanti (sospensione): il mix si
            // riancora lì invece di riempire il buco di silenzio. Le altre
            // vengono portate allo stesso istante da `align_head`.
            let resync = queues
                .iter()
                .filter(|(_, q)| q.frames() > 0)
                .filter_map(|(_, q)| q.head_us())
                .filter(|h| h - t > RESYNC_GAP_US)
                .min();
            if let Some(h) = resync {
                self.mix_anchor_us = Some(h);
                self.mix_blocks = 0;
            }
        }
        if let Some(t) = self.next_mix_us() {
            queues.iter_mut().for_each(|(_, q)| q.align_head(t));
        }
        let avail: Vec<usize> = queues.iter().map(|(_, q)| q.frames()).collect();
        let max = avail.iter().copied().max().unwrap_or(0);
        let min = avail.iter().copied().min().unwrap_or(0);
        if max < MIX_FRAMES || (min < MIX_FRAMES && max < MIX_FRAMES + MAX_LAG_FRAMES) {
            return None;
        }
        let time = match self.next_mix_us() {
            Some(t) => t,
            None => {
                // Il mix parte dalla sorgente iniziata per prima.
                let t = queues
                    .iter()
                    .filter(|(_, q)| q.frames() > 0)
                    .filter_map(|(_, q)| q.head_us())
                    .min()?;
                queues.iter_mut().for_each(|(_, q)| q.align_head(t));
                self.mix_anchor_us = Some(t);
                t
            }
        };
        self.mix_blocks += 1;
        let blocks = queues
            .iter_mut()
            .map(|(track, q)| (*track, q.pop_block()))
            .collect();
        Some((time, blocks))
    }

    /// Codifica il mix e le tracce separate; una traccia senza sorgente
    /// (microfono non aperto) riceve silenzio. Ogni encoder riceve il blocco
    /// anche se un altro fallisce, così nessuna traccia perde il passo.
    fn encode(&mut self, (time, blocks): Blocks) {
        let mut mix = vec![0f32; MIX_FRAMES * CHANNELS];
        for (_, block) in &blocks {
            mix_into(&mut mix, block, 1.0);
        }
        let silence = vec![0f32; MIX_FRAMES * CHANNELS];
        let mut packets = Vec::new();
        for (i, track) in self.tracks.iter().enumerate() {
            let samples = match track {
                AudioTrack::Mix => &mix,
                t => blocks
                    .iter()
                    .find(|(x, _)| x == t)
                    .map_or(&silence, |(_, b)| b),
            };
            match self.encoders[i].encode(samples, time) {
                Ok(p) => packets.extend(p),
                Err(e) => self.shared.record_error(e.context("codifica audio")),
            }
        }
        push_all(&self.ring, packets);
    }
}

// Condiviso come `Arc<Engine>` fra il thread dei messaggi e i salvataggi.
const _: () = {
    fn send_sync<T: Send + Sync>() {}
    let _ = send_sync::<Engine>;
};

/// Motore di registrazione: tiene in RAM gli ultimi `buffer_secs` secondi
/// codificati e salva le clip su richiesta.
pub struct Engine {
    cfg: Config,
    starter: PipelineStarter,
    pipeline: Option<Pipeline>,
    /// Serializza i salvataggi (nomi univoci anche con due richieste insieme).
    saving: Mutex<()>,
}

impl Engine {
    /// Avvia il motore con parti fornite da `build`, chiamata a ogni avvio o
    /// riconfigurazione con gli ingressi che le sorgenti devono alimentare.
    pub(crate) fn with_parts<F: TimedFrame>(
        cfg: &Config,
        clock: Clock,
        build: impl Fn(&Config, Sinks<F>) -> Result<Parts<F>> + Send + Sync + 'static,
    ) -> Result<Engine> {
        let starter: PipelineStarter =
            Box::new(move |cfg: &Config| Pipeline::start(cfg, clock.clone(), &build));
        let cfg = cfg.clone().normalized();
        let pipeline = starter(&cfg)?;
        Ok(Engine {
            cfg,
            starter,
            pipeline: Some(pipeline),
            saving: Mutex::new(()),
        })
    }

    fn pipeline(&self) -> Result<&Pipeline> {
        self.pipeline
            .as_ref()
            .ok_or_else(|| anyhow!("motore fermo"))
    }

    /// Salva gli ultimi `buffer_secs` secondi in
    /// `<save_root>/<gioco>/<gioco>_<data>.<formato>` e ritorna a file scritto. La
    /// cattura e la codifica continuano durante il salvataggio; in caso
    /// d'errore il ring resta intatto.
    pub fn save_clip(&self, game: &str) -> Result<SavedClip> {
        let _saving = lock(&self.saving);
        let pipeline = self.pipeline()?;
        let root = self.cfg.save_root.clone().unwrap_or_else(default_save_root);
        let now = chrono::Local::now().naive_local();
        let path = clip_path(&root, game, now, self.cfg.container, video_exists);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("creazione di {}", dir.display()))?;
        }
        let since = *lock(&pipeline.cutoff_us);
        let want_us = i64::from(self.cfg.buffer_secs) * 1_000_000;
        let mut packets = lock(&pipeline.ring).snapshot_since(want_us, since);
        let fresh = |s: i64| {
            let end = packets
                .iter()
                .filter(|p| p.stream == VIDEO_STREAM)
                .map(|p| p.pts + p.duration)
                .max();
            end.is_some_and(|e| e - s >= MIN_CLIP_US)
        };
        if packets.is_empty() || since.is_some_and(|s| !fresh(s)) {
            if pipeline.shared.idle() {
                bail!("nessun gioco a schermo intero in registrazione");
            }
            if since.is_some() {
                bail!("niente di nuovo dopo l'ultima clip");
            }
            bail!("buffer vuoto: nessun frame video codificato");
        }
        let end_pts = packets
            .iter()
            .filter(|p| p.stream == VIDEO_STREAM)
            .map(|p| p.pts)
            .max();
        let (start_us, duration_us) = clip_window(&mut packets, want_us, since);
        let muxer = pipeline.muxer.clone();
        let out = path.clone();
        thread::Builder::new()
            .name("clipping-save".into())
            .spawn(move || muxer.write(&out, &packets, start_us))
            .context("avvio thread di salvataggio")?
            .join()
            .map_err(|_| anyhow!("thread di salvataggio terminato"))?
            .with_context(|| format!("scrittura di {}", path.display()))?;
        if self.cfg.reset_after_save
            && let Some(end) = end_pts
        {
            *lock(&pipeline.cutoff_us) = Some(end + 1);
        }
        Ok(SavedClip { path, duration_us })
    }

    /// Registra solo la finestra `hwnd` (il gioco); `None` = nessun gioco:
    /// niente cattura e buffer vuoto. Al cambio il buffer riparte da zero, così
    /// una clip contiene solo la sessione di gioco attuale.
    pub fn follow_window(&self, hwnd: Option<isize>) {
        let Some(p) = &self.pipeline else { return };
        let prev = lock(&p.video_source).as_ref().and_then(|s| s.window());
        let changed = p.shared.idle() != hwnd.is_none() || prev != hwnd;
        if let Some(src) = lock(&p.video_source).as_ref() {
            src.set_window(hwnd);
        }
        p.shared.idle.store(hwnd.is_none(), Ordering::Release);
        if changed {
            lock(&p.ring).clear();
            *lock(&p.cutoff_us) = None;
        }
    }

    /// Riapre la sessione di cattura del gioco (buffer intatto): dopo un
    /// cambio di primo piano toglie il cursore fermo che DWM a volte lascia.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub fn restart_capture(&self) {
        if let Some(p) = &self.pipeline
            && let Some(src) = lock(&p.video_source).as_ref()
        {
            src.restart_window();
        }
    }

    /// Gioco ancora aperto ma non a fuoco (`true`): niente frame nuovi, la
    /// clip resta sull'ultimo del gioco. Serve quando la cattura è lo
    /// schermo intero (Linux).
    #[cfg_attr(windows, allow(dead_code))]
    pub fn hold_frames(&self, on: bool) {
        if let Some(p) = &self.pipeline
            && let Some(src) = lock(&p.video_source).as_ref()
        {
            src.hold(on);
        }
    }

    /// Finestra del gioco catturata ora (`None` = nessuna).
    pub fn followed_window(&self) -> Option<isize> {
        self.pipeline
            .as_ref()
            .and_then(|p| lock(&p.video_source).as_ref().and_then(|s| s.window()))
    }

    /// Secondi nel buffer dopo l'ultima clip (0 senza gioco).
    pub fn buffer_fill(&self) -> f32 {
        let Some(p) = &self.pipeline else { return 0.0 };
        if p.shared.idle() {
            return 0.0;
        }
        let since = *lock(&p.cutoff_us);
        lock(&p.ring).filled_us(since) as f32 / 1_000_000.0
    }

    /// Config con cui il motore è partito.
    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn status(&self) -> EngineStatus {
        let p = self.pipeline.as_ref();
        // Disco pieno o non scrivibile: i pacchetti restano in RAM, si avvisa.
        if let Some(p) = p
            && let Some(e) = lock(&p.ring).take_spool_error()
        {
            *lock(&p.shared.last_error) = Some(format!(
                "Buffer su disco: scrittura non riuscita, uso la RAM ({e})"
            ));
        }
        EngineStatus {
            backend: p
                .and_then(|p| lock(&p.video_source).as_ref().map(|s| s.backend()))
                .unwrap_or_default(),
            encoder: p.map(|p| p.encoder.clone()).unwrap_or_default(),
            codec_fallback: p.and_then(|p| codec_fallback(self.cfg.codec, &p.encoder)),
            ram_bytes: p.map_or(0, |p| lock(&p.ring).ram_bytes() as u64),
            buffer_secs: self.cfg.buffer_secs,
            last_error: p.and_then(|p| lock(&p.shared.last_error).clone()),
            capture: p
                .and_then(|p| lock(&p.video_source).as_ref().map(|s| s.health()))
                .unwrap_or_default(),
            audio_errors: p
                .map(|p| {
                    p.audio_sources
                        .iter()
                        .filter_map(|s| s.last_error())
                        .collect()
                })
                .unwrap_or_default(),
            video: p.map(|p| p.shared.video.summary()).unwrap_or_default(),
            audio_note: p.and_then(Pipeline::notes),
            video_lost: p.and_then(Pipeline::video_lost),
            video_stalled: p
                .is_some_and(|p| lock(&p.video_source).as_ref().is_some_and(|s| s.stalled())),
        }
    }

    /// Ferma la pipeline e la riavvia con `cfg` (il buffer riparte vuoto). Se
    /// l'avvio fallisce prova a ripartire con la configurazione precedente.
    #[allow(dead_code)] // la useranno le impostazioni (task successivi)
    pub fn reconfigure(&mut self, cfg: &Config) -> Result<()> {
        let cfg = cfg.clone().normalized();
        self.pipeline = None;
        match (self.starter)(&cfg) {
            Ok(p) => {
                self.pipeline = Some(p);
                self.cfg = cfg;
                Ok(())
            }
            Err(e) => {
                self.pipeline = (self.starter)(&self.cfg).ok();
                Err(e)
            }
        }
    }

    #[cfg(test)]
    fn snapshot(&self) -> Vec<Packet> {
        lock(&self.pipeline.as_ref().unwrap().ring)
            .snapshot(i64::from(self.cfg.buffer_secs) * 1_000_000)
    }
}

#[cfg(test)]
mod tests;
