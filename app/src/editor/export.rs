//! Export del progetto: stesso compositor e stesso mix dell'anteprima
//! (`scene_at`, `mix_at`), encoder hardware del motore e file scritto a
//! flusso. Annullato o fallito non lascia file.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
#[cfg(windows)]
use clipping_capture::Frame;
use clipping_core::config::{Codec, Container, EncoderDevice};
use clipping_core::export::Plan;
use clipping_core::playback::{MIX_RATE, us_to_frame};
use clipping_core::project::{Project, Source};
use clipping_core::scene::{LayerSrc, audio_items, mix_at, scene_at};
#[cfg(windows)]
use clipping_gfx::create_device;
use clipping_gfx::{Compositor, DrawLayer};
use clipping_media::{AacEncoder, AudioPick, ClipWriter, Reader, Sample, StreamInfo, VideoEncoder};

use super::gif::GifPlayer;
use super::grade::Luts;
use super::preview::{ASrc, draw_key, load_image};
use super::text;

/// Campioni per canale per blocco audio (un frame AAC).
const AUDIO_BLOCK: usize = 1024;
/// Le sorgenti audio finite da più di così si chiudono.
const AUDIO_KEEP_US: i64 = 1_000_000;

/// Come scrivere il file: formato, misure, fps, codec e bitrate scelti.
#[derive(Debug, Clone, Copy)]
pub struct Output {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: Codec,
    pub mbps: u32,
    pub container: Container,
}

impl Output {
    pub fn new(p: Plan, container: Container) -> Self {
        Output {
            width: p.width,
            height: p.height,
            fps: p.fps,
            codec: p.codec,
            mbps: p.mbps,
            container,
        }
    }
}

pub struct ExportJob {
    pub out: PathBuf,
    pub upload: bool,
    /// Titolo della clip esportata; `None` = il nome del gioco.
    pub title: Option<String>,
    /// File del montaggio esportato.
    pub montage: Option<PathBuf>,
    total_us: i64,
    started: Instant,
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
        to: Output,
        upload: bool,
        title: Option<String>,
        montage: Option<PathBuf>,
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
                let done = run(&p, &tmp, to, &pr, &ca)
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
            title,
            montage,
            total_us,
            started: Instant::now(),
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

    /// Avanzamento da mostrare: "42%, circa 25 s".
    pub fn status(&self) -> String {
        let f = self.fraction();
        match time_left(f, self.started.elapsed()) {
            Some(left) => format!("{:.0}%, {left}", f * 100.0),
            None => format!("{:.0}%", f * 100.0),
        }
    }

    /// Esito, una volta finito.
    pub fn finished(&self) -> Option<Result<(), String>> {
        self.result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Quanto manca, se il resto va come la parte `f` già fatta in `elapsed`.
/// Niente finché è presto per dirlo.
fn time_left(f: f32, elapsed: Duration) -> Option<String> {
    if f < 0.01 || f >= 1.0 || elapsed < Duration::from_secs(2) {
        return None;
    }
    let secs = elapsed.as_secs_f32() * (1.0 - f) / f;
    // Arrotondato, così non balla a ogni frame.
    Some(match secs.ceil() as u64 {
        0..=5 => "pochi secondi".into(),
        s @ 6..=55 => format!("circa {} s", s.div_ceil(5) * 5),
        s => match (s + 30) / 60 {
            m @ 0..=59 => format!("circa {} min", m.max(1)),
            m => format!("circa {} h {} min", m / 60, m % 60),
        },
    })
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
        // Accelerato: i frame in mezzo non si vedono.
        self.reader.skip_to(want);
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
    to: Output,
    progress: &AtomicI64,
    cancel: &AtomicBool,
) -> Result<()> {
    let (w, h) = ((to.width & !1).max(2), (to.height & !1).max(2));
    let rate = to.fps.max(1);
    let fps = i64::from(rate);
    // Export ingrandito: i titoli si disegnano già grandi, non sgranati.
    // Oltre il doppio le righe lunghe andrebbero a capo prima.
    let text_k = (h as f32 / p.height.max(1) as f32).clamp(1.0, 2.0);
    #[cfg(windows)]
    let device = create_device()?;
    #[cfg(windows)]
    let mut comp = Compositor::new(&device, (p.width.max(1), p.height.max(1)), (w, h))?;
    #[cfg(not(windows))]
    let mut comp = Compositor::create((p.width.max(1), p.height.max(1)), (w, h))?;
    let kbps = to.mbps.max(1) * 1000;
    #[cfg(windows)]
    let gpu = &device;
    #[cfg(not(windows))]
    let gpu = None;
    let mut enc = VideoEncoder::new(gpu, w, h, rate, to.codec, kbps, EncoderDevice::Gpu)
        .or_else(|e| {
            crate::log_msg(&format!("export: nessun encoder GPU ({e:#}), provo la CPU"));
            VideoEncoder::new(gpu, w, h, rate, to.codec, kbps, EncoderDevice::Cpu)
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
    let mut writer = ClipWriter::create(out, to.container, &info)?;

    let total = p.duration_us().max(p.frame_us());
    let frames = (total * fps + 999_999) / 1_000_000;
    let mut dec: HashMap<u64, Dec> = HashMap::new();
    let mut gifs: HashMap<u64, GifPlayer> = HashMap::new();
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
        gifs.retain(|id, _| on(id));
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
                LayerSrc::Gif(path) => {
                    let (g, fresh) = match gifs.entry(it.id) {
                        Entry::Occupied(e) => (e.into_mut(), false),
                        Entry::Vacant(e) => {
                            let g = GifPlayer::open(path)
                                .with_context(|| format!("GIF {}", path.display()))?;
                            (e.insert(g), true)
                        }
                    };
                    if g.go(l.src_us)? || fresh {
                        let i = g.image();
                        comp.upload(it.id, i.width(), i.height(), i)?;
                        tex.insert(it.id, i.dimensions());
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
                        let (tw, th, bgra) = text::render(style, text_k).context("titolo")?;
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
                    key: draw_key(l.chroma),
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
                    asrc.entry(it.id)
                        .or_insert_with(|| ASrc::new(stream))
                        .fill_item(it, from, n)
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

/// Prove vere, con encoder e compositor: servono `ffmpeg` nel PATH e una GPU
/// (o lavapipe). `cargo test -p clipping export:: -- --ignored`.
#[cfg(test)]
mod tests {
    #[test]
    fn time_left_is_rounded() {
        let left = |f, s| super::time_left(f, std::time::Duration::from_secs(s));
        assert_eq!(left(0.5, 1), None);
        assert_eq!(left(0.001, 10), None);
        assert_eq!(left(0.5, 22).as_deref(), Some("circa 25 s"));
        assert_eq!(left(0.9, 18).as_deref(), Some("pochi secondi"));
        assert_eq!(left(0.5, 57).as_deref(), Some("circa 1 min"));
        assert_eq!(left(0.25, 60).as_deref(), Some("circa 3 min"));
        assert_eq!(left(0.01, 60).as_deref(), Some("circa 1 h 39 min"));
        assert_eq!(left(1.0, 60), None);
    }

    use std::process::Command;

    use clipping_core::montage::Piece;
    use clipping_core::project::{Item, TrackKind};

    use super::*;

    const S: i64 = 1_000_000;

    /// 4 s: nota a 440 Hz e immagine nera; fra 1 e 1,2 s la nota è forte e
    /// l'immagine bianca.
    fn clip(dir: &Path, name: &str, size: &str, fps: u32, tracks: usize) -> PathBuf {
        let out = dir.join(name);
        let mut c = Command::new("ffmpeg");
        c.args(["-v", "error", "-y", "-f", "lavfi", "-i"]);
        c.arg(format!(
            "color=black:s={size}:r={fps}:d=4,drawbox=c=white:t=fill:enable='gte(t,1)*lt(t,1.2)'"
        ));
        c.args(["-f", "lavfi", "-i"]).arg(
            "aevalsrc='(0.1+0.6*gte(t,1)*lt(t,1.2))*sin(2*PI*440*t)|\
             (0.1+0.6*gte(t,1)*lt(t,1.2))*sin(2*PI*440*t)':s=48000:d=4",
        );
        c.args(["-map", "0:v"]);
        for _ in 0..tracks {
            c.args(["-map", "1:a"]);
        }
        c.args(["-pix_fmt", "yuv420p", "-c:a", "aac"]).arg(&out);
        assert!(c.status().unwrap().success());
        out
    }

    struct Seen {
        size: (u32, u32),
        frames: usize,
        /// Primo frame bianco e primo campione forte.
        flash: Vec<i64>,
        loud: Vec<i64>,
        hz: f32,
        dur_us: i64,
    }

    /// Esporta `p` e guarda cosa c'è nel file.
    fn export(p: &Project, out: &Path) -> Seen {
        export_to(p, out, p.width, p.height, p.fps)
    }

    fn export_to(p: &Project, out: &Path, width: u32, height: u32, fps: u32) -> Seen {
        run(
            p,
            out,
            Output {
                width,
                height,
                fps,
                codec: Codec::H264,
                mbps: 8,
                container: Container::of(out).unwrap(),
            },
            &AtomicI64::new(0),
            &AtomicBool::new(false),
        )
        .unwrap();
        let mut r = Reader::open_with(out, None, true, AudioPick::Only(0)).unwrap();
        let (mut frames, mut flash, mut loud) = (0, Vec::new(), Vec::new());
        let (mut white, mut left, mut at0) = (false, Vec::new(), None);
        loop {
            match r.read().unwrap() {
                Some(Sample::Video { pts_us, bgra }) => {
                    frames += 1;
                    let mid = (r.height / 2 * r.width + r.width / 2) as usize * 4;
                    let on = bgra[mid] > 128;
                    if on && !white {
                        flash.push(pts_us);
                    }
                    white = on;
                }
                Some(Sample::Audio { pts_us, pcm, .. }) => {
                    at0.get_or_insert(pts_us);
                    left.extend(pcm.chunks(2).map(|f| f[0]));
                }
                None => break,
            }
        }
        let time = |i: usize| at0.unwrap_or(0) + i as i64 * S / MIX_RATE as i64;
        let mut last = usize::MAX;
        for (i, s) in left.iter().enumerate() {
            if s.abs() > 0.4 {
                // Silenzio da più di mezzo secondo: un colpo nuovo.
                if last == usize::MAX || i - last > 10_000 {
                    loud.push(time(i));
                }
                last = i;
            }
        }
        // Periodi della nota; la soglia lascia fuori il rumore dell'AAC.
        let (mut ups, mut low) = (Vec::new(), false);
        for (i, v) in left.iter().enumerate() {
            if *v < -0.03 {
                low = true;
            } else if *v > 0.03 && low {
                low = false;
                ups.push(i);
            }
        }
        Seen {
            size: (r.width, r.height),
            frames,
            flash,
            loud,
            hz: (ups.len() - 1) as f32 * MIX_RATE as f32 / (ups[ups.len() - 1] - ups[0]) as f32,
            dur_us: r.duration_us,
        }
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("clipping-exp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    #[ignore = "servono ffmpeg e una GPU"]
    fn other_size_and_fps_keep_sync() {
        let d = dir("size");
        let src = clip(&d, "a.mp4", "320x180", 60, 1);
        let p = Project::from_clip(&src, 320, 180, 60, 4 * S, 1);
        for (w, h, fps) in [(640, 360, 60), (160, 90, 60), (640, 360, 30)] {
            let c = Container::ALL[(w / 160 + fps / 30) as usize % 3];
            let seen = export_to(&p, &d.join(format!("out.{}", c.ext())), w, h, fps);
            assert_eq!(seen.size, (w, h));
            assert!((seen.frames as i64 - 4 * i64::from(fps)).abs() <= 1);
            assert_eq!((seen.flash.len(), seen.loud.len()), (1, 1));
            assert!((seen.flash[0] - S).abs() < 50_000, "{:?}", seen.flash);
            assert!((seen.loud[0] - S).abs() < 50_000, "{:?}", seen.loud);
            assert!((seen.dur_us - 4 * S).abs() < 60_000);
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    #[ignore = "servono ffmpeg e una GPU"]
    fn speed_keeps_pitch_length_and_sync() {
        let d = dir("speed");
        let src = clip(&d, "a.mp4", "320x180", 30, 3);
        for speed in [0.25f32, 0.5, 2.0, 4.0] {
            let mut p = Project::from_clip(&src, 320, 180, 30, 4 * S, 3);
            let id = p.tracks[0].items[0].id;
            p.set_speed(id, speed).unwrap();
            let seen = export(&p, &d.join("out.mp4"));
            let dur = (4.0 * S as f32 / speed) as i64;
            assert!(
                (seen.dur_us - dur).abs() < 60_000,
                "{speed}: {}",
                seen.dur_us
            );
            assert!(
                (seen.frames as i64 - dur * 30 / S).abs() <= 1,
                "{speed}: {} frame",
                seen.frames
            );
            assert!((seen.hz - 440.0).abs() < 6.0, "{speed}: {} Hz", seen.hz);
            let at = (S as f32 / speed) as i64;
            assert_eq!((seen.flash.len(), seen.loud.len()), (1, 1), "{speed}");
            assert!(
                (seen.flash[0] - at).abs() < 50_000,
                "{speed}: {:?}",
                seen.flash
            );
            // Entro 20 ms di file (l'AAC ne sfuma già una decina).
            let near = 20_000 + (20_000.0 / speed) as i64;
            assert!((seen.loud[0] - at).abs() < near, "{speed}: {:?}", seen.loud);
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    #[ignore = "servono ffmpeg e una GPU"]
    fn montage_of_different_clips() {
        let d = dir("montage");
        let piece = |name: &str, size: (u32, u32), fps: u32, tracks: usize| Piece {
            path: clip(&d, name, &format!("{}x{}", size.0, size.1), fps, tracks),
            width: size.0,
            height: size.1,
            fps,
            dur_us: 4 * S,
            audio_tracks: tracks,
        };
        let p = Project::montage(
            "M",
            &[
                piece("a.mp4", (320, 180), 30, 3),
                piece("b.mp4", (640, 360), 60, 1),
                piece("c.mp4", (200, 200), 24, 0),
                piece("d.mp4", (320, 180), 60, 2),
            ],
        );
        let seen = export(&p, &d.join("out.mp4"));
        assert_eq!(seen.size, (640, 360));
        assert!((seen.frames as i64 - 16 * 60).abs() <= 1, "{}", seen.frames);
        let near = |v: &[i64], want: &[i64]| {
            v.len() == want.len() && v.iter().zip(want).all(|(a, b)| (a - b * S).abs() < 60_000)
        };
        assert!(near(&seen.flash, &[1, 5, 9, 13]), "{:?}", seen.flash);
        // La terza non ha audio.
        assert!(near(&seen.loud, &[1, 5, 13]), "{:?}", seen.loud);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Una GIF che ricomincia e un video col telo verde sopra la clip.
    #[test]
    #[ignore = "serve ffmpeg e un encoder"]
    fn gif_loops_and_green_goes_away() {
        let d = dir("meme");
        let gif = d.join("g.gif");
        super::super::gif::write_test_gif(&gif, &[([255, 0, 0], 50), ([0, 0, 255], 50)]);
        let green = d.join("v.mp4");
        let ok = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("color=0x00b140:s=160x90:r=30:d=3,drawbox=x=60:y=25:w=40:h=40:c=white:t=fill")
            .args(["-pix_fmt", "yuv420p"])
            .arg(&green)
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let base = clip(&d, "a.mp4", "320x180", 30, 1);
        let mut p = Project::from_clip(&base, 320, 180, 30, 4 * S, 1);
        let us = super::super::gif::loop_us(&gif);
        let g = p.paste_image_on(&gif, 4, 4, us, 0, None);
        let it = p.item_mut(g).unwrap();
        (it.scale, it.x, it.y) = (10.0, 0.0, 0.0);
        let info = super::super::memes::read_info(&green).unwrap();
        assert!(info.green.is_some());
        let t = p.pick_track(TrackKind::Video, 0, 3 * S, None);
        let src = Source::Video {
            path: green,
            src_dur_us: 3 * S,
            w: 160,
            h: 90,
            audio: false,
        };
        let v = p.add_item(t, Item::new(src, 0, 0, 3 * S)).unwrap();
        p.dress_meme(v, info.green);
        let out = d.join("out.mp4");
        export(&p, &out);
        let mut r = Reader::open_with(&out, None, true, AudioPick::None).unwrap();
        let mut seen = Vec::new();
        while let Some(s) = r.read().unwrap() {
            if let Sample::Video { pts_us, bgra } = s {
                let at = |x: usize, y: usize| {
                    let i = (y * 320 + x) * 4;
                    [bgra[i], bgra[i + 1], bgra[i + 2]].map(i32::from)
                };
                seen.push((pts_us, at(20, 20), at(160, 90), at(90, 60)));
            }
        }
        let near = |a: [i32; 3], b: [i32; 3]| a.iter().zip(b).all(|(x, y)| (x - y).abs() < 40);
        let frame = |t: i64| *seen.iter().find(|s| s.0 >= t).unwrap();
        for (t, color) in [
            (200_000, [0, 0, 255]),
            (700_000, [255, 0, 0]),
            (2_200_000, [0, 0, 255]),
        ] {
            let (_, gif, face, cloth) = frame(t);
            assert!(near(gif, color), "GIF a {t}: {gif:?}");
            assert!(near(face, [255; 3]), "soggetto a {t}: {face:?}");
            assert!(near(cloth, [0; 3]), "telo a {t}: {cloth:?}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }
}
