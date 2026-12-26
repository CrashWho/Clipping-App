//! Sorgente audio che non si arrende: apre il dispositivo, lo riapre se si
//! perde (cuffie spente, formato cambiato, servizio audio riavviato) o se
//! quello da usare cambia, e nel frattempo riempie la traccia di silenzio.
//! Il buffer video non si ferma mai per l'audio.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use super::{AudioSink, AudioSource, CHANNELS, Clock, SAMPLE_RATE, frames_to_us, lock};

/// Callback dei campioni: 48 kHz stereo f32 e istante (µs) del primo.
pub(crate) type OnSamples = Box<dyn FnMut(&[f32], i64) + Send>;

/// Silenzio al massimo per volta (es. ripresa dalla sospensione).
const MAX_SILENCE_US: i64 = 1_000_000;

/// Cattura aperta; si ferma al drop.
pub(crate) trait OpenCapture {
    /// Motivo per cui non dà più audio, se si è persa.
    fn last_error(&self) -> Option<String>;
}

/// Come si trova e si apre il dispositivo.
pub(crate) trait DeviceOpener: Send + 'static {
    /// ID del dispositivo da usare adesso ("" = nessuno); `None` se il
    /// sistema audio non risponde (non vuol dire che sia cambiato).
    fn wanted(&mut self) -> Option<String>;
    /// Apre il dispositivo. Il secondo valore è l'eventuale ripiego da dire
    /// all'utente (dispositivo scelto non trovato).
    fn open(&mut self, on_samples: OnSamples) -> Result<(Box<dyn OpenCapture>, Option<String>)>;
}

/// Ogni quanto controllare; più corti nei test.
#[derive(Clone, Copy)]
pub(crate) struct Timing {
    /// Giro normale: solo un'occhiata agli errori.
    pub tick: Duration,
    /// Giro senza dispositivo: si riempie di silenzio.
    pub fill: Duration,
    /// Fra due tentativi di apertura.
    pub retry: Duration,
    /// Fra due controlli del dispositivo da usare.
    pub devices: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            tick: Duration::from_millis(500),
            fill: Duration::from_millis(100),
            retry: Duration::from_secs(2),
            devices: Duration::from_secs(5),
        }
    }
}

#[derive(Default)]
struct State {
    /// Perché manca l'audio adesso.
    error: Option<String>,
    /// Ripiego su un altro dispositivo.
    fallback: Option<String>,
}

/// Sorgente audio sorvegliata; si ferma al drop.
pub(crate) struct WatchedAudio {
    /// Nome breve per il log (es. "sistema").
    name: &'static str,
    /// Cosa dire all'utente quando manca.
    missing: &'static str,
    state: Arc<Mutex<State>>,
    stop: Arc<(Mutex<bool>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl WatchedAudio {
    pub fn start(
        name: &'static str,
        missing: &'static str,
        opener: impl DeviceOpener,
        sink: AudioSink,
        clock: Clock,
        timing: Timing,
    ) -> Result<WatchedAudio> {
        let state = Arc::new(Mutex::new(State::default()));
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let watcher = Watcher {
            name,
            opener,
            sink,
            clock,
            timing,
            state: state.clone(),
            end_us: Arc::new(AtomicI64::new(i64::MIN)),
        };
        let st = stop.clone();
        let thread = thread::Builder::new()
            .name("clipping-audio-watch".into())
            .spawn(move || watcher.run(&st))
            .context("avvio thread audio")?;
        Ok(WatchedAudio {
            name,
            missing,
            state,
            stop,
            thread: Some(thread),
        })
    }
}

impl AudioSource for WatchedAudio {
    fn last_error(&self) -> Option<String> {
        let st = lock(&self.state);
        st.error.as_ref().map(|e| format!("{}: {e}", self.name))
    }

    fn note(&self) -> Option<String> {
        let st = lock(&self.state);
        match st.error {
            Some(_) => Some(self.missing.to_string()),
            None => st.fallback.clone(),
        }
    }
}

impl Drop for WatchedAudio {
    fn drop(&mut self) {
        *lock(&self.stop.0) = true;
        self.stop.1.notify_all();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Watcher<O> {
    name: &'static str,
    opener: O,
    sink: AudioSink,
    clock: Clock,
    timing: Timing,
    state: Arc<Mutex<State>>,
    /// Fine dell'ultimo campione consegnato, vero o di silenzio.
    end_us: Arc<AtomicI64>,
}

impl<O: DeviceOpener> Watcher<O> {
    fn run(mut self, stop: &(Mutex<bool>, Condvar)) {
        let mut capture: Option<Box<dyn OpenCapture>> = None;
        // Dispositivo su cui si è aperta la cattura.
        let mut device: Option<String> = None;
        let mut next_open = Instant::now();
        let mut next_check = Instant::now();
        loop {
            if let Some(e) = capture.as_ref().and_then(|c| c.last_error()) {
                // Il drop aspetta il thread di cattura: dopo non arrivano più
                // campioni e il silenzio riparte dal punto giusto.
                capture = None;
                self.failed(e);
                next_open = Instant::now();
            }
            if capture.is_some() && Instant::now() >= next_check {
                next_check = Instant::now() + self.timing.devices;
                let now = self.opener.wanted();
                if now.is_some() && now != device {
                    if device.is_some() {
                        crate::log_msg(&format!("audio {}: dispositivo cambiato", self.name));
                        capture = None;
                        next_open = Instant::now();
                    } else {
                        device = now;
                    }
                }
            }
            if capture.is_none() && Instant::now() >= next_open {
                next_open = Instant::now() + self.timing.retry;
                next_check = Instant::now() + self.timing.devices;
                device = self.opener.wanted();
                match self.open() {
                    Ok(c) => capture = Some(c),
                    Err(e) => self.failed(format!("{e:#}")),
                }
            }
            let wait = if capture.is_some() {
                self.timing.tick
            } else {
                self.fill_silence();
                self.timing.fill
            };
            let guard = lock(&stop.0);
            let (guard, _) = stop
                .1
                .wait_timeout_while(guard, wait, |s| !*s)
                .unwrap_or_else(|e| e.into_inner());
            if *guard {
                return;
            }
        }
    }

    fn open(&mut self) -> Result<Box<dyn OpenCapture>> {
        let (sink, end) = (self.sink.clone(), self.end_us.clone());
        let on_samples: OnSamples = Box::new(move |s, t| {
            sink.push(s, t);
            let e = t + frames_to_us((s.len() / CHANNELS) as i64);
            end.fetch_max(e, Ordering::AcqRel);
        });
        let (capture, fallback) = self.opener.open(on_samples)?;
        let mut st = lock(&self.state);
        if st.error.take().is_some() {
            crate::log_msg(&format!("audio {}: di nuovo attivo", self.name));
        }
        if let Some(f) = &fallback
            && st.fallback.as_ref() != Some(f)
        {
            crate::log_msg(f);
        }
        st.fallback = fallback;
        Ok(capture)
    }

    fn failed(&self, e: String) {
        let mut st = lock(&self.state);
        if st.error.as_ref() != Some(&e) {
            crate::log_msg(&format!("audio {}: {e}", self.name));
        }
        st.error = Some(e);
    }

    /// Porta la traccia fino ad adesso con campioni a zero.
    fn fill_silence(&self) {
        let now = (self.clock)();
        let end = self.end_us.load(Ordering::Acquire);
        if end == i64::MIN {
            self.end_us.store(now, Ordering::Release);
            return;
        }
        let from = end.max(now - MAX_SILENCE_US);
        let frames = (now - from) * SAMPLE_RATE / 1_000_000;
        if frames <= 0 {
            return;
        }
        self.sink.push(&vec![0.0; frames as usize * CHANNELS], from);
        self.end_us
            .store(from + frames_to_us(frames), Ordering::Release);
    }
}

/// Dispositivi veri di Windows (WASAPI) o Linux (PipeWire).
#[cfg(any(windows, target_os = "linux"))]
mod system {
    use clipping_audio::AudioCapture;
    use clipping_core::config::DeviceChoice;

    use super::*;

    impl OpenCapture for AudioCapture {
        fn last_error(&self) -> Option<String> {
            AudioCapture::last_error(self)
        }
    }

    struct SystemOpener {
        choice: DeviceChoice,
        loopback: bool,
        /// Come chiamarlo nell'avviso di ripiego.
        what: &'static str,
    }

    impl DeviceOpener for SystemOpener {
        fn wanted(&mut self) -> Option<String> {
            let d = clipping_audio::devices(self.loopback)?;
            let ids: Vec<String> = d.active.into_iter().map(|d| d.id).collect();
            Some(self.choice.resolve(&ids, d.default.as_deref()))
        }

        fn open(&mut self, on: OnSamples) -> Result<(Box<dyn OpenCapture>, Option<String>)> {
            let mut note = None;
            let mut id = self.choice.endpoint();
            if let Some(chosen) = id
                && let Some(d) = clipping_audio::devices(self.loopback)
                && !d.active.iter().any(|d| d.id == chosen)
            {
                note = Some(format!("{} non trovato, uso il predefinito", self.what));
                id = None;
            }
            let c = AudioCapture::start(id, self.loopback, on)?;
            Ok((Box::new(c), note))
        }
    }

    /// Sorgenti chieste da `cfg`: uscita audio (loopback) e microfono.
    pub(crate) fn system_sources(
        cfg: &clipping_core::config::Config,
        system: Option<AudioSink>,
        mic: Option<AudioSink>,
        clock: Clock,
    ) -> Result<Vec<Box<dyn AudioSource>>> {
        let mut out: Vec<Box<dyn AudioSource>> = Vec::new();
        if let Some(sink) = system {
            out.push(Box::new(WatchedAudio::start(
                "sistema",
                "Audio del PC non disponibile: le clip sono senza suoni del gioco. Riprovo da solo.",
                SystemOpener {
                    choice: cfg.output_choice(),
                    loopback: true,
                    what: "Uscita audio scelta",
                },
                sink,
                clock.clone(),
                Timing::default(),
            )?));
        }
        if let Some(sink) = mic {
            out.push(Box::new(WatchedAudio::start(
                "microfono",
                "Microfono non disponibile: la sua traccia è muta. Riprovo da solo.",
                SystemOpener {
                    choice: cfg.mic_choice(),
                    loopback: false,
                    what: "Microfono scelto",
                },
                sink,
                clock,
                Timing::default(),
            )?));
        }
        Ok(out)
    }
}

#[cfg(any(windows, target_os = "linux"))]
pub(crate) use system::system_sources;

#[cfg(test)]
mod tests {
    use super::super::AudioQueue;
    use super::*;

    /// Dispositivo finto comandato dal test.
    #[derive(Default)]
    struct Fake {
        device: Option<String>,
        /// L'apertura fallisce.
        broken: bool,
        /// La cattura aperta si è persa.
        lost: bool,
        opened: usize,
        callback: Option<OnSamples>,
    }

    type Shared = Arc<Mutex<Fake>>;

    struct FakeOpener(Shared);
    struct FakeCapture(Shared);

    impl OpenCapture for FakeCapture {
        fn last_error(&self) -> Option<String> {
            lock(&self.0).lost.then(|| "scollegato".to_string())
        }
    }

    impl Drop for FakeCapture {
        fn drop(&mut self) {
            lock(&self.0).callback = None;
        }
    }

    impl DeviceOpener for FakeOpener {
        fn wanted(&mut self) -> Option<String> {
            lock(&self.0).device.clone()
        }
        fn open(&mut self, on: OnSamples) -> Result<(Box<dyn OpenCapture>, Option<String>)> {
            let mut f = lock(&self.0);
            if f.broken {
                anyhow::bail!("nessun dispositivo");
            }
            f.lost = false;
            f.opened += 1;
            f.callback = Some(on);
            Ok((Box::new(FakeCapture(self.0.clone())), None))
        }
    }

    struct Rig {
        fake: Shared,
        queue: Arc<Mutex<AudioQueue>>,
        clock: Arc<AtomicI64>,
        audio: WatchedAudio,
    }

    fn rig(broken: bool) -> Rig {
        let fake = Arc::new(Mutex::new(Fake {
            device: Some("cuffie".into()),
            broken,
            ..Fake::default()
        }));
        let queue: Arc<Mutex<AudioQueue>> = Arc::default();
        let clock = Arc::new(AtomicI64::new(1_000_000));
        let c = clock.clone();
        let ms = Duration::from_millis;
        let audio = WatchedAudio::start(
            "sistema",
            "manca",
            FakeOpener(fake.clone()),
            AudioSink {
                queue: queue.clone(),
            },
            Arc::new(move || c.load(Ordering::SeqCst)),
            Timing {
                tick: ms(2),
                fill: ms(2),
                retry: ms(5),
                devices: ms(5),
            },
        )
        .unwrap();
        Rig {
            fake,
            queue,
            clock,
            audio,
        }
    }

    fn wait(what: &str, mut f: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !f() {
            assert!(Instant::now() < end, "timeout: {what}");
            thread::sleep(Duration::from_millis(1));
        }
    }

    impl Rig {
        fn send(&self, value: f32, t: i64) {
            let mut cb = lock(&self.fake).callback.take().expect("cattura aperta");
            cb(&[value; 480 * CHANNELS], t);
            lock(&self.fake).callback = Some(cb);
        }
    }

    #[test]
    fn lost_device_is_reopened_and_gap_is_silence() {
        let r = rig(false);
        wait("apertura", || lock(&r.fake).opened == 1);
        r.send(0.5, 1_000_000);
        {
            let mut f = lock(&r.fake);
            f.broken = true;
            f.lost = true;
        }
        wait("errore", || r.audio.last_error().is_some());
        assert_eq!(r.audio.note().as_deref(), Some("manca"));
        r.clock.store(1_110_000, Ordering::SeqCst);
        // 10 ms veri + 100 ms di silenzio.
        wait("silenzio", || lock(&r.queue).frames() == 480 + 4800);
        lock(&r.fake).broken = false;
        wait("riapertura", || lock(&r.fake).opened == 2);
        wait("errore tolto", || r.audio.note().is_none());
        r.send(0.5, 1_110_000);
        assert_eq!(lock(&r.queue).frames(), 480 + 4800 + 480);
    }

    #[test]
    fn missing_device_at_start_is_not_fatal() {
        let r = rig(true);
        wait("errore", || r.audio.note().is_some());
        lock(&r.fake).broken = false;
        wait("apertura", || lock(&r.fake).opened == 1);
        wait("errore tolto", || r.audio.last_error().is_none());
    }

    #[test]
    fn device_change_reopens_only_when_known() {
        let r = rig(false);
        wait("apertura", || lock(&r.fake).opened == 1);
        // Il sistema audio non risponde: non è un cambio.
        lock(&r.fake).device = None;
        thread::sleep(Duration::from_millis(40));
        assert_eq!(lock(&r.fake).opened, 1);
        lock(&r.fake).device = Some("casse".into());
        wait("riapertura", || lock(&r.fake).opened == 2);
    }
}
