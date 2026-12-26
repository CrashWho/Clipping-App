//! Conversione BGRA → NV12 su GPU con `ID3D11VideoProcessor`.
//!
//! Il risultato va in una texture del pool dell'`AVHWFramesContext`, così
//! l'encoder hardware riceve il frame senza passare dalla RAM.

use anyhow::{Context, Result};
use clipping_core::media_math::fit_rect;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEX2D_ARRAY_VPOV, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_YCbCrA,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2DARRAY, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_RATIONAL;
use windows::core::Interface;

/// Oltre questo numero di view in cache la cache viene svuotata (le view
/// tengono vive le texture: il pool della cattura cambia se cambia risoluzione).
const MAX_CACHED_VIEWS: usize = 64;

/// Spazio colore d'ingresso: RGB full range (bitfield tutto a zero).
const COLOR_SPACE_RGB_FULL: u32 = 0;
/// Spazio colore d'uscita: YCbCr BT.709 (bit 2), range nominale 16–235 (bit 4–5 = 1).
const COLOR_SPACE_YCBCR_709_LIMITED: u32 = (1 << 2) | (1 << 4);

struct Processor {
    input_size: (u32, u32),
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

/// Convertitore BGRA → NV12 per un formato d'uscita fisso.
pub(crate) struct Converter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    context: ID3D11DeviceContext,
    out_size: (u32, u32),
    fps: u32,
    processor: Option<Processor>,
    /// View d'ingresso per texture (puntatore COM).
    inputs: Vec<(usize, ID3D11VideoProcessorInputView)>,
    /// View d'uscita per (texture, indice nell'array).
    outputs: Vec<((usize, u32), ID3D11VideoProcessorOutputView)>,
}

impl Converter {
    pub(crate) fn new(device: &ID3D11Device, out_w: u32, out_h: u32, fps: u32) -> Result<Self> {
        unsafe {
            let video_device: ID3D11VideoDevice = device
                .cast()
                .context("ID3D11VideoDevice (device senza video support?)")?;
            let context = device
                .GetImmediateContext()
                .context("GetImmediateContext")?;
            let video_context: ID3D11VideoContext = context.cast().context("ID3D11VideoContext")?;
            Ok(Self {
                video_device,
                video_context,
                context,
                out_size: (out_w, out_h),
                fps,
                processor: None,
                inputs: Vec::new(),
                outputs: Vec::new(),
            })
        }
    }

    /// Converte `src` (BGRA, `src_w`×`src_h`) nella fetta `dst_index` di `dst`
    /// (NV12), scalando all'uscita (vedi `fit_rect`). Il lavoro è solo accodato sul contesto
    /// immediato (poi `Flush`): i comandi successivi sulla stessa texture
    /// sorgente (la copia del prossimo frame catturato) restano ordinati dopo.
    pub(crate) fn convert(
        &mut self,
        src: &ID3D11Texture2D,
        src_w: u32,
        src_h: u32,
        dst: &ID3D11Texture2D,
        dst_index: u32,
    ) -> Result<()> {
        if self.processor.as_ref().map(|p| p.input_size) != Some((src_w, src_h)) {
            self.processor = Some(self.create_processor(src_w, src_h)?);
            self.inputs.clear();
            self.outputs.clear();
        }
        let input = self.input_view(src)?;
        let output = self.output_view(dst, dst_index)?;
        let Some(p) = &self.processor else {
            unreachable!()
        };
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(input)),
            ..Default::default()
        };
        let streams = [stream];
        let result = unsafe {
            self.video_context
                .VideoProcessorBlt(&p.processor, &output, 0, &streams)
        };
        let [mut stream] = streams;
        // SAFETY: rilascia il riferimento preso con `Some(input)` qui sopra.
        unsafe { std::mem::ManuallyDrop::drop(&mut stream.pInputSurface) };
        result.context("VideoProcessorBlt")?;
        unsafe { self.context.Flush() };
        Ok(())
    }

    fn create_processor(&self, src_w: u32, src_h: u32) -> Result<Processor> {
        let (out_w, out_h) = self.out_size;
        let rate = DXGI_RATIONAL {
            Numerator: self.fps,
            Denominator: 1,
        };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: src_w,
            InputHeight: src_h,
            OutputFrameRate: rate,
            OutputWidth: out_w,
            OutputHeight: out_h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        unsafe {
            let enumerator = self
                .video_device
                .CreateVideoProcessorEnumerator(&desc)
                .context("CreateVideoProcessorEnumerator")?;
            let processor = self
                .video_device
                .CreateVideoProcessor(&enumerator, 0)
                .context("CreateVideoProcessor")?;
            let vc = &self.video_context;
            let src_rect = RECT {
                left: 0,
                top: 0,
                right: src_w as i32,
                bottom: src_h as i32,
            };
            let target = RECT {
                left: 0,
                top: 0,
                right: out_w as i32,
                bottom: out_h as i32,
            };
            // Finestra di forma diversa dal monitor: bande nere, mai deformata.
            let (x, y, w, h) = fit_rect((src_w, src_h), (out_w, out_h));
            let dst_rect = RECT {
                left: x as i32,
                top: y as i32,
                right: (x + w) as i32,
                bottom: (y + h) as i32,
            };
            vc.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            vc.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
            vc.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
            vc.VideoProcessorSetOutputTargetRect(&processor, true, Some(&target));
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    YCbCr: D3D11_VIDEO_COLOR_YCbCrA {
                        Y: 16.0 / 255.0,
                        Cb: 0.5,
                        Cr: 0.5,
                        A: 1.0,
                    },
                },
            };
            vc.VideoProcessorSetOutputBackgroundColor(&processor, true, &black);
            vc.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            let input_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: COLOR_SPACE_RGB_FULL,
            };
            let output_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                _bitfield: COLOR_SPACE_YCBCR_709_LIMITED,
            };
            vc.VideoProcessorSetStreamColorSpace(&processor, 0, &input_cs);
            vc.VideoProcessorSetOutputColorSpace(&processor, &output_cs);
            Ok(Processor {
                input_size: (src_w, src_h),
                enumerator,
                processor,
            })
        }
    }

    fn input_view(&mut self, src: &ID3D11Texture2D) -> Result<ID3D11VideoProcessorInputView> {
        let key = src.as_raw() as usize;
        if let Some((_, v)) = self.inputs.iter().find(|(k, _)| *k == key) {
            return Ok(v.clone());
        }
        let Some(p) = &self.processor else {
            unreachable!()
        };
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut view = None;
        unsafe {
            self.video_device
                .CreateVideoProcessorInputView(src, &p.enumerator, &desc, Some(&mut view))
                .context("CreateVideoProcessorInputView")?;
        }
        let view = view.context("input view nulla")?;
        if self.inputs.len() >= MAX_CACHED_VIEWS {
            self.inputs.clear();
        }
        self.inputs.push((key, view.clone()));
        Ok(view)
    }

    fn output_view(
        &mut self,
        dst: &ID3D11Texture2D,
        index: u32,
    ) -> Result<ID3D11VideoProcessorOutputView> {
        let key = (dst.as_raw() as usize, index);
        if let Some((_, v)) = self.outputs.iter().find(|(k, _)| *k == key) {
            return Ok(v.clone());
        }
        let Some(p) = &self.processor else {
            unreachable!()
        };
        let mut tex_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { dst.GetDesc(&mut tex_desc) };
        let desc = if tex_desc.ArraySize > 1 {
            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2DARRAY,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2DArray: D3D11_TEX2D_ARRAY_VPOV {
                        MipSlice: 0,
                        FirstArraySlice: index,
                        ArraySize: 1,
                    },
                },
            }
        } else {
            D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            }
        };
        let mut view = None;
        unsafe {
            self.video_device
                .CreateVideoProcessorOutputView(dst, &p.enumerator, &desc, Some(&mut view))
                .context("CreateVideoProcessorOutputView")?;
        }
        let view = view.context("output view nulla")?;
        if self.outputs.len() >= MAX_CACHED_VIEWS {
            self.outputs.clear();
        }
        self.outputs.push((key, view.clone()));
        Ok(view)
    }
}
