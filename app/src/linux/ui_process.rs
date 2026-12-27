//! Processo della finestra (`clipping --ui`): libreria, upload ed editor.
//! Riceve dal controller lo stato del buffer e le clip salvate, gli manda i
//! comandi (Salva clip, impostazioni cambiate, Esci). Chiusa la finestra il
//! processo esce (dopo gli upload in corso).

use std::io::{BufRead, BufReader, Write};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use clipping_core::config::Config;

use super::app::{app_data, config_path, local_data};
use super::ipc;
use crate::bridge::{Bridge, TrayCmd, UiEvent};
use crate::engine::default_save_root;
use crate::library::{Job, LibraryService};
use crate::log_msg;
use crate::upload::{UploadService, Uploader};

fn make_uploader() -> Result<Box<dyn Uploader>, String> {
    let cfg = Config::load(&config_path());
    if cfg.fireshare_url.is_empty() {
        return Err("Manca l'indirizzo di Fireshare: impostalo nelle impostazioni.".into());
    }
    let token = super::secret::token_get()
        .ok_or("Manca il token di Fireshare: aggiungilo nelle impostazioni.")?;
    Ok(Box::new(clipping_share::Fireshare::new(
        &cfg.fireshare_url,
        &token,
    )))
}

pub fn run() {
    let stream = match ipc::connect_ui() {
        Ok(s) => s,
        Err(e) => {
            log_msg(&format!("finestra: controller non raggiungibile ({e})"));
            return;
        }
    };
    let Ok(reader) = stream.try_clone() else {
        return;
    };
    let (bridge, rx) = Bridge::new();
    // Comandi verso il controller, scritti da un thread.
    let (ctx, crx) = std::sync::mpsc::channel::<TrayCmd>();
    bridge.set_tray_sender(ctx);
    let mut writer = stream;
    let _ = thread::Builder::new()
        .name("clipping-ui-out".into())
        .spawn(move || {
            for cmd in crx {
                let Ok(mut line) = serde_json::to_string(&cmd) else {
                    continue;
                };
                line.push('\n');
                if writer.write_all(line.as_bytes()).is_err() {
                    break;
                }
            }
        });

    let root = Config::load(&config_path())
        .save_root
        .unwrap_or_else(default_save_root);
    let _ = std::fs::create_dir_all(app_data());
    let lib_bridge = bridge.clone();
    let library = match LibraryService::start(
        &app_data().join("library.db"),
        local_data().join("thumbs"),
        move |ev| lib_bridge.library_event(ev),
    ) {
        Ok(l) => Arc::new(l),
        Err(e) => {
            log_msg(&format!(
                "libreria non disponibile, indice in memoria: {e:#}"
            ));
            let lib_bridge = bridge.clone();
            Arc::new(LibraryService::in_memory(
                local_data().join("thumbs"),
                "Non riesco ad aprire l'indice della libreria: i titoli dati alle clip \
                 non verranno salvati. Dettagli nel log."
                    .into(),
                move |ev| lib_bridge.library_event(ev),
            ))
        }
    };
    library.send(Job::Refresh(root.clone()));

    // Eventi dal controller.
    let in_bridge = bridge.clone();
    let in_lib = library.clone();
    let _ = thread::Builder::new()
        .name("clipping-ui-in".into())
        .spawn(move || {
            for line in BufReader::new(reader).lines() {
                let Ok(line) = line else { break };
                let Ok(ev) = serde_json::from_str::<UiEvent>(&line) else {
                    continue;
                };
                if let UiEvent::ClipSaved(p) = &ev {
                    in_lib.send(Job::Add(p.clone()));
                }
                in_bridge.to_ui(ev);
            }
            // Controller chiuso: si chiude anche la finestra.
            in_bridge.to_ui(UiEvent::Quit);
        });

    let up_bridge = bridge.clone();
    let lib_tx = library.sender();
    let uploads = Arc::new(UploadService::start(
        Box::new(make_uploader),
        move |id, url| {
            let _ = lib_tx.send(Job::SetUploaded(id, url));
        },
        move |ev| {
            match &ev {
                UiEvent::Error(m) => log_msg(m),
                UiEvent::UploadFailed { msg, .. } => log_msg(&format!("upload: {msg}")),
                UiEvent::Uploaded { url, .. } => log_msg(&format!("upload: {url}")),
                _ => {}
            }
            up_bridge.to_ui(ev);
        },
    ));
    bridge.to_ui(UiEvent::Open);
    crate::ui::run(bridge, rx, library.clone(), uploads.clone(), root);
    // Finestra chiusa: export e upload in corso finiscono prima di uscire.
    let mut waited = 0;
    while waited < 1800 && (uploads.busy() || crate::editor::export::busy()) {
        thread::sleep(Duration::from_secs(1));
        waited += 1;
    }
    // Stelle, titoli, limite e link appena mandati: prima vanno nell'indice.
    library.finish();
}
