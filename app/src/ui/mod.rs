//! Interfaccia GPUI: gira sul thread principale e riceve gli eventi della
//! tray tramite il [`Bridge`].

use std::sync::Arc;

use futures::StreamExt;
use futures::channel::mpsc::UnboundedReceiver;
use gpui::{
    App, AppContext, Application, Bounds, Entity, Global, WindowBounds, WindowHandle,
    WindowOptions, px, size,
};

use std::path::PathBuf;

use crate::bridge::{Bridge, UiEvent};
use crate::library::{Job, LibraryService};
use crate::upload::UploadService;

mod card;
mod clips;
mod editor;
mod export_dialog;
mod export_setup;
mod favorites;
mod fireshare_form;
mod grid;
mod home;
mod input;
mod menu;
mod notice;
mod player;
mod projects;
mod ring;
mod selection;
mod settings;
mod shell;
mod space;
mod stage;
pub mod theme;
mod thumb_cache;
mod upload_dialog;
mod widgets;

pub use shell::Root;

/// Stato della UI condiviso fra eventi e finestra.
pub(crate) struct Ui {
    pub bridge: Arc<Bridge>,
    pub library: Arc<LibraryService>,
    pub uploads: Arc<UploadService>,
    /// Indirizzo e token di Fireshare presenti (aggiornato dalle impostazioni).
    pub fireshare_ready: bool,
    /// Ultimo controllo delle clip eliminate su Fireshare.
    pub last_verify: Option<std::time::Instant>,
    /// Cartella delle clip (cambia dalle impostazioni).
    pub root: PathBuf,
    pub main: Option<WindowHandle<Root>>,
    /// Clip esportata con "Esporta e carica" a finestra chiusa.
    pub upload_later: Option<PathBuf>,
}

/// Export o upload in corso: chiudendo adesso andrebbero persi.
fn busy(cx: &App) -> bool {
    crate::editor::export::busy() || cx.global::<Ui>().uploads.busy()
}

impl Global for Ui {}

/// Finestra invisibile che tiene vivo il loop di GPUI: su Windows GPUI esce
/// quando si chiude l'ultima finestra, ma l'app deve restare in tray.
#[cfg(windows)]
struct Keeper;

#[cfg(windows)]
impl gpui::Render for Keeper {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl gpui::IntoElement {
        gpui::div()
    }
}

pub fn run(
    bridge: Arc<Bridge>,
    mut rx: UnboundedReceiver<UiEvent>,
    library: Arc<LibraryService>,
    uploads: Arc<UploadService>,
    root: PathBuf,
) {
    let up = uploads.clone();
    library.set_uploading(move || up.states().into_keys().collect());
    Application::new()
        .with_assets(theme::Assets)
        .run(move |cx: &mut App| {
            theme::register_fonts(cx);
            input::bind_keys(cx);
            menu::bind_keys(cx);
            selection::bind_keys(cx);
            favorites::bind_keys(cx);
            player::bind_keys(cx);
            editor::bind_keys(cx);
            export_setup::bind_keys(cx);
            #[cfg(windows)]
            let keeper = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    gpui::point(px(-32000.), px(-32000.)),
                    size(px(1.), px(1.)),
                ))),
                titlebar: None,
                focus: false,
                show: false,
                kind: gpui::WindowKind::PopUp,
                is_movable: false,
                is_resizable: false,
                is_minimizable: false,
                ..Default::default()
            };
            // Linux: la finestra è un processo a parte, che esce quando si
            // chiude (Wayland non nasconde le finestre).
            #[cfg(windows)]
            if let Err(e) = cx.open_window(keeper, |_, cx| cx.new(|_| Keeper)) {
                crate::log_msg(&format!("ui: finestra di servizio: {e:#}"));
            }
            cx.set_global(Ui {
                bridge,
                library,
                uploads,
                fireshare_ready: fireshare_ready(),
                last_verify: None,
                root,
                main: None,
                upload_later: None,
            });
            cx.on_window_closed(|cx| {
                let alive = cx.windows();
                let ui = cx.global_mut::<Ui>();
                if let Some(main) = ui.main
                    && !alive.iter().any(|w| w.window_id() == main.window_id())
                {
                    ui.main = None;
                    ui.bridge.set_window_open(false);
                    // Finestra in tray: quando GPUI ha rilasciato tutto, la
                    // memoria torna a Windows (se non è stata riaperta).
                    cx.spawn(async |cx| {
                        cx.background_executor()
                            .timer(std::time::Duration::from_secs(2))
                            .await;
                        let closed = cx.update(|cx| cx.global::<Ui>().main.is_none());
                        if closed.unwrap_or(false) {
                            crate::memtrim::trim();
                        }
                    })
                    .detach();
                }
            })
            .detach();
            // All'avvio in tray (con Windows) caricare DLL, font e motore
            // gonfia il working set: dopo qualche secondo si restituisce,
            // come alla chiusura della finestra.
            cx.spawn(async |cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(8))
                    .await;
                let closed = cx.update(|cx| cx.global::<Ui>().main.is_none());
                if closed.unwrap_or(false) {
                    crate::memtrim::trim();
                }
            })
            .detach();
            // Con la finestra aperta la libreria si riallinea alla cartella
            // ogni 2 s: clip ripristinate dal Cestino o cancellate a mano
            // compaiono e spariscono da sole. Senza cambiamenti non ridisegna.
            cx.spawn(async move |cx| {
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(2))
                        .await;
                    let alive = cx.update(|cx| {
                        let ui = cx.global_mut::<Ui>();
                        if ui.main.is_some() {
                            ui.library.send(Job::Rescan(ui.root.clone()));
                            verify_uploads(ui, VERIFY_EVERY);
                        }
                    });
                    if alive.is_err() {
                        break;
                    }
                }
            })
            .detach();
            cx.spawn(async move |cx| {
                while let Some(ev) = rx.next().await {
                    if cx.update(|cx| handle(ev, cx)).is_err() {
                        break;
                    }
                }
            })
            .detach();
        });
}

fn handle(ev: UiEvent, cx: &mut App) {
    match ev {
        UiEvent::Open => open_main(cx),
        UiEvent::Quit => quit(cx),
        UiEvent::Buffer(st) => {
            if let Some(root) = root_entity(cx) {
                root.update(cx, |r, cx| r.set_buffer(st, cx));
            }
        }
        UiEvent::Error(msg) => {
            if let Some(root) = root_entity(cx) {
                root.update(cx, |r, cx| r.show_error(msg, cx));
            }
        }
        UiEvent::UploadFailed { id, msg } => {
            if let Some(root) = root_entity(cx) {
                root.update(cx, |r, cx| r.show_upload_error(id, msg, cx));
            }
        }
        UiEvent::Uploaded { url, .. } => {
            // Il link va negli appunti anche a finestra chiusa.
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(url));
            if let Some(root) = root_entity(cx) {
                root.update(cx, |r, cx| {
                    r.show_info("Link copiato negli appunti.".into(), cx)
                });
            }
        }
        UiEvent::GamesChanged => {
            if let Some(root) = root_entity(cx) {
                root.update(cx, |r, cx| r.reload_game_lists(cx));
            }
        }
        UiEvent::ClipSaved(_)
        | UiEvent::LibraryChanged
        | UiEvent::Uploads
        | UiEvent::Expiring(_)
        | UiEvent::UpdateReady(_) => {
            if let Some(root) = root_entity(cx) {
                root.update(cx, |r, cx| {
                    r.check_cleanup(cx);
                    cx.notify()
                });
            }
        }
    }
}

/// Quanto si aspettano export e upload dopo Esci.
const QUIT_WAIT: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Esci: la finestra si chiude subito; export e upload in corso finiscono
/// prima che il processo termini.
fn quit(cx: &mut App) {
    if let Some(root) = root_entity(cx) {
        root.update(cx, |r, _| r.save_editor());
    }
    if !busy(cx) {
        cx.quit();
        return;
    }
    crate::log_msg("chiusura: aspetto export e upload in corso");
    if let Some(main) = cx.global_mut::<Ui>().main.take() {
        let _ = main.update(cx, |_, window, _| window.remove_window());
    }
    cx.spawn(async |cx| {
        let end = std::time::Instant::now() + QUIT_WAIT;
        loop {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(500))
                .await;
            let done = cx.update(|cx| {
                let done = !busy(cx) || std::time::Instant::now() >= end;
                if done {
                    cx.quit();
                }
                done
            });
            if done.unwrap_or(true) {
                break;
            }
        }
    })
    .detach();
}

/// Vero se nelle impostazioni ci sono indirizzo e token di Fireshare.
pub(crate) fn fireshare_ready() -> bool {
    !clipping_core::config::Config::load(&crate::app::config_path())
        .fireshare_url
        .is_empty()
        && crate::secret::token_get().is_some()
}

const VERIFY_ON_OPEN: std::time::Duration = std::time::Duration::from_secs(5 * 60);
const VERIFY_EVERY: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Clip eliminate su Fireshare: tornano "non caricate". Una richiesta per
/// clip caricata, quindi di rado: all'apertura della finestra (se l'ultimo
/// controllo ha più di 5 minuti) e ogni 30 minuti finché è aperta.
fn verify_uploads(ui: &mut Ui, min_gap: std::time::Duration) {
    if !ui.fireshare_ready || ui.last_verify.is_some_and(|t| t.elapsed() < min_gap) {
        return;
    }
    ui.last_verify = Some(std::time::Instant::now());
    let uploaded: Vec<(i64, String)> = ui
        .library
        .snapshot()
        .iter()
        .filter_map(|c| Some((c.id, c.uploaded_url.clone()?)))
        .collect();
    ui.uploads.verify(uploaded);
}

fn root_entity(cx: &mut App) -> Option<Entity<Root>> {
    let main = cx.global::<Ui>().main?;
    main.entity(cx).ok()
}

fn open_main(cx: &mut App) {
    // A ogni apertura si riallinea la libreria con la cartella del config.
    let root = clipping_core::config::Config::load(&crate::app::config_path())
        .save_root
        .unwrap_or_else(crate::engine::default_save_root);
    let ui = cx.global_mut::<Ui>();
    ui.root = root.clone();
    ui.library.send(Job::Refresh(root));
    verify_uploads(ui, VERIFY_ON_OPEN);
    crate::updater::check_now();
    if let Some(main) = cx.global::<Ui>().main
        && main
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        return;
    }
    let bounds = Bounds::centered(None, size(px(1280.), px(800.)), cx);
    let opts = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(960.), px(600.))),
        titlebar: Some(gpui::TitlebarOptions {
            title: Some("Clipping".into()),
            ..Default::default()
        }),
        app_id: Some("Clipping".into()),
        ..Default::default()
    };
    match cx.open_window(opts, |window, cx| cx.new(|cx| Root::new(window, cx))) {
        Ok(handle) => {
            let ui = cx.global_mut::<Ui>();
            ui.main = Some(handle);
            ui.bridge.set_window_open(true);
            let later = ui.upload_later.take();
            let _ = handle.update(cx, |r, window, cx| {
                window.activate_window();
                if let Some(path) = later {
                    r.upload_when_indexed(path, cx);
                }
            });
        }
        Err(e) => crate::log_msg(&format!("ui: apertura finestra: {e:#}")),
    }
}
