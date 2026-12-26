//! Icona nella system tray con menu: Apri Clipping, Pausa buffer, Apri cartella clip, Esci.

use anyhow::{Context, Result, anyhow};
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    GetSystemMetrics, HICON, LR_DEFAULTCOLOR, MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    PostMessageW, SM_CXSMICON, SetForegroundWindow, SetMenuDefaultItem, TPM_BOTTOMALIGN,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu, WM_APP, WM_NULL,
};
use windows::core::{HSTRING, PCWSTR, w};

/// Messaggio di callback dell'icona (lParam = evento del mouse).
pub const WM_TRAY: u32 = WM_APP + 1;

/// Segno avorio, per la barra delle applicazioni scura (default di Windows).
const ICON_DARK_BAR: &[u8] = include_bytes!("../assets/tray-scuro.ico");
/// Segno grafite, per la barra chiara.
const ICON_LIGHT_BAR: &[u8] = include_bytes!("../assets/tray-chiaro.ico");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuCmd {
    Open,
    TogglePause,
    OpenFolder,
    Exit,
    /// Registra come gioco l'app a schermo intero ignorata.
    AddGame,
    /// Non registrare più il gioco catturato ora.
    BlockGame,
}

/// Voci del menu sui giochi, coi nomi da mostrare.
#[derive(Debug, Default)]
pub struct GameItems {
    pub add: Option<String>,
    pub block: Option<String>,
}

/// Nome corto per una voce di menu (`&` mostrato come tale, non come scorciatoia).
fn menu_name(name: &str) -> String {
    let short: String = name.chars().take(40).collect();
    short.replace('&', "&&")
}

pub struct Tray {
    hwnd: HWND,
    icon: HICON,
    light: bool,
    tip: String,
}

impl Tray {
    pub fn new(hwnd: HWND, tip: &str) -> Result<Tray> {
        let light = light_taskbar();
        let tray = Tray {
            hwnd,
            icon: load_icon(light)?,
            light,
            tip: tip.to_string(),
        };
        tray.add()?;
        Ok(tray)
    }

    fn data(&self) -> NOTIFYICONDATAW {
        let mut nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: WM_TRAY,
            hIcon: self.icon,
            ..Default::default()
        };
        let max = nid.szTip.len() - 1;
        for (d, c) in nid.szTip.iter_mut().zip(self.tip.encode_utf16().take(max)) {
            *d = c;
        }
        nid
    }

    /// Aggiunge l'icona (anche dopo un riavvio di Explorer, `TaskbarCreated`).
    pub fn add(&self) -> Result<()> {
        // SAFETY: struttura inizializzata con la sua dimensione.
        unsafe { Shell_NotifyIconW(NIM_ADD, &self.data()) }
            .ok()
            .context("Shell_NotifyIconW(NIM_ADD)")
    }

    pub fn set_tip(&mut self, tip: &str) {
        if self.tip != tip {
            self.tip = tip.to_string();
            // SAFETY: come sopra.
            let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &self.data()) };
        }
    }

    /// Da chiamare su `WM_SETTINGCHANGE`: se il tema della barra è cambiato
    /// (chiaro/scuro) sostituisce l'icona.
    pub fn refresh_theme(&mut self) {
        let light = light_taskbar();
        if light == self.light {
            return;
        }
        if let Ok(icon) = load_icon(light) {
            let old = std::mem::replace(&mut self.icon, icon);
            self.light = light;
            // SAFETY: come sopra; la vecchia icona non è più usata dalla tray.
            unsafe {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &self.data());
                let _ = DestroyIcon(old);
            }
        }
    }

    /// Mostra il menu alla posizione del mouse e ritorna la voce scelta.
    /// Non tocca lo stato dell'app: il menu gira un suo loop di messaggi.
    pub fn menu(hwnd: HWND, paused: bool, busy: bool, games: &GameItems) -> Option<MenuCmd> {
        // SAFETY: il menu è creato e distrutto qui; `hwnd` è del thread.
        unsafe {
            let menu = CreatePopupMenu().ok()?;
            let mut pause = MF_STRING;
            if paused {
                pause |= MF_CHECKED;
            }
            if busy {
                pause |= MF_GRAYED;
            }
            let _ = AppendMenuW(menu, MF_STRING, 4, w!("Apri Clipping"));
            let _ = SetMenuDefaultItem(menu, 4, 0);
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, pause, 1, w!("Pausa buffer"));
            let _ = AppendMenuW(menu, MF_STRING, 2, w!("Apri cartella clip"));
            if games.add.is_some() || games.block.is_some() {
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            }
            if let Some(name) = &games.block {
                let text = HSTRING::from(format!("Non registrare {}", menu_name(name)));
                let _ = AppendMenuW(menu, MF_STRING, 6, &text);
            }
            if let Some(name) = &games.add {
                let text = HSTRING::from(format!("Registra {} come gioco", menu_name(name)));
                let _ = AppendMenuW(menu, MF_STRING, 5, &text);
            }
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(menu, MF_STRING, 3, w!("Esci"));
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            // Senza foreground il menu non si chiude cliccando altrove.
            let _ = SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
                pt.x,
                pt.y,
                None,
                hwnd,
                None,
            );
            let _ = PostMessageW(Some(hwnd), WM_NULL, Default::default(), Default::default());
            let _ = DestroyMenu(menu);
            match cmd.0 {
                1 => Some(MenuCmd::TogglePause),
                2 => Some(MenuCmd::OpenFolder),
                3 => Some(MenuCmd::Exit),
                4 => Some(MenuCmd::Open),
                5 => Some(MenuCmd::AddGame),
                6 => Some(MenuCmd::BlockGame),
                _ => None,
            }
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        // SAFETY: icona e dati creati da questo `Tray`.
        unsafe {
            let _ = Shell_NotifyIconW(NIM_DELETE, &self.data());
            let _ = DestroyIcon(self.icon);
        }
    }
}

/// Immagine dell'icona `.ico` incorporata più adatta alla dimensione `size`:
/// la più piccola non minore, altrimenti la più grande.
fn ico_image(ico: &[u8], size: u32) -> Option<&[u8]> {
    let le16 = |i: usize| ico.get(i..i + 2).map(|b| u16::from_le_bytes([b[0], b[1]]));
    let le32 = |i: usize| {
        ico.get(i..i + 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    if le16(0)? != 0 || le16(2)? != 1 {
        return None;
    }
    let entries: Vec<(u32, &[u8])> = (0..usize::from(le16(4)?))
        .filter_map(|i| {
            let e = 6 + 16 * i;
            let w = match *ico.get(e)? {
                0 => 256,
                w => u32::from(w),
            };
            let (len, off) = (le32(e + 8)? as usize, le32(e + 12)? as usize);
            Some((w, ico.get(off..off.checked_add(len)?)?))
        })
        .collect();
    entries
        .iter()
        .filter(|(w, _)| *w >= size)
        .min_by_key(|(w, _)| *w)
        .or_else(|| entries.iter().max_by_key(|(w, _)| *w))
        .map(|(_, img)| *img)
}

/// `true` se la barra delle applicazioni usa il tema chiaro.
fn light_taskbar() -> bool {
    let mut v: u32 = 0;
    let mut len = size_of::<u32>() as u32;
    // SAFETY: buffer DWORD con la sua dimensione.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(std::ptr::from_mut(&mut v).cast()),
            Some(&mut len),
        )
    };
    // Valore assente (Windows vecchi): barra scura.
    r.is_ok() && v != 0
}

fn load_icon(light: bool) -> Result<HICON> {
    let ico = if light { ICON_LIGHT_BAR } else { ICON_DARK_BAR };
    // SAFETY: nessuna precondizione.
    let size = unsafe { GetSystemMetrics(SM_CXSMICON) }.max(16);
    let img = ico_image(ico, size as u32).ok_or_else(|| anyhow!("icona tray non valida"))?;
    // SAFETY: `img` è un'immagine di icona (DIB) completa.
    unsafe { CreateIconFromResourceEx(img, true, 0x0003_0000, size, size, LR_DEFAULTCOLOR) }
        .context("CreateIconFromResourceEx")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Larghezza dal BITMAPINFOHEADER dell'immagine scelta.
    fn width(img: &[u8]) -> i32 {
        i32::from_le_bytes(img[4..8].try_into().unwrap())
    }

    #[test]
    fn menu_name_escapes_ampersand() {
        assert_eq!(super::menu_name("Tom & Jerry"), "Tom && Jerry");
        assert_eq!(super::menu_name(&"x".repeat(60)).len(), 40);
    }

    #[test]
    fn ico_image_picks_size() {
        for ico in [ICON_DARK_BAR, ICON_LIGHT_BAR] {
            assert_eq!(ico_image(ico, 16).map(width), Some(16));
            assert_eq!(ico_image(ico, 20).map(width), Some(20));
            assert_eq!(ico_image(ico, 30).map(width), Some(32));
            assert_eq!(ico_image(ico, 64).map(width), Some(64));
            assert_eq!(ico_image(ico, 96).map(width), Some(64));
        }
        assert_eq!(ico_image(b"junk", 16), None);
    }
}
