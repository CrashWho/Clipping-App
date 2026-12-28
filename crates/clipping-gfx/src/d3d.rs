//! Implementazione D3D11.

use std::collections::HashMap;

use anyhow::{Context, Result, bail};

use crate::{DrawKey, DrawLayer, MAX_LUTS};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, ID3DBlob,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::core::{Interface, PCSTR, s};

const SHADERS: &str = include_str!("shaders.hlsl");

/// Device D3D11 hardware con supporto BGRA e video (l'export passa la
/// texture composta all'encoder sullo stesso device), protetto per l'uso da
/// più thread come quello della cattura.
pub fn create_device() -> Result<ID3D11Device> {
    let mut device = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .context("D3D11CreateDevice")?;
    }
    let device: ID3D11Device = device.context("device D3D11 assente")?;
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
    Ok(device)
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LayerCb {
    rect: [f32; 4],
    misc: [f32; 4],
    /// Moltiplicatore esposizione, contrasto, saturazione, vignettatura.
    grade0: [f32; 4],
    /// Temperatura, tinta, intensità LUT, correzione attiva (0/1).
    grade1: [f32; 4],
    /// Dominio della LUT (min, max) e lato.
    lut_min: [f32; 4],
    /// Dominio max della LUT; `w` = avanzamento della tendina (−1 = nessuna).
    lut_max: [f32; 4],
    /// Colore di sfondo da togliere e soglia (−1 = nessuno).
    key0: [f32; 4],
    /// Larghezza del bordo sfumato.
    key1: [f32; 4],
}

struct Lut {
    srv: ID3D11ShaderResourceView,
    size: u32,
    min: [f32; 3],
    max: [f32; 3],
    /// Contatore d'uso per scegliere quale togliere.
    used: u64,
}

struct Slot {
    w: u32,
    h: u32,
    tex: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
}

struct Target {
    w: u32,
    h: u32,
    tex: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    staging: ID3D11Texture2D,
}

pub struct Compositor {
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cb: ID3D11Buffer,
    sampler: ID3D11SamplerState,
    blend: ID3D11BlendState,
    raster: ID3D11RasterizerState,
    canvas: (u32, u32),
    target: Target,
    slots: HashMap<u64, Slot>,
    luts: HashMap<u64, Lut>,
    lut_clock: u64,
}

impl Compositor {
    /// Device proprio e compositor in un passo (anteprima).
    pub fn create(canvas: (u32, u32), out: (u32, u32)) -> Result<Compositor> {
        Compositor::new(&create_device()?, canvas, out)
    }

    /// `canvas` = risoluzione della scena; `out` = risoluzione dell'uscita.
    pub fn new(device: &ID3D11Device, canvas: (u32, u32), out: (u32, u32)) -> Result<Compositor> {
        unsafe {
            let ctx = device.GetImmediateContext().context("contesto D3D11")?;
            let vs_blob = compile("vs_main", "vs_5_0")?;
            let ps_blob = compile("ps_main", "ps_5_0")?;
            let mut vs = None;
            device.CreateVertexShader(blob_bytes(&vs_blob), None, Some(&mut vs))?;
            let mut ps = None;
            device.CreatePixelShader(blob_bytes(&ps_blob), None, Some(&mut ps))?;
            let mut cb = None;
            device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: size_of::<LayerCb>() as u32,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut cb),
            )?;
            let mut sampler = None;
            device.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                },
                Some(&mut sampler),
            )?;
            let mut bd = D3D11_BLEND_DESC::default();
            bd.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut blend = None;
            device.CreateBlendState(&bd, Some(&mut blend))?;
            let mut raster = None;
            device.CreateRasterizerState(
                &D3D11_RASTERIZER_DESC {
                    FillMode: D3D11_FILL_SOLID,
                    CullMode: D3D11_CULL_NONE,
                    DepthClipEnable: true.into(),
                    ..Default::default()
                },
                Some(&mut raster),
            )?;
            Ok(Compositor {
                device: device.clone(),
                ctx,
                vs: vs.context("vertex shader")?,
                ps: ps.context("pixel shader")?,
                cb: cb.context("constant buffer")?,
                sampler: sampler.context("sampler")?,
                blend: blend.context("blend")?,
                raster: raster.context("rasterizer")?,
                canvas,
                target: make_target(device, out)?,
                slots: HashMap::new(),
                luts: HashMap::new(),
                lut_clock: 0,
            })
        }
    }

    /// Cambia la risoluzione dell'uscita (solo la texture di destinazione).
    pub fn set_out(&mut self, out: (u32, u32)) -> Result<()> {
        if (self.target.w, self.target.h) != out {
            self.target = make_target(&self.device, out)?;
        }
        Ok(())
    }

    pub fn out_size(&self) -> (u32, u32) {
        (self.target.w, self.target.h)
    }

    /// Carica un frame BGRA (stride `w * 4`) nello slot; la texture si
    /// riusa finché la misura non cambia.
    pub fn upload(&mut self, slot: u64, w: u32, h: u32, bgra: &[u8]) -> Result<()> {
        if bgra.len() < (w * h * 4) as usize {
            bail!("frame troppo corto: {} byte per {w}×{h}", bgra.len());
        }
        let fresh = !matches!(self.slots.get(&slot), Some(s) if s.w == w && s.h == h);
        if fresh {
            // DYNAMIC + Map(WRITE_DISCARD): con UpdateSubresource il driver
            // copiava ogni frame in memoria propria e la RAM saliva a GB.
            let tex = texture(
                &self.device,
                w,
                h,
                D3D11_USAGE_DYNAMIC,
                D3D11_BIND_SHADER_RESOURCE.0 as u32,
                D3D11_CPU_ACCESS_WRITE.0 as u32,
            )?;
            let mut srv = None;
            unsafe {
                self.device
                    .CreateShaderResourceView(&tex, None, Some(&mut srv))?
            };
            self.slots.insert(
                slot,
                Slot {
                    w,
                    h,
                    tex,
                    srv: srv.context("SRV")?,
                },
            );
        }
        let s = &self.slots[&slot];
        let row = (w * 4) as usize;
        unsafe {
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .Map(&s.tex, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut m))
                .context("Map texture")?;
            let dst = m.pData as *mut u8;
            for y in 0..h as usize {
                std::ptr::copy_nonoverlapping(
                    bgra.as_ptr().add(y * row),
                    dst.add(y * m.RowPitch as usize),
                    row,
                );
            }
            self.ctx.Unmap(&s.tex, 0);
        }
        Ok(())
    }

    pub fn has_lut(&self, key: u64) -> bool {
        self.luts.contains_key(&key)
    }

    /// Carica una LUT 3D (`size³` colori, rosso più veloce) come texture
    /// float; oltre `MAX_LUTS` esce la meno usata.
    pub fn load_lut(
        &mut self,
        key: u64,
        size: u32,
        (min, max): ([f32; 3], [f32; 3]),
        data: &[[f32; 3]],
    ) -> Result<()> {
        let n = size as usize;
        if size < 2 || data.len() != n * n * n {
            bail!("LUT {size}³ con {} colori", data.len());
        }
        // Half float: il filtro trilineare è garantito (con float32 no).
        let one = crate::f16_bits(1.0);
        let texels: Vec<[u16; 4]> = data
            .iter()
            .map(|c| {
                [
                    crate::f16_bits(c[0]),
                    crate::f16_bits(c[1]),
                    crate::f16_bits(c[2]),
                    one,
                ]
            })
            .collect();
        let desc = D3D11_TEXTURE3D_DESC {
            Width: size,
            Height: size,
            Depth: size,
            MipLevels: 1,
            Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: texels.as_ptr().cast(),
            SysMemPitch: size * 8,
            SysMemSlicePitch: size * size * 8,
        };
        let mut tex = None;
        let mut srv = None;
        unsafe {
            self.device
                .CreateTexture3D(&desc, Some(&init), Some(&mut tex))
                .context("texture LUT")?;
            let tex: ID3D11Texture3D = tex.context("texture LUT")?;
            self.device
                .CreateShaderResourceView(&tex, None, Some(&mut srv))?;
        }
        while self.luts.len() >= MAX_LUTS {
            let Some(old) = self
                .luts
                .iter()
                .min_by_key(|(_, l)| l.used)
                .map(|(k, _)| *k)
            else {
                break;
            };
            self.luts.remove(&old);
        }
        self.lut_clock += 1;
        self.luts.insert(
            key,
            Lut {
                srv: srv.context("SRV LUT")?,
                size,
                min,
                max,
                used: self.lut_clock,
            },
        );
        Ok(())
    }

    /// Libera la texture di uno slot.
    pub fn release(&mut self, slot: u64) {
        self.slots.remove(&slot);
    }

    /// Libera gli slot che non sono in `keep`.
    pub fn retain(&mut self, keep: impl Fn(u64) -> bool) {
        self.slots.retain(|k, _| keep(*k));
    }

    /// Disegna i livelli dal basso verso l'alto su sfondo nero. Gli slot
    /// senza texture si saltano.
    pub fn draw(&mut self, layers: &[DrawLayer]) -> Result<()> {
        let (cw, ch) = (self.canvas.0 as f32, self.canvas.1 as f32);
        unsafe {
            let ctx = &self.ctx;
            ctx.ClearRenderTargetView(&self.target.rtv, &[0.0, 0.0, 0.0, 1.0]);
            ctx.OMSetRenderTargets(Some(&[Some(self.target.rtv.clone())]), None);
            ctx.OMSetBlendState(&self.blend, None, 0xffff_ffff);
            ctx.RSSetState(&self.raster);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: self.target.w as f32,
                Height: self.target.h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            }]));
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.VSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.cb.clone())]));
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            for l in layers {
                let Some(s) = self.slots.get(&l.slot) else {
                    continue;
                };
                if l.opacity <= 0.0 || l.scale <= 0.0 {
                    continue;
                }
                let g = &l.grade;
                self.lut_clock += 1;
                let lut = g.lut.filter(|_| g.lut_mix > 0.0).and_then(|k| {
                    let lut = self.luts.get_mut(&k)?;
                    lut.used = self.lut_clock;
                    Some(&*lut)
                });
                let (key0, key1) = DrawKey::params(l.key);
                let data = LayerCb {
                    rect: [l.x, l.y, s.w as f32 * l.scale, s.h as f32 * l.scale],
                    misc: [l.rotation_deg.to_radians(), l.opacity.min(1.0), cw, ch],
                    grade0: [
                        g.exposure.exp2(),
                        g.contrast,
                        g.saturation,
                        g.vignette.clamp(0.0, 1.0),
                    ],
                    grade1: [
                        g.temperature,
                        g.tint,
                        if lut.is_some() {
                            g.lut_mix.clamp(0.0, 1.0)
                        } else {
                            0.0
                        },
                        if g.is_neutral() && lut.is_none() {
                            0.0
                        } else {
                            1.0
                        },
                    ],
                    lut_min: lut
                        .map_or([0.0; 4], |t| [t.min[0], t.min[1], t.min[2], t.size as f32]),
                    lut_max: {
                        let m = lut.map_or([1.0; 3], |t| [t.max[0], t.max[1], t.max[2]]);
                        [m[0], m[1], m[2], l.wipe.map_or(-1.0, |w| w.clamp(0.0, 1.0))]
                    },
                    key0,
                    key1,
                };
                ctx.UpdateSubresource(&self.cb, 0, None, (&raw const data).cast(), 0, 0);
                ctx.PSSetShaderResources(
                    0,
                    Some(&[Some(s.srv.clone()), lut.map(|t| t.srv.clone())]),
                );
                ctx.Draw(4, 0);
            }
            ctx.PSSetShaderResources(0, Some(&[None, None]));
        }
        Ok(())
    }

    /// Copia l'ultimo `draw` in `out` (BGRA top-down, stride `w * 4`).
    pub fn read_bgra(&mut self, out: &mut Vec<u8>) -> Result<()> {
        let t = &self.target;
        let row = (t.w * 4) as usize;
        out.resize(row * t.h as usize, 0);
        unsafe {
            self.ctx.CopyResource(&t.staging, &t.tex);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx
                .Map(&t.staging, 0, D3D11_MAP_READ, 0, Some(&mut m))
                .context("Map staging")?;
            let src = m.pData as *const u8;
            for y in 0..t.h as usize {
                std::ptr::copy_nonoverlapping(
                    src.add(y * m.RowPitch as usize),
                    out.as_mut_ptr().add(y * row),
                    row,
                );
            }
            self.ctx.Unmap(&t.staging, 0);
        }
        Ok(())
    }

    /// Texture con l'ultimo `draw` (per l'export, che la codifica senza
    /// passare dalla CPU).
    pub fn target(&self) -> &ID3D11Texture2D {
        &self.target.tex
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }
}

fn make_target(device: &ID3D11Device, (w, h): (u32, u32)) -> Result<Target> {
    let tex = texture(
        device,
        w,
        h,
        D3D11_USAGE_DEFAULT,
        (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        0,
    )?;
    let staging = texture(
        device,
        w,
        h,
        D3D11_USAGE_STAGING,
        0,
        D3D11_CPU_ACCESS_READ.0 as u32,
    )?;
    let mut rtv = None;
    unsafe { device.CreateRenderTargetView(&tex, None, Some(&mut rtv))? };
    Ok(Target {
        w,
        h,
        tex,
        rtv: rtv.context("RTV")?,
        staging,
    })
}

fn texture(
    device: &ID3D11Device,
    w: u32,
    h: u32,
    usage: D3D11_USAGE,
    bind: u32,
    cpu: u32,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w.max(1),
        Height: h.max(1),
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
    let mut tex = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex))? };
    tex.with_context(|| format!("texture {w}×{h}"))
}

fn compile(entry: &str, target: &str) -> Result<ID3DBlob> {
    let entry = std::ffi::CString::new(entry)?;
    let target = std::ffi::CString::new(target)?;
    let mut code = None;
    let mut errors = None;
    let r = unsafe {
        D3DCompile(
            SHADERS.as_ptr().cast(),
            SHADERS.len(),
            s!("shaders.hlsl"),
            None,
            None,
            PCSTR(entry.as_ptr().cast()),
            PCSTR(target.as_ptr().cast()),
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(e) = r {
        let msg = errors
            .map(|b| String::from_utf8_lossy(unsafe { blob_bytes(&b) }).into_owned())
            .unwrap_or_default();
        bail!("compilazione shader {entry:?}: {e} {msg}");
    }
    code.context("shader vuoto")
}

unsafe fn blob_bytes(b: &ID3DBlob) -> &[u8] {
    unsafe { std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()) }
}

#[cfg(test)]
mod tests {
    /// Gli shader compilano (in CI, senza GPU: D3DCompile non serve un device).
    #[test]
    fn shaders_compile() {
        super::compile("vs_main", "vs_5_0").unwrap();
        super::compile("ps_main", "ps_5_0").unwrap();
    }
}
