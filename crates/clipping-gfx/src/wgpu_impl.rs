//! Implementazione wgpu (Vulkan) per Linux: stessa API e stesso risultato
//! del compositor D3D11 di Windows.

use std::collections::HashMap;

use anyhow::{Context, Result, anyhow, bail};

use crate::{DrawKey, DrawLayer, MAX_LUTS};

const SHADER: &str = include_str!("shaders.wgsl");
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;
/// Allineamento degli offset dinamici dei buffer uniform.
const UNIFORM_STRIDE: u64 = 256;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct LayerCb {
    rect: [f32; 4],
    misc: [f32; 4],
    grade0: [f32; 4],
    grade1: [f32; 4],
    lut_min: [f32; 4],
    lut_max: [f32; 4],
    key0: [f32; 4],
    key1: [f32; 4],
}

impl LayerCb {
    fn bytes(&self) -> &[u8] {
        // SAFETY: struttura `repr(C)` di soli f32, senza padding.
        unsafe { std::slice::from_raw_parts((self as *const Self).cast::<u8>(), size_of::<Self>()) }
    }
}

struct Lut {
    view: wgpu::TextureView,
    size: u32,
    min: [f32; 3],
    max: [f32; 3],
    used: u64,
}

struct Slot {
    w: u32,
    h: u32,
    tex: wgpu::Texture,
    view: wgpu::TextureView,
}

struct Target {
    w: u32,
    h: u32,
    tex: wgpu::Texture,
    view: wgpu::TextureView,
    /// Buffer di lettura (righe allineate a 256 byte).
    readback: wgpu::Buffer,
    padded_row: u32,
}

pub struct Compositor {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    /// LUT 2×2×2 vuota per i livelli senza LUT (il binding serve sempre).
    no_lut: wgpu::TextureView,
    uniforms: wgpu::Buffer,
    uniform_slots: u64,
    canvas: (u32, u32),
    target: Target,
    slots: HashMap<u64, Slot>,
    luts: HashMap<u64, Lut>,
    lut_clock: u64,
}

fn device() -> Result<(wgpu::Device, wgpu::Queue)> {
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::VULKAN | wgpu::Backends::GL;
    let instance = wgpu::Instance::new(desc);
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        force_fallback_adapter: false,
        compatible_surface: None,
        apply_limit_buckets: false,
    }))
    .map_err(|e| anyhow!("nessuna GPU per il compositor: {e}"))?;
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("clipping-compositor"),
        required_features: wgpu::Features::empty(),
        required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
        ..Default::default()
    }))
    .context("device wgpu")?;
    Ok((device, queue))
}

impl Compositor {
    /// Device proprio e compositor in un passo.
    pub fn create(canvas: (u32, u32), out: (u32, u32)) -> Result<Compositor> {
        let (device, queue) = device()?;
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("compositor"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("layer"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(size_of::<LayerCb>() as u64),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D3,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compositor"),
            bind_group_layouts: &[Some(&layout)],
            ..Default::default()
        });
        let blend = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        };
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("compositor"),
            layout: Some(&pl),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: FORMAT,
                    blend: Some(wgpu::BlendState {
                        color: blend,
                        alpha: blend,
                    }),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                cull_mode: None,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("lineare"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        let no_lut = lut_texture(&device, &queue, 2, &[[0u16; 4]; 8])?;
        let uniform_slots = 16;
        let uniforms = uniform_buffer(&device, uniform_slots);
        let target = make_target(&device, out);
        Ok(Compositor {
            device,
            queue,
            pipeline,
            layout,
            sampler,
            no_lut,
            uniforms,
            uniform_slots,
            canvas,
            target,
            slots: HashMap::new(),
            luts: HashMap::new(),
            lut_clock: 0,
        })
    }

    pub fn set_out(&mut self, out: (u32, u32)) -> Result<()> {
        if (self.target.w, self.target.h) != out {
            self.target = make_target(&self.device, out);
        }
        Ok(())
    }

    pub fn out_size(&self) -> (u32, u32) {
        (self.target.w, self.target.h)
    }

    /// Carica un frame BGRA (stride `w * 4`) nello slot.
    pub fn upload(&mut self, slot: u64, w: u32, h: u32, bgra: &[u8]) -> Result<()> {
        if bgra.len() < (w * h * 4) as usize || w == 0 || h == 0 {
            bail!("frame troppo corto: {} byte per {w}×{h}", bgra.len());
        }
        let fresh = !matches!(self.slots.get(&slot), Some(s) if s.w == w && s.h == h);
        if fresh {
            let tex = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("livello"),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: FORMAT,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            let view = tex.create_view(&Default::default());
            self.slots.insert(slot, Slot { w, h, tex, view });
        }
        let s = &self.slots[&slot];
        self.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &s.tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &bgra[..(w * h * 4) as usize],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 4),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        Ok(())
    }

    pub fn has_lut(&self, key: u64) -> bool {
        self.luts.contains_key(&key)
    }

    /// Carica una LUT 3D (`size³` colori, rosso più veloce).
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
        let view = lut_texture(&self.device, &self.queue, size, &texels)?;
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
                view,
                size,
                min,
                max,
                used: self.lut_clock,
            },
        );
        Ok(())
    }

    pub fn release(&mut self, slot: u64) {
        self.slots.remove(&slot);
    }

    pub fn retain(&mut self, keep: impl Fn(u64) -> bool) {
        self.slots.retain(|k, _| keep(*k));
    }

    /// Disegna i livelli dal basso verso l'alto su sfondo nero.
    pub fn draw(&mut self, layers: &[DrawLayer]) -> Result<()> {
        let (cw, ch) = (self.canvas.0 as f32, self.canvas.1 as f32);
        let visible: Vec<&DrawLayer> = layers
            .iter()
            .filter(|l| self.slots.contains_key(&l.slot) && l.opacity > 0.0 && l.scale > 0.0)
            .collect();
        if visible.len() as u64 > self.uniform_slots {
            self.uniform_slots = (visible.len() as u64).next_power_of_two();
            self.uniforms = uniform_buffer(&self.device, self.uniform_slots);
        }
        let mut data = vec![0u8; (visible.len() as u64 * UNIFORM_STRIDE) as usize];
        let mut groups = Vec::with_capacity(visible.len());
        for (i, l) in visible.iter().enumerate() {
            let s = &self.slots[&l.slot];
            let g = &l.grade;
            self.lut_clock += 1;
            let clock = self.lut_clock;
            let lut = g.lut.filter(|_| g.lut_mix > 0.0).and_then(|k| {
                let lut = self.luts.get_mut(&k)?;
                lut.used = clock;
                Some(&*lut)
            });
            let (key0, key1) = DrawKey::params(l.key);
            let cb = LayerCb {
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
                lut_min: lut.map_or([0.0, 0.0, 0.0, 2.0], |t| {
                    [t.min[0], t.min[1], t.min[2], t.size as f32]
                }),
                lut_max: {
                    let m = lut.map_or([1.0; 3], |t| [t.max[0], t.max[1], t.max[2]]);
                    [m[0], m[1], m[2], l.wipe.map_or(-1.0, |w| w.clamp(0.0, 1.0))]
                },
                key0,
                key1,
            };
            let off = i * UNIFORM_STRIDE as usize;
            data[off..off + size_of::<LayerCb>()].copy_from_slice(cb.bytes());
            let lut_view = lut.map_or(&self.no_lut, |t| &t.view);
            groups.push(self.device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &self.uniforms,
                            offset: 0,
                            size: wgpu::BufferSize::new(size_of::<LayerCb>() as u64),
                        }),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&s.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::TextureView(lut_view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                ],
            }));
        }
        if !data.is_empty() {
            self.queue.write_buffer(&self.uniforms, 0, &data);
        }
        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        {
            let mut pass = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("compositor"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.target.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&self.pipeline);
            for (i, g) in groups.iter().enumerate() {
                pass.set_bind_group(0, g, &[(i as u64 * UNIFORM_STRIDE) as u32]);
                pass.draw(0..4, 0..1);
            }
        }
        self.queue.submit([enc.finish()]);
        Ok(())
    }

    /// Copia l'ultimo `draw` in `out` (BGRA top-down, stride `w * 4`).
    pub fn read_bgra(&mut self, out: &mut Vec<u8>) -> Result<()> {
        let t = &self.target;
        let mut enc = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: None });
        enc.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &t.tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &t.readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(t.padded_row),
                    rows_per_image: Some(t.h),
                },
            },
            wgpu::Extent3d {
                width: t.w,
                height: t.h,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit([enc.finish()]);
        let slice = t.readback.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        self.device
            .poll(wgpu::PollType::wait_indefinitely())
            .map_err(|e| anyhow!("attesa GPU: {e}"))?;
        rx.recv()
            .context("lettura GPU interrotta")?
            .map_err(|e| anyhow!("map del buffer: {e}"))?;
        {
            let mapped = slice
                .get_mapped_range()
                .map_err(|e| anyhow!("lettura del buffer: {e}"))?;
            let row = (t.w * 4) as usize;
            out.resize(row * t.h as usize, 0);
            for y in 0..t.h as usize {
                let src = y * t.padded_row as usize;
                out[y * row..(y + 1) * row].copy_from_slice(&mapped[src..src + row]);
            }
        }
        t.readback.unmap();
        Ok(())
    }
}

fn uniform_buffer(device: &wgpu::Device, slots: u64) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("livelli"),
        size: slots * UNIFORM_STRIDE,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn make_target(device: &wgpu::Device, (w, h): (u32, u32)) -> Target {
    let (w, h) = (w.max(1), h.max(1));
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("uscita"),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let view = tex.create_view(&Default::default());
    let padded_row =
        (w * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("lettura"),
        size: u64::from(padded_row) * u64::from(h),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    Target {
        w,
        h,
        tex,
        view,
        readback,
        padded_row,
    }
}

fn lut_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    size: u32,
    texels: &[[u16; 4]],
) -> Result<wgpu::TextureView> {
    if texels.len() != (size * size * size) as usize {
        bail!("LUT di misura sbagliata");
    }
    let extent = wgpu::Extent3d {
        width: size,
        height: size,
        depth_or_array_layers: size,
    };
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("LUT"),
        size: extent,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D3,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    // SAFETY: `[u16; 4]` è POD senza padding.
    let bytes = unsafe {
        std::slice::from_raw_parts(texels.as_ptr().cast::<u8>(), std::mem::size_of_val(texels))
    };
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &tex,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        bytes,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(size * 8),
            rows_per_image: Some(size),
        },
        extent,
    );
    Ok(tex.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D3),
        ..Default::default()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DrawGrade, DrawKey, DrawLayer};

    /// Lo shader WGSL è valido (naga, senza GPU).
    #[test]
    fn shader_parses() {
        let module = naga::front::wgsl::parse_str(SHADER).expect("WGSL");
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .expect("validazione");
    }

    /// Con una GPU (anche software, lavapipe) disegna un livello rosso.
    #[test]
    fn draws_layer_when_gpu_present() {
        let mut c = match Compositor::create((4, 4), (4, 4)) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("niente GPU, test saltato: {e:#}");
                return;
            }
        };
        let red = [0u8, 0, 255, 255].repeat(4);
        c.upload(1, 2, 2, &red).unwrap();
        c.draw(&[DrawLayer {
            slot: 1,
            x: 0.0,
            y: 0.0,
            scale: 2.0,
            rotation_deg: 0.0,
            opacity: 1.0,
            grade: DrawGrade::default(),
            key: None,
            wipe: None,
        }])
        .unwrap();
        let mut out = Vec::new();
        c.read_bgra(&mut out).unwrap();
        assert_eq!(out.len(), 4 * 4 * 4);
        assert_eq!(&out[0..4], &[0, 0, 255, 255]);
    }

    /// Rimpicciolendo di 4 volte una scacchiera fine esce grigio uniforme:
    /// nessun pixel saltato.
    #[test]
    fn shrinking_averages_all_pixels() {
        let Ok(mut c) = Compositor::create((32, 32), (8, 8)) else {
            eprintln!("niente GPU, test saltato");
            return;
        };
        // Una colonna bianca ogni quattro: la media è un quarto.
        let src: Vec<u8> = (0..32 * 32)
            .flat_map(|i| {
                let v = if i % 4 == 0 { 255 } else { 0 };
                [v, v, v, 255]
            })
            .collect();
        c.upload(1, 32, 32, &src).unwrap();
        c.draw(&[DrawLayer {
            slot: 1,
            x: 0.0,
            y: 0.0,
            scale: 1.0,
            rotation_deg: 0.0,
            opacity: 1.0,
            grade: DrawGrade::default(),
            key: None,
            wipe: None,
        }])
        .unwrap();
        let mut out = Vec::new();
        c.read_bgra(&mut out).unwrap();
        for px in out.chunks_exact(4) {
            assert!((i32::from(px[0]) - 64).abs() <= 3, "{px:?}");
        }
    }

    /// Il telo verde, anche in ombra, diventa trasparente; il soggetto no, e
    /// un bordo misto non resta verde.
    #[test]
    fn green_screen_goes_transparent() {
        let Ok(mut c) = Compositor::create((4, 1), (4, 1)) else {
            eprintln!("niente GPU, test saltato");
            return;
        };
        let blue_bg = [200u8, 0, 0, 255].repeat(4);
        c.upload(1, 4, 1, &blue_bg).unwrap();
        // Telo, telo in ombra, giallo, metà telo e metà bianco (BGRA).
        let px = [
            [64u8, 177, 0, 255],
            [48, 140, 0, 255],
            [50, 200, 255, 255],
            [160, 216, 128, 255],
        ];
        c.upload(2, 4, 1, &px.concat()).unwrap();
        let layer = |slot, key| DrawLayer {
            slot,
            x: 0.0,
            y: 0.0,
            scale: 1.0,
            rotation_deg: 0.0,
            opacity: 1.0,
            grade: DrawGrade::default(),
            key,
            wipe: None,
        };
        let key = DrawKey {
            color: [0.0, 177.0 / 255.0, 64.0 / 255.0],
            amount: 0.4,
            soft: 0.12,
        };
        c.draw(&[layer(1, None), layer(2, Some(key))]).unwrap();
        let mut out = Vec::new();
        c.read_bgra(&mut out).unwrap();
        let near = |i: usize, want: [i32; 3]| {
            let p = &out[i * 4..i * 4 + 3];
            assert!(
                p.iter()
                    .zip(want)
                    .all(|(a, b)| (i32::from(*a) - b).abs() <= 4),
                "{i}: {p:?}"
            );
        };
        near(0, [200, 0, 0]);
        near(1, [200, 0, 0]);
        near(2, [50, 200, 255]);
        let p = &out[12..15];
        assert!(p[1] <= p[0].max(p[2]) + 12, "riflesso verde: {p:?}");
    }
}
