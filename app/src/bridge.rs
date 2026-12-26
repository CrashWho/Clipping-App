//! Canale fra il thread della tray (motore, hotkey, notifica) e la UI GPUI
//! sul thread principale.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use clipping_core::config::Codec;
use futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};

/// Stato del buffer mostrato dall'anello in alto.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BufferStatus {
    /// Gioco registrato ora; `None` = in attesa di un gioco.
    pub game: Option<String>,
    pub filled_secs: f32,
    pub total_secs: u32,
    pub paused: bool,
    /// Il motore si sta avviando (`paused` è vero anche qui).
    pub starting: bool,
    /// Clip appena salvata: l'anello mostra il taglio arancio.
    pub just_saved: bool,
    /// Encoder in uso (es. `hevc_amf`), per le impostazioni.
    pub encoder: String,
    /// Codec che il motore in corso voleva ma la GPU non fa (vedi
    /// `EngineStatus::codec_fallback`). Dal motore, non dal config della UI:
    /// cambiando codec il motore vecchio non conta come ripiego.
    pub codec_fallback: Option<Codec>,
    /// Il buffer non parte perché la GPU non ha un encoder hardware
    /// utilizzabile: le impostazioni lo dicono chiaramente.
    pub no_hw_encoder: bool,
    /// Problema col microfono o l'uscita audio scelti (vedi `EngineStatus`).
    pub audio_note: Option<String>,
    /// Una sorgente audio ora non dà suono: le clip escono senza.
    pub audio_missing: bool,
    /// Perché il buffer è fermo quando non è una pausa voluta; Clipping
    /// riprova da solo.
    pub problem: Option<String>,
    /// Disco quasi pieno: titolo e testo dell'avviso.
    pub disk: Option<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[allow(dead_code)] // alcune varianti arrivano con libreria e impostazioni
pub enum UiEvent {
    Open,
    Quit,
    Buffer(BufferStatus),
    ClipSaved(PathBuf),
    LibraryChanged,
    /// Cambiato lo stato della coda di upload (avanzamento sulle card).
    Uploads,
    /// Upload finito: la UI copia il link e lo dice.
    Uploaded {
        id: i64,
        url: String,
    },
    /// Nuova build scaricata e verificata: la UI propone "Riavvia".
    UpdateReady(u32),
    /// La tray ha cambiato le liste dei giochi nel config: la UI le rilegge.
    GamesChanged,
    /// Clip appena messe in scadenza dalla pulizia automatica.
    Expiring(usize),
    /// Upload non riuscito: l'avviso offre "Riprova" per quella clip.
    UploadFailed {
        id: i64,
        msg: String,
    },
    Error(String),
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[allow(dead_code)] // le manda la UI (Salva clip, impostazioni)
pub enum TrayCmd {
    Save,
    /// Mette in pausa o riprende il buffer.
    TogglePause,
    ConfigChanged,
    /// Scaricato un nuovo elenco dei giochi: si rifanno i controlli.
    GameListUpdated,
    /// Clip messe in scadenza: notifica.
    Expiring(usize),
    Quit,
}

#[cfg_attr(not(windows), allow(dead_code))]
pub struct Bridge {
    ui_tx: UnboundedSender<UiEvent>,
    tray_hwnd: AtomicIsize,
    /// Linux: canale verso il controller (niente finestra nascosta).
    #[cfg(not(windows))]
    tray_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<TrayCmd>>>,
    window_open: AtomicBool,
}

/// Messaggio per la finestra nascosta della tray; lParam: `Box<TrayCmd>`.
#[cfg(windows)]
pub const WM_TRAY_CMD: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 10;

#[cfg_attr(not(windows), allow(dead_code))]
impl Bridge {
    pub fn new() -> (Arc<Bridge>, UnboundedReceiver<UiEvent>) {
        let (ui_tx, rx) = unbounded();
        let b = Bridge {
            ui_tx,
            tray_hwnd: AtomicIsize::new(0),
            #[cfg(not(windows))]
            tray_tx: std::sync::Mutex::new(None),
            window_open: AtomicBool::new(false),
        };
        (Arc::new(b), rx)
    }

    pub fn to_ui(&self, ev: UiEvent) {
        let _ = self.ui_tx.unbounded_send(ev);
    }

    /// Eventi della libreria: le scadenze vanno anche alla tray, per la
    /// notifica a finestra chiusa.
    pub fn library_event(&self, ev: UiEvent) {
        if let UiEvent::Expiring(n) = ev {
            self.to_tray(TrayCmd::Expiring(n));
        }
        self.to_ui(ev);
    }

    pub fn set_tray_hwnd(&self, hwnd: isize) {
        self.tray_hwnd.store(hwnd, Ordering::Release);
    }

    /// Linux: dove vanno i comandi per il controller.
    #[cfg(not(windows))]
    pub fn set_tray_sender(&self, tx: std::sync::mpsc::Sender<TrayCmd>) {
        *self.tray_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
    }

    pub fn set_window_open(&self, open: bool) {
        self.window_open.store(open, Ordering::Release);
    }

    pub fn window_open(&self) -> bool {
        self.window_open.load(Ordering::Acquire)
    }

    /// Manda un comando al thread della tray (ignorato se non è ancora pronto).
    #[allow(dead_code)]
    pub fn to_tray(&self, cmd: TrayCmd) {
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
            use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
            let hwnd = self.tray_hwnd.load(Ordering::Acquire);
            if hwnd == 0 {
                return;
            }
            let ptr = Box::into_raw(Box::new(cmd));
            // SAFETY: la tray riprende il `Box<TrayCmd>` in `WM_TRAY_CMD`.
            let sent = unsafe {
                PostMessageW(
                    Some(HWND(hwnd as _)),
                    WM_TRAY_CMD,
                    WPARAM(0),
                    LPARAM(ptr as isize),
                )
            };
            if sent.is_err() {
                // SAFETY: non spedito, il `Box` è ancora nostro.
                drop(unsafe { Box::from_raw(ptr) });
            }
        }
        #[cfg(not(windows))]
        if let Some(tx) = &*self.tray_tx.lock().unwrap_or_else(|e| e.into_inner()) {
            let _ = tx.send(cmd);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_roundtrip() {
        let (b, mut rx) = Bridge::new();
        b.to_ui(UiEvent::Open);
        b.to_ui(UiEvent::ClipSaved(PathBuf::from("a.mp4")));
        assert_eq!(rx.try_recv().ok(), Some(UiEvent::Open));
        assert_eq!(
            rx.try_recv().ok(),
            Some(UiEvent::ClipSaved(PathBuf::from("a.mp4")))
        );
        assert!(!b.window_open());
        b.set_window_open(true);
        assert!(b.window_open());
        // Senza tray pronta il comando si perde senza errori.
        b.to_tray(TrayCmd::Save);
    }
}
