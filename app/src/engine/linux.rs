//! Adattatori Linux del motore: cattura dal portale (PipeWire), encoder
//! VAAPI/NVENC, audio PipeWire e `write_clip`.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use clipping_capture::{CaptureOptions, PortalCapture, RawFrame, now_us};
use clipping_core::config::{Codec, Config, Container};
use clipping_core::media_math::{codec_fallback, encoder_codec, record_size, video_kbps};
use clipping_core::ring::Packet;
use clipping_media::{AacEncoder, GpuFrame, InFrame, Plane, StreamInfo, VideoEncoder, write_clip};

use super::audio_watch::system_sources;
use super::{
    AudioEncode, Engine, Muxer, Parts, Sinks, TimedFrame, VideoEncode, VideoSource, audio_tracks,
};

impl TimedFrame for GpuFrame {
    fn time_us(&self) -> i64 {
        self.time_us
    }

    fn at(&self, time_us: i64) -> Self {
        let mut f = self.clone();
        f.time_us = time_us;
        f
    }
}

/// Cattura del portale con la "finestra" seguita (id del gioco: su Linux
/// la registrazione è accesa o spenta, la sorgente la sceglie il portale).
struct PortalSource {
    capture: PortalCapture,
    window: Arc<Mutex<Option<isize>>>,
    /// Gioco aperto ma non a fuoco: frame sospesi.
    held: std::sync::atomic::AtomicBool,
    upload_error: Arc<Mutex<Option<String>>>,
}

impl VideoSource for PortalSource {
    fn backend(&self) -> String {
        "Portale".into()
    }

    fn health(&self) -> String {
        let up = self
            .upload_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        match up {
            Some(e) => format!("{}; conversione: {e}", self.capture.health()),
            None => self.capture.health(),
        }
    }

    fn set_window(&self, hwnd: Option<isize>) {
        *self.window.lock().unwrap_or_else(|e| e.into_inner()) = hwnd;
        self.held.store(false, std::sync::atomic::Ordering::Release);
        if hwnd.is_some() {
            self.capture.set_active(true);
        } else {
            // Gioco chiuso: icona di condivisione spenta subito.
            self.capture.close_now();
        }
    }

    fn hold(&self, on: bool) {
        use std::sync::atomic::Ordering;
        if self.held.swap(on, Ordering::AcqRel) == on {
            return;
        }
        let has_game = self.window().is_some();
        self.capture.set_active(has_game && !on);
    }

    fn window(&self) -> Option<isize> {
        *self.window.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl VideoEncode<GpuFrame> for VideoEncoder {
    fn name(&self) -> String {
        VideoEncoder::name(self).to_string()
    }

    fn encode(&mut self, frame: &GpuFrame) -> Result<Vec<Packet>> {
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

/// File del token del portale (scelta dello schermo ricordata).
pub fn portal_token_file() -> std::path::PathBuf {
    crate::app::app_data().join("portale-token")
}

fn build(cfg: &Config, sinks: Sinks<GpuFrame>) -> Result<Parts<GpuFrame>> {
    let Sinks { video, system, mic } = sinks;
    // Il portale prima: la misura della sorgente decide quella dell'encoder.
    // L'encoder non c'è ancora: i frame vanno al convertitore appena pronto.
    let uploader: Arc<Mutex<Option<Arc<clipping_media::Uploader>>>> = Arc::default();
    let upload_error: Arc<Mutex<Option<String>>> = Arc::default();
    let (up, err) = (uploader.clone(), upload_error.clone());
    let on_frame = Box::new(move |raw: RawFrame<'_>, t: i64| -> bool {
        let Some(u) = up.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
            return true;
        };
        let planes: Vec<Plane>;
        let frame = match raw {
            RawFrame::Memory {
                data,
                stride,
                width,
                height,
                rgb_order,
            } => InFrame::Memory {
                data,
                stride,
                width,
                height,
                rgb_order,
            },
            RawFrame::DmaBuf {
                fourcc,
                modifier,
                width,
                height,
                planes: p,
            } => {
                planes = p
                    .iter()
                    .map(|p| Plane {
                        fd: p.fd,
                        offset: p.offset,
                        stride: p.stride,
                    })
                    .collect();
                InFrame::DmaBuf {
                    fourcc,
                    modifier,
                    width,
                    height,
                    planes: &planes,
                }
            }
        };
        let dma = matches!(frame, InFrame::DmaBuf { .. });
        match u.upload(&frame, t) {
            Ok(f) => {
                video.push(f);
                true
            }
            Err(e) => {
                let msg = format!("{e:#}");
                let mut last = err.lock().unwrap_or_else(|e| e.into_inner());
                if last.as_deref() != Some(&msg) {
                    crate::log_msg(&format!("cattura: {msg}"));
                }
                *last = Some(msg);
                // Un DMA-BUF rifiutato: la cattura passa alla memoria.
                !dma
            }
        }
    });
    // Encoder da provare per sapere se accetta DMA-BUF: si decide prima di
    // aprire lo stream, dalla GPU (NVIDIA → NVENC in memoria).
    let nvidia = clipping_media::list_gpus()
        .iter()
        .map(|(_, g)| g)
        .find(|g| cfg.gpu.as_deref().is_none_or(|n| g.name == n))
        .is_some_and(|g| g.vendor == Some(clipping_core::media_math::GpuVendor::Nvidia));
    let dmabuf = !nvidia && cfg.encoder_device == clipping_core::config::EncoderDevice::Gpu;
    // Gioco seguito, condiviso con la sorgente. niri con "Dynamic Cast
    // Target": la sessione nuova parte vuota e il portale non risponde
    // finché non ha una destinazione. Col gioco si punta la sua finestra;
    // senza (avvio dell'app) lo schermo a fuoco, solo per partire: i frame
    // si buttano e la sessione si chiude subito.
    let window: Arc<Mutex<Option<isize>>> = Arc::default();
    let followed = window.clone();
    let on_open: clipping_capture::OnOpen = Arc::new(move || {
        if !crate::linux::foreground::niri() {
            return;
        }
        match *followed.lock().unwrap_or_else(|e| e.into_inner()) {
            Some(id) => crate::linux::foreground::niri_cast_window(id),
            None => crate::linux::foreground::niri_cast_monitor(),
        }
    });
    let capture = PortalCapture::start(
        CaptureOptions {
            fps: cfg.fps,
            dmabuf,
            token_file: portal_token_file(),
            on_open: Some(on_open),
        },
        on_frame,
    )
    .context("avvio cattura dello schermo")?;
    let mut src = capture.source();
    // niri "Dynamic Cast Target" vuota: lo stream nasce 2x2 e cambia misura
    // quando punta il gioco. L'encoder prende la misura dello schermo (i
    // frame vengono scalati dentro).
    if src.width < 64 || src.height < 64 {
        let (w, h) = crate::linux::foreground::niri_output_size().unwrap_or((1920, 1080));
        src.width = w;
        src.height = h;
    }
    let (w, h) = record_size(src.width, src.height, cfg.record_height);
    crate::log_msg(&format!(
        "sorgente {}x{}{}, clip {w}x{h}",
        src.width,
        src.height,
        if src.window { " (finestra)" } else { "" }
    ));
    let kbps = video_kbps(cfg);
    let video_encoder = VideoEncoder::new(
        cfg.gpu.as_deref(),
        w,
        h,
        cfg.fps,
        cfg.codec,
        kbps,
        cfg.encoder_device,
    )
    .context("apertura encoder video hardware")?;
    log_encoder(&video_encoder, cfg);
    if dmabuf && !video_encoder.uploader().wants_dmabuf() {
        crate::log_msg("encoder senza VAAPI: i DMA-BUF verranno rinegoziati in memoria");
    }
    *uploader.lock().unwrap_or_else(|e| e.into_inner()) = Some(video_encoder.uploader());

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

    let audio_sources = system_sources(cfg, system, mic, Arc::new(now_us))?;
    Ok(Parts {
        video_source: Box::new(PortalSource {
            capture,
            window,
            held: Default::default(),
            upload_error,
        }),
        video_encoder: Box::new(video_encoder),
        audio_sources,
        audio_encoders,
        muxer,
    })
}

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
    /// Avvia cattura, codifica e buffer secondo `cfg`. La prima volta il
    /// portale chiede all'utente cosa registrare.
    pub fn start(cfg: &Config) -> Result<Engine> {
        let engine = Engine::with_parts(cfg, Arc::new(now_us), build)?;
        engine.follow_window(None);
        Ok(engine)
    }
}
