//! Azioni del desktop su Linux: aprire una clip, mostrarla nel file manager.

use std::path::Path;
use std::process::{Command, Stdio};

use crate::log_msg;

/// Lancia un programma senza aspettarlo (il figlio viene raccolto da un thread).
fn spawn(cmd: &mut Command) -> std::io::Result<()> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let _ = std::thread::Builder::new()
        .name("clipping-open".into())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

/// Apre il file col programma predefinito.
pub fn open_file(path: &Path) {
    if let Err(e) = spawn(Command::new("xdg-open").arg(path)) {
        log_msg(&format!("apertura di {}: {e}", path.display()));
    }
}

/// `file://` con i caratteri speciali codificati.
fn file_uri(path: &Path) -> String {
    let mut out = String::from("file://");
    for b in path.to_string_lossy().bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Mostra la clip nel file manager (selezionata, se lo supporta).
pub fn reveal(path: &Path) {
    let uri = file_uri(path);
    let shown = zbus::blocking::Connection::session()
        .and_then(|c| {
            c.call_method(
                Some("org.freedesktop.FileManager1"),
                "/org/freedesktop/FileManager1",
                Some("org.freedesktop.FileManager1"),
                "ShowItems",
                &(vec![uri.as_str()], ""),
            )
        })
        .is_ok();
    if !shown {
        let dir = path.parent().unwrap_or(path);
        if let Err(e) = spawn(Command::new("xdg-open").arg(dir)) {
            log_msg(&format!("file manager: {e}"));
        }
    }
}

/// Su Linux GPUI legge già le immagini degli appunti: niente da aggiungere.
pub fn clipboard_bitmap() -> Option<Vec<u8>> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_escapes() {
        assert_eq!(
            file_uri(Path::new("/home/a/Video Clip/R6 #1.mp4")),
            "file:///home/a/Video%20Clip/R6%20%231.mp4"
        );
    }
}
