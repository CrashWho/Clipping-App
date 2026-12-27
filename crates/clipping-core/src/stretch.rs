//! Audio più lento o più veloce con il tono di prima. Più lento ci pensa
//! [`Vocoder`]; più veloce si usa WSOLA: l'uscita è
//! fatta di pezzi di 20 ms presi dal file al passo della velocità, ognuno
//! spostato di poco dove combacia meglio con quello prima, e sfumati uno
//! nell'altro. Codice nostro, così anteprima ed export suonano uguali su
//! Windows e Linux. Tiene in memoria pochi centesimi di secondo.

use std::collections::VecDeque;

use crate::vocoder::Vocoder;

/// Passo d'uscita e lunghezza della sfumatura, in frame (20 ms a 48 kHz).
const HOP: usize = 960;
/// Quanto può spostarsi un pezzo per combaciare (15 ms).
const SEARCH: usize = 720;
/// La prima ricerca lavora su un campione ogni tanti (8 kHz bastano).
const DECIM: usize = 6;

/// Un tratto di audio stereo interlacciato letto in fila dal suo inizio.
pub struct Stretch {
    speed: f64,
    /// Sotto 1x i pezzi ripetuti gracchiano: fa tutto lui.
    slow: Option<Vocoder>,
    /// Ingresso ancora utile; `inp_at` è il frame del suo primo campione,
    /// contato dall'inizio del tratto.
    inp: Vec<f32>,
    inp_at: usize,
    /// Pezzi già prodotti.
    k: usize,
    /// Seguito naturale dell'ultimo pezzo: il prossimo deve somigliargli.
    tail: Vec<f32>,
    out: VecDeque<f32>,
}

impl Stretch {
    pub fn new(speed: f32) -> Stretch {
        let speed = f64::from(speed);
        Stretch {
            speed,
            slow: (speed < 1.0).then(|| Vocoder::new(speed)),
            inp: Vec::new(),
            inp_at: 0,
            k: 0,
            tail: Vec::new(),
            out: VecDeque::new(),
        }
    }

    /// I prossimi `n` frame d'uscita. `read(n)` dà i prossimi `n` frame del
    /// file, sempre in fila (silenzio dopo la fine).
    pub fn take(&mut self, n: usize, mut read: impl FnMut(usize) -> Vec<f32>) -> Vec<f32> {
        if let Some(v) = &mut self.slow {
            return v.take(n, read);
        }
        while self.out.len() < n * 2 {
            self.step(&mut read);
        }
        self.out.drain(..n * 2).collect()
    }

    fn step(&mut self, read: &mut impl FnMut(usize) -> Vec<f32>) {
        // La metà del pezzo cade nel punto del file che si vede in quel
        // momento. Il primo parte dall'inizio, senza cercare.
        let mid = (self.k as f64 + 0.5) * HOP as f64 * self.speed;
        let target = (mid - HOP as f64 / 2.0).max(0.0).round() as usize;
        let (lo, hi, target) = if self.k == 0 {
            (0, 0, 0)
        } else {
            (target.saturating_sub(SEARCH), target + SEARCH, target)
        };
        self.load(lo, hi + 2 * HOP, read);
        let pos = if self.k == 0 {
            0
        } else {
            self.best(lo, hi, target)
        };
        let seg = &self.inp[(pos - self.inp_at) * 2..][..HOP * 4];
        if self.tail.is_empty() {
            self.out.extend(&seg[..HOP * 2]);
        } else {
            for i in 0..HOP {
                let x = (i as f32 + 0.5) / HOP as f32;
                let g = x * x * (3.0 - 2.0 * x);
                for c in 0..2 {
                    let j = i * 2 + c;
                    self.out.push_back(self.tail[j] * (1.0 - g) + seg[j] * g);
                }
            }
        }
        self.tail.clear();
        self.tail.extend_from_slice(&seg[HOP * 2..]);
        self.k += 1;
    }

    /// Ingresso da `lo` a `end` (frame dall'inizio): butta quello prima.
    fn load(&mut self, lo: usize, end: usize, read: &mut impl FnMut(usize) -> Vec<f32>) {
        let have = self.inp_at + self.inp.len() / 2;
        if lo > have {
            // Velocità alta: il pezzo in mezzo non serve, ma va letto.
            let mut skip = lo - have;
            while skip > 0 {
                let n = skip.min(HOP);
                read(n);
                skip -= n;
            }
            self.inp.clear();
            self.inp_at = lo;
        } else if lo > self.inp_at {
            self.inp.drain(..(lo - self.inp_at) * 2);
            self.inp_at = lo;
        }
        let have = self.inp_at + self.inp.len() / 2;
        if end > have {
            let mut pcm = read(end - have);
            pcm.resize((end - have) * 2, 0.0);
            self.inp.extend_from_slice(&pcm);
        }
    }

    fn mono(&self, frame: usize) -> f32 {
        let j = (frame - self.inp_at) * 2;
        self.inp[j] + self.inp[j + 1]
    }

    /// Punto fra `lo` e `hi` dove l'ingresso somiglia di più a `tail`; a
    /// parità resta `target` (silenzio).
    fn best(&self, lo: usize, hi: usize, target: usize) -> usize {
        let tail: Vec<f32> = self.tail.chunks(2).map(|f| f[0] + f[1]).collect();
        // Somiglianza a passi di `step` campioni, normalizzata sull'energia.
        let score = |pos: usize, step: usize| {
            let (mut c, mut e) = (0f32, 1e-6f32);
            for i in (0..HOP).step_by(step) {
                let s = self.mono(pos + i);
                c += s * tail[i];
                e += s * s;
            }
            c / e.sqrt()
        };
        let pick = |from: usize, to: usize, by: usize, start: usize, step: usize| {
            let mut best = (score(start, step), start);
            let mut p = from;
            while p <= to {
                let s = score(p, step);
                if s > best.0 + 1e-6 {
                    best = (s, p);
                }
                p += by;
            }
            best.1
        };
        let rough = pick(lo, hi, DECIM, target, DECIM);
        pick(
            rough.saturating_sub(DECIM).max(lo),
            (rough + DECIM).min(hi),
            1,
            rough,
            2,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: usize = 48_000;

    /// Seno a `hz` lungo `secs` secondi, stirato: `n` frame d'uscita.
    fn sine(hz: f32, speed: f32, n: usize, block: usize) -> Vec<f32> {
        let mut at = 0usize;
        let mut read = |n: usize| {
            let v = (at..at + n)
                .flat_map(|i| {
                    let s = 0.5 * (i as f32 / RATE as f32 * hz * std::f32::consts::TAU).sin();
                    [s, s]
                })
                .collect();
            at += n;
            v
        };
        let mut st = Stretch::new(speed);
        let mut out = Vec::new();
        while out.len() < n * 2 {
            out.extend(st.take(block, &mut read));
        }
        out.truncate(n * 2);
        out
    }

    /// Frequenza dai passaggi per lo zero.
    fn hz(pcm: &[f32]) -> f32 {
        let l: Vec<f32> = pcm.chunks(2).map(|f| f[0]).collect();
        let ups = l.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        ups as f32 * RATE as f32 / l.len() as f32
    }

    #[test]
    fn pitch_stays_the_same() {
        for speed in [0.25, 0.5, 0.75, 1.5, 2.0, 4.0] {
            for f in [110.0, 440.0, 1000.0] {
                let out = sine(f, speed, RATE, 1024);
                let got = hz(&out);
                assert!((got - f).abs() < f * 0.02 + 1.0, "{speed}x {f} Hz: {got}");
            }
        }
    }

    #[test]
    fn loudness_stays_and_no_clicks() {
        for speed in [0.25, 0.5, 2.0, 4.0] {
            let out = sine(440.0, speed, RATE, 960);
            let rms = (out.iter().map(|s| s * s).sum::<f32>() / out.len() as f32).sqrt();
            assert!((rms - 0.3535).abs() < 0.03, "{speed}x rms {rms}");
            let l: Vec<f32> = out.chunks(2).map(|f| f[0]).collect();
            // Un seno a 440 Hz fra due campioni cambia al massimo di 0,03.
            let jump = l
                .windows(2)
                .map(|w| (w[1] - w[0]).abs())
                .fold(0.0, f32::max);
            assert!(jump < 0.06, "{speed}x salto {jump}");
        }
    }

    #[test]
    fn events_land_where_the_video_shows_them() {
        // Un colpo a 0,5 s nel file: a 0,5x si sente a 1 s, a 2x a 0,25 s.
        for speed in [0.5f32, 2.0] {
            let mut at = 0usize;
            let mut read = |n: usize| {
                let v: Vec<f32> = (at..at + n)
                    .flat_map(|i| {
                        let on = (RATE / 2..RATE / 2 + 480).contains(&i);
                        [if on { 0.8 } else { 0.0 }; 2]
                    })
                    .collect();
                at += n;
                v
            };
            let out = Stretch::new(speed).take(2 * RATE, &mut read);
            let first = out.chunks(2).position(|f| f[0].abs() > 0.1).unwrap();
            let want = (RATE as f32 / 2.0 / speed) as i64;
            assert!(
                (first as i64 - want).abs() < 1_500,
                "{speed}x: {first} vs {want}"
            );
        }
    }

    /// Rallentando un rumore il volume resta fermo: i pezzi ripetuti lo
    /// facevano tremare a 50 Hz, e le voci gracchiavano.
    #[test]
    fn slow_noise_does_not_flutter() {
        for speed in [0.25, 0.5, 0.75] {
            let mut x = 1u32;
            let mut read = |n: usize| {
                (0..n * 2)
                    .map(|_| {
                        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        (x >> 8) as f32 / (1 << 24) as f32 - 0.5
                    })
                    .collect()
            };
            let out = Stretch::new(speed).take(2 * RATE, &mut read);
            // Volume ogni 2,5 ms, e quanto ne varia a 50 Hz.
            let vol: Vec<f32> = out[RATE / 5..]
                .chunks_exact(240)
                .map(|c| (c.iter().map(|s| s * s).sum::<f32>() / 240.0).sqrt())
                .collect();
            let (mut re, mut im) = (0.0, 0.0);
            for (i, v) in vol.iter().enumerate() {
                let a = i as f32 * 0.0025 * 50.0 * std::f32::consts::TAU;
                re += v * a.cos();
                im += v * a.sin();
            }
            let flutter = re.hypot(im) / vol.iter().sum::<f32>();
            assert!(flutter < 0.015, "{speed}x: {flutter}");
        }
    }

    #[test]
    fn block_size_does_not_change_the_sound() {
        assert_eq!(sine(300.0, 0.5, 9_600, 960), sine(300.0, 0.5, 9_600, 1024));
    }
}
