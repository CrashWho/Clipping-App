//! Test del motore con cattura, encoder e mux finti (girano anche su Linux).

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use clipping_core::config::{AudioMode, Config, Container};

use super::*;

const FPS: u32 = 60;
const FRAME_US: i64 = 1_000_000 / FPS as i64;

/// File scritti dal mux finto: percorso, pacchetti ricevuti e inizio (µs).
type Written = Arc<Mutex<Vec<(PathBuf, Vec<Packet>, i64)>>>;
/// Campioni ricevuti da un encoder audio finto.
type Recorded = Arc<Mutex<Vec<f32>>>;
/// Istanti (µs) ricevuti da un encoder finto.
type Times = Arc<Mutex<Vec<i64>>>;

#[derive(Clone, Debug)]
struct FakeFrame {
    time_us: i64,
}

impl TimedFrame for FakeFrame {
    fn time_us(&self) -> i64 {
        self.time_us
    }
    fn at(&self, time_us: i64) -> Self {
        FakeFrame { time_us }
    }
}

struct FakeSource;
impl VideoSource for FakeSource {
    fn backend(&self) -> String {
        "Finto".into()
    }
    fn health(&self) -> String {
        "Finto: 0 frame".into()
    }
}

/// Sorgente audio finta con un eventuale errore WASAPI da riportare.
struct FakeAudioSource {
    error: Option<String>,
    note: Option<String>,
}
impl AudioSource for FakeAudioSource {
    fn last_error(&self) -> Option<String> {
        self.error.clone()
    }
    fn note(&self) -> Option<String> {
        self.note.clone()
    }
}

/// Un pacchetto per frame, keyframe ogni `FPS`; registra i tempi codificati.
struct FakeVideo {
    times: Arc<Mutex<Vec<i64>>>,
    /// Finché è vero ogni codifica fallisce.
    broken: Arc<AtomicBool>,
}
impl VideoEncode<FakeFrame> for FakeVideo {
    fn name(&self) -> String {
        "finto_hevc".into()
    }
    fn encode(&mut self, f: &FakeFrame) -> Result<Vec<Packet>> {
        if self.broken.load(Ordering::SeqCst) {
            bail!("DXGI_ERROR_DEVICE_REMOVED");
        }
        let mut times = self.times.lock().unwrap();
        let keyframe = times.len().is_multiple_of(FPS as usize);
        times.push(f.time_us);
        Ok(vec![Packet {
            stream: VIDEO_STREAM,
            pts: f.time_us,
            dts: f.time_us,
            duration: FRAME_US,
            keyframe,
            data: vec![0u8; 100].into(),
        }])
    }
}

/// Il motore passa blocchi di `MIX_FRAMES` campioni: un pacchetto per blocco
/// col suo istante; registra campioni e istanti ricevuti.
struct FakeAac {
    stream: usize,
    samples: Recorded,
    times: Times,
}
impl AudioEncode for FakeAac {
    fn encode(&mut self, interleaved: &[f32], time_us: i64) -> Result<Vec<Packet>> {
        assert_eq!(interleaved.len(), MIX_FRAMES * CHANNELS, "blocco del mixer");
        self.samples.lock().unwrap().extend_from_slice(interleaved);
        self.times.lock().unwrap().push(time_us);
        Ok(vec![Packet {
            stream: self.stream,
            pts: time_us,
            dts: time_us,
            duration: 21_333,
            keyframe: true,
            data: vec![1u8; 10].into(),
        }])
    }
}

/// Scrive davvero un file (così un percorso non scrivibile fallisce) e
/// registra i pacchetti ricevuti.
struct FakeMuxer {
    written: Written,
}
impl Muxer for FakeMuxer {
    fn write(&self, path: &Path, packets: &[Packet], start_us: i64) -> Result<()> {
        std::fs::write(path, format!("{} pacchetti", packets.len()))?;
        self.written
            .lock()
            .unwrap()
            .push((path.to_path_buf(), packets.to_vec(), start_us));
        Ok(())
    }
}

struct Harness {
    engine: Engine,
    sinks: Arc<Mutex<Option<Sinks<FakeFrame>>>>,
    clock: Arc<AtomicI64>,
    video_times: Arc<Mutex<Vec<i64>>>,
    /// Campioni ricevuti da ciascun encoder audio, nell'ordine delle tracce.
    audio: Arc<Mutex<Vec<Recorded>>>,
    /// Istanti dei blocchi ricevuti da ciascun encoder audio.
    audio_times: Arc<Mutex<Vec<Times>>>,
    written: Written,
}

/// Guasti simulati dalle parti finte.
#[derive(Default, Clone)]
struct Faults {
    /// Avviso per l'utente dalla sorgente audio.
    audio_note: Option<String>,
    /// L'encoder video fallisce finché è vero.
    video_broken: Arc<AtomicBool>,
    /// Errore WASAPI riportato dalla sorgente di sistema.
    audio_error: Option<String>,
}

fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !cond() {
        assert!(Instant::now() < deadline, "timeout: {what}");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn temp_root(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("clipping-engine-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    let _ = std::fs::remove_file(&d);
    d
}

fn config(root: &Path, mode: AudioMode, mic: bool) -> Config {
    Config {
        fps: FPS,
        buffer_secs: 30,
        audio_mode: mode,
        mic_device: Some(if mic { "mic-finto" } else { "off" }.to_string()),
        save_root: Some(root.to_path_buf()),
        ..Config::default()
    }
}

fn harness(cfg: &Config) -> Harness {
    harness_with(cfg, Faults::default())
}

fn harness_with(cfg: &Config, faults: Faults) -> Harness {
    let sinks = Arc::new(Mutex::new(None));
    let clock = Arc::new(AtomicI64::new(0));
    let video_times = Arc::new(Mutex::new(Vec::new()));
    let audio = Arc::new(Mutex::new(Vec::new()));
    let audio_times = Arc::new(Mutex::new(Vec::new()));
    let written = Arc::new(Mutex::new(Vec::new()));
    let (s, vt, a, at, w) = (
        sinks.clone(),
        video_times.clone(),
        audio.clone(),
        audio_times.clone(),
        written.clone(),
    );
    let c = clock.clone();
    let engine = Engine::with_parts(
        cfg,
        Arc::new(move || c.load(Ordering::SeqCst)),
        move |cfg: &Config, new_sinks: Sinks<FakeFrame>| {
            *s.lock().unwrap() = Some(new_sinks);
            let tracks = audio_tracks(cfg);
            let mut encoders: Vec<Box<dyn AudioEncode>> = Vec::new();
            let mut recorded = Vec::new();
            let mut recorded_times = Vec::new();
            for i in 0..tracks.len() {
                let samples = Arc::new(Mutex::new(Vec::new()));
                let times = Arc::new(Mutex::new(Vec::new()));
                recorded.push(samples.clone());
                recorded_times.push(times.clone());
                encoders.push(Box::new(FakeAac {
                    stream: i + 1,
                    samples,
                    times,
                }));
            }
            *a.lock().unwrap() = recorded;
            *at.lock().unwrap() = recorded_times;
            Ok(Parts {
                video_source: Box::new(FakeSource),
                video_encoder: Box::new(FakeVideo {
                    times: vt.clone(),
                    broken: faults.video_broken.clone(),
                }),
                audio_sources: vec![Box::new(FakeAudioSource {
                    error: faults.audio_error.clone(),
                    note: faults.audio_note.clone(),
                })],
                audio_encoders: encoders,
                muxer: Arc::new(FakeMuxer { written: w.clone() }),
            })
        },
    )
    .expect("avvio motore");
    Harness {
        engine,
        sinks,
        clock,
        video_times,
        audio,
        audio_times,
        written,
    }
}

impl Harness {
    fn push_frame(&self, time_us: i64) {
        let before = self.video_times.lock().unwrap().len();
        self.sinks
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .video
            .push(FakeFrame { time_us });
        wait_until("frame codificato", || {
            self.video_times.lock().unwrap().len() > before
        });
    }

    /// `secs` secondi di video a `FPS` e audio a blocchi di 10 ms
    /// (sistema = 0.25, mic = 0.5), poi attende che l'audio sia codificato.
    fn feed(&self, secs: i64) {
        self.push_frame(0);
        let chunk = vec![0.25f32; 480 * CHANNELS];
        let mic_chunk = vec![0.5f32; 480 * CHANNELS];
        let total_frames = secs * SAMPLE_RATE;
        {
            let sinks = self.sinks.lock().unwrap();
            let sinks = sinks.as_ref().unwrap();
            let mut t = 0;
            while t < secs * 1_000_000 {
                if let Some(system) = &sinks.system {
                    system.push(&chunk, t);
                }
                if let Some(mic) = &sinks.mic {
                    mic.push(&mic_chunk, t);
                }
                t += 10_000;
            }
        }
        for i in 1..secs * FPS as i64 {
            self.push_frame(i * FRAME_US);
        }
        let expected = (total_frames as usize / MIX_FRAMES) * MIX_FRAMES * CHANNELS;
        wait_until("audio codificato", || {
            self.audio
                .lock()
                .unwrap()
                .iter()
                .all(|s| s.lock().unwrap().len() >= expected)
        });
    }

    /// Spinge blocchi di 10 ms (480 campioni) di valore costante con gli
    /// istanti dati, per la sorgente di sistema (`mic = false`) o il mic.
    fn push_audio(&self, mic: bool, value: f32, times_us: impl IntoIterator<Item = i64>) {
        let sinks = self.sinks.lock().unwrap();
        let sinks = sinks.as_ref().unwrap();
        let sink = if mic {
            sinks.mic.as_ref().unwrap()
        } else {
            sinks.system.as_ref().unwrap()
        };
        let chunk = vec![value; 480 * CHANNELS];
        for t in times_us {
            sink.push(&chunk, t);
        }
    }

    /// Attende che la traccia `track` abbia ricevuto `frames` campioni per
    /// canale, poi lascia al mixer il tempo di eventuali blocchi in più.
    fn track_samples(&self, track: usize, frames: usize) -> Vec<f32> {
        let samples = self.audio.lock().unwrap()[track].clone();
        wait_until("campioni audio", || {
            samples.lock().unwrap().len() >= frames * CHANNELS
        });
        std::thread::sleep(Duration::from_millis(50));
        samples.lock().unwrap().clone()
    }

    fn streams_written(&self, index: usize) -> BTreeSet<usize> {
        self.written.lock().unwrap()[index]
            .1
            .iter()
            .map(|p| p.stream)
            .collect()
    }
}

#[test]
fn idle_engine_records_nothing() {
    let root = temp_root("idle");
    let h = harness(&config(&root, AudioMode::Single, false));
    h.feed(2);
    h.engine.follow_window(None);
    let err = h.engine.save_clip("Gioco").unwrap_err();
    assert!(format!("{err:#}").contains("nessun gioco"), "{err:#}");
    // I frame che arrivano da fermo non finiscono nel buffer.
    for i in 2 * FPS as i64..3 * FPS as i64 {
        h.sinks
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .video
            .push(FakeFrame {
                time_us: i * FRAME_US,
            });
    }
    std::thread::sleep(Duration::from_millis(100));
    assert!(h.engine.save_clip("Gioco").is_err());
    assert_eq!(h.engine.status().ram_bytes, 0);
}

#[test]
fn reset_after_save_starts_next_clip_after_previous() {
    let root = temp_root("reset");
    let h = harness(&config(&root, AudioMode::Single, false));
    h.feed(3);
    let first = h.engine.save_clip("Gioco").unwrap();
    // Subito dopo: niente di nuovo da salvare.
    assert!(h.engine.save_clip("Gioco").is_err());
    for i in 3 * FPS as i64..6 * FPS as i64 {
        h.push_frame(i * FRAME_US);
    }
    let second = h.engine.save_clip("Gioco").unwrap();
    let written = h.written.lock().unwrap();
    let end_first = written[0]
        .1
        .iter()
        .filter(|p| p.stream == 0)
        .map(|p| p.pts)
        .max()
        .unwrap();
    // Attaccata alla prima: comincia dal frame dopo l'ultimo salvato, anche
    // se per decodificarlo serve il keyframe di prima.
    assert_eq!(written[1].2, end_first + 1);
    let first_packet = &written[1].1[0];
    assert!(first_packet.keyframe && first_packet.pts <= end_first);
    assert!(second.duration_us < first.duration_us + 3_000_000);
}

#[test]
fn save_twice_gives_two_files() {
    let root = temp_root("twice");
    let h = harness(&Config {
        reset_after_save: false,
        ..config(&root, AudioMode::Single, false)
    });
    h.feed(2);
    let a = h.engine.save_clip("Gioco").unwrap().path;
    let b = h.engine.save_clip("Gioco").unwrap().path;
    assert_ne!(a, b);
    assert!(a.is_file() && b.is_file());
    assert!(a.starts_with(root.join("Gioco")));
    let written = h.written.lock().unwrap();
    assert_eq!(written.len(), 2);
    assert_eq!(
        written[0].1, written[1].1,
        "stesso contenuto: il ring non è consumato"
    );
}

#[test]
fn save_uses_the_chosen_format() {
    let root = temp_root("format");
    let h = harness(&Config {
        container: Container::Mkv,
        ..config(&root, AudioMode::Single, false)
    });
    h.feed(2);
    let path = h.engine.save_clip("Gioco").unwrap().path;
    assert_eq!(Container::of(&path), Some(Container::Mkv));
}

#[test]
fn save_unwritable_path_errs_and_keeps_ring() {
    let root = temp_root("unwritable");
    // La radice è un file: nessuna cartella può esservi creata.
    std::fs::write(&root, b"x").unwrap();
    let h = harness(&config(&root, AudioMode::Single, false));
    h.feed(2);
    let bytes = h.engine.status().ram_bytes;
    let before = h.engine.snapshot();
    assert!(bytes > 0 && !before.is_empty());
    assert!(h.engine.save_clip("Gioco").is_err());
    assert_eq!(h.engine.status().ram_bytes, bytes);
    assert_eq!(h.engine.snapshot(), before);
    assert!(h.written.lock().unwrap().is_empty());
}

#[test]
fn separate_mode_has_three_audio_streams() {
    let root = temp_root("separate");
    let cfg = config(&root, AudioMode::Separate, true);
    assert_eq!(
        audio_tracks(&cfg),
        vec![AudioTrack::Mix, AudioTrack::System, AudioTrack::Mic]
    );
    let h = harness(&cfg);
    h.feed(2);
    h.engine.save_clip("Gioco").unwrap();
    assert_eq!(h.streams_written(0), BTreeSet::from([0, 1, 2, 3]));
    // Sistema e mic vanno anche nelle proprie tracce, invariati.
    let audio = h.audio.lock().unwrap();
    assert!(audio[1].lock().unwrap().iter().all(|s| *s == 0.25));
    assert!(audio[2].lock().unwrap().iter().all(|s| *s == 0.5));
}

#[test]
fn tracks_follow_enabled_sources() {
    let root = temp_root("tracks-sources");
    let with = |mode, out: &str, mic: &str| {
        let mut c = config(&root, mode, true);
        c.output_device = Some(out.into());
        c.mic_device = Some(mic.into());
        audio_tracks(&c)
    };
    use AudioMode::{Separate, Single};
    use AudioTrack::{Mic, Mix, System};
    assert_eq!(with(Separate, "default", "default"), vec![Mix, System, Mic]);
    assert_eq!(with(Separate, "default", "off"), vec![Mix]);
    assert_eq!(with(Separate, "off", "default"), vec![Mix]);
    assert_eq!(with(Single, "off", "off"), vec![]);
    assert_eq!(with(Separate, "off", "off"), vec![]);
    assert_eq!(with(Single, "default", "default"), vec![Mix]);
}

#[test]
fn both_sources_off_saves_video_only() {
    let root = temp_root("no-audio");
    let mut cfg = config(&root, AudioMode::Separate, false);
    cfg.output_device = Some("off".into());
    let h = harness(&cfg);
    assert!(h.sinks.lock().unwrap().as_ref().unwrap().system.is_none());
    h.feed(1);
    h.engine.save_clip("Gioco").unwrap();
    assert_eq!(h.streams_written(0), BTreeSet::from([0]));
}

#[test]
fn only_mic_goes_into_single_track() {
    let root = temp_root("only-mic");
    let mut cfg = config(&root, AudioMode::Separate, true);
    cfg.output_device = Some("off".into());
    let h = harness(&cfg);
    h.feed(1);
    h.engine.save_clip("Gioco").unwrap();
    assert_eq!(h.streams_written(0), BTreeSet::from([0, 1]));
    let audio = h.audio.lock().unwrap();
    assert!(audio[0].lock().unwrap().iter().all(|s| *s == 0.5));
}

#[test]
fn single_mode_has_one_audio_stream() {
    let root = temp_root("single");
    let cfg = config(&root, AudioMode::Single, true);
    assert_eq!(audio_tracks(&cfg), vec![AudioTrack::Mix]);
    let h = harness(&cfg);
    h.feed(2);
    h.engine.save_clip("Gioco").unwrap();
    assert_eq!(h.streams_written(0), BTreeSet::from([0, 1]));
}

#[test]
fn mix_sums_system_and_mic() {
    let root = temp_root("mix");
    let h = harness(&config(&root, AudioMode::Single, true));
    h.feed(1);
    let audio = h.audio.lock().unwrap();
    let mix = audio[0].lock().unwrap();
    assert!(!mix.is_empty());
    assert!(
        mix.iter().all(|s| (*s - 0.75).abs() < 1e-6),
        "mix diverso da 0.75"
    );
}

#[test]
fn missing_save_root_is_created() {
    let root = temp_root("missing").join("annidata").join("radice");
    assert!(!root.exists());
    let h = harness(&config(&root, AudioMode::Single, false));
    h.feed(1);
    let path = h.engine.save_clip("Desktop").unwrap().path;
    assert!(path.is_file());
    assert!(path.starts_with(&root));
}

#[test]
fn static_screen_repeats_last_frame() {
    let root = temp_root("static");
    let h = harness(&config(&root, AudioMode::Single, false));
    h.push_frame(0);
    for k in 1..=10i64 {
        h.clock.store(k * FRAME_US + FRAME_US / 2, Ordering::SeqCst);
        wait_until("frame ripetuto", || {
            h.video_times.lock().unwrap().len() as i64 > k
        });
    }
    let times = h.video_times.lock().unwrap().clone();
    let expected: Vec<i64> = (0..=10).map(|k| k * FRAME_US).collect();
    assert_eq!(times, expected);
}

#[test]
fn status_reports_parts_and_buffer() {
    let root = temp_root("status");
    let mut h = harness(&config(&root, AudioMode::Single, false));
    let s = h.engine.status();
    assert_eq!(
        (s.backend.as_str(), s.encoder.as_str(), s.buffer_secs),
        ("Finto", "finto_hevc", 30)
    );
    assert_eq!(s.ram_bytes, 0);
    h.engine
        .reconfigure(&Config {
            buffer_secs: 120,
            ..config(&root, AudioMode::Separate, false)
        })
        .unwrap();
    assert_eq!(h.engine.status().buffer_secs, 120);
    // Nuova pipeline: senza mic le tracce separate si riducono al mix.
    assert_eq!(h.audio.lock().unwrap().len(), 1);
    h.feed(1);
    h.engine.save_clip("Gioco").unwrap();
    assert_eq!(h.streams_written(0), BTreeSet::from([0, 1]));
}

/// `n` blocchi di 10 ms consecutivi a partire da `from_us`.
fn chunks(from_us: i64, n: i64) -> impl Iterator<Item = i64> {
    (0..n).map(move |k| from_us + k * 10_000)
}

/// Campioni per canale (frame) da `from` a `to` di una traccia stereo.
fn frames(samples: &[f32], from: usize, to: usize) -> &[f32] {
    &samples[from * CHANNELS..to * CHANNELS]
}

#[test]
fn audio_gap_is_filled_with_silence() {
    let root = temp_root("gap");
    let h = harness(&config(&root, AudioMode::Single, false));
    h.push_audio(false, 0.25, chunks(0, 100));
    // 100 ms senza pacchetti, poi l'audio riprende a 1.1 s.
    h.push_audio(false, 0.25, chunks(1_100_000, 100));
    // 2.1 s = 100 800 campioni → 98 blocchi pieni.
    let expected = 98 * MIX_FRAMES;
    let mix = h.track_samples(0, expected);
    assert_eq!(mix.len(), expected * CHANNELS, "campioni totali");
    assert!(frames(&mix, 0, 48_000).iter().all(|s| *s == 0.25));
    assert!(
        frames(&mix, 48_000, 52_800).iter().all(|s| *s == 0.0),
        "buco non riempito"
    );
    assert!(frames(&mix, 52_800, expected).iter().all(|s| *s == 0.25));
}

#[test]
fn audio_overlap_is_dropped() {
    let root = temp_root("overlap");
    let h = harness(&config(&root, AudioMode::Single, false));
    h.push_audio(false, 0.25, chunks(0, 100));
    // Riparte 50 ms "indietro": 2400 campioni già coperti vanno scartati.
    h.push_audio(false, 0.25, chunks(950_000, 100));
    // Un istante entro la tolleranza (2 ms) non cambia nulla.
    h.push_audio(false, 0.25, [1_952_000]);
    // 1.95 s + 10 ms = 94 080 campioni → 91 blocchi pieni.
    let expected = 91 * MIX_FRAMES;
    let mix = h.track_samples(0, expected);
    assert_eq!(mix.len(), expected * CHANNELS, "campioni totali");
    assert!(mix.iter().all(|s| *s == 0.25));
}

#[test]
fn mic_starting_later_is_aligned_to_system() {
    let root = temp_root("mic-late");
    let h = harness(&config(&root, AudioMode::Separate, true));
    // Sistema da 0 s, mic da 100 ms, spinti in ordine cronologico.
    for t in chunks(0, 100) {
        h.push_audio(false, 0.25, [t]);
        if t >= 100_000 {
            h.push_audio(true, 0.5, [t]);
        }
    }
    // 1 s = 48 000 campioni → 46 blocchi pieni per traccia.
    let expected = 46 * MIX_FRAMES;
    let mic = h.track_samples(2, expected);
    let mix = h.track_samples(0, expected);
    let leading = mic.chunks(CHANNELS).take_while(|f| f[0] == 0.0).count();
    assert_eq!(leading, 4_800, "il mic deve iniziare a 100 ms");
    assert!(frames(&mic, 4_800, expected).iter().all(|s| *s == 0.5));
    assert!(frames(&mix, 0, 4_800).iter().all(|s| *s == 0.25));
    assert!(
        frames(&mix, 4_800, expected)
            .iter()
            .all(|s| (*s - 0.75).abs() < 1e-6)
    );
}

#[test]
fn audio_gap_is_lazy_silence() {
    let mut q = AudioQueue::default();
    let chunk = vec![0.25f32; 480 * CHANNELS];
    q.push(&chunk, 0);
    // 4 s di buco (sotto la soglia di risincronizzazione): silenzio senza allocarlo.
    q.push(&chunk, 4_000_000 + 10_000);
    assert_eq!(q.frames(), 480 + 4 * 48_000 + 480);
    assert_eq!(q.segments.len(), 3);
    let first = q.pop_block();
    assert!(frames(&first, 0, 480).iter().all(|s| *s == 0.25));
    assert!(frames(&first, 480, MIX_FRAMES).iter().all(|s| *s == 0.0));
}

#[test]
fn very_long_gap_reanchors_queue() {
    let mut q = AudioQueue::default();
    let chunk = vec![0.25f32; 480 * CHANNELS];
    q.push(&chunk, 0);
    // Un'ora di buco (sospensione): la coda riparte dal nuovo istante.
    let wake = 3_600_000_000;
    q.push(&chunk, wake);
    assert_eq!(q.frames(), 480);
    assert_eq!(q.head_us(), Some(wake));
}

#[test]
fn sleep_gap_does_not_encode_the_silence() {
    let root = temp_root("sleep");
    let h = harness(&config(&root, AudioMode::Single, false));
    h.push_audio(false, 0.25, chunks(0, 100));
    // 1 s = 48 000 campioni → 46 blocchi pieni.
    h.track_samples(0, 46 * MIX_FRAMES);
    // Sospensione di 60 s, poi un altro secondo di audio.
    let wake = 61_000_000;
    h.push_audio(false, 0.25, chunks(wake, 100));
    let mix = h.track_samples(0, 92 * MIX_FRAMES);
    assert_eq!(mix.len(), 92 * MIX_FRAMES * CHANNELS, "silenzio codificato");
    assert!(mix.iter().all(|s| *s == 0.25));
    // Dopo il risveglio i blocchi seguono gli istanti QPC (allineati al video).
    let times = h.audio_times.lock().unwrap()[0].lock().unwrap().clone();
    assert_eq!(times[46], wake);
    assert_eq!(times[91], wake + frames_to_us(45 * MIX_FRAMES as i64));
}

#[test]
fn late_real_frame_after_repeat_is_kept() {
    let root = temp_root("late-frame");
    let h = harness(&config(&root, AudioMode::Single, false));
    h.push_frame(0);
    // Nessun frame nuovo: il motore ripete l'ultimo a FRAME_US.
    h.clock.store(FRAME_US + FRAME_US / 2, Ordering::SeqCst);
    wait_until("frame ripetuto", || {
        h.video_times.lock().unwrap().len() == 2
    });
    // Arriva in ritardo un frame catturato prima della ripetizione.
    h.push_frame(FRAME_US - 1_000);
    let times = h.video_times.lock().unwrap().clone();
    assert_eq!(times, vec![0, FRAME_US, FRAME_US + 1_000]);
}

#[test]
fn saved_clip_reports_real_duration() {
    let root = temp_root("duration");
    let h = harness(&config(&root, AudioMode::Single, false));
    h.feed(2);
    let clip = h.engine.save_clip("Gioco").unwrap();
    // 120 frame da 1/60 s, non i 30 s del buffer.
    assert_eq!(clip.duration_us, 120 * FRAME_US);
}

#[test]
fn silent_mic_does_not_stop_the_other_tracks() {
    // Una sorgente che non manda niente (dispositivo perso) non ferma il mix.
    let root = temp_root("mic-silent");
    let h = harness(&config(&root, AudioMode::Separate, true));
    h.push_audio(false, 0.25, chunks(0, 100));
    let half = SAMPLE_RATE as usize / 2;
    let mix = h.track_samples(0, half);
    let mic = h.track_samples(2, half);
    assert!(mic.iter().all(|s| *s == 0.0), "mic muto");
    assert!(mix.iter().all(|s| *s == 0.25), "solo il sistema nel mix");
}

#[test]
fn broken_encoder_is_reported_until_it_works_again() {
    let root = temp_root("video-lost");
    let broken = Arc::new(AtomicBool::new(false));
    let h = harness_with(
        &config(&root, AudioMode::Single, false),
        Faults {
            video_broken: broken.clone(),
            audio_note: Some("Audio non disponibile".into()),
            ..Faults::default()
        },
    );
    h.push_frame(0);
    let st = h.engine.status();
    assert_eq!(st.video_lost, None);
    assert_eq!(st.audio_note.as_deref(), Some("Audio non disponibile"));
    broken.store(true, Ordering::SeqCst);
    // L'orologio avanza: il motore ripete l'ultimo frame e fallisce.
    wait_until("encoder perso", || {
        h.clock.fetch_add(FRAME_US, Ordering::SeqCst);
        h.engine.status().video_lost.is_some()
    });
    let why = h.engine.status().video_lost.unwrap();
    assert!(why.contains("DEVICE_REMOVED"), "{why}");
    broken.store(false, Ordering::SeqCst);
    wait_until("encoder tornato", || {
        h.clock.fetch_add(FRAME_US, Ordering::SeqCst);
        h.engine.status().video_lost.is_none()
    });
}

#[test]
fn status_reports_capture_and_audio_errors() {
    let root = temp_root("health");
    let h = harness_with(
        &config(&root, AudioMode::Single, false),
        Faults {
            audio_error: Some("sistema: AUDCLNT_E_DEVICE_INVALIDATED".into()),
            ..Faults::default()
        },
    );
    let s = h.engine.status();
    assert_eq!(s.capture, "Finto: 0 frame");
    assert_eq!(
        s.audio_errors,
        vec!["sistema: AUDCLNT_E_DEVICE_INVALIDATED".to_string()]
    );
    let line = s.to_string();
    for part in [
        "Finto",
        "finto_hevc",
        "Finto: 0 frame",
        "AUDCLNT_E_DEVICE_INVALIDATED",
    ] {
        assert!(line.contains(part), "{line}");
    }
}

#[test]
fn buffer_fill_restarts_after_save() {
    let root = temp_root("fill");
    let h = harness(&config(&root, AudioMode::Single, false));
    h.feed(3);
    let before = h.engine.buffer_fill();
    assert!((2.5..=3.1).contains(&before), "{before}");
    h.engine.save_clip("Gioco").unwrap();
    assert!(h.engine.buffer_fill() < 0.1);
    h.engine.follow_window(None);
    assert_eq!(h.engine.buffer_fill(), 0.0);
}

#[test]
fn clip_lasts_exactly_buffer_secs() {
    // Keyframe a 0 s e 1 s: con 31 s nel ring lo snapshot parte da 0 s
    // (un GOP in più), ma la clip deve durare 30 s, non 31.
    let root = temp_root("durata");
    let h = harness(&config(&root, AudioMode::Single, false));
    h.feed(31);
    let clip = h.engine.save_clip("Gioco").unwrap();
    assert_eq!(clip.duration_us, 30_000_000);
}

#[test]
fn clip_window_cuts_inside_gop() {
    let v = |t: i64, key: bool| Packet {
        stream: VIDEO_STREAM,
        pts: t,
        dts: t,
        duration: FRAME_US,
        keyframe: key,
        data: vec![0u8; 1].into(),
    };
    let a = |t: i64| Packet {
        stream: 1,
        pts: t,
        dts: t,
        duration: 21_333,
        keyframe: true,
        data: vec![0u8; 1].into(),
    };
    let mut packets: Vec<Packet> = (0..3 * FPS as i64)
        .map(|i| v(i * FRAME_US, i % FPS as i64 == 0))
        .collect();
    packets.extend((0..140).map(|i| a(i * 21_333)));
    let end = 3 * FPS as i64 * FRAME_US;
    let (start, dur) = clip_window(&mut packets, 2_500_000, None);
    assert_eq!((start, dur), (end - 2_500_000, 2_500_000));
    // Video intero dal keyframe (serve a decodificare), audio solo dal preroll.
    assert!(
        packets
            .iter()
            .any(|p| p.stream == VIDEO_STREAM && p.pts == 0)
    );
    assert!(
        packets
            .iter()
            .filter(|p| p.stream == 1)
            .all(|p| p.pts >= start - AUDIO_PREROLL_US)
    );
    // Durata più lunga del buffer: si parte dal primo frame.
    let (start, dur) = clip_window(&mut packets, 60_000_000, None);
    assert_eq!((start, dur), (0, end));
}

#[test]
fn videos_dir_from_user_dirs() {
    use std::path::{Path, PathBuf};
    let home = Path::new("/home/a");
    let t = "# commento\nXDG_DESKTOP_DIR=\"$HOME/Scrivania\"\nXDG_VIDEOS_DIR=\"$HOME/Video\"\n";
    assert_eq!(
        super::parse_videos_dir(t, home),
        Some(PathBuf::from("/home/a/Video"))
    );
    assert_eq!(
        super::parse_videos_dir("XDG_VIDEOS_DIR=\"/mnt/v\"", home),
        Some(PathBuf::from("/mnt/v"))
    );
    // Cartella disattivata (= home) o assente: ripiego su ~/Videos.
    assert_eq!(
        super::parse_videos_dir("XDG_VIDEOS_DIR=\"$HOME/\"", home),
        None
    );
    assert_eq!(super::parse_videos_dir("", home), None);
}
