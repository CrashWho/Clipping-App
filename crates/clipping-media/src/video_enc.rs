//! Encoder video hardware (AMF, QSV, NVENC) alimentato da texture D3D11.
//!
//! L'`AVHWDeviceContext` D3D11VA avvolge lo stesso `ID3D11Device` della
//! cattura: il frame BGRA viene convertito in NV12 dentro una texture del pool
//! di FFmpeg e passato all'encoder senza copie in RAM. QSV vuole frame
//! `AV_PIX_FMT_QSV`: il pool è QSV (derivato dal device D3D11) e ogni frame
//! viene mappato a D3D11 per la conversione.

use std::ffi::{CString, c_void};
use std::ptr;
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use clipping_capture::Frame;
use clipping_core::config::{Codec, EncoderDevice};
use clipping_core::media_math::{CPU_ENCODERS, GpuVendor, encoder_order_for};
use clipping_core::ring::Packet;
use ffmpeg_sys_next as ff;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1,
};
use windows::core::Interface;

use crate::convert::Converter;
use crate::{VIDEO_STREAM, VideoParams, check, extradata, receive_packets};

/// Encoder hardware noti (l'ordine di prova lo decide `encoder_order`).
const HW_ENCODERS: [&str; 9] = [
    "av1_amf",
    "av1_nvenc",
    "av1_qsv",
    "hevc_amf",
    "hevc_nvenc",
    "hevc_qsv",
    "h264_amf",
    "h264_nvenc",
    "h264_qsv",
];

/// Frame nel pool hardware: devono bastare per la coda interna dell'encoder.
const POOL_FRAMES: i32 = 20;

/// `MFX_MEMTYPE_VIDEO_MEMORY_PROCESSOR_TARGET` (mfxstructures.h): texture
/// D3D11 con `D3D11_BIND_RENDER_TARGET`, scrivibili dal VideoProcessor.
const MFX_MEMTYPE_VIDEO_MEMORY_PROCESSOR_TARGET: i32 = 0x0020;

/// `AVD3D11VADeviceContext` (libavutil/hwcontext_d3d11va.h), non incluso nei
/// binding di ffmpeg-sys-next.
#[repr(C)]
pub(crate) struct AVD3D11VADeviceContext {
    pub(crate) device: *mut c_void,
    pub(crate) device_context: *mut c_void,
    pub(crate) video_device: *mut c_void,
    pub(crate) video_context: *mut c_void,
    pub(crate) lock: Option<unsafe extern "C" fn(*mut c_void)>,
    pub(crate) unlock: Option<unsafe extern "C" fn(*mut c_void)>,
    pub(crate) lock_ctx: *mut c_void,
    pub(crate) bind_flags: u32,
    pub(crate) misc_flags: u32,
}

/// `AVD3D11VAFramesContext` (libavutil/hwcontext_d3d11va.h).
#[repr(C)]
struct AVD3D11VAFramesContext {
    texture: *mut c_void,
    bind_flags: u32,
    misc_flags: u32,
    texture_infos: *mut c_void,
}

/// `AVQSVFramesContext` (libavutil/hwcontext_qsv.h).
#[repr(C)]
struct AVQSVFramesContext {
    surfaces: *mut c_void,
    nb_surfaces: i32,
    frame_type: i32,
    info: *mut c_void,
}

/// Adattatore su cui gira il device D3D11 (cattura ed encoder).
#[derive(Debug, Clone)]
pub struct GpuInfo {
    /// Nome dal driver (es. "AMD Radeon RX 9060 XT").
    pub name: String,
    pub vendor_id: u32,
    pub vendor: Option<GpuVendor>,
}

impl std::fmt::Display for GpuInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (vendor {:#06x})", self.name, self.vendor_id)
    }
}

/// Legge nome e produttore dell'adattatore di `device`.
pub fn gpu_info(device: &ID3D11Device) -> Result<GpuInfo> {
    let desc = unsafe {
        device
            .cast::<IDXGIDevice>()
            .and_then(|d| d.GetAdapter())
            .and_then(|a| a.GetDesc())
    }
    .context("descrizione adattatore DXGI")?;
    let len = desc
        .Description
        .iter()
        .position(|c| *c == 0)
        .unwrap_or(desc.Description.len());
    Ok(GpuInfo {
        name: String::from_utf16_lossy(&desc.Description[..len]),
        vendor_id: desc.VendorId,
        vendor: GpuVendor::from_pci_id(desc.VendorId),
    })
}

/// Schede video (niente adattatori software), nell'ordine di Windows: la
/// prima è quella predefinita. Due schede con lo stesso nome diventano
/// "Nome", "Nome #2".
pub fn list_gpus() -> Vec<(IDXGIAdapter1, GpuInfo)> {
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return Vec::new();
    };
    let mut out: Vec<(IDXGIAdapter1, GpuInfo)> = Vec::new();
    for i in 0.. {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(i) }) else {
            break;
        };
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let len = desc
            .Description
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(desc.Description.len());
        let base = String::from_utf16_lossy(&desc.Description[..len]);
        let same = out
            .iter()
            .filter(|(_, g)| g.name == base || g.name.starts_with(&format!("{base} #")))
            .count();
        let name = if same == 0 {
            base
        } else {
            format!("{base} #{}", same + 1)
        };
        out.push((
            adapter,
            GpuInfo {
                name,
                vendor_id: desc.VendorId,
                vendor: GpuVendor::from_pci_id(desc.VendorId),
            },
        ));
    }
    out
}

/// Nessun encoder hardware si apre su questa GPU (né AV1/HEVC né H.264). Si
/// riconosce con `anyhow::Error::downcast_ref` anche sotto un `.context`.
#[derive(Debug, Clone)]
pub struct NoHwEncoder {
    /// GPU del device, se letta.
    pub gpu: Option<String>,
    /// Motivo di ogni tentativo fallito (vuoto se FFmpeg non ne ha nessuno).
    pub attempts: Vec<String>,
}

impl std::fmt::Display for NoHwEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let gpu = self.gpu.as_deref().unwrap_or("GPU sconosciuta");
        if self.attempts.is_empty() {
            write!(
                f,
                "nessun encoder hardware (AMF, NVENC, QSV) nella build di FFmpeg; GPU: {gpu}"
            )
        } else {
            write!(
                f,
                "nessun encoder hardware utilizzabile su {gpu}: {}",
                self.attempts.join("; ")
            )
        }
    }
}

impl std::error::Error for NoHwEncoder {}

/// Texture staging per la codifica su CPU.
const STAGING: usize = 3;

/// Percorso CPU: NV12 convertita su GPU, copiata in un giro di texture
/// staging e letta `STAGING - 1` frame dopo, quando la copia è finita.
struct CpuPath {
    context: ID3D11DeviceContext,
    /// Destinazione della conversione (render target del VideoProcessor).
    nv12: ID3D11Texture2D,
    staging: Vec<ID3D11Texture2D>,
    times: [i64; STAGING],
    copied: usize,
}

impl CpuPath {
    fn new(device: &ID3D11Device, w: u32, h: u32) -> Result<Self> {
        let desc = |usage, bind: u32, cpu: u32| D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: usage,
            BindFlags: bind,
            CPUAccessFlags: cpu,
            MiscFlags: 0,
        };
        let create = |d: D3D11_TEXTURE2D_DESC| -> Result<ID3D11Texture2D> {
            let mut tex = None;
            unsafe { device.CreateTexture2D(&d, None, Some(&mut tex)) }
                .context("CreateTexture2D NV12")?;
            tex.ok_or_else(|| anyhow!("texture NV12 nulla"))
        };
        let nv12 = create(desc(
            D3D11_USAGE_DEFAULT,
            D3D11_BIND_RENDER_TARGET.0 as u32,
            0,
        ))?;
        let staging = (0..STAGING)
            .map(|_| create(desc(D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32)))
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            context: unsafe { device.GetImmediateContext() }.context("GetImmediateContext")?,
            nv12,
            staging,
            times: [0; STAGING],
            copied: 0,
        })
    }

    /// Copia l'NV12 appena convertita nel prossimo slot; restituisce lo slot
    /// più vecchio da leggere (e il suo pts) quando il giro è pieno.
    fn push(&mut self, time_us: i64) -> Option<(usize, i64)> {
        let slot = self.copied % STAGING;
        unsafe { self.context.CopyResource(&self.staging[slot], &self.nv12) };
        self.times[slot] = time_us;
        self.copied += 1;
        if self.copied < STAGING {
            return None;
        }
        // Slot del frame copiato `STAGING` chiamate fa (il prossimo da riscrivere).
        let old = self.copied % STAGING;
        Some((old, self.times[old]))
    }
}

/// Encoder (hardware e software) disponibili nella build di FFmpeg caricata
/// (non garantisce che la GPU li supporti: lo si scopre all'apertura).
pub fn available_encoders() -> Vec<&'static str> {
    static FOUND: OnceLock<Vec<&'static str>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            HW_ENCODERS
                .into_iter()
                .chain(CPU_ENCODERS)
                .filter(|name| {
                    let c = CString::new(*name).expect("nome senza NUL");
                    // SAFETY: stringa C valida; la funzione legge solo il registro dei codec.
                    unsafe { !ff::avcodec_find_encoder_by_name(c.as_ptr()).is_null() }
                })
                .collect()
        })
        .clone()
}

/// Encoder video hardware. I pacchetti escono sullo stream [`VIDEO_STREAM`]
/// con i tempi in µs presi da `Frame::time_us`.
pub struct VideoEncoder {
    name: &'static str,
    /// Tentativi falliti prima di questo encoder, per il log.
    skipped: Vec<String>,
    gpu: Option<GpuInfo>,
    ctx: *mut ff::AVCodecContext,
    /// Device D3D11VA (riferimento nostro).
    d3d_device: *mut ff::AVBufferRef,
    /// Pool di frame passato all'encoder (D3D11 o QSV).
    frames: *mut ff::AVBufferRef,
    /// Il pool è QSV: ogni frame va mappato a D3D11 prima della conversione.
    qsv: bool,
    /// Codifica su CPU: NV12 scaricata dalla GPU via texture staging.
    cpu: Option<CpuPath>,
    converter: Converter,
    frame: *mut ff::AVFrame,
    mapped: *mut ff::AVFrame,
    pkt: *mut ff::AVPacket,
    params: VideoParams,
    /// Ultimo pts inviato: un frame con lo stesso pts (o precedente) è scartato.
    last_pts: Option<i64>,
    /// Durata di un frame in µs (timebase dell'encoder).
    frame_us: i64,
    /// Frame inviati all'encoder: ogni `fps` se ne forza uno chiave (IDR),
    /// così ogni encoder (non solo AMF) ha un keyframe al secondo per il ring.
    sent_frames: u64,
    fps: u64,
    /// Ultimo errore di un frame scartato senza perdere i pacchetti già pronti.
    last_error: Option<String>,
}

// SAFETY: i puntatori FFmpeg sono posseduti in esclusiva da `VideoEncoder` e
// usati solo tramite `&mut self`; il device D3D11 è multithread-protected.
unsafe impl Send for VideoEncoder {}

impl VideoEncoder {
    /// Apre il primo encoder hardware per `codec` (ordine di `pick_encoder`) che
    /// si inizializza su `device`. Larghezza e altezza vengono arrotondate al
    /// pari inferiore (NV12).
    pub fn new(
        device: &ID3D11Device,
        w: u32,
        h: u32,
        fps: u32,
        codec: Codec,
        kbps: u32,
        on: EncoderDevice,
    ) -> Result<Self> {
        let (w, h) = (w & !1, h & !1);
        if w == 0 || h == 0 || fps == 0 || kbps == 0 {
            bail!("parametri encoder non validi: {w}x{h} @ {fps} fps, {kbps} kbps");
        }
        let gpu = gpu_info(device).ok();
        let vendor = gpu.as_ref().and_then(|g| g.vendor);
        let available = available_encoders();
        let mut attempts = Vec::new();
        for name in encoder_order_for(on, codec, vendor, &available) {
            match Self::open(device, name, w, h, fps, kbps) {
                Ok(mut enc) => {
                    enc.skipped = attempts;
                    enc.gpu = gpu;
                    return Ok(enc);
                }
                Err(e) => attempts.push(format!("{name}: {e:#}")),
            }
        }
        if on == EncoderDevice::Cpu {
            bail!(
                "nessun encoder CPU utilizzabile (OpenH264): {}",
                if attempts.is_empty() {
                    "assenti nella build di FFmpeg".to_string()
                } else {
                    attempts.join("; ")
                }
            );
        }
        Err(NoHwEncoder {
            gpu: gpu.map(|g| g.to_string()),
            attempts,
        }
        .into())
    }

    fn open(
        device: &ID3D11Device,
        name: &'static str,
        w: u32,
        h: u32,
        fps: u32,
        kbps: u32,
    ) -> Result<Self> {
        let converter = Converter::new(device, w, h, fps)?;
        let mut enc = Self {
            name,
            skipped: Vec::new(),
            gpu: None,
            ctx: ptr::null_mut(),
            d3d_device: ptr::null_mut(),
            frames: ptr::null_mut(),
            qsv: name.ends_with("_qsv"),
            cpu: if name.starts_with("lib") {
                Some(CpuPath::new(device, w, h)?)
            } else {
                None
            },
            converter,
            frame: ptr::null_mut(),
            mapped: ptr::null_mut(),
            pkt: ptr::null_mut(),
            params: VideoParams {
                codec_id: ff::AVCodecID::AV_CODEC_ID_NONE,
                width: w,
                height: h,
                fps,
                extradata: Vec::new(),
            },
            last_pts: None,
            frame_us: 1_000_000 / i64::from(fps),
            sent_frames: 0,
            fps: u64::from(fps),
            last_error: None,
        };
        // In caso d'errore `Drop` libera quanto già allocato.
        unsafe { enc.init(device, w, h, fps, kbps)? };
        Ok(enc)
    }

    unsafe fn init(
        &mut self,
        device: &ID3D11Device,
        w: u32,
        h: u32,
        fps: u32,
        kbps: u32,
    ) -> Result<()> {
        unsafe {
            if self.cpu.is_none() {
                self.d3d_device = d3d11_device_ref(device)?;
                self.frames = if self.qsv {
                    qsv_frames(self.d3d_device, w, h)?
                } else {
                    d3d11_frames(self.d3d_device, device, w, h)?
                };
            }

            let cname = CString::new(self.name)?;
            let codec = ff::avcodec_find_encoder_by_name(cname.as_ptr());
            if codec.is_null() {
                bail!("encoder non trovato");
            }
            // Prima con le opzioni di qualità, poi (se il driver le rifiuta)
            // con quelle di base.
            for tuned in [true, false] {
                self.ctx = ff::avcodec_alloc_context3(codec);
                if self.ctx.is_null() {
                    bail!("avcodec_alloc_context3");
                }
                let bit_rate = i64::from(kbps) * 1000;
                let c = &mut *self.ctx;
                c.width = w as i32;
                c.height = h as i32;
                c.time_base = crate::US;
                c.framerate = ff::AVRational {
                    num: fps as i32,
                    den: 1,
                };
                c.gop_size = fps as i32;
                c.max_b_frames = 0;
                c.bit_rate = bit_rate;
                c.rc_max_rate = bit_rate;
                c.rc_buffer_size = bit_rate.min(i64::from(i32::MAX)) as i32;
                c.flags |= ff::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
                c.color_range = ff::AVColorRange::AVCOL_RANGE_MPEG;
                c.colorspace = ff::AVColorSpace::AVCOL_SPC_BT709;
                c.color_primaries = ff::AVColorPrimaries::AVCOL_PRI_BT709;
                c.color_trc = ff::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
                if self.cpu.is_some() {
                    // Thread automatici: l'encoder usa tutti i core.
                    c.pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_YUV420P;
                    c.thread_count = 0;
                } else {
                    c.sw_pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_NV12;
                    c.pix_fmt = if self.qsv {
                        ff::AVPixelFormat::AV_PIX_FMT_QSV
                    } else {
                        ff::AVPixelFormat::AV_PIX_FMT_D3D11
                    };
                    c.hw_frames_ctx = ff::av_buffer_ref(self.frames);
                    if c.hw_frames_ctx.is_null() {
                        bail!("av_buffer_ref");
                    }
                }

                // Opzioni private: quelle che l'encoder non conosce restano nel
                // dizionario e vengono ignorate.
                let mut opts: *mut ff::AVDictionary = ptr::null_mut();
                let mut set = |k: &str, v: &str| -> Result<()> {
                    let (k, v) = (CString::new(k)?, CString::new(v)?);
                    check(
                        ff::av_dict_set(&mut opts, k.as_ptr(), v.as_ptr(), 0),
                        "av_dict_set",
                    )?;
                    Ok(())
                };
                if self.name.ends_with("_amf") {
                    // Il buffer non ha bisogno di bassa latenza: preset qualità,
                    // la codifica resta sotto 1 ms a frame su RDNA.
                    set("usage", "transcoding")?;
                    set("quality", "quality")?;
                    set("rc", "cbr")?;
                    set("forced_idr", "1")?;
                    if tuned {
                        // Più bit dove l'occhio li vede (VBAQ, in AV1 CAQ) e
                        // nelle scene veloci: più dettaglio a parità di Mbps.
                        if self.name.starts_with("av1") {
                            set("aq_mode", "caq")?;
                        } else {
                            set("vbaq", "1")?;
                        }
                        set("high_motion_quality_boost_enable", "1")?;
                    }
                } else if self.name.ends_with("_nvenc") {
                    set("rc", "cbr")?;
                    set("forced-idr", "1")?;
                    if tuned {
                        // Quantizzazione adattiva nello spazio e nel tempo.
                        set("spatial-aq", "1")?;
                        set("temporal-aq", "1")?;
                    }
                } else if self.qsv {
                    set("forced_idr", "1")?;
                    if tuned {
                        // Controllo del bitrate per macroblocco.
                        set("mbbrc", "1")?;
                    }
                } else if self.name == "libopenh264" {
                    set("rc_mode", "bitrate")?;
                }
                let ret = ff::avcodec_open2(self.ctx, codec, &mut opts);
                ff::av_dict_free(&mut opts);
                if ret >= 0 {
                    break;
                }
                // Un driver che rifiuta le opzioni di qualità: si riprova senza.
                ff::avcodec_free_context(&mut self.ctx);
                if !tuned {
                    check(ret, "avcodec_open2")?;
                }
            }

            self.params.codec_id = (*codec).id;
            self.params.extradata = extradata(self.ctx);
            self.frame = ff::av_frame_alloc();
            self.mapped = ff::av_frame_alloc();
            self.pkt = ff::av_packet_alloc();
            if self.frame.is_null() || self.mapped.is_null() || self.pkt.is_null() {
                bail!("allocazione frame/pacchetto");
            }
        }
        Ok(())
    }

    /// Nome FFmpeg dell'encoder scelto (es. `hevc_amf`).
    pub fn name(&self) -> &str {
        self.name
    }

    /// GPU su cui gira l'encoder, se letta.
    pub fn gpu(&self) -> Option<&GpuInfo> {
        self.gpu.as_ref()
    }

    /// Encoder provati prima di questo e falliti, con il motivo.
    pub fn skipped(&self) -> &[String] {
        &self.skipped
    }

    /// Ultimo errore di invio di un frame scartato dopo aver già estratto
    /// pacchetti (restituiti comunque da `encode`).
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Parametri dello stream per il mux.
    pub fn params(&self) -> VideoParams {
        self.params.clone()
    }

    /// Converte `f` in NV12 su GPU e la invia all'encoder; restituisce i
    /// pacchetti pronti. La conversione è accodata sulla GPU prima del ritorno,
    /// quindi la texture di `f` può essere riusata subito dalla cattura (anche
    /// lo stesso `Frame` ripetuto con un nuovo `time_us`). Un frame con
    /// `time_us` non successivo al precedente viene ignorato.
    pub fn encode(&mut self, f: &Frame) -> Result<Vec<Packet>> {
        if self.last_pts.is_some_and(|last| f.time_us <= last) {
            return Ok(Vec::new());
        }
        unsafe {
            let pts = if self.cpu.is_some() {
                match self.upload_cpu(f)? {
                    Some(pts) => pts,
                    // Primi frame: la copia in RAM arriva con un po' di ritardo.
                    None => {
                        self.last_pts = Some(f.time_us);
                        return Ok(Vec::new());
                    }
                }
            } else {
                self.upload_hw(f)?;
                f.time_us
            };
            (*self.frame).pts = pts;
            (*self.frame).duration = self.frame_us;
            if self.sent_frames.is_multiple_of(self.fps) {
                // Con `forced_idr`/`forced-idr` un I forzato diventa IDR.
                (*self.frame).pict_type = ff::AVPictureType::AV_PICTURE_TYPE_I;
                (*self.frame).flags |= ff::AV_FRAME_FLAG_KEY;
            }
            let mut packets = Vec::new();
            let mut ret = ff::avcodec_send_frame(self.ctx, self.frame);
            if ret == ff::AVERROR(crate::EAGAIN) {
                // Coda dell'encoder piena: si svuota e si riprova una volta.
                packets = receive_packets(self.ctx, self.pkt, VIDEO_STREAM, crate::US, 0)?;
                ret = ff::avcodec_send_frame(self.ctx, self.frame);
                if ret < 0 && !packets.is_empty() {
                    // I pacchetti estratti non vanno persi: si scarta solo il frame.
                    let msg = format!("avcodec_send_frame: {} ({ret})", crate::av_err(ret));
                    eprintln!("clipping-media: frame scartato da {}: {msg}", self.name);
                    self.last_error = Some(msg);
                    self.fix_durations(&mut packets);
                    return Ok(packets);
                }
            }
            check(ret, "avcodec_send_frame")?;
            self.last_pts = Some(f.time_us);
            self.sent_frames += 1;
            packets.extend(receive_packets(
                self.ctx,
                self.pkt,
                VIDEO_STREAM,
                crate::US,
                0,
            )?);
            self.fix_durations(&mut packets);
            Ok(packets)
        }
    }

    /// Fine del flusso: restituisce i pacchetti ancora nell'encoder. Dopo
    /// non si può più codificare.
    pub fn flush(&mut self) -> Result<Vec<Packet>> {
        unsafe {
            let ret = ff::avcodec_send_frame(self.ctx, ptr::null());
            if ret != ff::AVERROR_EOF {
                check(ret, "avcodec_send_frame (fine)")?;
            }
            let mut packets = receive_packets(self.ctx, self.pkt, VIDEO_STREAM, crate::US, 0)?;
            self.fix_durations(&mut packets);
            Ok(packets)
        }
    }
}

impl VideoEncoder {
    /// Converte `f` in NV12 dentro un frame del pool hardware (`self.frame`).
    unsafe fn upload_hw(&mut self, f: &Frame) -> Result<()> {
        unsafe {
            ff::av_frame_unref(self.frame);
            ff::av_frame_unref(self.mapped);
            check(
                ff::av_hwframe_get_buffer(self.frames, self.frame, 0),
                "av_hwframe_get_buffer",
            )?;
            let d3d_frame = if self.qsv {
                (*self.mapped).format = ff::AVPixelFormat::AV_PIX_FMT_D3D11 as i32;
                check(
                    ff::av_hwframe_map(
                        self.mapped,
                        self.frame,
                        (ff::AV_HWFRAME_MAP_WRITE as i32) | (ff::AV_HWFRAME_MAP_OVERWRITE as i32),
                    ),
                    "av_hwframe_map QSV → D3D11",
                )?;
                self.mapped
            } else {
                self.frame
            };
            let raw = (*d3d_frame).data[0] as *mut c_void;
            let index = (*d3d_frame).data[1] as usize as u32;
            let dst = ID3D11Texture2D::from_raw_borrowed(&raw)
                .ok_or_else(|| anyhow!("frame hardware senza texture"))?;
            let lock = DeviceLock::new(self.d3d_device);
            self.converter
                .convert(&f.texture, f.width, f.height, dst, index)?;
            drop(lock);
            ff::av_frame_unref(self.mapped);
        }
        Ok(())
    }

    /// Converte `f` in NV12 su GPU, la copia in una texture staging e
    /// riempie `self.frame` (YUV420P) con quella di qualche frame fa, già
    /// pronta: così la lettura non aspetta la GPU. Restituisce il suo pts.
    unsafe fn upload_cpu(&mut self, f: &Frame) -> Result<Option<i64>> {
        let cpu = self.cpu.as_mut().expect("percorso CPU");
        self.converter
            .convert(&f.texture, f.width, f.height, &cpu.nv12, 0)?;
        let Some((slot, pts)) = cpu.push(f.time_us) else {
            return Ok(None);
        };
        let (w, h) = (self.params.width as usize, self.params.height as usize);
        unsafe {
            ff::av_frame_unref(self.frame);
            let fr = &mut *self.frame;
            fr.format = ff::AVPixelFormat::AV_PIX_FMT_YUV420P as i32;
            fr.width = w as i32;
            fr.height = h as i32;
            check(
                ff::av_frame_get_buffer(self.frame, 0),
                "av_frame_get_buffer",
            )?;
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            cpu.context
                .Map(&cpu.staging[slot], 0, D3D11_MAP_READ, 0, Some(&mut map))
                .context("Map staging NV12")?;
            let pitch = map.RowPitch as usize;
            let src = map.pData as *const u8;
            let fr = &*self.frame;
            for y in 0..h {
                ptr::copy_nonoverlapping(
                    src.add(y * pitch),
                    fr.data[0].add(y * fr.linesize[0] as usize),
                    w,
                );
            }
            // Piano UV interleaved di NV12 dopo `h` righe: si separa in U e V.
            let uv = src.add(h * pitch);
            for y in 0..h / 2 {
                let row = uv.add(y * pitch);
                let du = fr.data[1].add(y * fr.linesize[1] as usize);
                let dv = fr.data[2].add(y * fr.linesize[2] as usize);
                for x in 0..w / 2 {
                    *du.add(x) = *row.add(2 * x);
                    *dv.add(x) = *row.add(2 * x + 1);
                }
            }
            cpu.context.Unmap(&cpu.staging[slot], 0);
        }
        Ok(Some(pts))
    }

    /// Gli encoder hardware lasciano `duration = 0`: si usa quella di un frame,
    /// così anche l'ultimo campione dell'MP4 ha una durata.
    fn fix_durations(&self, packets: &mut [Packet]) {
        for p in packets.iter_mut().filter(|p| p.duration <= 0) {
            p.duration = self.frame_us;
        }
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        unsafe {
            ff::av_packet_free(&mut self.pkt);
            ff::av_frame_free(&mut self.mapped);
            ff::av_frame_free(&mut self.frame);
            ff::avcodec_free_context(&mut self.ctx);
            ff::av_buffer_unref(&mut self.frames);
            ff::av_buffer_unref(&mut self.d3d_device);
        }
    }
}

/// Lock del device D3D11VA di FFmpeg, tenuto durante la conversione per non
/// sovrapporsi all'uso del contesto da parte di FFmpeg.
struct DeviceLock(*mut AVD3D11VADeviceContext);

impl DeviceLock {
    unsafe fn new(device_ref: *mut ff::AVBufferRef) -> Self {
        unsafe {
            let hw = (*device_ref).data as *mut ff::AVHWDeviceContext;
            let d3d = (*hw).hwctx as *mut AVD3D11VADeviceContext;
            if let Some(lock) = (*d3d).lock {
                lock((*d3d).lock_ctx);
            }
            Self(d3d)
        }
    }
}

impl Drop for DeviceLock {
    fn drop(&mut self) {
        unsafe {
            if let Some(unlock) = (*self.0).unlock {
                unlock((*self.0).lock_ctx);
            }
        }
    }
}

/// `AVHWDeviceContext` D3D11VA che avvolge `device` (e il suo contesto immediato).
unsafe fn d3d11_device_ref(device: &ID3D11Device) -> Result<*mut ff::AVBufferRef> {
    unsafe {
        let context: ID3D11DeviceContext = device
            .GetImmediateContext()
            .context("GetImmediateContext")?;
        let mut dev = ff::av_hwdevice_ctx_alloc(ff::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA);
        if dev.is_null() {
            bail!("av_hwdevice_ctx_alloc D3D11VA");
        }
        let hw = (*dev).data as *mut ff::AVHWDeviceContext;
        let d3d = (*hw).hwctx as *mut AVD3D11VADeviceContext;
        // FFmpeg rilascia device e contesto alla distruzione: gli cediamo un
        // riferimento ciascuno.
        (*d3d).device = device.clone().into_raw();
        (*d3d).device_context = context.into_raw();
        let ret = ff::av_hwdevice_ctx_init(dev);
        if ret < 0 {
            ff::av_buffer_unref(&mut dev);
            check(ret, "av_hwdevice_ctx_init D3D11VA")?;
        }
        Ok(dev)
    }
}

/// Pool di texture NV12 D3D11 (render target, per il VideoProcessor).
///
/// Prima prova un texture array da `POOL_FRAMES` (come vogliono NVENC e
/// alcuni driver); se il driver lo rifiuta (visto su AMD: array NV12 con
/// `BIND_RENDER_TARGET`) ripiega su un pool dinamico di texture singole,
/// che AMF accetta (indice 0). Se fallisce anche quello, l'errore riporta gli
/// HRESULT di `CreateTexture2D` per la diagnosi.
unsafe fn d3d11_frames(
    device: *mut ff::AVBufferRef,
    d3d: &ID3D11Device,
    w: u32,
    h: u32,
) -> Result<*mut ff::AVBufferRef> {
    unsafe {
        match d3d11_frames_with(device, w, h, POOL_FRAMES) {
            Ok(f) => Ok(f),
            Err(array_err) => d3d11_frames_with(device, w, h, 0).map_err(|single_err| {
                anyhow!(
                    "{array_err}; pool dinamico: {single_err}; {}",
                    texture_diagnosis(d3d, w, h)
                )
            }),
        }
    }
}

unsafe fn d3d11_frames_with(
    device: *mut ff::AVBufferRef,
    w: u32,
    h: u32,
    pool: i32,
) -> Result<*mut ff::AVBufferRef> {
    unsafe {
        let mut frames = ff::av_hwframe_ctx_alloc(device);
        if frames.is_null() {
            bail!("av_hwframe_ctx_alloc D3D11");
        }
        let fc = (*frames).data as *mut ff::AVHWFramesContext;
        (*fc).format = ff::AVPixelFormat::AV_PIX_FMT_D3D11;
        (*fc).sw_format = ff::AVPixelFormat::AV_PIX_FMT_NV12;
        (*fc).width = w as i32;
        (*fc).height = h as i32;
        (*fc).initial_pool_size = pool;
        let d3d = (*fc).hwctx as *mut AVD3D11VAFramesContext;
        (*d3d).bind_flags = D3D11_BIND_RENDER_TARGET.0 as u32;
        let ret = ff::av_hwframe_ctx_init(frames);
        if ret < 0 {
            ff::av_buffer_unref(&mut frames);
            check(ret, "av_hwframe_ctx_init D3D11")?;
        }
        Ok(frames)
    }
}

/// HRESULT di `CreateTexture2D` NV12 render target (array e singola), per
/// capire nel log perché il driver rifiuta il pool.
fn texture_diagnosis(d3d: &ID3D11Device, w: u32, h: u32) -> String {
    let try_create = |array: u32, bind: u32| -> String {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: array,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: bind,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut tex = None;
        match unsafe { d3d.CreateTexture2D(&desc, None, Some(&mut tex)) } {
            Ok(()) => "ok".into(),
            Err(e) => format!("{:#010x}", e.code().0),
        }
    };
    let fmt = unsafe { d3d.CheckFormatSupport(DXGI_FORMAT_NV12) }
        .map(|support| format!("{support:#x}"))
        .unwrap_or_else(|e| format!("err {:#010x}", e.code().0));
    let rt = D3D11_BIND_RENDER_TARGET.0 as u32;
    format!(
        "diagnosi NV12 {w}x{h}: supporto formato {fmt}, array RT {}, singola RT {}, singola senza bind {}, device removed {:#010x}",
        try_create(POOL_FRAMES as u32, rt),
        try_create(1, rt),
        try_create(1, 0),
        unsafe { d3d.GetDeviceRemovedReason() }
            .map(|()| 0)
            .unwrap_or_else(|e| e.code().0),
    )
}

/// Pool QSV derivato dal device D3D11, con texture render target.
unsafe fn qsv_frames(
    d3d_device: *mut ff::AVBufferRef,
    w: u32,
    h: u32,
) -> Result<*mut ff::AVBufferRef> {
    unsafe {
        let mut qsv_device = ptr::null_mut();
        check(
            ff::av_hwdevice_ctx_create_derived(
                &mut qsv_device,
                ff::AVHWDeviceType::AV_HWDEVICE_TYPE_QSV,
                d3d_device,
                0,
            ),
            "av_hwdevice_ctx_create_derived QSV",
        )?;
        let mut frames = ff::av_hwframe_ctx_alloc(qsv_device);
        ff::av_buffer_unref(&mut qsv_device); // il frames context tiene il suo riferimento
        if frames.is_null() {
            bail!("av_hwframe_ctx_alloc QSV");
        }
        let fc = (*frames).data as *mut ff::AVHWFramesContext;
        (*fc).format = ff::AVPixelFormat::AV_PIX_FMT_QSV;
        (*fc).sw_format = ff::AVPixelFormat::AV_PIX_FMT_NV12;
        (*fc).width = w as i32;
        (*fc).height = h as i32;
        (*fc).initial_pool_size = POOL_FRAMES;
        let qsv = (*fc).hwctx as *mut AVQSVFramesContext;
        (*qsv).frame_type = MFX_MEMTYPE_VIDEO_MEMORY_PROCESSOR_TARGET;
        let ret = ff::av_hwframe_ctx_init(frames);
        if ret < 0 {
            ff::av_buffer_unref(&mut frames);
            check(ret, "av_hwframe_ctx_init QSV")?;
        }
        Ok(frames)
    }
}
