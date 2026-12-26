//! Encoder video su Linux: VAAPI (AMD, Intel) o NVENC (NVIDIA), più
//! OpenH264 su CPU se l'utente lo sceglie.
//!
//! I frame arrivano dalla cattura PipeWire in due forme ([`InFrame`]):
//! - DMA-BUF del compositor: mappato in una superficie VAAPI e convertito in
//!   NV12 (e scalato) dal VPP della GPU, senza passare dalla RAM;
//! - memoria (BGRx): convertito con swscale e caricato sulla GPU (VAAPI),
//!   oppure passato così com'è a NVENC, che converte da solo.
//!
//! La conversione la fa [`Uploader`] sul thread della cattura, così il
//! buffer di PipeWire torna subito al compositor; il thread video riceve un
//! [`GpuFrame`] pronto per l'encoder (riusabile per ripetere il frame).

use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Result, bail};
use clipping_core::config::{Codec, EncoderDevice};
use clipping_core::media_math::{CPU_ENCODERS, GpuVendor, encoder_order_linux, fit_rect};
use clipping_core::ring::Packet;
use ffmpeg_sys_next as ff;

use crate::{VIDEO_STREAM, VideoParams, check, extradata, receive_packets};

/// Encoder hardware noti su Linux (l'ordine lo decide `encoder_order_linux`).
const HW_ENCODERS: [&str; 6] = [
    "av1_vaapi",
    "av1_nvenc",
    "hevc_vaapi",
    "hevc_nvenc",
    "h264_vaapi",
    "h264_nvenc",
];

/// Superfici nel pool VAAPI dell'encoder (coda interna + frame ripetuto).
const POOL_FRAMES: i32 = 8;

/// Codici DRM (drm_fourcc.h) dei formati che i compositor usano per lo schermo.
pub mod fourcc {
    const fn code(s: &[u8; 4]) -> u32 {
        (s[0] as u32) | ((s[1] as u32) << 8) | ((s[2] as u32) << 16) | ((s[3] as u32) << 24)
    }
    /// `DRM_FORMAT_XRGB8888`: in memoria B, G, R, X.
    pub const XRGB8888: u32 = code(b"XR24");
    pub const ARGB8888: u32 = code(b"AR24");
    /// `DRM_FORMAT_XBGR8888`: in memoria R, G, B, X.
    pub const XBGR8888: u32 = code(b"XB24");
    pub const ABGR8888: u32 = code(b"AB24");
}

/// `DRM_FORMAT_MOD_INVALID`: modificatore implicito (lo sa solo il driver).
pub const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
/// `DRM_FORMAT_MOD_LINEAR`.
pub const DRM_FORMAT_MOD_LINEAR: u64 = 0;

/// Un piano di un DMA-BUF.
#[derive(Debug, Clone, Copy)]
pub struct Plane {
    pub fd: i32,
    pub offset: u32,
    pub stride: u32,
}

/// Frame consegnato dalla cattura, valido solo durante la chiamata.
pub enum InFrame<'a> {
    /// Pixel in memoria, righe dall'alto; `rgb_order` = R, G, B, X invece di
    /// B, G, R, X.
    Memory {
        data: &'a [u8],
        stride: usize,
        width: u32,
        height: u32,
        rgb_order: bool,
    },
    /// DMA-BUF del compositor (`fourcc` DRM e modificatore).
    DmaBuf {
        fourcc: u32,
        modifier: u64,
        width: u32,
        height: u32,
        planes: &'a [Plane],
    },
}

/// GPU (nodo di render DRM) su cui gira l'encoder.
#[derive(Debug, Clone)]
pub struct GpuInfo {
    /// Nome dal database PCI (es. "Navi 44 [Radeon RX 9060 XT]").
    pub name: String,
    pub vendor_id: u32,
    pub vendor: Option<GpuVendor>,
    /// Es. `/dev/dri/renderD128`.
    pub node: PathBuf,
}

impl std::fmt::Display for GpuInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} (vendor {:#06x}, {})",
            self.name,
            self.vendor_id,
            self.node.display()
        )
    }
}

fn read_hex(path: &Path) -> Option<u32> {
    let s = std::fs::read_to_string(path).ok()?;
    u32::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
}

/// Nome della scheda dal database PCI del sistema (hwdata/pciutils).
fn pci_name(vendor: u32, device: u32) -> Option<String> {
    let text = [
        "/usr/share/hwdata/pci.ids",
        "/usr/share/misc/pci.ids",
        "/usr/share/pci.ids",
    ]
    .iter()
    .find_map(|p| std::fs::read(p).ok())?;
    let text = String::from_utf8_lossy(&text);
    let (v, d) = (format!("{vendor:04x}"), format!("\t{device:04x}"));
    let mut in_vendor = false;
    for line in text.lines() {
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if !line.starts_with('\t') {
            if in_vendor {
                return None;
            }
            in_vendor = line.starts_with(&v);
        } else if in_vendor && line.starts_with(&d) && !line.starts_with("\t\t") {
            return Some(line[d.len()..].trim().to_string());
        }
    }
    None
}

/// GPU con un nodo di render (`/dev/dri/renderD*`), in ordine di nodo.
pub fn list_gpus() -> Vec<(PathBuf, GpuInfo)> {
    let mut nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .map(|d| {
            d.filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| n.to_string_lossy().starts_with("renderD"))
                })
                .collect()
        })
        .unwrap_or_default();
    nodes.sort();
    nodes
        .into_iter()
        .map(|node| {
            let name = node.file_name().unwrap_or_default().to_owned();
            let dev = Path::new("/sys/class/drm").join(&name).join("device");
            let vendor_id = read_hex(&dev.join("vendor")).unwrap_or(0);
            let device_id = read_hex(&dev.join("device")).unwrap_or(0);
            let vendor = GpuVendor::from_pci_id(vendor_id);
            let label = pci_name(vendor_id, device_id).unwrap_or_else(|| {
                let v = match vendor {
                    Some(GpuVendor::Amd) => "AMD",
                    Some(GpuVendor::Nvidia) => "NVIDIA",
                    Some(GpuVendor::Intel) => "Intel",
                    None => "GPU",
                };
                format!("{v} {}", name.to_string_lossy())
            });
            (
                node.clone(),
                GpuInfo {
                    name: label,
                    vendor_id,
                    vendor,
                    node,
                },
            )
        })
        .collect()
}

/// Nessun encoder hardware si apre su questa GPU (né AV1/HEVC né H.264). Si
/// riconosce con `anyhow::Error::downcast_ref` anche sotto un `.context`.
#[derive(Debug, Clone)]
pub struct NoHwEncoder {
    pub gpu: Option<String>,
    pub attempts: Vec<String>,
}

impl std::fmt::Display for NoHwEncoder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let gpu = self.gpu.as_deref().unwrap_or("GPU sconosciuta");
        if self.attempts.is_empty() {
            write!(
                f,
                "nessun encoder hardware (VAAPI, NVENC) nella build di FFmpeg; GPU: {gpu}"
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

/// Encoder disponibili nella build di FFmpeg caricata.
pub fn available_encoders() -> Vec<&'static str> {
    static FOUND: OnceLock<Vec<&'static str>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            HW_ENCODERS
                .into_iter()
                .chain(CPU_ENCODERS)
                .filter(|name| {
                    let c = CString::new(*name).expect("nome senza NUL");
                    // SAFETY: stringa C valida; legge solo il registro dei codec.
                    unsafe { !ff::avcodec_find_encoder_by_name(c.as_ptr()).is_null() }
                })
                .collect()
        })
        .clone()
}

/// `AVFrame` posseduto; libera alla fine.
struct OwnedFrame(*mut ff::AVFrame);

// SAFETY: il frame non cambia dopo la creazione (solo letto e referenziato);
// i buffer di FFmpeg sono a conteggio atomico.
unsafe impl Send for OwnedFrame {}
unsafe impl Sync for OwnedFrame {}

impl Drop for OwnedFrame {
    fn drop(&mut self) {
        // SAFETY: allocato con av_frame_alloc.
        unsafe { ff::av_frame_free(&mut self.0) };
    }
}

/// Frame pronto per l'encoder (superficie VAAPI NV12, o frame in memoria per
/// NVENC e CPU) con l'istante di cattura. Clonarlo non copia i pixel.
#[derive(Clone)]
pub struct GpuFrame {
    pub time_us: i64,
    frame: Arc<OwnedFrame>,
}

/// Come l'encoder vuole i frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Input {
    /// Superfici VAAPI NV12 del pool dell'encoder (o dal VPP).
    Vaapi,
    /// Frame in memoria nel formato `pix_fmt` (NVENC: BGR0; CPU: YUV420P).
    Memory(ff::AVPixelFormat),
}

/// Grafo di filtri per i DMA-BUF: mappa in VAAPI e converte/scala col VPP.
struct DmaGraph {
    graph: *mut ff::AVFilterGraph,
    src: *mut ff::AVFilterContext,
    sink: *mut ff::AVFilterContext,
    drm_frames: *mut ff::AVBufferRef,
    /// (larghezza, altezza, fourcc) per cui è stato costruito.
    key: (u32, u32, u32),
}

impl Drop for DmaGraph {
    fn drop(&mut self) {
        // SAFETY: allocati da `DmaGraph::new`.
        unsafe {
            ff::avfilter_graph_free(&mut self.graph);
            ff::av_buffer_unref(&mut self.drm_frames);
        }
    }
}

/// Stato della conversione, usato dal thread della cattura.
struct UploadState {
    input: Input,
    w: u32,
    h: u32,
    /// Device VAAPI (null per NVENC/CPU).
    vaapi: *mut ff::AVBufferRef,
    /// Pool VAAPI NV12 dell'encoder (null per NVENC/CPU).
    frames: *mut ff::AVBufferRef,
    /// Device DRM sullo stesso nodo di `vaapi`, per i DMA-BUF (FFmpeg non
    /// sa derivare DRM da VAAPI: ENOSYS).
    drm: *mut ff::AVBufferRef,
    /// Nodo DRM della GPU (es. /dev/dri/renderD128).
    node: CString,
    sws: *mut ff::SwsContext,
    sws_key: (u32, u32, bool),
    /// La GPU non sa aggiungere le bande nere ai DMA-BUF.
    no_bars: bool,
    dma: Option<DmaGraph>,
    /// Il percorso DMA-BUF ha fallito: la cattura deve chiedere memoria.
    dma_broken: bool,
}

// SAFETY: usato solo dietro il Mutex di `Uploader`.
unsafe impl Send for UploadState {}

impl Drop for UploadState {
    fn drop(&mut self) {
        self.dma = None;
        // SAFETY: allocati da FFmpeg o nulli.
        unsafe {
            if !self.sws.is_null() {
                ff::sws_freeContext(self.sws);
            }
            ff::av_buffer_unref(&mut self.frames);
            ff::av_buffer_unref(&mut self.drm);
            ff::av_buffer_unref(&mut self.vaapi);
        }
    }
}

/// Converte i frame della cattura in [`GpuFrame`] per l'encoder. Condiviso
/// fra encoder (che lo crea) e cattura.
pub struct Uploader {
    state: Mutex<UploadState>,
}

impl Uploader {
    /// L'encoder accetta DMA-BUF (VAAPI): la cattura può chiederli.
    pub fn wants_dmabuf(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.input == Input::Vaapi && !st.dma_broken
    }

    /// Dimensione dei frame in uscita.
    pub fn size(&self) -> (u32, u32) {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (st.w, st.h)
    }

    /// Converte `f` (scalato alla dimensione dell'encoder). Al ritorno il
    /// frame della cattura non serve più.
    pub fn upload(&self, f: &InFrame, time_us: i64) -> Result<GpuFrame> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: stato posseduto; i puntatori del frame valgono durante la chiamata.
        let frame = unsafe {
            match f {
                InFrame::Memory {
                    data,
                    stride,
                    width,
                    height,
                    rgb_order,
                } => st.load_memory(data, *stride, *width, *height, *rgb_order)?,
                InFrame::DmaBuf {
                    fourcc,
                    modifier,
                    width,
                    height,
                    planes,
                } => match st.load_dmabuf_fit(*fourcc, *modifier, *width, *height, planes) {
                    Ok(fr) => fr,
                    Err(e) => {
                        st.dma_broken = true;
                        st.dma = None;
                        return Err(e.context("DMA-BUF → VAAPI"));
                    }
                },
            }
        };
        Ok(GpuFrame {
            time_us,
            frame: Arc::new(OwnedFrame(frame)),
        })
    }
}

impl UploadState {
    /// Pixel in memoria → frame dell'encoder.
    unsafe fn load_memory(
        &mut self,
        data: &[u8],
        stride: usize,
        width: u32,
        height: u32,
        rgb_order: bool,
    ) -> Result<*mut ff::AVFrame> {
        unsafe {
            if (stride as u64) * (height as u64) > data.len() as u64 || stride < width as usize * 4
            {
                bail!("frame in memoria troppo corto");
            }
            let dst_fmt = match self.input {
                Input::Vaapi => ff::AVPixelFormat::AV_PIX_FMT_NV12,
                Input::Memory(f) => f,
            };
            let (x, y, w, h) = fit_rect((width, height), (self.w, self.h));
            let key = (width, height, rgb_order);
            if self.sws.is_null() || self.sws_key != key {
                if !self.sws.is_null() {
                    ff::sws_freeContext(self.sws);
                }
                let src_fmt = if rgb_order {
                    ff::AVPixelFormat::AV_PIX_FMT_RGB0
                } else {
                    ff::AVPixelFormat::AV_PIX_FMT_BGR0
                };
                self.sws = ff::sws_getContext(
                    width as i32,
                    height as i32,
                    src_fmt,
                    w as i32,
                    h as i32,
                    dst_fmt,
                    ff::SwsFlags::SWS_BILINEAR as i32,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    ptr::null(),
                );
                if self.sws.is_null() {
                    bail!("sws_getContext");
                }
                // BT.709 limitato come l'encoder.
                let coefs = ff::sws_getCoefficients(ff::SWS_CS_ITU709);
                ff::sws_setColorspaceDetails(self.sws, coefs, 1, coefs, 0, 0, 1 << 16, 1 << 16);
                self.sws_key = key;
            }
            let sw = ff::av_frame_alloc();
            if sw.is_null() {
                bail!("av_frame_alloc");
            }
            let guard = OwnedFrame(sw);
            (*sw).format = dst_fmt as i32;
            (*sw).width = self.w as i32;
            (*sw).height = self.h as i32;
            check(ff::av_frame_get_buffer(sw, 0), "av_frame_get_buffer")?;
            let mut dst = [ptr::null_mut(); 4];
            dst.copy_from_slice(&(&(*sw).data)[..4]);
            if (w, h) != (self.w, self.h) {
                // Finestra di forma diversa dallo schermo: bande nere.
                let mut strides = [0isize; 4];
                for (s, l) in strides.iter_mut().zip(&(*sw).linesize) {
                    *s = *l as isize;
                }
                check(
                    ff::av_image_fill_black(
                        dst.as_ptr(),
                        strides.as_ptr(),
                        dst_fmt,
                        ff::AVColorRange::AVCOL_RANGE_MPEG,
                        self.w as i32,
                        self.h as i32,
                    ),
                    "av_image_fill_black",
                )?;
                // Angolo dell'immagine in ogni piano (colore a metà misura;
                // in NV12 i due canali sono alternati, stesso scarto in byte).
                let nv12 = dst_fmt == ff::AVPixelFormat::AV_PIX_FMT_NV12;
                for (i, p) in dst.iter_mut().enumerate().filter(|(_, p)| !p.is_null()) {
                    let (px, py) = match i {
                        0 => (x, y),
                        _ if nv12 => (x, y / 2),
                        _ => (x / 2, y / 2),
                    };
                    *p = p.offset(py as isize * strides[i] + px as isize);
                }
            }
            let src = [data.as_ptr(), ptr::null(), ptr::null(), ptr::null()];
            let src_stride = [stride as i32, 0, 0, 0];
            ff::sws_scale(
                self.sws,
                src.as_ptr(),
                src_stride.as_ptr(),
                0,
                height as i32,
                dst.as_ptr(),
                (*sw).linesize.as_ptr(),
            );
            if self.input != Input::Vaapi {
                std::mem::forget(guard);
                return Ok(sw);
            }
            let hw = ff::av_frame_alloc();
            if hw.is_null() {
                bail!("av_frame_alloc");
            }
            let hw_guard = OwnedFrame(hw);
            check(
                ff::av_hwframe_get_buffer(self.frames, hw, 0),
                "av_hwframe_get_buffer",
            )?;
            check(
                ff::av_hwframe_transfer_data(hw, sw, 0),
                "av_hwframe_transfer_data",
            )?;
            drop(guard);
            std::mem::forget(hw_guard);
            Ok(hw)
        }
    }

    /// [`UploadState::load_dmabuf`]; se la GPU non sa fare le bande nere si
    /// riempie il video come prima, invece di perdere i DMA-BUF.
    unsafe fn load_dmabuf_fit(
        &mut self,
        fourcc_code: u32,
        modifier: u64,
        width: u32,
        height: u32,
        planes: &[Plane],
    ) -> Result<*mut ff::AVFrame> {
        unsafe {
            let r = self.load_dmabuf(fourcc_code, modifier, width, height, planes);
            let bars = fit_rect((width, height), (self.w, self.h)) != (0, 0, self.w, self.h);
            if r.is_ok() || self.no_bars || !bars {
                return r;
            }
            self.no_bars = true;
            self.dma = None;
            self.load_dmabuf(fourcc_code, modifier, width, height, planes)
        }
    }

    /// DMA-BUF → superficie VAAPI NV12 della dimensione dell'encoder.
    unsafe fn load_dmabuf(
        &mut self,
        fourcc_code: u32,
        modifier: u64,
        width: u32,
        height: u32,
        planes: &[Plane],
    ) -> Result<*mut ff::AVFrame> {
        unsafe {
            if self.input != Input::Vaapi {
                bail!("l'encoder non accetta DMA-BUF");
            }
            if planes.is_empty() || planes.len() > 4 {
                bail!("DMA-BUF con {} piani", planes.len());
            }
            let sw_format = match fourcc_code {
                fourcc::XRGB8888 => ff::AVPixelFormat::AV_PIX_FMT_BGR0,
                fourcc::ARGB8888 => ff::AVPixelFormat::AV_PIX_FMT_BGRA,
                fourcc::XBGR8888 => ff::AVPixelFormat::AV_PIX_FMT_RGB0,
                fourcc::ABGR8888 => ff::AVPixelFormat::AV_PIX_FMT_RGBA,
                other => bail!("formato DMA-BUF {other:#x} non gestito"),
            };
            let key = (width, height, fourcc_code);
            if self.dma.as_ref().is_none_or(|g| g.key != key) {
                self.dma = None;
                self.dma = Some(self.dma_graph(key, sw_format)?);
            }
            let g = self.dma.as_ref().expect("grafo appena creato");

            // Descrittore del frame: un oggetto per fd diverso, un layer.
            let desc = ff::av_mallocz(std::mem::size_of::<ff::AVDRMFrameDescriptor>())
                as *mut ff::AVDRMFrameDescriptor;
            if desc.is_null() {
                bail!("av_mallocz");
            }
            let buf = ff::av_buffer_create(
                desc as *mut u8,
                std::mem::size_of::<ff::AVDRMFrameDescriptor>(),
                Some(ff::av_buffer_default_free),
                ptr::null_mut(),
                0,
            );
            if buf.is_null() {
                ff::av_free(desc as *mut _);
                bail!("av_buffer_create");
            }
            let d = &mut *desc;
            let layer = &mut d.layers[0];
            layer.format = fourcc_code;
            layer.nb_planes = planes.len() as i32;
            for (i, p) in planes.iter().enumerate() {
                let obj = match (0..d.nb_objects as usize).find(|&o| d.objects[o].fd == p.fd) {
                    Some(o) => o,
                    None => {
                        let o = d.nb_objects as usize;
                        d.objects[o].fd = p.fd;
                        // Dimensione del DMA-BUF (lseek la dà); 0 se ignota.
                        let end = libc::lseek(p.fd, 0, libc::SEEK_END);
                        d.objects[o].size = if end > 0 { end as usize } else { 0 };
                        d.objects[o].format_modifier = modifier;
                        d.nb_objects += 1;
                        o
                    }
                };
                layer.planes[i].object_index = obj as i32;
                layer.planes[i].offset = p.offset as isize;
                layer.planes[i].pitch = p.stride as isize;
            }
            d.nb_layers = 1;

            let src = ff::av_frame_alloc();
            if src.is_null() {
                let mut b = buf;
                ff::av_buffer_unref(&mut b);
                bail!("av_frame_alloc");
            }
            let src_guard = OwnedFrame(src);
            (*src).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
            (*src).width = width as i32;
            (*src).height = height as i32;
            (*src).buf[0] = buf;
            (*src).data[0] = desc as *mut u8;
            (*src).hw_frames_ctx = ff::av_buffer_ref(g.drm_frames);
            (*src).pts = 0;
            check(
                ff::av_buffersrc_add_frame_flags(g.src, src, 0),
                "av_buffersrc_add_frame",
            )?;
            drop(src_guard);
            let out = ff::av_frame_alloc();
            if out.is_null() {
                bail!("av_frame_alloc");
            }
            let out_guard = OwnedFrame(out);
            check(
                ff::av_buffersink_get_frame(g.sink, out),
                "av_buffersink_get_frame",
            )?;
            std::mem::forget(out_guard);
            Ok(out)
        }
    }

    unsafe fn dma_graph(
        &mut self,
        key: (u32, u32, u32),
        sw_format: ff::AVPixelFormat,
    ) -> Result<DmaGraph> {
        unsafe {
            if self.drm.is_null() {
                check(
                    ff::av_hwdevice_ctx_create(
                        &mut self.drm,
                        ff::AVHWDeviceType::AV_HWDEVICE_TYPE_DRM,
                        self.node.as_ptr(),
                        ptr::null_mut(),
                        0,
                    ),
                    "device DRM",
                )?;
            }
            let mut g = DmaGraph {
                graph: ff::avfilter_graph_alloc(),
                src: ptr::null_mut(),
                sink: ptr::null_mut(),
                drm_frames: ff::av_hwframe_ctx_alloc(self.drm),
                key,
            };
            if g.graph.is_null() || g.drm_frames.is_null() {
                bail!("allocazione grafo");
            }
            let fc = (*g.drm_frames).data as *mut ff::AVHWFramesContext;
            (*fc).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME;
            (*fc).sw_format = sw_format;
            (*fc).width = key.0 as i32;
            (*fc).height = key.1 as i32;
            check(ff::av_hwframe_ctx_init(g.drm_frames), "frames DRM")?;

            let buffer = ff::avfilter_get_by_name(c"buffer".as_ptr());
            let sink = ff::avfilter_get_by_name(c"buffersink".as_ptr());
            if buffer.is_null() || sink.is_null() {
                bail!("filtri buffer/buffersink assenti");
            }
            // Formato hardware: i parametri (con hw_frames_ctx) vanno dati
            // prima di init, se no buffersrc rifiuta (EINVAL).
            g.src = ff::avfilter_graph_alloc_filter(g.graph, buffer, c"in".as_ptr());
            if g.src.is_null() {
                bail!("avfilter_graph_alloc_filter");
            }
            let par = ff::av_buffersrc_parameters_alloc();
            if par.is_null() {
                bail!("av_buffersrc_parameters_alloc");
            }
            (*par).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
            (*par).width = key.0 as i32;
            (*par).height = key.1 as i32;
            (*par).time_base = ff::AVRational {
                num: 1,
                den: 1_000_000,
            };
            (*par).sample_aspect_ratio = ff::AVRational { num: 1, den: 1 };
            (*par).hw_frames_ctx = g.drm_frames;
            let r = ff::av_buffersrc_parameters_set(g.src, par);
            ff::av_free(par as *mut _);
            check(r, "av_buffersrc_parameters_set")?;
            check(ff::avfilter_init_str(g.src, ptr::null()), "buffer")?;
            check(
                ff::avfilter_graph_create_filter(
                    &mut g.sink,
                    sink,
                    c"out".as_ptr(),
                    ptr::null(),
                    ptr::null_mut(),
                    g.graph,
                ),
                "buffersink",
            )?;

            let mut outputs = ff::avfilter_inout_alloc();
            let mut inputs = ff::avfilter_inout_alloc();
            if outputs.is_null() || inputs.is_null() {
                ff::avfilter_inout_free(&mut outputs);
                ff::avfilter_inout_free(&mut inputs);
                bail!("avfilter_inout_alloc");
            }
            (*outputs).name = ff::av_strdup(c"in".as_ptr());
            (*outputs).filter_ctx = g.src;
            (*inputs).name = ff::av_strdup(c"out".as_ptr());
            (*inputs).filter_ctx = g.sink;
            let (x, y, w, h) = if self.no_bars {
                (0, 0, self.w, self.h)
            } else {
                fit_rect((key.0, key.1), (self.w, self.h))
            };
            let mut chain = format!(
                "hwmap=mode=read,scale_vaapi=w={w}:h={h}:format=nv12:out_range=tv:out_color_matrix=bt709"
            );
            if (w, h) != (self.w, self.h) {
                chain += &format!(",pad_vaapi=w={}:h={}:x={x}:y={y}", self.w, self.h);
            }
            let desc = CString::new(chain)?;
            let r = ff::avfilter_graph_parse_ptr(
                g.graph,
                desc.as_ptr(),
                &mut inputs,
                &mut outputs,
                ptr::null_mut(),
            );
            ff::avfilter_inout_free(&mut outputs);
            ff::avfilter_inout_free(&mut inputs);
            check(r, "avfilter_graph_parse")?;
            // hwmap mappa i DMA-BUF sul device VAAPI dell'encoder: le
            // superfici devono essere dello stesso VADisplay.
            let g_ref = &*g.graph;
            for i in 0..g_ref.nb_filters as usize {
                let f = *g_ref.filters.add(i);
                if !f.is_null() && (*f).hw_device_ctx.is_null() {
                    (*f).hw_device_ctx = ff::av_buffer_ref(self.vaapi);
                }
            }
            check(
                ff::avfilter_graph_config(g.graph, ptr::null_mut()),
                "avfilter_graph_config",
            )?;
            Ok(g)
        }
    }
}

/// Encoder video. I pacchetti escono sullo stream [`VIDEO_STREAM`] con i
/// tempi in µs presi da `GpuFrame::time_us`.
pub struct VideoEncoder {
    name: &'static str,
    skipped: Vec<String>,
    gpu: Option<GpuInfo>,
    ctx: *mut ff::AVCodecContext,
    frame: *mut ff::AVFrame,
    pkt: *mut ff::AVPacket,
    params: VideoParams,
    last_pts: Option<i64>,
    frame_us: i64,
    sent_frames: u64,
    fps: u64,
    last_error: Option<String>,
    uploader: Arc<Uploader>,
}

// SAFETY: i puntatori FFmpeg sono posseduti da `VideoEncoder` e usati solo
// tramite `&mut self`.
unsafe impl Send for VideoEncoder {}

/// GPU scelta per nome (impostazioni), altrimenti la prima AMD/Intel per
/// VAAPI, altrimenti la prima.
fn pick_gpu(wanted: Option<&str>) -> Option<GpuInfo> {
    let gpus: Vec<GpuInfo> = list_gpus().into_iter().map(|(_, g)| g).collect();
    if let Some(name) = wanted
        && let Some(g) = gpus.iter().find(|g| g.name == name)
    {
        return Some(g.clone());
    }
    gpus.iter()
        .find(|g| matches!(g.vendor, Some(GpuVendor::Amd | GpuVendor::Intel)))
        .or(gpus.first())
        .cloned()
}

impl VideoEncoder {
    /// Apre il primo encoder per `codec` che si inizializza (ordine di
    /// `encoder_order_linux`). `gpu` = nome scelto nelle impostazioni.
    pub fn new(
        gpu: Option<&str>,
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
        let gpu = pick_gpu(gpu);
        let vendor = gpu.as_ref().and_then(|g| g.vendor);
        let available = available_encoders();
        let order: Vec<&'static str> = match on {
            EncoderDevice::Gpu => encoder_order_linux(codec, vendor, &available),
            EncoderDevice::Cpu => CPU_ENCODERS
                .iter()
                .filter_map(|n| available.iter().copied().find(|a| a == n))
                .collect(),
        };
        let mut attempts = Vec::new();
        for name in order {
            match Self::open(gpu.as_ref(), name, w, h, fps, kbps) {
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
        gpu: Option<&GpuInfo>,
        name: &'static str,
        w: u32,
        h: u32,
        fps: u32,
        kbps: u32,
    ) -> Result<Self> {
        let input = if name.ends_with("_vaapi") {
            Input::Vaapi
        } else if name.ends_with("_nvenc") {
            Input::Memory(ff::AVPixelFormat::AV_PIX_FMT_BGR0)
        } else {
            Input::Memory(ff::AVPixelFormat::AV_PIX_FMT_YUV420P)
        };
        let state = UploadState {
            input,
            w,
            h,
            vaapi: ptr::null_mut(),
            frames: ptr::null_mut(),
            drm: ptr::null_mut(),
            node: CString::default(),
            sws: ptr::null_mut(),
            sws_key: (0, 0, false),
            no_bars: false,
            dma: None,
            dma_broken: false,
        };
        let mut enc = Self {
            name,
            skipped: Vec::new(),
            gpu: None,
            ctx: ptr::null_mut(),
            frame: ptr::null_mut(),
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
            uploader: Arc::new(Uploader {
                state: Mutex::new(state),
            }),
        };
        // In caso d'errore `Drop` libera quanto già allocato.
        unsafe { enc.init(gpu, w, h, fps, kbps)? };
        Ok(enc)
    }

    unsafe fn init(
        &mut self,
        gpu: Option<&GpuInfo>,
        w: u32,
        h: u32,
        fps: u32,
        kbps: u32,
    ) -> Result<()> {
        unsafe {
            let mut st = self
                .uploader
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let input = st.input;
            if input == Input::Vaapi {
                let node = gpu
                    .map(|g| g.node.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "/dev/dri/renderD128".into());
                let cnode = CString::new(node.clone())?;
                st.node = cnode.clone();
                check(
                    ff::av_hwdevice_ctx_create(
                        &mut st.vaapi,
                        ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI,
                        cnode.as_ptr(),
                        ptr::null_mut(),
                        0,
                    ),
                    &format!("device VAAPI su {node}"),
                )?;
                st.frames = ff::av_hwframe_ctx_alloc(st.vaapi);
                if st.frames.is_null() {
                    bail!("av_hwframe_ctx_alloc");
                }
                let fc = (*st.frames).data as *mut ff::AVHWFramesContext;
                (*fc).format = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
                (*fc).sw_format = ff::AVPixelFormat::AV_PIX_FMT_NV12;
                (*fc).width = w as i32;
                (*fc).height = h as i32;
                (*fc).initial_pool_size = POOL_FRAMES;
                check(ff::av_hwframe_ctx_init(st.frames), "pool VAAPI")?;
            }

            let cname = CString::new(self.name)?;
            let codec = ff::avcodec_find_encoder_by_name(cname.as_ptr());
            if codec.is_null() {
                bail!("encoder non trovato");
            }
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
                match input {
                    Input::Vaapi => {
                        c.pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
                        c.sw_pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_NV12;
                        c.hw_frames_ctx = ff::av_buffer_ref(st.frames);
                        if c.hw_frames_ctx.is_null() {
                            bail!("av_buffer_ref");
                        }
                    }
                    Input::Memory(f) => {
                        c.pix_fmt = f;
                        c.thread_count = 0;
                    }
                }
                let mut opts: *mut ff::AVDictionary = ptr::null_mut();
                let mut set = |k: &str, v: &str| -> Result<()> {
                    let (k, v) = (CString::new(k)?, CString::new(v)?);
                    check(
                        ff::av_dict_set(&mut opts, k.as_ptr(), v.as_ptr(), 0),
                        "av_dict_set",
                    )?;
                    Ok(())
                };
                if self.name.ends_with("_vaapi") {
                    set("rc_mode", "CBR")?;
                    if tuned {
                        // Qualità più alta a parità di bitrate dove il driver lo
                        // consente (Mesa: preset di qualità).
                        set("quality", "0")?;
                    }
                } else if self.name.ends_with("_nvenc") {
                    set("rc", "cbr")?;
                    set("forced-idr", "1")?;
                    if tuned {
                        set("spatial-aq", "1")?;
                        set("temporal-aq", "1")?;
                    }
                } else if self.name == "libopenh264" {
                    set("rc_mode", "bitrate")?;
                }
                let ret = ff::avcodec_open2(self.ctx, codec, &mut opts);
                ff::av_dict_free(&mut opts);
                if ret >= 0 {
                    break;
                }
                ff::avcodec_free_context(&mut self.ctx);
                if !tuned {
                    check(ret, "avcodec_open2")?;
                }
            }
            drop(st);
            self.params.codec_id = (*codec).id;
            self.params.extradata = extradata(self.ctx);
            self.frame = ff::av_frame_alloc();
            self.pkt = ff::av_packet_alloc();
            if self.frame.is_null() || self.pkt.is_null() {
                bail!("allocazione frame/pacchetto");
            }
        }
        Ok(())
    }

    /// Nome FFmpeg dell'encoder scelto (es. `hevc_vaapi`).
    pub fn name(&self) -> &str {
        self.name
    }

    pub fn gpu(&self) -> Option<&GpuInfo> {
        self.gpu.as_ref()
    }

    pub fn skipped(&self) -> &[String] {
        &self.skipped
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    pub fn params(&self) -> VideoParams {
        self.params.clone()
    }

    /// Convertitore dei frame della cattura per questo encoder.
    pub fn uploader(&self) -> Arc<Uploader> {
        self.uploader.clone()
    }

    /// Invia `f` all'encoder e restituisce i pacchetti pronti. Un frame con
    /// `time_us` non successivo al precedente viene ignorato.
    pub fn encode(&mut self, f: &GpuFrame) -> Result<Vec<Packet>> {
        if self.last_pts.is_some_and(|last| f.time_us <= last) {
            return Ok(Vec::new());
        }
        unsafe {
            ff::av_frame_unref(self.frame);
            check(ff::av_frame_ref(self.frame, f.frame.0), "av_frame_ref")?;
            (*self.frame).pts = f.time_us;
            (*self.frame).duration = self.frame_us;
            (*self.frame).pict_type = ff::AVPictureType::AV_PICTURE_TYPE_NONE;
            (*self.frame).flags &= !ff::AV_FRAME_FLAG_KEY;
            if self.sent_frames.is_multiple_of(self.fps) {
                (*self.frame).pict_type = ff::AVPictureType::AV_PICTURE_TYPE_I;
                (*self.frame).flags |= ff::AV_FRAME_FLAG_KEY;
            }
            let mut packets = Vec::new();
            let mut ret = ff::avcodec_send_frame(self.ctx, self.frame);
            if ret == ff::AVERROR(crate::EAGAIN) {
                packets = receive_packets(self.ctx, self.pkt, VIDEO_STREAM, crate::US, 0)?;
                ret = ff::avcodec_send_frame(self.ctx, self.frame);
                if ret < 0 && !packets.is_empty() {
                    let msg = format!("avcodec_send_frame: {} ({ret})", crate::av_err(ret));
                    eprintln!("clipping-media: frame scartato da {}: {msg}", self.name);
                    self.last_error = Some(msg);
                    ff::av_frame_unref(self.frame);
                    self.fix_durations(&mut packets);
                    return Ok(packets);
                }
            }
            ff::av_frame_unref(self.frame);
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

    /// Fine del flusso: i pacchetti ancora nell'encoder.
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
            ff::av_frame_free(&mut self.frame);
            ff::avcodec_free_context(&mut self.ctx);
        }
    }
}

/// Nome leggibile di un device FFmpeg, per i messaggi.
#[allow(dead_code)]
fn device_name(t: ff::AVHWDeviceType) -> String {
    // SAFETY: restituisce una stringa statica o null.
    unsafe {
        let p = ff::av_hwdevice_get_type_name(t);
        if p.is_null() {
            String::from("?")
        } else {
            CStr::from_ptr(p).to_string_lossy().into_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fourcc_codes() {
        assert_eq!(fourcc::XRGB8888, 0x3432_5258);
        assert_eq!(fourcc::ABGR8888, 0x3432_4241);
    }

    #[test]
    fn memory_path_cpu() {
        // OpenH264 in memoria: niente GPU necessaria.
        if !available_encoders().contains(&"libopenh264") {
            return;
        }
        let mut enc = VideoEncoder::new(None, 64, 48, 30, Codec::H264, 1_000, EncoderDevice::Cpu)
            .expect("encoder CPU");
        let up = enc.uploader();
        assert!(!up.wants_dmabuf());
        let px = vec![128u8; 80 * 4 * 60];
        let mut n = 0;
        for i in 0..40 {
            let f = up
                .upload(
                    &InFrame::Memory {
                        data: &px,
                        stride: 80 * 4,
                        width: 80,
                        height: 60,
                        rgb_order: false,
                    },
                    i * 33_333,
                )
                .expect("upload");
            n += enc.encode(&f).expect("encode").len();
        }
        n += enc.flush().expect("flush").len();
        assert!(n > 0);
    }

    /// Registra 20 frame BGR `color` di una finestra `win` in una clip `out`,
    /// la rilegge e dà il primo frame BGRA.
    fn round_trip(name: &str, win: (u32, u32), out: (u32, u32), color: [u8; 3]) -> Vec<u8> {
        let mut enc = VideoEncoder::new(
            None,
            out.0,
            out.1,
            30,
            Codec::H264,
            4_000,
            EncoderDevice::Cpu,
        )
        .expect("encoder CPU");
        let up = enc.uploader();
        let px: Vec<u8> = [color[0], color[1], color[2], 0].repeat((win.0 * win.1) as usize);
        let mut packets = Vec::new();
        for i in 0..20 {
            let frame = InFrame::Memory {
                data: &px,
                stride: win.0 as usize * 4,
                width: win.0,
                height: win.1,
                rgb_order: false,
            };
            let f = up.upload(&frame, i * 33_333).expect("upload");
            packets.extend(enc.encode(&f).expect("encode"));
        }
        packets.extend(enc.flush().expect("flush"));
        let path = std::env::temp_dir().join(format!("clipping-{}-{name}.mp4", std::process::id()));
        let info = crate::StreamInfo {
            video: enc.params(),
            audio: Vec::new(),
        };
        crate::write_mp4(&path, &info, &packets).expect("mp4");
        let mut r = crate::Reader::open(&path, None).expect("apertura");
        let bgra = loop {
            match r.read().expect("lettura").expect("nessun frame") {
                crate::Sample::Video { bgra, .. } => break bgra,
                _ => continue,
            }
        };
        drop(r);
        let _ = std::fs::remove_file(&path);
        bgra.to_vec()
    }

    fn assert_near(px: &[u8], want: [u8; 3], what: &str) {
        let ok = px.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 6);
        assert!(ok, "{what}: {:?} invece di {want:?}", &px[..3]);
    }

    #[test]
    fn colors_survive_the_round_trip() {
        if !available_encoders().contains(&"libopenh264") {
            return;
        }
        for (name, bgr) in [
            ("verde", [0, 192, 0]),
            ("pelle", [128, 160, 224]),
            ("rosso", [0, 0, 255]),
        ] {
            let px = round_trip(name, (320, 180), (320, 180), bgr);
            let mid = (90 * 320 + 160) * 4;
            assert_near(&px[mid..], bgr, name);
        }
    }

    #[test]
    fn window_of_another_shape_gets_black_bars() {
        if !available_encoders().contains(&"libopenh264") {
            return;
        }
        // 4:3 in 16:9: immagine larga 240 al centro di 320.
        let red = [0, 0, 255];
        let px = round_trip("bande", (400, 300), (320, 180), red);
        let at = |x: usize, y: usize| &px[(y * 320 + x) * 4..];
        assert_near(at(10, 90), [0, 0, 0], "banda sinistra");
        assert_near(at(309, 90), [0, 0, 0], "banda destra");
        assert_near(at(60, 5), red, "immagine");
        assert_near(at(260, 175), red, "immagine");
    }
}
