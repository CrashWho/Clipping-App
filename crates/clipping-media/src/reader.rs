//! Lettore di clip per player ed editor: video in BGRA (decodifica hardware
//! D3D11VA quando c'è, conversione e scala su GPU; su Linux VAAPI e
//! conversione con swscale) e audio in PCM float
//! stereo 48 kHz, una traccia per stream.
//!
//! I tempi sono in µs dall'inizio del file (origine comune a tutti gli
//! stream, così audio e video restano allineati).

use std::collections::VecDeque;
use std::ffi::{CStr, CString, c_void};
use std::path::Path;
use std::ptr;

use anyhow::{Result, bail};
use ffmpeg_sys_next as ff;

#[cfg(windows)]
use crate::gpu_out::GpuOut;
use crate::{EAGAIN, US, check};

/// Device e formato della decodifica hardware della piattaforma.
#[cfg(windows)]
const HW_DEVICE: ff::AVHWDeviceType = ff::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA;
#[cfg(windows)]
const HW_PIX_FMT: ff::AVPixelFormat = ff::AVPixelFormat::AV_PIX_FMT_D3D11;
#[cfg(not(windows))]
const HW_DEVICE: ff::AVHWDeviceType = ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI;
#[cfg(not(windows))]
const HW_PIX_FMT: ff::AVPixelFormat = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;

/// Su Linux non si chiede al driver se decodifica AV1: dav1d su CPU
/// (multithread) va sempre, il decoder nativo senza VAAPI no.
#[cfg(not(windows))]
unsafe fn gpu_decodes_av1(_dev: *mut ff::AVBufferRef) -> bool {
    false
}

/// Frequenza dell'audio in uscita.
pub const OUT_RATE: i32 = 48_000;

/// Frame di `grab` che possono aspettare `collect`.
const MAX_GRABBED: usize = 3;

/// Un campione letto dal file.
pub enum Sample {
    /// Frame BGRA top-down, stride `width * 4`, alpha 255.
    Video { pts_us: i64, bgra: Vec<u8> },
    /// PCM float stereo interleaved a 48 kHz; `stream` conta solo le tracce audio.
    Audio {
        stream: usize,
        pts_us: i64,
        pcm: Vec<f32>,
    },
}

struct VideoDec {
    index: usize,
    ctx: *mut ff::AVCodecContext,
    tb: ff::AVRational,
    frame_us: i64,
    #[cfg(windows)]
    gpu: Option<GpuOut>,
    /// Il percorso GPU ha fallito una volta: da lì solo software.
    #[cfg_attr(not(windows), allow(dead_code))]
    gpu_broken: bool,
    sws: *mut ff::SwsContext,
    sws_key: (i32, i32, i32, ff::AVColorSpace, ff::AVColorRange),
    sw_frame: *mut ff::AVFrame,
}

struct AudioDec {
    index: usize,
    /// Posizione fra le tracce audio del file (0 = prima traccia audio).
    number: usize,
    ctx: *mut ff::AVCodecContext,
    tb: ff::AVRational,
    swr: *mut ff::SwrContext,
    /// Dove finisce l'ultimo frame: inizio del tratto continuo (µs) e
    /// campioni da lì.
    run: Option<(i64, i64)>,
}

impl AudioDec {
    /// Tempo vero di un frame. L'MKV scrive i tempi al millesimo: presi così
    /// i frame si accavallano o lasciano buchi di qualche campione, e l'audio
    /// gracchia. Se il tempo torna, a meno dell'arrotondamento, si va avanti
    /// contando i campioni.
    fn steady(&mut self, pts_us: i64, samples: i64, rate: i64) -> i64 {
        if self.tb.den > 1000 {
            return pts_us;
        }
        let (from, count) = match self.run {
            Some((from, n)) if (from + n * 1_000_000 / rate - pts_us).abs() <= 2_000 => (from, n),
            _ => (pts_us, 0),
        };
        self.run = Some((from, count + samples));
        from + count * 1_000_000 / rate
    }
}

pub struct Reader {
    fmt: *mut ff::AVFormatContext,
    video: Option<VideoDec>,
    audio: Vec<AudioDec>,
    hw_device: *mut ff::AVBufferRef,
    pkt: *mut ff::AVPacket,
    frame: *mut ff::AVFrame,
    /// Origine dei tempi (start_time del contenitore) in µs.
    origin_us: i64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub duration_us: i64,
    pub audio_streams: usize,
    audio_on: bool,
    video_on: bool,
    /// Dopo un seek: campioni prima di questo tempo scartati.
    skip_before: i64,
    pending: VecDeque<Sample>,
    /// `Some` dentro `grab`: qui i frame aspettano `collect`. Senza pixel se
    /// li ha ancora la GPU.
    grabbed: VecDeque<(i64, Option<Vec<u8>>)>,
    grabbing: bool,
    eof: bool,
    drained: bool,
}

// SAFETY: tutte le risorse FFmpeg e D3D11 sono possedute in esclusiva dal
// Reader e usate da un solo thread alla volta; il contesto D3D11 condiviso con
// il decoder è protetto dal lock di FFmpeg.
unsafe impl Send for Reader {}

/// Decoder AV1: quello nativo di FFmpeg quando la GPU decodifica AV1
/// (D3D11VA; senza hardware il nativo non decodifica nulla), altrimenti
/// dav1d su CPU.
unsafe fn av1_decoder(gpu: bool) -> *const ff::AVCodec {
    unsafe {
        let by_name = |n: &CStr| ff::avcodec_find_decoder_by_name(n.as_ptr());
        let d = if gpu {
            by_name(c"av1")
        } else {
            by_name(c"libdav1d")
        };
        if d.is_null() {
            ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_AV1)
        } else {
            d
        }
    }
}

/// Il decoder sa usare il device hardware della piattaforma.
unsafe fn has_hw_config(codec: *const ff::AVCodec) -> bool {
    unsafe {
        for i in 0.. {
            let c = ff::avcodec_get_hw_config(codec, i);
            if c.is_null() {
                return false;
            }
            if (*c).device_type == HW_DEVICE
                && (*c).methods & ff::AV_CODEC_HW_CONFIG_METHOD_HW_DEVICE_CTX as i32 != 0
            {
                return true;
            }
        }
        false
    }
}

/// La GPU del device D3D11VA `dev` decodifica AV1 (profilo Main, NV12).
#[cfg(windows)]
unsafe fn gpu_decodes_av1(dev: *mut ff::AVBufferRef) -> bool {
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0, ID3D11VideoDevice,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
    use windows::core::Interface;
    unsafe {
        let hw = (*dev).data as *const ff::AVHWDeviceContext;
        let d3d = (*hw).hwctx as *const crate::video_enc::AVD3D11VADeviceContext;
        let raw = (*d3d).video_device;
        let Some(vd) = ID3D11VideoDevice::from_raw_borrowed(&raw) else {
            return false;
        };
        let profile = D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0;
        let listed = (0..vd.GetVideoDecoderProfileCount())
            .any(|i| vd.GetVideoDecoderProfile(i).is_ok_and(|g| g == profile));
        listed
            && vd
                .CheckVideoDecoderFormat(&profile, DXGI_FORMAT_NV12)
                .is_ok_and(|b| b.as_bool())
    }
}

/// Sceglie D3D11 (VAAPI su Linux) se il decoder lo offre, altrimenti il primo formato software.
unsafe extern "C" fn pick_format(
    _ctx: *mut ff::AVCodecContext,
    fmts: *const ff::AVPixelFormat,
) -> ff::AVPixelFormat {
    unsafe {
        let mut p = fmts;
        while *p != ff::AVPixelFormat::AV_PIX_FMT_NONE {
            if *p == HW_PIX_FMT {
                return *p;
            }
            p = p.add(1);
        }
        // Nessun hwaccel: il primo non hardware.
        let mut p = fmts;
        while *p != ff::AVPixelFormat::AV_PIX_FMT_NONE {
            let d = ff::av_pix_fmt_desc_get(*p);
            if !d.is_null() && (*d).flags & ff::AV_PIX_FMT_FLAG_HWACCEL as u64 == 0 {
                return *p;
            }
            p = p.add(1);
        }
        *fmts
    }
}

fn even(v: u32) -> u32 {
    (v / 2 * 2).max(2)
}

/// Quali tracce audio decodificare.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioPick {
    All,
    /// Solo la traccia audio numero `n` (0 = la prima); niente se non c'è.
    Only(usize),
    None,
}

// I tipi delle costanti FFmpeg cambiano tra target: i cast restano espliciti.
#[allow(clippy::unnecessary_cast)]
impl Reader {
    /// Apre `path`. Con `max_width` il video esce ridotto a quella larghezza
    /// (altezza proporzionale, pari) se è più largo.
    pub fn open(path: &Path, max_width: Option<u32>) -> Result<Reader> {
        Self::open_with(path, max_width, true, AudioPick::All)
    }

    /// Come `open`, ma senza `video` non crea né decoder né device D3D11 e
    /// apre solo le tracce audio scelte (RAM: le altre non si toccano).
    /// `audio_streams` conta comunque tutte le tracce audio del file.
    pub fn open_with(
        path: &Path,
        max_width: Option<u32>,
        video: bool,
        audio: AudioPick,
    ) -> Result<Reader> {
        let c = CString::new(path.to_string_lossy().as_bytes())?;
        let mut r = Reader {
            fmt: ptr::null_mut(),
            video: None,
            audio: Vec::new(),
            hw_device: ptr::null_mut(),
            // SAFETY: allocazioni semplici, controllate sotto.
            pkt: unsafe { ff::av_packet_alloc() },
            frame: unsafe { ff::av_frame_alloc() },
            origin_us: 0,
            width: 0,
            height: 0,
            fps: 0,
            duration_us: 0,
            audio_streams: 0,
            audio_on: true,
            video_on: true,
            skip_before: 0,
            pending: VecDeque::new(),
            grabbed: VecDeque::new(),
            grabbing: false,
            eof: false,
            drained: false,
        };
        if r.pkt.is_null() || r.frame.is_null() {
            bail!("allocazione FFmpeg");
        }
        // SAFETY: percorso NUL-terminato; ogni risorsa finisce nel Reader e
        // viene liberata dal Drop anche in caso di errore.
        unsafe {
            check(
                ff::avformat_open_input(&mut r.fmt, c.as_ptr(), ptr::null(), ptr::null_mut()),
                "avformat_open_input",
            )?;
            check(
                ff::avformat_find_stream_info(r.fmt, ptr::null_mut()),
                "avformat_find_stream_info",
            )?;
            let f = &*r.fmt;
            r.origin_us = if f.start_time == ff::AV_NOPTS_VALUE {
                0
            } else {
                f.start_time
            };
            r.duration_us = f.duration.max(0);
            let streams = std::slice::from_raw_parts(f.streams, f.nb_streams as usize);
            let mut number = 0usize;
            for (i, &s) in streams.iter().enumerate() {
                let par = (*s).codecpar;
                match (*par).codec_type {
                    ff::AVMediaType::AVMEDIA_TYPE_VIDEO if video && r.video.is_none() => {
                        // Copertine degli MP3: non sono video.
                        if (*s).disposition & ff::AV_DISPOSITION_ATTACHED_PIC as i32 != 0 {
                            continue;
                        }
                        r.video = Some(r.open_video(i, s, max_width)?);
                    }
                    ff::AVMediaType::AVMEDIA_TYPE_AUDIO => {
                        let n = number;
                        number += 1;
                        let want = match audio {
                            AudioPick::All => true,
                            AudioPick::Only(k) => k == n,
                            AudioPick::None => false,
                        };
                        if want {
                            let mut a = open_audio(i, s)?;
                            a.number = n;
                            r.audio.push(a);
                        }
                    }
                    _ => {}
                }
            }
            r.audio_streams = number;
            if r.video.is_none() && r.audio.is_empty() && (video || audio != AudioPick::None) {
                bail!("nessuna traccia audio o video");
            }
            // Gli stream non usati non si leggono nemmeno.
            for (i, &s) in streams.iter().enumerate() {
                let used = r.video.as_ref().is_some_and(|v| v.index == i)
                    || r.audio.iter().any(|a| a.index == i);
                if !used {
                    (*s).discard = ff::AVDiscard::AVDISCARD_ALL;
                }
            }
        }
        Ok(r)
    }

    unsafe fn open_video(
        &mut self,
        index: usize,
        s: *mut ff::AVStream,
        max_width: Option<u32>,
    ) -> Result<VideoDec> {
        unsafe {
            let par = (*s).codecpar;
            let mut dev: *mut ff::AVBufferRef = ptr::null_mut();
            let hw =
                ff::av_hwdevice_ctx_create(&mut dev, HW_DEVICE, ptr::null(), ptr::null_mut(), 0)
                    >= 0;
            let codec = if (*par).codec_id == ff::AVCodecID::AV_CODEC_ID_AV1 {
                av1_decoder(hw && gpu_decodes_av1(dev))
            } else {
                ff::avcodec_find_decoder((*par).codec_id)
            };
            // dav1d (solo CPU) con un thread non regge 1080p60: thread automatici.
            let dav1d = !codec.is_null() && CStr::from_ptr((*codec).name) == c"libdav1d";
            let single_thread = hw && !dav1d;
            // Device tenuto solo se il decoder lo usa.
            let hw = hw && !codec.is_null() && has_hw_config(codec);
            if hw {
                self.hw_device = dev;
            } else {
                ff::av_buffer_unref(&mut dev);
            }
            if codec.is_null() {
                bail!("decoder video assente");
            }
            let mut v = VideoDec {
                index,
                ctx: ff::avcodec_alloc_context3(codec),
                tb: (*s).time_base,
                frame_us: 0,
                #[cfg(windows)]
                gpu: None,
                gpu_broken: false,
                sws: ptr::null_mut(),
                sws_key: (
                    0,
                    0,
                    -1,
                    ff::AVColorSpace::AVCOL_SPC_UNSPECIFIED,
                    ff::AVColorRange::AVCOL_RANGE_UNSPECIFIED,
                ),
                sw_frame: ff::av_frame_alloc(),
            };
            if v.ctx.is_null() || v.sw_frame.is_null() {
                bail!("allocazione decoder video");
            }
            check(
                ff::avcodec_parameters_to_context(v.ctx, par),
                "avcodec_parameters_to_context",
            )?;
            if hw {
                (*v.ctx).hw_device_ctx = ff::av_buffer_ref(self.hw_device);
                (*v.ctx).get_format = Some(pick_format);
            }
            // In hardware i thread di frame non servono: ognuno terrebbe
            // superfici e frame propri (centinaia di MB con 3 video).
            (*v.ctx).thread_count = if single_thread { 1 } else { 0 };
            let ret = ff::avcodec_open2(v.ctx, codec, ptr::null_mut());
            if ret < 0 {
                let mut ctx = v.ctx;
                ff::avcodec_free_context(&mut ctx);
                ff::av_frame_free(&mut v.sw_frame);
                check(ret, "avcodec_open2 decoder video")?;
            }
            let (w, h) = ((*par).width.max(2) as u32, (*par).height.max(2) as u32);
            let (ow, oh) = match max_width {
                Some(m) if w > m => (even(m), even((h as u64 * m as u64 / w as u64) as u32)),
                _ => (even(w), even(h)),
            };
            self.width = ow;
            self.height = oh;
            let rate = (*s).avg_frame_rate;
            self.fps = if rate.num > 0 && rate.den > 0 {
                ((rate.num as f64 / rate.den as f64).round() as u32).max(1)
            } else {
                30
            };
            v.frame_us = 1_000_000 / self.fps as i64;
            Ok(v)
        }
    }

    /// Spegne o riaccende la lettura dell'audio.
    pub fn set_audio(&mut self, on: bool) {
        self.audio_on = on;
        // SAFETY: fmt aperto; gli indici vengono dagli stream del file.
        unsafe {
            let f = &*self.fmt;
            let streams = std::slice::from_raw_parts(f.streams, f.nb_streams as usize);
            for a in &self.audio {
                (*streams[a.index]).discard = if on {
                    ff::AVDiscard::AVDISCARD_DEFAULT
                } else {
                    ff::AVDiscard::AVDISCARD_ALL
                };
            }
        }
        self.pending
            .retain(|s| on || matches!(s, Sample::Video { .. }));
    }

    /// Spegne o riaccende la decodifica del video (sorgenti solo audio
    /// dell'editor).
    pub fn set_video(&mut self, on: bool) {
        self.video_on = on;
        if let Some(v) = &self.video {
            // SAFETY: fmt aperto; l'indice viene dagli stream del file.
            unsafe {
                let f = &*self.fmt;
                let s = *f.streams.add(v.index);
                (*s).discard = if on {
                    ff::AVDiscard::AVDISCARD_DEFAULT
                } else {
                    ff::AVDiscard::AVDISCARD_ALL
                };
            }
        }
        self.pending
            .retain(|s| on || matches!(s, Sample::Audio { .. }));
    }

    /// Vero se il video si sta decodificando sulla GPU (dopo il primo frame).
    pub fn hw_decoding(&self) -> bool {
        self.video
            .as_ref()
            .is_some_and(|v| unsafe { !(*v.ctx).hw_frames_ctx.is_null() })
    }

    /// Come `seek` ma in avanti e senza saltare: i frame che finiscono prima
    /// di `us` si decodificano e basta, senza convertirli.
    pub fn skip_to(&mut self, us: i64) {
        self.skip_before = self.skip_before.max(us);
    }

    /// Salta a `us`: il primo video restituito è quello che copre `us`.
    pub fn seek(&mut self, us: i64) -> Result<()> {
        let us = us.max(0);
        // SAFETY: contesti aperti.
        unsafe {
            let ret = ff::av_seek_frame(
                self.fmt,
                -1,
                us + self.origin_us,
                ff::AVSEEK_FLAG_BACKWARD as i32,
            );
            if ret < 0 {
                // Alcuni file non hanno indice: si riparte dall'inizio.
                check(
                    ff::avformat_seek_file(
                        self.fmt,
                        -1,
                        i64::MIN,
                        self.origin_us,
                        self.origin_us,
                        0,
                    ),
                    "seek",
                )?;
            }
            if let Some(v) = &self.video {
                ff::avcodec_flush_buffers(v.ctx);
            }
            for a in &mut self.audio {
                ff::avcodec_flush_buffers(a.ctx);
                a.run = None;
                // Il resampler tiene qualche campione: si butta.
                ff::swr_init(a.swr);
            }
        }
        self.pending.clear();
        self.forget_grabbed();
        self.skip_before = us;
        self.eof = false;
        self.drained = false;
        Ok(())
    }

    /// Avanti fino al frame che copre `us`, senza aspettare che la GPU l'abbia
    /// convertito: lo dà `collect`, e intanto si può chiedere il prossimo.
    /// `false` se il file è finito prima. Per i lettori senza audio.
    pub fn grab(&mut self, us: i64) -> Result<bool> {
        self.skip_to(us);
        while self.grabbed.len() >= MAX_GRABBED {
            self.collect();
        }
        self.grabbing = true;
        let had = self.grabbed.len();
        // Prima quelli che il decoder ha già: `receive_video` si ferma al primo
        // buono, e un pacchetto nuovo a decoder pieno andrebbe perso.
        // SAFETY: contesti aperti; pkt e frame allocati.
        let mut r = unsafe { self.receive_video() };
        while self.grabbed.len() == had && !self.drained && r.is_ok() {
            // SAFETY: contesti aperti; pkt e frame allocati.
            r = unsafe { self.step() };
        }
        self.grabbing = false;
        r.map(|()| self.grabbed.len() > had)
    }

    /// Il più vecchio dei frame presi con `grab` ha già i pixel in RAM.
    pub fn ready(&self) -> bool {
        self.grabbed.front().is_some_and(|(_, b)| b.is_some())
    }

    /// Il più vecchio dei frame presi con `grab`: tempo e pixel.
    pub fn collect(&mut self) -> Option<(i64, Vec<u8>)> {
        let (pts, bgra) = self.grabbed.pop_front()?;
        if let Some(b) = bgra {
            return Some((pts, b));
        }
        #[cfg(windows)]
        if let Some(v) = self.video.as_mut()
            && let Some(g) = v.gpu.as_mut()
        {
            match g.collect() {
                Ok(b) => return Some((pts, b)),
                Err(_) => {
                    v.gpu = None;
                    v.gpu_broken = true;
                }
            }
        }
        None
    }

    fn forget_grabbed(&mut self) {
        self.grabbed.clear();
        #[cfg(windows)]
        if let Some(g) = self.video.as_mut().and_then(|v| v.gpu.as_mut()) {
            g.forget();
        }
    }

    /// Prossimo campione in ordine di lettura; `None` a fine file.
    pub fn read(&mut self) -> Result<Option<Sample>> {
        loop {
            if let Some(s) = self.pending.pop_front() {
                return Ok(Some(s));
            }
            if self.drained {
                return Ok(None);
            }
            // SAFETY: contesti aperti; pkt e frame allocati.
            unsafe { self.step()? };
        }
    }

    unsafe fn step(&mut self) -> Result<()> {
        unsafe {
            if self.eof {
                // Svuota i decoder e chiude.
                if let Some(v) = self.video.as_ref().filter(|_| self.video_on) {
                    ff::avcodec_send_packet(v.ctx, ptr::null());
                    self.receive_video()?;
                }
                if self.audio_on {
                    for i in 0..self.audio.len() {
                        ff::avcodec_send_packet(self.audio[i].ctx, ptr::null());
                        self.receive_audio(i)?;
                    }
                }
                self.drained = true;
                return Ok(());
            }
            let r = ff::av_read_frame(self.fmt, self.pkt);
            if r < 0 {
                // Fine file, o errore di lettura a metà: lo trattiamo come fine.
                self.eof = true;
                return Ok(());
            }
            let idx = (*self.pkt).stream_index as usize;
            if self.video_on && self.video.as_ref().is_some_and(|v| v.index == idx) {
                let ctx = self
                    .video
                    .as_ref()
                    .map(|v| v.ctx)
                    .unwrap_or(ptr::null_mut());
                let ret = ff::avcodec_send_packet(ctx, self.pkt);
                ff::av_packet_unref(self.pkt);
                if ret < 0 && ret != ff::AVERROR(EAGAIN) {
                    // Pacchetto rovinato: si va avanti.
                    return Ok(());
                }
                self.receive_video()?;
            } else if let Some(i) = self.audio.iter().position(|a| a.index == idx) {
                if self.audio_on {
                    let ret = ff::avcodec_send_packet(self.audio[i].ctx, self.pkt);
                    ff::av_packet_unref(self.pkt);
                    if ret >= 0 {
                        self.receive_audio(i)?;
                    }
                } else {
                    ff::av_packet_unref(self.pkt);
                }
            } else {
                ff::av_packet_unref(self.pkt);
            }
            Ok(())
        }
    }

    unsafe fn receive_video(&mut self) -> Result<()> {
        unsafe {
            let (w, h) = (self.width, self.height);
            loop {
                let Some(v) = self.video.as_mut() else {
                    return Ok(());
                };
                let ret = ff::avcodec_receive_frame(v.ctx, self.frame);
                if ret == ff::AVERROR(EAGAIN) || ret == ff::AVERROR_EOF {
                    return Ok(());
                }
                if ret < 0 {
                    // Frame non decodificabile: si salta.
                    return Ok(());
                }
                let ts = (*self.frame).best_effort_timestamp;
                let pts_us = if ts == ff::AV_NOPTS_VALUE {
                    self.skip_before
                } else {
                    ff::av_rescale_q(ts, v.tb, US) - self.origin_us
                };
                // Prima del punto di seek: niente conversione (costa).
                if pts_us + v.frame_us / 2 < self.skip_before {
                    ff::av_frame_unref(self.frame);
                    continue;
                }
                #[cfg(windows)]
                if self.grabbing
                    && let Some(g) = gpu_out(v, self.frame, w, h, self.hw_device)
                {
                    let r = g.submit(self.frame);
                    ff::av_frame_unref(self.frame);
                    match r {
                        Ok(()) => {
                            self.grabbed.push_back((pts_us, None));
                            return Ok(());
                        }
                        Err(_) => {
                            // Quelli in corso si perdono, `collect` dà `None`.
                            v.gpu = None;
                            v.gpu_broken = true;
                        }
                    }
                    continue;
                }
                let bgra = convert_video(v, self.frame, w, h, self.hw_device);
                ff::av_frame_unref(self.frame);
                if self.grabbing {
                    self.grabbed.push_back((pts_us, bgra));
                    return Ok(());
                } else if let Some(bgra) = bgra {
                    self.pending.push_back(Sample::Video { pts_us, bgra });
                }
            }
        }
    }

    unsafe fn receive_audio(&mut self, i: usize) -> Result<()> {
        unsafe {
            loop {
                let a = &mut self.audio[i];
                let ret = ff::avcodec_receive_frame(a.ctx, self.frame);
                if ret == ff::AVERROR(EAGAIN) || ret == ff::AVERROR_EOF || ret < 0 {
                    return Ok(());
                }
                let f = &*self.frame;
                let ts = f.best_effort_timestamp;
                let pts_us = if ts == ff::AV_NOPTS_VALUE {
                    self.skip_before
                } else {
                    ff::av_rescale_q(ts, a.tb, US) - self.origin_us
                };
                let rate = f.sample_rate.max(1) as i64;
                let pts_us = a.steady(pts_us, f.nb_samples as i64, rate);
                let end_us = pts_us + f.nb_samples as i64 * 1_000_000 / rate;
                if end_us <= self.skip_before {
                    ff::av_frame_unref(self.frame);
                    continue;
                }
                let out_max = ff::swr_get_out_samples(a.swr, f.nb_samples).max(0) as usize;
                let mut pcm = vec![0f32; out_max * 2];
                let out_ptr = pcm.as_mut_ptr() as *mut u8;
                let n = ff::swr_convert(
                    a.swr,
                    &out_ptr,
                    out_max as i32,
                    f.extended_data as *const *const u8,
                    f.nb_samples,
                );
                ff::av_frame_unref(self.frame);
                if n <= 0 {
                    continue;
                }
                pcm.truncate(n as usize * 2);
                // Frame a cavallo del punto di seek: si tagliano i campioni prima.
                let (mut pts, mut pcm) = (pts_us, pcm);
                if pts < self.skip_before {
                    let cut = ((self.skip_before - pts) * OUT_RATE as i64 / 1_000_000) as usize;
                    let cut = (cut * 2).min(pcm.len());
                    pcm.drain(..cut);
                    pts = self.skip_before;
                }
                if !pcm.is_empty() {
                    self.pending.push_back(Sample::Audio {
                        stream: self.audio[i].number,
                        pts_us: pts,
                        pcm,
                    });
                }
            }
        }
    }
}

/// Il convertitore su GPU, se `frame` sta lì e non ha già fallito.
#[cfg(windows)]
unsafe fn gpu_out(
    v: &mut VideoDec,
    frame: *const ff::AVFrame,
    w: u32,
    h: u32,
    hw_device: *mut ff::AVBufferRef,
) -> Option<&mut GpuOut> {
    // SAFETY: frame valido per il chiamante.
    if v.gpu_broken || unsafe { (*frame).format } != HW_PIX_FMT as i32 {
        return None;
    }
    if v.gpu.is_none() {
        match GpuOut::new(hw_device, w, h) {
            Ok(g) => v.gpu = Some(g),
            Err(_) => v.gpu_broken = true,
        }
    }
    v.gpu.as_mut()
}

/// Frame decodificato → BGRA `w`×`h`. GPU se il frame è D3D11, altrimenti
/// swscale. `None` se la conversione fallisce (il frame si salta).
unsafe fn convert_video(
    v: &mut VideoDec,
    frame: *mut ff::AVFrame,
    w: u32,
    h: u32,
    hw_device: *mut ff::AVBufferRef,
) -> Option<Vec<u8>> {
    unsafe {
        let mut src = frame;
        #[cfg(not(windows))]
        let _ = hw_device;
        if (*frame).format == HW_PIX_FMT as i32 {
            #[cfg(windows)]
            if let Some(g) = gpu_out(v, frame, w, h, hw_device) {
                match g.convert(frame) {
                    Ok(b) => return Some(b),
                    Err(_) => {
                        v.gpu = None;
                        v.gpu_broken = true;
                    }
                }
            }
            // Ripiego: copia in RAM e conversione software.
            ff::av_frame_unref(v.sw_frame);
            if ff::av_hwframe_transfer_data(v.sw_frame, frame, 0) < 0 {
                return None;
            }
            src = v.sw_frame;
        }
        let r = sws_bgra(v, src, w, h);
        if src == v.sw_frame {
            ff::av_frame_unref(v.sw_frame);
        }
        r
    }
}

unsafe fn sws_bgra(v: &mut VideoDec, src: *mut ff::AVFrame, w: u32, h: u32) -> Option<Vec<u8>> {
    unsafe {
        let f = &*src;
        let key = (f.width, f.height, f.format, f.colorspace, f.color_range);
        if v.sws.is_null() || v.sws_key != key {
            if !v.sws.is_null() {
                ff::sws_freeContext(v.sws);
            }
            v.sws = ff::sws_getContext(
                f.width,
                f.height,
                std::mem::transmute::<i32, ff::AVPixelFormat>(f.format),
                w as i32,
                h as i32,
                ff::AVPixelFormat::AV_PIX_FMT_BGRA,
                ff::SwsFlags::SWS_BILINEAR as i32,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null(),
            );
            v.sws_key = key;
            if v.sws.is_null() {
                return None;
            }
            crate::set_sws_colors(v.sws, f, ff::SWS_CS_ITU709);
        }
        let stride = (w * 4) as i32;
        let mut out = vec![0u8; (w * h * 4) as usize];
        let dst = [
            out.as_mut_ptr(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
        ];
        let dst_stride = [stride, 0, 0, 0];
        ff::sws_scale(
            v.sws,
            f.data.as_ptr() as *const *const u8,
            f.linesize.as_ptr(),
            0,
            f.height,
            dst.as_ptr(),
            dst_stride.as_ptr(),
        );
        // Da sorgenti senza alfa swscale scrive già 255: il giro su tutti i
        // pixel (2 milioni a 1080p, per frame) serve solo per quelle con
        // alfa (es. PNG o video trasparenti), che si mostrano opache.
        let desc = ff::av_pix_fmt_desc_get(std::mem::transmute::<i32, ff::AVPixelFormat>(f.format));
        let has_alpha = desc.is_null() || (*desc).flags & ff::AV_PIX_FMT_FLAG_ALPHA as u64 != 0;
        if has_alpha {
            for px in out.chunks_exact_mut(4) {
                px[3] = 255;
            }
        }
        Some(out)
    }
}

unsafe fn open_audio(index: usize, s: *mut ff::AVStream) -> Result<AudioDec> {
    unsafe {
        let par = (*s).codecpar;
        let codec = ff::avcodec_find_decoder((*par).codec_id);
        if codec.is_null() {
            bail!("decoder audio assente");
        }
        let mut a = AudioDec {
            index,
            number: 0,
            ctx: ff::avcodec_alloc_context3(codec),
            tb: (*s).time_base,
            swr: ptr::null_mut(),
            run: None,
        };
        if a.ctx.is_null() {
            bail!("allocazione decoder audio");
        }
        let fail = |a: &mut AudioDec, e: anyhow::Error| {
            ff::avcodec_free_context(&mut a.ctx);
            ff::swr_free(&mut a.swr);
            e
        };
        if let Err(e) = check(
            ff::avcodec_parameters_to_context(a.ctx, par),
            "avcodec_parameters_to_context audio",
        )
        .and_then(|_| {
            check(
                ff::avcodec_open2(a.ctx, codec, ptr::null_mut()),
                "avcodec_open2 audio",
            )
        }) {
            return Err(fail(&mut a, e));
        }
        let mut out_layout: ff::AVChannelLayout = std::mem::zeroed();
        ff::av_channel_layout_default(&mut out_layout, 2);
        let mut in_layout: ff::AVChannelLayout = std::mem::zeroed();
        if ff::av_channel_layout_copy(&mut in_layout, &(*a.ctx).ch_layout) < 0
            || in_layout.nb_channels <= 0
        {
            ff::av_channel_layout_default(&mut in_layout, (*a.ctx).ch_layout.nb_channels.max(1));
        }
        let ret = ff::swr_alloc_set_opts2(
            &mut a.swr,
            &out_layout,
            ff::AVSampleFormat::AV_SAMPLE_FMT_FLT,
            OUT_RATE,
            &in_layout,
            (*a.ctx).sample_fmt,
            (*a.ctx).sample_rate,
            0,
            ptr::null_mut::<c_void>(),
        );
        ff::av_channel_layout_uninit(&mut in_layout);
        ff::av_channel_layout_uninit(&mut out_layout);
        if let Err(e) =
            check(ret, "swr_alloc_set_opts2").and_then(|_| check(ff::swr_init(a.swr), "swr_init"))
        {
            return Err(fail(&mut a, e));
        }
        Ok(a)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        // SAFETY: ogni puntatore è nullo o allocato dalla funzione corrispondente.
        unsafe {
            if let Some(mut v) = self.video.take() {
                #[cfg(windows)]
                {
                    v.gpu = None;
                }
                ff::avcodec_free_context(&mut v.ctx);
                ff::av_frame_free(&mut v.sw_frame);
                if !v.sws.is_null() {
                    ff::sws_freeContext(v.sws);
                }
            }
            for mut a in self.audio.drain(..) {
                ff::avcodec_free_context(&mut a.ctx);
                ff::swr_free(&mut a.swr);
            }
            ff::av_buffer_unref(&mut self.hw_device);
            ff::av_packet_free(&mut self.pkt);
            ff::av_frame_free(&mut self.frame);
            if !self.fmt.is_null() {
                ff::avformat_close_input(&mut self.fmt);
            }
        }
    }
}
