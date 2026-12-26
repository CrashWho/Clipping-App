//! Export del progetto: stesso compositor e stesso mix dell'anteprima
//! (`scene_at`, `mix_at`), encoder hardware del motore e MP4 scritto a
//! flusso. Annullato o fallito non lascia file.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
#[cfg(windows)]
use clipping_capture::Frame;
use clipping_core::config::{Codec, EncoderDevice};
use clipping_core::playback::{MIX_RATE, us_to_frame};
use clipping_core::project::{Project, Source};
use clipping_core::scene::{LayerSrc, audio_items, mix_at, scene_at};
#[cfg(windows)]
use clipping_gfx::create_device;
use clipping_gfx::{Compositor, DrawLayer};
use clipping_media::{AacEncoder, AudioPick, Mp4Writer, Reader, Sample, StreamInfo, VideoEncoder};

use super::grade::Luts;
use super::preview::{ASrc, load_image};
use super::text;

/// Campioni per canale per blocco audio (un frame AAC).
const AUDIO_BLOCK: usize = 1024;
/// Le sorgenti audio finite da più di così si chiudono.
const AUDIO_KEEP_US: i64 = 1_000_000;

pub struct ExportJob {
    pub out: PathBuf,
    pub upload: bool,
    total_us: i64,
    progress: Arc<AtomicI64>,
    cancel: Arc<AtomicBool>,
    result: Arc<Mutex<Option<Result<(), String>>>>,
}

/// Export in corso: uno alla volta. Vive fuori dall'editor, così continua
/// se si chiude l'editor o la finestra.
static CURRENT: Mutex<Option<Arc<ExportJob>>> = Mutex::new(None);

fn slot() -> std::sync::MutexGuard<'static, Option<Arc<ExportJob>>> {
    CURRENT.lock().unwrap_or_else(|e| e.into_inner())
}

/// L'export in corso, o finito e non ancora raccolto con [`take_finished`].
pub fn current() -> Option<Arc<ExportJob>> {
    slot().clone()
}

/// Un export sta ancora scrivendo.
pub fn busy() -> bool {
    slot().as_ref().is_some_and(|j| j.finished().is_none())
}

/// L'export finito col suo esito; il posto torna libero.
pub fn take_finished() -> Option<(Arc<ExportJob>, Result<(), String>)> {
    let mut s = slot();
    let res = s.as_ref()?.finished()?;
    s.take().map(|j| (j, res))
}

impl ExportJob {
    /// Avvia l'export; `None` se ce n'è già uno.
    pub fn start(
        p: Project,
        out: PathBuf,
        codec: Codec,
        mbps: u32,
        upload: bool,
    ) -> Option<Arc<ExportJob>> {
        let mut slot = slot();
        if slot.is_some() {
            return None;
        }
        let progress = Arc::new(AtomicI64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let result = Arc::new(Mutex::new(None));
        let total_us = p.duration_us();
        let (pr, ca, re, o) = (
            progress.clone(),
            cancel.clone(),
            result.clone(),
            out.clone(),
        );
        let spawned = std::thread::Builder::new()
            .name("clipping-export".into())
            .spawn(move || {
                // Nome vero solo a file finito: la libreria non vede mai un
                // export a metà.
                let tmp = clipping_core::fsutil::tmp_of(&o);
                let done = run(&p, &tmp, codec, mbps, &pr, &ca)
                    .and_then(|()| Ok(std::fs::rename(&tmp, &o)?))
                    .inspect_err(|_| {
                        let _ = std::fs::remove_file(&tmp);
                    });
                let r = done.map_err(|e| {
                    if ca.load(Ordering::Acquire) {
                        "annullato".to_string()
                    } else {
                        crate::log_msg(&format!("export: {e:#}"));
                        format!("{e:#}")
                    }
                });
                *re.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
            });
        if let Err(e) = spawned {
            *result.lock().unwrap_or_else(|e| e.into_inner()) = Some(Err(e.to_string()));
        }
        let job = Arc::new(ExportJob {
            out,
            upload,
            total_us,
            progress,
            cancel,
            result,
        });
        *slot = Some(job.clone());
        Some(job)
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Release);
    }

    pub fn fraction(&self) -> f32 {
        if self.total_us <= 0 {
            return 0.0;
        }
        (self.progress.load(Ordering::Acquire) as f32 / self.total_us as f32).clamp(0.0, 1.0)
    }

    /// Esito, una volta finito.
    pub fn finished(&self) -> Option<Result<(), String>> {
        self.result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Decodifica in avanti di un elemento video, a piena risoluzione.
struct Dec {
    reader: Reader,
    /// Durata di un frame della sorgente.
    frame_us: i64,
    /// Tempo nel file dell'ultimo frame dato.
    last: Option<i64>,
    ended: bool,
}

impl Dec {
    fn open(path: &Path, at: i64) -> Result<Dec> {
        let mut reader = Reader::open_with(path, None, true, AudioPick::None)
            .with_context(|| format!("apertura di {}", path.display()))?;
        if at > 0 {
            let _ = reader.seek(at);
        }
        let frame_us = 1_000_000 / reader.fps.max(1) as i64;
        Ok(Dec {
            reader,
            frame_us,
            last: None,
            ended: false,
        })
    }

    /// Frame da mostrare a `want` (tempo nel file) se è cambiato dall'ultimo.
    fn frame_at(&mut self, want: i64) -> Result<Option<(u32, u32, Vec<u8>)>> {
        let half = self.frame_us / 2;
        if self.ended || self.last.is_some_and(|l| want <= l + half) {
            return Ok(None);
        }
        let mut got = None;
        loop {
            match self.reader.read()? {
                Some(Sample::Video { pts_us, bgra }) => {
                    let done = pts_us + half >= want;
                    got = Some((pts_us, self.reader.width, self.reader.height, bgra));
                    if done {
                        break;
                    }
                }
                Some(_) => {}
                None => {
                    self.ended = true;
                    break;
                }
            }
        }
        Ok(got.map(|(pts, w, h, bgra)| {
            self.last = Some(pts);
            (w, h, bgra)
        }))
    }
}

fn run(
    p: &Project,
    out: &Path,
    codec: Codec,
    mbps: u32,
    progress: &AtomicI64,
    cancel: &AtomicBool,
) -> Result<()> {
    let (w, h) = ((p.width & !1).max(2), (p.height & !1).max(2));
    let fps = i64::from(p.fps.max(1));
    #[cfg(windows)]
    let device = create_device()?;
    #[cfg(windows)]
    let mut comp = Compositor::new(&device, (p.width.max(1), p.height.max(1)), (w, h))?;
    #[cfg(not(windows))]
    let mut comp = Compositor::create((p.width.max(1), p.height.max(1)), (w, h))?;
    let kbps = mbps.max(1) * 1000;
    #[cfg(windows)]
    let gpu = &device;
    #[cfg(not(windows))]
    let gpu = None;
    let mut enc = VideoEncoder::new(gpu, w, h, p.fps.max(1), codec, kbps, EncoderDevice::Gpu)
        .or_else(|e| {
            crate::log_msg(&format!("export: nessun encoder GPU ({e:#}), provo la CPU"));
            VideoEncoder::new(gpu, w, h, p.fps.max(1), codec, kbps, EncoderDevice::Cpu)
        })
        .context("encoder video")?;
    // Linux: il frame composto torna in memoria e l'encoder lo ricarica
    // (VAAPI/NVENC); niente texture condivise fra wgpu e FFmpeg.
    #[cfg(not(windows))]
    let uploader = enc.uploader();
    #[cfg(not(windows))]
    let mut bgra_out = Vec::new();
    crate::log_msg(&format!("export: encoder {} a {w}×{h}", enc.name()));
    let mut aac = if audio_items(p).is_empty() {
        None
    } else {
        Some(AacEncoder::new(1).context("encoder AAC")?)
    };
    let info = StreamInfo {
        video: enc.params(),
        audio: aac.iter().map(|a| a.params()).collect(),
    };
    let mut writer = Mp4Writer::create(out, &info)?;

    let total = p.duration_us().max(p.frame_us());
    let frames = (total * fps + 999_999) / 1_000_000;
    let mut dec: HashMap<u64, Dec> = HashMap::new();
    let mut tex: HashMap<u64, (u32, u32)> = HashMap::new();
    let mut asrc: HashMap<u64, ASrc> = HashMap::new();
    let mut audio_done: u64 = 0;
    let mut luts = Luts::default();
    for i in 0..frames {
        if cancel.load(Ordering::Acquire) {
            bail!("annullato");
        }
        let t = i * 1_000_000 / fps;
        let scene = scene_at(p, t);
        // Sorgenti e texture solo per i livelli di questo frame (RAM).
        let on = |id: &u64| scene.layers.iter().any(|l| l.item_id == *id);
        dec.retain(|id, _| on(id));
        if tex.keys().any(|id| !on(id)) {
            tex.retain(|id, _| on(id));
            comp.retain(|id| tex.contains_key(&id));
        }
        let mut layers = Vec::with_capacity(scene.layers.len());
        for l in &scene.layers {
            let Some(it) = p.item(l.item_id) else {
                continue;
            };
            match &l.src {
                LayerSrc::Video(path) => {
                    let d = match dec.entry(it.id) {
                        Entry::Occupied(e) => e.into_mut(),
                        Entry::Vacant(e) => e.insert(Dec::open(path, l.src_us)?),
                    };
                    if let Some((fw, fh, bgra)) = d.frame_at(l.src_us)? {
                        comp.upload(it.id, fw, fh, &bgra)?;
                        tex.insert(it.id, (fw, fh));
                    }
                }
                LayerSrc::Image(path) => {
                    if let Entry::Vacant(e) = tex.entry(it.id) {
                        let (iw, ih, bgra) = load_image(path, u32::MAX)
                            .with_context(|| format!("immagine {}", path.display()))?;
                        comp.upload(it.id, iw, ih, &bgra)?;
                        e.insert((iw, ih));
                    }
                }
                LayerSrc::Text(_) => {
                    if let (Source::Text { style, .. }, Entry::Vacant(e)) =
                        (&it.source, tex.entry(it.id))
                    {
                        let (tw, th, bgra) = text::render(style, 1.0).context("titolo")?;
                        comp.upload(it.id, tw, th, &bgra)?;
                        e.insert((tw, th));
                    }
                }
            }
            if let Some(&(tw, _)) = tex.get(&it.id) {
                let (nw, _) = it.source.size();
                layers.push(DrawLayer {
                    slot: it.id,
                    x: l.x,
                    y: l.y,
                    scale: l.scale * nw as f32 / tw.max(1) as f32,
                    rotation_deg: l.rotation,
                    opacity: l.opacity,
                    grade: luts.draw_grade(&l.grade, &mut comp),
                    wipe: l.wipe(),
                });
            }
        }
        comp.draw(&layers)?;
        #[cfg(windows)]
        let frame = Frame {
            texture: comp.target().clone(),
            width: w,
            height: h,
            time_us: t,
        };
        #[cfg(not(windows))]
        let frame = {
            comp.read_bgra(&mut bgra_out)?;
            uploader.upload(
                &clipping_media::InFrame::Memory {
                    data: &bgra_out,
                    stride: w as usize * 4,
                    width: w,
                    height: h,
                    rgb_order: false,
                },
                t,
            )?
        };
        for pk in enc.encode(&frame)? {
            writer.write(&pk)?;
        }
        // Audio fino alla fine di questo frame.
        if let Some(a) = aac.as_mut() {
            let until = us_to_frame(((i + 1) * 1_000_000 / fps).min(total));
            while audio_done < until {
                let at = (audio_done * 1_000_000 / MIX_RATE) as i64;
                let mix = mix_at(p, at, AUDIO_BLOCK, |it, from, n| {
                    let stream = match &it.source {
                        Source::Audio { stream, .. } => *stream,
                        _ => 0,
                    };
                    asrc.entry(it.id).or_insert_with(|| ASrc::new(stream)).fill(
                        it.source.path(),
                        from,
                        n,
                    )
                });
                for pk in a.encode(&mix, at)? {
                    writer.write(&pk)?;
                }
                audio_done += AUDIO_BLOCK as u64;
            }
            let now = (audio_done * 1_000_000 / MIX_RATE) as i64;
            asrc.retain(|id, _| {
                p.item(*id)
                    .is_some_and(|it| it.end_us() + AUDIO_KEEP_US > now)
            });
        }
        progress.store(t, Ordering::Release);
    }
    for pk in enc.flush()? {
        writer.write(&pk)?;
    }
    if let Some(a) = aac.as_mut() {
        for pk in a.flush()? {
            writer.write(&pk)?;
        }
    }
    writer.finish()?;
    progress.store(total, Ordering::Release);
    Ok(())
}
