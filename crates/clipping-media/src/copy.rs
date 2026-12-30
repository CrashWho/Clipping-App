//! Copia di una clip senza ricodifica: taglio rapido e cambio di formato.

use std::ffi::CString;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, bail};
use clipping_core::config::Container;
use ffmpeg_sys_next as ff;

use crate::mux::{TAG_HVC1, muxer_name};
use crate::probe::Input;
use crate::{US, check};

/// Errore di [`copy_clip`] quando `cancel` viene alzato.
pub const CANCELLED: &str = "annullato";

/// Copia il video e tutte le tracce audio di `src` in `dst` (formato
/// `container`), un pacchetto alla volta. `range` (µs dall'inizio della clip)
/// ne tiene solo un pezzo: il file parte dal keyframe prima dell'inizio, che
/// serve a decodificare, ma con tempi negativi, e in MP4 e MOV l'edit list li
/// salta. In caso d'errore o con `cancel` alzato `dst` non resta.
pub fn copy_clip(
    src: &Path,
    dst: &Path,
    container: Container,
    range: Option<(i64, i64)>,
    cancel: &AtomicBool,
) -> Result<()> {
    let input = Input::open(src)?;
    // SAFETY: `input` e `out` restano aperti per tutta la copia e i loro
    // stream sono validi finché lo sono i contesti.
    unsafe {
        let mut out = Output::create(dst, container)?;
        let mut tracks: Vec<Option<Track>> = Vec::new();
        let mut has_video = false;
        for &ist in input.streams() {
            let par = &*(*ist).codecpar;
            let cover = (*ist).disposition & ff::AV_DISPOSITION_ATTACHED_PIC != 0;
            let video = par.codec_type == ff::AVMediaType::AVMEDIA_TYPE_VIDEO && !cover;
            let keep =
                (video && !has_video) || par.codec_type == ff::AVMediaType::AVMEDIA_TYPE_AUDIO;
            has_video |= video;
            tracks.push(if keep {
                Some(Track::new(out.add_stream(ist)?, ist, video))
            } else {
                None
            });
        }
        if !has_video {
            bail!("nessuno stream video");
        }
        ff::av_dict_copy(&mut (*out.ctx).metadata, (*input.0).metadata, 0);
        out.open()?;

        // Zero del file nuovo sull'orologio di quello vecchio.
        let first = match (*input.0).start_time {
            ff::AV_NOPTS_VALUE => 0,
            t => t,
        };
        let zero = first + range.map_or(0, |(start, _)| start.max(0));
        let end = range.map(|(_, end)| first + end);
        if range.is_some() && zero > first {
            // Con i B-frame, nei formati con l'indice in dts, si parte un po'
            // prima: il keyframe trovato può mostrarsi dopo l'inizio.
            let by_pts = (*(*input.0).iformat).flags & ff::AVFMT_SEEK_TO_PTS != 0;
            let reordered = tracks.iter().flatten().any(|t| t.delay > 0);
            let at = zero - if reordered && !by_pts { 130_000 } else { 0 };
            check(
                ff::avformat_seek_file(input.0, -1, i64::MIN, at, at, 0),
                "avformat_seek_file",
            )?;
        }

        let pkt = out.pkt;
        loop {
            if cancel.load(Ordering::Acquire) {
                bail!(CANCELLED);
            }
            let r = ff::av_read_frame(input.0, pkt);
            if r == ff::AVERROR_EOF {
                break;
            }
            check(r, "av_read_frame")?;
            let i = (*pkt).stream_index as usize;
            let ready = match tracks.get_mut(i) {
                Some(Some(t)) => t.prepare(&mut *pkt, zero, end),
                _ => false,
            };
            if !ready {
                ff::av_packet_unref(pkt);
                if tracks.iter().flatten().all(|t| t.ended) {
                    break;
                }
                continue;
            }
            // Prende possesso del contenuto di `pkt` e lo lascia vuoto.
            check(
                ff::av_interleaved_write_frame(out.ctx, pkt),
                "av_interleaved_write_frame",
            )?;
        }
        if tracks.iter().flatten().any(|t| t.video && !t.started) {
            bail!("nessun fotogramma nel pezzo scelto");
        }
        out.finish()
    }
}

/// Traccia copiata: tempi e stream di arrivo.
struct Track {
    out: *mut ff::AVStream,
    in_tb: ff::AVRational,
    video: bool,
    /// Fotogrammi di ritardo fra dts e pts (B-frame).
    delay: i32,
    /// Durata di un fotogramma in `in_tb`, 0 se sconosciuta.
    frame: i64,
    started: bool,
    ended: bool,
    last_dts: i64,
}

impl Track {
    unsafe fn new(out: *mut ff::AVStream, ist: *mut ff::AVStream, video: bool) -> Track {
        unsafe {
            let (tb, fr) = ((*ist).time_base, (*ist).avg_frame_rate);
            let frame = if video && fr.num > 0 && fr.den > 0 {
                ff::av_rescale_q(
                    1,
                    ff::AVRational {
                        num: fr.den,
                        den: fr.num,
                    },
                    tb,
                )
            } else {
                0
            };
            Track {
                out,
                in_tb: tb,
                video,
                delay: (*(*ist).codecpar).video_delay,
                frame,
                started: false,
                ended: false,
                last_dts: i64::MIN,
            }
        }
    }

    /// Tempi di `pkt` per il file nuovo. Falso: il pacchetto non serve.
    unsafe fn prepare(&mut self, pkt: &mut ff::AVPacket, zero: i64, end: Option<i64>) -> bool {
        unsafe {
            if self.ended {
                return false;
            }
            // Il video comincia da un keyframe.
            if self.video && !self.started && pkt.flags & ff::AV_PKT_FLAG_KEY == 0 {
                return false;
            }
            if pkt.dts == ff::AV_NOPTS_VALUE {
                if pkt.pts == ff::AV_NOPTS_VALUE {
                    return false;
                }
                pkt.dts = pkt.pts - i64::from(self.delay) * self.frame;
            }
            if pkt.pts == ff::AV_NOPTS_VALUE {
                pkt.pts = pkt.dts;
            }
            if end.is_some_and(|e| ff::av_compare_ts(pkt.dts, self.in_tb, e, US) >= 0) {
                self.ended = true;
                return false;
            }
            let tb = (*self.out).time_base;
            let zero = ff::av_rescale_q(zero, US, tb);
            let mut dts = ff::av_rescale_q(pkt.dts, self.in_tb, tb) - zero;
            let mut pts = ff::av_rescale_q(pkt.pts, self.in_tb, tb) - zero;
            // Il muxer rifiuta dts non crescenti.
            if self.started {
                dts = dts.max(self.last_dts + 1);
            }
            pts = pts.max(dts);
            (pkt.dts, pkt.pts) = (dts, pts);
            pkt.duration = ff::av_rescale_q(pkt.duration, self.in_tb, tb);
            pkt.stream_index = (*self.out).index;
            pkt.pos = -1;
            self.last_dts = dts;
            self.started = true;
            true
        }
    }
}

/// File in scrittura, cancellato se non si arriva a `finish`.
struct Output<'a> {
    ctx: *mut ff::AVFormatContext,
    pkt: *mut ff::AVPacket,
    path: &'a Path,
    faststart: bool,
    opened: bool,
    done: bool,
}

impl Output<'_> {
    unsafe fn create(path: &Path, container: Container) -> Result<Output<'_>> {
        let mut out = Output {
            ctx: ptr::null_mut(),
            pkt: ptr::null_mut(),
            path,
            faststart: container != Container::Mkv,
            opened: false,
            done: false,
        };
        let url = CString::new(path.to_str().context("percorso non UTF-8")?)
            .context("percorso con NUL")?;
        unsafe {
            // Il percorso serve anche al muxer: `+faststart` riapre il file.
            check(
                ff::avformat_alloc_output_context2(
                    &mut out.ctx,
                    ptr::null(),
                    muxer_name(container).as_ptr(),
                    url.as_ptr(),
                ),
                "avformat_alloc_output_context2",
            )?;
            out.pkt = ff::av_packet_alloc();
            if out.pkt.is_null() {
                bail!("av_packet_alloc");
            }
        }
        Ok(out)
    }

    /// Traccia uguale a `ist`, nome e lingua compresi.
    unsafe fn add_stream(&mut self, ist: *mut ff::AVStream) -> Result<*mut ff::AVStream> {
        unsafe {
            let st = ff::avformat_new_stream(self.ctx, ptr::null());
            if st.is_null() {
                bail!("avformat_new_stream");
            }
            check(
                ff::avcodec_parameters_copy((*st).codecpar, (*ist).codecpar),
                "avcodec_parameters_copy",
            )?;
            let par = &mut *(*st).codecpar;
            // Il tipo scritto nel file resta solo se vale anche nel formato
            // nuovo. L'HEVC da un MKV non ce l'ha: `hvc1`, per i lettori Apple.
            let tags = (*(*self.ctx).oformat).codec_tag;
            if tags.is_null() || ff::av_codec_get_id(tags, par.codec_tag) != par.codec_id {
                let hevc = par.codec_id == ff::AVCodecID::AV_CODEC_ID_HEVC;
                par.codec_tag = if hevc && self.faststart { TAG_HVC1 } else { 0 };
            }
            (*st).time_base = (*ist).time_base;
            (*st).avg_frame_rate = (*ist).avg_frame_rate;
            (*st).r_frame_rate = (*ist).r_frame_rate;
            (*st).sample_aspect_ratio = (*ist).sample_aspect_ratio;
            (*st).disposition = (*ist).disposition;
            ff::av_dict_copy(&mut (*st).metadata, (*ist).metadata, 0);
            Ok(st)
        }
    }

    unsafe fn open(&mut self) -> Result<()> {
        unsafe {
            // I tempi negativi restano: li salta l'edit list.
            (*self.ctx).avoid_negative_ts = if self.faststart { 0 } else { -1 };
            check(
                ff::avio_open(&mut (*self.ctx).pb, (*self.ctx).url, ff::AVIO_FLAG_WRITE),
                "avio_open",
            )
            .with_context(|| format!("apertura di {}", self.path.display()))?;
            self.opened = true;
            let mut opts: *mut ff::AVDictionary = ptr::null_mut();
            if self.faststart {
                ff::av_dict_set(&mut opts, c"movflags".as_ptr(), c"+faststart".as_ptr(), 0);
            }
            let ret = ff::avformat_write_header(self.ctx, &mut opts);
            ff::av_dict_free(&mut opts);
            check(ret, "avformat_write_header")?;
        }
        Ok(())
    }

    unsafe fn finish(mut self) -> Result<()> {
        unsafe {
            check(ff::av_write_trailer(self.ctx), "av_write_trailer")?;
            // Il contesto è chiuso anche se l'ultima scrittura fallisce.
            check(ff::avio_closep(&mut (*self.ctx).pb), "avio_closep")?;
        }
        self.done = true;
        Ok(())
    }
}

impl Drop for Output<'_> {
    fn drop(&mut self) {
        // SAFETY: puntatori nulli o allocati da `create`/`open`; `avio_closep`
        // accetta un `pb` già nullo.
        unsafe {
            ff::av_packet_free(&mut self.pkt);
            if self.opened {
                ff::avio_closep(&mut (*self.ctx).pb);
            }
            if !self.ctx.is_null() {
                ff::avformat_free_context(self.ctx);
            }
        }
        if self.opened && !self.done {
            let _ = std::fs::remove_file(self.path);
        }
    }
}
