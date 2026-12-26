//! Avvio con il sistema. Windows: valore `Clipping` nella chiave Run
//! dell'utente. Linux: `~/.config/autostart/clipping.desktop`.

use std::path::Path;

/// Comando da scrivere nel registro: il percorso dell'exe, tra virgolette se
/// contiene spazi.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn run_value(exe: &Path) -> String {
    let s = exe.display().to_string();
    if s.contains(' ') {
        format!("\"{s}\"")
    } else {
        s
    }
}

#[cfg(windows)]
mod win {
    use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ, RegCloseKey,
        RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };
    use windows::core::{PCWSTR, w};

    const RUN: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
    const NAME: PCWSTR = w!("Clipping");

    fn open(access: windows::Win32::System::Registry::REG_SAM_FLAGS) -> anyhow::Result<HKEY> {
        let mut key = HKEY::default();
        // SAFETY: puntatori validi per la durata della chiamata.
        unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN, None, access, &mut key) }.ok()?;
        Ok(key)
    }

    /// Vero se il valore `Clipping` c'è nella chiave Run.
    pub fn autostart_get() -> bool {
        let Ok(key) = open(KEY_QUERY_VALUE) else {
            return false;
        };
        // SAFETY: chiave aperta sopra; si chiede solo se il valore esiste.
        let found = unsafe { RegQueryValueExW(key, NAME, None, None, None, None) }.is_ok();
        // SAFETY: chiave aperta sopra.
        let _ = unsafe { RegCloseKey(key) };
        found
    }

    /// Aggiunge o toglie Clipping dall'avvio con Windows.
    pub fn autostart_set(enabled: bool) -> anyhow::Result<()> {
        let key = open(KEY_SET_VALUE)?;
        let r = if enabled {
            let exe = std::env::current_exe()?;
            let wide: Vec<u16> = super::run_value(&exe)
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let bytes: Vec<u8> = wide.iter().flat_map(|c| c.to_le_bytes()).collect();
            // SAFETY: buffer REG_SZ terminato da zero, valido per la chiamata.
            unsafe { RegSetValueExW(key, NAME, None, REG_SZ, Some(&bytes)) }
        } else {
            // SAFETY: chiave aperta sopra.
            match unsafe { RegDeleteValueW(key, NAME) } {
                e if e == ERROR_FILE_NOT_FOUND => windows::Win32::Foundation::ERROR_SUCCESS,
                e => e,
            }
        };
        // SAFETY: chiave aperta sopra.
        let _ = unsafe { RegCloseKey(key) };
        r.ok()?;
        Ok(())
    }
}

#[cfg(windows)]
pub use win::{autostart_get, autostart_set};

/// Contenuto del file `.desktop` di avvio automatico per `exe`.
#[cfg_attr(windows, allow(dead_code))]
pub fn desktop_entry(exe: &Path) -> String {
    let s = exe.display().to_string();
    // Spec desktop entry: argomenti con spazi tra virgolette doppie.
    let exec = if s.contains([' ', '"', '\\']) {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        s
    };
    format!(
        "[Desktop Entry]\nType=Application\nName=Clipping\nComment=Buffer di replay per i giochi\nExec={exec} --tray\nIcon=clipping\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
    )
}

#[cfg(target_os = "linux")]
mod linux {
    use std::path::PathBuf;

    fn file() -> Option<PathBuf> {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
        Some(base.join("autostart").join("clipping.desktop"))
    }

    /// Vero se il file di avvio automatico c'è.
    pub fn autostart_get() -> bool {
        file().is_some_and(|f| f.exists())
    }

    /// Aggiunge o toglie Clipping dall'avvio del desktop.
    pub fn autostart_set(enabled: bool) -> anyhow::Result<()> {
        let f = file().ok_or_else(|| anyhow::anyhow!("cartella home sconosciuta"))?;
        if enabled {
            if let Some(d) = f.parent() {
                std::fs::create_dir_all(d)?;
            }
            std::fs::write(&f, super::desktop_entry(&crate::app::exe_path()))?;
        } else if let Err(e) = std::fs::remove_file(&f)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(e.into());
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub use linux::{autostart_get, autostart_set};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_entry_quotes() {
        let e = desktop_entry(Path::new("/home/a/App Image/Clipping.AppImage"));
        assert!(e.contains("Exec=\"/home/a/App Image/Clipping.AppImage\" --tray\n"));
        let e = desktop_entry(Path::new("/opt/clipping"));
        assert!(e.contains("Exec=/opt/clipping --tray\n"));
    }

    #[test]
    fn autostart_command_quoted() {
        assert_eq!(
            run_value(Path::new(r"C:\Program Files\Clipping\clipping.exe")),
            r#""C:\Program Files\Clipping\clipping.exe""#
        );
        assert_eq!(
            run_value(Path::new(r"C:\Apps\clipping.exe")),
            r"C:\Apps\clipping.exe"
        );
    }
}
