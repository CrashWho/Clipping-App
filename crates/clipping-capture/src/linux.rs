//! Cattura dello schermo su Linux: portale ScreenCast (xdg-desktop-portal,
//! va su KDE, GNOME, niri, Hyprland, X11) e stream PipeWire.
//!
//! La prima volta il portale chiede all'utente cosa registrare (schermo o
//! finestra; su niri anche "niri Dynamic Cast Target", che Clipping punta da
//! solo sul gioco). Il token di ripristino si salva su disco: agli avvii
//! successivi niente richiesta.
//!
//! I frame arrivano come DMA-BUF (zero copie, se il consumatore li accetta)
//! o in memoria; il callback li riceve in prestito e deve finire di usarli
//! prima di ritornare (il buffer torna al compositor).

use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};
use pipewire as pw;
use pw::spa;
use pw::spa::pod::{Object, Pod, Property, PropertyFlags, Value};

use crate::{FpsLimiter, MonitorInfo};

/// `CLOCK_MONOTONIC` in µs: lo stesso orologio dell'audio (PipeWire).
pub fn now_us() -> i64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: puntatore valido a una struttura locale.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec * 1_000_000 + ts.tv_nsec / 1_000
}

/// Un piano di un DMA-BUF (fd in prestito).
#[derive(Debug, Clone, Copy)]
pub struct DmaPlane {
    pub fd: i32,
    pub offset: u32,
    pub stride: u32,
}

/// Frame in prestito al callback.
pub enum RawFrame<'a> {
    /// Pixel in memoria, righe dall'alto; `rgb_order` = R, G, B, X.
    Memory {
        data: &'a [u8],
        stride: usize,
        width: u32,
        height: u32,
        rgb_order: bool,
    },
    /// DMA-BUF: `fourcc` DRM, modificatore, piani.
    DmaBuf {
        fourcc: u32,
        modifier: u64,
        width: u32,
        height: u32,
        planes: &'a [DmaPlane],
    },
}

/// Callback dei frame: frame e istante (µs, `now_us`). Restituisce `false`
/// se un DMA-BUF non si può usare: la cattura rinegozia in memoria.
pub type OnFrame = Box<dyn FnMut(RawFrame<'_>, i64) -> bool + Send>;

/// Chiamata dopo ogni apertura della sessione (anche le riaperture).
pub type OnOpen = std::sync::Arc<dyn Fn() + Send + Sync>;

/// Cosa chiedere a PipeWire.
#[derive(Clone)]
pub struct CaptureOptions {
    pub fps: u32,
    /// Il consumatore accetta DMA-BUF (encoder VAAPI).
    pub dmabuf: bool,
    /// File del token di ripristino del portale.
    pub token_file: PathBuf,
    /// Es. niri: una sessione nuova di "Dynamic Cast Target" parte vuota e
    /// va ripuntata sulla finestra del gioco.
    pub on_open: Option<OnOpen>,
}

/// Sorgente scelta nel portale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Source {
    pub width: u32,
    pub height: u32,
    /// Finestra invece di schermo (o "dynamic cast" di niri).
    pub window: bool,
}

#[derive(Default)]
struct Stats {
    arrived: AtomicU64,
    delivered: AtomicU64,
    errors: AtomicU64,
    last_error: Mutex<Option<String>>,
    /// "dmabuf" o "memoria", dal primo frame.
    kind: Mutex<&'static str>,
}

/// Cattura del portale. La sessione (e l'icona di condivisione del
/// desktop) resta aperta solo mentre serve: spenta da più di [`IDLE_CLOSE`]
/// si chiude, riaccesa si riapre col token salvato, senza chiedere.
/// Si ferma del tutto al drop.
pub struct PortalCapture {
    source: Source,
    active: Arc<AtomicBool>,
    stats: Arc<Stats>,
    /// Stato voluto per il thread che apre e chiude la sessione.
    want: WantCell,
    keeper: Option<JoinHandle<()>>,
}

/// Dopo quanto tempo senza gioco si chiude la sessione (un alt-tab breve
/// non la chiude).
const IDLE_CLOSE: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Want {
    On,
    Off,
    /// Spenta e chiusa subito (gioco chiuso: niente attesa).
    Close,
    Quit,
}

/// L'utente ha chiuso il selettore del portale (o non ha risposto): non si
/// richiede da soli.
#[derive(Debug)]
pub struct PickCancelled;

impl std::fmt::Display for PickCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("scelta dello schermo annullata")
    }
}

impl std::error::Error for PickCancelled {}

/// Riaperture dopo uno stream caduto, per ogni gioco: chi ferma apposta la
/// condivisione dal desktop non deve vederla ripartire all'infinito.
const MAX_REOPEN: u32 = 3;
/// Attesa prima di riaprire dopo un errore.
const REOPEN_WAIT: Duration = Duration::from_secs(3);

type WantCell = Arc<(Mutex<Want>, Condvar)>;

/// Sessione del portale aperta con il suo stream PipeWire.
struct Live {
    /// Stream caduto (PipeWire riavviato, sessione chiusa dal desktop).
    dead: Arc<AtomicBool>,
    pw_quit: pw::channel::Sender<()>,
    pw_thread: Option<JoinHandle<()>>,
    portal_quit: Option<async_channel::Sender<()>>,
    portal_thread: Option<JoinHandle<()>>,
}

impl Drop for Live {
    fn drop(&mut self) {
        let _ = self.pw_quit.send(());
        if let Some(t) = self.pw_thread.take() {
            let _ = t.join();
        }
        drop(self.portal_quit.take());
        if let Some(t) = self.portal_thread.take() {
            let _ = t.join();
        }
    }
}

/// File che ricorda la misura dell'ultima sorgente (per le impostazioni).
fn source_file() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))?;
    Some(base.join("clipping").join("sorgente"))
}

fn remember_source(s: Source) {
    // Misura finta (Dynamic Cast vuota di niri): non serve alle impostazioni.
    if s.width < 64 || s.height < 64 {
        return;
    }
    if let Some(p) = source_file() {
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let _ = std::fs::write(p, format!("{} {}", s.width, s.height));
    }
}

/// Su Linux il "monitor" è la sorgente scelta nel portale: si restituisce
/// l'ultima vista (vuoto prima della prima registrazione).
pub fn list_monitors() -> Vec<MonitorInfo> {
    let Some(text) = source_file().and_then(|p| std::fs::read_to_string(p).ok()) else {
        return Vec::new();
    };
    let mut it = text
        .split_whitespace()
        .filter_map(|n| n.parse::<u32>().ok());
    match (it.next(), it.next()) {
        (Some(w), Some(h)) if w > 0 && h > 0 => vec![MonitorInfo {
            id: "portale".into(),
            name: "Sorgente scelta".into(),
            width: w,
            height: h,
            primary: true,
        }],
        _ => Vec::new(),
    }
}

/// Dimentica la sorgente scelta: al prossimo avvio il portale richiede.
pub fn forget_source(token_file: &Path) {
    let _ = std::fs::remove_file(token_file);
}

/// Apre sessione e stream. Il callback è condiviso tra una sessione e
/// l'altra.
fn open_live(
    opts: &CaptureOptions,
    on_frame: &Arc<Mutex<OnFrame>>,
    active: &Arc<AtomicBool>,
    stats: &Arc<Stats>,
    want: &WantCell,
    cancelled: &dyn Fn() -> bool,
) -> Result<(Live, Source)> {
    let token = std::fs::read_to_string(&opts.token_file)
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(OwnedFd, u32, Source)>>();
    let (quit_tx, quit_rx) = async_channel::bounded::<()>(1);
    let token_file = opts.token_file.clone();
    let portal_thread = thread::Builder::new()
        .name("clipping-portal".into())
        .spawn(move || {
            futures_lite::future::block_on(portal_session(token, token_file, ready_tx, quit_rx));
        })
        .context("avvio thread del portale")?;
    // Il portale può mostrare una finestra all'utente: si aspetta a lungo.
    // niri con "Dynamic Cast Target" non risponde finché la destinazione è
    // vuota: intanto si richiama `on_open` (ripunta la finestra del gioco).
    let deadline = Instant::now() + Duration::from_secs(300);
    let (fd, node, source) = loop {
        match ready_rx.recv_timeout(Duration::from_millis(500)) {
            Ok(Ok(v)) => break v,
            Ok(Err(e)) => {
                let _ = portal_thread.join();
                return Err(e);
            }
            Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() < deadline && !cancelled() => {
                if let Some(f) = &opts.on_open {
                    f();
                }
            }
            Err(_) => {
                drop(quit_tx);
                return Err(anyhow::Error::new(PickCancelled)
                    .context("nessuna risposta dal portale di cattura dello schermo"));
            }
        }
    };
    remember_source(source);
    let (pw_quit, pw_quit_rx) = pw::channel::channel::<()>();
    let (pw_ready_tx, pw_ready_rx) = mpsc::channel();
    let (a, s) = (active.clone(), stats.clone());
    let shared = on_frame.clone();
    let on_frame: OnFrame =
        Box::new(move |f, t| (shared.lock().unwrap_or_else(|e| e.into_inner()))(f, t));
    let (fps, dmabuf) = (opts.fps, opts.dmabuf);
    let dead = Arc::new(AtomicBool::new(false));
    let (d, w) = (dead.clone(), want.clone());
    let on_dead = move || {
        // Sotto il lucchetto: il keeper non può perdersi la sveglia.
        let _g = w.0.lock().unwrap_or_else(|e| e.into_inner());
        d.store(true, Ordering::Release);
        w.1.notify_all();
    };
    let pw_thread = thread::Builder::new()
        .name("clipping-pw-video".into())
        .spawn(move || {
            if let Err(e) = pw_stream(
                fd,
                node,
                source,
                fps,
                dmabuf,
                a,
                s,
                on_frame,
                on_dead,
                pw_quit_rx,
                &pw_ready_tx,
            ) {
                let _ = pw_ready_tx.send(Err(e));
            }
        })
        .context("avvio thread PipeWire")?;
    let live = Live {
        dead,
        pw_quit,
        pw_thread: Some(pw_thread),
        portal_quit: Some(quit_tx),
        portal_thread: Some(portal_thread),
    };
    pw_ready_rx
        .recv_timeout(Duration::from_secs(10))
        .unwrap_or_else(|_| Err(anyhow!("PipeWire non risponde")))?;
    Ok((live, source))
}

/// Thread che tiene la sessione: la chiude dopo [`IDLE_CLOSE`] spenta, la
/// riapre quando si riaccende o quando lo stream cade. Dopo
/// [`MAX_REOPEN`] errori, o se l'utente annulla, non si ritenta finché il
/// gioco non si chiude: gli alt-tab non riaprono il selettore del portale a
/// metà partita.
fn keeper(
    mut live: Option<Live>,
    opts: CaptureOptions,
    on_frame: Arc<Mutex<OnFrame>>,
    active: Arc<AtomicBool>,
    stats: Arc<Stats>,
    want: WantCell,
) {
    let (lock, cv) = &*want;
    // Errori da quando c'è questo gioco, e fino a quando aspettare.
    let mut failures = 0;
    let mut wait_until: Option<Instant> = None;
    // All'avvio la sessione serve solo a sapere la misura: senza gioco si
    // chiude subito. Dopo il primo gioco si aspetta [`IDLE_CLOSE`].
    let mut grace = Duration::ZERO;
    loop {
        let mut w = lock.lock().unwrap_or_else(|e| e.into_inner());
        if live
            .as_ref()
            .is_some_and(|l| l.dead.load(Ordering::Acquire))
        {
            // Il drop aspetta il thread di PipeWire: senza lucchetto.
            drop(w);
            live = None;
            failures += 1;
            wait_until = Some(Instant::now() + REOPEN_WAIT);
            continue;
        }
        match *w {
            Want::Quit => return,
            Want::On if live.is_none() && failures <= MAX_REOPEN => {
                if let Some(left) = wait_until
                    .map(|t| t.saturating_duration_since(Instant::now()))
                    .filter(|d| !d.is_zero())
                {
                    drop(cv.wait_timeout(w, left));
                    continue;
                }
                drop(w);
                // Gioco chiuso o uscita durante l'attesa: si smette di aspettare.
                let cancelled = || {
                    matches!(
                        *lock.lock().unwrap_or_else(|e| e.into_inner()),
                        Want::Quit | Want::Close
                    )
                };
                match open_live(&opts, &on_frame, &active, &stats, &want, &cancelled) {
                    Ok((l, _)) => {
                        live = Some(l);
                        grace = IDLE_CLOSE;
                        if let Some(f) = &opts.on_open {
                            f();
                        }
                    }
                    Err(e) => {
                        failures = if e.is::<PickCancelled>() {
                            MAX_REOPEN + 1
                        } else {
                            failures + 1
                        };
                        wait_until = Some(Instant::now() + REOPEN_WAIT);
                        note_error(&stats, format!("riapertura portale: {e:#}"));
                    }
                }
                continue;
            }
            Want::On => {
                grace = IDLE_CLOSE;
                w = cv.wait(w).unwrap_or_else(|e| e.into_inner());
            }
            Want::Close => {
                failures = 0;
                wait_until = None;
                *w = Want::Off;
                drop(w);
                live = None;
                continue;
            }
            Want::Off => {
                if live.is_none() {
                    w = cv.wait(w).unwrap_or_else(|e| e.into_inner());
                } else {
                    let (g, t) = cv
                        .wait_timeout_while(w, grace, |w| *w == Want::Off)
                        .unwrap_or_else(|e| e.into_inner());
                    w = g;
                    if t.timed_out() {
                        drop(w);
                        live = None;
                        continue;
                    }
                }
            }
        }
        drop(w);
    }
}

impl PortalCapture {
    /// Apre il portale (con il token salvato, se c'è) e avvia lo stream. La
    /// cattura parte ferma: `set_active(true)` per ricevere frame.
    pub fn start(opts: CaptureOptions, on_frame: OnFrame) -> Result<PortalCapture> {
        let on_frame = Arc::new(Mutex::new(on_frame));
        let active = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(Stats::default());
        let want: WantCell = Arc::new((Mutex::new(Want::Off), Condvar::new()));
        let (live, source) = open_live(&opts, &on_frame, &active, &stats, &want, &|| false)?;
        let (a, s, w) = (active.clone(), stats.clone(), want.clone());
        let keeper = thread::Builder::new()
            .name("clipping-portal-keeper".into())
            .spawn(move || keeper(Some(live), opts, on_frame, a, s, w))
            .context("avvio thread sessione portale")?;
        Ok(PortalCapture {
            source,
            active,
            stats,
            want,
            keeper: Some(keeper),
        })
    }

    pub fn source(&self) -> Source {
        self.source
    }

    /// Accende o spegne la cattura. Spenta a lungo chiude la sessione del
    /// portale (icona di condivisione spenta, niente lavoro); riaccesa la
    /// riapre in sottofondo.
    pub fn set_active(&self, on: bool) {
        self.active.store(on, Ordering::Release);
        self.send(if on { Want::On } else { Want::Off });
    }

    /// Spegne e chiude la sessione subito (es. gioco chiuso), senza
    /// l'attesa usata per i cambi di finestra brevi.
    pub fn close_now(&self) {
        self.active.store(false, Ordering::Release);
        self.send(Want::Close);
    }

    fn send(&self, w: Want) {
        let (lock, cv) = &*self.want;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *g != Want::Quit {
            *g = w;
        }
        cv.notify_all();
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    /// Stato in una riga per il log.
    pub fn health(&self) -> String {
        let s = &self.stats;
        format!(
            "portale {}x{}{}, {}, {} frame arrivati, {} consegnati, {} errori, ultimo errore: {}",
            self.source.width,
            self.source.height,
            if self.source.window {
                " (finestra)"
            } else {
                ""
            },
            *s.kind.lock().unwrap_or_else(|e| e.into_inner()),
            s.arrived.load(Ordering::Relaxed),
            s.delivered.load(Ordering::Relaxed),
            s.errors.load(Ordering::Relaxed),
            s.last_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_deref()
                .unwrap_or("nessuno")
        )
    }

    /// Annota un errore del consumatore (es. conversione fallita).
    pub fn note_error(&self, e: String) {
        note_error(&self.stats, e);
    }
}

fn note_error(stats: &Stats, e: String) {
    stats.errors.fetch_add(1, Ordering::Relaxed);
    *stats.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
}

impl Drop for PortalCapture {
    fn drop(&mut self) {
        self.send(Want::Quit);
        if let Some(t) = self.keeper.take() {
            let _ = t.join();
        }
    }
}

/// Sessione del portale: la apre, manda fd e nodo, poi la tiene viva fino a
/// `quit` (chiuso il canale = fine).
async fn portal_session(
    token: Option<String>,
    token_file: PathBuf,
    ready: mpsc::Sender<Result<(OwnedFd, u32, Source)>>,
    quit: async_channel::Receiver<()>,
) {
    let result = async {
        let proxy = Screencast::new().await.context(
            "portale ScreenCast non disponibile: installa il backend del desktop \
                 (niri/GNOME: xdg-desktop-portal-gnome, KDE: xdg-desktop-portal-kde, \
                 Hyprland: xdg-desktop-portal-hyprland)",
        )?;
        let session = proxy.create_session().await.context("sessione portale")?;
        let types = proxy
            .available_source_types()
            .await
            .unwrap_or(SourceType::Monitor.into());
        let cursors = proxy.available_cursor_modes().await.unwrap_or_default();
        // Cursore escluso come su Windows (i giochi lo disegnano da soli).
        let cursor = if cursors.contains(CursorMode::Hidden) {
            CursorMode::Hidden
        } else {
            CursorMode::Embedded
        };
        let wanted = types & (SourceType::Monitor | SourceType::Window);
        let attempt = |token: Option<String>| {
            let proxy = &proxy;
            let session = &session;
            async move {
                proxy
                    .select_sources(
                        session,
                        cursor,
                        if wanted.is_empty() {
                            SourceType::Monitor.into()
                        } else {
                            wanted
                        },
                        false,
                        token.as_deref(),
                        PersistMode::ExplicitlyRevoked,
                    )
                    .await?
                    .response()?;
                let streams = proxy.start(session, None).await?.response()?;
                Ok::<_, ashpd::Error>(streams)
            }
        };
        let streams = attempt(token).await.map_err(|e| match e {
            ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled) => {
                anyhow::Error::new(PickCancelled)
            }
            e => anyhow!("scelta dello schermo non riuscita: {e}"),
        })?;
        if let Some(t) = streams.restore_token() {
            if let Some(d) = token_file.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            // Solo l'utente: il token riapre la cattura senza chiedere.
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&token_file)
            {
                let _ = f.write_all(t.as_bytes());
            }
        }
        let stream = streams
            .streams()
            .first()
            .ok_or_else(|| anyhow!("il portale non ha dato nessuno stream"))?;
        let (w, h) = stream.size().unwrap_or((1920, 1080));
        let source = Source {
            width: w.max(2) as u32,
            height: h.max(2) as u32,
            window: stream.source_type() == Some(SourceType::Window),
        };
        let fd = proxy
            .open_pipe_wire_remote(&session)
            .await
            .context("apertura PipeWire dal portale")?;
        Ok::<_, anyhow::Error>((fd, stream.pipe_wire_node_id(), source, session))
    }
    .await;
    match result {
        Ok((fd, node, source, session)) => {
            let _ = ready.send(Ok((fd, node, source)));
            // Fino alla fine della cattura (canale chiuso).
            let _ = quit.recv().await;
            let _ = session.close().await;
        }
        Err(e) => {
            let _ = ready.send(Err(e));
        }
    }
}

/// Formati video accettati, in ordine di preferenza.
const FORMATS: [spa::param::video::VideoFormat; 4] = [
    spa::param::video::VideoFormat::BGRx,
    spa::param::video::VideoFormat::BGRA,
    spa::param::video::VideoFormat::RGBx,
    spa::param::video::VideoFormat::RGBA,
];

/// `fourcc` DRM per un formato di PipeWire.
fn drm_fourcc(f: spa::param::video::VideoFormat) -> Option<u32> {
    const fn code(s: &[u8; 4]) -> u32 {
        (s[0] as u32) | ((s[1] as u32) << 8) | ((s[2] as u32) << 16) | ((s[3] as u32) << 24)
    }
    use spa::param::video::VideoFormat as F;
    Some(match f {
        F::BGRx => code(b"XR24"),
        F::BGRA => code(b"AR24"),
        F::RGBx => code(b"XB24"),
        F::RGBA => code(b"AB24"),
        _ => return None,
    })
}

/// Pod EnumFormat: con `modifier` = DMA-BUF con quel modificatore,
/// altrimenti memoria.
fn format_pod(source: Source, fps: u32, modifier: Option<u64>) -> Result<Vec<u8>> {
    use spa::param::format::{FormatProperties as P, MediaSubtype, MediaType};
    use spa::pod::{ChoiceValue, property};
    use spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Fraction, Id, Rectangle};
    let mut props = vec![
        property!(P::MediaType, Id, MediaType::Video),
        property!(P::MediaSubtype, Id, MediaSubtype::Raw),
        Property {
            key: P::VideoFormat.as_raw(),
            flags: PropertyFlags::empty(),
            value: Value::Choice(ChoiceValue::Id(Choice(
                ChoiceFlags::empty(),
                ChoiceEnum::Enum {
                    default: Id(FORMATS[0].as_raw()),
                    alternatives: FORMATS.iter().map(|f| Id(f.as_raw())).collect(),
                },
            ))),
        },
    ];
    if let Some(m) = modifier {
        props.push(Property {
            key: P::VideoModifier.as_raw(),
            flags: PropertyFlags::MANDATORY,
            value: Value::Long(m as i64),
        });
    }
    props.push(Property {
        key: P::VideoSize.as_raw(),
        flags: PropertyFlags::empty(),
        value: Value::Choice(ChoiceValue::Rectangle(Choice(
            ChoiceFlags::empty(),
            ChoiceEnum::Range {
                default: Rectangle {
                    width: source.width,
                    height: source.height,
                },
                min: Rectangle {
                    width: 1,
                    height: 1,
                },
                max: Rectangle {
                    width: 8192,
                    height: 8192,
                },
            },
        ))),
    });
    props.push(Property {
        key: P::VideoFramerate.as_raw(),
        flags: PropertyFlags::empty(),
        value: Value::Choice(ChoiceValue::Fraction(Choice(
            ChoiceFlags::empty(),
            ChoiceEnum::Range {
                default: Fraction {
                    num: fps.max(1),
                    denom: 1,
                },
                min: Fraction { num: 0, denom: 1 },
                max: Fraction {
                    num: 1000,
                    denom: 1,
                },
            },
        ))),
    });
    let obj = Object {
        type_: spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: spa::param::ParamType::EnumFormat.as_raw(),
        properties: props,
    };
    serialize(Value::Object(obj))
}

/// Pod Buffers con i tipi di memoria accettati.
fn buffers_pod(dmabuf: bool) -> Result<Vec<u8>> {
    let mut mask = (1 << spa::sys::SPA_DATA_MemFd) | (1 << spa::sys::SPA_DATA_MemPtr);
    if dmabuf {
        mask |= 1 << spa::sys::SPA_DATA_DmaBuf;
    }
    let obj = Object {
        type_: spa::sys::SPA_TYPE_OBJECT_ParamBuffers,
        id: spa::sys::SPA_PARAM_Buffers,
        properties: vec![Property {
            key: spa::sys::SPA_PARAM_BUFFERS_dataType,
            flags: PropertyFlags::empty(),
            value: Value::Int(mask),
        }],
    };
    serialize(Value::Object(obj))
}

fn serialize(v: Value) -> Result<Vec<u8>> {
    let (cursor, _) =
        spa::pod::serialize::PodSerializer::serialize(std::io::Cursor::new(Vec::new()), &v)
            .map_err(|e| anyhow!("pod: {e:?}"))?;
    Ok(cursor.into_inner())
}

struct StreamData {
    format: spa::param::video::VideoInfoRaw,
    has_format: bool,
    active: Arc<AtomicBool>,
    stats: Arc<Stats>,
    limiter: FpsLimiter,
    on_frame: OnFrame,
    dmabuf: bool,
    source: Source,
    fps: u32,
}

#[allow(clippy::too_many_arguments)]
fn pw_stream(
    fd: OwnedFd,
    node: u32,
    source: Source,
    fps: u32,
    dmabuf: bool,
    active: Arc<AtomicBool>,
    stats: Arc<Stats>,
    on_frame: OnFrame,
    on_dead: impl Fn() + 'static,
    quit: pw::channel::Receiver<()>,
    ready: &mpsc::Sender<Result<()>>,
) -> Result<()> {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(pw::init);
    let mainloop = pw::main_loop::MainLoopRc::new(None)?;
    let context = pw::context::ContextRc::new(&mainloop, None)?;
    let core = context
        .connect_fd_rc(fd, None)
        .context("connessione a PipeWire (portale)")?;
    let _quit = quit.attach(mainloop.loop_(), {
        let ml = mainloop.clone();
        move |_| ml.quit()
    });
    let props = pw::properties::properties! {
        *pw::keys::MEDIA_TYPE => "Video",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
        *pw::keys::APP_NAME => "Clipping",
    };
    let stream = pw::stream::StreamBox::new(&core, "Clipping (schermo)", props)?;
    let data = StreamData {
        format: Default::default(),
        has_format: false,
        active,
        stats: stats.clone(),
        limiter: FpsLimiter::new(fps),
        on_frame,
        dmabuf,
        source,
        fps,
    };
    let err_stats = stats.clone();
    let closing = std::rc::Rc::new(std::cell::Cell::new(false));
    let ours = closing.clone();
    let _listener = stream
        .add_local_listener_with_user_data(data)
        .state_changed(move |_, _, old, new| {
            use pw::stream::StreamState as S;
            if ours.get() {
                return;
            }
            match new {
                S::Error(e) => {
                    note_error(&err_stats, format!("stream: {e}"));
                    on_dead();
                }
                S::Unconnected if matches!(old, S::Paused | S::Streaming) => {
                    note_error(&err_stats, "stream chiuso dal desktop".into());
                    on_dead();
                }
                _ => {}
            }
        })
        .param_changed(|stream, d, id, param| {
            let Some(param) = param else { return };
            if id != spa::param::ParamType::Format.as_raw() {
                return;
            }
            if d.format.parse(param).is_err() {
                return;
            }
            d.has_format = true;
            if let Ok(bytes) = buffers_pod(d.dmabuf)
                && let Some(pod) = Pod::from_bytes(&bytes)
            {
                let _ = stream.update_params(&mut [pod]);
            }
        })
        .process(|stream, d| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            d.stats.arrived.fetch_add(1, Ordering::Relaxed);
            if !d.has_format || !d.active.load(Ordering::Acquire) {
                return;
            }
            // Istante sulla griglia a fps costanti (vedi accept_on_grid).
            let Some(t) = d.limiter.accept_on_grid(now_us()) else {
                return;
            };
            let size = d.format.size();
            let (w, h) = (size.width, size.height);
            let vf = d.format.format();
            let datas = buffer.datas_mut();
            let Some(first) = datas.first() else { return };
            if first.type_() == spa::buffer::DataType::DmaBuf {
                let Some(fourcc) = drm_fourcc(vf) else {
                    note_error(&d.stats, format!("formato {vf:?} non gestito"));
                    return;
                };
                let planes: Vec<DmaPlane> = datas
                    .iter()
                    .map(|p| DmaPlane {
                        fd: p.fd(),
                        offset: p.chunk().offset(),
                        stride: p.chunk().stride().max(0) as u32,
                    })
                    .collect();
                *d.stats.kind.lock().unwrap_or_else(|e| e.into_inner()) = "dmabuf";
                let ok = (d.on_frame)(
                    RawFrame::DmaBuf {
                        fourcc,
                        modifier: d.format.modifier(),
                        width: w,
                        height: h,
                        planes: &planes,
                    },
                    t,
                );
                if ok {
                    d.stats.delivered.fetch_add(1, Ordering::Relaxed);
                } else if d.dmabuf {
                    // DMA-BUF non importabile: si rinegozia in memoria.
                    d.dmabuf = false;
                    note_error(&d.stats, "DMA-BUF rifiutato, passo alla memoria".into());
                    if let Ok(bytes) = format_pod(d.source, d.fps, None)
                        && let Some(pod) = Pod::from_bytes(&bytes)
                    {
                        let _ = stream.update_params(&mut [pod]);
                    }
                }
                return;
            }
            let rgb_order = matches!(
                vf,
                spa::param::video::VideoFormat::RGBx | spa::param::video::VideoFormat::RGBA
            );
            let data = &mut datas[0];
            let chunk_off = data.chunk().offset() as usize;
            let stride = data.chunk().stride().max(0) as usize;
            let stride = if stride == 0 { w as usize * 4 } else { stride };
            // Frame vuoto (corrotto o solo metadati del cursore).
            if data.chunk().size() == 0 {
                return;
            }
            let Some(bytes) = data.data() else { return };
            let need = chunk_off + stride * h as usize;
            if bytes.len() < need {
                note_error(&d.stats, "frame in memoria troppo corto".into());
                return;
            }
            *d.stats.kind.lock().unwrap_or_else(|e| e.into_inner()) = "memoria";
            let _ = (d.on_frame)(
                RawFrame::Memory {
                    data: &bytes[chunk_off..need],
                    stride,
                    width: w,
                    height: h,
                    rgb_order,
                },
                t,
            );
            d.stats.delivered.fetch_add(1, Ordering::Relaxed);
        })
        .register()?;

    // Prima DMA-BUF lineare (se accettato), poi memoria.
    let mut pods = Vec::new();
    if dmabuf {
        pods.push(format_pod(source, fps, Some(DRM_FORMAT_MOD_LINEAR))?);
    }
    pods.push(format_pod(source, fps, None)?);
    let mut params: Vec<&Pod> = pods
        .iter()
        .map(|b| Pod::from_bytes(b).ok_or_else(|| anyhow!("pod formato")))
        .collect::<Result<_>>()?;
    stream.connect(
        spa::utils::Direction::Input,
        Some(node),
        pw::stream::StreamFlags::AUTOCONNECT | pw::stream::StreamFlags::MAP_BUFFERS,
        &mut params,
    )?;
    let _ = ready.send(Ok(()));
    mainloop.run();
    closing.set(true);
    let _ = stream.disconnect();
    Ok(())
}

/// `DRM_FORMAT_MOD_LINEAR`.
const DRM_FORMAT_MOD_LINEAR: u64 = 0;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pods_serialize() {
        let s = Source {
            width: 1920,
            height: 1080,
            window: false,
        };
        let a = format_pod(s, 60, Some(0)).unwrap();
        let b = format_pod(s, 60, None).unwrap();
        assert!(Pod::from_bytes(&a).is_some());
        assert!(a.len() > b.len());
        assert!(Pod::from_bytes(&buffers_pod(true).unwrap()).is_some());
    }

    #[test]
    fn fourcc_matches_drm() {
        assert_eq!(
            drm_fourcc(spa::param::video::VideoFormat::BGRx),
            Some(0x3432_5258)
        );
    }
}
