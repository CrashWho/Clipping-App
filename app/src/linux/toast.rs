//! Avviso dopo F8 su Linux: notifica del desktop (org.freedesktop.Notifications).
//! Ogni avviso sostituisce il precedente, così non si accumulano.

use anyhow::{Context, Result};
use std::collections::HashMap;
use zbus::zvariant::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Saved,
    Error,
    /// Notizia (clip in scadenza).
    Info,
    /// Avviso da leggere (disco quasi pieno).
    Warning,
}

pub struct Toast {
    conn: zbus::blocking::Connection,
    last: u32,
}

impl Toast {
    pub fn new() -> Result<Toast> {
        let conn = zbus::blocking::Connection::session().context("bus di sessione")?;
        Ok(Toast { conn, last: 0 })
    }

    pub fn show(&mut self, kind: Kind, title: &str, subtitle: &str) -> Result<()> {
        let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
        hints.insert(
            "urgency",
            Value::U8(if matches!(kind, Kind::Error | Kind::Warning) {
                1
            } else {
                0
            }),
        );
        // Niente suono del desktop: c'è già il nostro.
        hints.insert("suppress-sound", Value::Bool(true));
        // Non "transient": alcuni desktop (DMS) scartano le notifiche
        // transitorie quando non possono mostrarle subito.
        hints.insert("desktop-entry", Value::from("clipping"));
        let icon = match kind {
            Kind::Saved | Kind::Info => "clipping",
            Kind::Error | Kind::Warning => "dialog-warning",
        };
        let reply = self
            .conn
            .call_method(
                Some("org.freedesktop.Notifications"),
                "/org/freedesktop/Notifications",
                Some("org.freedesktop.Notifications"),
                "Notify",
                &(
                    "Clipping",
                    self.last,
                    icon,
                    title,
                    subtitle,
                    Vec::<&str>::new(),
                    hints,
                    match kind {
                        Kind::Saved | Kind::Error => 3_000i32,
                        Kind::Info | Kind::Warning => 6_000,
                    },
                ),
            )
            .context("Notify")?;
        self.last = reply.body().deserialize::<u32>().unwrap_or(0);
        Ok(())
    }
}
