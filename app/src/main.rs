//! Clipping: buffer di replay sempre attivo, F8 salva gli ultimi secondi.
//!
//! In questa fase l'app vive nella system tray: hotkey globale, suono di
//! conferma e notifica. L'interfaccia completa arriva nei task successivi.

// In release niente console: l'app parte in tray e scrive gli errori nel log.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// Fuori da Windows e Linux si compilano solo le parti pure, per i test.
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
mod autostart;
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
mod bridge;
#[cfg(windows)]
mod crash;
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
mod disk;
#[cfg(any(windows, target_os = "linux"))]
mod editor;
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
mod engine;
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
#[cfg(windows)]
mod foreground;
#[cfg(windows)]
mod game_icon;
#[cfg_attr(not(windows), allow(dead_code))]
mod hotkey;
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
mod library;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod memtrim;
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
mod player;
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
mod recover;
#[cfg(windows)]
mod secret;
#[cfg(windows)]
mod shell_ops;
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
mod sound;
#[cfg_attr(not(windows), allow(dead_code))]
mod toast;
#[cfg(windows)]
mod tray;
#[cfg(any(windows, target_os = "linux"))]
mod ui;
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
mod ui_logic;
#[cfg(any(windows, target_os = "linux"))]
mod updater;
#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
mod upload;

#[cfg(target_os = "linux")]
use linux::{app, memtrim, secret, shell_ops};

#[cfg(any(windows, target_os = "linux"))]
fn main() {
    app::run();
}

#[cfg(not(any(windows, target_os = "linux")))]
fn main() {
    eprintln!("Clipping funziona solo su Windows e Linux.");
}

/// Dimensione oltre cui il log ricomincia (il vecchio resta in `.log.1`).
#[cfg(any(windows, target_os = "linux"))]
const LOG_MAX: u64 = 1024 * 1024;

/// Scrive una riga in `%LOCALAPPDATA%\Clipping\clipping.log` (e su stderr in
/// debug), così l'utente può allegare il file quando segnala un problema.
/// Su Linux: `~/.local/state/clipping/clipping.log`.
#[cfg(any(windows, target_os = "linux"))]
pub fn log_msg(msg: &str) {
    use std::io::Write;

    let line = format!(
        "{} {msg}\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S")
    );
    if cfg!(debug_assertions) {
        eprint!("{line}");
    }
    let Some(path) = log_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    // Un thread alla volta: due rotazioni insieme perderebbero il log vecchio.
    static LOG_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOG_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // Oltre 1 MB il log diventa `clipping.log.1` (quello vecchio si perde):
    // su disco al massimo ~2 MB.
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > LOG_MAX) {
        let _ = std::fs::rename(&path, path.with_extension("log.1"));
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

#[cfg(windows)]
fn log_path() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    Some(
        std::path::PathBuf::from(base)
            .join("Clipping")
            .join("clipping.log"),
    )
}

#[cfg(target_os = "linux")]
fn log_path() -> Option<std::path::PathBuf> {
    app::log_path()
}

#[cfg(windows)]
mod app {
    use std::cell::RefCell;
    use std::collections::{BTreeMap, HashMap};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result};
    use clipping_core::config::Config;
    use clipping_core::naming::{DESKTOP, exe_key, from_launcher, is_game, resolve_game_with};
    use clipping_media::NoHwEncoder;
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, WPARAM,
    };
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::CreateMutexW;
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DispatchMessageW, FindWindowW,
        GetMessageW, GetWindowThreadProcessId, MB_ICONINFORMATION, MB_ICONWARNING, MB_OK, MSG,
        MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
        SW_SHOWNORMAL, SetTimer, TranslateMessage, WINDOW_EX_STYLE, WM_APP, WM_CONTEXTMENU,
        WM_HOTKEY, WM_INPUT, WM_LBUTTONUP, WM_RBUTTONUP, WM_SETTINGCHANGE, WM_TIMER, WNDCLASSW,
        WS_OVERLAPPED,
    };
    use windows::core::{HSTRING, w};

    use crate::bridge::{Bridge, BufferStatus, TrayCmd, UiEvent, WM_TRAY_CMD};
    use crate::disk::{self, DiskGuard};
    use crate::engine::{Engine, SavedClip, default_save_root, spool_dir};
    use crate::hotkey::{self, HOTKEY_ID, Hotkey};
    use crate::library::{Job, LibraryService};
    use crate::recover::Recovery;
    use crate::toast::{self, Kind, Toast};
    use crate::tray::{GameItems, MenuCmd, Tray, WM_TRAY};
    use crate::upload::{UploadService, Uploader};
    use crate::{foreground, log_msg, sound};

    /// lParam: `Box<SaveDone>`.
    const WM_SAVED: u32 = WM_APP + 2;
    /// lParam: `Box<Result<Engine>>`.
    const WM_ENGINE: u32 = WM_APP + 3;
    /// Clipping avviato di nuovo: apre la finestra di quello già attivo.
    const WM_SHOW: u32 = WM_APP + 20;
    /// Timer che aggiorna il tooltip col backend di cattura (WGC può passare a DXGI).
    const STATUS_TIMER_ID: usize = 0x5747;
    const STATUS_TIMER_MS: u32 = 5_000;
    /// Timer che segue il gioco in primo piano per catturarne la finestra.
    const FOLLOW_TIMER_ID: usize = 0x5748;
    const FOLLOW_TIMER_MS: u32 = 1_000;
    /// Timer che manda lo stato del buffer alla finestra (solo se aperta).
    const BUFFER_TIMER_ID: usize = 0x5749;
    const BUFFER_TIMER_MS: u32 = 250;
    /// Per quanto l'anello mostra il taglio arancio dopo una clip.
    const JUST_SAVED: Duration = Duration::from_millis(1_500);
    /// Giochi ricordati al massimo per la sezione Giochi delle impostazioni.
    const MAX_SEEN_GAMES: usize = 100;
    /// Ogni quanto si riscrive l'ultima volta giocata di un gioco.
    const LAST_PLAYED_EVERY_SECS: i64 = 600;

    struct SaveDone {
        game: String,
        result: Result<SavedClip>,
        /// Spazio libero dopo il salvataggio.
        free: Option<u64>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum State {
        Starting,
        Running,
        Paused,
    }

    struct App {
        hwnd: HWND,
        bridge: Arc<Bridge>,
        library: Arc<LibraryService>,
        /// Ultima clip salvata, per il taglio arancio dell'anello.
        last_saved: Option<Instant>,
        /// Riavvii automatici dopo un errore.
        recovery: Recovery,
        /// Perché il buffer è fermo (errore, non pausa dell'utente).
        problem: Option<String>,
        /// Avviso audio già mostrato (vedi `EngineStatus::audio_note`).
        audio_note: Option<String>,
        disk: DiskGuard,
        cfg: Config,
        /// Mappa dei nomi: default più quelli dell'utente (che vincono).
        names: BTreeMap<String, String>,
        state: State,
        /// Condiviso coi thread di salvataggio: la pausa rilascia il nostro
        /// riferimento e il motore si ferma quando finisce l'ultimo salvataggio.
        engine: Option<Arc<Engine>>,
        /// Backend di cattura del motore attivo (`Wgc`, `Dxgi`), per tooltip e log.
        backend: String,
        /// L'ultimo avvio è fallito per mancanza di encoder hardware.
        no_hw_encoder: bool,
        /// Finestra del gioco catturata al posto dello schermo, col suo nome.
        game_window: Option<(isize, String)>,
        /// Ultima finestra non catturabile (es. gioco in caricamento): si
        /// riprova ogni secondo ma senza riempire il log.
        skip_window: Option<isize>,
        /// Il gioco in `game_window` non è in primo piano (alt-tab, tasto
        /// Windows): al cambio la sessione di cattura si riapre.
        game_away: bool,
        /// Avviso "immagine ferma" già dato per il gioco attuale.
        stall_warned: bool,
        /// Eseguibile (minuscolo) del gioco in `game_window`, per "Non registrare".
        game_exe: String,
        /// Ultima app a schermo intero non riconosciuta come gioco (eseguibile,
        /// nome), per "Registra come gioco" nel menu della tray.
        ignored: Option<(String, String)>,
        /// Esito di `from_launcher` / elenco giochi per eseguibile: si guarda
        /// il disco una volta.
        launcher: HashMap<PathBuf, bool>,
        /// Nome dall'elenco dei giochi di Discord per eseguibile (letto una
        /// volta): vale prima del nome prodotto (es. Fortnite = "Unreal Engine").
        listed: HashMap<PathBuf, Option<String>>,
        hotkey: Option<Hotkey>,
        tray: Option<Tray>,
        toast: Option<Toast>,
        taskbar_created: u32,
    }

    thread_local! {
        static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    }

    /// Accesso breve allo stato. Mai chiamare dentro `f` funzioni che girano
    /// un loop di messaggi (menu, message box, `ShellExecuteW`).
    fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
        APP.with(|a| a.try_borrow_mut().ok()?.as_mut().map(f))
    }

    /// Il thread principale fa girare la UI GPUI; tray, hotkey, notifica e
    /// motore vivono su un thread dedicato col loop Win32 di sempre.
    pub fn run() {
        std::panic::set_hook(Box::new(|info| log_msg(&format!("panic: {info}"))));
        crate::crash::install();
        match single_instance() {
            Ok(true) => {}
            Ok(false) => return,
            Err(e) => {
                log_msg(&format!("avvio fallito: {e:#}"));
                return;
            }
        }
        log_msg(&format!(
            "Clipping {} (build {})",
            crate::updater::version(),
            crate::updater::BUILD
        ));
        if crate::updater::on_startup() {
            log_msg("aggiornamento applicato, riavvio");
            return;
        }
        let (bridge, rx) = Bridge::new();
        let root = Config::load(&config_path())
            .save_root
            .unwrap_or_else(default_save_root);
        let lib_bridge = bridge.clone();
        let library = match LibraryService::start(
            &app_data().join("library.db"),
            local_data().join("thumbs"),
            move |ev| lib_bridge.library_event(ev),
        ) {
            Ok(l) => Arc::new(l),
            Err(e) => {
                // Senza indice su disco la registrazione deve funzionare lo
                // stesso: si usa un indice in memoria e si avvisa nella finestra.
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
        let upd_bridge = bridge.clone();
        crate::updater::start(move |ev| upd_bridge.to_ui(ev));
        let games_bridge = bridge.clone();
        let _ = thread::Builder::new()
            .name("clipping-games".into())
            .spawn(move || {
                if refresh_game_list(&game_list_path()) {
                    games_bridge.to_tray(TrayCmd::GameListUpdated);
                }
            });
        let tray_bridge = bridge.clone();
        let tray_library = library.clone();
        let spawned = thread::Builder::new()
            .name("clipping-tray".into())
            .spawn(move || {
                if let Err(e) = run_inner(tray_bridge.clone(), tray_library) {
                    log_msg(&format!("avvio fallito: {e:#}"));
                }
                // La tray è chiusa (Esci o errore): chiude anche la UI.
                tray_bridge.to_ui(UiEvent::Quit);
            });
        if let Err(e) = spawned {
            log_msg(&format!("avvio fallito: {e:#}"));
            return;
        }
        crate::ui::run(bridge, rx, library.clone(), uploads, root);
        library.finish();
    }

    /// Uploader per un lavoro: indirizzo e token letti ora.
    fn make_uploader() -> std::result::Result<Box<dyn Uploader>, String> {
        let cfg = Config::load(&config_path());
        if cfg.fireshare_url.is_empty() {
            return Err("Manca l'indirizzo di Fireshare: impostalo nelle impostazioni.".into());
        }
        let token = crate::secret::token_get()
            .ok_or("Manca il token di Fireshare: aggiungilo nelle impostazioni.")?;
        Ok(Box::new(clipping_share::Fireshare::new(
            &cfg.fireshare_url,
            &token,
        )))
    }

    /// Impostazioni di processo e mutex d'istanza unica. `false` = c'è già
    /// un'altra istanza (avvisata con un messaggio).
    fn single_instance() -> Result<bool> {
        // SAFETY: chiamate di inizializzazione sul thread principale.
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            // Sopra il normale: i thread di cattura e codifica non devono
            // restare indietro rispetto al gioco.
            let _ = windows::Win32::System::Threading::SetPriorityClass(
                windows::Win32::System::Threading::GetCurrentProcess(),
                windows::Win32::System::Threading::ABOVE_NORMAL_PRIORITY_CLASS,
            );
            // Dopo un aggiornamento la versione vecchia sta ancora uscendo:
            // si aspetta che liberi il mutex.
            let wait = std::env::args().any(|a| a == crate::updater::UPDATED_ARG);
            let mut tries = if wait { 120 } else { 1 };
            let mutex = loop {
                let m = CreateMutexW(None, false, w!("Global\\ClippingSingleInstance"))
                    .context("CreateMutexW")?;
                if GetLastError() != ERROR_ALREADY_EXISTS {
                    break Some(m);
                }
                let _ = CloseHandle(m);
                tries -= 1;
                if tries == 0 {
                    break None;
                }
                thread::sleep(Duration::from_millis(500));
            };
            if mutex.is_none() {
                // Già aperto: si mostra la sua finestra.
                if let Ok(h) = FindWindowW(w!("ClippingMain"), None) {
                    let mut pid = 0;
                    GetWindowThreadProcessId(h, Some(&mut pid));
                    let _ = AllowSetForegroundWindow(pid);
                    if PostMessageW(Some(h), WM_SHOW, WPARAM(0), LPARAM(0)).is_ok() {
                        return Ok(false);
                    }
                }
                MessageBoxW(
                    None,
                    w!(
                        "Clipping si sta chiudendo: finisce esportazioni e caricamenti in corso. \
                         Riprova tra poco."
                    ),
                    w!("Clipping"),
                    MB_OK | MB_ICONINFORMATION,
                );
                return Ok(false);
            }
            // Il mutex resta aperto fino all'uscita del processo.
        }
        Ok(true)
    }

    fn run_inner(bridge: Arc<Bridge>, library: Arc<LibraryService>) -> Result<()> {
        // SAFETY: inizializzazione del thread della tray.
        let instance = unsafe {
            // STA per la shell (ShellExecuteW); il motore usa thread propri.
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            GetModuleHandleW(None)?.into()
        };

        let (cfg, cfg_error) = Config::load_checked(&config_path());
        if let Some(e) = cfg_error {
            log_msg(&format!("config: {e}"));
        }
        log_audio_devices();
        let names = cfg.game_names.clone();

        // SAFETY: classe e finestra nascosta del thread principale; riceve
        // hotkey, Raw Input, tray e i messaggi dei thread di lavoro.
        let hwnd = unsafe {
            let class = w!("ClippingMain");
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: instance,
                lpszClassName: class,
                ..Default::default()
            });
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                w!("Clipping"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            )
            .context("CreateWindowExW")?
        };

        bridge.set_tray_hwnd(hwnd.0 as isize);
        let (mods, vk) = hotkey::parse(&cfg.hotkey).unwrap_or_else(|| {
            log_msg(&format!("hotkey {:?} non valida: uso F8", cfg.hotkey));
            hotkey::parse("F8").expect("F8")
        });
        let hotkey = Hotkey::register(hwnd, mods, vk)
            .inspect_err(|e| log_msg(&format!("hotkey: {e:#}")))
            .ok();
        let tray = Tray::new(hwnd, "Clipping · avvio del buffer…")
            .inspect_err(|e| log_msg(&format!("tray: {e:#}")))
            .ok();
        let toast = Toast::new(hwnd)
            .inspect_err(|e| log_msg(&format!("notifica: {e:#}")))
            .ok();
        warn_startup_problems(&cfg.hotkey, hotkey.is_none(), tray.is_none());
        // SAFETY: nessuna precondizione.
        let taskbar_created = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };

        APP.with(|a| {
            *a.borrow_mut() = Some(App {
                hwnd,
                bridge,
                library,
                last_saved: None,
                cfg,
                names,
                state: State::Starting,
                engine: None,
                backend: String::new(),
                no_hw_encoder: false,
                recovery: Recovery::default(),
                problem: None,
                audio_note: None,
                disk: DiskGuard::default(),
                game_window: None,
                skip_window: None,
                game_away: false,
                stall_warned: false,
                game_exe: String::new(),
                ignored: None,
                launcher: HashMap::new(),
                listed: HashMap::new(),
                hotkey,
                tray,
                toast,
                taskbar_created,
            })
        });
        with_app(App::start_engine);
        // SAFETY: timer della finestra del thread corrente.
        unsafe { SetTimer(Some(hwnd), STATUS_TIMER_ID, STATUS_TIMER_MS, None) };
        // SAFETY: come sopra.
        unsafe { SetTimer(Some(hwnd), FOLLOW_TIMER_ID, FOLLOW_TIMER_MS, None) };
        // SAFETY: come sopra.
        unsafe { SetTimer(Some(hwnd), BUFFER_TIMER_ID, BUFFER_TIMER_MS, None) };

        let mut msg = MSG::default();
        // SAFETY: loop di messaggi standard del thread.
        unsafe {
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        // Rimuove l'icona, la hotkey e ferma il motore.
        APP.with(|a| a.borrow_mut().take());
        Ok(())
    }

    /// Elenca uscite e ingressi audio (nome e ID) nel log, così l'utente può
    /// copiare l'ID giusto in `output_device`/`mic_device`.
    fn log_audio_devices() {
        for (kind, devices) in [
            ("uscita", clipping_audio::list_outputs()),
            ("ingresso", clipping_audio::list_inputs()),
        ] {
            if devices.is_empty() {
                log_msg(&format!("audio {kind}: nessun device attivo"));
            }
            for d in devices {
                log_msg(&format!("audio {kind}: \"{}\" id = \"{}\"", d.name, d.id));
            }
        }
    }

    /// In release (senza console) un tasto o un'icona mancanti sarebbero
    /// invisibili: un avviso una volta, all'avvio.
    fn warn_startup_problems(hotkey: &str, no_hotkey: bool, no_tray: bool) {
        if cfg!(debug_assertions) || !(no_hotkey || no_tray) {
            return;
        }
        let mut text = String::new();
        if no_hotkey {
            text +=
                &format!("Il tasto {hotkey} non è disponibile: le clip non si possono salvare.\n");
        }
        if no_tray {
            text += "L'icona nell'area di notifica non è stata creata: per chiudere Clipping usa Gestione attività.\n";
        }
        text += "\nDettagli in %LOCALAPPDATA%\\Clipping\\clipping.log";
        // SAFETY: stringhe valide per la durata della chiamata; nessun prestito di `APP`.
        unsafe {
            MessageBoxW(
                None,
                &HSTRING::from(text),
                w!("Clipping"),
                MB_OK | MB_ICONWARNING,
            );
        }
    }

    /// `%APPDATA%\\Clipping`: config e indice della libreria.
    pub fn app_data() -> PathBuf {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join("Clipping")
    }

    /// `%LOCALAPPDATA%\\Clipping`: log e miniature.
    /// Elenco dei giochi di Discord, ridotto a `eseguibile\tnome`.
    fn game_list_path() -> PathBuf {
        local_data().join("giochi-discord.txt")
    }

    /// Ogni quanto si riscarica l'elenco dei giochi.
    const GAME_LIST_EVERY: Duration = Duration::from_secs(7 * 24 * 3600);

    /// Riscarica l'elenco dei giochi se manca o è vecchio. Vero se è cambiato.
    /// Senza rete resta la copia vecchia.
    fn refresh_game_list(path: &std::path::Path) -> bool {
        let fresh = std::fs::metadata(path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age < GAME_LIST_EVERY);
        if fresh {
            return false;
        }
        match clipping_share::games::fetch_detectable() {
            Ok(list) => {
                let n = list.lines().count();
                if let Some(dir) = path.parent() {
                    let _ = std::fs::create_dir_all(dir);
                }
                match clipping_core::fsutil::write_atomic(path, list.as_bytes()) {
                    Ok(()) => {
                        log_msg(&format!("elenco giochi aggiornato: {n} eseguibili"));
                        true
                    }
                    Err(e) => {
                        log_msg(&format!("elenco giochi: salvataggio: {e}"));
                        false
                    }
                }
            }
            Err(e) => {
                log_msg(&format!("elenco giochi non scaricato: {e}"));
                false
            }
        }
    }

    /// Nome del gioco dall'elenco di Discord, se l'eseguibile c'è. Legge il
    /// file solo qui (poche centinaia di KB, una volta per eseguibile grazie
    /// a `listed`): in memoria non resta l'elenco.
    fn game_list_name(exe: &std::path::Path) -> Option<String> {
        std::fs::read_to_string(game_list_path())
            .ok()
            .and_then(|list| clipping_share::games::lookup(&list, exe))
    }

    /// Nome in cache per `exe` (vedi `App::listed`).
    fn listed_name(
        cache: &mut HashMap<PathBuf, Option<String>>,
        exe: &std::path::Path,
    ) -> Option<String> {
        cache
            .entry(exe.to_path_buf())
            .or_insert_with(|| game_list_name(exe))
            .clone()
    }

    pub fn local_data() -> PathBuf {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join("Clipping")
    }

    pub fn config_path() -> PathBuf {
        app_data().join("config.toml")
    }

    /// Invia `payload` al thread principale; se la finestra non c'è più il
    /// payload viene rilasciato qui.
    fn post<T>(hwnd: isize, msg: u32, payload: T) {
        let ptr = Box::into_raw(Box::new(payload));
        // SAFETY: il destinatario riprende possesso del `Box` con lo stesso tipo.
        let sent =
            unsafe { PostMessageW(Some(HWND(hwnd as _)), msg, WPARAM(0), LPARAM(ptr as isize)) };
        if sent.is_err() {
            // SAFETY: il messaggio non è partito, il `Box` è ancora nostro.
            drop(unsafe { Box::from_raw(ptr) });
        }
    }

    impl App {
        fn start_engine(&mut self) {
            self.state = State::Starting;
            self.update_tip();
            let cfg = self.cfg.clone();
            let hwnd = self.hwnd.0 as isize;
            let spawned = thread::Builder::new()
                .name("clipping-engine-start".into())
                .spawn(move || post(hwnd, WM_ENGINE, Engine::start(&cfg)));
            if let Err(e) = spawned {
                self.engine_started(Err(e.into()));
            }
        }

        fn engine_started(&mut self, result: Result<Engine>) {
            match result {
                // Impostazioni cambiate mentre il motore partiva: si riparte
                // con quelle nuove invece di registrare con le vecchie.
                Ok(engine) if engine.config().needs_restart(&self.cfg) => {
                    log_msg("config cambiata durante l'avvio: riavvio del buffer");
                    let _ = thread::Builder::new()
                        .name("clipping-engine-stop".into())
                        .spawn(move || drop(engine));
                    self.start_engine();
                    return;
                }
                Ok(engine) => {
                    let st = engine.status();
                    log_msg(&format!("buffer avviato: {st}"));
                    self.backend = st.backend;
                    self.no_hw_encoder = false;
                    self.problem = None;
                    self.recovery.started(Instant::now());
                    self.engine = Some(Arc::new(engine));
                    self.state = State::Running;
                }
                Err(e) => {
                    log_msg(&format!("avvio del buffer fallito: {e:#}"));
                    self.engine = None;
                    self.state = State::Paused;
                    self.no_hw_encoder = e.downcast_ref::<NoHwEncoder>().is_some();
                    let reason = if self.no_hw_encoder {
                        "Nessun encoder hardware sulla GPU".to_string()
                    } else {
                        toast::short_reason(&toast::plain_reason(&e), 60)
                    };
                    // Al primo errore si avvisa, poi si riprova in silenzio.
                    let first = self.recovery.failed(Instant::now());
                    self.problem = Some(reason.clone());
                    if first {
                        self.feedback_text(Kind::Error, "Buffer non avviato", &reason);
                    }
                    self.push_buffer();
                }
            }
            self.update_tip();
        }

        fn toggle_pause(&mut self) {
            self.recovery.reset();
            self.problem = None;
            match self.state {
                State::Running => {
                    self.stop_engine();
                    self.state = State::Paused;
                    self.update_tip();
                }
                State::Paused => self.start_engine(),
                State::Starting => {}
            }
        }

        fn update_tip(&mut self) {
            let tip = match self.state {
                State::Starting => "Clipping · avvio del buffer…".to_string(),
                State::Running => format!(
                    "Clipping · buffer di {} attivo · {} · {}",
                    toast::format_duration(self.cfg.buffer_secs).replace("Ultimo minuto", "1 min"),
                    self.cfg.hotkey,
                    match &self.game_window {
                        Some((_, game)) => format!("registra {game}"),
                        None => "in attesa di un gioco a schermo intero".to_string(),
                    }
                ),
                State::Paused if self.problem.is_some() => {
                    "Clipping · buffer fermo per un errore, riprovo da solo".to_string()
                }
                State::Paused => "Clipping · buffer in pausa".to_string(),
            };
            if let Some(tray) = &mut self.tray {
                tray.set_tip(&tip);
            }
        }

        /// Rilegge il backend di cattura: se è cambiato (WGC → DXGI) lo
        /// annota nel log e aggiorna il tooltip.
        /// Controllo dello spazio su disco, una volta al minuto mentre si registra.
        fn check_disk(&mut self) {
            let recording = self.engine.is_some() && self.game_window.is_some();
            let (clips, spool) = self.disk_dirs();
            if let Some((title, sub)) = self.disk.tick(recording, &self.cfg, clips, spool) {
                log_msg(&title);
                self.notice(Kind::Warning, &title, &sub);
            }
        }

        /// Cartella delle clip e, se il buffer è su disco, la sua.
        fn disk_dirs(&self) -> (PathBuf, Option<PathBuf>) {
            (self.save_root(), self.cfg.buffer_on_disk.then(spool_dir))
        }

        fn refresh_status(&mut self) {
            let Some(st) = self.engine.as_ref().map(|e| e.status()) else {
                // Buffer fermo per un errore: si riprova ogni tanto.
                if self.state == State::Paused && self.recovery.due(Instant::now()) {
                    log_msg("nuovo tentativo di avvio del buffer");
                    self.start_engine();
                }
                return;
            };
            // Scheda video persa (driver riavviato, GPU scollegata) o encoder
            // che fallisce di continuo: motore nuovo.
            if let Some(why) = &st.video_lost
                && self.state == State::Running
            {
                log_msg(&format!("registrazione interrotta: {why}; {st}"));
                self.stop_engine();
                self.game_window = None;
                self.state = State::Paused;
                self.problem = Some("Errore della scheda video".into());
                if self.recovery.failed(Instant::now()) {
                    self.feedback_text(
                        Kind::Error,
                        "Registrazione interrotta",
                        "Errore della scheda video, riparto da solo",
                    );
                }
                self.update_tip();
                return;
            }
            // Il gioco non dà più immagini: si dice subito, invece di lasciar
            // salvare clip con un fotogramma fermo. Una volta per gioco.
            if st.video_stalled && !self.stall_warned && self.game_window.is_some() {
                self.stall_warned = true;
                log_msg(&format!("video fermo, il gioco non manda immagini: {st}"));
                self.feedback_text(
                    Kind::Error,
                    "Il gioco non si lascia registrare",
                    "Nel gioco scegli «Finestra senza bordi»",
                );
            }
            // Audio perso o tornato: si avvisa una volta, solo durante il gioco.
            if st.audio_note != self.audio_note {
                if let Some(note) = &st.audio_note
                    && self.game_window.is_some()
                    && !st.audio_errors.is_empty()
                {
                    let line = note.lines().next().unwrap_or_default();
                    let short = line.split(':').next().unwrap_or(line).to_string();
                    self.feedback_text(Kind::Error, &short, "Riprovo da solo");
                }
                self.audio_note = st.audio_note.clone();
            }
            if st.backend != self.backend {
                log_msg(&format!(
                    "backend di cattura: {} → {}; {st}",
                    self.backend, st.backend
                ));
                self.backend = st.backend;
                self.update_tip();
            }
        }

        fn stop_engine(&mut self) {
            if let Some(engine) = self.engine.take() {
                // Lo stop aspetta i thread di cattura: fuori dal loop dei messaggi.
                let _ = thread::Builder::new()
                    .name("clipping-engine-stop".into())
                    .spawn(move || drop(engine));
            }
        }

        /// Registra solo quando in primo piano c'è un'app a schermo intero o senza
        /// bordi (o Minecraft, o un eseguibile in `game_names`), e solo la sua
        /// finestra. Con alt-tab la registrazione resta sul gioco finché non si
        /// chiude o non arriva in primo piano un altro gioco; senza gioco il
        /// motore è fermo.
        fn follow_game(&mut self) {
            let Some(engine) = self.engine.clone() else {
                self.game_window = None;
                return;
            };
            // Finestra chiusa o non (ancora) catturabile, es. durante il
            // caricamento: registrazione ferma; si riprova al prossimo giro.
            if let Some((h, name)) = &self.game_window
                && (engine.followed_window() != Some(*h) || !foreground::alive(*h))
            {
                if self.skip_window != Some(*h) {
                    log_msg(&format!(
                        "finestra di {name} non catturata: registrazione ferma"
                    ));
                }
                self.skip_window = Some(*h);
                self.game_window = None;
                engine.follow_window(None);
                self.update_tip();
            }
            let Some(hwnd) = foreground::window() else {
                return;
            };
            // Cambio di primo piano col gioco catturato (alt-tab, tasto
            // Windows): a volte DWM lascia a schermo una copia ferma del
            // cursore finché la sessione WGC resta aperta. Riaprirla la toglie,
            // sia all'uscita dal gioco sia al ritorno.
            if let Some((h, _)) = &self.game_window {
                let away = *h != hwnd;
                if away != self.game_away {
                    self.game_away = away;
                    engine.restart_capture();
                }
                if !away {
                    return;
                }
            }
            let Some(info) = foreground::current() else {
                return;
            };
            let listed = &mut self.listed;
            let game = resolve_game_with(Some(&info), &self.names, |p| listed_name(listed, p));
            let covers = foreground::covers_monitor(hwnd);
            let cache = &mut self.launcher;
            let ok = is_game(&info, &self.names, &self.cfg.blocked_apps, covers, |p| {
                *cache.entry(p.to_path_buf()).or_insert_with(|| {
                    from_launcher(p, |f| f.exists()) || listed_name(listed, p).is_some()
                })
            });
            let key = exe_key(&info.exe_path);
            if !ok {
                // A schermo intero ma non riconosciuta: la tray propone
                // "Registra come gioco" (browser, chat e bloccate escluse).
                if covers
                    && game != DESKTOP
                    && !key.is_empty()
                    && !self.cfg.blocked_apps.contains(&key)
                    && self.ignored.as_ref().is_none_or(|(k, _)| *k != key)
                {
                    log_msg(&format!(
                        "{game} ({key}) a schermo intero: non è un gioco noto, ignorato"
                    ));
                    self.ignored = Some((key, game));
                }
                return;
            }
            if self.ignored.as_ref().is_some_and(|(k, _)| *k == key) {
                self.ignored = None;
            }
            // Gioco nuovo (o col nome cambiato): ricordato per le impostazioni,
            // con l'ora (la sezione Giochi mette in alto gli ultimi giocati).
            // L'ora si riscrive al massimo ogni 10 minuti.
            let now = chrono::Utc::now().timestamp();
            let new_name = !key.is_empty()
                && self.cfg.seen_games.get(&key) != Some(&game)
                && self.cfg.seen_games.len() < MAX_SEEN_GAMES;
            let known = new_name
                || self.cfg.seen_games.contains_key(&key)
                || self.cfg.game_names.contains_key(&key);
            let stale = self
                .cfg
                .last_played
                .get(&key)
                .is_none_or(|t| now - *t >= LAST_PLAYED_EVERY_SECS);
            if !key.is_empty() && (new_name || (known && stale)) {
                let (k, g) = (key.clone(), game.clone());
                self.edit_game_lists(move |c| {
                    if new_name {
                        c.seen_games.insert(k.clone(), g);
                    }
                    c.last_played.insert(k, now);
                });
            }
            // Nome scelto dall'utente nelle impostazioni.
            let game = self.cfg.renamed.get(&key).cloned().unwrap_or(game);
            let info = Some(info);
            if self.skip_window != Some(hwnd) {
                log_msg(&format!("cattura della finestra di {game}"));
            }
            // Icona del gioco per la libreria, presa dal suo .exe (una volta sola).
            // Minecraft gira dentro Java: l'icona dell'exe sarebbe quella di
            // Java, quindi si tiene la sigla (e si toglie un'icona già salvata).
            if let Some(exe) = info.as_ref().map(|i| i.exe_path.clone())
                && !exe.as_os_str().is_empty()
            {
                let out = clipping_core::index::icon_path(
                    &local_data().join("icons"),
                    &clipping_core::naming::sanitize_dir(&game),
                );
                if is_java(&exe) {
                    let _ = std::fs::remove_file(&out);
                } else if !out.exists() {
                    let _ = thread::Builder::new()
                        .name("clipping-icon".into())
                        .spawn(move || {
                            if let Err(e) = crate::game_icon::save_exe_icon(&exe, &out) {
                                log_msg(&format!("icona di {}: {e:#}", exe.display()));
                            }
                        });
                }
            }
            engine.follow_window(Some(hwnd));
            self.game_away = false;
            self.stall_warned = false;
            self.game_exe = key;
            self.game_window = Some((hwnd, game));
            self.update_tip();
        }

        fn on_hotkey(&mut self) {
            let Some(engine) = self.engine.clone() else {
                let why = match self.state {
                    State::Starting => "Il buffer si sta avviando",
                    _ if self.problem.is_some() => "Il buffer è fermo per un errore",
                    _ => "Il buffer è in pausa",
                };
                self.feedback(Kind::Error, "Clip non salvata", &anyhow::anyhow!(why));
                return;
            };
            // Con la finestra del gioco catturata la clip è sua, anche se ora
            // in primo piano c'è altro (alt-tab).
            let game = match &self.game_window {
                Some((_, name)) => name.clone(),
                None => {
                    let listed = &mut self.listed;
                    let info = foreground::current();
                    let game =
                        resolve_game_with(info.as_ref(), &self.names, |p| listed_name(listed, p));
                    info.and_then(|i| self.cfg.renamed.get(&exe_key(&i.exe_path)).cloned())
                        .unwrap_or(game)
                }
            };
            let hwnd = self.hwnd.0 as isize;
            let (clips, spool) = self.disk_dirs();
            // `save_clip` blocca fino a file scritto: mai sul thread dei messaggi.
            let spawned = thread::Builder::new()
                .name("clipping-save-request".into())
                .spawn(move || {
                    let result = engine.save_clip(&game);
                    let free = disk::measure(&clips, spool.as_deref());
                    post(hwnd, WM_SAVED, SaveDone { game, result, free });
                });
            if let Err(e) = spawned {
                self.feedback(Kind::Error, "Clip non salvata", &e.into());
            }
        }

        fn saved(&mut self, done: SaveDone) {
            let low = self.disk.saved(done.free, done.result.is_ok(), &self.cfg);
            match done.result {
                Ok(clip) => {
                    let secs = toast::clip_secs(clip.duration_us);
                    log_msg(&format!("clip salvata: {} ({secs} s)", clip.path.display()));
                    // Una notifica sola: con poco spazio dice quello.
                    let sub = match low {
                        Some((title, _)) => {
                            log_msg(&title);
                            title
                        }
                        None => toast::saved_subtitle(secs),
                    };
                    self.feedback_text(Kind::Saved, "Clip salvata", &sub);
                    self.last_saved = Some(Instant::now());
                    self.library.send(Job::Add(clip.path.clone()));
                    self.bridge.to_ui(UiEvent::ClipSaved(clip.path.clone()));
                }
                Err(e) => {
                    log_msg(&format!("clip non salvata ({}): {e:#}", done.game));
                    if let Some((title, _)) = low {
                        // Di solito è proprio il motivo.
                        log_msg(&title);
                        self.feedback_text(Kind::Error, "Clip non salvata", &title);
                    } else {
                        self.feedback(Kind::Error, "Clip non salvata", &e);
                    }
                }
            }
            if let Some(engine) = &self.engine {
                log_msg(&format!("stato: {}", engine.status()));
            }
            self.refresh_status();
        }

        fn feedback(&mut self, kind: Kind, title: &str, err: &anyhow::Error) {
            let reason = toast::short_reason(&toast::plain_reason(err), 60);
            self.feedback_text(kind, title, &reason);
        }

        /// Suono e notifica, ciascuno se attivo nelle impostazioni.
        fn feedback_text(&mut self, kind: Kind, title: &str, subtitle: &str) {
            if self.cfg.sound {
                let wav = match kind {
                    Kind::Saved => sound::SAVED,
                    _ => sound::ERROR,
                };
                sound::play(wav, self.cfg.sound_volume);
            }
            self.notice(kind, title, subtitle);
        }

        /// Solo la notifica, senza suono.
        fn notice(&mut self, kind: Kind, title: &str, subtitle: &str) {
            if self.cfg.notify
                && let Some(toast) = &mut self.toast
                && let Err(e) = toast.show(kind, title, subtitle, self.cfg.monitor.as_deref())
            {
                log_msg(&format!("notifica: {e:#}"));
            }
        }

        /// Stato dell'anello del buffer, mandato alla finestra se aperta.
        fn push_buffer(&mut self) {
            if !self.bridge.window_open() {
                return;
            }
            let engine_st = self.engine.as_ref().map(|e| e.status());
            let st = BufferStatus {
                game: self.game_window.as_ref().map(|(_, g)| g.clone()),
                filled_secs: self.engine.as_ref().map_or(0.0, |e| e.buffer_fill()),
                total_secs: self.cfg.buffer_secs,
                paused: self.state != State::Running,
                starting: self.state == State::Starting,
                just_saved: self.last_saved.is_some_and(|t| t.elapsed() < JUST_SAVED),
                encoder: engine_st
                    .as_ref()
                    .map(|s| s.encoder.clone())
                    .unwrap_or_default(),
                codec_fallback: engine_st.as_ref().and_then(|s| s.codec_fallback),
                audio_missing: engine_st
                    .as_ref()
                    .is_some_and(|s| !s.audio_errors.is_empty()),
                audio_note: engine_st.and_then(|s| s.audio_note),
                no_hw_encoder: self.no_hw_encoder,
                problem: self.problem.clone(),
                disk: self.disk.current(),
            };
            self.bridge.to_ui(UiEvent::Buffer(st));
        }

        /// Config cambiata dalle impostazioni: si rilegge e il motore riparte.
        fn config_changed(&mut self) {
            let (cfg, err) = Config::load_checked(&config_path());
            if let Some(e) = err {
                log_msg(&format!("config: {e}"));
                return;
            }
            self.names = cfg.game_names.clone();
            let restart = self.cfg.needs_restart(&cfg);
            let new_key = cfg.hotkey != self.cfg.hotkey;
            self.cfg = cfg;
            // Gioco rinominato mentre lo si registra: nome nuovo da subito.
            if let Some((_, name)) = &mut self.game_window
                && let Some(n) = self
                    .cfg
                    .renamed
                    .get(&self.game_exe)
                    .or_else(|| self.cfg.seen_games.get(&self.game_exe))
            {
                *name = n.clone();
            }
            // Gioco appena bloccato: la registrazione si ferma subito.
            if self.game_window.is_some() && self.cfg.blocked_apps.contains(&self.game_exe) {
                if let Some(engine) = &self.engine {
                    engine.follow_window(None);
                }
                log_msg(&format!("{} bloccato: registrazione ferma", self.game_exe));
                self.game_window = None;
            }
            if self.ignored.as_ref().is_some_and(|(k, _)| {
                self.cfg.blocked_apps.contains(k)
                    || self.names.keys().any(|n| n.eq_ignore_ascii_case(k))
            }) {
                self.ignored = None;
            }
            if new_key {
                self.reregister_hotkey();
            }
            // Anche fermo per un errore: magari l'impostazione nuova lo risolve.
            let stuck = self.state == State::Paused && self.problem.is_some();
            if restart && (self.state == State::Running || stuck) {
                self.recovery.reset();
                self.stop_engine();
                self.game_window = None;
                self.start_engine();
            } else {
                self.update_tip();
            }
        }

        /// Cambia le liste dei giochi nel config sul disco (la UI le rilegge da
        /// lì) e applica subito.
        fn edit_game_lists(&mut self, f: impl FnOnce(&mut Config)) {
            let path = config_path();
            let (mut cfg, err) = Config::load_checked(&path);
            if let Some(e) = err {
                // Config illeggibile: meglio non sovrascriverlo coi default.
                log_msg(&format!("config: {e}"));
                return;
            }
            f(&mut cfg);
            if let Err(e) = cfg.normalized().save(&path) {
                log_msg(&format!("config: salvataggio: {e}"));
                return;
            }
            self.config_changed();
            self.bridge.to_ui(UiEvent::GamesChanged);
        }

        /// "Registra come gioco": l'ultima app a schermo intero ignorata.
        fn add_ignored_game(&mut self) {
            let Some((exe, name)) = self.ignored.take() else {
                return;
            };
            log_msg(&format!("{name} ({exe}) aggiunto ai giochi"));
            self.edit_game_lists(|c| {
                c.blocked_apps.retain(|b| *b != exe);
                c.game_names.insert(exe, name);
            });
        }

        /// "Non registrare": il gioco catturato ora non verrà più registrato.
        fn block_current_game(&mut self) {
            if self.game_window.is_none() || self.game_exe.is_empty() {
                return;
            }
            let exe = self.game_exe.clone();
            self.edit_game_lists(|c| {
                c.game_names.retain(|k, _| !k.eq_ignore_ascii_case(&exe));
                c.blocked_apps.push(exe);
            });
        }

        /// Il tasto per salvare è cambiato nelle impostazioni: si registra il
        /// nuovo; se non si può, la finestra lo dice.
        fn reregister_hotkey(&mut self) {
            let Some((mods, vk)) = hotkey::parse(&self.cfg.hotkey) else {
                log_msg(&format!("hotkey {:?} non valida", self.cfg.hotkey));
                return;
            };
            // Stesso id: la vecchia registrazione va tolta prima.
            drop(self.hotkey.take());
            match Hotkey::register(self.hwnd, mods, vk) {
                Ok(h) => {
                    log_msg(&format!("hotkey: ora {}", self.cfg.hotkey));
                    self.hotkey = Some(h);
                }
                Err(e) => {
                    log_msg(&format!("hotkey {}: {e:#}", self.cfg.hotkey));
                    self.bridge.to_ui(UiEvent::Error(format!(
                        "Non riesco a usare {} per salvare: scegli un altro tasto.",
                        self.cfg.hotkey
                    )));
                }
            }
            self.update_tip();
        }

        fn save_root(&self) -> PathBuf {
            self.cfg.save_root.clone().unwrap_or_else(default_save_root)
        }
    }

    /// Vero per java.exe / javaw.exe (Minecraft e altri giochi Java).
    fn is_java(exe: &std::path::Path) -> bool {
        exe.file_stem()
            .map(|n| n.to_string_lossy().to_lowercase())
            .is_some_and(|n| n == "java" || n == "javaw")
    }

    fn open_folder(dir: PathBuf) {
        if let Err(e) = std::fs::create_dir_all(&dir) {
            log_msg(&format!("creazione di {}: {e}", dir.display()));
        }
        // SAFETY: stringhe valide per la durata della chiamata.
        let r = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                &HSTRING::from(dir.as_os_str()),
                None,
                None,
                SW_SHOWNORMAL,
            )
        };
        // Valori <= 32 sono codici d'errore.
        if r.0 as isize <= 32 {
            log_msg(&format!(
                "apertura di {} fallita ({})",
                dir.display(),
                r.0 as isize
            ));
        }
    }

    fn on_tray_click(left: bool) {
        if left {
            with_app(|a| a.bridge.to_ui(UiEvent::Open));
            return;
        }
        let Some((hwnd, paused, busy, games)) = with_app(|a| {
            let games = GameItems {
                add: a.ignored.as_ref().map(|(_, n)| n.clone()),
                block: a
                    .game_window
                    .as_ref()
                    .filter(|_| !a.game_exe.is_empty())
                    .map(|(_, n)| n.clone()),
            };
            (
                a.hwnd,
                a.state == State::Paused,
                a.state == State::Starting,
                games,
            )
        }) else {
            return;
        };
        // Il menu gira un loop di messaggi: nessun prestito di `APP` aperto.
        match Tray::menu(hwnd, paused, busy, &games) {
            Some(MenuCmd::AddGame) => {
                with_app(App::add_ignored_game);
            }
            Some(MenuCmd::BlockGame) => {
                with_app(App::block_current_game);
            }
            Some(MenuCmd::Open) => {
                with_app(|a| a.bridge.to_ui(UiEvent::Open));
            }
            Some(MenuCmd::TogglePause) => {
                with_app(App::toggle_pause);
            }
            Some(MenuCmd::OpenFolder) => {
                if let Some(dir) = with_app(|a| a.save_root()) {
                    open_folder(dir);
                }
            }
            // SAFETY: nessuna precondizione.
            Some(MenuCmd::Exit) => unsafe { PostQuitMessage(0) },
            None => {}
        }
    }

    unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            WM_HOTKEY if wp.0 == HOTKEY_ID as usize => {
                let fire = with_app(|a| a.hotkey.as_mut().is_some_and(|h| h.fire()));
                if fire == Some(true) {
                    with_app(App::on_hotkey);
                }
                LRESULT(0)
            }
            WM_INPUT => {
                let pressed = with_app(|a| {
                    a.hotkey
                        .as_mut()
                        .is_some_and(|h| h.is_press(lp) && h.fire())
                });
                if pressed == Some(true) {
                    with_app(App::on_hotkey);
                }
                // SAFETY: WM_INPUT va sempre passato a DefWindowProc.
                unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
            }
            WM_TRAY => {
                let event = (lp.0 & 0xffff) as u32;
                if event == WM_LBUTTONUP {
                    on_tray_click(true);
                } else if matches!(event, WM_RBUTTONUP | WM_CONTEXTMENU) {
                    on_tray_click(false);
                }
                LRESULT(0)
            }
            WM_SAVED => {
                // SAFETY: inviato da `post` con un `Box<SaveDone>`.
                let done = unsafe { Box::from_raw(lp.0 as *mut SaveDone) };
                with_app(|a| a.saved(*done));
                LRESULT(0)
            }
            WM_SHOW => {
                with_app(|a| a.bridge.to_ui(UiEvent::Open));
                LRESULT(0)
            }
            WM_ENGINE => {
                // SAFETY: inviato da `post` con un `Box<Result<Engine>>`.
                let result = unsafe { Box::from_raw(lp.0 as *mut Result<Engine>) };
                with_app(|a| a.engine_started(*result));
                LRESULT(0)
            }
            WM_TIMER if wp.0 == STATUS_TIMER_ID => {
                with_app(App::refresh_status);
                with_app(App::check_disk);
                LRESULT(0)
            }
            WM_TIMER if wp.0 == BUFFER_TIMER_ID => {
                with_app(App::push_buffer);
                LRESULT(0)
            }
            WM_TRAY_CMD => {
                // SAFETY: inviato da `Bridge::to_tray` con un `Box<TrayCmd>`.
                let cmd = unsafe { Box::from_raw(lp.0 as *mut TrayCmd) };
                match *cmd {
                    TrayCmd::Save => {
                        with_app(App::on_hotkey);
                    }
                    TrayCmd::TogglePause => {
                        with_app(App::toggle_pause);
                    }
                    TrayCmd::ConfigChanged => {
                        with_app(App::config_changed);
                    }
                    TrayCmd::GameListUpdated => {
                        with_app(|a| {
                            a.launcher.clear();
                            a.listed.clear();
                            a.ignored = None;
                        });
                    }
                    TrayCmd::Expiring(n) => {
                        let (title, sub) = crate::ui_logic::expiring_text(n);
                        with_app(|a| a.notice(Kind::Info, &title, &sub));
                    }
                    // SAFETY: nessuna precondizione.
                    TrayCmd::Quit => unsafe { PostQuitMessage(0) },
                }
                LRESULT(0)
            }
            WM_TIMER if wp.0 == FOLLOW_TIMER_ID => {
                with_app(App::follow_game);
                LRESULT(0)
            }
            WM_SETTINGCHANGE => {
                // Tema chiaro/scuro della barra cambiato: icona della tray adatta.
                with_app(|a| {
                    if let Some(t) = &mut a.tray {
                        t.refresh_theme();
                    }
                });
                // SAFETY: inoltro standard.
                unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
            }
            WM_TIMER if wp.0 == toast::TIMER_ID => {
                with_app(|a| {
                    if let Some(t) = &mut a.toast {
                        t.tick();
                    }
                });
                LRESULT(0)
            }
            _ => {
                let readd = msg != 0 && with_app(|a| msg == a.taskbar_created) == Some(true);
                if readd {
                    // Explorer è ripartito: l'icona va riaggiunta.
                    with_app(|a| {
                        if let Some(Err(e)) = a.tray.as_ref().map(Tray::add) {
                            log_msg(&format!("tray: {e:#}"));
                        }
                    });
                    return LRESULT(0);
                }
                // SAFETY: inoltro standard.
                unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
            }
        }
    }
}
