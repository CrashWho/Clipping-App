//! Scrittura dei pacchetti (clip del buffer ed export) in MP4, MKV o MOV,
//! senza ricodifica.

use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::ptr;

use anyhow::{Context, Result, bail};
use clipping_core::config::Container;
use clipping_core::ring::Packet;
use ffmpeg_sys_next as ff;

use crate::{AudioParams, StreamInfo, US, VideoParams, check};

/// Timebase della traccia video nel file (standard MPEG, 90 kHz).
const VIDEO_TIME_BASE: ff::AVRational = ff::AVRational {
    num: 1,
    den: 90_000,
};

/// Tag `hvc1`: HEVC con parametri solo nell'header, riproducibile anche da QuickTime.
pub(crate) const TAG_HVC1: u32 = u32::from_le_bytes(*b"hvc1");

/// Nome FFmpeg del muxer di `container`.
pub(crate) fn muxer_name(container: Container) -> &'static std::ffi::CStr {
    match container {
        Container::Mp4 => c"mp4",
        Container::Mkv => c"matroska",
        Container::Mov => c"mov",
    }
}

/// Scrive `packets` (tempi in µs, ordinati per dts) in un MP4 a `path`.
///
/// Lo stream 0 è il video, gli stream `1..` sono `info.audio`. I tempi sono
/// ribasati sul primo pacchetto video (che diventa pts 0; l'audio prima va
/// in negativo) e convertiti nella timebase di ciascuno stream. In caso
/// d'errore il file parziale viene rimosso.
pub fn write_mp4(path: &Path, info: &StreamInfo, packets: &[Packet]) -> Result<()> {
    write_clip(path, Container::Mp4, info, packets, None)
}

/// Come [`write_mp4`] ma nel formato `container`, e lo zero del file è `start_us` (se dopo il primo
/// pacchetto video): i frame prima, che servono solo a decodificare dal
/// keyframe, finiscono in negativo e l'edit list li salta. Così la clip
/// dura esattamente quanto chiesto anche se il keyframe è prima del taglio.
/// L'MKV non ha edit list: lì la clip parte dal keyframe (al massimo 1 s prima).
pub fn write_clip(
    path: &Path,
    container: Container,
    info: &StreamInfo,
    packets: &[Packet],
    start_us: Option<i64>,
) -> Result<()> {
    // Lo zero è l'inizio del video: l'audio di preroll (vedi
    // `ring::AUDIO_PREROLL_US`) resta prima dello zero e il muxer MP4
    // scrive un'edit list che lo fa saltare in riproduzione, ma il
    // decoder AAC lo usa per partire senza gracchiare.
    let base = packets
        .iter()
        .filter(|p| p.stream == crate::VIDEO_STREAM)
        .map(|p| p.pts.min(p.dts))
        .min()
        .or_else(|| packets.iter().map(|p| p.pts.min(p.dts)).min())
        .unwrap_or(0);
    let base = start_us.map_or(base, |s| s.max(base));
    let mut w = ClipWriter::open(path, container, info, base)?;
    for p in packets {
        w.write(p)?;
    }
    w.finish()
}

/// File scritto a flusso: i pacchetti vanno al file man mano (il muxer ne
/// tiene in coda al massimo 1 s per alternare gli stream). `+faststart`
/// mette l'indice in testa (MP4 e MOV); solo la prima traccia audio è `default`. Se
/// viene lasciato cadere senza `finish` il file si cancella.
pub struct ClipWriter {
    ctx: *mut ff::AVFormatContext,
    pkt: *mut ff::AVPacket,
    path: PathBuf,
    opened: bool,
    done: bool,
    /// Tempo (µs) che diventa lo zero del file.
    base: i64,
    /// Ultimo dts scritto per stream: il muxer rifiuta dts non crescenti
    /// (EINVAL) e due tempi a pochi µs possono finire sullo stesso tick.
    last_dts: Vec<i64>,
    /// AV1 senza header globale (Quick Sync): l'`av1C` si prende dal primo
    /// pacchetto video con il sequence header.
    av1_header_missing: bool,
}

// SAFETY: i puntatori FFmpeg sono posseduti in esclusiva e usati solo con
// `&mut self`.
unsafe impl Send for ClipWriter {}

impl ClipWriter {
    /// File nuovo a `path` con gli stream di `info`; i tempi partono da 0.
    pub fn create(path: &Path, container: Container, info: &StreamInfo) -> Result<ClipWriter> {
        ClipWriter::open(path, container, info, 0)
    }

    fn open(path: &Path, container: Container, info: &StreamInfo, base: i64) -> Result<ClipWriter> {
        let path_str = path.to_str().context("percorso non UTF-8")?;
        let cpath = CString::new(path_str).context("percorso con NUL")?;
        let mut w = ClipWriter {
            ctx: ptr::null_mut(),
            pkt: ptr::null_mut(),
            path: path.to_path_buf(),
            opened: false,
            done: false,
            base,
            last_dts: Vec::new(),
            av1_header_missing: info.video.codec_id == ff::AVCodecID::AV_CODEC_ID_AV1
                && info.video.extradata.is_empty(),
        };
        // Il tag `hvc1` e `movflags` esistono solo in MP4 e MOV.
        let mkv = container == Container::Mkv;
        unsafe {
            check(
                ff::avformat_alloc_output_context2(
                    &mut w.ctx,
                    ptr::null(),
                    muxer_name(container).as_ptr(),
                    cpath.as_ptr(),
                ),
                "avformat_alloc_output_context2",
            )?;
            add_video_stream(w.ctx, &info.video, !mkv)?;
            for (i, a) in info.audio.iter().enumerate() {
                add_audio_stream(w.ctx, a, i == 0)?;
            }
            (*w.ctx).max_interleave_delta = 1_000_000;
            check(
                ff::avio_open(&mut (*w.ctx).pb, cpath.as_ptr(), ff::AVIO_FLAG_WRITE),
                "avio_open",
            )
            .with_context(|| format!("apertura di {}", path.display()))?;
            w.opened = true;

            let mut opts: *mut ff::AVDictionary = ptr::null_mut();
            if !mkv {
                ff::av_dict_set(&mut opts, c"movflags".as_ptr(), c"+faststart".as_ptr(), 0);
            }
            let ret = ff::avformat_write_header(w.ctx, &mut opts);
            ff::av_dict_free(&mut opts);
            check(ret, "avformat_write_header")?;
            w.pkt = ff::av_packet_alloc();
            if w.pkt.is_null() {
                bail!("av_packet_alloc");
            }
            w.last_dts = vec![i64::MIN; (*w.ctx).nb_streams as usize];
        }
        Ok(w)
    }

    /// Scrive un pacchetto (tempi in µs).
    pub fn write(&mut self, p: &Packet) -> Result<()> {
        let nb_streams = self.last_dts.len();
        if p.stream >= nb_streams {
            bail!(
                "pacchetto per lo stream {} ma il file ne ha {nb_streams}",
                p.stream
            );
        }
        // Dal buffer su disco i byte si leggono qui, un pacchetto alla volta.
        let data = p.data.bytes().context("lettura del buffer su disco")?;
        unsafe {
            let pkt = self.pkt;
            let st = *(*self.ctx).streams.add(p.stream);
            let tb = (*st).time_base;
            check(ff::av_new_packet(pkt, data.len() as i32), "av_new_packet")?;
            ptr::copy_nonoverlapping(data.as_ptr(), (*pkt).data, data.len());
            (*pkt).stream_index = p.stream as i32;
            let mut dts = ff::av_rescale_q(p.dts - self.base, US, tb);
            let mut pts = ff::av_rescale_q(p.pts - self.base, US, tb);
            let last = &mut self.last_dts[p.stream];
            if dts <= *last {
                let shift = *last + 1 - dts;
                dts += shift;
                pts += shift;
            }
            pts = pts.max(dts);
            *last = dts;
            (*pkt).pts = pts;
            (*pkt).dts = dts;
            (*pkt).duration = ff::av_rescale_q(p.duration, US, tb);
            if p.keyframe {
                (*pkt).flags |= ff::AV_PKT_FLAG_KEY;
            }
            if self.av1_header_missing
                && p.stream == crate::VIDEO_STREAM
                && let Some(seq) = clipping_core::av1::sequence_header(&data)
            {
                // Il muxer usa questo side data come extradata della traccia.
                let side = ff::av_packet_new_side_data(
                    pkt,
                    ff::AVPacketSideDataType::AV_PKT_DATA_NEW_EXTRADATA,
                    seq.len(),
                );
                if side.is_null() {
                    bail!("av_packet_new_side_data");
                }
                ptr::copy_nonoverlapping(seq.as_ptr(), side, seq.len());
                self.av1_header_missing = false;
            }
            // Prende possesso del contenuto di `pkt` e lo lascia vuoto.
            check(
                ff::av_interleaved_write_frame(self.ctx, pkt),
                "av_interleaved_write_frame",
            )?;
        }
        Ok(())
    }

    /// Chiude il file (indice in testa con `+faststart`).
    pub fn finish(mut self) -> Result<()> {
        unsafe {
            check(ff::av_write_trailer(self.ctx), "av_write_trailer")?;
            check(ff::avio_closep(&mut (*self.ctx).pb), "avio_closep")?;
        }
        self.opened = false;
        self.done = true;
        Ok(())
    }
}

impl Drop for ClipWriter {
    fn drop(&mut self) {
        unsafe {
            if !self.pkt.is_null() {
                ff::av_packet_free(&mut self.pkt);
            }
            if self.opened {
                ff::avio_closep(&mut (*self.ctx).pb);
            }
            if !self.ctx.is_null() {
                ff::avformat_free_context(self.ctx);
            }
        }
        // Solo un file aperto da noi e non finito (mai uno che c'era già).
        if self.opened && !self.done {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

unsafe fn new_stream(ctx: *mut ff::AVFormatContext, extradata: &[u8]) -> Result<*mut ff::AVStream> {
    unsafe {
        let st = ff::avformat_new_stream(ctx, ptr::null());
        if st.is_null() {
            bail!("avformat_new_stream");
        }
        if !extradata.is_empty() {
            let par = &mut *(*st).codecpar;
            let size = extradata.len();
            par.extradata =
                ff::av_mallocz(size + ff::AV_INPUT_BUFFER_PADDING_SIZE as usize) as *mut u8;
            if par.extradata.is_null() {
                bail!("av_mallocz extradata");
            }
            ptr::copy_nonoverlapping(extradata.as_ptr(), par.extradata, size);
            par.extradata_size = size as i32;
        }
        Ok(st)
    }
}

unsafe fn add_video_stream(
    ctx: *mut ff::AVFormatContext,
    v: &VideoParams,
    hvc1: bool,
) -> Result<()> {
    unsafe {
        let st = new_stream(ctx, &v.extradata)?;
        let par = &mut *(*st).codecpar;
        par.codec_type = ff::AVMediaType::AVMEDIA_TYPE_VIDEO;
        par.codec_id = v.codec_id;
        par.width = v.width as i32;
        par.height = v.height as i32;
        if hvc1 && v.codec_id == ff::AVCodecID::AV_CODEC_ID_HEVC {
            par.codec_tag = TAG_HVC1;
        }
        // AV1 (`av01`): tag e `av1C` li sceglie il muxer.
        (*st).time_base = VIDEO_TIME_BASE;
        (*st).avg_frame_rate = ff::AVRational {
            num: v.fps as i32,
            den: 1,
        };
        (*st).disposition = ff::AV_DISPOSITION_DEFAULT;
        Ok(())
    }
}

unsafe fn add_audio_stream(
    ctx: *mut ff::AVFormatContext,
    a: &AudioParams,
    default: bool,
) -> Result<()> {
    unsafe {
        let st = new_stream(ctx, &a.extradata)?;
        let par = &mut *(*st).codecpar;
        par.codec_type = ff::AVMediaType::AVMEDIA_TYPE_AUDIO;
        par.codec_id = a.codec_id;
        par.sample_rate = a.sample_rate as i32;
        ff::av_channel_layout_default(&mut par.ch_layout, a.channels as i32);
        par.frame_size = a.frame_size as i32;
        (*st).time_base = ff::AVRational {
            num: 1,
            den: a.sample_rate as i32,
        };
        (*st).disposition = if default {
            ff::AV_DISPOSITION_DEFAULT
        } else {
            0
        };
        Ok(())
    }
}
