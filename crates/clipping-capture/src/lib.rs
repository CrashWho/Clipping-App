//! Cattura video di sistema: Windows.Graphics.Capture (WGC) con fallback su
//! DXGI Desktop Duplication. Solo API di sistema, nessuna injection o hook nei
//! processi di gioco (compatibile con anti-cheat come BattlEye).
//!
//! Il watchdog e il limitatore di fps sono puri e compilano ovunque; la cattura
//! vera e propria è solo Windows.

pub mod watchdog;

pub use watchdog::{ReturnGuard, StallGuard, Watchdog};

#[cfg(windows)]
mod amd;
#[cfg(windows)]
mod dxgi;
#[cfg(windows)]
mod wgc;
#[cfg(windows)]
mod win;

#[cfg(windows)]
pub use win::{Capture, Frame, list_monitors, now_us};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{
    CaptureOptions, DmaPlane, OnFrame, OnOpen, PickCancelled, PortalCapture, RawFrame, Source,
    forget_source, list_monitors, now_us,
};

/// Timeout del watchdog su WGC: se dall'avvio (o da una ricreazione del frame pool)
/// non arriva nessun frame entro questo intervallo, si passa a DXGI.
pub const WATCHDOG_TIMEOUT_US: i64 = 2_000_000;

/// Numero di texture del pool interno in cui vengono copiati i frame (round-robin).
pub const POOL_SIZE: usize = 4;

/// Backend di cattura attivo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    Wgc,
    Dxgi,
    /// WGC su una finestra (il gioco), non sul monitor.
    WgcWindow,
    /// Lo schermo dal driver AMD (AMD Direct Capture).
    Amd,
}

/// Cosa catturare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// Il monitor intero.
    Monitor,
    /// Una sola finestra (HWND come intero), es. il gioco.
    Window(isize),
    /// Niente: nessun frame finché non si sceglie un altro bersaglio.
    Idle,
}

/// Stato di salute della cattura (vedi `Capture::health`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureHealth {
    pub backend: Backend,
    /// Frame arrivati dal backend (prima del limite di fps).
    pub frames_arrived: u64,
    /// Tempi del callback WGC, in una riga per il log.
    pub timing: String,
    /// Frame consegnati alla callback.
    pub frames_delivered: u64,
    /// Errori dei backend (copia, acquisizione, ricreazione) dall'avvio.
    pub errors: u64,
    pub last_error: Option<String>,
    /// Riaperture della sessione perché il gioco non mandava più frame.
    pub reopened: u64,
    /// Frame dello schermo scartati perché il gioco non era davvero a schermo.
    pub hidden: u64,
    /// Il gioco in primo piano non manda frame nemmeno riaprendo.
    pub stalled: bool,
}

/// Un monitor collegato. `id` è il nome device GDI (es. `\\.\DISPLAY1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    pub id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// Limita i frame a `fps` su una griglia fissa di scadenze (`1/fps`), così una
/// sorgente a frequenza non multipla (es. 144 o 165 Hz → 60 fps) produce
/// comunque ~`fps` frame al secondo. Un frame è accettato fino a mezzo intervallo
/// prima della scadenza: con una sorgente irregolare (gioco a ~50 fps su
/// monitor a 144 Hz) si scartano solo i doppioni veri, non frame utili.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
#[derive(Debug, Clone)]
struct FpsLimiter {
    interval_us: i64,
    next_deadline_us: Option<i64>,
}

#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
impl FpsLimiter {
    fn new(fps: u32) -> Self {
        Self {
            interval_us: 1_000_000 / i64::from(fps.max(1)),
            next_deadline_us: None,
        }
    }

    /// `true` se il frame va emesso (ha raggiunto la prossima scadenza).
    fn accept(&mut self, time_us: i64) -> bool {
        let next = match self.next_deadline_us {
            None => time_us + self.interval_us,
            Some(deadline) if time_us < deadline - self.interval_us / 2 => return false,
            Some(deadline) => {
                let next = deadline + self.interval_us;
                // Rimasti indietro (pausa della sorgente): si riancora, niente raffiche.
                if next <= time_us {
                    time_us + self.interval_us
                } else {
                    next
                }
            }
        };
        self.next_deadline_us = Some(next);
        true
    }

    /// Come [`accept`](Self::accept), ma restituisce l'istante della griglia
    /// a `fps` costanti a cui il frame va messo: con una sorgente agganciata
    /// a un monitor a 144 Hz i frame arrivano a 13,9/20,8 ms alterni, e
    /// tenerne i tempi veri fa scattare la clip in riproduzione.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn accept_on_grid(&mut self, time_us: i64) -> Option<i64> {
        let slot = match self.next_deadline_us {
            // Primo frame o ripartenza dopo una pausa: la griglia parte da qui.
            None => time_us,
            Some(deadline) if deadline + self.interval_us <= time_us => time_us,
            Some(deadline) => deadline,
        };
        self.accept(time_us).then_some(slot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_times_are_regular_from_144hz() {
        let mut l = FpsLimiter::new(60);
        let slots: Vec<i64> = (0..144)
            .filter_map(|k| l.accept_on_grid(k * 1_000_000 / 144))
            .collect();
        assert!((59..=61).contains(&slots.len()));
        // Tutti a 1/60 s esatti, non a 13,9/20,8 ms alterni.
        assert!(slots.windows(2).all(|w| w[1] - w[0] == 16_666));
        // Mai più di mezzo intervallo dal tempo vero.
        let mut l = FpsLimiter::new(60);
        for k in 0..144 {
            let t = k * 1_000_000 / 144;
            if let Some(s) = l.accept_on_grid(t) {
                assert!((s - t).abs() <= 8_333, "{s} {t}");
            }
        }
    }

    #[test]
    fn grid_restarts_after_pause() {
        let mut l = FpsLimiter::new(60);
        assert_eq!(l.accept_on_grid(0), Some(0));
        assert_eq!(l.accept_on_grid(5_000_000), Some(5_000_000));
    }

    #[test]
    fn fps_limiter_drops_frames_closer_than_interval() {
        let mut l = FpsLimiter::new(60); // 16_666 µs
        assert!(l.accept(0));
        assert!(!l.accept(8_000)); // più vicino di mezzo intervallo
        assert!(l.accept(13_900)); // 2 refresh a 144 Hz: va tenuto
        assert!(!l.accept(20_000)); // prossima scadenza 33_332
        assert!(l.accept(27_800));
        assert!(l.accept(60_000));
    }

    /// Timestamp di una sorgente a `hz` per 1 s; conta quelli accettati a `fps`.
    fn accepted(hz: i64, fps: u32) -> usize {
        let mut l = FpsLimiter::new(fps);
        (0..hz).filter(|k| l.accept(k * 1_000_000 / hz)).count()
    }

    #[test]
    fn grid_144hz_to_60fps() {
        let n = accepted(144, 60);
        assert!((59..=61).contains(&n), "{n}");
    }

    #[test]
    fn grid_165hz_to_60fps() {
        let n = accepted(165, 60);
        assert!((59..=61).contains(&n), "{n}");
    }

    #[test]
    fn grid_144hz_to_120fps() {
        let n = accepted(144, 120);
        assert!((119..=121).contains(&n), "{n}");
    }

    #[test]
    fn grid_60hz_to_60fps_accepts_all() {
        assert_eq!(accepted(60, 60), 60);
    }

    #[test]
    fn grid_reanchors_after_gap() {
        let mut l = FpsLimiter::new(60);
        assert!(l.accept(0));
        assert!(l.accept(5_000_000)); // schermo fermo 5 s
        assert!(!l.accept(5_008_000)); // niente raffica per recuperare
        assert!(l.accept(5_016_666));
    }

    #[test]
    fn fps_limiter_drops_time_going_backwards() {
        let mut l = FpsLimiter::new(30);
        assert!(l.accept(100_000));
        assert!(!l.accept(50_000));
    }
}
