//! Aggiornamenti automatici: controlla il server all'avvio, ogni 6 ore e
//! all'apertura della finestra (al massimo ogni 10 minuti),
//! scarica e verifica (firma Ed25519 + SHA-256) in background, poi la UI
//! propone "Riavvia". Se l'utente non riavvia, l'aggiornamento si applica al
//! prossimo avvio.
//!
//! Linux: stesso manifest firmato (canali `latest-linux*`), lo zip contiene
//! `Clipping.AppImage` che prende il posto dell'AppImage in uso. La finestra
//! è un processo a parte: lo stato "pronto" si legge dal disco.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use clipping_core::config::Config;
use clipping_share::update;

use crate::bridge::UiEvent;

/// Numero di build della CI; 0 = build locale, che non si aggiorna.
pub const BUILD: u32 = parse_build(option_env!("CLIPPING_BUILD"));
/// Versione da mostrare: serie (da version.txt) e build dall'inizio della
/// serie, es. build 92 con serie "0.5" partita dalla 90 → "0.5.2". Gli
/// aggiornamenti confrontano sempre `BUILD`.
pub fn version() -> String {
    version_of(
        BUILD,
        env!("CLIPPING_SERIES"),
        env!("CLIPPING_SERIES_BASE").parse().unwrap_or(0),
    )
}

fn version_of(build: u32, series: &str, base: u32) -> String {
    match build {
        0 => format!("{series} (locale)"),
        b => format!("{series}.{}", b.saturating_sub(base)),
    }
}

/// Cartella (Release GitHub) con `latest.json`, la firma e gli zip. Arriva dalla
/// CI (variabile UPDATE_URL del repo).
const URL: Option<&str> = option_env!("CLIPPING_UPDATE_URL");
/// Chiave pubblica Ed25519 (hex) che firma i manifest. Arriva dalla CI
/// (variabile UPDATE_PUBLIC_KEY del repo); la privata sta solo nei segreti.
const KEY: Option<[u8; 32]> = parse_key(option_env!("CLIPPING_UPDATE_KEY"));
/// Chiave che prenderà il posto di `KEY` (variabile UPDATE_NEXT_PUBLIC_KEY,
/// vuota di solito): una build ponte accetta entrambe, così chi la installa
/// riceve anche gli aggiornamenti firmati con la nuova. Se è scritta male la
/// compilazione si ferma: una build ponte senza chiave nuova non serve.
const NEXT_KEY: Option<[u8; 32]> = match option_env!("CLIPPING_UPDATE_KEY_NEXT") {
    Some(s) if !s.is_empty() => {
        let k = parse_key(Some(s));
        assert!(
            k.is_some(),
            "CLIPPING_UPDATE_KEY_NEXT: servono 64 caratteri hex"
        );
        k
    }
    _ => None,
};
/// Numero di build in chiaro nell'exe: prima di pubblicare una build compilata
/// fuori da GitHub, la CI lo confronta con quello del manifest.
const BUILD_MARK: &str = concat!("clipping-build=", env!("CLIPPING_BUILD_TEXT"), ";");
const EVERY: Duration = Duration::from_secs(6 * 3600);
const FIRST_DELAY: Duration = Duration::from_secs(30);
/// Argomento del processo nuovo: aspetta che il vecchio esca.
pub const UPDATED_ARG: &str = "--updated";

const fn parse_build(s: Option<&str>) -> u32 {
    let Some(s) = s else { return 0 };
    let b = s.as_bytes();
    let mut i = 0;
    let mut n: u32 = 0;
    while i < b.len() {
        if !b[i].is_ascii_digit() {
            return 0;
        }
        n = n * 10 + (b[i] - b'0') as u32;
        i += 1;
    }
    n
}

const fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

const fn parse_key(s: Option<&str>) -> Option<[u8; 32]> {
    let Some(s) = s else { return None };
    let b = s.as_bytes();
    if b.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        let (Some(h), Some(l)) = (hex_digit(b[i * 2]), hex_digit(b[i * 2 + 1])) else {
            return None;
        };
        out[i] = h * 16 + l;
        i += 1;
    }
    Some(out)
}

/// Build scaricata e pronta da applicare.
static READY: Mutex<Option<(u32, PathBuf)>> = Mutex::new(None);
static READY_BUILD: AtomicU32 = AtomicU32::new(0);
/// File già sostituiti e versione nuova avviata: questo processo sta uscendo.
static APPLIED: AtomicBool = AtomicBool::new(false);

fn work_dir() -> PathBuf {
    crate::app::local_data().join("update")
}

#[cfg(windows)]
fn install_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()?
        .parent()
        .map(Path::to_path_buf)
}

/// Elenco dei file sostituiti, i cui `*.old` si cancellano al prossimo avvio.
/// Fuori da `update/`, che si svuota dopo l'applicazione.
fn old_list() -> PathBuf {
    crate::app::local_data().join("update-old.txt")
}

/// File che dice quale build c'è in `update/staged`.
fn marker() -> PathBuf {
    work_dir().join("staged.build")
}

/// Linux: l'AppImage in uso (va sostituita); `None` fuori da un'AppImage.
#[cfg(not(windows))]
fn install_dir() -> Option<PathBuf> {
    std::env::var_os("APPIMAGE")
        .map(PathBuf::from)
        .filter(|p| p.is_file())
}

/// Canali del manifest: (stabile, beta).
#[cfg(windows)]
const CHANNELS: (&str, &str) = (update::STABLE, update::BETA);
#[cfg(not(windows))]
const CHANNELS: (&str, &str) = ("latest-linux", "latest-linux-beta");

/// All'avvio: cancella i file `*.old` e, se c'è un aggiornamento già
/// scaricato e più nuovo, lo applica e riavvia. Vero = il processo deve uscire.
pub fn on_startup() -> bool {
    let Some(install) = install_dir() else {
        return false;
    };
    // Solo i file che l'ultimo aggiornamento ha sostituito (elenco salvato).
    if let Ok(text) = std::fs::read_to_string(old_list()) {
        let list: Vec<PathBuf> = text
            .lines()
            .filter(|l| !l.is_empty())
            .map(PathBuf::from)
            .collect();
        update::cleanup_old(&install, &list);
        #[cfg(windows)]
        update::remove_obsolete(&install);
        let _ = std::fs::remove_file(old_list());
    }
    let staged = work_dir().join("staged");
    let build: u32 = std::fs::read_to_string(marker())
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    if !installable(build, BUILD) || !staged.is_dir() {
        return false;
    }
    match apply_and_relaunch(&staged, &install) {
        Ok(()) => true,
        Err(e) => {
            crate::log_msg(&format!("aggiornamento all'avvio non riuscito: {e}"));
            let _ = std::fs::remove_dir_all(work_dir());
            false
        }
    }
}

/// Vero se la build scaricata va installata su quella in uso (mai sulle
/// build locali, numero 0).
fn installable(staged: u32, current: u32) -> bool {
    current != 0 && staged > current
}

#[cfg(windows)]
fn apply_and_relaunch(staged: &Path, install: &Path) -> Result<(), String> {
    let replaced = update::apply(staged, install).map_err(|e| e.to_string())?;
    let list: Vec<String> = replaced.iter().map(|p| p.display().to_string()).collect();
    let _ = std::fs::write(old_list(), list.join("\n"));
    let _ = std::fs::remove_dir_all(work_dir());
    let exe = install.join("clipping.exe");
    std::process::Command::new(exe)
        .arg(UPDATED_ARG)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Linux: `staged/Clipping.AppImage` prende il posto di `appimage` (copia
/// accanto e rinomina: l'AppImage in uso resta valida finché gira), poi parte
/// la versione nuova, che aspetta l'uscita di questa.
#[cfg(not(windows))]
fn apply_and_relaunch(staged: &Path, appimage: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let new = staged.join("Clipping.AppImage");
    if !new.is_file() {
        return Err("Clipping.AppImage mancante nell'aggiornamento".into());
    }
    let tmp = appimage.with_extension("AppImage.new");
    std::fs::copy(&new, &tmp).map_err(|e| format!("copia: {e}"))?;
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, appimage).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("sostituzione: {e}")
    })?;
    let _ = std::fs::remove_dir_all(work_dir());
    std::process::Command::new(appimage)
        .arg(UPDATED_ARG)
        // Avvio in tray (accesso) resta in tray anche dopo l'aggiornamento.
        .args(std::env::args().filter(|a| a == "--tray"))
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Build e cartella pronte: in memoria, o (Linux, processo della finestra)
/// dal disco.
fn ready() -> Option<(u32, PathBuf)> {
    if let Some(r) = READY.lock().ok().and_then(|r| r.clone()) {
        return Some(r);
    }
    #[cfg(not(windows))]
    {
        let staged = work_dir().join("staged");
        let build: u32 = std::fs::read_to_string(marker())
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        if installable(build, BUILD) && staged.is_dir() {
            return Some((build, staged));
        }
    }
    None
}

/// Applica l'aggiornamento pronto e avvia la nuova versione. Il chiamante
/// poi chiude l'app. Un secondo clic mentre l'app si chiude non rifà niente:
/// la cartella dell'aggiornamento non c'è più e darebbe "os error 3".
pub fn apply_ready() -> Result<(), String> {
    if APPLIED.load(Ordering::Acquire) {
        return Ok(());
    }
    let (_, staged) = ready().ok_or("nessun aggiornamento pronto")?;
    let install = install_dir().ok_or("cartella dell'app sconosciuta")?;
    apply_and_relaunch(&staged, &install)?;
    APPLIED.store(true, Ordering::Release);
    Ok(())
}

/// Build pronta da installare, se c'è.
pub fn ready_build() -> Option<u32> {
    if APPLIED.load(Ordering::Acquire) {
        return None;
    }
    match READY_BUILD.load(Ordering::Acquire) {
        0 if cfg!(windows) => None,
        0 => ready().map(|(b, _)| b),
        n => Some(n),
    }
}

type Notify = Box<dyn Fn(UiEvent) + Send + Sync>;

/// Server, chiave e avviso alla UI, fissati da [`start`].
static CHECKER: OnceLock<(&'static str, Vec<[u8; 32]>, Notify)> = OnceLock::new();
/// Ultimo controllo (anche quelli all'apertura della finestra).
static LAST_CHECK: Mutex<Option<Instant>> = Mutex::new(None);

/// Controlla adesso, in un thread breve, se dall'ultimo controllo sono
/// passati almeno 10 minuti. Usato all'apertura della finestra.
pub fn check_now() {
    if CHECKER.get().is_none() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("clipping-update-now".into())
        .spawn(|| try_check(false));
}

/// Controllo condiviso: `force` = ciclo delle 6 ore (ignora l'intervallo).
fn try_check(force: bool) {
    if APPLIED.load(Ordering::Acquire) {
        return;
    }
    let Some((url, keys, notify)) = CHECKER.get() else {
        return;
    };
    {
        let Ok(mut last) = LAST_CHECK.lock() else {
            return;
        };
        let now = Instant::now();
        if !force && !crate::ui_logic::should_check(*last, now) {
            return;
        }
        *last = Some(now);
    }
    if Config::load(&crate::app::config_path()).auto_update && ready_build().is_none() {
        check_once(url, keys, notify);
    }
}

/// Thread che controlla gli aggiornamenti finché l'app è aperta.
pub fn start(notify: impl Fn(UiEvent) + Send + Sync + 'static) {
    if BUILD == 0 {
        crate::log_msg("aggiornamenti: build locale, controllo spento");
        return;
    }
    let (Some(url), Some(key)) = (URL.filter(|u| !u.is_empty()), KEY) else {
        crate::log_msg(
            "aggiornamenti: server o chiave non impostati nella build, controllo spento",
        );
        return;
    };
    // Linux fuori da un'AppImage = pacchetto (pacman): aggiorna il sistema.
    #[cfg(not(windows))]
    if install_dir().is_none() {
        crate::log_msg("aggiornamenti: installata come pacchetto, li fa il gestore pacchetti");
        return;
    }
    let keys: Vec<_> = std::iter::once(key).chain(NEXT_KEY).collect();
    let _ = CHECKER.set((url, keys, Box::new(notify)));
    let _ = std::thread::Builder::new()
        .name("clipping-update".into())
        .spawn(move || {
            crate::log_msg(&format!("aggiornamenti attivi ({BUILD_MARK})"));
            std::thread::sleep(FIRST_DELAY);
            loop {
                try_check(true);
                std::thread::sleep(EVERY);
            }
        });
}

/// Linux: prima i soli pezzi cambiati dell'AppImage (zsync), se non va lo
/// zip intero. Windows: lo zip.
fn download(rel: &update::Release) -> Result<PathBuf, String> {
    #[cfg(not(windows))]
    if let Some(seed) = install_dir() {
        match update::download_delta(rel, &seed, &work_dir()) {
            Ok((staged, got)) => {
                crate::log_msg(&format!(
                    "aggiornamenti: scaricati solo {} KB (zsync)",
                    got / 1024
                ));
                return Ok(staged);
            }
            Err(e) => crate::log_msg(&format!(
                "aggiornamenti: zsync non riuscito ({e}), scarico tutto"
            )),
        }
    }
    update::download(rel, &work_dir())
}

fn check_once(url: &str, keys: &[[u8; 32]], notify: &Notify) {
    let channel = if Config::load(&crate::app::config_path()).beta_updates {
        CHANNELS.1
    } else {
        CHANNELS.0
    };
    let rel = match update::latest(url, channel, keys, BUILD) {
        Ok(Some(r)) => r,
        Ok(None) => return,
        Err(e) => {
            crate::log_msg(&format!("aggiornamenti: controllo non riuscito: {e}"));
            return;
        }
    };
    crate::log_msg(&format!("aggiornamenti: scarico la build {}", rel.build));
    match download(&rel) {
        Ok(staged) => {
            let _ = std::fs::write(marker(), rel.build.to_string());
            if let Ok(mut r) = READY.lock() {
                *r = Some((rel.build, staged));
            }
            READY_BUILD.store(rel.build, Ordering::Release);
            notify(UiEvent::UpdateReady(rel.build));
        }
        Err(e) => crate::log_msg(&format!("aggiornamenti: download non riuscito: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_counts_builds_from_series_start() {
        assert_eq!(version_of(92, "0.5", 90), "0.5.2");
        assert_eq!(version_of(90, "0.5", 90), "0.5.0");
        assert_eq!(version_of(0, "0.5", 90), "0.5 (locale)");
    }

    #[test]
    fn build_number_from_env() {
        assert_eq!(parse_build(None), 0);
        assert_eq!(parse_build(Some("57")), 57);
        assert_eq!(parse_build(Some("5x")), 0);
    }

    #[test]
    fn public_key_from_env() {
        let hex = "e686737bb709e1c3580cd4537e75975c9368912c13f026e11f867e2ae2bf7344";
        let k = parse_key(Some(hex)).unwrap();
        assert_eq!(k[0], 0xe6);
        assert_eq!(k[31], 0x44);
        assert_eq!(parse_key(Some(&hex.to_uppercase())), Some(k));
        assert_eq!(parse_key(None), None);
        assert_eq!(parse_key(Some("abc")), None);
        assert_eq!(parse_key(Some(&hex.replace('e', "g"))), None);
    }

    #[test]
    fn local_builds_never_install() {
        assert!(!installable(10, 0));
        assert!(!installable(10, 10));
        assert!(installable(11, 10));
    }
}
