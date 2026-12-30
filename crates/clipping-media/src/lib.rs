//! Pipeline media (Windows e Linux): conversione GPU BGRA → NV12, encoder
//! video hardware, encoder AAC e mux MP4. Windows: D3D11 + AMF/NVENC/QSV.
//! Linux: VAAPI (AMD, Intel) o NVENC, frame da DMA-BUF o memoria.
//!
//! Convenzioni sui pacchetti ([`Packet`]): tempi in µs sullo stesso orologio
//! dei tempi passati agli encoder (il motore usa QPC in µs, vedi
//! `clipping_capture::now_us`). Il video è sempre lo stream 0; le tracce audio
//! sono gli stream 1.. nell'ordine di [`StreamInfo::audio`].
#![cfg(any(windows, target_os = "linux"))]

mod audio_enc;
#[cfg(windows)]
mod convert;
mod copy;
#[cfg(windows)]
mod gpu_out;
mod mux;
mod probe;
mod reader;
#[cfg(windows)]
mod video_enc;
#[cfg(target_os = "linux")]
mod video_enc_linux;

use std::ffi::CStr;
use std::sync::Arc;

use anyhow::{Result, bail};
use clipping_core::ring::Packet;
use ffmpeg_sys_next as ff;

pub use audio_enc::AacEncoder;
pub use copy::{CANCELLED, copy_clip};
pub use mux::{ClipWriter, write_clip, write_mp4};
pub use probe::{probe, thumbnail};
pub use reader::{AudioPick, OUT_RATE, Reader, Sample};
#[cfg(windows)]
pub use video_enc::{GpuInfo, NoHwEncoder, VideoEncoder, available_encoders, gpu_info, list_gpus};
#[cfg(target_os = "linux")]
pub use video_enc_linux::{
    DRM_FORMAT_MOD_INVALID, DRM_FORMAT_MOD_LINEAR, GpuFrame, GpuInfo, InFrame, NoHwEncoder, Plane,
    Uploader, VideoEncoder, available_encoders, fourcc, list_gpus,
};

/// Dice a swscale la matrice e la gamma vere di `src` (da solo userebbe
/// BT.601 per tutto, con verdi e rossi sbagliati sulle clip BT.709). L'uscita
/// è a gamma piena; `out_cs` conta solo se è YUV.
///
/// # Safety
/// `sws` valido e creato per il formato di `src`.
unsafe fn set_sws_colors(sws: *mut ff::SwsContext, src: &ff::AVFrame, out_cs: i32) {
    use ff::AVColorSpace as S;
    let cs = match src.colorspace {
        S::AVCOL_SPC_BT709 => ff::SWS_CS_ITU709,
        S::AVCOL_SPC_BT470BG | S::AVCOL_SPC_SMPTE170M => ff::SWS_CS_ITU601,
        S::AVCOL_SPC_BT2020_NCL | S::AVCOL_SPC_BT2020_CL => ff::SWS_CS_BT2020,
        // Non dichiarata: 709, come le clip di Clipping a ogni risoluzione
        // (e come la conversione su GPU, vedi `gpu_out`).
        _ => ff::SWS_CS_ITU709,
    };
    // SAFETY: tabelle statiche di swscale; formato noto a FFmpeg.
    unsafe {
        let desc =
            ff::av_pix_fmt_desc_get(std::mem::transmute::<i32, ff::AVPixelFormat>(src.format));
        let rgb = !desc.is_null() && (*desc).flags & ff::AV_PIX_FMT_FLAG_RGB as u64 != 0;
        // I formati YUVJ sono a gamma piena anche se non lo dichiarano.
        let jpeg = !desc.is_null()
            && std::ffi::CStr::from_ptr((*desc).name)
                .to_bytes()
                .starts_with(b"yuvj");
        let full = rgb || jpeg || src.color_range == ff::AVColorRange::AVCOL_RANGE_JPEG;
        ff::sws_setColorspaceDetails(
            sws,
            ff::sws_getCoefficients(cs),
            i32::from(full),
            ff::sws_getCoefficients(out_cs),
            1,
            0,
            1 << 16,
            1 << 16,
        );
    }
}

/// Indice dello stream video nei pacchetti e nel file MP4.
pub const VIDEO_STREAM: usize = 0;

/// Parametri dello stream video necessari al mux.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoParams {
    pub codec_id: ff::AVCodecID,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Header globale del codec (es. VPS/SPS/PPS), può essere vuoto.
    pub extradata: Vec<u8>,
}

/// Parametri di una traccia audio necessari al mux.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioParams {
    pub codec_id: ff::AVCodecID,
    pub sample_rate: u32,
    pub channels: u32,
    /// Campioni per pacchetto (1024 per AAC).
    pub frame_size: u32,
    /// AudioSpecificConfig per AAC.
    pub extradata: Vec<u8>,
}

/// Descrizione degli stream di una clip: il video è lo stream 0, l'audio
/// `audio[i]` è lo stream `i + 1`.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamInfo {
    pub video: VideoParams,
    pub audio: Vec<AudioParams>,
}

/// `EAGAIN` (11 sia nel CRT Windows con cui è compilato FFmpeg sia su Linux).
const EAGAIN: i32 = 11;

/// Messaggio leggibile per un codice d'errore FFmpeg.
pub(crate) fn av_err(code: i32) -> String {
    let mut buf = [0 as std::ffi::c_char; 256];
    // SAFETY: il buffer è valido e av_strerror lo termina sempre con NUL.
    unsafe {
        ff::av_strerror(code, buf.as_mut_ptr(), buf.len());
        CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
    }
}

/// Fallisce con `what` e il messaggio FFmpeg se `code < 0`.
pub(crate) fn check(code: i32, what: &str) -> Result<i32> {
    if code < 0 {
        bail!("{what}: {} ({code})", av_err(code));
    }
    Ok(code)
}

/// Copia `extradata` di un contesto codec aperto.
///
/// # Safety
/// `ctx` deve essere un `AVCodecContext` valido.
pub(crate) unsafe fn extradata(ctx: *const ff::AVCodecContext) -> Vec<u8> {
    unsafe {
        let (data, size) = ((*ctx).extradata, (*ctx).extradata_size);
        if data.is_null() || size <= 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(data, size as usize).to_vec()
        }
    }
}

/// Timebase dei [`Packet`]: microsecondi.
pub(crate) const US: ff::AVRational = ff::AVRational {
    num: 1,
    den: 1_000_000,
};

/// Riceve dall'encoder tutti i pacchetti pronti. I tempi passano dalla
/// timebase `tb` a µs e vengono spostati di `origin_us`.
///
/// # Safety
/// `ctx` deve essere un encoder aperto e `pkt` un `AVPacket` allocato.
pub(crate) unsafe fn receive_packets(
    ctx: *mut ff::AVCodecContext,
    pkt: *mut ff::AVPacket,
    stream: usize,
    tb: ff::AVRational,
    origin_us: i64,
) -> Result<Vec<Packet>> {
    let mut out = Vec::new();
    unsafe {
        let to_us = |t: i64| ff::av_rescale_q(t, tb, US);
        loop {
            let ret = ff::avcodec_receive_packet(ctx, pkt);
            if ret == ff::AVERROR(EAGAIN) || ret == ff::AVERROR_EOF {
                break;
            }
            check(ret, "avcodec_receive_packet")?;
            let p = &*pkt;
            let pts = if p.pts == ff::AV_NOPTS_VALUE {
                p.dts
            } else {
                p.pts
            };
            let dts = if p.dts == ff::AV_NOPTS_VALUE {
                pts
            } else {
                p.dts
            };
            let data: Arc<[u8]> = if p.data.is_null() || p.size <= 0 {
                Arc::from(Vec::new())
            } else {
                Arc::from(std::slice::from_raw_parts(p.data, p.size as usize))
            };
            out.push(Packet {
                stream,
                pts: origin_us + to_us(pts),
                dts: origin_us + to_us(dts),
                duration: to_us(p.duration),
                keyframe: p.flags & ff::AV_PKT_FLAG_KEY != 0,
                data: data.into(),
            });
            ff::av_packet_unref(pkt);
        }
    }
    Ok(out)
}
