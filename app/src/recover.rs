//! Quando riavviare da soli il buffer dopo un errore (scheda video persa,
//! avvio fallito), senza provarci a raffica.

use std::time::{Duration, Instant};

/// Attesa prima di ogni tentativo; dopo l'ultimo si resta su quello.
const WAITS: [Duration; 4] = [
    Duration::from_secs(3),
    Duration::from_secs(10),
    Duration::from_secs(30),
    Duration::from_secs(60),
];
/// Dopo tanto tempo senza errori si riparte dall'attesa più corta.
const STABLE: Duration = Duration::from_secs(120);

#[derive(Default)]
pub struct Recovery {
    /// Errori di fila.
    failures: usize,
    retry_at: Option<Instant>,
    running_since: Option<Instant>,
}

impl Recovery {
    /// Buffer partito.
    pub fn started(&mut self, now: Instant) {
        self.retry_at = None;
        self.running_since = Some(now);
    }

    /// Buffer non partito o caduto: prenota il prossimo tentativo. `true` se
    /// è il primo errore della serie (l'unico da notificare).
    pub fn failed(&mut self, now: Instant) -> bool {
        let ran = self.running_since.take();
        if ran.is_some_and(|t| now.saturating_duration_since(t) >= STABLE) {
            self.failures = 0;
        }
        self.retry_at = Some(now + WAITS[self.failures.min(WAITS.len() - 1)]);
        self.failures += 1;
        self.failures == 1
    }

    /// Pausa, ripresa o scelta dell'utente: si ricomincia da capo.
    pub fn reset(&mut self) {
        *self = Recovery::default();
    }

    /// È ora di riprovare (il tentativo si consuma).
    pub fn due(&mut self, now: Instant) -> bool {
        let due = self.retry_at.is_some_and(|t| now >= t);
        if due {
            self.retry_at = None;
        }
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn waits_grow_and_only_first_failure_notifies() {
        let t = Instant::now();
        let mut r = Recovery::default();
        assert!(!r.due(t));
        assert!(r.failed(t));
        assert!(!r.due(t + 2 * S));
        assert!(r.due(t + 3 * S));
        assert!(!r.due(t + 99 * S), "un tentativo solo");
        assert!(!r.failed(t + 3 * S));
        assert!(!r.due(t + 12 * S));
        assert!(r.due(t + 13 * S));
        for _ in 0..5 {
            assert!(!r.failed(t));
        }
        assert!(!r.due(t + 59 * S) && r.due(t + 60 * S));
    }

    #[test]
    fn short_runs_keep_the_series_long_runs_restart_it() {
        let t = Instant::now();
        let mut r = Recovery::default();
        r.failed(t);
        r.started(t);
        assert!(!r.failed(t + 10 * S), "caduto subito: stessa serie");
        r.started(t);
        assert!(r.failed(t + 121 * S), "ha retto: serie nuova");
    }

    #[test]
    fn reset_cancels_the_retry() {
        let t = Instant::now();
        let mut r = Recovery::default();
        r.failed(t);
        r.reset();
        assert!(!r.due(t + 100 * S));
        assert!(r.failed(t));
    }
}
