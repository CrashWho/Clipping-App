//! Logica pura del player e del taglio rapido.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use crate::config::{Container, video_exists};

/// Frequenza del mix audio del player.
pub const MIX_RATE: u64 = 48_000;

/// Mix di più tracce audio stereo per posizione (frame a 48 kHz dall'origine
/// del mix). Esce solo la parte che tutte le tracce hanno già coperto, salvo
/// una traccia ferma più di 1 s indietro (silenziosa o finita): non si aspetta.
pub struct Mixer {
    buf: VecDeque<f32>,
    /// Frame del primo campione di `buf`.
    base: u64,
    /// Fin dove è arrivata ogni traccia, in frame.
    upto: Vec<u64>,
}

impl Mixer {
    pub fn new(streams: usize) -> Mixer {
        Mixer {
            buf: VecDeque::new(),
            base: 0,
            upto: vec![0; streams.max(1)],
        }
    }

    /// Somma `pcm * gain` della traccia `stream` a partire dal frame `at`.
    /// La parte già uscita si perde.
    pub fn add(&mut self, stream: usize, at: u64, pcm: &[f32], gain: f32) {
        let frames = (pcm.len() / 2) as u64;
        let end = at + frames;
        if let Some(u) = self.upto.get_mut(stream) {
            *u = (*u).max(end);
        }
        let need = (end.saturating_sub(self.base) * 2) as usize;
        if self.buf.len() < need {
            self.buf.resize(need, 0.0);
        }
        let skip = self.base.saturating_sub(at) as usize * 2;
        let start = at.saturating_sub(self.base) as usize * 2;
        for (i, v) in pcm.iter().skip(skip).enumerate() {
            self.buf[start + i] += v * gain;
        }
    }

    fn take(&mut self, to: u64) -> Vec<f32> {
        let n = (to.saturating_sub(self.base) * 2) as usize;
        let n = n.min(self.buf.len());
        let mut out: Vec<f32> = self.buf.drain(..n).collect();
        self.base += (n / 2) as u64;
        clamp_pcm(&mut out);
        out
    }

    /// Campioni pronti (coperti da tutte le tracce).
    pub fn take_ready(&mut self) -> Vec<f32> {
        let max = self.upto.iter().copied().max().unwrap_or(0);
        let min = self.upto.iter().copied().min().unwrap_or(0);
        let ready = min.max(max.saturating_sub(MIX_RATE));
        self.take(ready)
    }

    /// Tutto quello che resta (fine file).
    pub fn finish(&mut self) -> Vec<f32> {
        let max = self.upto.iter().copied().max().unwrap_or(0);
        self.take(max)
    }
}

/// Durata minima di un taglio.
pub const MIN_CUT_US: i64 = 500_000;

/// Tempo come `m:ss.cc` (o `h:mm:ss.cc` sopra l'ora). Negativi come 0.
pub fn fmt_tc(us: i64) -> String {
    let cs = us.max(0) / 10_000;
    let (h, m, s, c) = (cs / 360_000, cs / 6_000 % 60, cs / 100 % 60, cs % 100);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}.{c:02}")
    } else {
        format!("{m}:{s:02}.{c:02}")
    }
}

/// Inizio e fine del taglio rapido.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Marks {
    pub start_us: i64,
    pub end_us: i64,
}

impl Marks {
    pub fn full(dur_us: i64) -> Marks {
        Marks {
            start_us: 0,
            end_us: dur_us.max(0),
        }
    }

    pub fn is_full(&self, dur_us: i64) -> bool {
        self.start_us <= 0 && self.end_us >= dur_us
    }

    /// Nuovo inizio; oltre la fine sposta la fine a fine clip.
    pub fn set_start(&mut self, us: i64, dur_us: i64) {
        let us = us.clamp(0, dur_us.max(0));
        if us >= self.end_us {
            self.end_us = dur_us;
        }
        self.start_us = us.min(self.end_us - MIN_CUT_US).max(0);
    }

    /// Nuova fine; prima dell'inizio riporta l'inizio a 0.
    pub fn set_end(&mut self, us: i64, dur_us: i64) {
        let us = us.clamp(0, dur_us.max(0));
        if us <= self.start_us {
            self.start_us = 0;
        }
        self.end_us = us.max(self.start_us + MIN_CUT_US).min(dur_us.max(0));
    }
}

/// Posizione dopo uno spostamento relativo, dentro la clip.
pub fn seek_by(cur_us: i64, delta_us: i64, dur_us: i64) -> i64 {
    cur_us.saturating_add(delta_us).clamp(0, dur_us.max(0))
}

/// `<stem> (<suffix>).<formato>` in `dir`, numerato se esiste già (in un
/// formato qualsiasi): mai un file esistente.
pub fn unique_name(dir: &Path, stem: &str, suffix: &str, container: Container) -> PathBuf {
    let ext = container.ext();
    let mut n = 1;
    loop {
        let name = if n == 1 {
            format!("{stem} ({suffix}).{ext}")
        } else {
            format!("{stem} ({suffix} {n}).{ext}")
        };
        let p = dir.join(name);
        if !video_exists(&p) {
            return p;
        }
        n += 1;
    }
}

fn secs(us: i64) -> String {
    format!("{}.{:03}", us / 1_000_000, us % 1_000_000 / 1_000)
}

/// Argomenti di `ffmpeg` per il taglio senza ricodifica, con tutte le tracce.
/// Il file parte dal keyframe prima dell'inizio (serve a decodificare), ma
/// con tempi negativi: l'edit list li salta e la clip inizia nel punto scelto.
/// `hvc1`: HEVC da un MKV, che non dice il tipo giusto per i lettori Apple.
pub fn trim_args(src: &Path, dst: &Path, start_us: i64, end_us: i64, hvc1: bool) -> Vec<String> {
    let start = start_us.max(0);
    let dur = (end_us - start).max(0);
    let src = src.to_string_lossy();
    let dst = dst.to_string_lossy();
    let (ss, t) = (secs(start), secs(dur));
    let tag: &[&str] = if hvc1 { &["-tag:v", "hvc1"] } else { &[] };
    let mut args = vec![
        "-hide_banner",
        "-nostdin",
        "-y",
        "-ss",
        &ss,
        "-i",
        &src,
        "-t",
        &t,
        "-map",
        "0",
        "-c",
        "copy",
        "-avoid_negative_ts",
        "disabled",
        "-movflags",
        "+faststart",
    ];
    args.extend(tag);
    args.push(&dst);
    args.iter().map(|s| s.to_string()).collect()
}

/// Argomenti di `ffmpeg` per copiare video e audio in un altro formato,
/// senza ricodifica.
pub fn remux_args(src: &Path, dst: &Path, hvc1: bool) -> Vec<String> {
    let src = src.to_string_lossy();
    let dst = dst.to_string_lossy();
    let mut args = vec![
        "-hide_banner",
        "-nostdin",
        "-y",
        "-i",
        &src,
        "-map",
        "0:v:0",
        "-map",
        "0:a?",
        "-c",
        "copy",
        "-movflags",
        "+faststart",
    ];
    if hvc1 {
        args.extend(["-tag:v", "hvc1"]);
    }
    args.push(&dst);
    args.iter().map(|s| s.to_string()).collect()
}

/// Somma `src * gain` dentro `dst` (fino alla lunghezza minore).
pub fn mix_add(dst: &mut [f32], src: &[f32], gain: f32) {
    for (d, s) in dst.iter_mut().zip(src) {
        *d += s * gain;
    }
}

/// Limita i campioni a [-1, 1].
pub fn clamp_pcm(buf: &mut [f32]) {
    for v in buf {
        *v = v.clamp(-1.0, 1.0);
    }
}

/// Posizione in campioni (48 kHz) di un istante in µs, arrotondata: con la
/// troncatura i frame AAC (21 333,33 µs) finivano un campione addosso al
/// precedente e quel campione si sommava due volte (gracchio).
pub fn us_to_frame(us: i64) -> u64 {
    (us.max(0) as f64 * MIX_RATE as f64 / 1e6).round() as u64
}

/// Frame audio (48 kHz) di un blocco che inizia a `pts_us` da saltare per
/// partire da `from_us`. Dopo un seek il decoder riparte dal keyframe prima:
/// quei campioni vanno scartati, non messi tutti allo zero (si sommavano e
/// gracchiava).
pub fn frames_before(pts_us: i64, from_us: i64) -> usize {
    if pts_us >= from_us {
        return 0;
    }
    ((from_us - pts_us) as f64 * 48_000.0 / 1e6).round() as usize
}

/// Durata di un picco della forma d'onda.
pub const PEAK_US: i64 = 10_000;
/// Campioni (stereo interleaved, 48 kHz) per picco.
const PEAK_SAMPLES: usize = 480 * 2;

/// Forma d'onda compatta: il picco di ogni 10 ms in 0-255 (6 KB al minuto).
#[derive(Default)]
pub struct Peaks {
    out: Vec<u8>,
    max: f32,
    n: usize,
}

impl Peaks {
    pub fn push(&mut self, pcm: &[f32]) {
        for s in pcm {
            self.max = self.max.max(s.abs());
            self.n += 1;
            if self.n == PEAK_SAMPLES {
                self.flush();
            }
        }
    }

    fn flush(&mut self) {
        self.out.push((self.max.min(1.0) * 255.0).round() as u8);
        self.max = 0.0;
        self.n = 0;
    }

    pub fn finish(mut self) -> Vec<u8> {
        if self.n > 0 {
            self.flush();
        }
        self.out
    }
}

/// Margine sopra e sotto della linea del volume in un elemento audio.
pub const VOL_PAD: f32 = 3.0;
/// Volume massimo della linea (200%).
const VOL_MAX: f32 = 2.0;

/// Altezza della linea del volume in un elemento alto `h`: 100% a metà.
pub fn vol_to_y(vol: f32, h: f32) -> f32 {
    let v = vol.clamp(0.0, VOL_MAX) / VOL_MAX;
    h - VOL_PAD - v * (h - 2.0 * VOL_PAD)
}

/// Inverso di [`vol_to_y`], limitato a 0-200%.
pub fn y_to_vol(y: f32, h: f32) -> f32 {
    let span = (h - 2.0 * VOL_PAD).max(1.0);
    ((h - VOL_PAD - y) / span * VOL_MAX).clamp(0.0, VOL_MAX)
}

/// Orologio della riproduzione. L'audio dice dove siamo, ma a gradini di 10 ms
/// e più (il dispositivo suona a blocchi): presi così com'è, i fotogrammi
/// cadrebbero a passi irregolari, e a 4x si vede. Qui il tempo scorre liscio e
/// l'audio lo corregge un po' alla volta.
#[derive(Debug, Clone, Copy, Default)]
pub struct Clock {
    pos: f64,
}

impl Clock {
    /// Oltre questo distacco si va dritti all'audio.
    const FAR_US: f64 = 60_000.0;
    /// Quanto si può stare davanti all'audio (se si ferma, ci si ferma).
    const AHEAD_US: f64 = 30_000.0;
    /// In quanto tempo si recupera un distacco.
    const SETTLE_US: f64 = 200_000.0;

    /// Sono passati `dt_us` e l'audio è a `audio_us` dall'inizio.
    pub fn tick(&mut self, audio_us: i64, dt_us: i64) {
        let audio = audio_us as f64;
        // Il dispositivo non è ancora partito.
        if audio <= 0.0 {
            return;
        }
        let dt = dt_us.max(0) as f64;
        let next = self.pos + dt;
        let off = audio - next;
        self.pos = if off > Self::FAR_US {
            audio
        } else {
            // Mai indietro.
            (next + off * (dt / Self::SETTLE_US).min(1.0))
                .min(audio + Self::AHEAD_US)
                .max(self.pos)
        };
    }

    pub fn us(&self) -> i64 {
        self.pos as i64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_frame_positions_are_contiguous() {
        // Frame AAC da 1024 campioni: i pts in µs sono arrotondati, la
        // posizione in campioni deve tornare esatta (niente campioni sommati
        // due volte fra un frame e l'altro).
        for k in 0..2000i64 {
            let pts = (k as f64 * 1024.0 * 1e6 / 48_000.0).round() as i64;
            assert_eq!(us_to_frame(pts), (k * 1024) as u64, "frame {k}");
        }
        assert_eq!(us_to_frame(-5), 0);
    }

    #[test]
    fn audio_before_seek_point_is_skipped() {
        assert_eq!(frames_before(0, 0), 0);
        assert_eq!(frames_before(500_000, 0), 0);
        assert_eq!(frames_before(-21_333, 0), 1024);
        assert_eq!(frames_before(1_000_000, 1_500_000), 24_000);
    }

    #[test]
    fn peaks_one_value_every_10_ms() {
        let mut acc = Peaks::default();
        acc.push(&vec![0.5f32; 480 * 2]);
        let mut loud = vec![0.1f32; 480 * 2];
        loud[301] = -1.0;
        acc.push(&loud[..400]);
        acc.push(&loud[400..]);
        acc.push(&[0.2, 0.2]); // resto incompleto
        let out = acc.finish();
        assert_eq!(out.len(), 3);
        assert_eq!(out[0], 128);
        assert_eq!(out[1], 255);
        assert_eq!(out[2], 51);
        assert_eq!(PEAK_US, 10_000);
    }

    #[test]
    fn volume_line_maps_both_ways() {
        let h = 30.0;
        assert_eq!(vol_to_y(1.0, h), 15.0);
        assert_eq!(vol_to_y(2.0, h), VOL_PAD);
        assert_eq!(vol_to_y(0.0, h), h - VOL_PAD);
        for v in [0.0, 0.37, 1.0, 1.6, 2.0] {
            assert!((y_to_vol(vol_to_y(v, h), h) - v).abs() < 1e-4);
        }
        assert_eq!(y_to_vol(-50.0, h), 2.0);
        assert_eq!(y_to_vol(500.0, h), 0.0);
    }

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("clipping-pb-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn timecode() {
        assert_eq!(fmt_tc(7_250_000), "0:07.25");
        assert_eq!(fmt_tc(62_000_000), "1:02.00");
        assert_eq!(fmt_tc(3_600_000_000), "1:00:00.00");
        assert_eq!(fmt_tc(-5), "0:00.00");
        assert_eq!(fmt_tc(9_999), "0:00.00");
    }

    #[test]
    fn marks_clamp_and_push() {
        let dur = 10_000_000;
        let mut m = Marks::full(dur);
        assert!(m.is_full(dur));
        m.set_start(2_000_000, dur);
        m.set_end(5_000_000, dur);
        assert_eq!(
            m,
            Marks {
                start_us: 2_000_000,
                end_us: 5_000_000
            }
        );
        assert!(!m.is_full(dur));
        // Inizio oltre la fine: la fine va a fine clip.
        m.set_start(7_000_000, dur);
        assert_eq!(
            m,
            Marks {
                start_us: 7_000_000,
                end_us: dur
            }
        );
        // Fine prima dell'inizio: l'inizio torna a 0.
        m.set_end(3_000_000, dur);
        assert_eq!(
            m,
            Marks {
                start_us: 0,
                end_us: 3_000_000
            }
        );
        // Distanza minima.
        m.set_start(2_900_000, dur);
        assert_eq!(m.end_us - m.start_us, MIN_CUT_US);
        assert_eq!(m.start_us, 3_000_000 - MIN_CUT_US);
        // Clamp.
        m.set_end(99_000_000, dur);
        assert_eq!(m.end_us, dur);
        m.set_start(-4, dur);
        assert_eq!(m.start_us, 0);
        // Inizio vicinissimo a fine clip.
        m.set_start(dur, dur);
        assert_eq!(
            m,
            Marks {
                start_us: dur - MIN_CUT_US,
                end_us: dur
            }
        );
    }

    #[test]
    fn seek_clamps() {
        assert_eq!(seek_by(1_000_000, -5_000_000, 10_000_000), 0);
        assert_eq!(seek_by(8_000_000, 5_000_000, 10_000_000), 10_000_000);
        assert_eq!(seek_by(3_000_000, 5_000_000, 10_000_000), 8_000_000);
    }

    #[test]
    fn unique_names() {
        let d = tmpdir("uniq");
        let a = unique_name(&d, "R6 2026", "taglio", Container::Mp4);
        assert_eq!(a, d.join("R6 2026 (taglio).mp4"));
        std::fs::write(&a, b"x").unwrap();
        // Occupato anche se l'altro è in un formato diverso.
        let b = unique_name(&d, "R6 2026", "taglio", Container::Mkv);
        assert_eq!(b, d.join("R6 2026 (taglio 2).mkv"));
        std::fs::write(&b, b"x").unwrap();
        assert_eq!(
            unique_name(&d, "R6 2026", "taglio", Container::Mp4),
            d.join("R6 2026 (taglio 3).mp4")
        );
    }

    #[test]
    fn trim_command() {
        let a = trim_args(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            1_500_000,
            4_250_000,
            false,
        );
        let want = [
            "-hide_banner",
            "-nostdin",
            "-y",
            "-ss",
            "1.500",
            "-i",
            "in.mp4",
            "-t",
            "2.750",
            "-map",
            "0",
            "-c",
            "copy",
            "-avoid_negative_ts",
            "disabled",
            "-movflags",
            "+faststart",
            "out.mp4",
        ];
        assert_eq!(a, want);
    }

    #[test]
    fn mixing() {
        let mut d = vec![0.5, -0.5, 0.0];
        mix_add(&mut d, &[0.75, -0.75], 1.0);
        assert_eq!(d, [1.25, -1.25, 0.0]);
        mix_add(&mut d, &[0.0, 0.0, 1.0, 1.0], 0.5);
        assert_eq!(d, [1.25, -1.25, 0.5]);
        clamp_pcm(&mut d);
        assert_eq!(d, [1.0, -1.0, 0.5]);
    }
    #[test]
    fn mixer_waits_for_all_streams() {
        let mut m = Mixer::new(2);
        m.add(0, 0, &[0.25; 8], 1.0); // 4 frame
        assert!(
            m.take_ready().is_empty(),
            "lo stream 1 non è ancora arrivato"
        );
        m.add(1, 0, &[0.5; 4], 1.0); // 2 frame
        assert_eq!(m.take_ready(), vec![0.75; 4]);
        m.add(1, 2, &[0.5; 4], 0.5);
        assert_eq!(m.take_ready(), vec![0.5; 4]);
        assert!(m.take_ready().is_empty());
    }

    #[test]
    fn mixer_fills_gaps_and_finishes() {
        let mut m = Mixer::new(1);
        // Buco di 2 frame tra due pacchetti: silenzio.
        m.add(0, 2, &[1.0, 1.0], 1.0);
        assert_eq!(m.take_ready(), vec![0.0, 0.0, 0.0, 0.0, 1.0, 1.0]);
        let mut m = Mixer::new(2);
        m.add(0, 0, &[0.1; 4], 1.0);
        assert_eq!(m.finish(), vec![0.1; 4]);
    }

    #[test]
    fn mixer_does_not_wait_forever_for_a_silent_stream() {
        let mut m = Mixer::new(2);
        m.add(0, 0, &vec![0.0; 2 * 60_000], 1.0);
        // Lo stream 1 è indietro più di 1 s: si suona fino a 1 s dietro.
        assert_eq!(m.take_ready().len(), 2 * (60_000 - 48_000));
    }

    #[test]
    fn mixer_clamps_output() {
        let mut m = Mixer::new(2);
        m.add(0, 0, &[0.8, -0.8], 1.0);
        m.add(1, 0, &[0.8, -0.8], 1.0);
        assert_eq!(m.take_ready(), vec![1.0, -1.0]);
    }

    /// Audio a gradini di 10 ms letto ogni 5, finestra a 60 e 144 Hz.
    #[test]
    fn clock_is_smooth_and_follows_the_audio() {
        for hz in [60, 144] {
            let dt = 1_000_000 / hz;
            let audio = |t: i64| ((t - 25_000).max(0) / 5_000 * 5_000) / 10_000 * 10_000;
            let mut c = Clock::default();
            let (mut worst, mut last) = (0, 0);
            for i in 1..hz * 5 {
                let t = i * dt;
                c.tick(audio(t), dt);
                if t > 500_000 {
                    worst = worst.max((c.us() - last - dt).abs());
                    assert!((c.us() - audio(t)).abs() < 20_000, "{hz} Hz a {t}");
                }
                last = c.us();
            }
            // Preso dall'audio il passo sbaglia di 7-10 ms.
            assert!(worst < 1_000, "{hz} Hz: {worst} µs");
        }
    }

    #[test]
    fn clock_waits_and_catches_up() {
        let mut c = Clock::default();
        c.tick(0, 16_000);
        assert_eq!(c.us(), 0);
        // Audio fermo: un soffio avanti e poi aspetta, mai indietro.
        for _ in 0..100 {
            c.tick(10_000, 16_000);
        }
        assert_eq!(c.us(), 40_000);
        c.tick(5_000, 16_000);
        assert_eq!(c.us(), 40_000);
        c.tick(500_000, 16_000);
        assert_eq!(c.us(), 500_000);
    }
}
