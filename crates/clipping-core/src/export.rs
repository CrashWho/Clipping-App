//! Impostazioni di export dell'editor (qualità, risoluzione, fps, codec) e
//! cosa ne viene fuori per un video: misure, Mbps e peso stimato. Più
//! l'avanzamento di `ffmpeg.exe` (taglio rapido).

use serde::{Deserialize, Serialize};

use crate::config::{Codec, Container};

/// Mbps minimi e massimi scritti a mano; il massimo vale per ogni qualità.
pub const MBPS: (u32, u32) = (5, 120);
/// Altezze offerte oltre all'originale. Quelle sopra ingrandiscono.
pub const HEIGHTS: [u32; 5] = [480, 720, 1080, 1440, 2160];
/// Fps offerti oltre agli originali, solo se il video ne ha di più.
const RATES: [u32; 2] = [30, 60];
/// Audio dell'export (AAC), per la stima del peso.
const AUDIO_KBPS: u64 = 160;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Quality {
    /// Metà dei Mbps del video.
    Light,
    #[default]
    Original,
    /// Metà in più.
    High,
    /// Mbps scelti a mano ([`ExportPrefs::mbps`]).
    Custom,
}

/// Ultime scelte dell'export, salvate nel config. Separate dalla
/// registrazione.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExportPrefs {
    pub quality: Quality,
    /// Conta solo con [`Quality::Custom`].
    pub mbps: u32,
    /// Altezza, 0 = originale.
    pub height: u32,
    /// 0 = originali.
    pub fps: u32,
    /// Assente = quello della registrazione.
    pub codec: Option<Codec>,
    /// Assente = quello della registrazione.
    pub container: Option<Container>,
}

impl Default for ExportPrefs {
    fn default() -> Self {
        ExportPrefs {
            quality: Quality::Original,
            mbps: 20,
            height: 0,
            fps: 0,
            codec: None,
            container: None,
        }
    }
}

/// Video da esportare: misure del progetto e bitrate della clip migliore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Video {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub kbps: u32,
    pub codec: Codec,
    pub dur_us: i64,
    /// Più clip insieme: "la clip migliore" invece di "la clip".
    pub montage: bool,
}

/// Come esce l'export, con le scelte applicate a un video.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub quality: Quality,
    pub mbps: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: Codec,
    pub bytes: u64,
    /// La qualità chiedeva più di [`MBPS`]`.1`.
    pub capped: bool,
}

/// Lato massimo di un video ingrandito.
pub const MAX_UPSCALED: u32 = 4096;

/// Peso relativo dei codec a parità di qualità.
pub fn cost(c: Codec) -> f64 {
    match c {
        Codec::Hevc => 1.0,
        Codec::H264 => 1.5,
        Codec::Av1 => 0.8,
    }
}

/// "a", "a e b", "a, b e c".
fn list(v: &[String]) -> String {
    match v {
        [head @ .., last] if !head.is_empty() => format!("{} e {last}", head.join(", ")),
        _ => v.concat(),
    }
}

/// Nome corto di un'altezza: 480p, 2K, 4K.
pub fn height_label(h: u32) -> String {
    match h {
        1440 => "2K".into(),
        2160 => "4K".into(),
        h => format!("{h}p"),
    }
}

impl Video {
    /// Altezze da offrire, in ordine; 0 è l'originale, al posto della sua.
    pub fn heights(&self) -> Vec<u32> {
        let mut v: Vec<u32> = HEIGHTS
            .into_iter()
            .filter(|h| *h != self.height && self.fits(*h))
            .collect();
        let at = v.iter().filter(|h| **h < self.height).count();
        v.insert(at, 0);
        v
    }

    /// Ingrandendo non si superano i 4096 pixel di lato: oltre, H.264 non si
    /// scrive. Capita con i monitor ultrawide.
    fn fits(&self, height: u32) -> bool {
        height <= self.height || self.size_at(height).0 <= MAX_UPSCALED
    }

    /// Fps da offrire, in ordine; 0 sono gli originali.
    pub fn rates(&self) -> Vec<u32> {
        let mut v: Vec<u32> = RATES.into_iter().filter(|f| *f < self.fps).collect();
        v.push(0);
        v
    }

    /// Misure a un'altezza (0 = originale), pari come vogliono gli encoder.
    pub fn size_at(&self, height: u32) -> (u32, u32) {
        if height == 0 || height == self.height || self.height == 0 {
            return ((self.width & !1).max(2), (self.height & !1).max(2));
        }
        let (w, h) = (u64::from(self.width), u64::from(self.height));
        let w = (w * u64::from(height) + h) / (2 * h) * 2;
        ((w as u32).max(2), height & !1)
    }
}

impl ExportPrefs {
    pub fn normalized(mut self) -> Self {
        self.mbps = self.mbps.clamp(MBPS.0, MBPS.1);
        if !HEIGHTS.contains(&self.height) {
            self.height = 0;
        }
        if !RATES.contains(&self.fps) {
            self.fps = 0;
        }
        self
    }

    /// Altezza scelta per `v`: 0 se è la sua o se non si può.
    pub fn height_for(&self, v: &Video) -> u32 {
        if self.height == v.height || !v.fits(self.height) {
            0
        } else {
            self.height
        }
    }

    /// Fps scelti per `v`: 0 se non ne ha di più.
    pub fn fps_for(&self, v: &Video) -> u32 {
        if self.fps >= v.fps { 0 } else { self.fps }
    }

    /// Codec scelto, o il primo che la scheda video fa se quello è in `no`.
    pub fn codec_for(&self, recording: Codec, no: &[Codec]) -> Codec {
        let want = self.codec.unwrap_or(recording);
        [want, Codec::Hevc]
            .into_iter()
            .find(|c| !no.contains(c))
            .unwrap_or(Codec::H264)
    }

    /// Mbps chiesti da `q`, prima del massimo.
    fn wanted(&self, q: Quality, v: &Video, codec: Codec) -> u32 {
        let k = match q {
            Quality::Light => 0.5,
            Quality::Original => 1.0,
            Quality::High => 1.5,
            Quality::Custom => return self.mbps.clamp(MBPS.0, MBPS.1),
        };
        let load = |w: u32, h: u32, fps: u32| f64::from(w) * f64::from(h) * f64::from(fps.max(1));
        let (w, h) = v.size_at(self.height_for(v));
        let (sw, sh) = v.size_at(0);
        let fps = match self.fps_for(v) {
            0 => v.fps,
            f => f,
        };
        // Il doppio dei pixel non vuole il doppio dei bit.
        let scale = (load(w, h, fps) / load(sw, sh, v.fps)).powf(0.75);
        let mbps = f64::from(v.kbps) / 1000.0 * k * scale * cost(codec) / cost(v.codec);
        (mbps.round() as u32).max(1)
    }

    /// Mbps di `q`, col massimo applicato.
    pub fn mbps_at(&self, q: Quality, v: &Video, codec: Codec) -> u32 {
        self.wanted(q, v, codec).min(MBPS.1)
    }

    /// `q` darebbe lo stesso file della qualità sotto: tutte e due sono al
    /// massimo.
    pub fn redundant(&self, q: Quality, v: &Video, codec: Codec) -> bool {
        let below = match q {
            Quality::Original => Quality::Light,
            Quality::High => Quality::Original,
            Quality::Light | Quality::Custom => return false,
        };
        self.wanted(below, v, codec) >= MBPS.1
    }

    pub fn plan(&self, v: &Video, recording: Codec, no: &[Codec]) -> Plan {
        let codec = self.codec_for(recording, no);
        let mut quality = self.quality;
        while self.redundant(quality, v, codec) {
            quality = match quality {
                Quality::High => Quality::Original,
                _ => Quality::Light,
            };
        }
        let mbps = self.mbps_at(quality, v, codec);
        let (width, height) = v.size_at(self.height_for(v));
        Plan {
            quality,
            mbps,
            width,
            height,
            fps: match self.fps_for(v) {
                0 => v.fps,
                f => f,
            },
            codec,
            bytes: (u64::from(mbps) * 1000 + AUDIO_KBPS) * (v.dur_us.max(0) as u64) / 8000,
            capped: quality != Quality::Custom && self.wanted(quality, v, codec) > MBPS.1,
        }
    }
}

impl Plan {
    /// Da dove vengono i Mbps: "25 Mbps, come la clip".
    pub fn quality_hint(&self, v: &Video) -> String {
        let clip = if v.montage {
            "la clip migliore"
        } else {
            "la clip"
        };
        let level = match self.quality {
            Quality::Custom => return "Fissi, non cambiano con le altre scelte".into(),
            Quality::Light => format!("metà del{clip}"),
            Quality::Original => format!("come {clip}"),
            Quality::High => format!("metà in più del{clip}"),
        };
        if self.capped {
            return format!("{} Mbps, il massimo", self.mbps);
        }
        let mut to = Vec::new();
        if (self.width, self.height) != v.size_at(0) {
            to.push(height_label(self.height));
        }
        if self.fps != v.fps {
            to.push(format!("{} fps", self.fps));
        }
        if self.codec != v.codec {
            to.push(self.codec.label().into());
        }
        match (to.is_empty(), self.quality) {
            (true, _) => format!("{} Mbps, {level}", self.mbps),
            (_, Quality::Original) => {
                format!("{} Mbps, adattati a {}", self.mbps, list(&to))
            }
            _ => format!("{} Mbps, {level}, adattati a {}", self.mbps, list(&to)),
        }
    }

    pub fn size_hint(&self, v: &Video) -> String {
        let what = match self.height.cmp(&v.size_at(0).1) {
            std::cmp::Ordering::Less => ", ridotta",
            std::cmp::Ordering::Equal => "",
            std::cmp::Ordering::Greater => ", ingrandita",
        };
        format!("{}×{}{what}", self.width, self.height)
    }

    pub fn fps_hint(&self, v: &Video) -> String {
        if self.fps == v.fps {
            format!("{}, come il video", self.fps)
        } else {
            format!("{} invece di {}", self.fps, v.fps)
        }
    }

    /// Peso stimato, arrotondato: "690 MB", "1,9 GB".
    pub fn size(&self) -> String {
        let mb = self.bytes as f64 / (1024.0 * 1024.0);
        if mb >= 1000.0 {
            format!("{:.1} GB", mb / 1024.0).replace('.', ",")
        } else if mb >= 20.0 {
            format!("{:.0} MB", (mb / 10.0).round() * 10.0)
        } else {
            format!("{:.0} MB", mb.max(1.0))
        }
    }
}

/// `out_time_us=` da una riga di `-progress`.
pub fn parse_progress(line: &str) -> Option<i64> {
    line.trim()
        .strip_prefix("out_time_us=")?
        .trim()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const V: Video = Video {
        width: 1920,
        height: 1080,
        fps: 60,
        kbps: 25_000,
        codec: Codec::Hevc,
        dur_us: 60_000_000,
        montage: false,
    };

    fn plan(p: ExportPrefs, v: &Video) -> Plan {
        p.plan(v, Codec::Hevc, &[])
    }

    #[test]
    fn ultrawide_does_not_grow_past_encoder_limits() {
        let v = Video {
            width: 3440,
            height: 1440,
            ..V
        };
        assert_eq!(v.heights(), [480, 720, 1080, 0]);
        let p = ExportPrefs {
            height: 2160,
            ..Default::default()
        };
        assert_eq!((plan(p, &v).width, plan(p, &v).height), (3440, 1440));
    }

    #[test]
    fn progress_lines() {
        assert_eq!(parse_progress("out_time_us=1500000"), Some(1_500_000));
        assert_eq!(parse_progress(" out_time_us=42 \r"), Some(42));
        assert_eq!(parse_progress("out_time_us=N/A"), None);
        assert_eq!(parse_progress("frame=12"), None);
    }

    #[test]
    fn default_is_the_clip_as_it_is() {
        let p = plan(ExportPrefs::default(), &V);
        assert_eq!((p.width, p.height, p.fps, p.mbps), (1920, 1080, 60, 25));
        assert_eq!(p.codec, Codec::Hevc);
        assert_eq!(p.quality_hint(&V), "25 Mbps, come la clip");
        assert_eq!(p.size_hint(&V), "1920×1080");
        assert_eq!(p.fps_hint(&V), "60, come il video");
        assert_eq!(p.size(), "180 MB");
        let m = Video { montage: true, ..V };
        assert_eq!(p.quality_hint(&m), "25 Mbps, come la clip migliore");
    }

    #[test]
    fn quality_levels_follow_the_clip() {
        let at = |quality| {
            let p = ExportPrefs {
                quality,
                mbps: 40,
                ..Default::default()
            };
            let p = plan(p, &V);
            (p.mbps, p.quality_hint(&V))
        };
        assert_eq!(
            at(Quality::Light),
            (13, "13 Mbps, metà della clip".to_string())
        );
        assert_eq!(
            at(Quality::High),
            (38, "38 Mbps, metà in più della clip".to_string())
        );
        assert_eq!(at(Quality::Custom).0, 40);
    }

    #[test]
    fn bitrate_follows_size_fps_and_codec() {
        let big = ExportPrefs {
            height: 2160,
            ..Default::default()
        };
        let p = plan(big, &V);
        assert_eq!((p.width, p.height, p.mbps), (3840, 2160, 71));
        assert_eq!(p.quality_hint(&V), "71 Mbps, adattati a 4K");
        assert_eq!(p.size_hint(&V), "3840×2160, ingrandita");
        let small = ExportPrefs {
            quality: Quality::Light,
            height: 720,
            fps: 30,
            codec: Some(Codec::H264),
            ..Default::default()
        };
        let p = plan(small, &V);
        assert_eq!(
            p.quality_hint(&V),
            format!(
                "{} Mbps, metà della clip, adattati a 720p, 30 fps e H.264",
                p.mbps
            )
        );
        assert_eq!(p.size_hint(&V), "1280×720, ridotta");
        assert_eq!(p.fps_hint(&V), "30 invece di 60");
    }

    #[test]
    fn capped_levels_collapse() {
        let p = ExportPrefs {
            quality: Quality::High,
            height: 2160,
            codec: Some(Codec::H264),
            ..Default::default()
        };
        // 25 Mbps: Alta chiede 159, le altre stanno sotto.
        let r = plan(p, &V);
        assert_eq!((r.quality, r.mbps, r.capped), (Quality::High, 120, true));
        assert_eq!(r.quality_hint(&V), "120 Mbps, il massimo");
        // 80 Mbps: tutte e tre al massimo, resta la più bassa.
        let v = Video { kbps: 80_000, ..V };
        assert_eq!(plan(p, &v).quality, Quality::Light);
        assert!(p.redundant(Quality::Original, &v, Codec::H264));
        assert!(!p.redundant(Quality::Custom, &v, Codec::H264));
        // Pochi Mbps: uguali per arrotondamento, ma non al massimo.
        let v = Video { kbps: 900, ..V };
        let d = ExportPrefs::default();
        assert_eq!(plan(d, &v).quality, Quality::Original);
        assert_eq!(plan(d, &v).mbps, 1);
    }

    #[test]
    fn options_never_repeat_the_original() {
        assert_eq!(V.heights(), [480, 720, 0, 1440, 2160]);
        assert_eq!(V.rates(), [30, 0]);
        let v = Video {
            height: 2160,
            width: 3840,
            fps: 144,
            ..V
        };
        assert_eq!(v.heights(), [480, 720, 1080, 1440, 0]);
        assert_eq!(v.rates(), [30, 60, 0]);
        // Scelta ricordata uguale al video: è l'originale.
        let p = ExportPrefs {
            height: 1080,
            fps: 60,
            ..Default::default()
        };
        assert_eq!((p.height_for(&V), p.fps_for(&V)), (0, 0));
        assert_eq!(plan(p, &V).fps, 60);
        let low = Video { fps: 30, ..V };
        assert_eq!(low.rates(), [0]);
        assert_eq!(plan(p, &low).fps, 30);
    }

    #[test]
    fn sizes_are_even_and_keep_the_shape() {
        let wide = Video {
            width: 3440,
            height: 1440,
            ..V
        };
        assert_eq!(wide.size_at(1080), (2580, 1080));
        let odd = Video {
            width: 1367,
            height: 769,
            ..V
        };
        assert_eq!(odd.size_at(0), (1366, 768));
        assert_eq!(odd.size_at(720).0 % 2, 0);
        // Misura dispari ma originale: né ridotta né adattata.
        let p = plan(ExportPrefs::default(), &odd);
        assert_eq!(p.size_hint(&odd), "1366×768");
        assert_eq!(p.quality_hint(&odd), "25 Mbps, come la clip");
    }

    #[test]
    fn unsupported_codec_falls_back() {
        let p = ExportPrefs {
            codec: Some(Codec::Av1),
            ..Default::default()
        };
        assert_eq!(p.codec_for(Codec::Hevc, &[]), Codec::Av1);
        assert_eq!(p.codec_for(Codec::Hevc, &[Codec::Av1]), Codec::Hevc);
        assert_eq!(
            p.codec_for(Codec::Hevc, &[Codec::Av1, Codec::Hevc]),
            Codec::H264
        );
        assert_eq!(
            ExportPrefs::default().codec_for(Codec::Av1, &[]),
            Codec::Av1
        );
    }

    #[test]
    fn prefs_are_cleaned() {
        let p = ExportPrefs {
            mbps: 900,
            height: 333,
            fps: 75,
            ..Default::default()
        }
        .normalized();
        assert_eq!((p.mbps, p.height, p.fps), (120, 0, 0));
    }
}
