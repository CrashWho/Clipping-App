//! Memoria restituita al sistema: finestra chiusa, gioco chiuso, buffer in pausa.

/// Memoria residente e privata (anonima) del processo, in MB.
pub fn usage_mb() -> (f64, f64) {
    let Ok(s) = std::fs::read_to_string("/proc/self/status") else {
        return (0.0, 0.0);
    };
    let kb = |key: &str| -> f64 {
        s.lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| l.split_whitespace().nth(1))
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    (kb("VmRSS:") / 1024.0, kb("RssAnon:") / 1024.0)
}

/// Restituisce al sistema la memoria libera dell'heap (`malloc_trim`).
pub fn trim() {
    trim_for("in tray");
}

/// Come [`trim`], con il motivo scritto nel log.
pub fn trim_for(why: &str) {
    let (rss, anon) = usage_mb();
    // SAFETY: nessuna precondizione.
    unsafe { libc::malloc_trim(0) };
    let (rss2, anon2) = usage_mb();
    crate::log_msg(&format!(
        "memoria restituita ({why}): residente {rss:.0} → {rss2:.0} MB, privata {anon:.0} → {anon2:.0} MB"
    ));
}
