//! Hotkey globale: parsing della stringa di config (`"F8"`, `"Ctrl+Shift+S"`)
//! e, su Windows, registrazione con `RegisterHotKey` o, se fallisce, Raw Input
//! `RIDEV_INPUTSINK` sulla tastiera (nessun hook nei processi dei giochi).

/// Modificatori come in `RegisterHotKey`.
pub const MOD_ALT: u32 = 0x1;
pub const MOD_CONTROL: u32 = 0x2;
pub const MOD_SHIFT: u32 = 0x4;
pub const MOD_WIN: u32 = 0x8;

/// `"Ctrl+Shift+S"` -> `(MOD_CONTROL | MOD_SHIFT, VK 'S')`. Senza distinzione
/// fra maiuscole e minuscole; esattamente un tasto non modificatore.
pub fn parse(s: &str) -> Option<(u32, u32)> {
    let mut mods = 0;
    let mut key = None;
    for part in s.split('+') {
        let part = part.trim().to_ascii_uppercase();
        let m = match part.as_str() {
            "CTRL" | "CONTROL" => MOD_CONTROL,
            "SHIFT" => MOD_SHIFT,
            "ALT" => MOD_ALT,
            "WIN" => MOD_WIN,
            _ => 0,
        };
        if m != 0 {
            if mods & m != 0 {
                return None;
            }
            mods |= m;
        } else if key.replace(vk(&part)?).is_some() {
            return None;
        }
    }
    key.map(|k| (mods, k))
}

/// Virtual-key code di un tasto non modificatore (nome in maiuscolo).
fn vk(name: &str) -> Option<u32> {
    let b = name.as_bytes();
    if let [c] = b
        && c.is_ascii_alphanumeric()
    {
        // 'A'..'Z' e '0'..'9' coincidono con i loro VK.
        return Some(u32::from(*c));
    }
    if let Some(n) = name.strip_prefix('F').and_then(|n| n.parse::<u32>().ok())
        && (1..=24).contains(&n)
    {
        return Some(0x6F + n); // VK_F1 = 0x70
    }
    if let Some(n) = name
        .strip_prefix("NUMPAD")
        .and_then(|n| n.parse::<u32>().ok())
        && n <= 9
    {
        return Some(0x60 + n); // VK_NUMPAD0 = 0x60
    }
    Some(match name {
        "SPACE" => 0x20,
        "PAGEUP" => 0x21,
        "PAGEDOWN" => 0x22,
        "END" => 0x23,
        "HOME" => 0x24,
        "INSERT" | "INS" => 0x2D,
        "DELETE" | "DEL" => 0x2E,
        "PRINTSCREEN" => 0x2C,
        "PAUSE" => 0x13,
        "SCROLLLOCK" => 0x91,
        _ => return None,
    })
}

#[cfg(windows)]
pub use win::Hotkey;

#[cfg(windows)]
mod win {
    use std::time::{Duration, Instant};

    use anyhow::Result;
    use windows::Win32::Foundation::{HWND, LPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
        VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
    };
    use windows::Win32::UI::Input::{
        GetRawInputData, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER, RID_INPUT,
        RIDEV_INPUTSINK, RIM_TYPEKEYBOARD, RegisterRawInputDevices,
    };
    use windows::Win32::UI::WindowsAndMessaging::RI_KEY_BREAK;

    use super::{MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};

    /// Id passato a `RegisterHotKey` (arriva in `WM_HOTKEY` come wParam).
    pub const HOTKEY_ID: i32 = 1;

    /// Hotkey attiva su `hwnd` per due vie insieme: `RegisterHotKey`
    /// (`WM_HOTKEY`) e Raw Input `RIDEV_INPUTSINK` (`WM_INPUT`). Alcuni giochi
    /// a schermo intero non lasciano arrivare `WM_HOTKEY`; il Raw Input arriva
    /// comunque. Le due notifiche della stessa pressione sono unite da
    /// [`Hotkey::fire`].
    pub struct Hotkey {
        registered: Option<HWND>,
        raw: bool,
        mods: u32,
        vk: u16,
        down: bool,
        last_fire: Option<Instant>,
    }

    /// Due notifiche più vicine di così sono la stessa pressione.
    const DEDUP: Duration = Duration::from_millis(500);

    impl Hotkey {
        pub fn register(hwnd: HWND, mods: u32, vk: u32) -> Result<Hotkey> {
            // SAFETY: `hwnd` è una finestra valida del thread corrente.
            let registered = unsafe {
                RegisterHotKey(
                    Some(hwnd),
                    HOTKEY_ID,
                    HOT_KEY_MODIFIERS(mods) | MOD_NOREPEAT,
                    vk,
                )
            };
            if let Err(e) = &registered {
                crate::log_msg(&format!("RegisterHotKey fallita ({e}): resta il Raw Input"));
            }
            let device = RAWINPUTDEVICE {
                usUsagePage: 0x01, // Generic Desktop
                usUsage: 0x06,     // Keyboard
                dwFlags: RIDEV_INPUTSINK,
                hwndTarget: hwnd,
            };
            // SAFETY: un descrittore valido con la sua dimensione.
            let raw =
                unsafe { RegisterRawInputDevices(&[device], size_of::<RAWINPUTDEVICE>() as u32) };
            if let Err(e) = &raw {
                crate::log_msg(&format!("RegisterRawInputDevices fallita: {e}"));
            }
            if registered.is_err() && raw.is_err() {
                anyhow::bail!("né RegisterHotKey né Raw Input disponibili");
            }
            Ok(Hotkey {
                registered: registered.is_ok().then_some(hwnd),
                raw: raw.is_ok(),
                mods,
                vk: vk as u16,
                down: false,
                last_fire: None,
            })
        }

        /// Una pressione notificata (da `WM_HOTKEY` o da [`Hotkey::is_press`]):
        /// true se va eseguita, false se è il doppione dell'altra via.
        pub fn fire(&mut self) -> bool {
            let now = Instant::now();
            if self
                .last_fire
                .is_some_and(|t| now.duration_since(t) < DEDUP)
            {
                return false;
            }
            self.last_fire = Some(now);
            true
        }

        /// Per `WM_INPUT`: true alla pressione (non alla ripetizione) del tasto
        /// con esattamente i modificatori configurati.
        pub fn is_press(&mut self, lparam: LPARAM) -> bool {
            if !self.raw {
                return false;
            }
            let (mods, vk, down) = (self.mods, self.vk, &mut self.down);
            let mut raw = RAWINPUT::default();
            let mut size = size_of::<RAWINPUT>() as u32;
            // SAFETY: `raw` è grande `size` byte; per la tastiera i dati
            // stanno tutti in `RAWINPUT`.
            let n = unsafe {
                GetRawInputData(
                    HRAWINPUT(lparam.0 as _),
                    RID_INPUT,
                    Some((&raw mut raw).cast()),
                    &mut size,
                    size_of::<RAWINPUTHEADER>() as u32,
                )
            };
            if n == u32::MAX || raw.header.dwType != RIM_TYPEKEYBOARD.0 {
                return false;
            }
            // SAFETY: `dwType` dice che l'unione contiene una tastiera.
            let kb = unsafe { raw.data.keyboard };
            if kb.VKey != vk {
                return false;
            }
            if u32::from(kb.Flags) & RI_KEY_BREAK != 0 {
                *down = false;
                return false;
            }
            if std::mem::replace(down, true) {
                return false; // ripetizione automatica
            }
            held_mods() == mods
        }
    }

    impl Drop for Hotkey {
        fn drop(&mut self) {
            if let Some(hwnd) = &self.registered {
                // SAFETY: stessa finestra e id della registrazione.
                let _ = unsafe { UnregisterHotKey(Some(*hwnd), HOTKEY_ID) };
            }
        }
    }

    /// Modificatori premuti ora, a livello di sistema.
    fn held_mods() -> u32 {
        // SAFETY: `GetAsyncKeyState` non ha precondizioni.
        let held = |vk: u16| unsafe { GetAsyncKeyState(i32::from(vk)) } < 0;
        let mut m = 0;
        if held(VK_CONTROL.0) {
            m |= MOD_CONTROL;
        }
        if held(VK_SHIFT.0) {
            m |= MOD_SHIFT;
        }
        if held(VK_MENU.0) {
            m |= MOD_ALT;
        }
        if held(VK_LWIN.0) || held(VK_RWIN.0) {
            m |= MOD_WIN;
        }
        m
    }
}

#[cfg(windows)]
pub use win::HOTKEY_ID;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_parse_f8() {
        assert_eq!(parse("F8"), Some((0, 0x77)));
        assert_eq!(parse(" f8 "), Some((0, 0x77)));
    }

    #[test]
    fn hotkey_parse_ctrl_shift_s() {
        assert_eq!(parse("Ctrl+Shift+S"), Some((MOD_CONTROL | MOD_SHIFT, 0x53)));
        assert_eq!(
            parse("shift + ctrl + s"),
            Some((MOD_CONTROL | MOD_SHIFT, 0x53))
        );
        assert_eq!(parse("Alt+Win+F12"), Some((MOD_ALT | MOD_WIN, 0x7B)));
        assert_eq!(parse("Ctrl+1"), Some((MOD_CONTROL, 0x31)));
    }

    #[test]
    fn hotkey_parse_invalid() {
        for s in [
            "",
            "Ctrl+",
            "Ctrl",
            "Ctrl+Shift",
            "F25",
            "Foo",
            "S+T",
            "Ctrl+Ctrl+S",
            "+S",
        ] {
            assert_eq!(parse(s), None, "{s:?}");
        }
    }
}
