//! Calcoli puri su bitrate, RAM, scelta encoder e mixaggio audio.
use crate::config::{Codec, Config, EncoderDevice, RECORD_HEIGHTS};
use crate::export::{MAX_UPSCALED, cost};

const AUDIO_KBPS: u64 = 160;

/// Bitrate video dell'encoder in kbps.
pub fn video_kbps(cfg: &Config) -> u32 {
    cfg.bitrate_mbps * 1000
}

/// Dimensione delle clip per un monitor `src_w`×`src_h` e l'altezza scelta
/// (`Config::record_height`); 0 = originale. Sopra il monitor si ingrandisce,
/// ma mai oltre [`MAX_UPSCALED`]: lì resta l'originale. La larghezza segue la
/// proporzione del monitor ed è pari, come vogliono gli encoder.
pub fn record_size(src_w: u32, src_h: u32, height: u32) -> (u32, u32) {
    if height == 0 || height == src_h || src_h == 0 {
        return (src_w, src_h);
    }
    let w = (u64::from(src_w) * u64::from(height) + u64::from(src_h)) / (2 * u64::from(src_h)) * 2;
    if height > src_h && w > u64::from(MAX_UPSCALED) {
        return (src_w, src_h);
    }
    (w as u32, height & !1)
}

/// Altezze da offrire per un monitor, in ordine crescente. 0 = originale, al
/// posto dell'altezza del monitor; in fondo se il monitor non è noto.
pub fn record_heights(monitor: Option<(u32, u32)>) -> Vec<u32> {
    let mut v: Vec<u32> = RECORD_HEIGHTS
        .into_iter()
        .filter(|h| *h != 0 && monitor.is_none_or(|(w, mh)| record_size(w, mh, *h) != (w, mh)))
        .collect();
    v.sort_unstable();
    let at = monitor.map_or(v.len(), |(_, mh)| v.iter().filter(|h| **h < mh).count());
    v.insert(at, 0);
    v
}

/// Mbps sotto cui una clip alta `height` perde nitidezza. `None` fino a
/// 1080p, dove vale la scelta dell'utente.
pub fn suggested_mbps(height: u32, codec: Codec) -> Option<u32> {
    let hevc = match height {
        2160 => 50.0,
        1440 => 30.0,
        _ => return None,
    };
    let mbps = hevc * cost(codec);
    Some((mbps / 5.0).round() as u32 * 5)
}

/// Dove mettere un'immagine `src` dentro un video `out` senza deformarla:
/// `(x, y, larghezza, altezza)`, centrata e con misure pari (NV12); il resto
/// è banda nera. Pochi pixel di arrotondamento non fanno banda.
pub fn fit_rect(src: (u32, u32), out: (u32, u32)) -> (u32, u32, u32, u32) {
    let full = (0, 0, out.0, out.1);
    if src.0 == 0 || src.1 == 0 {
        return full;
    }
    let (sw, sh) = (u64::from(src.0), u64::from(src.1));
    let (ow, oh) = (u64::from(out.0), u64::from(out.1));
    let even = |v: u64| ((v / 2 * 2) as u32).max(2);
    let (w, h) = if sw * oh > ow * sh {
        (out.0, even(ow * sh / sw))
    } else {
        (even(oh * sw / sh), out.1)
    };
    if out.0.abs_diff(w) <= 8 && out.1.abs_diff(h) <= 8 {
        return full;
    }
    let center = |a: u32, b: u32| a.saturating_sub(b) / 4 * 2;
    (center(out.0, w), center(out.1, h), w, h)
}

/// RAM occupata dal buffer pieno (video + tracce audio).
pub fn ram_estimate_bytes(cfg: &Config, audio_tracks: u32) -> u64 {
    let kbps = video_kbps(cfg) as u64 + AUDIO_KBPS * audio_tracks as u64;
    kbps * 1000 / 8 * cfg.buffer_secs as u64
}

/// Produttore della GPU, dal PCI vendor id dell'adattatore D3D11.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuVendor {
    Amd,
    Nvidia,
    Intel,
}

impl GpuVendor {
    pub fn from_pci_id(id: u32) -> Option<Self> {
        match id {
            0x1002 | 0x1022 => Some(Self::Amd),
            0x10DE => Some(Self::Nvidia),
            0x8086 => Some(Self::Intel),
            _ => None,
        }
    }

    /// Suffisso FFmpeg dell'encoder hardware di questo produttore.
    fn suffix(self) -> &'static str {
        match self {
            Self::Amd => "_amf",
            Self::Nvidia => "_nvenc",
            Self::Intel => "_qsv",
        }
    }
}

/// Encoder software per la codifica su CPU: solo OpenH264 (H.264). La build
/// LGPL di FFmpeg non ha x264/x265 e Kvazaar (HEVC) senza AVX2 fa ~17 fps
/// a 1080p: inutilizzabile in gioco (provato dall'utente 2026-12-02).
pub const CPU_ENCODERS: [&str; 1] = ["libopenh264"];

/// Ordine di prova degli encoder per `device`: su GPU vedi
/// [`encoder_order`], su CPU sempre OpenH264 (H.264 anche se il codec è
/// HEVC o AV1). Mai l'uno al posto dell'altro: è una scelta dell'utente.
pub fn encoder_order_for<'a>(
    device: EncoderDevice,
    c: Codec,
    vendor: Option<GpuVendor>,
    available: &[&'a str],
) -> Vec<&'a str> {
    match device {
        EncoderDevice::Gpu => encoder_order(c, vendor, available),
        EncoderDevice::Cpu => CPU_ENCODERS
            .iter()
            .filter_map(|n| available.iter().copied().find(|a| a == n))
            .collect(),
    }
}

/// Codec prodotto da un encoder FFmpeg (per dire se c'è stato ripiego).
pub fn encoder_codec(name: &str) -> Option<Codec> {
    if name.starts_with("hevc") || name == "libkvazaar" {
        Some(Codec::Hevc)
    } else if name.starts_with("h264") || name == "libopenh264" {
        Some(Codec::H264)
    } else if name.starts_with("av1") || name == "libsvtav1" || name == "libaom-av1" {
        Some(Codec::Av1)
    } else {
        None
    }
}

/// Codec chiesto se l'encoder `name` ne produce un altro (la GPU non lo fa
/// e si è ripiegato), `None` se è quello chiesto o l'encoder è ignoto.
pub fn codec_fallback(wanted: Codec, name: &str) -> Option<Codec> {
    encoder_codec(name).filter(|c| *c != wanted).map(|_| wanted)
}

/// Ordine di prova degli encoder hardware tra quelli `available`.
///
/// Codec scelto prima, poi i ripieghi se la GPU non lo fa: AV1 → HEVC →
/// H.264, HEVC → H.264. Dentro ogni
/// codec prima l'encoder del produttore della GPU, poi gli altri nell'ordine
/// AMF → NVENC → QSV. Nessun encoder CPU: se la lista è vuota non c'è
/// encoder hardware.
pub fn encoder_order<'a>(
    c: Codec,
    vendor: Option<GpuVendor>,
    available: &[&'a str],
) -> Vec<&'a str> {
    let suffixes = ["_amf", "_nvenc", "_qsv"];
    let codecs: &[&str] = match c {
        Codec::Av1 => &["av1", "hevc", "h264"],
        Codec::Hevc => &["hevc", "h264"],
        Codec::H264 => &["h264"],
    };
    let first = vendor.map(GpuVendor::suffix);
    let mut out = Vec::new();
    for codec in codecs {
        let ordered = first
            .into_iter()
            .chain(suffixes.into_iter().filter(|s| Some(*s) != first));
        for suffix in ordered {
            let name = format!("{codec}{suffix}");
            if let Some(a) = available.iter().copied().find(|a| *a == name) {
                out.push(a);
            }
        }
    }
    out
}

/// Come [`encoder_order`], per Linux: VAAPI (AMD, Intel) e NVENC. Prima
/// quello del produttore della GPU (NVENC solo per NVIDIA), poi l'altro.
pub fn encoder_order_linux<'a>(
    c: Codec,
    vendor: Option<GpuVendor>,
    available: &[&'a str],
) -> Vec<&'a str> {
    let codecs: &[&str] = match c {
        Codec::Av1 => &["av1", "hevc", "h264"],
        Codec::Hevc => &["hevc", "h264"],
        Codec::H264 => &["h264"],
    };
    let suffixes: [&str; 2] = if vendor == Some(GpuVendor::Nvidia) {
        ["_nvenc", "_vaapi"]
    } else {
        ["_vaapi", "_nvenc"]
    };
    let mut out = Vec::new();
    for codec in codecs {
        for suffix in suffixes {
            let name = format!("{codec}{suffix}");
            if let Some(a) = available.iter().copied().find(|a| *a == name) {
                out.push(a);
            }
        }
    }
    out
}

pub fn mix_into(dst: &mut [f32], src: &[f32], gain: f32) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d = (*d + s * gain).clamp(-1.0, 1.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_kbps_from_mbps() {
        let cfg = Config {
            bitrate_mbps: 20,
            ..Config::default()
        };
        assert_eq!(video_kbps(&cfg), 20_000);
    }

    #[test]
    fn ram_1min_20mbps() {
        let cfg = Config {
            buffer_secs: 60,
            bitrate_mbps: 20,
            ..Config::default()
        };
        assert_eq!(ram_estimate_bytes(&cfg, 1), 151_200_000);
    }

    #[test]
    fn linux_order() {
        let av = [
            "hevc_nvenc",
            "hevc_vaapi",
            "h264_vaapi",
            "av1_vaapi",
            "libopenh264",
        ];
        assert_eq!(
            encoder_order_linux(Codec::Hevc, Some(GpuVendor::Amd), &av),
            ["hevc_vaapi", "hevc_nvenc", "h264_vaapi"]
        );
        assert_eq!(
            encoder_order_linux(Codec::Hevc, Some(GpuVendor::Nvidia), &av),
            ["hevc_nvenc", "hevc_vaapi", "h264_vaapi"]
        );
        assert_eq!(
            encoder_order_linux(Codec::Av1, None, &av),
            ["av1_vaapi", "hevc_vaapi", "hevc_nvenc", "h264_vaapi"]
        );
    }

    #[test]
    fn order_without_vendor_amf_nvenc_qsv() {
        let av = ["hevc_qsv", "hevc_nvenc", "hevc_amf", "h264_amf"];
        assert_eq!(
            encoder_order(Codec::Hevc, None, &av),
            ["hevc_amf", "hevc_nvenc", "hevc_qsv", "h264_amf"]
        );
    }

    #[test]
    fn order_amd_unchanged() {
        let av = [
            "hevc_nvenc",
            "hevc_amf",
            "hevc_qsv",
            "h264_amf",
            "h264_nvenc",
        ];
        let o = encoder_order(Codec::Hevc, Some(GpuVendor::Amd), &av);
        assert_eq!(o[0], "hevc_amf");
        assert_eq!(o.last(), Some(&"h264_nvenc"));
    }

    #[test]
    fn order_nvidia_first() {
        let av = [
            "hevc_amf",
            "hevc_nvenc",
            "hevc_qsv",
            "h264_amf",
            "h264_nvenc",
            "h264_qsv",
        ];
        assert_eq!(
            encoder_order(Codec::Hevc, Some(GpuVendor::Nvidia), &av),
            [
                "hevc_nvenc",
                "hevc_amf",
                "hevc_qsv",
                "h264_nvenc",
                "h264_amf",
                "h264_qsv"
            ]
        );
    }

    #[test]
    fn order_intel_h264_only() {
        let av = ["hevc_qsv", "h264_amf", "h264_qsv", "h264_nvenc"];
        assert_eq!(
            encoder_order(Codec::H264, Some(GpuVendor::Intel), &av),
            ["h264_qsv", "h264_amf", "h264_nvenc"]
        );
    }

    #[test]
    fn order_falls_back_to_h264() {
        let av = ["h264_nvenc", "libx265"];
        assert_eq!(encoder_order(Codec::Hevc, None, &av), ["h264_nvenc"]);
    }

    #[test]
    fn order_empty_when_only_cpu() {
        assert!(encoder_order(Codec::Hevc, None, &["libx265", "mpeg4"]).is_empty());
    }

    #[test]
    fn cpu_order_never_gpu() {
        let av = ["hevc_amf", "h264_amf", "libopenh264", "libkvazaar"];
        assert_eq!(
            encoder_order_for(EncoderDevice::Cpu, Codec::Hevc, Some(GpuVendor::Amd), &av),
            ["libopenh264"]
        );
        assert_eq!(
            encoder_order_for(EncoderDevice::Cpu, Codec::H264, None, &av),
            ["libopenh264"]
        );
        assert_eq!(
            encoder_order_for(EncoderDevice::Gpu, Codec::Hevc, Some(GpuVendor::Amd), &av),
            ["hevc_amf", "h264_amf"]
        );
        assert_eq!(
            encoder_order_for(EncoderDevice::Cpu, Codec::Av1, Some(GpuVendor::Amd), &av),
            ["libopenh264"]
        );
    }

    #[test]
    fn order_av1_then_hevc_then_h264() {
        let av = [
            "hevc_amf",
            "h264_amf",
            "av1_nvenc",
            "av1_amf",
            "hevc_nvenc",
            "h264_nvenc",
        ];
        assert_eq!(
            encoder_order(Codec::Av1, Some(GpuVendor::Amd), &av),
            [
                "av1_amf",
                "av1_nvenc",
                "hevc_amf",
                "hevc_nvenc",
                "h264_amf",
                "h264_nvenc"
            ]
        );
        // HEVC non prova mai AV1.
        assert!(
            !encoder_order(Codec::Hevc, None, &av)
                .iter()
                .any(|e| e.starts_with("av1"))
        );
    }

    #[test]
    fn codec_of_encoder_and_fallback() {
        assert_eq!(encoder_codec("libkvazaar"), Some(Codec::Hevc));
        assert_eq!(encoder_codec("libopenh264"), Some(Codec::H264));
        assert_eq!(encoder_codec("av1_qsv"), Some(Codec::Av1));
        assert_eq!(encoder_codec("finto"), None);
        assert_eq!(codec_fallback(Codec::Av1, "av1_amf"), None);
        assert_eq!(codec_fallback(Codec::Av1, "hevc_amf"), Some(Codec::Av1));
        assert_eq!(codec_fallback(Codec::Hevc, "h264_qsv"), Some(Codec::Hevc));
        assert_eq!(codec_fallback(Codec::H264, "h264_amf"), None);
        // Encoder finti dei test: nessun ripiego.
        assert_eq!(codec_fallback(Codec::Hevc, "finto_hevc"), None);
    }

    #[test]
    fn vendor_from_pci() {
        assert_eq!(GpuVendor::from_pci_id(0x1002), Some(GpuVendor::Amd));
        assert_eq!(GpuVendor::from_pci_id(0x10DE), Some(GpuVendor::Nvidia));
        assert_eq!(GpuVendor::from_pci_id(0x8086), Some(GpuVendor::Intel));
        assert_eq!(GpuVendor::from_pci_id(0x1414), None);
    }

    #[test]
    fn record_size_keeps_ratio() {
        assert_eq!(record_size(1920, 1080, 0), (1920, 1080));
        assert_eq!(record_size(1920, 1080, 1080), (1920, 1080));
        assert_eq!(record_size(1920, 1080, 1440), (2560, 1440));
        assert_eq!(record_size(1920, 1080, 2160), (3840, 2160));
        assert_eq!(record_size(1920, 1080, 720), (1280, 720));
        assert_eq!(record_size(1920, 1080, 900), (1600, 900));
        assert_eq!(record_size(1920, 1080, 480), (854, 480));
        assert_eq!(record_size(2560, 1440, 1080), (1920, 1080));
        assert_eq!(record_size(3840, 2160, 1440), (2560, 1440));
        // Ultrawide: resta 21:9, larghezza pari.
        assert_eq!(record_size(3440, 1440, 1080), (2580, 1080));
        assert_eq!(record_size(2560, 1080, 720), (1706, 720));
        // Ultrawide in 4K: oltre i 4096 pixel, resta com'è.
        assert_eq!(record_size(3440, 1440, 2160), (3440, 1440));
        assert_eq!(record_size(0, 0, 720), (0, 0));
    }

    #[test]
    fn record_heights_put_the_monitor_in_place() {
        assert_eq!(
            record_heights(Some((1920, 1080))),
            [480, 720, 900, 0, 1440, 2160]
        );
        assert_eq!(
            record_heights(Some((3840, 2160))),
            [480, 720, 900, 1080, 1440, 0]
        );
        // Altezza fuori elenco; ultrawide senza 4K.
        assert_eq!(
            record_heights(Some((1920, 1200))),
            [480, 720, 900, 1080, 0, 1440, 2160]
        );
        assert_eq!(record_heights(Some((3440, 1440))), [480, 720, 900, 1080, 0]);
        assert_eq!(record_heights(None), [480, 720, 900, 1080, 1440, 2160, 0]);
    }

    #[test]
    fn suggested_mbps_only_above_1080p() {
        assert_eq!(suggested_mbps(1080, Codec::Hevc), None);
        assert_eq!(suggested_mbps(1440, Codec::Hevc), Some(30));
        assert_eq!(suggested_mbps(2160, Codec::Hevc), Some(50));
        assert_eq!(suggested_mbps(2160, Codec::Av1), Some(40));
        assert_eq!(suggested_mbps(2160, Codec::H264), Some(75));
    }

    #[test]
    fn fit_rect_keeps_ratio() {
        assert_eq!(fit_rect((1920, 1080), (1920, 1080)), (0, 0, 1920, 1080));
        assert_eq!(fit_rect((2560, 1440), (1920, 1080)), (0, 0, 1920, 1080));
        // 480p arrotondato a 854: nessuna banda.
        assert_eq!(fit_rect((1920, 1080), (854, 480)), (0, 0, 854, 480));
        // Finestra con la barra del titolo di pochi pixel in meno.
        assert_eq!(fit_rect((1920, 1076), (1920, 1080)), (0, 0, 1920, 1080));
        // 4:3 in 16:9: bande ai lati. 21:9 in 16:9: sopra e sotto.
        assert_eq!(fit_rect((1024, 768), (1920, 1080)), (240, 0, 1440, 1080));
        assert_eq!(fit_rect((3440, 1440), (1920, 1080)), (0, 138, 1920, 802));
        assert_eq!(fit_rect((800, 1600), (1920, 1080)), (690, 0, 540, 1080));
        assert_eq!(fit_rect((0, 0), (1920, 1080)), (0, 0, 1920, 1080));
    }

    #[test]
    fn mix_clamps() {
        let mut d = [0.8, -0.8, 0.1];
        mix_into(&mut d, &[0.5, -0.5, 0.2], 1.0);
        assert_eq!(d[0], 1.0);
        assert_eq!(d[1], -1.0);
        assert!((d[2] - 0.3).abs() < 1e-6);
    }
}
