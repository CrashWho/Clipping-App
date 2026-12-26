//! Motore di riproduzione del player: un thread legge la clip (video BGRA,
//! audio mixato verso WASAPI), la UI chiede il frame da mostrare.
//!
//! Orologio: l'audio effettivamente suonato; senza audio, l'orologio a muro.
//! Ogni seek alza una generazione: quello che arriva da prima si butta.

/// Indice dell'ultimo frame da mostrare all'istante `clock_us`: l'ultimo con
/// pts non oltre `clock_us + tol_us`. `pts` è in ordine crescente.
pub fn pick_frame(pts: &[i64], clock_us: i64, tol_us: i64) -> Option<usize> {
    let n = pts.partition_point(|&p| p <= clock_us + tol_us);
    n.checked_sub(1)
}

/// Frame da mostrare: quello dell'orologio; da fermi, appena aperto o dopo un
/// seek (`first_ok`), il primo arrivato anche se è oltre l'orologio.
pub fn pick_shown(pts: &[i64], clock_us: i64, tol_us: i64, first_ok: bool) -> Option<usize> {
    pick_frame(pts, clock_us, tol_us).or_else(|| (first_ok && !pts.is_empty()).then_some(0))
}

#[cfg(any(windows, target_os = "linux"))]
pub use imp::Playback;

#[cfg(any(windows, target_os = "linux"))]
mod imp {
    use std::collections::VecDeque;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use anyhow::{Result, anyhow};
    use clipping_audio::AudioOut;
    use clipping_core::playback::{MIX_RATE, Mixer, frames_before, us_to_frame};
    use clipping_media::{AudioPick, Reader, Sample};

    use super::pick_shown;

    /// Larghezza massima dei frame: il player sta in una pagina dell'app, non
    /// a schermo intero (RAM: 5,8 MB a frame invece di 8,3 a 1080p).
    const PLAYER_W: u32 = 1600;
    /// Frame decodificati in anticipo.
    const MAX_FRAMES: usize = 3;
    /// Tetto fisso: oltre, si aspetta anche se l'audio è indietro.
    const HARD_FRAMES: usize = 6;
    /// Audio in coda verso il dispositivo prima di fermarsi ad aspettare
    /// (il buffer WASAPI aggiunge altri 60 ms).
    const AUDIO_AHEAD_US: i64 = 100_000;

    enum Cmd {
        Seek(i64, u64),
    }

    #[derive(Default)]
    struct Shared {
        /// (generazione, pts, BGRA)
        frames: VecDeque<(u64, i64, Vec<u8>)>,
        /// Generazione già applicata dal thread (audio svuotato).
        ack: u64,
        /// Il thread ha letto tutto il file per la generazione `ack`.
        ended: bool,
        error: Option<String>,
    }

    pub struct Playback {
        shared: Arc<Mutex<Shared>>,
        cmd: Option<Sender<Cmd>>,
        thread: Option<std::thread::JoinHandle<()>>,
        audio: Option<Arc<AudioOut>>,
        generation: u64,
        playing: bool,
        /// Posizione all'ultimo play, pausa o seek.
        base_us: i64,
        /// Audio suonato al momento del play (per l'orologio audio).
        played0: i64,
        started: Instant,
        duration_us: i64,
        frame_us: i64,
        size: (u32, u32),
        last_pts: i64,
        /// Da fermi, dopo apertura o seek, si mostra un solo frame (il primo).
        show_first: bool,
    }

    impl Playback {
        pub fn open(path: &Path) -> Result<Playback> {
            let (ready_tx, ready_rx) = mpsc::channel();
            let (cmd_tx, cmd_rx) = mpsc::channel();
            let shared = Arc::new(Mutex::new(Shared::default()));
            let audio = AudioOut::start().ok().map(Arc::new);
            let (sh, au, p) = (shared.clone(), audio.clone(), path.to_path_buf());
            let thread = std::thread::Builder::new()
                .name("clipping-player".into())
                .spawn(move || decode_thread(p, sh, au, cmd_rx, ready_tx))?;
            let (w, h, fps, dur, has_audio) = ready_rx
                .recv()
                .map_err(|_| anyhow!("lettore terminato"))??;
            if let Some(a) = &audio {
                a.pause();
            }
            Ok(Playback {
                shared,
                cmd: Some(cmd_tx),
                thread: Some(thread),
                audio: if has_audio { audio } else { None },
                generation: 0,
                playing: false,
                base_us: 0,
                played0: 0,
                started: Instant::now(),
                duration_us: dur,
                frame_us: 1_000_000 / fps.max(1) as i64,
                size: (w, h),
                last_pts: 0,
                show_first: true,
            })
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
            self.shared.lock().unwrap_or_else(|e| e.into_inner())
        }

        pub fn duration_us(&self) -> i64 {
            self.duration_us
        }

        pub fn size(&self) -> (u32, u32) {
            self.size
        }

        pub fn is_playing(&self) -> bool {
            self.playing
        }

        pub fn error(&self) -> Option<String> {
            self.lock().error.clone()
        }

        /// Posizione attuale in µs.
        pub fn position_us(&self) -> i64 {
            if !self.playing {
                return self.base_us;
            }
            let acked = self.lock().ack == self.generation;
            let pos = match &self.audio {
                // Dopo un seek, finché il thread non ha svuotato l'audio, si sta fermi.
                Some(_) if !acked => self.base_us,
                Some(a) => self.base_us + (a.played_us() - self.played0).max(0),
                None => self.base_us + self.started.elapsed().as_micros() as i64,
            };
            pos.min(self.duration_us)
        }

        pub fn play(&mut self) {
            if self.playing {
                return;
            }
            // In fondo: si riparte dall'inizio.
            if self.base_us >= self.duration_us - self.frame_us || self.at_end() {
                self.seek(0);
            }
            self.playing = true;
            self.started = Instant::now();
            if let Some(a) = &self.audio {
                self.played0 = if self.lock().ack == self.generation {
                    a.played_us()
                } else {
                    0
                };
                a.resume();
            }
        }

        pub fn pause(&mut self) {
            if !self.playing {
                return;
            }
            self.base_us = self.position_us();
            self.playing = false;
            if let Some(a) = &self.audio {
                a.pause();
            }
        }

        pub fn toggle(&mut self) {
            if self.playing {
                self.pause()
            } else {
                self.play()
            }
        }

        pub fn seek(&mut self, us: i64) {
            let us = us.clamp(0, self.duration_us);
            self.generation += 1;
            self.base_us = us;
            self.played0 = 0;
            self.started = Instant::now();
            self.show_first = true;
            self.lock().frames.clear();
            if let Some(c) = &self.cmd {
                let _ = c.send(Cmd::Seek(us, self.generation));
            }
        }

        pub fn set_volume(&self, v: f32) {
            if let Some(a) = &self.audio {
                a.set_volume(v);
            }
        }

        fn at_end(&self) -> bool {
            let s = self.lock();
            s.ack == self.generation && s.ended && s.frames.is_empty()
        }

        /// Frame da mostrare adesso, se è cambiato. Ferma la riproduzione a
        /// fine clip.
        pub fn poll(&mut self) -> Option<(i64, Vec<u8>)> {
            let clock = self.position_us();
            let tol = self.frame_us / 2;
            let out = {
                let mut s = self.lock();
                let generation = self.generation;
                s.frames.retain(|f| f.0 == generation);
                let pts: Vec<i64> = s.frames.iter().map(|f| f.1).collect();
                // Da fermi (dopo un seek) si mostra il primo frame arrivato, una
                // volta sola: altrimenti il video scorrerebbe con l'orologio fermo.
                let pick = pick_shown(&pts, clock, tol, !self.playing && self.show_first);
                pick.and_then(|i| s.frames.drain(..=i).next_back())
            };
            if let Some((_, pts, _)) = &out {
                self.last_pts = *pts;
                self.show_first = false;
            }
            if self.playing && self.at_end() && clock >= self.last_pts {
                self.pause();
                self.base_us = self.duration_us;
            }
            out.map(|(_, p, b)| (p, b))
        }
    }

    impl Drop for Playback {
        fn drop(&mut self) {
            self.cmd = None;
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    type Ready = Result<(u32, u32, u32, i64, bool)>;

    fn decode_thread(
        path: PathBuf,
        shared: Arc<Mutex<Shared>>,
        audio: Option<Arc<AudioOut>>,
        rx: Receiver<Cmd>,
        ready: Sender<Ready>,
    ) {
        // Il player suona solo la prima traccia: per Clipping è il mix
        // (le tracce separate [mix, sistema, mic] si sentirebbero doppie).
        let mut reader = match Reader::open_with(&path, Some(PLAYER_W), true, AudioPick::Only(0)) {
            Ok(r) => r,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        let streams = reader.audio_streams.min(1);
        let audio = audio.filter(|_| streams > 0);
        if audio.is_none() {
            reader.set_audio(false);
        }
        let _ = ready.send(Ok((
            reader.width,
            reader.height,
            reader.fps,
            reader.duration_us,
            audio.is_some(),
        )));
        let lock = || shared.lock().unwrap_or_else(|e| e.into_inner());
        let mut generation = 0u64;
        let mut origin = 0i64;
        let mut mixer = Mixer::new(streams);
        let mut end_video = 0i64;
        let mut ended = false;
        // Frame audio passati all'uscita dall'ultimo seek.
        let mut pushed = 0usize;
        loop {
            // Comandi: si aspetta solo se c'è abbastanza materiale pronto.
            let full = {
                let n = lock().frames.len();
                n >= HARD_FRAMES
                    || (n >= MAX_FRAMES
                        && audio
                            .as_ref()
                            .is_none_or(|a| a.queued_us() >= AUDIO_AHEAD_US))
            };
            let cmd = if ended || full {
                match rx.recv_timeout(Duration::from_millis(5)) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            } else {
                match rx.try_recv() {
                    Ok(c) => Some(c),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => return,
                }
            };
            if let Some(Cmd::Seek(us, g)) = cmd {
                // Più seek in fila: vale l'ultimo.
                let (mut us, mut g) = (us, g);
                while let Ok(Cmd::Seek(u2, g2)) = rx.try_recv() {
                    (us, g) = (u2, g2);
                }
                if let Err(e) = reader.seek(us) {
                    lock().error = Some(e.to_string());
                }
                if let Some(a) = &audio {
                    a.clear();
                }
                generation = g;
                origin = us;
                mixer = Mixer::new(streams);
                end_video = us;
                pushed = 0;
                ended = false;
                let mut s = lock();
                s.frames.clear();
                s.ack = g;
                s.ended = false;
                continue;
            }
            if ended {
                continue;
            }
            match reader.read() {
                Ok(Some(Sample::Video { pts_us, bgra })) => {
                    end_video = end_video.max(pts_us);
                    lock().frames.push_back((generation, pts_us, bgra));
                }
                Ok(Some(Sample::Audio {
                    stream,
                    pts_us,
                    pcm,
                })) => {
                    if let Some(a) = &audio {
                        let skip = frames_before(pts_us, origin) * 2;
                        if skip >= pcm.len() {
                            continue;
                        }
                        let at = us_to_frame(pts_us - origin);
                        mixer.add(stream, at, &pcm[skip..], 1.0);
                        let out = mixer.take_ready();
                        if !out.is_empty() {
                            pushed += out.len() / 2;
                            a.push(&out);
                        }
                    }
                }
                Ok(None) | Err(_) => {
                    if let Some(a) = &audio {
                        let mut out = mixer.finish();
                        // Audio più corto del video: silenzio fino all'ultimo
                        // frame, così l'orologio arriva in fondo.
                        let want =
                            ((end_video - origin).max(0) as u64 * MIX_RATE / 1_000_000) as usize;
                        if want > pushed + out.len() / 2 {
                            out.resize((want - pushed) * 2, 0.0);
                        }
                        a.push(&out);
                    }
                    ended = true;
                    lock().ended = true;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{pick_frame, pick_shown};

    #[test]
    fn picks_last_frame_not_in_future() {
        let pts = [0, 16_666, 33_333, 50_000];
        assert_eq!(pick_frame(&pts, 0, 8_000), Some(0));
        assert_eq!(pick_frame(&pts, 30_000, 8_000), Some(2));
        assert_eq!(pick_frame(&pts, 20_000, 0), Some(1));
        assert_eq!(pick_frame(&pts, 99_000, 8_000), Some(3));
        assert_eq!(pick_frame(&[100_000], 0, 8_000), None);
        assert_eq!(pick_frame(&[], 0, 8_000), None);
    }

    #[test]
    fn paused_shows_first_frame_only_once() {
        // Appena aperto: orologio a 0, primo frame a 33 ms → si mostra.
        assert_eq!(pick_shown(&[33_333, 50_000], 0, 8_000, true), Some(0));
        // Già mostrato e in pausa: i frame dopo l'orologio restano in coda.
        assert_eq!(pick_shown(&[50_000, 66_666], 0, 8_000, false), None);
        assert_eq!(pick_shown(&[], 0, 8_000, true), None);
    }
}
