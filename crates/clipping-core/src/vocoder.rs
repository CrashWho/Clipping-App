//! Audio rallentato con il tono di prima (vocoder di fase): finestre di 43 ms
//! passate alle frequenze e rimesse in fila più distanti, con le fasi portate
//! avanti di quanto sarebbero avanzate da sole. Rispetto ai pezzi ripetuti di
//! `stretch` non trema né gracchia, che si sente tanto più quanto più si
//! rallenta. Ogni picco si porta dietro le frequenze vicine, e i due canali
//! girano insieme: il suono resta a fuoco e al suo posto.

use std::collections::VecDeque;
use std::sync::Arc;

use rustfft::num_complex::Complex32;
use rustfft::{Fft, FftPlanner};

/// Finestra e passo d'uscita, in frame.
const N: usize = 2048;
const HOP: usize = N / 4;
/// Frequenze fino a metà campionamento.
const BINS: usize = N / 2 + 1;
/// Somma dei quadrati della finestra di Hann a questo passo.
const OVERLAP: f32 = 1.5;
/// Primo giro: la finestra tocca appena l'inizio dell'uscita.
const FIRST: i64 = -(N as i64 / 2 / HOP as i64) + 1;

/// Spettro dei due canali.
type Spectrum = [Vec<Complex32>; 2];

pub struct Vocoder {
    speed: f64,
    fwd: Arc<dyn Fft<f32>>,
    inv: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    /// Ingresso interlacciato ancora utile; `inp_at` è il frame del suo primo
    /// campione (negativo: silenzio prima dell'inizio).
    inp: VecDeque<f32>,
    inp_at: i64,
    k: i64,
    /// Spettro d'uscita del giro prima.
    last: Option<Spectrum>,
    /// Uscita in costruzione: i prossimi `N` frame.
    acc: Vec<f32>,
    out: VecDeque<f32>,
}

impl Vocoder {
    pub fn new(speed: f64) -> Vocoder {
        let mut plan = FftPlanner::new();
        let window = (0..N)
            .map(|i| 0.5 - 0.5 * (i as f32 / N as f32 * std::f32::consts::TAU).cos())
            .collect();
        let inp_at = (FIRST as f64 * HOP as f64 * speed) as i64 - (N / 2 + HOP) as i64 - 1;
        Vocoder {
            speed,
            fwd: plan.plan_fft_forward(N),
            inv: plan.plan_fft_inverse(N),
            window,
            inp: std::iter::repeat_n(0.0, (-inp_at) as usize * 2).collect(),
            inp_at,
            k: FIRST,
            last: None,
            acc: vec![0.0; N * 2],
            out: VecDeque::new(),
        }
    }

    /// Come `Stretch::take`.
    pub fn take(&mut self, n: usize, mut read: impl FnMut(usize) -> Vec<f32>) -> Vec<f32> {
        while self.out.len() < n * 2 {
            self.step(&mut read);
        }
        self.out.drain(..n * 2).collect()
    }

    fn step(&mut self, read: &mut impl FnMut(usize) -> Vec<f32>) {
        // Centro della finestra nel file: il punto che si vede ora.
        let mid = (self.k as f64 * HOP as f64 * self.speed).round() as i64;
        let from = mid - (N / 2) as i64;
        let need = from + N as i64 - (self.inp_at + self.inp.len() as i64 / 2);
        if need > 0 {
            let mut pcm = read(need as usize);
            pcm.resize(need as usize * 2, 0.0);
            self.inp.extend(pcm);
        }
        let old = (from - HOP as i64 - self.inp_at).max(0) as usize;
        self.inp.drain(..old * 2);
        self.inp_at += old as i64;

        let mut now = self.spectrum(from);
        if let Some(last) = &self.last {
            // Lo stesso punto un passo prima: fra i due spettri c'è l'avanzare
            // vero delle fasi.
            let before = self.spectrum(from - HOP as i64);
            lock_phases(&mut now, &before, last);
        }
        self.add(&now);
        self.last = Some(now);
        let ready = self.acc.drain(..HOP * 2);
        // I frame prima dell'inizio non esistono.
        if self.k * HOP as i64 >= (N / 2) as i64 {
            self.out.extend(ready);
        } else {
            drop(ready);
        }
        self.acc.resize(N * 2, 0.0);
        self.k += 1;
    }

    fn spectrum(&self, from: i64) -> Spectrum {
        let at = (from - self.inp_at) as usize * 2;
        // Due segnali reali in una trasformata sola: sinistro e destro.
        let mut z: Vec<Complex32> = (0..N)
            .map(|i| {
                Complex32::new(self.inp[at + i * 2], self.inp[at + i * 2 + 1]) * self.window[i]
            })
            .collect();
        self.fwd.process(&mut z);
        let (mut l, mut r) = (Vec::with_capacity(BINS), Vec::with_capacity(BINS));
        for b in 0..BINS {
            let (p, q) = (z[b], z[(N - b) % N].conj());
            l.push((p + q) * 0.5);
            r.push((p - q) * Complex32::new(0.0, -0.5));
        }
        [l, r]
    }

    /// Torna al suono e lo somma all'uscita.
    fn add(&mut self, s: &Spectrum) {
        let i = Complex32::new(0.0, 1.0);
        let mut z = vec![Complex32::default(); N];
        for b in 0..BINS {
            // Estremi: reali per definizione.
            let edge = b == 0 || b == N / 2;
            let fix = |c: Complex32| if edge { Complex32::new(c.re, 0.0) } else { c };
            let (l, r) = (fix(s[0][b]), fix(s[1][b]));
            z[b] = l + r * i;
            if !edge {
                z[N - b] = l.conj() + r.conj() * i;
            }
        }
        self.inv.process(&mut z);
        for (j, c) in z.iter().enumerate() {
            let g = self.window[j] / (N as f32 * OVERLAP);
            self.acc[j * 2] += c.re * g;
            self.acc[j * 2 + 1] += c.im * g;
        }
    }
}

/// Gira le fasi di `now` in modo che ogni picco continui da `last` (l'uscita
/// di prima) avanzando quanto da `before` a `now`.
fn lock_phases(now: &mut Spectrum, before: &Spectrum, last: &Spectrum) {
    let mag: Vec<f32> = (0..BINS)
        .map(|b| now[0][b].norm_sqr() + now[1][b].norm_sqr())
        .collect();
    let peaks: Vec<usize> = (0..BINS)
        .filter(|&b| {
            let near = b.saturating_sub(2)..(b + 3).min(BINS);
            near.clone()
                .all(|o| mag[o] < mag[b] || (mag[o] == mag[b] && o >= b))
        })
        .collect();
    let mut start = 0;
    for (i, &p) in peaks.iter().enumerate() {
        // Confine fra due picchi: il punto più basso.
        let end = match peaks.get(i + 1) {
            Some(&q) => {
                (p..q)
                    .min_by(|a, b| mag[*a].total_cmp(&mag[*b]))
                    .unwrap_or(p)
                    + 1
            }
            None => BINS,
        };
        let z = last[0][p] * before[0][p].conj() + last[1][p] * before[1][p].conj();
        let len = z.norm();
        let turn = if len > 1e-12 {
            z / len
        } else {
            Complex32::new(1.0, 0.0)
        };
        for c in now.iter_mut() {
            for v in &mut c[start..end] {
                *v *= turn;
            }
        }
        start = end;
    }
}
