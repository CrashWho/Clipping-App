//! Azioni della shell di Windows: aprire una clip, mostrarla in Esplora file.

use std::os::windows::process::CommandExt;
use std::path::Path;

use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, w};

use crate::log_msg;

/// Apre il file col programma predefinito (il player di Windows per gli mp4).
///
/// Gira su un thread proprio: `ShellExecuteW` fa girare un loop di messaggi
/// suo, e sul thread di GPUI quel loop esegue i task della UI mentre GPUI è
/// già occupato, e l'app si chiude ("RefCell already borrowed").
pub fn open_file(path: &Path) {
    let owned = path.to_path_buf();
    let spawned = std::thread::Builder::new()
        .name("clipping-open".into())
        .spawn(move || {
            use windows::Win32::System::Com::{
                COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx,
            };
            // SAFETY: inizializza COM per questo thread, come chiede ShellExecute.
            let _ =
                unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
            shell_open(&owned);
        });
    if let Err(e) = spawned {
        log_msg(&format!("apertura di {}: {e}", path.display()));
    }
}

fn shell_open(path: &Path) {
    // SAFETY: stringhe valide per la durata della chiamata.
    let r = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(path.as_os_str()),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    // Valori <= 32 sono codici d'errore.
    if r.0 as isize <= 32 {
        log_msg(&format!(
            "apertura di {} fallita ({})",
            path.display(),
            r.0 as isize
        ));
    }
}

/// Apre Esplora file sulla cartella della clip, con la clip selezionata.
pub fn reveal(path: &Path) {
    // explorer vuole `/select,"percorso"` come argomento unico, senza altre virgolette.
    let arg = format!("/select,\"{}\"", path.display());
    if let Err(e) = std::process::Command::new("explorer.exe")
        .raw_arg(arg)
        .spawn()
    {
        log_msg(&format!("explorer: {e}"));
    }
}

/// Immagine bitmap degli appunti (CF_DIB, es. Stamp) come file BMP, per
/// quando gli appunti non hanno un PNG.
pub fn clipboard_bitmap() -> Option<Vec<u8>> {
    use windows::Win32::Foundation::HGLOBAL;
    use windows::Win32::System::DataExchange::{CloseClipboard, GetClipboardData, OpenClipboard};
    use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows::Win32::System::Ole::CF_DIB;
    // SAFETY: appunti aperti e chiusi qui; il blocco è letto solo tra Lock e Unlock.
    unsafe {
        OpenClipboard(None).ok()?;
        let dib = (|| {
            let h = GetClipboardData(CF_DIB.0 as u32).ok()?;
            let g = HGLOBAL(h.0);
            let size = GlobalSize(g);
            let ptr = GlobalLock(g) as *const u8;
            if ptr.is_null() || size < 40 {
                return None;
            }
            let data = std::slice::from_raw_parts(ptr, size).to_vec();
            let _ = GlobalUnlock(g);
            Some(data)
        })();
        let _ = CloseClipboard();
        dib.and_then(|d| bmp_from_dib(&d))
    }
}

/// File BMP da un DIB: intestazione da 14 byte davanti ai dati.
fn bmp_from_dib(dib: &[u8]) -> Option<Vec<u8>> {
    let u32_at = |o: usize| {
        dib.get(o..o + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let header = u32_at(0)? as usize;
    let bits = u16::from_le_bytes([*dib.get(14)?, *dib.get(15)?]);
    let compression = u32_at(16)?;
    let used = u32_at(32)? as usize;
    let colors = if used > 0 {
        used
    } else if bits <= 8 {
        1 << bits
    } else {
        0
    };
    // BI_BITFIELDS con l'intestazione corta: tre maschere dopo.
    let masks = if compression == 3 && header == 40 {
        12
    } else {
        0
    };
    let offset = 14 + header + masks + colors * 4;
    let total = 14 + dib.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(offset as u32).to_le_bytes());
    out.extend_from_slice(dib);
    Some(out)
}
