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
}
