//! GIF animate: un fotogramma alla volta, mai tutta la GIF in memoria.

use std::fs::File;
use std::io::BufReader;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use image::codecs::gif::GifDecoder;
use image::{AnimationDecoder, Frames, ImageDecoder, Limits, RgbaImage};

/// Lato massimo di una GIF, anche per le texture della GPU.
const MAX_SIDE: u32 = 8192;

/// Durata di un fotogramma dal ritardo scritto nel file (centesimi). Sotto i
/// 2 centesimi i browser usano 10, e le GIF sono fatte per quelli.
fn delay_us(centis: u32) -> i64 {
    i64::from(if centis < 2 { 10 } else { centis }) * 10_000
}

/// Durata di un giro, senza decodificare le immagini. 0 se il file non è una
/// GIF o ha un fotogramma solo.
pub fn loop_us(path: &Path) -> i64 {
    let Ok(file) = File::open(path) else { return 0 };
    let mut opts = gif::DecodeOptions::new();
    opts.skip_frame_decoding(true);
    let Ok(mut d) = opts.read_info(BufReader::new(file)) else {
        return 0;
    };
    let (mut n, mut total) = (0, 0);
    // Un file tagliato vale fin dove si legge.
    while let Ok(Some(f)) = d.next_frame_info() {
        n += 1;
        total += delay_us(u32::from(f.delay));
    }
    if n > 1 { total } else { 0 }
}

/// Lettura in avanti di una GIF; tornando indietro si riapre il file.
pub struct GifPlayer {
    path: PathBuf,
    frames: Frames<'static>,
    /// Fotogramma di adesso, BGRA.
    img: RgbaImage,
    /// Quando si vede, nel giro.
    from: i64,
    to: i64,
}

impl GifPlayer {
    pub fn open(path: &Path) -> Result<GifPlayer> {
        let mut dec = GifDecoder::new(BufReader::new(File::open(path)?))?;
        // Di suo non ha limiti: una GIF rovinata che si dice enorme
        // chiederebbe tutta la memoria.
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_SIDE);
        limits.max_image_height = Some(MAX_SIDE);
        dec.set_limits(limits)?;
        let mut frames = dec.into_frames();
        let first = frames.next().context("GIF vuota")??;
        let to = frame_us(&first);
        Ok(GifPlayer {
            path: path.to_path_buf(),
            frames,
            img: to_bgra(first.into_buffer()),
            from: 0,
            to,
        })
    }

    /// Si porta al fotogramma del momento `want`; vero se è cambiato.
    pub fn go(&mut self, want: i64) -> Result<bool> {
        let mut changed = false;
        if want < self.from {
            *self = GifPlayer::open(&self.path)?;
            changed = true;
        }
        let mut got = None;
        while want >= self.to {
            // Finita (o rovinata da qui): resta l'ultimo buono.
            let Some(Ok(f)) = self.frames.next() else {
                self.to = i64::MAX;
                break;
            };
            self.from = self.to;
            self.to += frame_us(&f);
            got = Some(f);
        }
        if let Some(f) = got {
            self.img = to_bgra(f.into_buffer());
            changed = true;
        }
        Ok(changed)
    }

    /// Fotogramma di adesso (BGRA).
    pub fn image(&self) -> &RgbaImage {
        &self.img
    }

    /// Fine del fotogramma di adesso, nel giro.
    pub fn frame_end(&self) -> i64 {
        self.to
    }
}

fn frame_us(f: &image::Frame) -> i64 {
    let (num, den) = f.delay().numer_denom_ms();
    delay_us(num / den.max(1) / 10)
}

fn to_bgra(mut img: RgbaImage) -> RgbaImage {
    for px in img.chunks_exact_mut(4) {
        px.swap(0, 2);
    }
    img
}

/// GIF di prova 4×4: un colore pieno (RGB) e un ritardo per fotogramma.
#[cfg(test)]
pub fn write_test_gif(path: &Path, frames: &[([u8; 3], u16)]) {
    let mut e = gif::Encoder::new(File::create(path).unwrap(), 4, 4, &[]).unwrap();
    for (rgb, delay) in frames {
        let mut f = gif::Frame::from_rgb(4, 4, &rgb.repeat(16));
        f.delay = *delay;
        e.write_frame(&f).unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plays_forward_back_and_stops_at_the_end() {
        let p = std::env::temp_dir().join(format!("clipping-gif-{}.gif", std::process::id()));
        write_test_gif(
            &p,
            &[([255, 0, 0], 20), ([0, 255, 0], 0), ([0, 0, 255], 30)],
        );
        assert_eq!(loop_us(&p), 600_000);
        let mut g = GifPlayer::open(&p).unwrap();
        let color = |g: &GifPlayer| g.image().get_pixel(1, 1).0;
        assert_eq!(color(&g), [0, 0, 255, 255]);
        assert!(!g.go(199_999).unwrap());
        assert!(g.go(200_000).unwrap());
        assert_eq!(color(&g), [0, 255, 0, 255]);
        assert!(g.go(599_999).unwrap());
        assert_eq!(color(&g), [255, 0, 0, 255]);
        assert!(!g.go(5_000_000).unwrap());
        assert!(g.go(0).unwrap());
        assert_eq!(color(&g), [0, 0, 255, 255]);
        write_test_gif(&p, &[([255, 0, 0], 20)]);
        assert_eq!(loop_us(&p), 0);
        // Misure enormi nell'intestazione: errore, non memoria esaurita.
        let mut huge = std::fs::read(&p).unwrap();
        huge[6..10].copy_from_slice(&[0x60, 0xea, 0x60, 0xea]);
        std::fs::write(&p, huge).unwrap();
        assert!(GifPlayer::open(&p).is_err());
        let _ = std::fs::remove_file(&p);
        assert_eq!(loop_us(&p), 0);
    }
}
