//! Cattura audio WASAPI (solo Windows): loopback dell'uscita e microfono, in
//! modalità condivisa, convertiti da Windows in 48 kHz stereo f32 interleaved.
//!
//! I tempi sono in µs sull'orologio QPC, lo stesso di
//! `clipping_capture::now_us` e dei frame video.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE,
    EDataFlow, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0, eCapture,
    eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::{
    SPEAKER_FRONT_LEFT, SPEAKER_FRONT_RIGHT, WAVE_FORMAT_EXTENSIBLE,
};
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::core::PCWSTR;

#[path = "out.rs"]
mod out;
pub use out::AudioOut;

/// Frequenza di campionamento richiesta a WASAPI.
pub const SAMPLE_RATE: u32 = 48_000;
/// Canali richiesti a WASAPI (stereo interleaved).
pub const CHANNELS: usize = 2;
/// Durata del buffer WASAPI (unità da 100 ns): 200 ms.
const BUFFER_HNS: i64 = 2_000_000;

/// Callback dei campioni: 48 kHz stereo f32 interleaved e istante QPC (µs) del primo.
pub type OnSamples = Box<dyn FnMut(&[f32], i64) + Send>;

/// Un endpoint audio attivo. `id` è l'ID del device WASAPI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}

/// Dispositivi attivi e predefinito, letti insieme.
pub struct Devices {
    pub active: Vec<AudioDevice>,
    pub default: Option<String>,
}

/// Uscite (`output`) o microfoni di adesso; `None` se Windows non risponde.
pub fn devices(output: bool) -> Option<Devices> {
    let flow = if output { eRender } else { eCapture };
    let _com = Com::init();
    Some(Devices {
        active: list(flow).ok()?,
        default: default_id(flow),
    })
}

/// Uscite audio attive (per la cattura loopback).
pub fn list_outputs() -> Vec<AudioDevice> {
    list(eRender).unwrap_or_default()
}

/// Ingressi audio attivi (microfoni).
pub fn list_inputs() -> Vec<AudioDevice> {
    list(eCapture).unwrap_or_default()
}

/// ID dell'uscita predefinita di Windows, se c'è.
pub fn default_output_id() -> Option<String> {
    default_id(eRender)
}

/// ID del microfono predefinito di Windows, se c'è.
pub fn default_input_id() -> Option<String> {
    default_id(eCapture)
}

fn default_id(flow: EDataFlow) -> Option<String> {
    let _com = Com::init();
    let device = unsafe {
        enumerator()
            .ok()?
            .GetDefaultAudioEndpoint(flow, eConsole)
            .ok()?
    };
    device_id(&device).ok()
}

/// Inizializza COM (MTA) sul thread corrente per la durata della guardia. Se
/// il thread è già inizializzato in un altro modello COM è comunque usabile.
struct Com(bool);

impl Com {
    fn init() -> Com {
        Com(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.context("MMDeviceEnumerator")
}

fn list(flow: EDataFlow) -> Result<Vec<AudioDevice>> {
    let _com = Com::init();
    let devices = unsafe { enumerator()?.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)? };
    let mut out = Vec::new();
    for i in 0..unsafe { devices.GetCount()? } {
        let device = unsafe { devices.Item(i)? };
        let id = device_id(&device)?;
        let name = unsafe {
            device
                .OpenPropertyStore(STGM_READ)
                .and_then(|store| store.GetValue(&PKEY_Device_FriendlyName))
                .map(|v| v.to_string())
                .unwrap_or_default()
        };
        let name = if name.is_empty() { id.clone() } else { name };
        out.push(AudioDevice { id, name });
    }
    Ok(out)
}

fn device_id(device: &IMMDevice) -> Result<String> {
    unsafe {
        let raw = device.GetId()?;
        let id = raw.to_string();
        CoTaskMemFree(Some(raw.0 as *const _));
        Ok(id?)
    }
}

/// Fissa dall'avvio del sistema: letta una volta sola.
fn qpc_frequency() -> i64 {
    static FREQ: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut f = 0i64;
        let _ = unsafe { QueryPerformanceFrequency(&mut f) };
        f.max(1)
    })
}

/// QueryPerformanceCounter in µs (stesso orologio della cattura video).
fn now_us() -> i64 {
    let mut c = 0i64;
    let _ = unsafe { QueryPerformanceCounter(&mut c) };
    (i128::from(c) * 1_000_000 / i128::from(qpc_frequency())) as i64
}

fn frames_to_us(frames: usize) -> i64 {
    frames as i64 * 1_000_000 / i64::from(SAMPLE_RATE)
}

fn us_to_frames(us: i64) -> usize {
    (us.max(0) * i64::from(SAMPLE_RATE) / 1_000_000) as usize
}

/// Formato richiesto: 48 kHz stereo float 32 bit. Con `AUTOCONVERTPCM` il
/// motore audio di Windows converte dal formato del device.
fn float_stereo_48k() -> WAVEFORMATEXTENSIBLE {
    let block_align = (CHANNELS * 4) as u16;
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: CHANNELS as u16,
            nSamplesPerSec: SAMPLE_RATE,
            nAvgBytesPerSec: SAMPLE_RATE * u32::from(block_align),
            nBlockAlign: block_align,
            wBitsPerSample: 32,
            cbSize: (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 {
            wValidBitsPerSample: 32,
        },
        dwChannelMask: SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT,
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    }
}

/// Cattura audio attiva su un thread interno; si ferma con `stop` o al drop.
pub struct AudioCapture {
    stop: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
    thread: Option<JoinHandle<()>>,
}

impl AudioCapture {
    /// Avvia la cattura da `dev` (ID di [`AudioDevice`]; `None` = device di
    /// default). Con `loopback` cattura ciò che esce dall'uscita `dev`,
    /// altrimenti l'ingresso `dev`. `on_samples` riceve campioni 48 kHz
    /// stereo f32 interleaved e l'istante QPC (µs) del primo. In loopback i
    /// periodi senza audio (WASAPI non manda pacchetti) diventano zeri.
    pub fn start(dev: Option<&str>, loopback: bool, on_samples: OnSamples) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let last_error = Arc::new(Mutex::new(None));
        let (ready_tx, ready_rx) = mpsc::channel();
        let worker = Worker {
            dev: dev.map(str::to_owned),
            loopback,
            on_samples,
            stop: stop.clone(),
            last_error: last_error.clone(),
        };
        let thread = thread::Builder::new()
            .name("clipping-wasapi".into())
            .spawn(move || worker.run(ready_tx))
            .context("avvio thread audio")?;
        match ready_rx
            .recv()
            .unwrap_or_else(|_| Err(anyhow!("thread audio terminato")))
        {
            Ok(()) => Ok(AudioCapture {
                stop,
                last_error,
                thread: Some(thread),
            }),
            Err(e) => {
                let _ = thread.join();
                Err(e)
            }
        }
    }

    /// Errore che ha fermato la cattura (es. device scollegato): non dà più
    /// campioni, va riaperta.
    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Ferma la cattura e attende il thread interno.
    pub fn stop(self) {
        // Il lavoro è in Drop.
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Worker {
    dev: Option<String>,
    loopback: bool,
    on_samples: OnSamples,
    stop: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
}

/// Stream WASAPI aperto.
struct Stream {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    /// Periodo del device in µs.
    period_us: i64,
}

impl Worker {
    fn run(mut self, ready: mpsc::Sender<Result<()>>) {
        let _com = Com::init();
        let stream = match self.open() {
            Ok(s) => s,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        let _ = ready.send(Ok(()));
        self.capture_loop(&stream);
        let _ = unsafe { stream.client.Stop() };
    }

    fn open(&self) -> Result<Stream> {
        let what = if self.loopback { "uscita" } else { "ingresso" };
        unsafe {
            let enumerator = enumerator()?;
            let device = match &self.dev {
                Some(id) => {
                    let wide: Vec<u16> = id.encode_utf16().chain([0]).collect();
                    enumerator.GetDevice(PCWSTR(wide.as_ptr()))
                }
                None => enumerator.GetDefaultAudioEndpoint(
                    if self.loopback { eRender } else { eCapture },
                    eConsole,
                ),
            }
            .with_context(|| format!("device audio di {what} non trovato"))?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).context("IAudioClient")?;
            let mut flags =
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            if self.loopback {
                flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
            }
            let format = float_stereo_48k();
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    BUFFER_HNS,
                    0,
                    &format.Format,
                    None,
                )
                .with_context(|| format!("IAudioClient::Initialize ({what})"))?;
            let mut period_hns = 0i64;
            client.GetDevicePeriod(Some(&mut period_hns), None)?;
            let capture: IAudioCaptureClient =
                client.GetService().context("IAudioCaptureClient")?;
            client.Start().context("IAudioClient::Start")?;
            Ok(Stream {
                client,
                capture,
                period_us: (period_hns / 10).max(1_000),
            })
        }
    }

    fn record_error(&self, e: impl std::fmt::Display) {
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(e.to_string());
    }

    fn capture_loop(&mut self, stream: &Stream) {
        // Istante atteso del prossimo campione e se l'ultimo emesso era silenzio sintetico.
        let mut next_us = now_us();
        let mut synthetic = false;
        let mut zeros = Vec::new();
        let sleep = Duration::from_micros((stream.period_us / 2) as u64);
        while !self.stop.load(Ordering::Acquire) {
            thread::sleep(sleep);
            let got = match self.drain(stream, &mut next_us, &mut synthetic, &mut zeros) {
                Ok(got) => got,
                Err(e) => {
                    // Device perso: chi usa la cattura la riapre.
                    self.record_error(format!("{e:#}"));
                    return;
                }
            };
            if self.loopback && !got {
                // Nessun pacchetto: WASAPI tace quando non suona niente. Si
                // riempie di zeri lasciando un periodo di margine ai pacchetti in volo.
                let missing = us_to_frames(now_us() - next_us - stream.period_us);
                if missing >= us_to_frames(stream.period_us) {
                    // Al massimo 1 s per volta (es. ripresa dalla sospensione):
                    // il tratto saltato è un buco nei tempi, che chi riceve
                    // riempie di silenzio.
                    let emit = missing.min(SAMPLE_RATE as usize);
                    let start = next_us + frames_to_us(missing - emit);
                    zeros.clear();
                    zeros.resize(emit * CHANNELS, 0.0);
                    (self.on_samples)(&zeros, start);
                    next_us = start + frames_to_us(emit);
                    synthetic = true;
                }
            }
        }
    }

    /// Consegna tutti i pacchetti pronti; `true` se ce n'era almeno uno.
    fn drain(
        &mut self,
        stream: &Stream,
        next_us: &mut i64,
        synthetic: &mut bool,
        zeros: &mut Vec<f32>,
    ) -> Result<bool> {
        let mut got = false;
        unsafe {
            while stream.capture.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let (mut frames, mut flags, mut qpc_hns) = (0u32, 0u32, 0u64);
                stream.capture.GetBuffer(
                    &mut data,
                    &mut frames,
                    &mut flags,
                    None,
                    Some(&mut qpc_hns),
                )?;
                let n = frames as usize;
                // La posizione QPC è in unità da 100 ns.
                let t = if qpc_hns == 0 {
                    now_us()
                } else {
                    (qpc_hns / 10) as i64
                };
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                let samples: &[f32] = if silent || data.is_null() {
                    zeros.clear();
                    zeros.resize(n * CHANNELS, 0.0);
                    zeros
                } else {
                    std::slice::from_raw_parts(data as *const f32, n * CHANNELS)
                };
                // Dopo silenzio sintetico scarta la parte già coperta di zeri.
                let skip = if *synthetic {
                    us_to_frames(*next_us - t).min(n)
                } else {
                    0
                };
                if skip < n {
                    (self.on_samples)(&samples[skip * CHANNELS..], t + frames_to_us(skip));
                }
                stream.capture.ReleaseBuffer(frames)?;
                *next_us = (*next_us).max(t + frames_to_us(n));
                *synthetic = false;
                got = true;
            }
        }
        Ok(got)
    }
}
