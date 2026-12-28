//! Rete di Clipping: upload su Fireshare, aggiornamenti automatici, ricerca di
//! suoni e immagini liberi.

pub mod fireshare;
pub mod games;
pub mod openverse;
pub mod update;
pub mod zsync;

pub use fireshare::{Fireshare, ShareError, Tag, video_id};

/// Agent HTTP con il TLS del sistema su Windows (SChannel), timeout di
/// connessione 10 s. `read`/`write`: timeout di lettura e scrittura.
pub(crate) fn agent(read: std::time::Duration, write: Option<std::time::Duration>) -> ureq::Agent {
    let b = ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(10))
        .timeout_read(read)
        .user_agent("Clipping");
    let b = match write {
        Some(w) => b.timeout_write(w),
        None => b,
    };
    #[cfg(windows)]
    let b = match native_tls::TlsConnector::new() {
        Ok(c) => b.tls_connector(std::sync::Arc::new(c)),
        Err(_) => b,
    };
    b.build()
}
