//! Frame decodificati in D3D11 (NV12/P010) → BGRA scalato, su GPU con
//! `ID3D11VideoProcessor`, poi letti in RAM da una texture staging.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr;

use anyhow::{Context, Result, anyhow, bail};
use ffmpeg_sys_next as ff;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::core::Interface;

use crate::video_enc::AVD3D11VADeviceContext;

/// Ingresso YCbCr BT.709 (bit 2) range 16–235 (bit 4–5 = 1).
const CS_709_LIMITED: u32 = (1 << 2) | (1 << 4);
/// Ingresso YCbCr BT.601 range 16–235.
const CS_601_LIMITED: u32 = 1 << 4;
/// Uscita RGB full range.
const CS_RGB_FULL: u32 = 0;

/// Copie in RAM che la GPU può avere in corso insieme.
const SLOTS: usize = 3;

/// Oltre questo numero di view in cache la cache si svuota.
const MAX_VIEWS: usize = 64;

struct Proc {
    key: (u32, u32),
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    output_view: ID3D11VideoProcessorOutputView,
    matrix: u32,
}

pub(crate) struct GpuOut {
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    ctx: ID3D11DeviceContext,
    lock: Option<unsafe extern "C" fn(*mut c_void)>,
    unlock: Option<unsafe extern "C" fn(*mut c_void)>,
    lock_ctx: *mut c_void,
    device: ID3D11Device,
    staging_desc: D3D11_TEXTURE2D_DESC,
    out_size: (u32, u32),
    target: ID3D11Texture2D,
    /// La prima c'è sempre, le altre nascono se servono a `submit`.
    staging: Vec<ID3D11Texture2D>,
    /// Prossima texture per `submit`, e quelle in corso dalla più vecchia.
    next: usize,
    busy: VecDeque<usize>,
    proc: Option<Proc>,
    inputs: Vec<((usize, u32), ID3D11VideoProcessorInputView)>,
    /// Tiene vivo il device FFmpeg finché servono lock e contesto.
    _device_ref: DeviceRef,
}

struct DeviceRef(*mut ff::AVBufferRef);

impl Drop for DeviceRef {
    fn drop(&mut self) {
        // SAFETY: riferimento preso con av_buffer_ref.
        unsafe { ff::av_buffer_unref(&mut self.0) };
    }
}

impl GpuOut {
    /// Usa il device D3D11 di FFmpeg (`hw_device`), uscita BGRA `w`×`h`.
    pub(crate) fn new(hw_device: *mut ff::AVBufferRef, w: u32, h: u32) -> Result<GpuOut> {
        if hw_device.is_null() {
            bail!("nessun device D3D11");
        }
        // SAFETY: hw_device è un AVHWDeviceContext D3D11VA inizializzato.
        unsafe {
            let device_ref = DeviceRef(ff::av_buffer_ref(hw_device));
            let hw = (*hw_device).data as *mut ff::AVHWDeviceContext;
            let d3d = &*((*hw).hwctx as *const AVD3D11VADeviceContext);
            let device = ID3D11Device::from_raw_borrowed(&d3d.device)
                .ok_or_else(|| anyhow!("device D3D11 nullo"))?
                .clone();
            let vdev: ID3D11VideoDevice = device.cast().context("ID3D11VideoDevice")?;
            let ctx = device
                .GetImmediateContext()
                .context("GetImmediateContext")?;
            let vctx: ID3D11VideoContext = ctx.cast().context("ID3D11VideoContext")?;
            let desc = |usage, bind: u32, cpu: u32| D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: usage,
                BindFlags: bind,
                CPUAccessFlags: cpu,
                MiscFlags: 0,
            };
            let mut target = None;
            device
                .CreateTexture2D(
                    &desc(D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET.0 as u32, 0),
                    None,
                    Some(&mut target),
                )
                .context("CreateTexture2D BGRA")?;
            let mut staging = None;
            let staging_desc = desc(D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32);
            device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                .context("CreateTexture2D staging")?;
            Ok(GpuOut {
                vdev,
                vctx,
                ctx,
                lock: d3d.lock,
                unlock: d3d.unlock,
                lock_ctx: d3d.lock_ctx,
                out_size: (w, h),
                target: target.context("texture nulla")?,
                staging: vec![staging.context("staging nulla")?],
                staging_desc,
                device,
                next: 0,
                busy: VecDeque::new(),
                proc: None,
                inputs: Vec::new(),
                _device_ref: device_ref,
            })
        }
    }

    /// Converte un frame `AV_PIX_FMT_D3D11` (data[0] = texture, data[1] = indice).
    pub(crate) fn convert(&mut self, frame: *const ff::AVFrame) -> Result<Vec<u8>> {
        self.busy.clear();
        self.next = 0;
        self.submit(frame)?;
        self.collect()
    }

    /// Come `convert` ma senza aspettare la GPU: il risultato, in ordine, lo
    /// dà `collect`. Al massimo `SLOTS` in corso.
    pub(crate) fn submit(&mut self, frame: *const ff::AVFrame) -> Result<()> {
        if self.busy.len() >= SLOTS {
            bail!("troppe copie in corso");
        }
        // SAFETY: frame D3D11 valido; il contesto immediato è usato solo con
        // il lock del device FFmpeg preso.
        unsafe {
            let f = &*frame;
            let tex = ID3D11Texture2D::from_raw_borrowed(&(f.data[0] as *mut c_void))
                .ok_or_else(|| anyhow!("texture del frame nulla"))?
                .clone();
            let index = f.data[1] as usize as u32;
            let matrix = match f.colorspace {
                ff::AVColorSpace::AVCOL_SPC_BT470BG | ff::AVColorSpace::AVCOL_SPC_SMPTE170M => {
                    CS_601_LIMITED
                }
                _ => CS_709_LIMITED,
            };
            if let Some(l) = self.lock {
                l(self.lock_ctx);
            }
            let r = self.blit(&tex, index, f.width as u32, f.height as u32, matrix);
            if let Some(u) = self.unlock {
                u(self.lock_ctx);
            }
            r
        }
    }

    /// Dimentica le copie in corso.
    pub(crate) fn forget(&mut self) {
        self.busy.clear();
    }

    /// Il più vecchio dei `submit`; aspetta che la GPU l'abbia finito.
    pub(crate) fn collect(&mut self) -> Result<Vec<u8>> {
        let slot = self.busy.pop_front().context("nessuna copia in corso")?;
        // SAFETY: come in `submit`.
        unsafe {
            if let Some(l) = self.lock {
                l(self.lock_ctx);
            }
            let r = self.read(slot);
            if let Some(u) = self.unlock {
                u(self.lock_ctx);
            }
            r
        }
    }

    unsafe fn blit(
        &mut self,
        tex: &ID3D11Texture2D,
        index: u32,
        src_w: u32,
        src_h: u32,
        matrix: u32,
    ) -> Result<()> {
        unsafe {
            if self.proc.as_ref().map(|p| p.key) != Some((src_w, src_h)) {
                self.proc = Some(self.make_proc(src_w, src_h)?);
                self.inputs.clear();
            }
            let input = self.input_view(tex, index)?;
            let Some(p) = &mut self.proc else {
                unreachable!()
            };
            if p.matrix != matrix {
                let cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: matrix };
                self.vctx
                    .VideoProcessorSetStreamColorSpace(&p.processor, 0, &cs);
                p.matrix = matrix;
            }
            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(input)),
                ..Default::default()
            };
            let streams = [stream];
            let res = self
                .vctx
                .VideoProcessorBlt(&p.processor, &p.output_view, 0, &streams);
            let [mut stream] = streams;
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
            res.context("VideoProcessorBlt")?;
            let slot = self.next;
            if slot == self.staging.len() {
                let mut t = None;
                self.device
                    .CreateTexture2D(&self.staging_desc, None, Some(&mut t))
                    .context("CreateTexture2D staging")?;
                self.staging.push(t.context("staging nulla")?);
            }
            self.ctx.CopyResource(&self.staging[slot], &self.target);
            // Parte subito, non quando qualcuno aspetta il risultato.
            self.ctx.Flush();
            self.busy.push_back(slot);
            self.next = (slot + 1) % SLOTS;
            Ok(())
        }
    }

    unsafe fn read(&mut self, slot: usize) -> Result<Vec<u8>> {
        unsafe {
            let staging = &self.staging[slot];
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut map))
                .context("Map staging BGRA")?;
            let (w, h) = self.out_size;
            let row = (w * 4) as usize;
            let mut out = vec![0u8; row * h as usize];
            let src = map.pData as *const u8;
            for y in 0..h as usize {
                ptr::copy_nonoverlapping(
                    src.add(y * map.RowPitch as usize),
                    out.as_mut_ptr().add(y * row),
                    row,
                );
            }
            self.ctx.Unmap(staging, 0);
            // Il video processor scrive di norma alfa opaco: il giro su tutti
            // i pixel solo se un driver lascia l'alfa a zero.
            if out.get(3).is_some_and(|&a| a != 255) {
                for px in out.chunks_exact_mut(4) {
                    px[3] = 255;
                }
            }
            Ok(out)
        }
    }

    unsafe fn make_proc(&self, src_w: u32, src_h: u32) -> Result<Proc> {
        unsafe {
            let (w, h) = self.out_size;
            let rate = DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            };
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: src_w,
                InputHeight: src_h,
                OutputFrameRate: rate,
                OutputWidth: w,
                OutputHeight: h,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let enumerator = self
                .vdev
                .CreateVideoProcessorEnumerator(&desc)
                .context("CreateVideoProcessorEnumerator")?;
            let processor = self
                .vdev
                .CreateVideoProcessor(&enumerator, 0)
                .context("CreateVideoProcessor")?;
            let src = RECT {
                left: 0,
                top: 0,
                right: src_w as i32,
                bottom: src_h as i32,
            };
            let dst = RECT {
                left: 0,
                top: 0,
                right: w as i32,
                bottom: h as i32,
            };
            let vc = &self.vctx;
            vc.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            vc.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src));
            vc.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst));
            vc.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst));
            vc.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let cs_in = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: CS_709_LIMITED,
            };
            let cs_out = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: CS_RGB_FULL,
            };
            vc.VideoProcessorSetStreamColorSpace(&processor, 0, &cs_in);
            vc.VideoProcessorSetOutputColorSpace(&processor, &cs_out);
            let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut ov = None;
            self.vdev
                .CreateVideoProcessorOutputView(&self.target, &enumerator, &ov_desc, Some(&mut ov))
                .context("CreateVideoProcessorOutputView")?;
            Ok(Proc {
                key: (src_w, src_h),
                enumerator,
                processor,
                output_view: ov.context("output view nulla")?,
                matrix: CS_709_LIMITED,
            })
        }
    }

    unsafe fn input_view(
        &mut self,
        tex: &ID3D11Texture2D,
        index: u32,
    ) -> Result<ID3D11VideoProcessorInputView> {
        let key = (tex.as_raw() as usize, index);
        if let Some((_, v)) = self.inputs.iter().find(|(k, _)| *k == key) {
            return Ok(v.clone());
        }
        let Some(p) = &self.proc else { unreachable!() };
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: index,
                },
            },
        };
        let mut view = None;
        unsafe {
            self.vdev
                .CreateVideoProcessorInputView(tex, &p.enumerator, &desc, Some(&mut view))
                .context("CreateVideoProcessorInputView")?;
        }
        let view = view.context("input view nulla")?;
        if self.inputs.len() >= MAX_VIEWS {
            self.inputs.clear();
        }
        self.inputs.push((key, view.clone()));
        Ok(view)
    }
}
