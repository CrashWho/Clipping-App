//! Processo della finestra in primo piano, per dare il nome del gioco alla clip.

use std::ffi::c_void;
use std::path::PathBuf;

use clipping_core::naming::ProcessInfo;
use windows::Win32::Foundation::{CloseHandle, HWND};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};

/// Eseguibile, nome prodotto e titolo della finestra in primo piano; `None`
/// se non c'è una finestra. Se il processo non si può interrogare (processo
/// protetto, es. BattlEye) restano solo il titolo e un percorso vuoto.
pub fn current() -> Option<ProcessInfo> {
    // SAFETY: chiamate Win32 senza puntatori trattenuti oltre la chiamata.
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_invalid() {
            return None;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let exe_path = image_path(pid).unwrap_or_default();
        let product_name = if exe_path.as_os_str().is_empty() {
            None
        } else {
            product_name(&exe_path)
        };
        Some(ProcessInfo {
            exe_path,
            product_name,
            window_title: window_title(hwnd),
        })
    }
}

unsafe fn image_path(pid: u32) -> Option<PathBuf> {
    // SAFETY: `buf` è valido per `len` caratteri; l'handle viene chiuso.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 32_768];
        let mut len = buf.len() as u32;
        let r = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(process);
        r.ok()?;
        Some(PathBuf::from(String::from_utf16_lossy(
            &buf[..len as usize],
        )))
    }
}

unsafe fn window_title(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    // SAFETY: `buf` è un buffer scrivibile della lunghezza dichiarata.
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// `ProductName` dalle risorse di versione dell'eseguibile, nella prima
/// lingua dichiarata (o in inglese US / Unicode se non ne dichiara).
fn product_name(exe: &std::path::Path) -> Option<String> {
    let path = HSTRING::from(exe.as_os_str());
    // SAFETY: `data` è grande quanto chiesto da `GetFileVersionInfoSizeW`; i
    // puntatori di `VerQueryValueW` puntano dentro `data`, che vive fino alla
    // fine della funzione.
    unsafe {
        let size = GetFileVersionInfoSizeW(&path, None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(&path, None, size, data.as_mut_ptr().cast()).ok()?;
        let block = data.as_ptr().cast::<c_void>();

        let mut ptr: *mut c_void = std::ptr::null_mut();
        let mut len = 0u32;
        let lang = if VerQueryValueW(
            block,
            &HSTRING::from(r"\VarFileInfo\Translation"),
            &mut ptr,
            &mut len,
        )
        .as_bool()
            && len >= 4
        {
            let t = ptr.cast::<u16>();
            format!(
                "{:04x}{:04x}",
                t.read_unaligned(),
                t.add(1).read_unaligned()
            )
        } else {
            "040904b0".to_string()
        };

        let key = HSTRING::from(format!(r"\StringFileInfo\{lang}\ProductName"));
        if !VerQueryValueW(block, PCWSTR(key.as_ptr()), &mut ptr, &mut len).as_bool() || len == 0 {
            return None;
        }
        // `len` è in caratteri e include il terminatore.
        let chars = std::slice::from_raw_parts(ptr.cast::<u16>(), len as usize);
        let end = chars.iter().position(|c| *c == 0).unwrap_or(chars.len());
        let name = String::from_utf16_lossy(&chars[..end]).trim().to_string();
        (!name.is_empty()).then_some(name)
    }
}

/// Finestra in primo piano (HWND come intero), se c'è.
pub fn window() -> Option<isize> {
    // SAFETY: nessun argomento.
    let hwnd = unsafe { GetForegroundWindow() };
    (!hwnd.is_invalid()).then_some(hwnd.0 as isize)
}

/// `true` se la finestra copre tutto il suo monitor (schermo intero o senza
/// bordi): è il segno più affidabile che sia un gioco.
pub fn covers_monitor(hwnd: isize) -> bool {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    let hwnd = HWND(hwnd as *mut c_void);
    // SAFETY: strutture locali con la loro dimensione.
    unsafe {
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_err() {
            return false;
        }
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(mon, &mut mi).as_bool() {
            return false;
        }
        let m = mi.rcMonitor;
        r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom
    }
}

/// Vero se la finestra esiste ancora ed è visibile (il gioco non è stato chiuso).
pub fn alive(hwnd: isize) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{IsWindow, IsWindowVisible};
    let hwnd = HWND(hwnd as *mut c_void);
    // SAFETY: IsWindow accetta qualsiasi handle, anche non più valido.
    unsafe { IsWindow(Some(hwnd)).as_bool() && IsWindowVisible(hwnd).as_bool() }
}
