//! Watchdog puro: rileva una sorgente che non consegna nemmeno un frame dopo
//! l'avvio (o dopo una ricreazione del frame pool).

/// Scade solo se, dopo l'ultimo [`arm`](Self::arm), non è arrivato alcun frame
/// entro `timeout_us`. Una volta ricevuto un frame, le pause (schermo fermo)
/// non lo fanno mai scadere. Il tempo è passato dall'esterno (µs).
#[derive(Debug, Clone)]
pub struct Watchdog {
    timeout_us: i64,
    armed_at_us: Option<i64>,
    got_frame: bool,
}

impl Watchdog {
    pub fn new(timeout_us: i64) -> Self {
        Self {
            timeout_us,
            armed_at_us: None,
            got_frame: false,
        }
    }

    /// Arma (o riarma) il watchdog: avvio della sorgente o ricreazione del frame pool.
    pub fn arm(&mut self, now_us: i64) {
        self.armed_at_us = Some(now_us);
        self.got_frame = false;
    }

    /// Registra l'arrivo di un frame.
    /// `now_us` non serve alla decisione: conta solo che un frame sia arrivato.
    pub fn on_frame(&mut self, _now_us: i64) {
        self.got_frame = true;
    }

    /// `true` se armato e nessun frame è arrivato entro `timeout_us` dall'armo.
    pub fn expired(&self, now_us: i64) -> bool {
        !self.got_frame
            && self
                .armed_at_us
                .is_some_and(|armed| now_us.saturating_sub(armed) > self.timeout_us)
    }
}

/// Finestra di controllo di [`StallGuard`]; raddoppia a ogni riapertura inutile.
const STALL_WINDOW_US: i64 = 2_000_000;
/// Meno frame di così in una finestra = video fermo. Più di uno, perché una
/// sessione WGC appena aperta consegna subito un frame anche se poi tace.
const STALL_MIN_FRAMES: u64 = 10;
/// Riaperture inutili di fila (circa 30 s) dopo cui il gioco è dato per non
/// catturabile.
const STALL_GIVE_UP: u32 = 4;

/// Si accorge che un gioco in primo piano ha smesso di mandare frame (un gioco
/// ne presenta sempre, anche a immagine ferma) e dice quando riaprire la
/// sessione di cattura. Puro: tempo e contatore arrivano dall'esterno.
#[derive(Debug, Clone, Default)]
pub struct StallGuard {
    /// Inizio della finestra di controllo e frame arrivati fino ad allora.
    window: Option<(i64, u64)>,
    reopened: u32,
}

impl StallGuard {
    /// Da chiamare di continuo con il totale dei frame arrivati. `true` = la
    /// sessione va riaperta ora.
    pub fn check(&mut self, now_us: i64, frames: u64, foreground: bool) -> bool {
        if !foreground {
            // Ridotto a icona o coperto: è normale che non arrivi niente.
            self.window = None;
            return false;
        }
        let Some((start, seen)) = self.window else {
            self.window = Some((now_us, frames));
            return false;
        };
        if frames.saturating_sub(seen) >= STALL_MIN_FRAMES {
            self.window = Some((now_us, frames));
            self.reopened = 0;
            return false;
        }
        if now_us.saturating_sub(start) < STALL_WINDOW_US << self.reopened.min(STALL_GIVE_UP) {
            return false;
        }
        self.window = Some((now_us, frames));
        self.reopened = self.reopened.saturating_add(1);
        true
    }

    /// Riaperture inutili di fila.
    pub fn reopened(&self) -> u32 {
        self.reopened
    }

    /// Riaprire non basta: il gioco non si lascia catturare.
    pub fn stalled(&self) -> bool {
        self.reopened >= STALL_GIVE_UP
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: i64 = 2_000_000;

    #[test]
    fn not_armed_never_expires() {
        let w = Watchdog::new(T);
        assert!(!w.expired(i64::MAX));
    }

    #[test]
    fn not_expired_before_timeout() {
        let mut w = Watchdog::new(T);
        w.arm(1_000_000);
        assert!(!w.expired(1_000_000));
        assert!(!w.expired(3_000_000));
    }

    #[test]
    fn expired_after_timeout() {
        let mut w = Watchdog::new(T);
        w.arm(1_000_000);
        assert!(w.expired(3_000_001));
    }

    #[test]
    fn switch_if_no_frame_since_start() {
        let mut w = Watchdog::new(T);
        w.arm(0);
        assert!(!w.expired(1_999_999));
        assert!(w.expired(2_000_001));
        assert!(w.expired(60_000_000));
    }

    #[test]
    fn reset_on_frame() {
        let mut w = Watchdog::new(T);
        w.arm(0);
        w.on_frame(1_500_000);
        assert!(!w.expired(2_000_001));
    }

    #[test]
    fn no_switch_after_first_frame_even_if_idle() {
        let mut w = Watchdog::new(T);
        w.arm(0);
        w.on_frame(100_000);
        assert!(!w.expired(10_000_000));
        assert!(!w.expired(i64::MAX));
    }

    #[test]
    fn rearm_on_recreate() {
        let mut w = Watchdog::new(T);
        w.arm(0);
        w.on_frame(100_000);
        w.arm(5_000_000); // ricreazione del frame pool
        assert!(!w.expired(7_000_000));
        assert!(w.expired(7_000_001));
        w.on_frame(7_500_000);
        assert!(!w.expired(60_000_000));
    }

    /// Simula `secs` secondi a passi di 250 ms; `frames(s)` = totale arrivato.
    fn run(g: &mut StallGuard, from: i64, secs: i64, frames: impl Fn(i64) -> u64) -> Vec<i64> {
        (from * 4..(from + secs) * 4)
            .filter(|k| g.check(k * 250_000, frames(k / 4), true))
            .map(|k| k / 4)
            .collect()
    }

    #[test]
    fn stall_reopens_when_game_stops_sending() {
        let mut g = StallGuard::default();
        assert!(run(&mut g, 0, 10, |s| s as u64 * 60).is_empty());
        // Fermo dal secondo 10: riaperture a distanza crescente.
        let at = run(&mut g, 10, 40, |_| 540);
        assert_eq!(at.len(), 4, "{at:?}");
        assert!(at[0] <= 12, "{at:?}");
        assert!(at.windows(3).all(|w| w[2] - w[1] > w[1] - w[0]), "{at:?}");
        assert!(g.stalled());
    }

    #[test]
    fn single_frame_after_reopen_is_not_recovery() {
        let mut g = StallGuard::default();
        // Un frame al secondo: è quello che dà ogni sessione nuova.
        assert!(!run(&mut g, 0, 8, |s| s as u64).is_empty());
        assert!(g.reopened > 0);
    }

    #[test]
    fn stall_clears_when_frames_return() {
        let mut g = StallGuard::default();
        run(&mut g, 0, 40, |_| 1);
        assert!(g.stalled());
        assert!(run(&mut g, 40, 5, |s| (s as u64 - 39) * 60).is_empty());
        assert!(!g.stalled());
    }

    #[test]
    fn no_stall_when_not_in_foreground() {
        let mut g = StallGuard::default();
        assert!((0..400).all(|k| !g.check(k * 250_000, 0, false)));
        assert!(!g.stalled());
    }
}
