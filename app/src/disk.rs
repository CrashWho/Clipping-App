//! Disco quasi pieno: misura lo spazio libero dove finiscono le clip (e il
//! buffer, se sta su disco) e decide quando avvisare.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use clipping_core::cleanup::GB;
use clipping_core::config::{AudioMode, Config};
use clipping_core::library::fmt_size;
use clipping_core::media_math::ram_estimate_bytes;

/// Sotto si avvisa.
const LOW: u64 = 10 * GB;
/// Dopo un avviso si riavvisa solo se si era risaliti qui sopra.
const REARM: u64 = 12 * GB;
/// Sotto si avvisa a ogni salvataggio.
const CRITICAL: u64 = 2 * GB;
/// Ogni quanto si misura durante la registrazione.
const EVERY: Duration = Duration::from_secs(60);

/// Spazio libero sul disco di `path` (anche se la cartella non c'è ancora).
pub fn free_bytes(path: &Path) -> Option<u64> {
    let dir = path.ancestors().find(|p| p.is_dir())?;
    #[cfg(windows)]
    {
        use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        use windows::core::HSTRING;
        let mut free = 0u64;
        // SAFETY: stringa e puntatore validi per la chiamata.
        unsafe { GetDiskFreeSpaceExW(&HSTRING::from(dir), Some(&mut free), None, None) }.ok()?;
        Some(free)
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
        let mut st = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: percorso terminato da NUL e buffer della misura giusta.
        if unsafe { libc::statvfs(c.as_ptr(), st.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: riempito dalla chiamata riuscita.
        let st = unsafe { st.assume_init() };
        Some(st.f_bavail * st.f_frsize)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = dir;
        None
    }
}

/// Spazio libero nel disco messo peggio fra clip e buffer su disco.
pub fn measure(clips: &Path, spool: Option<&Path>) -> Option<u64> {
    let a = free_bytes(clips);
    let b = spool.and_then(free_bytes);
    a.into_iter().chain(b).min()
}

/// Titolo e testo dell'avviso; `clip` = peso stimato di una clip.
pub fn alert_text(free: u64, clip: u64) -> (String, String) {
    let body = match free / clip.max(1) {
        0 => "Non basta per un'altra clip.".to_string(),
        1 => "Basta per circa 1 clip.".to_string(),
        n => format!("Bastano per circa {n} clip."),
    };
    (
        format!("Disco quasi pieno: {} liberi", fmt_size(free)),
        body,
    )
}

/// Peso di una clip lunga quanto il buffer, con le impostazioni attuali.
pub fn clip_bytes(cfg: &Config) -> u64 {
    let tracks = match cfg.audio_mode {
        AudioMode::Single => 1,
        AudioMode::Separate => 3,
    };
    ram_estimate_bytes(cfg, tracks)
}

/// Quando avvisare, senza ripetersi.
#[derive(Default)]
pub struct DiskGuard {
    /// Avviso in corso: titolo e testo.
    alert: Option<(String, String)>,
    last: Option<Instant>,
    /// Misura in corso (un disco di rete può metterci molto).
    pending: Option<Receiver<Option<u64>>>,
}

impl DiskGuard {
    /// Avviso ancora valido, per la finestra.
    pub fn current(&self) -> Option<(String, String)> {
        self.alert.clone()
    }

    /// Nuova misura; `saving`: dopo un salvataggio. Vero = avvisa ora.
    fn check(&mut self, free: u64, clip: u64, saving: bool) -> bool {
        if free >= REARM {
            self.alert = None;
            return false;
        }
        if let Some(a) = &mut self.alert {
            *a = alert_text(free, clip);
        }
        let show = (free < LOW && self.alert.is_none()) || (free < CRITICAL && saving);
        if show {
            self.alert = Some(alert_text(free, clip));
        }
        show
    }

    /// Dopo un salvataggio, con lo spazio misurato dal thread che ha salvato.
    /// Se la clip non è uscita (`ok` falso) conta solo un disco proprio pieno:
    /// negli altri casi il motivo è un altro, e avvisa `tick`.
    pub fn saved(&mut self, free: Option<u64>, ok: bool, cfg: &Config) -> Option<(String, String)> {
        let free = free.filter(|f| ok || *f < CRITICAL)?;
        self.check(free, clip_bytes(cfg), true)
            .then(|| self.alert.clone())?
    }

    /// Da chiamare ogni pochi secondi. Misura una volta al minuto, in un
    /// altro thread, mentre si registra (o finché c'è un avviso, per toglierlo).
    pub fn tick(
        &mut self,
        recording: bool,
        cfg: &Config,
        clips: PathBuf,
        spool: Option<PathBuf>,
    ) -> Option<(String, String)> {
        if let Some(rx) = &self.pending {
            let free = match rx.try_recv() {
                Ok(f) => f,
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => None,
            };
            self.pending = None;
            let show = self.check(free?, clip_bytes(cfg), false);
            return show.then(|| self.alert.clone())?;
        }
        let due = self.last.is_none_or(|t| t.elapsed() >= EVERY);
        if due && (recording || self.alert.is_some()) {
            self.last = Some(Instant::now());
            let (tx, rx) = channel();
            let spawned = std::thread::Builder::new()
                .name("clipping-disk".into())
                .spawn(move || {
                    let _ = tx.send(measure(&clips, spool.as_deref()));
                });
            self.pending = spawned.is_ok().then_some(rx);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIP: u64 = 150 * 1024 * 1024;

    #[test]
    fn warns_once_until_space_comes_back() {
        let mut g = DiskGuard::default();
        assert!(!g.check(11 * GB, CLIP, false), "sotto 12 ma sopra 10");
        assert!(g.check(9 * GB, CLIP, false));
        assert!(!g.check(8 * GB, CLIP, false));
        assert!(!g.check(8 * GB, CLIP, true));
        assert!(!g.check(11 * GB, CLIP, false));
        assert!(!g.check(9 * GB, CLIP, false), "mai risaliti sopra 12");
        assert!(g.current().is_some());
        assert!(!g.check(13 * GB, CLIP, false));
        assert!(g.current().is_none());
        assert!(g.check(9 * GB, CLIP, false));
    }

    #[test]
    fn critical_warns_at_every_save() {
        let mut g = DiskGuard::default();
        assert!(g.check(GB, CLIP, false));
        assert!(!g.check(GB, CLIP, false));
        assert!(g.check(GB, CLIP, true));
        assert!(g.check(GB / 2, CLIP, true));
        assert!(g.current().unwrap().0.contains("512,0 MB"));
        assert_eq!(g.saved(None, true, &Config::default()), None);
        // Salvataggio fallito: con 9 GB liberi il motivo non è il disco.
        let cfg = Config::default();
        let mut g = DiskGuard::default();
        assert_eq!(g.saved(Some(9 * GB), false, &cfg), None);
        assert!(g.current().is_none(), "avviserà tick");
        assert!(g.saved(Some(GB), false, &cfg).is_some());
    }

    #[test]
    fn texts() {
        let (t, b) = alert_text(9 * GB, CLIP);
        assert_eq!(t, "Disco quasi pieno: 9,0 GB liberi");
        assert_eq!(b, "Bastano per circa 61 clip.");
        assert_eq!(alert_text(CLIP, CLIP).1, "Basta per circa 1 clip.");
        assert_eq!(alert_text(10, CLIP).1, "Non basta per un'altra clip.");
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn free_space_of_a_folder_not_made_yet() {
        let dir = std::env::temp_dir().join("clipping-non-esiste/R6");
        assert!(free_bytes(&dir).is_some_and(|b| b > 0));
    }
}
