//! Metadati di una clip e miniatura JPEG, per la libreria.

use std::ffi::CString;
use std::path::Path;
use std::ptr;

use anyhow::{Context, Result, anyhow, bail};
use clipping_core::index::ClipMeta;
use ffmpeg_sys_next as ff;

use crate::{EAGAIN, check};

/// Contesto di input aperto, chiuso al drop.
pub(crate) struct Input(pub(crate) *mut ff::AVFormatContext);

impl Input {
    pub(crate) fn open(path: &Path) -> Result<Input> {
        let c = CString::new(path.to_string_lossy().as_bytes())?;
        let mut ctx: *mut ff::AVFormatContext = ptr::null_mut();
        // SAFETY: percorso NUL-terminato, ctx in uscita.
        unsafe {
            check(
                ff::avformat_open_input(&mut ctx, c.as_ptr(), ptr::null(), ptr::null_mut()),
                "avformat_open_input",
            )?;
            let input = Input(ctx);
            check(
                ff::avformat_find_stream_info(ctx, ptr::null_mut()),
                "avformat_find_stream_info",
            )?;
            Ok(input)
        }
    }

    pub(crate) fn streams(&self) -> &[*mut ff::AVStream] {
        // SAFETY: il contesto è aperto; streams ha nb_streams elementi.
        unsafe {
            let c = &*self.0;
            if c.streams.is_null() {
                &[]
            } else {
                std::slice::from_raw_parts(c.streams, c.nb_streams as usize)
            }
        }
    }

    fn video_stream(&self) -> Option<usize> {
        self.streams().iter().position(|&s| unsafe {
            (*(*s).codecpar).codec_type == ff::AVMediaType::AVMEDIA_TYPE_VIDEO
        })
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        // SAFETY: aperto con avformat_open_input.
        unsafe { ff::avformat_close_input(&mut self.0) };
    }
}

/// Durata, formato video, bitrate e numero di tracce audio di una clip.
pub fn probe(path: &Path) -> Result<ClipMeta> {
    let size_bytes = std::fs::metadata(path)
        .with_context(|| format!("lettura di {}", path.display()))?
        .len();
    if size_bytes == 0 {
        bail!("file vuoto: {}", path.display());
    }
    let input = Input::open(path)?;
    let vi = input
        .video_stream()
        .ok_or_else(|| anyhow!("nessuno stream video"))?;
    // SAFETY: indici validi per gli stream del contesto aperto.
    unsafe {
        let fmt = &*input.0;
        let vs = &*input.streams()[vi];
        let par = &*vs.codecpar;
        let duration_us = if fmt.duration > 0 {
            fmt.duration
        } else if vs.duration > 0 {
            ff::av_rescale_q(vs.duration, vs.time_base, crate::US)
        } else {
            0
        };
        if duration_us <= 0 {
            bail!("durata sconosciuta");
        }
        let fr = vs.avg_frame_rate;
        let fps = if fr.den > 0 && fr.num > 0 {
            (f64::from(fr.num) / f64::from(fr.den)).round() as u32
        } else {
            0
        };
        let name = ff::avcodec_get_name(par.codec_id);
        let codec = if name.is_null() {
            String::new()
        } else {
            std::ffi::CStr::from_ptr(name)
                .to_string_lossy()
                .into_owned()
        };
        let bitrate_kbps = if par.bit_rate > 0 {
            (par.bit_rate / 1000) as u32
        } else {
            (size_bytes * 8 * 1000 / duration_us as u64) as u32
        };
        let audio_tracks = input
            .streams()
            .iter()
            .filter(|&&s| (*(*s).codecpar).codec_type == ff::AVMediaType::AVMEDIA_TYPE_AUDIO)
            .count() as u32;
        Ok(ClipMeta {
            duration_ms: (duration_us / 1000) as u64,
            size_bytes,
            width: par.width as u32,
            height: par.height as u32,
            fps,
            codec,
            bitrate_kbps,
            audio_tracks,
        })
    }
}

/// Frame a metà clip, ridotto a `width` (altezza proporzionale e pari), in
/// JPEG su `out`. Scrive su `out.tmp` e poi rinomina.
pub fn thumbnail(path: &Path, out: &Path, width: u32) -> Result<()> {
    let input = Input::open(path)?;
    let vi = input
        .video_stream()
        .ok_or_else(|| anyhow!("nessuno stream video"))?;
    // SAFETY: tutte le risorse FFmpeg sono allocate e liberate qui dentro.
    let jpeg = unsafe { grab_jpeg(&input, vi, width)? };
    clipping_core::fsutil::write_atomic(out, &jpeg)?;
    Ok(())
}

struct Owned {
    dec: *mut ff::AVCodecContext,
    enc: *mut ff::AVCodecContext,
    frame: *mut ff::AVFrame,
    scaled: *mut ff::AVFrame,
    pkt: *mut ff::AVPacket,
    sws: *mut ff::SwsContext,
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: ogni puntatore è nullo o allocato dalla funzione corrispondente.
        unsafe {
            ff::avcodec_free_context(&mut self.dec);
            ff::avcodec_free_context(&mut self.enc);
            ff::av_frame_free(&mut self.frame);
            ff::av_frame_free(&mut self.scaled);
            ff::av_packet_free(&mut self.pkt);
            if !self.sws.is_null() {
                ff::sws_freeContext(self.sws);
            }
        }
    }
}

// I tipi delle costanti FFmpeg cambiano tra target: i cast restano espliciti.
#[allow(clippy::unnecessary_cast)]
unsafe fn grab_jpeg(input: &Input, vi: usize, width: u32) -> Result<Vec<u8>> {
    unsafe {
        let vs = &*input.streams()[vi];
        let par = vs.codecpar;
        let codec = ff::avcodec_find_decoder((*par).codec_id);
        if codec.is_null() {
            bail!("decoder assente");
        }
        let mut o = Owned {
            dec: ff::avcodec_alloc_context3(codec),
            enc: ptr::null_mut(),
            frame: ff::av_frame_alloc(),
            scaled: ff::av_frame_alloc(),
            pkt: ff::av_packet_alloc(),
            sws: ptr::null_mut(),
        };
        if o.dec.is_null() || o.frame.is_null() || o.scaled.is_null() || o.pkt.is_null() {
            bail!("allocazione FFmpeg");
        }
        check(
            ff::avcodec_parameters_to_context(o.dec, par),
            "avcodec_parameters_to_context",
        )?;
        check(
            ff::avcodec_open2(o.dec, codec, ptr::null_mut()),
            "avcodec_open2 decoder",
        )?;

        // Seek a metà, all'indietro fino al keyframe.
        let fmt = input.0;
        let half_us = (*fmt).duration.max(0) / 2;
        let target = ff::av_rescale_q(half_us, crate::US, vs.time_base);
        let start = if vs.start_time == ff::AV_NOPTS_VALUE {
            0
        } else {
            vs.start_time
        };
        let target = target + start;
        ff::av_seek_frame(fmt, vi as i32, target, ff::AVSEEK_FLAG_BACKWARD as i32);
        ff::avcodec_flush_buffers(o.dec);

        let mut got = false;
        let mut eof = false;
        while !got {
            if !eof {
                let r = ff::av_read_frame(fmt, o.pkt);
                if r < 0 {
                    eof = true;
                    ff::avcodec_send_packet(o.dec, ptr::null());
                } else {
                    if (*o.pkt).stream_index as usize == vi {
                        ff::avcodec_send_packet(o.dec, o.pkt);
                    }
                    ff::av_packet_unref(o.pkt);
                }
            }
            loop {
                let r = ff::avcodec_receive_frame(o.dec, o.frame);
                if r == ff::AVERROR(EAGAIN) {
                    break;
                }
                if r == ff::AVERROR_EOF {
                    if got {
                        break;
                    }
                    bail!("nessun frame decodificato");
                }
                check(r, "avcodec_receive_frame")?;
                let pts = (*o.frame).best_effort_timestamp;
                // Primo frame a metà o dopo; a fine file va bene l'ultimo.
                if pts == ff::AV_NOPTS_VALUE || pts >= target || eof {
                    got = true;
                    break;
                }
                ff::av_frame_unref(o.frame);
            }
            if eof && !got {
                // Il decoder è stato svuotato e non ha più nulla.
                let r = ff::avcodec_receive_frame(o.dec, o.frame);
                if r < 0 {
                    bail!("nessun frame decodificato");
                }
                got = true;
            }
        }

        let (sw, sh) = ((*o.frame).width, (*o.frame).height);
        if sw <= 0 || sh <= 0 {
            bail!("frame senza dimensioni");
        }
        let dw = width as i32;
        let dh = ((i64::from(sh) * i64::from(dw) / i64::from(sw)) as i32 / 2 * 2).max(2);
        let dst_fmt = ff::AVPixelFormat::AV_PIX_FMT_YUVJ420P;
        o.sws = ff::sws_getContext(
            sw,
            sh,
            std::mem::transmute::<i32, ff::AVPixelFormat>((*o.frame).format),
            dw,
            dh,
            dst_fmt,
            ff::SwsFlags::SWS_BICUBIC as i32,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null(),
        );
        if o.sws.is_null() {
            bail!("sws_getContext");
        }
        // Le JPEG sono sempre BT.601 a gamma piena.
        crate::set_sws_colors(o.sws, &*o.frame, ff::SWS_CS_ITU601);
        (*o.scaled).format = dst_fmt as i32;
        (*o.scaled).width = dw;
        (*o.scaled).height = dh;
        check(ff::av_frame_get_buffer(o.scaled, 0), "av_frame_get_buffer")?;
        ff::sws_scale(
            o.sws,
            (*o.frame).data.as_ptr() as *const *const u8,
            (*o.frame).linesize.as_ptr(),
            0,
            sh,
            (*o.scaled).data.as_ptr(),
            (*o.scaled).linesize.as_ptr(),
        );

        let jenc = ff::avcodec_find_encoder(ff::AVCodecID::AV_CODEC_ID_MJPEG);
        if jenc.is_null() {
            bail!("encoder mjpeg assente");
        }
        o.enc = ff::avcodec_alloc_context3(jenc);
        (*o.enc).width = dw;
        (*o.enc).height = dh;
        (*o.enc).pix_fmt = dst_fmt;
        (*o.enc).time_base = ff::AVRational { num: 1, den: 25 };
        (*o.enc).flags |= ff::AV_CODEC_FLAG_QSCALE as i32;
        (*o.enc).global_quality = 2 * ff::FF_QP2LAMBDA as i32;
        check(
            ff::avcodec_open2(o.enc, jenc, ptr::null_mut()),
            "avcodec_open2 mjpeg",
        )?;
        (*o.scaled).pts = 0;
        (*o.scaled).quality = (*o.enc).global_quality;
        check(
            ff::avcodec_send_frame(o.enc, o.scaled),
            "avcodec_send_frame",
        )?;
        ff::avcodec_send_frame(o.enc, ptr::null());
        check(
            ff::avcodec_receive_packet(o.enc, o.pkt),
            "avcodec_receive_packet mjpeg",
        )?;
        let data = std::slice::from_raw_parts((*o.pkt).data, (*o.pkt).size as usize).to_vec();
        ff::av_packet_unref(o.pkt);
        Ok(data)
    }
}
