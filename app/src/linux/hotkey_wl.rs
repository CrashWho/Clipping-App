//! Tasto globale con il protocollo Wayland `xx-hotkey-v1` (niri dopo la
//! 26.04): nessuna conferma e nessun bind nel config del compositor.
//! Collegamento Wayland a parte, su un thread che dorme finché non arriva
//! qualcosa. Protocollo sperimentale: se manca si passa al portale.

use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::net::UnixStream;

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop};

use crate::hotkey::{MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};
use proto::xx_hotkey_manager_v1::{Modifiers, XxHotkeyManagerV1};
use proto::xx_hotkey_v1::{self, DenyReason, XxHotkeyV1};

/// Codice generato da `protocols/xx-hotkey-v1.xml` (copiato da niri).
#[allow(
    dead_code,
    non_camel_case_types,
    non_upper_case_globals,
    unused_imports,
    clippy::all
)]
mod proto {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/xx-hotkey-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!("protocols/xx-hotkey-v1.xml");
}

/// Id del file .desktop (packaging/linux/clipping.desktop).
const APP_ID: &str = "clipping";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// Tasto accettato dal compositor.
    Bound,
    Pressed,
}

/// Perché [`run`] è finita.
#[derive(Debug, PartialEq, Eq)]
pub enum End {
    /// Niente Wayland o compositor senza `xx-hotkey-v1`.
    Unsupported,
    /// Fermata da chi l'ha avviata.
    Stopped,
    /// Collegamento col compositor perso.
    Lost(String),
    Denied {
        already_bound: bool,
        why: String,
    },
    /// Tolto dopo essere stato accettato (es. bind aggiunto nel config).
    /// Il protocollo vieta di richiederlo da soli.
    Revoked(String),
}

/// Testo del config → keysym di xkb (senza Shift) e modificatori.
pub fn keysym(s: &str) -> Option<(u32, Modifiers)> {
    let (m, vk) = crate::hotkey::parse(s)?;
    let mut mods = Modifiers::empty();
    for (bit, wl) in [
        (MOD_SHIFT, Modifiers::Shift),
        (MOD_CONTROL, Modifiers::Ctrl),
        (MOD_ALT, Modifiers::Alt),
        (MOD_WIN, Modifiers::Super),
    ] {
        if m & bit != 0 {
            mods |= wl;
        }
    }
    let sym = match vk {
        0x41..=0x5A => vk + 0x20,            // A-Z → a-z
        0x30..=0x39 | 0x20 => vk,            // 0-9, spazio
        0x70..=0x87 => 0xFFBE + (vk - 0x70), // F1-F24
        0x60..=0x69 => 0xFFB0 + (vk - 0x60), // KP_0-KP_9
        0x21 => 0xFF55,                      // Page_Up
        0x22 => 0xFF56,                      // Page_Down
        0x23 => 0xFF57,                      // End
        0x24 => 0xFF50,                      // Home
        0x2D => 0xFF63,                      // Insert
        0x2E => 0xFFFF,                      // Delete
        0x2C => 0xFF61,                      // Print
        0x13 => 0xFF13,                      // Pause
        0x91 => 0xFF14,                      // Scroll_Lock
        _ => return None,
    };
    Some((sym, mods))
}

/// Registra il tasto e resta in ascolto finché l'altro capo di `stop` non
/// viene chiuso.
pub fn run(sym: u32, mods: Modifiers, stop: &UnixStream, on_event: impl FnMut(Event)) -> End {
    match Connection::connect_to_env() {
        Ok(conn) => run_on(&conn, sym, mods, stop, on_event),
        Err(_) => End::Unsupported,
    }
}

fn run_on(
    conn: &Connection,
    sym: u32,
    mods: Modifiers,
    stop: &UnixStream,
    on_event: impl FnMut(Event),
) -> End {
    let Ok((globals, mut queue)) = registry_queue_init::<State>(conn) else {
        return End::Unsupported;
    };
    let qh = queue.handle();
    let Ok(manager) = globals.bind::<XxHotkeyManagerV1, _, _>(&qh, 1..=1, ()) else {
        return End::Unsupported;
    };
    manager.set_app_id(APP_ID.into());
    let hotkey = manager.create_hotkey(&qh, ());
    hotkey.set_description("Salva clip".into());
    hotkey.set_key_trigger(sym, mods);
    hotkey.commit();
    manager.destroy();

    let end = listen(conn, &mut queue, stop, on_event).unwrap_or_else(|e| End::Lost(e.to_string()));
    hotkey.destroy();
    let _ = conn.flush();
    end
}

fn listen(
    conn: &Connection,
    queue: &mut EventQueue<State>,
    stop: &UnixStream,
    mut on_event: impl FnMut(Event),
) -> anyhow::Result<End> {
    let mut state = State::default();
    loop {
        queue.dispatch_pending(&mut state)?;
        state.events.drain(..).for_each(&mut on_event);
        if let Some(end) = state.end.take() {
            return Ok(end);
        }
        conn.flush()?;
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let (readable, stopped) = wait(guard.connection_fd(), stop)?;
        if stopped {
            return Ok(End::Stopped);
        }
        if readable {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
}

/// Dorme finché c'è da leggere dal compositor o `stop` viene chiuso.
fn wait(wl: BorrowedFd, stop: &UnixStream) -> std::io::Result<(bool, bool)> {
    let mut fds = [wl.as_raw_fd(), stop.as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    // SAFETY: `fds` vale per tutta la chiamata e i due fd restano aperti.
    if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, -1) } < 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e);
        }
        return Ok((false, false));
    }
    Ok((fds[0].revents != 0, fds[1].revents != 0))
}

#[derive(Default)]
struct State {
    events: Vec<Event>,
    end: Option<End>,
}

impl Dispatch<XxHotkeyV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &XxHotkeyV1,
        event: xx_hotkey_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xx_hotkey_v1::Event::Bound => state.events.push(Event::Bound),
            xx_hotkey_v1::Event::Triggered { .. } => state.events.push(Event::Pressed),
            xx_hotkey_v1::Event::Released { .. } => {}
            xx_hotkey_v1::Event::Denied { reason, message } => {
                state.end = Some(End::Denied {
                    already_bound: reason == WEnum::Value(DenyReason::AlreadyBound),
                    why: message,
                });
            }
            xx_hotkey_v1::Event::Revoked { message } => state.end = Some(End::Revoked(message)),
        }
    }
}

delegate_noop!(State: XxHotkeyManagerV1);

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::Duration;

    /// Lato server dello stesso protocollo, per il compositor finto.
    #[allow(
        dead_code,
        non_camel_case_types,
        non_upper_case_globals,
        unused_imports,
        clippy::all
    )]
    mod server {
        use wayland_server;
        use wayland_server::protocol::*;

        pub mod __interfaces {
            use wayland_server::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("protocols/xx-hotkey-v1.xml");
        }
        use self::__interfaces::*;

        wayland_scanner::generate_server_code!("protocols/xx-hotkey-v1.xml");
    }

    use server::xx_hotkey_manager_v1 as sm;
    use server::xx_hotkey_v1 as sh;
    use wayland_server::{
        Client, DataInit, Dispatch as SDispatch, Display, DisplayHandle, GlobalDispatch, New,
    };

    /// Cosa risponde il compositor finto al commit.
    #[derive(Clone, Copy, PartialEq)]
    enum Reply {
        /// Accetta e simula due pressioni.
        Press,
        /// Accetta, poi toglie il tasto.
        Revoke,
        Taken,
        Forbidden,
        /// Accetta, poi esce.
        Quit,
    }

    struct Fake {
        reply: Reply,
        quit: bool,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl Fake {
        fn note(&self, s: String) {
            self.seen.lock().unwrap().push(s);
        }
    }

    impl GlobalDispatch<sm::XxHotkeyManagerV1, ()> for Fake {
        fn bind(
            _: &mut Self,
            _: &DisplayHandle,
            _: &Client,
            r: New<sm::XxHotkeyManagerV1>,
            _: &(),
            init: &mut DataInit<'_, Self>,
        ) {
            init.init(r, ());
        }
    }

    impl SDispatch<sm::XxHotkeyManagerV1, ()> for Fake {
        fn request(
            s: &mut Self,
            _: &Client,
            _: &sm::XxHotkeyManagerV1,
            req: sm::Request,
            _: &(),
            _: &DisplayHandle,
            init: &mut DataInit<'_, Self>,
        ) {
            match req {
                sm::Request::SetAppId { app_id } => s.note(format!("app {app_id}")),
                sm::Request::CreateHotkey { id } => {
                    init.init(id, ());
                }
                _ => {}
            }
        }
    }

    impl SDispatch<sh::XxHotkeyV1, ()> for Fake {
        fn request(
            s: &mut Self,
            _: &Client,
            h: &sh::XxHotkeyV1,
            req: sh::Request,
            _: &(),
            _: &DisplayHandle,
            _: &mut DataInit<'_, Self>,
        ) {
            match req {
                sh::Request::SetKeyTrigger { keysym, modifiers } => {
                    s.note(format!("tasto {keysym:#x} {}", u32::from(modifiers)));
                }
                sh::Request::Commit => match s.reply {
                    Reply::Press => {
                        h.bound();
                        for i in 0..2 {
                            h.triggered(i, i);
                            h.released(i, i);
                        }
                    }
                    Reply::Revoke => {
                        h.bound();
                        h.revoked("ora di niri".into());
                    }
                    Reply::Taken => h.denied(sh::DenyReason::AlreadyBound, "di niri".into()),
                    Reply::Forbidden => h.denied(sh::DenyReason::NotPermitted, "no".into()),
                    Reply::Quit => {
                        h.bound();
                        s.quit = true;
                    }
                },
                sh::Request::Destroy => s.note("tolto".into()),
                _ => {}
            }
        }
    }

    /// Fa girare `run_on` contro il compositor finto (`None` = senza
    /// protocollo). Con `Press` ferma il tasto dopo la seconda pressione.
    fn play(reply: Option<Reply>) -> (End, Vec<Event>, Vec<String>) {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let (quit, quitting) = mpsc::channel::<()>();
        let srv = thread::spawn(move || {
            let mut display = Display::<Fake>::new().unwrap();
            let mut dh = display.handle();
            if reply.is_some() {
                dh.create_global::<Fake, sm::XxHotkeyManagerV1, _>(1, ());
            }
            dh.insert_client(theirs, Arc::new(())).unwrap();
            let mut fake = Fake {
                reply: reply.unwrap_or(Reply::Press),
                quit: false,
                seen: seen2,
            };
            loop {
                let last = quitting.try_recv().is_ok();
                display.dispatch_clients(&mut fake).unwrap();
                display.flush_clients().unwrap();
                if last || fake.quit {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
        });

        let conn = Connection::from_socket(ours).unwrap();
        let (stop, stopped) = UnixStream::pair().unwrap();
        let mut stop = Some(stop);
        let mut events = Vec::new();
        let (sym, mods) = keysym("Ctrl+F8").unwrap();
        let end = run_on(&conn, sym, mods, &stopped, |e| {
            events.push(e);
            if events.len() == 3 {
                stop = None;
            }
        });
        let _ = quit.send(());
        srv.join().unwrap();
        let seen = seen.lock().unwrap().clone();
        (end, events, seen)
    }

    #[test]
    fn press_and_stop() {
        let (end, events, seen) = play(Some(Reply::Press));
        assert_eq!(end, End::Stopped);
        assert_eq!(events, [Event::Bound, Event::Pressed, Event::Pressed]);
        assert_eq!(seen, ["app clipping", "tasto 0xffc5 2", "tolto"]);
    }

    #[test]
    fn refusals() {
        let (end, events, _) = play(Some(Reply::Taken));
        assert!(events.is_empty());
        assert_eq!(
            end,
            End::Denied {
                already_bound: true,
                why: "di niri".into()
            }
        );
        assert!(matches!(
            play(Some(Reply::Forbidden)).0,
            End::Denied {
                already_bound: false,
                ..
            }
        ));
        let (end, events, seen) = play(Some(Reply::Revoke));
        assert_eq!(end, End::Revoked("ora di niri".into()));
        assert_eq!(events, [Event::Bound]);
        assert_eq!(seen.last().map(String::as_str), Some("tolto"));
    }

    #[test]
    fn missing_protocol_or_compositor() {
        assert_eq!(play(None).0, End::Unsupported);
        assert!(matches!(play(Some(Reply::Quit)).0, End::Lost(_)));
    }

    #[test]
    fn keysyms() {
        let none = Modifiers::empty();
        assert_eq!(keysym("F8"), Some((0xFFC5, none)));
        assert_eq!(keysym("F24"), Some((0xFFD5, none)));
        assert_eq!(
            keysym("Ctrl+Shift+S"),
            Some((0x73, Modifiers::Ctrl | Modifiers::Shift))
        );
        assert_eq!(
            keysym("Win+Alt+PageUp"),
            Some((0xFF55, Modifiers::Super | Modifiers::Alt))
        );
        assert_eq!(keysym("Numpad3"), Some((0xFFB3, none)));
        assert_eq!(keysym("PrintScreen"), Some((0xFF61, none)));
        assert_eq!(keysym("Ctrl+"), None);
    }
}
