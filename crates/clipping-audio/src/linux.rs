//! Audio su Linux con PipeWire: cattura del monitor di un'uscita (quello che
//! si sente) e del microfono, uscita per il player. Sempre 48 kHz stereo f32
//! interleaved (PipeWire converte).
//!
//! I tempi sono in µs su `CLOCK_MONOTONIC`, lo stesso di
//! `clipping_capture::now_us` su Linux.
//!
//! Gli ID dei dispositivi sono i `node.name` di PipeWire.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use pipewire as pw;
use pw::properties::properties;
use pw::spa;
use spa::pod::Pod;

/// Frequenza di campionamento.
pub const SAMPLE_RATE: u32 = 48_000;
/// Canali (stereo interleaved).
pub const CHANNELS: usize = 2;

/// Callback dei campioni: 48 kHz stereo f32 interleaved e istante (µs) del primo.
pub type OnSamples = Box<dyn FnMut(&[f32], i64) + Send>;

/// Un nodo audio di PipeWire. `id` è il `node.name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}

/// `CLOCK_MONOTONIC` in µs.
pub fn now_us() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: puntatore valido a una struttura locale.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec * 1_000_000 + ts.tv_nsec / 1_000
}

fn frames_to_us(frames: usize) -> i64 {
    frames as i64 * 1_000_000 / i64::from(SAMPLE_RATE)
}

fn init() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(pw::init);
}

/// Nodi e predefiniti letti dal registro di PipeWire.
#[derive(Default)]
struct Graph {
    sinks: Vec<AudioDevice>,
    sources: Vec<AudioDevice>,
    default_sink: Option<String>,
    default_source: Option<String>,
}

/// `{"name":"alsa_output..."}` → nome del nodo.
fn json_name(value: &str) -> Option<String> {
    let i = value.find("\"name\"")?;
    let rest = &value[i + 6..];
    let start = rest.find('"')? + 1;
    let end = rest[start..].find('"')? + start;
    Some(rest[start..end].to_string())
}

/// Dispositivi attivi e predefinito, letti insieme.
pub struct Devices {
    pub active: Vec<AudioDevice>,
    pub default: Option<String>,
}

/// Uscite (`output`) o microfoni di adesso; `None` se PipeWire non risponde.
pub fn devices(output: bool) -> Option<Devices> {
    let g = try_read_graph()?;
    let (active, default) = if output {
        (g.sinks, g.default_sink)
    } else {
        (g.sources, g.default_source)
    };
    Some(Devices { active, default })
}

/// Come [`try_read_graph`]; senza PipeWire un grafo vuoto.
fn read_graph() -> Graph {
    try_read_graph().unwrap_or_default()
}

/// Legge una volta il registro (con un giro di sincronizzazione).
fn try_read_graph() -> Option<Graph> {
    let (tx, rx) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("clipping-pw-list".into())
        .spawn(move || {
            let _ = tx.send(read_graph_inner().ok());
        });
    spawned.ok()?;
    rx.recv_timeout(Duration::from_secs(3)).ok()?
}

fn read_graph_inner() -> Result<Graph> {
    init();
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None)?;
    let registry = core.get_registry_rc()?;
    let graph = Rc::new(RefCell::new(Graph::default()));
    let metas: Rc<RefCell<Vec<(pw::metadata::Metadata, pw::metadata::MetadataListener)>>> =
        Rc::default();

    let _reg = registry
        .add_listener_local()
        .global({
            let graph = graph.clone();
            let metas = metas.clone();
            let registry = registry.clone();
            move |g| {
                let Some(props) = g.props else { return };
                match g.type_ {
                    pw::types::ObjectType::Node => {
                        let class = props.get("media.class").unwrap_or("");
                        let Some(name) = props.get("node.name") else {
                            return;
                        };
                        let desc = props
                            .get("node.description")
                            .or_else(|| props.get("node.nick"))
                            .unwrap_or(name);
                        let dev = AudioDevice {
                            id: name.to_string(),
                            name: desc.to_string(),
                        };
                        let mut gr = graph.borrow_mut();
                        if class == "Audio/Sink" {
                            gr.sinks.push(dev);
                        } else if class == "Audio/Source" {
                            gr.sources.push(dev);
                        }
                    }
                    pw::types::ObjectType::Metadata => {
                        if props.get("metadata.name") != Some("default") {
                            return;
                        }
                        let Ok(meta) = registry.bind::<pw::metadata::Metadata, _>(g) else {
                            return;
                        };
                        let graph = graph.clone();
                        let listener = meta
                            .add_listener_local()
                            .property(move |_, key, _, value| {
                                let (Some(key), Some(value)) = (key, value) else {
                                    return 0;
                                };
                                let mut gr = graph.borrow_mut();
                                match key {
                                    "default.audio.sink" => gr.default_sink = json_name(value),
                                    "default.audio.source" => gr.default_source = json_name(value),
                                    _ => {}
                                }
                                0
                            })
                            .register();
                        metas.borrow_mut().push((meta, listener));
                    }
                    _ => {}
                }
            }
        })
        .register();

    // Due giri: il primo porta i nodi e il bind dei metadati, il secondo le
    // loro proprietà.
    for _ in 0..2 {
        let done = Rc::new(std::cell::Cell::new(false));
        let pending = core.sync(0)?;
        let _core_l = core
            .add_listener_local()
            .done({
                let done = done.clone();
                let ml = mainloop.clone();
                move |id, seq| {
                    if id == pw::core::PW_ID_CORE && seq == pending {
                        done.set(true);
                        ml.quit();
                    }
                }
            })
            .register();
        while !done.get() {
            mainloop.run();
        }
    }
    drop(metas);
    let g = std::mem::take(&mut *graph.borrow_mut());
    Ok(g)
}

/// Uscite audio (per catturare quello che si sente).
pub fn list_outputs() -> Vec<AudioDevice> {
    read_graph().sinks
}

/// Ingressi audio (microfoni).
pub fn list_inputs() -> Vec<AudioDevice> {
    read_graph().sources
}

/// Uscita predefinita, se c'è.
pub fn default_output_id() -> Option<String> {
    read_graph().default_sink
}

/// Microfono predefinito, se c'è.
pub fn default_input_id() -> Option<String> {
    read_graph().default_source
}

/// Parametro di formato: F32LE, 48 kHz, stereo.
fn format_param() -> Result<Vec<u8>> {
    let mut info = spa::param::audio::AudioInfoRaw::new();
    info.set_format(spa::param::audio::AudioFormat::F32LE);
    info.set_rate(SAMPLE_RATE);
    info.set_channels(CHANNELS as u32);
    let mut position = [0; spa::param::audio::MAX_CHANNELS];
    position[0] = spa::sys::SPA_AUDIO_CHANNEL_FL;
    position[1] = spa::sys::SPA_AUDIO_CHANNEL_FR;
    info.set_position(position);
    let (cursor, _) = spa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &spa::pod::Value::Object(spa::pod::Object {
            type_: spa::sys::SPA_TYPE_OBJECT_Format,
            id: spa::sys::SPA_PARAM_EnumFormat,
            properties: info.into(),
        }),
    )
    .map_err(|e| anyhow!("formato audio: {e:?}"))?;
    Ok(cursor.into_inner())
}

/// Messaggio al thread di PipeWire.
enum Ctl {
    Quit,
}

/// Cattura audio attiva su un thread di PipeWire; si ferma al drop.
pub struct AudioCapture {
    quit: pw::channel::Sender<Ctl>,
    last_error: Arc<Mutex<Option<String>>>,
    thread: Option<JoinHandle<()>>,
}

impl AudioCapture {
    /// Avvia la cattura da `dev` (`node.name`; `None` = predefinito). Con
    /// `loopback` cattura il monitor dell'uscita (quello che si sente),
    /// altrimenti l'ingresso. Se il dispositivo sparisce PipeWire sposta lo
    /// stream su quello predefinito.
    pub fn start(dev: Option<&str>, loopback: bool, on_samples: OnSamples) -> Result<Self> {
        init();
        let last_error = Arc::new(Mutex::new(None));
        let (quit_tx, quit_rx) = pw::channel::channel::<Ctl>();
        let (ready_tx, ready_rx) = mpsc::channel();
        let dev = dev.map(str::to_owned);
        let err = last_error.clone();
        let thread = thread::Builder::new()
            .name("clipping-pw-audio".into())
            .spawn(move || {
                if let Err(e) = capture_thread(dev, loopback, on_samples, quit_rx, &ready_tx, err) {
                    let _ = ready_tx.send(Err(e));
                }
            })
            .context("avvio thread audio")?;
        match ready_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| Err(anyhow!("PipeWire non risponde")))
        {
            Ok(()) => Ok(AudioCapture {
                quit: quit_tx,
                last_error,
                thread: Some(thread),
            }),
            Err(e) => {
                let _ = quit_tx.send(Ctl::Quit);
                let _ = thread.join();
                Err(e)
            }
        }
    }

    /// Ultimo errore dopo l'avvio.
    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn stop(self) {}
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        let _ = self.quit.send(Ctl::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn capture_thread(
    dev: Option<String>,
    loopback: bool,
    on_samples: OnSamples,
    quit: pw::channel::Receiver<Ctl>,
    ready: &mpsc::Sender<Result<()>>,
    last_error: Arc<Mutex<Option<String>>>,
) -> Result<()> {
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None).context("connessione a PipeWire")?;
    let _quit = quit.attach(mainloop.loop_(), {
        let ml = mainloop.clone();
        move |_| ml.quit()
    });
    let mut props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Game",
        *pw::keys::NODE_LATENCY => "480/48000",
        *pw::keys::APP_NAME => "Clipping",
    };
    if loopback {
        props.insert(*pw::keys::STREAM_CAPTURE_SINK, "true");
    }
    if let Some(d) = &dev {
        props.insert(*pw::keys::TARGET_OBJECT, d.as_str());
    }
    let name = if loopback {
        "Clipping (uscita)"
    } else {
        "Clipping (microfono)"
    };
    let stream = pw::stream::StreamBox::new(&core, name, props)?;
    let err = last_error.clone();
    let _listener = stream
        .add_local_listener_with_user_data(on_samples)
        .state_changed(move |_, _, _, new| {
            if let pw::stream::StreamState::Error(e) = new {
                *err.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
            }
        })
        .process(|stream, cb| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            let size = data.chunk().size() as usize;
            let offset = data.chunk().offset() as usize;
            let Some(bytes) = data.data() else { return };
            let end = (offset + size).min(bytes.len());
            let bytes = &bytes[offset.min(end)..end];
            let n = bytes.len() / 4;
            if n < CHANNELS {
                return;
            }
            let mut pcm = Vec::with_capacity(n);
            for c in bytes.chunks_exact(4) {
                pcm.push(f32::from_le_bytes([c[0], c[1], c[2], c[3]]));
            }
            // Istante del primo campione: adesso meno la durata del blocco.
            let t = now_us() - frames_to_us(n / CHANNELS);
            cb(&pcm, t);
        })
        .register()?;
    let values = format_param()?;
    let mut params = [Pod::from_bytes(&values).ok_or_else(|| anyhow!("pod formato"))?];
    stream.connect(
        spa::utils::Direction::Input,
        None,
        pw::stream::StreamFlags::AUTOCONNECT
            | pw::stream::StreamFlags::MAP_BUFFERS
            | pw::stream::StreamFlags::RT_PROCESS,
        &mut params,
    )?;
    let _ = ready.send(Ok(()));
    mainloop.run();
    Ok(())
}

#[derive(Default)]
struct OutState {
    queue: VecDeque<f32>,
    /// Frame passati a PipeWire dall'ultimo `clear`.
    consumed: u64,
    paused: bool,
    volume: f32,
    /// Ultimo blocco passato a PipeWire: quando e quanti frame. Serve a far
    /// avanzare l'orologio fra un blocco e l'altro (senza, salta a scalini
    /// di 20+ ms e il video del player va a scatti).
    last: Option<(Instant, u64)>,
}

/// Uscita audio sul dispositivo predefinito (player); si ferma al drop.
pub struct AudioOut {
    state: Arc<Mutex<OutState>>,
    quit: pw::channel::Sender<Ctl>,
    /// Ritardo stimato dell'uscita (buffer di PipeWire), in frame.
    latency_frames: u64,
    stopped: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// Blocco chiesto a PipeWire: 20 ms.
const OUT_QUANTUM: u32 = 960;

impl AudioOut {
    pub fn start() -> Result<AudioOut> {
        init();
        let state = Arc::new(Mutex::new(OutState {
            volume: 1.0,
            ..Default::default()
        }));
        let (quit_tx, quit_rx) = pw::channel::channel::<Ctl>();
        let (ready_tx, ready_rx) = mpsc::channel();
        let st = state.clone();
        let stopped = Arc::new(AtomicBool::new(false));
        let sp = stopped.clone();
        let thread = thread::Builder::new()
            .name("clipping-pw-out".into())
            .spawn(move || {
                if let Err(e) = out_thread(st, quit_rx, &ready_tx) {
                    let _ = ready_tx.send(Err(e));
                }
                sp.store(true, Ordering::Release);
            })
            .context("avvio thread audio")?;
        match ready_rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| Err(anyhow!("PipeWire non risponde")))
        {
            Ok(()) => Ok(AudioOut {
                state,
                quit: quit_tx,
                latency_frames: u64::from(OUT_QUANTUM) * 2,
                stopped,
                thread: Some(thread),
            }),
            Err(e) => {
                let _ = quit_tx.send(Ctl::Quit);
                let _ = thread.join();
                Err(e)
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, OutState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn push(&self, pcm: &[f32]) {
        self.lock().queue.extend(pcm);
    }

    /// Audio in coda non ancora passato al dispositivo, in µs.
    pub fn queued_us(&self) -> i64 {
        frames_to_us(self.lock().queue.len() / CHANNELS)
    }

    /// Audio suonato dall'ultimo `clear`, in µs (stima: passato meno il
    /// buffer di PipeWire).
    pub fn played_us(&self) -> i64 {
        let s = self.lock();
        if self.stopped.load(Ordering::Acquire) {
            return frames_to_us(s.consumed as usize);
        }
        // Dentro l'ultimo blocco: tempo passato, mai oltre il blocco stesso.
        let base = s.consumed.saturating_sub(self.latency_frames);
        let into = match s.last {
            Some((at, n)) if base > 0 => {
                let block = frames_to_us(n as usize);
                (at.elapsed().as_micros() as i64).min(block) - block
            }
            _ => 0,
        };
        (frames_to_us(base as usize) + into).max(0)
    }

    pub fn pause(&self) {
        self.lock().paused = true;
    }

    pub fn resume(&self) {
        self.lock().paused = false;
    }

    pub fn clear(&self) {
        let mut s = self.lock();
        s.queue.clear();
        s.consumed = 0;
        s.last = None;
    }

    pub fn set_volume(&self, v: f32) {
        self.lock().volume = v.clamp(0.0, 1.0);
    }
}

impl Drop for AudioOut {
    fn drop(&mut self) {
        let _ = self.quit.send(Ctl::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn out_thread(
    state: Arc<Mutex<OutState>>,
    quit: pw::channel::Receiver<Ctl>,
    ready: &mpsc::Sender<Result<()>>,
) -> Result<()> {
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context.connect_rc(None).context("connessione a PipeWire")?;
    let _quit = quit.attach(mainloop.loop_(), {
        let ml = mainloop.clone();
        move |_| ml.quit()
    });
    let props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Playback",
        *pw::keys::MEDIA_ROLE => "Movie",
        *pw::keys::NODE_LATENCY => format!("{OUT_QUANTUM}/48000"),
        *pw::keys::APP_NAME => "Clipping",
    };
    let stream = pw::stream::StreamBox::new(&core, "Clipping (player)", props)?;
    let _listener = stream
        .add_local_listener_with_user_data(state)
        .process(|stream, state| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let stride = CHANNELS * 4;
            // Solo i frame chiesti da PipeWire: dare tutto il buffer farebbe
            // saltare l'orologio di colpo.
            let want = match buffer.requested() {
                0 => OUT_QUANTUM as usize,
                r => r as usize,
            };
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            let n_frames = if let Some(slice) = data.data() {
                let max = (slice.len() / stride).min(want);
                let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
                // Coda vuota o in pausa: silenzio (l'orologio non avanza).
                let n = if s.paused {
                    0
                } else {
                    max.min(s.queue.len() / CHANNELS)
                };
                let vol = s.volume;
                for (i, v) in s.queue.drain(..n * CHANNELS).enumerate() {
                    slice[i * 4..i * 4 + 4].copy_from_slice(&(v * vol).to_le_bytes());
                }
                s.consumed += n as u64;
                s.last = (n > 0).then(|| (Instant::now(), n as u64));
                let fill = max;
                for b in &mut slice[n * stride..fill * stride] {
                    *b = 0;
                }
                fill
            } else {
                0
            };
            let chunk = data.chunk_mut();
            *chunk.offset_mut() = 0;
            *chunk.stride_mut() = stride as _;
            *chunk.size_mut() = (stride * n_frames) as _;
        })
        .register()?;
    let values = format_param()?;
    let mut params = [Pod::from_bytes(&values).ok_or_else(|| anyhow!("pod formato"))?];
    stream.connect(
        spa::utils::Direction::Output,
        None,
        pw::stream::StreamFlags::AUTOCONNECT
            | pw::stream::StreamFlags::MAP_BUFFERS
            | pw::stream::StreamFlags::RT_PROCESS,
        &mut params,
    )?;
    let _ = ready.send(Ok(()));
    mainloop.run();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_metadata() {
        assert_eq!(
            json_name(r#"{ "name": "alsa_output.pci-0000_03_00.1.hdmi-stereo" }"#).as_deref(),
            Some("alsa_output.pci-0000_03_00.1.hdmi-stereo")
        );
        assert_eq!(json_name("{}"), None);
    }

    #[test]
    fn clock_moves() {
        let a = now_us();
        std::thread::sleep(Duration::from_millis(2));
        assert!(now_us() > a);
    }
}
