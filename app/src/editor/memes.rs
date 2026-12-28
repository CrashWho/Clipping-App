//! Dentro i file della raccolta Meme: miniatura e durata, fotogrammi per
//! l'animazione sotto il mouse, ascolto dei suoni.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clipping_audio::AudioOut;
use clipping_core::memes::green_screen;
use clipping_media::{AudioPick, Reader, Sample};
use image::{Delay, Frame, RgbaImage, imageops};

use super::gif::{GifPlayer, loop_us};
use super::preview::load_image;
use crate::ui_logic::{MediaKind, media_kind};

/// Larghezza delle miniature: il doppio di come si vedono.
const THUMB_W: u32 = 224;
/// Animazione sotto il mouse: al massimo questi fotogrammi, a questo passo.
const MOVE_FRAMES: i64 = 24;
const MOVE_STEP_US: i64 = 125_000;
/// Audio già in coda durante l'ascolto.
const AHEAD_US: i64 = 300_000;

/// Quello che il pannello mostra di un file.
pub struct Info {
    /// Miniatura BGRA; niente per i suoni.
    pub image: Option<RgbaImage>,
    /// 0 per le immagini ferme.
    pub dur_us: i64,
    /// GIF animata.
    pub gif: bool,
    /// Colore del telo verde, se c'è.
    pub green: Option<[u8; 3]>,
}

pub fn read_info(path: &Path) -> Result<Info> {
    let kind = media_kind(path).context("formato non riconosciuto")?;
    let gif_us = loop_us(path);
    let (image, dur_us) = match kind {
        MediaKind::Audio => {
            let r = Reader::open_with(path, None, false, AudioPick::Only(0))?;
            return Ok(Info {
                image: None,
                dur_us: r.duration_us,
                gif: false,
                green: None,
            });
        }
        MediaKind::Image if gif_us > 0 => (small(GifPlayer::open(path)?.image()), gif_us),
        MediaKind::Image => {
            let (w, h, bgra) = load_image(path, THUMB_W).context("immagine non leggibile")?;
            (RgbaImage::from_raw(w, h, bgra).context("immagine")?, 0)
        }
        MediaKind::Video => {
            let mut r = Reader::open_with(path, Some(THUMB_W), true, AudioPick::None)?;
            // Non il primo fotogramma: spesso è nero.
            let at = (r.duration_us / 2).min(1_000_000);
            let _ = r.seek(at);
            let img = video_frame(&mut r, at)?.context("nessun fotogramma")?;
            (img, r.duration_us)
        }
    };
    Ok(Info {
        green: green_screen(&image, image.width(), image.height()),
        image: Some(image),
        dur_us,
        gif: gif_us > 0,
    })
}

/// Miniatura BGRA da un PNG, JPEG o GIF in memoria.
pub fn read_thumb(bytes: &[u8]) -> Result<RgbaImage> {
    let mut r = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?;
    // Per una miniatura non si aprono immagini enormi.
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(5000);
    limits.max_image_height = Some(5000);
    limits.max_alloc = Some(100 * 1024 * 1024);
    r.limits(limits);
    let mut img = small(&r.decode()?.to_rgba8());
    for px in img.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    Ok(img)
}

fn small(img: &RgbaImage) -> RgbaImage {
    if img.width() <= THUMB_W {
        return img.clone();
    }
    let h = (u64::from(img.height()) * u64::from(THUMB_W) / u64::from(img.width())).max(1);
    imageops::resize(img, THUMB_W, h as u32, imageops::FilterType::Triangle)
}

/// Il primo fotogramma da `at` in poi, o l'ultimo del file.
fn video_frame(r: &mut Reader, at: i64) -> Result<Option<RgbaImage>> {
    let mut last = None;
    while let Some(s) = r.read()? {
        if let Sample::Video { pts_us, bgra } = s {
            last = Some(bgra);
            if pts_us >= at {
                break;
            }
        }
    }
    Ok(last.and_then(|b| RgbaImage::from_raw(r.width, r.height, b)))
}

/// I primi secondi di una GIF o di un video, a scatti di `MOVE_STEP_US`.
pub fn read_moving(path: &Path) -> Result<Vec<Frame>> {
    let mut out = Vec::new();
    let mut add = |img: RgbaImage, us: i64| {
        let delay = Delay::from_saturating_duration(Duration::from_micros(us as u64));
        out.push(Frame::from_parts(img, 0, 0, delay));
    };
    let gif_us = loop_us(path);
    if gif_us > 0 {
        let mut g = GifPlayer::open(path)?;
        let mut at = 0;
        for _ in 0..MOVE_FRAMES {
            // Almeno un passo: le GIF a 50 fps perdono fotogrammi, non tempo.
            let next = g.frame_end().max(at + MOVE_STEP_US / 2).min(gif_us);
            add(small(g.image()), next - at);
            if next >= gif_us {
                break;
            }
            at = next;
            g.go(at)?;
        }
    } else {
        let mut r = Reader::open_with(path, Some(THUMB_W), true, AudioPick::None)?;
        let dur = r.duration_us;
        for i in 0..MOVE_FRAMES {
            let at = i * MOVE_STEP_US;
            if at >= dur {
                break;
            }
            match video_frame(&mut r, at)? {
                Some(img) => add(img, MOVE_STEP_US),
                None => break,
            }
        }
    }
    Ok(out)
}

/// Ascolto di un suono della raccolta; si ferma quando si butta via.
pub struct Listen {
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
}

impl Listen {
    pub fn start(path: &Path) -> std::io::Result<Listen> {
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let (path, s, d) = (path.to_path_buf(), stop.clone(), done.clone());
        std::thread::Builder::new()
            .name("clipping-listen".into())
            .spawn(move || {
                if let Err(e) = play(&path, &s) {
                    crate::log_msg(&format!("ascolto: {e:#}"));
                }
                d.store(true, Ordering::Release);
            })?;
        Ok(Listen { stop, done })
    }

    pub fn finished(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }
}

impl Drop for Listen {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn play(path: &Path, stop: &AtomicBool) -> Result<()> {
    let mut r = Reader::open_with(path, None, false, AudioPick::Only(0))?;
    let out = AudioOut::start()?;
    out.resume();
    let stopped = || stop.load(Ordering::Acquire);
    // Attende che la coda scenda a `keep_us`; se resta ferma non c'è
    // un'uscita che suona.
    let wait = |keep_us: i64| -> Result<()> {
        let (mut left, mut moved) = (out.queued_us(), Instant::now());
        while !stopped() && left > keep_us {
            std::thread::sleep(Duration::from_millis(10));
            let now = out.queued_us();
            if now != left {
                (left, moved) = (now, Instant::now());
            } else if moved.elapsed() > Duration::from_secs(2) {
                bail!("nessuna uscita audio");
            }
        }
        Ok(())
    };
    while let Some(s) = r.read()? {
        if let Sample::Audio { pcm, .. } = s {
            out.push(&pcm);
            wait(AHEAD_US)?;
        }
        if stopped() {
            return Ok(());
        }
    }
    wait(0)?;
    if !stopped() {
        // Il resto è già nel buffer della scheda audio.
        std::thread::sleep(Duration::from_millis(150));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::gif::write_test_gif;

    #[test]
    fn reads_gif_and_image() {
        let d = std::env::temp_dir().join(format!("clipping-meme-info-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let gif = d.join("a.gif");
        let green = [0, 180, 60];
        write_test_gif(&gif, &[(green, 10), ([255, 0, 0], 10), ([0, 0, 255], 40)]);
        let i = read_info(&gif).unwrap();
        assert_eq!((i.gif, i.dur_us, i.green), (true, 600_000, Some(green)));
        let ms = |f: &Frame| f.delay().numer_denom_ms().0 / f.delay().numer_denom_ms().1;
        let all: Vec<u32> = read_moving(&gif).unwrap().iter().map(ms).collect();
        assert_eq!(all, [100, 100, 400]);
        let png = d.join("b.png");
        RgbaImage::from_pixel(448, 100, image::Rgba([9, 8, 7, 255]))
            .save(&png)
            .unwrap();
        let i = read_info(&png).unwrap();
        assert_eq!((i.gif, i.dur_us, i.green), (false, 0, None));
        assert_eq!(i.image.unwrap().dimensions(), (224, 50));
        assert!(read_info(&d.join("c.png")).is_err());
        let t = read_thumb(&std::fs::read(&png).unwrap()).unwrap();
        assert_eq!(
            (t.dimensions(), t.get_pixel(0, 0).0),
            ((224, 50), [7, 8, 9, 255])
        );
        std::fs::remove_dir_all(&d).unwrap();
    }
}
