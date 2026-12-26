//! Istanza unica e comandi da terminale su Linux: socket Unix in
//! `$XDG_RUNTIME_DIR/clipping.sock`. `clipping --save` salva la clip (da
//! legare a F8 nel compositor, es. niri), `clipping` apre la finestra.

use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cmd {
    Open,
    Save,
    TogglePause,
    /// Dimentica lo schermo scelto nel portale e lo richiede.
    PickScreen,
    Quit,
}

impl Cmd {
    fn word(self) -> &'static str {
        match self {
            Cmd::Open => "open",
            Cmd::Save => "save",
            Cmd::TogglePause => "pause",
            Cmd::PickScreen => "screen",
            Cmd::Quit => "quit",
        }
    }

    fn parse(s: &str) -> Option<Cmd> {
        Some(match s.trim() {
            "open" => Cmd::Open,
            "save" => Cmd::Save,
            "pause" => Cmd::TogglePause,
            "screen" => Cmd::PickScreen,
            "quit" => Cmd::Quit,
            _ => return None,
        })
    }

    /// Comando dagli argomenti (`--save`, `--pause`, `--quit`; altrimenti apri).
    pub fn from_args(args: &[String]) -> Cmd {
        if args.iter().any(|a| a == "--save") {
            Cmd::Save
        } else if args.iter().any(|a| a == "--pause") {
            Cmd::TogglePause
        } else if args.iter().any(|a| a == "--pick-screen") {
            Cmd::PickScreen
        } else if args.iter().any(|a| a == "--quit") {
            Cmd::Quit
        } else {
            Cmd::Open
        }
    }
}

fn runtime_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        // Senza XDG_RUNTIME_DIR: /tmp, ma un nome per utente.
        .unwrap_or_else(|| {
            // SAFETY: nessuna precondizione.
            std::env::temp_dir().join(format!("clipping-{}", unsafe { libc::getuid() }))
        })
}

pub fn socket_path() -> PathBuf {
    runtime_dir().join("clipping.sock")
}

/// Lock dell'istanza unica: tenuto aperto finché il processo vive.
fn take_lock() -> std::io::Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let dir = runtime_dir();
    std::fs::create_dir_all(&dir)?;
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    let f = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(dir.join("clipping.lock"))?;
    // SAFETY: fd valido per la durata della chiamata.
    if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            "Clipping è già aperto",
        ));
    }
    Ok(f)
}

/// Manda `cmd` all'istanza già aperta. Vero se c'era.
pub fn send(cmd: Cmd) -> bool {
    let Ok(mut s) = UnixStream::connect(socket_path()) else {
        return false;
    };
    let _ = s.set_write_timeout(Some(Duration::from_secs(1)));
    s.write_all(format!("{}\n", cmd.word()).as_bytes()).is_ok()
}

/// Cosa arriva sul socket: un comando, o la finestra (processo `--ui`) che
/// resta collegata per eventi e comandi.
pub enum Incoming {
    Cmd(Cmd),
    Ui(UnixStream),
}

/// Prima riga di una connessione, letta un byte alla volta: dopo la riga
/// `ui` lo stream passa intero al controller.
fn first_line(s: &mut UnixStream) -> Option<String> {
    let mut out = Vec::new();
    let mut b = [0u8; 1];
    while out.len() < 64 {
        match s.read(&mut b) {
            Ok(1) if b[0] == b'\n' => return String::from_utf8(out).ok(),
            Ok(1) => out.push(b[0]),
            _ => return None,
        }
    }
    None
}

/// Prende il socket (questa è l'istanza unica) e passa le connessioni a
/// `on_conn`. `Err` = un'altra istanza risponde già.
pub fn listen(on_conn: impl Fn(Incoming) + Send + 'static) -> std::io::Result<()> {
    // Prima il lock: due avvii insieme non possono prendersi il socket a
    // vicenda (resta preso fino all'uscita del processo).
    if LOCK.get().is_none() {
        let _ = LOCK.set(take_lock()?);
    }
    let path = socket_path();
    // Socket rimasto da un'uscita brusca.
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    thread::Builder::new()
        .name("clipping-ipc".into())
        .spawn(move || {
            for mut conn in listener.incoming().flatten() {
                let _ = conn.set_read_timeout(Some(Duration::from_secs(1)));
                match first_line(&mut conn).as_deref().map(str::trim) {
                    Some("ui") => {
                        let _ = conn.set_read_timeout(None);
                        on_conn(Incoming::Ui(conn));
                    }
                    Some(l) => {
                        if let Some(cmd) = Cmd::parse(l) {
                            on_conn(Incoming::Cmd(cmd));
                        }
                    }
                    None => {}
                }
            }
        })?;
    Ok(())
}

/// Lato finestra: si collega al controller come `ui`.
pub fn connect_ui() -> std::io::Result<UnixStream> {
    let mut s = UnixStream::connect(socket_path())?;
    s.write_all(b"ui\n")?;
    Ok(s)
}

/// Lock dell'istanza unica preso da `listen`.
static LOCK: std::sync::OnceLock<std::fs::File> = std::sync::OnceLock::new();

/// Toglie socket e lock all'uscita: una nuova istanza può partire anche se
/// questa sta ancora aspettando la finestra.
pub fn cleanup() {
    let _ = std::fs::remove_file(socket_path());
    if let Some(f) = LOCK.get() {
        use std::os::fd::AsRawFd;
        // SAFETY: fd valido finché il processo vive.
        unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_UN) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args() {
        let a = |v: &[&str]| Cmd::from_args(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(a(&["clipping"]), Cmd::Open);
        assert_eq!(a(&["clipping", "--save"]), Cmd::Save);
        assert_eq!(a(&["clipping", "--tray"]), Cmd::Open);
        for c in [
            Cmd::Open,
            Cmd::Save,
            Cmd::TogglePause,
            Cmd::PickScreen,
            Cmd::Quit,
        ] {
            assert_eq!(Cmd::parse(c.word()), Some(c));
        }
    }
}
