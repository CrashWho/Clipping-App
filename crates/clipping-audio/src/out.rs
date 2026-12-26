//! Uscita audio WASAPI per il player: PCM float stereo 48 kHz (Windows
//! converte nel formato del dispositivo), coda interna, posizione suonata.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, IAudioRenderClient, eConsole, eRender,
};
use windows::Win32::System::Com::CLSCTX_ALL;

use super::{CHANNELS, Com, SAMPLE_RATE, enumerator, float_stereo_48k, frames_to_us};

/// Buffer del dispositivo: 60 ms (latenza bassa, seek reattivi).
const OUT_BUFFER_HNS: i64 = 600_000;
/// Dispositivo perso (cuffie staccate): ogni quanto si riprova ad aprirne uno.
const REOPEN_EVERY: Duration = Duration::from_millis(500);

#[derive(Default)]
struct State {
    queue: VecDeque<f32>,
    /// Frame presi dalla coda dall'ultimo `clear`.
    consumed: u64,
    /// Frame scritti nel buffer del dispositivo e non ancora suonati.
    padding: u64,
    paused: bool,
    volume: f32,
    /// Richieste per il thread: svuotare il buffer del dispositivo.
    reset: bool,
}

/// Uscita audio sul dispositivo predefinito; si ferma al drop.
pub struct AudioOut {
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl AudioOut {
    pub fn start() -> Result<AudioOut> {
        let state = Arc::new(Mutex::new(State {
            volume: 1.0,
            ..Default::default()
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let (st, sp) = (state.clone(), stop.clone());
        let thread = thread::Builder::new()
            .name("clipping-audio-out".into())
            .spawn(move || render(st, sp, tx))
            .context("avvio thread audio")?;
        match rx
            .recv()
            .unwrap_or_else(|_| Err(anyhow!("thread audio terminato")))
        {
            Ok(()) => Ok(AudioOut {
                state,
                stop,
                thread: Some(thread),
            }),
            Err(e) => {
                let _ = thread.join();
                Err(e)
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Accoda campioni stereo interleaved.
    pub fn push(&self, pcm: &[f32]) {
        self.lock().queue.extend(pcm);
    }

    /// Audio in coda non ancora passato al dispositivo, in µs.
    pub fn queued_us(&self) -> i64 {
        frames_to_us(self.lock().queue.len() / CHANNELS)
    }

    /// Audio effettivamente suonato dall'ultimo `clear`, in µs.
    pub fn played_us(&self) -> i64 {
        let s = self.lock();
        frames_to_us(s.consumed.saturating_sub(s.padding) as usize)
    }

    pub fn pause(&self) {
        self.lock().paused = true;
    }

    pub fn resume(&self) {
        self.lock().paused = false;
    }

    /// Butta la coda e il buffer del dispositivo; la posizione torna a 0.
    pub fn clear(&self) {
        let mut s = self.lock();
        s.queue.clear();
        s.consumed = 0;
        s.padding = 0;
        s.reset = true;
    }

    pub fn set_volume(&self, v: f32) {
        self.lock().volume = v.clamp(0.0, 1.0);
    }
}

/// Senza dispositivo la coda scorre in tempo reale nel vuoto, così
/// l'orologio del player continua ad avanzare.
fn drain_silent(s: &mut State, frames: usize) {
    let n = frames.min(s.queue.len() / CHANNELS);
    s.queue.drain(..n * CHANNELS);
    s.consumed += n as u64;
    s.padding = 0;
}

impl Drop for AudioOut {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn open() -> Result<(IAudioClient, IAudioRenderClient, u32)> {
    unsafe {
        let device = enumerator()?
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .context("nessuna uscita audio")?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None).context("IAudioClient")?;
        let format = float_stereo_48k();
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                OUT_BUFFER_HNS,
                0,
                &format.Format,
                None,
            )
            .context("IAudioClient::Initialize (uscita)")?;
        let size = client.GetBufferSize().context("GetBufferSize")?;
        let render: IAudioRenderClient = client.GetService().context("IAudioRenderClient")?;
        Ok((client, render, size))
    }
}

fn render(state: Arc<Mutex<State>>, stop: Arc<AtomicBool>, ready: mpsc::Sender<Result<()>>) {
    let _com = Com::init();
    let mut dev = match open() {
        Ok(v) => Some(v),
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let _ = ready.send(Ok(()));
    let mut running = false;
    // Frame del buffer del dispositivo che vengono dalla coda (il resto è silenzio).
    let mut real_in_device: u64 = 0;
    // Senza dispositivo: ultimo avanzamento a vuoto e ultimo tentativo di riapertura.
    let mut last_tick = Instant::now();
    let mut last_try = Instant::now();
    while !stop.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(5));
        let mut s = state.lock().unwrap_or_else(|e| e.into_inner());
        let Some((client, out, size)) = dev.as_ref() else {
            let now = Instant::now();
            if s.reset {
                s.reset = false;
            }
            if !s.paused {
                let frames = (now - last_tick).as_micros() as u64 * SAMPLE_RATE as u64 / 1_000_000;
                drain_silent(&mut s, frames as usize);
            }
            last_tick = now;
            if now - last_try >= REOPEN_EVERY {
                last_try = now;
                drop(s);
                if let Ok(d) = open() {
                    dev = Some(d);
                    running = false;
                    real_in_device = 0;
                }
            }
            continue;
        };
        let size = *size;
        unsafe {
            if s.reset {
                s.reset = false;
                let _ = client.Stop();
                let _ = client.Reset();
                running = false;
                real_in_device = 0;
            }
            if s.paused {
                if running {
                    let _ = client.Stop();
                    running = false;
                }
                continue;
            }
            let Ok(padding) = client.GetCurrentPadding() else {
                // Dispositivo sparito: si va avanti a vuoto finché ne torna uno.
                s.padding = 0;
                dev = None;
                running = false;
                last_tick = Instant::now();
                last_try = last_tick;
                continue;
            };
            // Il dispositivo suona prima i frame veri, poi il silenzio.
            real_in_device = real_in_device.min(padding as u64);
            let free = size.saturating_sub(padding) as usize;
            let avail = s.queue.len() / CHANNELS;
            let n = free.min(avail);
            if n > 0 {
                if let Ok(buf) = out.GetBuffer(n as u32) {
                    let dst = std::slice::from_raw_parts_mut(buf as *mut f32, n * CHANNELS);
                    let vol = s.volume;
                    for (d, v) in dst.iter_mut().zip(s.queue.drain(..n * CHANNELS)) {
                        *d = v * vol;
                    }
                    let _ = out.ReleaseBuffer(n as u32, 0);
                    s.consumed += n as u64;
                    real_in_device += n as u64;
                }
            } else if running && padding == 0 && free > 0 {
                // Coda vuota: un po' di silenzio per non far gracchiare il dispositivo.
                let fill = free.min((SAMPLE_RATE / 100) as usize) as u32;
                if out.GetBuffer(fill).is_ok() {
                    let _ = out.ReleaseBuffer(fill, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32);
                }
            }
            s.padding = real_in_device;
            if !running && (n > 0 || padding > 0) {
                running = client.Start().is_ok();
            }
        }
    }
    if let Some((client, _, _)) = dev {
        unsafe {
            let _ = client.Stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serve un'uscita audio: senza (es. runner CI) il test non dice niente.
    #[test]
    fn out_plays_and_advances() {
        let Ok(out) = AudioOut::start() else {
            eprintln!("nessuna uscita audio: test saltato");
            return;
        };
        out.push(&vec![0.0; 48_000 * 2 * 3 / 10]);
        thread::sleep(Duration::from_millis(400));
        assert!(out.played_us() >= 200_000, "suonati {} µs", out.played_us());
        assert_eq!(out.queued_us(), 0);
        out.clear();
        assert_eq!(out.played_us(), 0);
    }

    #[test]
    fn without_device_queue_drains_in_real_time() {
        let mut s = State {
            queue: vec![0.5; 48_000 * 2].into(),
            padding: 7,
            ..Default::default()
        };
        drain_silent(&mut s, 12_000);
        assert_eq!((s.consumed, s.padding), (12_000, 0));
        assert_eq!(s.queue.len(), 36_000 * 2);
        // Più di quanto c'è: si ferma alla coda.
        drain_silent(&mut s, 100_000);
        assert_eq!(s.consumed, 48_000);
        assert!(s.queue.is_empty());
    }
}
