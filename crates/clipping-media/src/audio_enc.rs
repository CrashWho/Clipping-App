//! Encoder AAC 48 kHz stereo 160 kbps.

use std::ptr;

use anyhow::{Result, bail};
use clipping_core::ring::Packet;
use ffmpeg_sys_next as ff;

use crate::{AudioParams, check, extradata, receive_packets};

const SAMPLE_RATE: i32 = 48_000;
const CHANNELS: usize = 2;
const BIT_RATE: i64 = 160_000;
/// Scarto tra l'istante dichiarato e quello atteso oltre il quale la traccia
/// si riancora (il motore salta i buchi lunghi, es. dopo una sospensione).
const REANCHOR_US: i64 = 1_000_000;

/// Encoder AAC per una traccia audio; i pacchetti escono sullo stream `stream`.
///
/// Il tempo del primo campione ricevuto ancora la traccia: i successivi sono
/// considerati contigui (i buchi brevi vanno riempiti di silenzio dal
/// chiamante). Un salto di oltre 1 s fra l'istante dichiarato e quello atteso
/// riancora la traccia al nuovo istante.
pub struct AacEncoder {
    stream: usize,
    ctx: *mut ff::AVCodecContext,
    frame: *mut ff::AVFrame,
    pkt: *mut ff::AVPacket,
    frame_size: usize,
    /// Campioni interleaved non ancora codificati (meno di un frame).
    pending: Vec<f32>,
    /// Tempo (µs) del primo campione mai ricevuto.
    origin_us: Option<i64>,
    /// Campioni per canale già inviati all'encoder.
    sent: i64,
    params: AudioParams,
}

// SAFETY: i puntatori FFmpeg sono posseduti in esclusiva e usati solo con `&mut self`.
unsafe impl Send for AacEncoder {}

impl AacEncoder {
    pub fn new(stream: usize) -> Result<Self> {
        let mut enc = Self {
            stream,
            ctx: ptr::null_mut(),
            frame: ptr::null_mut(),
            pkt: ptr::null_mut(),
            frame_size: 0,
            pending: Vec::new(),
            origin_us: None,
            sent: 0,
            params: AudioParams {
                codec_id: ff::AVCodecID::AV_CODEC_ID_AAC,
                sample_rate: SAMPLE_RATE as u32,
                channels: CHANNELS as u32,
                frame_size: 0,
                extradata: Vec::new(),
            },
        };
        // In caso d'errore `Drop` libera quanto già allocato.
        unsafe { enc.init()? };
        Ok(enc)
    }

    unsafe fn init(&mut self) -> Result<()> {
        unsafe {
            let codec = ff::avcodec_find_encoder(ff::AVCodecID::AV_CODEC_ID_AAC);
            if codec.is_null() {
                bail!("encoder AAC non trovato");
            }
            self.ctx = ff::avcodec_alloc_context3(codec);
            if self.ctx.is_null() {
                bail!("avcodec_alloc_context3");
            }
            let c = &mut *self.ctx;
            c.sample_fmt = ff::AVSampleFormat::AV_SAMPLE_FMT_FLTP;
            c.sample_rate = SAMPLE_RATE;
            ff::av_channel_layout_default(&mut c.ch_layout, CHANNELS as i32);
            c.bit_rate = BIT_RATE;
            c.time_base = ff::AVRational {
                num: 1,
                den: SAMPLE_RATE,
            };
            c.flags |= ff::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
            check(
                ff::avcodec_open2(self.ctx, codec, ptr::null_mut()),
                "avcodec_open2 AAC",
            )?;

            self.frame_size = (*self.ctx).frame_size.max(1) as usize;
            self.params.frame_size = self.frame_size as u32;
            self.params.extradata = extradata(self.ctx);

            self.frame = ff::av_frame_alloc();
            self.pkt = ff::av_packet_alloc();
            if self.frame.is_null() || self.pkt.is_null() {
                bail!("allocazione frame/pacchetto");
            }
            let f = &mut *self.frame;
            f.format = ff::AVSampleFormat::AV_SAMPLE_FMT_FLTP as i32;
            f.sample_rate = SAMPLE_RATE;
            f.nb_samples = self.frame_size as i32;
            check(
                ff::av_channel_layout_copy(&mut f.ch_layout, &(*self.ctx).ch_layout),
                "av_channel_layout_copy",
            )?;
            check(
                ff::av_frame_get_buffer(self.frame, 0),
                "av_frame_get_buffer",
            )?;
        }
        Ok(())
    }

    /// Parametri della traccia per il mux.
    pub fn params(&self) -> AudioParams {
        self.params.clone()
    }

    /// Accoda campioni stereo interleaved (L, R, L, R…) a 48 kHz; `time_us` è
    /// il tempo del primo campione. Restituisce i pacchetti pronti.
    pub fn encode(&mut self, interleaved: &[f32], time_us: i64) -> Result<Vec<Packet>> {
        if !interleaved.len().is_multiple_of(CHANNELS) {
            bail!("campioni interleaved non multipli di {CHANNELS}");
        }
        // Campioni per canale prima di questi: inviati più quelli in attesa.
        let before = self.sent + (self.pending.len() / CHANNELS) as i64;
        let elapsed_us = before * 1_000_000 / i64::from(SAMPLE_RATE);
        let origin = match self.origin_us {
            Some(o) if (time_us - (o + elapsed_us)).abs() <= REANCHOR_US => o,
            _ => time_us - elapsed_us,
        };
        self.origin_us = Some(origin);
        self.pending.extend_from_slice(interleaved);
        let block = self.frame_size * CHANNELS;
        let mut out = Vec::new();
        let mut consumed = 0;
        while self.pending.len() - consumed >= block {
            let chunk = &self.pending[consumed..consumed + block];
            unsafe {
                check(
                    ff::av_frame_make_writable(self.frame),
                    "av_frame_make_writable",
                )?;
                let f = &mut *self.frame;
                for ch in 0..CHANNELS {
                    let plane =
                        std::slice::from_raw_parts_mut(f.data[ch] as *mut f32, self.frame_size);
                    for (i, s) in plane.iter_mut().enumerate() {
                        *s = chunk[i * CHANNELS + ch];
                    }
                }
                f.pts = self.sent;
                check(
                    ff::avcodec_send_frame(self.ctx, self.frame),
                    "avcodec_send_frame AAC",
                )?;
                self.sent += self.frame_size as i64;
                let tb = (*self.ctx).time_base;
                out.extend(receive_packets(
                    self.ctx,
                    self.pkt,
                    self.stream,
                    tb,
                    origin,
                )?);
            }
            consumed += block;
        }
        self.pending.drain(..consumed);
        Ok(out)
    }

    /// Fine del flusso: completa l'ultimo blocco con silenzio e restituisce
    /// i pacchetti ancora nell'encoder.
    pub fn flush(&mut self) -> Result<Vec<Packet>> {
        let mut out = Vec::new();
        if !self.pending.is_empty() {
            let block = self.frame_size * CHANNELS;
            let pad = vec![0.0; block - self.pending.len() % block];
            let at = self.origin_us.unwrap_or(0)
                + (self.sent + (self.pending.len() / CHANNELS) as i64) * 1_000_000
                    / i64::from(SAMPLE_RATE);
            out = self.encode(&pad, at)?;
        }
        unsafe {
            let ret = ff::avcodec_send_frame(self.ctx, ptr::null());
            if ret != ff::AVERROR_EOF {
                check(ret, "avcodec_send_frame AAC (fine)")?;
            }
            let tb = (*self.ctx).time_base;
            out.extend(receive_packets(
                self.ctx,
                self.pkt,
                self.stream,
                tb,
                self.origin_us.unwrap_or(0),
            )?);
        }
        Ok(out)
    }
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        unsafe {
            ff::av_packet_free(&mut self.pkt);
            ff::av_frame_free(&mut self.frame);
            ff::avcodec_free_context(&mut self.ctx);
        }
    }
}
