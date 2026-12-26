//! Tasto per salvare su Linux. In ordine:
//! 1. protocollo Wayland `xx-hotkey-v1` (niri dopo la 26.04, vedi `hotkey_wl`);
//! 2. portale GlobalShortcuts (KDE, GNOME 48+, Hyprland);
//! 3. dove mancano (niri 26.04, Sway) si lega il tasto nel compositor al
//!    comando `clipping --save` (vedi `ipc`).

use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use futures::StreamExt;

use super::hotkey_wl::{self, End};
use crate::log_msg;

/// Id della scorciatoia nel portale.
const SAVE_ID: &str = "save-clip";

/// `"Ctrl+Shift+S"` → `"CTRL+SHIFT+s"`, `"F8"` → `"F8"` (formato del portale:
/// modificatori in maiuscolo, tasto come keysym di xkb).
pub fn portal_trigger(s: &str) -> Option<String> {
    crate::hotkey::parse(s)?;
    let mut out = Vec::new();
    for part in s.split('+') {
        let p = part.trim().to_ascii_uppercase();
        let t = match p.as_str() {
            "CTRL" | "CONTROL" => "CTRL".to_string(),
            "SHIFT" => "SHIFT".to_string(),
            "ALT" => "ALT".to_string(),
            "WIN" => "LOGO".to_string(),
            "SPACE" => "space".to_string(),
            "PAGEUP" => "Page_Up".to_string(),
            "PAGEDOWN" => "Page_Down".to_string(),
            "END" => "End".to_string(),
            "HOME" => "Home".to_string(),
            "INSERT" | "INS" => "Insert".to_string(),
            "DELETE" | "DEL" => "Delete".to_string(),
            "PRINTSCREEN" => "Print".to_string(),
            "PAUSE" => "Pause".to_string(),
            "SCROLLLOCK" => "Scroll_Lock".to_string(),
            k if k.starts_with("NUMPAD") => format!("KP_{}", &k[6..]),
            k if k.len() == 1 => k.to_ascii_lowercase(),
            k => k.to_string(), // F1..F24
        };
        out.push(t);
    }
    Some(out.join("+"))
}

/// Scorciatoia registrata nel compositor o nel portale. Cambiare tasto =
/// nuova `Hotkey`: la vecchia smette di rispondere.
pub struct Hotkey {
    generation: Arc<AtomicU64>,
    mine: u64,
    /// Chiuso con la `Hotkey`: sveglia e ferma il thread di `hotkey_wl`.
    _stop: Option<UnixStream>,
}

impl Drop for Hotkey {
    fn drop(&mut self) {
        let _ = self.generation.compare_exchange(
            self.mine,
            self.mine + 1,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

static GENERATION: std::sync::OnceLock<Arc<AtomicU64>> = std::sync::OnceLock::new();

impl Hotkey {
    /// Registra la scorciatoia. Nel portale `trigger` è solo una preferenza:
    /// l'utente può cambiarla nelle impostazioni del desktop. `on_refused`
    /// riceve `true` se il tasto è già legato nel config del compositor.
    /// Le due funzioni girano su un thread a parte.
    pub fn start(
        trigger: &str,
        on_press: impl Fn() + Send + 'static,
        on_refused: impl FnOnce(bool) + Send + 'static,
    ) -> Hotkey {
        let generation = GENERATION
            .get_or_init(|| Arc::new(AtomicU64::new(0)))
            .clone();
        let mine = generation.fetch_add(1, Ordering::AcqRel) + 1;
        let preferred = portal_trigger(trigger);
        let key = hotkey_wl::keysym(trigger);
        let (stop, stopped) = UnixStream::pair().ok().unzip();
        let name = trigger.to_string();
        let gen2 = generation.clone();
        let _ = thread::Builder::new()
            .name("clipping-hotkey".into())
            .spawn(move || {
                if let (Some((sym, mods)), Some(stopped)) = (key, stopped) {
                    let end = hotkey_wl::run(sym, mods, &stopped, |ev| match ev {
                        hotkey_wl::Event::Bound => {
                            log_msg(&format!("tasto (xx-hotkey-v1): {name}"));
                        }
                        hotkey_wl::Event::Pressed => on_press(),
                    });
                    match end {
                        // Compositor senza protocollo: si prova il portale.
                        End::Unsupported => {}
                        End::Stopped => return,
                        End::Lost(e) => {
                            log_msg(&format!("tasto (xx-hotkey-v1): {e}"));
                            return;
                        }
                        End::Revoked(why) => {
                            log_msg(&format!("tasto {name} tolto dal compositor: {why}"));
                            return;
                        }
                        End::Denied { already_bound, why } => {
                            log_msg(&format!("tasto {name} rifiutato dal compositor: {why}"));
                            on_refused(already_bound);
                            return;
                        }
                    }
                }
                let r = futures::executor::block_on(async {
                    let portal = GlobalShortcuts::new().await?;
                    let session = portal.create_session().await?;
                    let mut sc = NewShortcut::new(SAVE_ID, "Salva clip");
                    if let Some(p) = preferred.as_deref() {
                        sc = sc.preferred_trigger(p);
                    }
                    let bound = portal
                        .bind_shortcuts(&session, &[sc], None)
                        .await?
                        .response()?;
                    for s in bound.shortcuts() {
                        log_msg(&format!(
                            "tasto (portale): {} = {}",
                            s.id(),
                            s.trigger_description()
                        ));
                    }
                    // Solo la nostra sessione: una vecchia (tasto cambiato)
                    // non deve far salvare due volte.
                    let me = format!("{session:?}");
                    let mut act = portal.receive_activated().await?;
                    while let Some(a) = act.next().await {
                        if gen2.load(Ordering::Acquire) != mine {
                            break;
                        }
                        let ours = me.contains(&format!("\"{}\"", a.session_handle().as_str()));
                        if ours && a.shortcut_id() == SAVE_ID {
                            on_press();
                        }
                    }
                    let _ = session.close().await;
                    Ok::<(), ashpd::Error>(())
                });
                if let Err(e) = r {
                    log_msg(&format!(
                        "tasto: portale GlobalShortcuts non disponibile ({e}); \
                         lega il tasto a `clipping --save` nel desktop"
                    ));
                }
            });
        Hotkey {
            generation,
            mine,
            _stop: stop,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triggers() {
        assert_eq!(portal_trigger("F8").as_deref(), Some("F8"));
        assert_eq!(
            portal_trigger("Ctrl+Shift+S").as_deref(),
            Some("CTRL+SHIFT+s")
        );
        assert_eq!(
            portal_trigger("Win+PageUp").as_deref(),
            Some("LOGO+Page_Up")
        );
        assert_eq!(portal_trigger("Numpad3").as_deref(), Some("KP_3"));
        assert_eq!(portal_trigger("Ctrl+"), None);
    }
}
