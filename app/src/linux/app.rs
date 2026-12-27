//! Controller di Clipping su Linux: motore, tasto, tray, avvisi e gioco da
//! seguire, come il thread della tray su Windows.
//!
//! La finestra (GPUI) gira in un processo a parte (`clipping --ui`) collegato
//! al socket di `ipc`: Wayland non sa nascondere una finestra, e chiudendola
//! tutta la memoria dell'interfaccia torna al sistema.

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Child;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use clipping_core::config::Config;
use clipping_core::naming::{
    DESKTOP, ProcessInfo, exe_key, from_launcher, is_game, resolve_game_with,
};
use clipping_media::NoHwEncoder;

use super::foreground;
use super::hotkey::Hotkey;
use super::ipc::{self, Cmd, Incoming};
use super::toast::{Kind, Toast};
use super::tray::{GameItems, MenuCmd, Tray};
use crate::bridge::{BufferStatus, TrayCmd, UiEvent};
use crate::disk::{self, DiskGuard};
use crate::engine::{Engine, SavedClip, default_save_root, spool_dir};
use crate::recover::Recovery;
use crate::ui_logic::expiring_text;
use crate::{log_msg, sound, toast};

const STATUS_EVERY: Duration = Duration::from_secs(5);
const FOLLOW_EVERY: Duration = Duration::from_secs(1);
const BUFFER_EVERY: Duration = Duration::from_millis(250);
/// Controllo "gioco a fuoco" (niri): stretto, così Win+Tab e simili finiscono
/// nella clip il meno possibile.
const HOLD_EVERY: Duration = Duration::from_millis(80);
/// Per quanto l'anello mostra il taglio arancio dopo una clip.
const JUST_SAVED: Duration = Duration::from_millis(1_500);
const MAX_SEEN_GAMES: usize = 100;
const LAST_PLAYED_EVERY_SECS: i64 = 600;
/// Ogni quanto si riscarica l'elenco dei giochi.
const GAME_LIST_EVERY: Duration = Duration::from_secs(7 * 24 * 3600);

/// Finestra X11 a fuoco con un gioco aperto in `/proc`: è il gioco solo se
/// copre lo schermo o se il titolo richiama il gioco (nome o exe). Così una
/// finestra X11 qualsiasi (client Steam) non viene presa per il gioco.
fn xwayland_window_is_game(covers: bool, title: &str, game: &ProcessInfo, name: &str) -> bool {
    if covers {
        return true;
    }
    let title = title.to_lowercase();
    if title.trim().is_empty() {
        return false;
    }
    let stem = game
        .exe_path
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let name = name.to_lowercase();
    (name.len() >= 3 && name != DESKTOP.to_lowercase() && title.contains(&name))
        || (stem.len() >= 3 && title.contains(&stem))
}

pub fn xdg(var: &str, fallback: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(fallback)))
        .unwrap_or_else(std::env::temp_dir)
}

/// `~/.local/share/clipping`: indice della libreria, token del portale.
pub fn app_data() -> PathBuf {
    xdg("XDG_DATA_HOME", ".local/share").join("clipping")
}

/// `~/.local/state/clipping`: log, miniature, icone, elenco giochi.
pub fn local_data() -> PathBuf {
    xdg("XDG_STATE_HOME", ".local/state").join("clipping")
}

/// `~/.config/clipping/config.toml`.
pub fn config_path() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config")
        .join("clipping")
        .join("config.toml")
}

/// Eseguibile da rilanciare: l'AppImage se c'è, altrimenti questo binario.
pub fn exe_path() -> PathBuf {
    std::env::var_os("APPIMAGE")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| PathBuf::from("clipping"))
}

pub fn log_path() -> Option<PathBuf> {
    Some(local_data().join("clipping.log"))
}

pub fn run() {
    let args: Vec<String> = std::env::args().collect();
    std::panic::set_hook(Box::new(|info| log_msg(&format!("panic: {info}"))));
    if args.iter().any(|a| a == "--ui") {
        super::ui_process::run();
        return;
    }
    if args.iter().any(|a| a == "--pulizia") {
        tidy();
        return;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "clipping            apre Clipping (o la sua finestra)\n\
             clipping --tray     avvia senza aprire la finestra\n\
             clipping --save     salva la clip (da legare a un tasto nel desktop)\n\
             clipping --pause    pausa / riprendi il buffer\n\
             clipping --pick-screen  scegli di nuovo schermo o finestra da registrare\n\
             clipping --quit     chiude Clipping"
        );
        return;
    }
    let cmd = Cmd::from_args(&args);
    // Dopo un aggiornamento la versione vecchia sta ancora uscendo: niente
    // comando, si aspetta che liberi il socket.
    let wait = args.iter().any(|a| a == crate::updater::UPDATED_ARG);
    // Già aperto: gli si passa il comando e si esce.
    if !wait && ipc::send(cmd) {
        return;
    }
    if matches!(
        cmd,
        Cmd::Save | Cmd::TogglePause | Cmd::PickScreen | Cmd::Quit
    ) {
        eprintln!("Clipping non è aperto.");
        std::process::exit(1);
    }
    let (tx, rx) = mpsc::channel::<Ev>();
    let mut tries = if wait { 120 } else { 1 };
    loop {
        let t = tx.clone();
        match ipc::listen(move |inc| {
            let _ = t.send(Ev::Ipc(inc));
        }) {
            Ok(()) => break,
            Err(e) => {
                tries -= 1;
                if tries == 0 {
                    eprintln!("Clipping: {e}");
                    return;
                }
                thread::sleep(Duration::from_millis(500));
            }
        }
    }
    log_msg(&format!(
        "Clipping {} (build {}) su Linux",
        crate::updater::version(),
        crate::updater::BUILD
    ));
    if crate::updater::on_startup() {
        log_msg("aggiornamento applicato, riavvio");
        ipc::cleanup();
        return;
    }
    // Priorità un po' più alta per cattura e codifica (se permesso).
    // SAFETY: nessuna precondizione.
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, -5) };
    let open_ui = !args.iter().any(|a| a == "--tray");
    if let Err(e) = controller(tx, rx, open_ui) {
        log_msg(&format!("avvio fallito: {e:#}"));
    }
    ipc::cleanup();
}

/// Quanto dopo l'avvio o una clip salvata parte la pulizia automatica.
const TIDY_SOON: Duration = Duration::from_secs(60);
/// Ogni quanto si ripete.
const TIDY_EVERY: Duration = Duration::from_secs(60 * 60);

/// `clipping --pulizia`: un giro di pulizia automatica, poi esce.
fn tidy() {
    let cfg = Config::load(&config_path());
    let root = cfg.save_root.clone().unwrap_or_else(default_save_root);
    let done = crate::library::tidy_once(
        &app_data().join("library.db"),
        local_data().join("thumbs"),
        &root,
    );
    let events = done.unwrap_or_else(|e| {
        log_msg(&format!("pulizia: {e:#}"));
        Vec::new()
    });
    for ev in events {
        let (kind, title, sub) = match ev {
            UiEvent::Expiring(n) => {
                let (title, sub) = expiring_text(n);
                (Kind::Info, title, sub)
            }
            UiEvent::Error(m) => {
                log_msg(&m);
                (Kind::Warning, "Libreria".into(), m)
            }
            _ => continue,
        };
        if cfg.notify
            && let Err(e) = Toast::new().and_then(|mut t| t.show(kind, &title, &sub))
        {
            log_msg(&format!("notifica: {e:#}"));
        }
    }
}

enum Ev {
    Ipc(Incoming),
    Menu(MenuCmd),
    Hotkey,
    /// Tasto (nome) rifiutato dal compositor.
    HotkeyRefused(String),
    Ui(TrayCmd),
    /// Collegamento della finestra chiuso (numero del collegamento).
    UiGone(u64),
    UpdateReady(u32),
    Saved(SaveDone),
    Engine(Box<Result<Engine>>),
}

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
    tx: Sender<Ev>,
    /// Finestra collegata (processo `--ui`): eventi in uscita.
    ui: Option<UnixStream>,
    /// Numero del collegamento attuale della finestra.
    ui_link: u64,
    /// Processo della finestra lanciato da noi, finché non esce.
    ui_child: Option<Child>,
    /// Processo della pulizia automatica (`--pulizia`) in corso.
    tidy_child: Option<Child>,
    /// Quando lanciarlo di nuovo.
    tidy_at: Instant,
    last_saved: Option<Instant>,
    /// Riavvii automatici dopo un errore.
    recovery: Recovery,
    /// Perché il buffer è fermo (errore, non pausa dell'utente).
    problem: Option<String>,
    /// Avviso audio già mostrato (vedi `EngineStatus::audio_note`).
    audio_note: Option<String>,
    disk: DiskGuard,
    cfg: Config,
    names: BTreeMap<String, String>,
    state: State,
    engine: Option<Arc<Engine>>,
    backend: String,
    no_hw_encoder: bool,
    /// Gioco registrato: id (finestra niri o pid) e nome.
    game_window: Option<(isize, String)>,
    skip_window: Option<isize>,
    game_exe: String,
    ignored: Option<(String, String)>,
    launcher: HashMap<PathBuf, bool>,
    listed: HashMap<PathBuf, Option<String>>,
    hotkey: Option<Hotkey>,
    tray: Option<Tray>,
    toast: Option<Toast>,
    quit: bool,
}

/// Registra il tasto. All'avvio un tasto già legato nel compositor è il bind
/// a mano (`F8` → `clipping --save`): funziona, quindi niente avviso.
fn start_hotkey(key: &str, tx: &Sender<Ev>, startup: bool) -> Hotkey {
    let (press, refused, name) = (tx.clone(), tx.clone(), key.to_string());
    Hotkey::start(
        key,
        move || {
            let _ = press.send(Ev::Hotkey);
        },
        move |already_bound| {
            if !(startup && already_bound) {
                let _ = refused.send(Ev::HotkeyRefused(name));
            }
        },
    )
}

fn controller(tx: Sender<Ev>, rx: mpsc::Receiver<Ev>, open_ui: bool) -> Result<()> {
    let (cfg, cfg_error) = Config::load_checked(&config_path());
    if let Some(e) = cfg_error {
        log_msg(&format!("config: {e}"));
    }
    log_audio_devices();
    let names = cfg.game_names.clone();

    // Elenco dei giochi di Discord, in background.
    let gtx = tx.clone();
    let _ = thread::Builder::new()
        .name("clipping-games".into())
        .spawn(move || {
            if refresh_game_list(&game_list_path()) {
                let _ = gtx.send(Ev::Ui(TrayCmd::GameListUpdated));
            }
        });
    let utx = tx.clone();
    crate::updater::start(move |ev| {
        // Solo `UpdateReady`: la finestra lo riceve se è aperta.
        if let UiEvent::UpdateReady(b) = ev {
            let _ = utx.send(Ev::UpdateReady(b));
        }
    });

    let (mtx, mrx) = mpsc::channel::<MenuCmd>();
    let fwd = tx.clone();
    let _ = thread::Builder::new()
        .name("clipping-tray-menu".into())
        .spawn(move || {
            for c in mrx {
                if fwd.send(Ev::Menu(c)).is_err() {
                    break;
                }
            }
        });
    let tray = Tray::new("Clipping · avvio del buffer…", mtx)
        .inspect_err(|e| log_msg(&format!("tray: {e:#}")))
        .ok();
    let toast = Toast::new()
        .inspect_err(|e| log_msg(&format!("notifica: {e:#}")))
        .ok();
    let hotkey = Some(start_hotkey(&cfg.hotkey, &tx, true));
    if foreground::niri() {
        log_msg("desktop: niri (finestra a fuoco dall'IPC)");
    }

    let mut app = App {
        tx: tx.clone(),
        ui: None,
        ui_link: 0,
        ui_child: None,
        tidy_child: None,
        tidy_at: Instant::now() + TIDY_SOON,
        last_saved: None,
        recovery: Recovery::default(),
        problem: None,
        audio_note: None,
        disk: DiskGuard::default(),
        cfg,
        names,
        state: State::Starting,
        engine: None,
        backend: String::new(),
        no_hw_encoder: false,
        game_window: None,
        skip_window: None,
        game_exe: String::new(),
        ignored: None,
        launcher: HashMap::new(),
        listed: HashMap::new(),
        hotkey,
        tray,
        toast,
        quit: false,
    };
    app.start_engine();
    if open_ui {
        app.open_ui();
    }
    drop(tx);

    let mut next_status = Instant::now() + STATUS_EVERY;
    let mut next_follow = Instant::now() + FOLLOW_EVERY;
    let mut next_buffer = Instant::now() + BUFFER_EVERY;
    let mut next_hold = Instant::now() + HOLD_EVERY;
    let niri = foreground::niri();
    while !app.quit {
        let now = Instant::now();
        // Controllo fuoco solo con niri e un gioco aperto: a riposo niente
        // risvegli ogni 80 ms.
        let holding = niri && app.game_window.is_some();
        let mut wake = next_status.min(next_follow).min(next_buffer);
        if holding {
            wake = wake.min(next_hold);
        }
        match rx.recv_timeout(wake.saturating_duration_since(now)) {
            Ok(ev) => app.handle(ev),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        let now = Instant::now();
        if now >= next_status {
            next_status = now + STATUS_EVERY;
            app.refresh_status();
            app.check_disk();
            app.reap_ui();
            app.tidy_tick();
        }
        if now >= next_follow {
            next_follow = now + FOLLOW_EVERY;
            app.follow_game();
        }
        if now >= next_buffer {
            next_buffer = now + BUFFER_EVERY;
            app.push_buffer();
        }
        if holding && now >= next_hold {
            next_hold = now + HOLD_EVERY;
            app.hold_if_unfocused();
        }
    }
    app.send_ui(UiEvent::Quit);
    // Lo stop aspetta i thread di cattura.
    drop(app.engine.take());
    // Socket e lock liberi subito: un nuovo avvio non aspetta noi.
    ipc::cleanup();
    // La finestra gira dall'AppImage montata da questo processo: si aspetta
    // che esca (upload in corso compresi) prima di smontarla.
    if let Some(mut child) = app.ui_child.take() {
        let until = Instant::now() + Duration::from_secs(30 * 60);
        while matches!(child.try_wait(), Ok(None)) && Instant::now() < until {
            thread::sleep(Duration::from_millis(200));
        }
    }
    if let Some(mut child) = app.tidy_child.take() {
        let _ = child.wait();
    }
    drop(app);
    Ok(())
}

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

fn game_list_path() -> PathBuf {
    local_data().join("giochi-discord.txt")
}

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
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            match clipping_core::fsutil::write_atomic(path, list.as_bytes()) {
                Ok(()) => {
                    log_msg(&format!(
                        "elenco giochi aggiornato: {} eseguibili",
                        list.lines().count()
                    ));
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

fn listed_name(
    cache: &mut HashMap<PathBuf, Option<String>>,
    exe: &std::path::Path,
) -> Option<String> {
    cache
        .entry(exe.to_path_buf())
        .or_insert_with(|| {
            std::fs::read_to_string(game_list_path())
                .ok()
                .and_then(|list| clipping_share::games::lookup(&list, exe))
        })
        .clone()
}

/// Icona del gioco per la libreria (una volta sola, in un thread). Minecraft
/// gira dentro Java: si tiene la sigla e si toglie un'icona già salvata.
fn save_icon(info: &ProcessInfo, game: &str) {
    if info.exe_path.as_os_str().is_empty() {
        return;
    }
    let out = clipping_core::index::icon_path(
        &local_data().join("icons"),
        &clipping_core::naming::sanitize_dir(game),
    );
    if info.product_name.as_deref() == Some("Minecraft") {
        let _ = std::fs::remove_file(&out);
        return;
    }
    if out.exists() {
        return;
    }
    let exe = info.exe_path.clone();
    let _ = thread::Builder::new()
        .name("clipping-icon".into())
        .spawn(move || {
            if let Err(e) = super::game_icon::save_game_icon(&exe, &out) {
                log_msg(&format!("icona di {}: {e:#}", exe.display()));
            }
        });
}

fn open_folder(dir: PathBuf) {
    if let Err(e) = std::fs::create_dir_all(&dir) {
        log_msg(&format!("creazione di {}: {e}", dir.display()));
    }
    super::shell_ops::open_file(&dir);
}

impl App {
    fn handle(&mut self, ev: Ev) {
        match ev {
            Ev::Ipc(Incoming::Cmd(c)) => match c {
                Cmd::Open => self.open_ui(),
                Cmd::Save => self.on_hotkey(),
                Cmd::TogglePause => self.toggle_pause(),
                Cmd::PickScreen => self.pick_screen(),
                Cmd::Quit => self.quit = true,
            },
            Ev::Ipc(Incoming::Ui(stream)) => self.ui_connected(stream),
            Ev::Hotkey => self.on_hotkey(),
            // Tasto cambiato di nuovo nel frattempo: avviso vecchio.
            Ev::HotkeyRefused(key) if key != self.cfg.hotkey => {}
            Ev::HotkeyRefused(key) => self.feedback_text(
                Kind::Error,
                &format!("Tasto {key} non disponibile"),
                "Già usato dal desktop o non permesso: scegline un altro",
            ),
            Ev::Menu(m) => match m {
                MenuCmd::Open => self.open_ui(),
                MenuCmd::TogglePause => self.toggle_pause(),
                MenuCmd::OpenFolder => open_folder(self.save_root()),
                MenuCmd::PickScreen => self.pick_screen(),
                MenuCmd::Exit => self.quit = true,
                MenuCmd::AddGame => self.add_ignored_game(),
                MenuCmd::BlockGame => self.block_current_game(),
            },
            Ev::Ui(c) => match c {
                TrayCmd::Save => self.on_hotkey(),
                TrayCmd::TogglePause => self.toggle_pause(),
                TrayCmd::ConfigChanged => self.config_changed(),
                TrayCmd::GameListUpdated => {
                    self.launcher.clear();
                    self.listed.clear();
                    self.ignored = None;
                }
                TrayCmd::Expiring(n) => {
                    let (title, sub) = expiring_text(n);
                    self.notice(Kind::Info, &title, &sub);
                }
                TrayCmd::Quit => self.quit = true,
            },
            Ev::UiGone(link) if link != self.ui_link => {}
            Ev::UiGone(_) => {
                self.ui = None;
                // Finestra chiusa: si restituisce la memoria usata per lei.
                super::memtrim::trim_for("finestra chiusa");
            }
            Ev::UpdateReady(b) => self.send_ui(UiEvent::UpdateReady(b)),
            Ev::Saved(done) => self.saved(done),
            Ev::Engine(r) => self.engine_started(*r),
        }
        self.refresh_tray();
    }

    /// Manda un evento alla finestra, se aperta.
    fn send_ui(&mut self, ev: UiEvent) {
        let Some(s) = &mut self.ui else { return };
        let Ok(mut line) = serde_json::to_string(&ev) else {
            return;
        };
        line.push('\n');
        if s.write_all(line.as_bytes()).is_err() {
            // Finestra bloccata o chiusa: si chiude il collegamento, così se
            // ne accorge anche lei (e ne apre uno nuovo, o esce).
            let _ = s.shutdown(std::net::Shutdown::Both);
            self.ui = None;
        }
    }

    fn ui_connected(&mut self, stream: UnixStream) {
        let Ok(reader) = stream.try_clone() else {
            return;
        };
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        if let Some(old) = self.ui.replace(stream) {
            let _ = old.shutdown(std::net::Shutdown::Both);
        }
        self.ui_link += 1;
        let link = self.ui_link;
        let tx = self.tx.clone();
        let _ = thread::Builder::new()
            .name("clipping-ui-link".into())
            .spawn(move || {
                for line in BufReader::new(reader).lines() {
                    let Ok(line) = line else { break };
                    if let Ok(cmd) = serde_json::from_str::<TrayCmd>(&line)
                        && tx.send(Ev::Ui(cmd)).is_err()
                    {
                        return;
                    }
                }
                let _ = tx.send(Ev::UiGone(link));
            });
        self.push_buffer();
        if let Some(b) = crate::updater::ready_build() {
            self.send_ui(UiEvent::UpdateReady(b));
        }
    }

    /// Apre la finestra: se c'è già la porta in primo piano, se no lancia
    /// il processo `--ui`.
    fn open_ui(&mut self) {
        if self.ui.is_some() {
            self.send_ui(UiEvent::Open);
            return;
        }
        self.reap_ui();
        if self.ui_child.is_some() {
            // Sta partendo: si collegherà da sola.
            return;
        }
        // Chi pulisce non sa cosa si apre nella finestra: si ferma prima. Se
        // era a metà, la prossima scansione rimette a posto l'indice.
        if let Some(mut c) = self.tidy_child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        // Stesso binario già montato (AppImage): niente secondo montaggio.
        let exe = std::env::current_exe().unwrap_or_else(|_| exe_path());
        match std::process::Command::new(exe).arg("--ui").spawn() {
            Ok(c) => self.ui_child = Some(c),
            Err(e) => log_msg(&format!("apertura finestra: {e}")),
        }
    }

    /// Raccoglie il processo della finestra uscito (niente zombie).
    fn reap_ui(&mut self) {
        if let Some(c) = &mut self.ui_child
            && !matches!(c.try_wait(), Ok(None))
        {
            self.ui_child = None;
        }
    }

    /// Pulizia automatica a finestra chiusa: la libreria vive nel processo
    /// della finestra, qui se ne lancia uno breve, e solo se è accesa.
    fn tidy_tick(&mut self) {
        if let Some(c) = &mut self.tidy_child {
            if matches!(c.try_wait(), Ok(None)) {
                return;
            }
            self.tidy_child = None;
        }
        if Instant::now() < self.tidy_at || self.ui.is_some() || self.ui_child.is_some() {
            return;
        }
        self.tidy_at = Instant::now() + TIDY_EVERY;
        if !clipping_core::index::cleanup_enabled(&app_data().join("library.db")) {
            return;
        }
        let exe = std::env::current_exe().unwrap_or_else(|_| exe_path());
        match std::process::Command::new(exe).arg("--pulizia").spawn() {
            Ok(c) => self.tidy_child = Some(c),
            Err(e) => log_msg(&format!("pulizia: {e}")),
        }
    }

    fn refresh_tray(&mut self) {
        let games = GameItems {
            add: self.ignored.as_ref().map(|(_, n)| n.clone()),
            block: self
                .game_window
                .as_ref()
                .filter(|_| !self.game_exe.is_empty())
                .map(|(_, n)| n.clone()),
        };
        let (paused, busy) = (self.state == State::Paused, self.state == State::Starting);
        if let Some(t) = &mut self.tray {
            t.set_state(paused, busy, games);
        }
    }

    fn start_engine(&mut self) {
        self.state = State::Starting;
        self.update_tip();
        let cfg = self.cfg.clone();
        let tx = self.tx.clone();
        let spawned = thread::Builder::new()
            .name("clipping-engine-start".into())
            .spawn(move || {
                let _ = tx.send(Ev::Engine(Box::new(Engine::start(&cfg))));
            });
        if let Err(e) = spawned {
            self.engine_started(Err(e.into()));
        }
    }

    fn stop_engine(&mut self) {
        if let Some(engine) = self.engine.take() {
            let _ = thread::Builder::new()
                .name("clipping-engine-stop".into())
                .spawn(move || {
                    drop(engine);
                    // Buffer in pausa: la RAM del buffer torna al sistema.
                    super::memtrim::trim_for("buffer in pausa");
                });
        }
    }

    fn engine_started(&mut self, result: Result<Engine>) {
        match result {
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
                // L'avvio (portale, encoder, PipeWire, elenco giochi) lascia
                // heap libero: dopo qualche secondo torna al sistema.
                let _ = thread::Builder::new()
                    .name("clipping-trim-avvio".into())
                    .spawn(|| {
                        thread::sleep(Duration::from_secs(25));
                        super::memtrim::trim_for("dopo l'avvio del buffer");
                    });
                self.backend = st.backend;
                self.no_hw_encoder = false;
                self.problem = None;
                self.recovery.started(Instant::now());
                self.engine = Some(Arc::new(engine));
                self.state = State::Running;
                self.game_window = None;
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
                let cancelled = e.is::<clipping_capture::PickCancelled>();
                if cancelled {
                    // Richiederlo da soli sarebbe una finestra a sorpresa:
                    // si riparte dalla tray.
                    self.recovery.reset();
                    self.problem = None;
                    self.feedback_text(Kind::Error, "Buffer non avviato", &reason);
                } else {
                    // Al primo errore si avvisa, poi si riprova in silenzio.
                    let first = self.recovery.failed(Instant::now());
                    self.problem = Some(reason.clone());
                    if first {
                        self.feedback_text(Kind::Error, "Buffer non avviato", &reason);
                    }
                }
                self.push_buffer();
            }
        }
        self.update_tip();
    }

    /// Dimentica lo schermo scelto nel portale: al riavvio del buffer il
    /// desktop chiede di nuovo cosa registrare.
    fn pick_screen(&mut self) {
        log_msg("sorgente del portale dimenticata: nuova scelta");
        clipping_capture::forget_source(&crate::engine::portal_token_file());
        if self.state == State::Starting {
            return;
        }
        self.stop_engine();
        self.game_window = None;
        self.start_engine();
    }

    fn toggle_pause(&mut self) {
        self.recovery.reset();
        self.problem = None;
        match self.state {
            State::Running => {
                self.stop_engine();
                self.game_window = None;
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
                "Clipping · buffer di {} attivo · {}",
                toast::format_duration(self.cfg.buffer_secs).replace("Ultimo minuto", "1 min"),
                match &self.game_window {
                    Some((_, game)) => format!("registra {game}"),
                    None => "in attesa di un gioco".to_string(),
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

    /// Gioco aperto ma un'altra finestra a fuoco (Win+Tab, overview): con la
    /// cattura dello schermo intero si registrerebbe il desktop, quindi i
    /// frame si sospendono. Ogni [`HOLD_EVERY`], solo con niri.
    fn hold_if_unfocused(&mut self) {
        let (Some(engine), Some((gid, _))) = (&self.engine, &self.game_window) else {
            return;
        };
        if foreground::niri() {
            let away =
                foreground::niri_focused_id() != Some(*gid) || foreground::niri_overview_open();
            engine.hold_frames(away);
        }
    }

    /// Come su Windows: registra solo mentre c'è un gioco. Con niri il gioco
    /// è la finestra a fuoco (a schermo pieno, o un gioco noto); altrove il
    /// primo processo di gioco aperto.
    fn follow_game(&mut self) {
        let Some(engine) = self.engine.clone() else {
            self.game_window = None;
            return;
        };
        if let Some((h, name)) = &self.game_window
            && (engine.followed_window() != Some(*h) || !foreground::alive(*h))
        {
            if self.skip_window != Some(*h) {
                log_msg(&format!("{name} chiuso: registrazione ferma"));
            }
            self.skip_window = Some(*h);
            self.game_window = None;
            engine.follow_window(None);
            // Buffer svuotato: glibc altrimenti tiene la memoria liberata.
            super::memtrim::trim_for("gioco chiuso");
            self.update_tip();
        }
        let niri = foreground::niri();
        // Senza niri il gioco resta finché il processo c'è.
        if !niri && self.game_window.is_some() {
            return;
        }
        let mut scan_games = || {
            let names = &self.names;
            let blocked = &self.cfg.blocked_apps;
            let listed = &mut self.listed;
            let cache = &mut self.launcher;
            foreground::scan(|info| {
                is_game(info, names, blocked, true, |p| {
                    *cache.entry(p.to_path_buf()).or_insert_with(|| {
                        from_launcher(p, |f| f.exists()) || listed_name(listed, p).is_some()
                    })
                })
            })
        };
        let focus = if niri {
            match foreground::focused() {
                // Finestra X11 (Proton, giochi vecchi): niri vede solo il pid
                // di xwayland-satellite. Il gioco si cerca in /proc, la
                // finestra resta quella a fuoco.
                Some(f) if foreground::is_xwayland(&f.info) => {
                    // Un gioco già seguito non passa mai a un'altra finestra
                    // X11 (Steam, launcher): buffer intatto, il fermo frame
                    // copre l'alt-tab.
                    if self.game_window.as_ref().is_some_and(|(h, _)| *h != f.id) {
                        return;
                    }
                    let title = f.info.window_title.clone();
                    let names = &self.names;
                    scan_games()
                        .filter(|g| {
                            let game = resolve_game_with(Some(&g.info), names, |_| None);
                            xwayland_window_is_game(f.covers, &title, &g.info, &game)
                        })
                        .map(|g| foreground::Focus {
                            id: f.id,
                            info: g.info,
                            covers: f.covers,
                        })
                }
                other => other,
            }
        } else {
            scan_games()
        };
        let Some(focus) = focus else { return };
        let id = focus.id;
        if self.game_window.as_ref().is_some_and(|(h, _)| *h == id) {
            return;
        }
        let info = focus.info;
        let listed = &mut self.listed;
        let game = resolve_game_with(Some(&info), &self.names, |p| listed_name(listed, p));
        let covers = focus.covers;
        let cache = &mut self.launcher;
        let ok = is_game(&info, &self.names, &self.cfg.blocked_apps, covers, |p| {
            *cache.entry(p.to_path_buf()).or_insert_with(|| {
                from_launcher(p, |f| f.exists()) || listed_name(listed, p).is_some()
            })
        });
        let key = exe_key(&info.exe_path);
        if !ok {
            if covers
                && game != DESKTOP
                && !key.is_empty()
                && !self.cfg.blocked_apps.contains(&key)
                && self.ignored.as_ref().is_none_or(|(k, _)| *k != key)
            {
                log_msg(&format!(
                    "{game} ({key}) a schermo pieno: non è un gioco noto, ignorato"
                ));
                self.ignored = Some((key, game));
                self.refresh_tray();
            }
            return;
        }
        if self.ignored.as_ref().is_some_and(|(k, _)| *k == key) {
            self.ignored = None;
        }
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
        let game = self.cfg.renamed.get(&key).cloned().unwrap_or(game);
        if self.skip_window != Some(id) {
            log_msg(&format!("registrazione di {game}"));
        }
        save_icon(&info, &game);
        if niri {
            foreground::niri_cast_window(id);
        }
        engine.follow_window(Some(id));
        self.game_exe = key;
        self.game_window = Some((id, game));
        self.update_tip();
        self.refresh_tray();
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
        let game = match &self.game_window {
            Some((_, name)) => name.clone(),
            None => {
                let info = if foreground::niri() {
                    foreground::focused().map(|f| f.info)
                } else {
                    None
                };
                let listed = &mut self.listed;
                let game =
                    resolve_game_with(info.as_ref(), &self.names, |p| listed_name(listed, p));
                info.and_then(|i| self.cfg.renamed.get(&exe_key(&i.exe_path)).cloned())
                    .unwrap_or(game)
            }
        };
        let tx = self.tx.clone();
        let (clips, spool) = self.disk_dirs();
        let spawned = thread::Builder::new()
            .name("clipping-save-request".into())
            .spawn(move || {
                let result = engine.save_clip(&game);
                let free = disk::measure(&clips, spool.as_deref());
                let _ = tx.send(Ev::Saved(SaveDone { game, result, free }));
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
                // La finestra (se aperta) la aggiunge alla libreria; se no
                // la trova alla prossima apertura.
                self.send_ui(UiEvent::ClipSaved(clip.path.clone()));
                self.tidy_at = self.tidy_at.min(Instant::now() + TIDY_SOON);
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
            && let Err(e) = toast.show(kind, title, subtitle)
        {
            log_msg(&format!("notifica: {e:#}"));
        }
    }

    fn push_buffer(&mut self) {
        if self.ui.is_none() {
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
        self.send_ui(UiEvent::Buffer(st));
    }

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
        if let Some((_, name)) = &mut self.game_window
            && let Some(n) = self
                .cfg
                .renamed
                .get(&self.game_exe)
                .or_else(|| self.cfg.seen_games.get(&self.game_exe))
        {
            *name = n.clone();
        }
        if self.game_window.is_some() && self.cfg.blocked_apps.contains(&self.game_exe) {
            if let Some(engine) = &self.engine {
                engine.follow_window(None);
                super::memtrim::trim_for("gioco bloccato");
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
            // Nuova scorciatoia (con il portale il desktop può tenere quella
            // scelta dall'utente nelle sue impostazioni).
            drop(self.hotkey.take());
            self.hotkey = Some(start_hotkey(&self.cfg.hotkey, &self.tx, false));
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

    fn edit_game_lists(&mut self, f: impl FnOnce(&mut Config)) {
        let path = config_path();
        let (mut cfg, err) = Config::load_checked(&path);
        if let Some(e) = err {
            log_msg(&format!("config: {e}"));
            return;
        }
        f(&mut cfg);
        if let Some(d) = path.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if let Err(e) = cfg.normalized().save(&path) {
            log_msg(&format!("config: salvataggio: {e}"));
            return;
        }
        self.config_changed();
        self.send_ui(UiEvent::GamesChanged);
    }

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

    fn save_root(&self) -> PathBuf {
        self.cfg.save_root.clone().unwrap_or_else(default_save_root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_follow_xdg() {
        // Solo forma: niente variabili d'ambiente cambiate nei test.
        assert!(config_path().ends_with("clipping/config.toml"));
        assert!(app_data().ends_with("clipping"));
    }

    #[test]
    fn xwayland_window_needs_cover_or_title() {
        let game = ProcessInfo {
            exe_path: PathBuf::from("/games/Cyberpunk2077.exe"),
            product_name: None,
            window_title: String::new(),
        };
        let name = "Cyberpunk 2077";
        // Schermo pieno: è il gioco.
        assert!(xwayland_window_is_game(true, "", &game, name));
        // In finestra: solo se il titolo richiama il gioco.
        assert!(xwayland_window_is_game(
            false,
            "Cyberpunk 2077 (C) 2020",
            &game,
            name
        ));
        assert!(xwayland_window_is_game(false, "cyberpunk2077", &game, name));
        // Client Steam o titolo vuoto: no.
        assert!(!xwayland_window_is_game(false, "Steam", &game, name));
        assert!(!xwayland_window_is_game(false, "", &game, name));
    }
}
