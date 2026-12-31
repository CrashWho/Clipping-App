//! Adattatori Windows del motore: cattura WGC/DXGI, encoder FFmpeg hardware,
//! WASAPI e `write_clip`.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use clipping_capture::{Capture, Frame, Target, list_monitors, now_us};
use clipping_core::config::{Codec, Config, Container};
use clipping_core::media_math::{codec_fallback, encoder_codec, record_size, video_kbps};
use clipping_core::ring::Packet;
use clipping_media::{AacEncoder, StreamInfo, VideoEncoder, list_gpus, write_clip};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};
use windows::core::Interface;

use super::audio_watch::system_sources;
use super::{
    AudioEncode, Engine, Muxer, Parts, Sinks, TimedFrame, VideoEncode, VideoSource, audio_tracks,
};

impl TimedFrame for Frame {
    fn time_us(&self) -> i64 {
        self.time_us
    }

    fn at(&self, time_us: i64) -> Self {
        Frame {
            time_us,
            ..self.clone()
        }
    }
}

/// Cattura con la sua scheda video, per accorgersi se si perde.
struct GpuCapture {
    capture: Capture,
    device: ID3D11Device,
}

impl VideoSource for GpuCapture {
    fn backend(&self) -> String {
        format!("{:?}", self.capture.backend())
    }

    fn health(&self) -> String {
        let h = self.capture.health();
        format!(
            "{:?}, {} frame arrivati, {} consegnati, {} riaperture per video fermo, {} scartati col gioco non a schermo, {}, {} errori, ultimo errore: {}",
            h.backend,
            h.frames_arrived,
            h.frames_delivered,
            h.reopened,
            h.hidden,
            h.timing,
            h.errors,
            h.last_error.as_deref().unwrap_or("nessuno")
        )
    }

    fn set_window(&self, hwnd: Option<isize>) {
        self.capture
            .set_target(hwnd.map_or(Target::Idle, Target::Window));
    }

    fn window(&self) -> Option<isize> {
        match self.capture.target() {
            Target::Window(h) => Some(h),
            _ => None,
        }
    }

    fn restart_window(&self) {
        self.capture.restart_window();
    }

    fn stalled(&self) -> bool {
        self.capture.health().stalled
    }

    fn lost(&self) -> Option<String> {
        // SAFETY: device valido, nessuna precondizione.
        unsafe { self.device.GetDeviceRemovedReason() }
            .err()
            .map(|e| format!("scheda video persa: {e}"))
    }
}

impl VideoEncode<Frame> for VideoEncoder {
    fn name(&self) -> String {
        VideoEncoder::name(self).to_string()
    }

    fn encode(&mut self, frame: &Frame) -> Result<Vec<Packet>> {
        VideoEncoder::encode(self, frame)
    }
}

impl AudioEncode for AacEncoder {
    fn encode(&mut self, interleaved: &[f32], time_us: i64) -> Result<Vec<Packet>> {
        AacEncoder::encode(self, interleaved, time_us)
    }
}

struct FileMuxer {
    container: Container,
    info: StreamInfo,
}

impl Muxer for FileMuxer {
    fn write(&self, path: &Path, packets: &[Packet], start_us: i64) -> Result<()> {
        write_clip(path, self.container, &self.info, packets, Some(start_us))
    }
}

fn d3d11_device(gpu: Option<&str>) -> Result<ID3D11Device> {
    // GPU scelta nelle impostazioni; se non c'è più si torna alla predefinita.
    let adapter = gpu.and_then(|name| {
        let found = list_gpus()
            .into_iter()
            .find(|(_, g)| g.name == name)
            .and_then(|(a, _)| a.cast::<IDXGIAdapter>().ok());
        if found.is_none() {
            crate::log_msg(&format!("GPU {name:?} non trovata: uso la predefinita"));
        }
        found
    });
    // Con un adattatore esplicito il tipo di driver deve essere UNKNOWN.
    let driver = if adapter.is_some() {
        D3D_DRIVER_TYPE_UNKNOWN
    } else {
        D3D_DRIVER_TYPE_HARDWARE
    };
    let mut device = None;
    unsafe {
        D3D11CreateDevice(
            adapter.as_ref(),
            driver,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .context("D3D11CreateDevice")?;
    }
    let device = device.ok_or_else(|| anyhow!("nessun device D3D11"))?;
    // Il gioco tiene la GPU piena: senza priorità copie e conversioni della
    // cattura aspettano dietro ai suoi frame e se ne perdono (come fa OBS).
    // Valori sopra 0 possono richiedere privilegi: se fallisce si va avanti.
    let priority = device
        .cast::<IDXGIDevice>()
        .and_then(|d| unsafe { d.SetGPUThreadPriority(7) });
    match priority {
        Ok(()) => crate::log_msg("priorità GPU della cattura: 7"),
        Err(e) => crate::log_msg(&format!("priorità GPU non impostata: {e}")),
    }
    Ok(device)
}

/// Costruisce la pipeline reale: prima gli encoder (servono i parametri per
/// il mux), poi le sorgenti che alimentano `sinks`.
fn build(cfg: &Config, sinks: Sinks<Frame>) -> Result<Parts<Frame>> {
    let monitors = list_monitors();
    let monitor = cfg
        .monitor
        .as_deref()
        .and_then(|id| monitors.iter().find(|m| m.id == id))
        .or_else(|| monitors.iter().find(|m| m.primary))
        .or(monitors.first())
        .ok_or_else(|| anyhow!("nessun monitor"))?;
    let device = d3d11_device(cfg.gpu.as_deref())?;
    // Il VideoProcessor della GPU scala ogni frame a questa dimensione.
    let (w, h) = record_size(monitor.width, monitor.height, cfg.record_height);
    if (w, h) != (monitor.width, monitor.height) {
        crate::log_msg(&format!(
            "risoluzione clip {w}x{h} (monitor {}x{})",
            monitor.width, monitor.height
        ));
    }
    let kbps = video_kbps(cfg);
    let video_encoder =
        VideoEncoder::new(&device, w, h, cfg.fps, cfg.codec, kbps, cfg.encoder_device)
            .context("apertura encoder video hardware")?;
    log_encoder(&video_encoder, cfg);

    let mut audio_encoders: Vec<Box<dyn AudioEncode>> = Vec::new();
    let mut audio_params = Vec::new();
    for i in 0..audio_tracks(cfg).len() {
        let enc = AacEncoder::new(i + 1).context("apertura encoder AAC")?;
        audio_params.push(enc.params());
        audio_encoders.push(Box::new(enc));
    }
    let muxer = Arc::new(FileMuxer {
        container: cfg.container,
        info: StreamInfo {
            video: video_encoder.params(),
            audio: audio_params,
        },
    });

    let Sinks { video, system, mic } = sinks;
    let audio_sources = system_sources(cfg, system, mic, Arc::new(now_us))?;
    // Parte ferma: registra solo quando c'è un gioco (`Engine::follow_window`).
    let capture = Capture::start_with_target(
        &device,
        Some(&monitor.id),
        cfg.fps,
        Box::new(move |f| video.push(f)),
        Target::Idle,
    )
    .context("avvio cattura video")?;

    Ok(Parts {
        video_source: Box::new(GpuCapture { capture, device }),
        video_encoder: Box::new(video_encoder),
        audio_sources,
        audio_encoders,
        muxer,
    })
}

/// Nel log: GPU, encoder scelto ed eventuali tentativi falliti prima.
fn log_encoder(enc: &VideoEncoder, cfg: &Config) {
    let gpu = enc
        .gpu()
        .map_or_else(|| "GPU non letta".to_string(), |g| g.to_string());
    crate::log_msg(&format!("encoder video: {} su {gpu}", enc.name()));
    for e in enc.skipped() {
        crate::log_msg(&format!("encoder scartato: {e}"));
    }
    if let Some(wanted) = codec_fallback(cfg.codec, enc.name()) {
        let got = encoder_codec(enc.name()).map_or("?", Codec::label);
        crate::log_msg(&format!(
            "{} non disponibile: si registra in {got}",
            wanted.label()
        ));
    }
}

impl Engine {
    /// Avvia cattura, codifica e buffer secondo `cfg`.
    pub fn start(cfg: &Config) -> Result<Engine> {
        let engine = Engine::with_parts(cfg, Arc::new(now_us), build)?;
        engine.follow_window(None);
        Ok(engine)
    }
}
