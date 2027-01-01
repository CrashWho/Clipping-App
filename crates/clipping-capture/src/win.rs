//! Parte Windows comune: orologio, monitor, sink dei frame e `Capture`.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{ERROR_SUCCESS, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW,
    HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
use windows::Win32::UI::Shell::{
    QUNS_BUSY, QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GA_ROOT, GetAncestor, GetForegroundWindow, GetWindowRect, IsIconic, WindowFromPoint,
};
use windows::core::{BOOL, Interface, PCWSTR};

use crate::{
    Backend, CaptureHealth, FpsLimiter, MonitorInfo, POOL_SIZE, ReturnGuard, StallGuard, Target,
    WATCHDOG_TIMEOUT_US, Watchdog, amd, dxgi, wgc,
};

/// `MONITORINFOF_PRIMARY` (WinUser.h).
const MONITORINFOF_PRIMARY: u32 = 1;
/// Periodo del thread di controllo (watchdog e stop).
const CONTROL_TICK: Duration = Duration::from_millis(250);

/// Frame BGRA8 sul device passato a [`Capture::start`].
///
/// La texture appartiene a un pool interno di [`POOL_SIZE`] texture riusate a
/// rotazione: resta valida dopo il ritorno della callback, ma il consumatore
/// deve aver finito di usarla prima che il pool faccia il giro (cioè entro i
/// successivi `POOL_SIZE - 1` frame).
#[derive(Clone)]
pub struct Frame {
    pub texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    /// QueryPerformanceCounter in µs (stesso orologio di [`now_us`]).
    pub time_us: i64,
}

fn qpc_frequency() -> i64 {
    static FREQ: OnceLock<i64> = OnceLock::new();
    *FREQ.get_or_init(|| {
        let mut f = 0i64;
        // Non fallisce mai da Windows XP in poi.
        let _ = unsafe { QueryPerformanceFrequency(&mut f) };
        f.max(1)
    })
}

/// Converte tick QPC in µs.
pub(crate) fn qpc_ticks_to_us(ticks: i64) -> i64 {
    (i128::from(ticks) * 1_000_000 / i128::from(qpc_frequency())) as i64
}

/// Istante corrente: QueryPerformanceCounter in µs. Stesso orologio di `Frame::time_us`.
pub fn now_us() -> i64 {
    let mut c = 0i64;
    let _ = unsafe { QueryPerformanceCounter(&mut c) };
    qpc_ticks_to_us(c)
}

fn wide_to_string(w: &[u16]) -> String {
    let end = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..end])
}

struct RawMonitor {
    handle: HMONITOR,
    id: String,
    primary: bool,
    rect_size: (u32, u32),
}

fn enum_monitors() -> Vec<RawMonitor> {
    unsafe extern "system" fn collect(h: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        // SAFETY: `data` punta al Vec passato sotto, vivo per tutta la chiamata.
        let v = unsafe { &mut *(data.0 as *mut Vec<HMONITOR>) };
        v.push(h);
        BOOL(1)
    }
    let mut handles: Vec<HMONITOR> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut handles as *mut Vec<HMONITOR> as isize),
        );
    }
    handles
        .into_iter()
        .filter_map(|handle| {
            let mut mi = MONITORINFOEXW::default();
            mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
            let ok = unsafe {
                GetMonitorInfoW(handle, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO)
            };
            if !ok.as_bool() {
                return None;
            }
            let r = mi.monitorInfo.rcMonitor;
            Some(RawMonitor {
                handle,
                id: wide_to_string(&mi.szDevice),
                primary: mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
                rect_size: (
                    (r.right - r.left).max(0) as u32,
                    (r.bottom - r.top).max(0) as u32,
                ),
            })
        })
        .collect()
}

/// Risoluzione fisica corrente (indipendente dal DPI awareness del processo).
fn mode_size(id: &str) -> Option<(u32, u32)> {
    let wide: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
    let mut dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let ok = unsafe { EnumDisplaySettingsW(PCWSTR(wide.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm) };
    ok.as_bool().then_some((dm.dmPelsWidth, dm.dmPelsHeight))
}

/// Nome device GDI → nome commerciale del monitor (EDID), dove disponibile.
fn friendly_names() -> HashMap<String, String> {
    let mut map = HashMap::new();
    unsafe {
        let (mut np, mut nm) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm) != ERROR_SUCCESS {
            return map;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut np,
            paths.as_mut_ptr(),
            &mut nm,
            modes.as_mut_ptr(),
            None,
        ) != ERROR_SUCCESS
        {
            return map;
        }
        paths.truncate(np as usize);
        for p in &paths {
            let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: p.sourceInfo.adapterId,
                    id: p.sourceInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 {
                continue;
            }
            let mut tgt = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                    size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                    adapterId: p.targetInfo.adapterId,
                    id: p.targetInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut tgt.header) != 0 {
                continue;
            }
            let name = wide_to_string(&tgt.monitorFriendlyDeviceName);
            if !name.is_empty() {
                map.insert(wide_to_string(&src.viewGdiDeviceName), name);
            }
        }
    }
    map
}

/// Elenca i monitor attivi con la risoluzione fisica corrente.
pub fn list_monitors() -> Vec<MonitorInfo> {
    let names = friendly_names();
    enum_monitors()
        .into_iter()
        .map(|m| {
            let (width, height) = mode_size(&m.id).unwrap_or(m.rect_size);
            MonitorInfo {
                name: names.get(&m.id).cloned().unwrap_or_else(|| m.id.clone()),
                id: m.id,
                width,
                height,
                primary: m.primary,
            }
        })
        .collect()
}

fn is_foreground(hwnd: isize) -> bool {
    unsafe { GetForegroundWindow() }.0 as isize == hwnd
}

fn is_minimized(hwnd: isize) -> bool {
    unsafe { IsIconic(HWND(hwnd as *mut c_void)) }.as_bool()
}

/// `true` se a schermo si vede davvero il gioco. Il primo piano da solo non
/// basta: dopo un alt-tab da schermo intero esclusivo Windows può dare per
/// attiva la finestra del gioco mentre il monitor mostra ancora il desktop.
fn on_screen(hwnd: isize) -> bool {
    if !is_foreground(hwnd) || is_minimized(hwnd) {
        return false;
    }
    let Some((_, m)) = covered_monitor(hwnd) else {
        return false;
    };
    // Per Windows c'è un'app a schermo intero (barra delle applicazioni sotto).
    // SAFETY: nessun argomento.
    let state = unsafe { SHQueryUserNotificationState() };
    if !matches!(state, Ok(QUNS_BUSY | QUNS_RUNNING_D3D_FULL_SCREEN)) {
        return false;
    }
    // Niente sopra il gioco al centro e in basso, dove sta la barra.
    let game = HWND(hwnd as *mut c_void);
    let x = (m.left + m.right) / 2;
    [(m.top + m.bottom) / 2, m.bottom - 4]
        .into_iter()
        // SAFETY: solo handle e coordinate, nessun puntatore.
        .all(|y| unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) } == game)
}

/// Nome device GDI e area del monitor che la finestra copre per intero.
fn covered_monitor(hwnd: isize) -> Option<(String, RECT)> {
    let hwnd = HWND(hwnd as *mut c_void);
    let mut r = RECT::default();
    let mut mi = MONITORINFOEXW::default();
    mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: strutture locali con la loro dimensione.
    unsafe {
        GetWindowRect(hwnd, &mut r).ok()?;
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(monitor, &mut mi as *mut MONITORINFOEXW as *mut MONITORINFO)
            .as_bool()
            .then_some(())?;
    }
    let m = mi.monitorInfo.rcMonitor;
    (r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom)
        .then(|| (wide_to_string(&mi.szDevice), m))
}

/// Trova il monitor per `id` (nome device GDI); `None` → primario.
fn find_monitor(id: Option<&str>) -> Result<(HMONITOR, String)> {
    let monitors = enum_monitors();
    let found = match id {
        Some(id) => monitors.iter().find(|m| m.id.eq_ignore_ascii_case(id)),
        None => monitors.iter().find(|m| m.primary).or(monitors.first()),
    };
    found
        .map(|m| (m.handle, m.id.clone()))
        .ok_or_else(|| anyhow!("monitor non trovato: {}", id.unwrap_or("<primario>")))
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Contatori condivisi tra backend e `Capture::health`.
#[derive(Default)]
pub(crate) struct Stats {
    /// Frame arrivati dal backend, prima del limite di fps.
    arrived: AtomicU64,
    /// Tempo speso nel callback WGC per frame (somma e massimo, µs).
    handler_total_us: AtomicU64,
    handler_max_us: AtomicU64,
    /// Ritardo tra la presentazione del frame e il nostro callback (somma, µs).
    latency_total_us: AtomicU64,
    timed: AtomicU64,
    frames: AtomicU64,
    errors: AtomicU64,
    last_error: Mutex<Option<String>>,
    /// Vedi `CaptureHealth::reopened` e `CaptureHealth::stalled`.
    reopened: AtomicU64,
    hidden: AtomicU64,
    /// Frame arrivati da WGC mentre si riprende lo schermo (non registrati).
    window_frames: AtomicU64,
    stalled: AtomicBool,
}

impl Stats {
    pub(crate) fn record_error(&self, e: impl std::fmt::Display) {
        self.errors.fetch_add(1, Ordering::Relaxed);
        *lock(&self.last_error) = Some(format!("{e:#}"));
    }
}

/// Riceve le texture dai backend, applica il limite di fps, le copia nel pool
/// interno e chiama la callback dell'utente.
pub(crate) struct FrameSink {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    pool: Vec<ID3D11Texture2D>,
    pool_size: (u32, u32),
    next: usize,
    limiter: FpsLimiter,
    watchdog: Arc<Mutex<Watchdog>>,
    stats: Arc<Stats>,
    /// Bersaglio cambiato ma sessione vecchia ancora aperta: i suoi frame non
    /// devono finire nel buffer del gioco nuovo.
    stale: Arc<AtomicBool>,
    /// Gioco ripreso dallo schermo (HWND, 0 = no): i frame passano solo
    /// mentre è in primo piano, così il desktop non finisce mai nella clip.
    only_foreground: Arc<AtomicIsize>,
    /// Il thread di controllo ha visto il gioco a schermo (`on_screen`) da
    /// quando è tornato in primo piano. Si azzera appena lo perde.
    shown: Arc<AtomicBool>,
    on_frame: Box<dyn FnMut(Frame) + Send>,
}

impl FrameSink {
    /// `src` deve stare sullo stesso device. Il contenuto viene copiato prima di
    /// tornare, quindi il chiamante può rilasciare subito la sorgente. Gli errori
    /// finiscono nelle statistiche (`Capture::health`).
    pub(crate) fn push(&mut self, src: &ID3D11Texture2D, time_us: i64) {
        if let Err(e) = self.try_push(src, time_us) {
            self.stats.record_error(e);
        }
    }

    /// Frame da WGC. Se il gioco è ripreso dallo schermo la finestra si tiene
    /// aperta solo per sapere quando torna a mandare frame: si contano e basta.
    pub(crate) fn push_wgc(&mut self, src: &ID3D11Texture2D, time_us: i64) {
        if self.only_foreground.load(Ordering::Acquire) != 0 {
            self.stats.window_frames.fetch_add(1, Ordering::Relaxed);
            return;
        }
        self.push(src, time_us);
    }

    pub(crate) fn record_error(&self, e: impl std::fmt::Display) {
        self.stats.record_error(e);
    }

    /// Durata del callback WGC e ritardo dalla presentazione del frame.
    pub(crate) fn record_timing(&self, handler_us: i64, latency_us: i64) {
        let h = handler_us.max(0) as u64;
        self.stats.handler_total_us.fetch_add(h, Ordering::Relaxed);
        self.stats.handler_max_us.fetch_max(h, Ordering::Relaxed);
        self.stats
            .latency_total_us
            .fetch_add(latency_us.max(0) as u64, Ordering::Relaxed);
        self.stats.timed.fetch_add(1, Ordering::Relaxed);
    }

    fn try_push(&mut self, src: &ID3D11Texture2D, time_us: i64) -> Result<()> {
        lock(&self.watchdog).on_frame(now_us());
        self.stats.arrived.fetch_add(1, Ordering::Relaxed);
        if self.stale.load(Ordering::Acquire) {
            return Ok(());
        }
        let game = self.only_foreground.load(Ordering::Acquire);
        if game != 0 {
            if !is_foreground(game) {
                self.shown.store(false, Ordering::Release);
            }
            if !self.shown.load(Ordering::Acquire) {
                self.stats.hidden.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
        }
        if !self.limiter.accept(time_us) {
            return Ok(());
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            && desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        {
            bail!("formato sorgente non BGRA8: {:?}", desc.Format);
        }
        if self.pool.is_empty() || self.pool_size != (desc.Width, desc.Height) {
            self.recreate_pool(desc.Width, desc.Height)?;
        }
        let texture = self.pool[self.next].clone();
        self.next = (self.next + 1) % POOL_SIZE;
        unsafe { self.context.CopyResource(&texture, src) };
        (self.on_frame)(Frame {
            texture,
            width: desc.Width,
            height: desc.Height,
            time_us,
        });
        self.stats.frames.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Riarma il watchdog (ricreazione del frame pool WGC per cambio dimensione).
    pub(crate) fn rearm_watchdog(&self) {
        lock(&self.watchdog).arm(now_us());
    }

    fn recreate_pool(&mut self, width: u32, height: u32) -> Result<()> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut pool = Vec::with_capacity(POOL_SIZE);
        for _ in 0..POOL_SIZE {
            let mut tex = None;
            unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }
                .context("CreateTexture2D del pool")?;
            pool.push(tex.context("CreateTexture2D senza texture")?);
        }
        self.pool = pool;
        self.pool_size = (width, height);
        self.next = 0;
        Ok(())
    }
}

const BACKEND_WGC: u8 = 0;
const BACKEND_DXGI: u8 = 1;
const BACKEND_WGC_WINDOW: u8 = 2;
const BACKEND_AMD: u8 = 3;

struct Shared {
    stop: AtomicBool,
    backend: AtomicU8,
    stats: Arc<Stats>,
    /// Bersaglio richiesto; il thread di cattura lo segue e lo rimette a
    /// `Idle` (o `Monitor`) se la finestra si chiude o non manda frame.
    target: Mutex<Target>,
    /// Bersaglio effettivamente attivo.
    active: Mutex<Target>,
    /// Vedi `FrameSink::stale`.
    stale: Arc<AtomicBool>,
    /// Richiesta di riaprire la sessione della finestra (vedi
    /// [`Capture::restart_window`]).
    restart: AtomicBool,
}

impl Shared {
    fn set_backend(&self, b: Backend) {
        let v = match b {
            Backend::Wgc => BACKEND_WGC,
            Backend::Dxgi => BACKEND_DXGI,
            Backend::WgcWindow => BACKEND_WGC_WINDOW,
            Backend::Amd => BACKEND_AMD,
        };
        self.backend.store(v, Ordering::Release);
    }
}

/// Cattura di un monitor. Parte con WGC; passa a DXGI Desktop Duplication (una
/// sola volta, senza ritorno a WGC) se WGC fallisce allo start oppure non
/// consegna nessun frame entro [`WATCHDOG_TIMEOUT_US`] dall'avvio o da una
/// ricreazione del frame pool, o se il `GraphicsCaptureItem` viene chiuso.
/// Uno schermo fermo non provoca lo switch.
pub struct Capture {
    shared: Arc<Shared>,
    control: Option<JoinHandle<()>>,
}

impl Capture {
    /// Avvia la cattura di `monitor` (`MonitorInfo::id`; `None` = primario) a
    /// massimo `fps` frame al secondo. `on_frame` è chiamata da un thread interno.
    ///
    /// Le texture dei frame sono create su `device`. Il device viene messo in
    /// modalità multithread-protected (`ID3D11Multithread`), perché il contesto
    /// immediato è usato sia dai thread di cattura sia dal consumatore.
    pub fn start(
        device: &ID3D11Device,
        monitor: Option<&str>,
        fps: u32,
        on_frame: Box<dyn FnMut(Frame) + Send>,
    ) -> Result<Capture> {
        Self::start_with_target(device, monitor, fps, on_frame, Target::Monitor)
    }

    /// Come [`Capture::start`] ma con il bersaglio iniziale scelto (es. `Idle`
    /// per partire senza catturare niente finché non c'è un gioco).
    pub fn start_with_target(
        device: &ID3D11Device,
        monitor: Option<&str>,
        fps: u32,
        on_frame: Box<dyn FnMut(Frame) + Send>,
        target: Target,
    ) -> Result<Capture> {
        if fps == 0 {
            bail!("fps deve essere > 0");
        }
        unsafe {
            let mt: ID3D11Multithread = device.cast().context("ID3D11Multithread")?;
            let _ = mt.SetMultithreadProtected(true);
        }
        let context = unsafe { device.GetImmediateContext() }.context("GetImmediateContext")?;
        let watchdog = Arc::new(Mutex::new(Watchdog::new(WATCHDOG_TIMEOUT_US)));
        let stats = Arc::new(Stats::default());
        let stale = Arc::new(AtomicBool::new(false));
        let only_foreground = Arc::new(AtomicIsize::new(0));
        let shown = Arc::new(AtomicBool::new(false));
        let sink = Arc::new(Mutex::new(FrameSink {
            device: device.clone(),
            context,
            pool: Vec::new(),
            pool_size: (0, 0),
            next: 0,
            limiter: FpsLimiter::new(fps),
            watchdog: watchdog.clone(),
            stats: stats.clone(),
            stale: stale.clone(),
            only_foreground: only_foreground.clone(),
            shown: shown.clone(),
            on_frame,
        }));
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            backend: AtomicU8::new(BACKEND_WGC),
            stats,
            target: Mutex::new(target),
            active: Mutex::new(Target::Idle),
            restart: AtomicBool::new(false),
            stale,
        });
        let (ready_tx, ready_rx) = mpsc::channel();
        let ctl = ControlThread {
            device: device.clone(),
            monitor: monitor.map(str::to_owned),
            sink,
            only_foreground,
            shown,
            watchdog,
            shared: shared.clone(),
        };
        let control = thread::Builder::new()
            .name("clipping-capture".into())
            .spawn(move || ctl.run(ready_tx))
            .context("avvio thread di cattura")?;
        let ready = ready_rx
            .recv()
            .unwrap_or_else(|_| Err(anyhow!("thread di cattura terminato")));
        match ready {
            Ok(()) => Ok(Capture {
                shared,
                control: Some(control),
            }),
            Err(e) => {
                let _ = control.join();
                Err(e)
            }
        }
    }

    /// Backend attualmente in uso.
    pub fn backend(&self) -> Backend {
        match self.shared.backend.load(Ordering::Acquire) {
            BACKEND_WGC => Backend::Wgc,
            BACKEND_WGC_WINDOW => Backend::WgcWindow,
            BACKEND_AMD => Backend::Amd,
            _ => Backend::Dxgi,
        }
    }

    /// Cambia bersaglio (monitor, finestra del gioco, niente). Il cambio avviene
    /// sul thread di cattura entro `CONTROL_TICK`. Se la finestra si chiude o
    /// non manda frame nei primi secondi, la cattura si ferma (`Idle`).
    pub fn set_target(&self, target: Target) {
        *lock(&self.shared.target) = target;
        let stale = *lock(&self.shared.active) != target;
        self.shared.stale.store(stale, Ordering::Release);
    }

    /// Chiude e riapre la sessione WGC della finestra catturata, senza
    /// toccare il resto (buffer, watchdog). Serve dopo un cambio di primo
    /// piano: a volte DWM lascia a schermo una copia ferma del cursore finché
    /// la sessione resta aperta, e si toglie solo chiudendola.
    pub fn restart_window(&self) {
        self.shared.restart.store(true, Ordering::Release);
    }

    /// Bersaglio catturato ora.
    pub fn target(&self) -> Target {
        *lock(&self.shared.active)
    }

    /// Backend, frame consegnati ed errori dall'avvio.
    pub fn health(&self) -> CaptureHealth {
        let stats = &self.shared.stats;
        CaptureHealth {
            backend: self.backend(),
            frames_arrived: stats.arrived.load(Ordering::Relaxed),
            timing: {
                let n = stats.timed.load(Ordering::Relaxed).max(1) as f64;
                format!(
                    "callback medio {:.1} ms (max {:.1}), ritardo medio {:.1} ms",
                    stats.handler_total_us.load(Ordering::Relaxed) as f64 / n / 1000.0,
                    stats.handler_max_us.load(Ordering::Relaxed) as f64 / 1000.0,
                    stats.latency_total_us.load(Ordering::Relaxed) as f64 / n / 1000.0
                )
            },
            frames_delivered: stats.frames.load(Ordering::Relaxed),
            errors: stats.errors.load(Ordering::Relaxed),
            last_error: lock(&stats.last_error).clone(),
            reopened: stats.reopened.load(Ordering::Relaxed),
            hidden: stats.hidden.load(Ordering::Relaxed),
            stalled: stats.stalled.load(Ordering::Relaxed),
        }
    }

    /// Ferma la cattura e attende la chiusura dei thread interni.
    pub fn stop(self) {
        // Il lavoro è in Drop.
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(h) = self.control.take() {
            let _ = h.join();
        }
    }
}

struct ControlThread {
    device: ID3D11Device,
    monitor: Option<String>,
    sink: Arc<Mutex<FrameSink>>,
    /// Vedi `FrameSink::only_foreground`.
    only_foreground: Arc<AtomicIsize>,
    /// Vedi `FrameSink::shown`.
    shown: Arc<AtomicBool>,
    watchdog: Arc<Mutex<Watchdog>>,
    shared: Arc<Shared>,
}

impl ControlThread {
    fn run(self, ready: mpsc::Sender<Result<()>>) {
        // MTA per le API WinRT; errore ignorato se l'apartment è già inizializzato.
        let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };

        let (hmonitor, id) = match find_monitor(self.monitor.as_deref()) {
            Ok(m) => m,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };

        let mut wgc = None;
        let mut dxgi = None;
        // Schermo dal driver AMD: solo al posto della finestra del gioco.
        let mut amd: Option<amd::AmdCapture> = None;
        // Finestra catturata ora e il relativo item WGC.
        let mut window: Option<(isize, wgc::WgcCapture)> = None;
        let mut stall = StallGuard::default();
        let mut back = ReturnGuard::default();
        // Frame arrivati quando è partita la cattura AMD.
        let mut amd_from = 0u64;

        if *lock(&self.shared.target) == Target::Monitor {
            match self.start_monitor(hmonitor, &id) {
                Ok((w, d)) => {
                    wgc = w;
                    dxgi = d;
                }
                Err(e) => {
                    let _ = ready.send(Err(e));
                    return;
                }
            }
            *lock(&self.shared.active) = Target::Monitor;
        }
        let _ = ready.send(Ok(()));

        while !self.shared.stop.load(Ordering::Acquire) {
            thread::sleep(CONTROL_TICK);

            let wanted = *lock(&self.shared.target);
            let active = *lock(&self.shared.active);
            if wanted != active {
                // Si ferma quello che c'è e si avvia il nuovo bersaglio.
                if let Some((_, w)) = window.take() {
                    w.stop();
                }
                if let Some(m) = wgc.take() {
                    m.stop();
                }
                if let Some(d) = dxgi.take() {
                    d.stop();
                }
                if let Some(a) = amd.take() {
                    a.stop();
                }
                self.only_foreground.store(0, Ordering::Release);
                self.shared.stale.store(false, Ordering::Release);
                stall = StallGuard::default();
                back = ReturnGuard::default();
                self.shared.stats.stalled.store(false, Ordering::Relaxed);
                let now = match wanted {
                    Target::Idle => Target::Idle,
                    Target::Window(h) => {
                        lock(&self.watchdog).arm(now_us());
                        match wgc::WgcCapture::start_window(
                            &self.device,
                            HWND(h as *mut c_void),
                            self.sink.clone(),
                        ) {
                            Ok(w) => {
                                self.shared.set_backend(Backend::WgcWindow);
                                window = Some((h, w));
                                wanted
                            }
                            Err(e) => {
                                self.shared
                                    .stats
                                    .record_error(e.context("cattura della finestra del gioco"));
                                *lock(&self.shared.target) = Target::Idle;
                                Target::Idle
                            }
                        }
                    }
                    Target::Monitor => match self.start_monitor(hmonitor, &id) {
                        Ok((w, d)) => {
                            wgc = w;
                            dxgi = d;
                            Target::Monitor
                        }
                        Err(e) => {
                            self.shared.stats.record_error(e);
                            Target::Monitor
                        }
                    },
                };
                *lock(&self.shared.active) = now;
                self.shared.restart.store(false, Ordering::Release);
                continue;
            }

            // Gioco in primo piano che non manda più frame: a schermo intero
            // esclusivo (es. Apex) WGC dà solo il primo e poi tace, senza
            // errori. Dopo un secondo si riprende il gioco dallo schermo,
            // finché lo copre tutto ed è in primo piano: col driver AMD dove
            // c'è, altrimenti (o se tace) con DXGI. La sessione della finestra
            // resta aperta: se manda di nuovo frame si torna a quella.
            if let Target::Window(h) = active {
                let stats = &self.shared.stats;
                let arrived = stats.arrived.load(Ordering::Relaxed);
                if dxgi.is_some() || amd.is_some() {
                    let visible = on_screen(h);
                    self.shown.store(visible, Ordering::Release);
                    let windowed =
                        is_foreground(h) && !is_minimized(h) && covered_monitor(h).is_none();
                    let frames = stats.window_frames.load(Ordering::Relaxed);
                    if windowed || back.check(now_us(), frames, visible) {
                        if let Some(d) = dxgi.take() {
                            d.stop();
                        }
                        if let Some(a) = amd.take() {
                            a.stop();
                        }
                        self.only_foreground.store(0, Ordering::Release);
                        stall = StallGuard::default();
                        if window.is_some() {
                            self.shared.set_backend(Backend::WgcWindow);
                        } else {
                            window = self.open_window(h);
                        }
                        continue;
                    }
                }
                if stall.check(now_us(), arrived, is_foreground(h)) && dxgi.is_none() {
                    stats.reopened.fetch_add(1, Ordering::Relaxed);
                    // Il driver AMD ha già dato immagini: può essere il gioco
                    // fermo in un caricamento, si aspetta di più.
                    let amd_busy =
                        amd.is_some() && arrived - amd_from >= 10 && stall.reopened() < 3;
                    if !amd_busy && let Some((id, _)) = covered_monitor(h) {
                        if amd.is_none() {
                            back.left_window();
                        }
                        self.shown.store(on_screen(h), Ordering::Release);
                        self.only_foreground.store(h, Ordering::Release);
                        if let Some(a) = amd.take() {
                            // Anche il driver tace: resta DXGI.
                            a.stop();
                        } else {
                            match amd::AmdCapture::start(&self.device, &id, self.sink.clone()) {
                                Ok(a) => {
                                    amd = Some(a);
                                    amd_from = arrived;
                                    self.shared.set_backend(Backend::Amd);
                                }
                                Err(e) => stats.record_error(e.context("cattura AMD")),
                            }
                        }
                        if amd.is_none() {
                            match dxgi::DxgiCapture::start(&self.device, &id, self.sink.clone()) {
                                Ok(d) => {
                                    dxgi = Some(d);
                                    self.shared.set_backend(Backend::Dxgi);
                                }
                                Err(e) => {
                                    self.only_foreground.store(0, Ordering::Release);
                                    self.shared.set_backend(Backend::WgcWindow);
                                    stats.record_error(e.context("cattura del gioco dallo schermo"))
                                }
                            }
                        }
                    }
                    if dxgi.is_none() && amd.is_none() {
                        self.shared.restart.store(true, Ordering::Release);
                    }
                }
                stats.stalled.store(stall.stalled(), Ordering::Relaxed);
            }

            // Riapertura della sessione della finestra (cursore fermo a schermo,
            // video fermo).
            // Il watchdog non si riarma: a gioco ridotto a icona i frame non
            // arrivano e la registrazione non deve fermarsi per questo.
            if self.shared.restart.swap(false, Ordering::AcqRel)
                && let Target::Window(h) = active
                && let Some((_, w)) = window.take()
            {
                w.stop();
                window = self.open_window(h);
                continue;
            }

            match active {
                Target::Idle => {}
                Target::Window(_) => {
                    // Finestra chiusa, o nessun frame nei primi secondi (es.
                    // schermo intero esclusivo non catturabile): ci si ferma.
                    if let Some((_, w)) = &window {
                        let failed = if w.is_closed() {
                            None
                        } else if dxgi.is_none()
                            && amd.is_none()
                            && lock(&self.watchdog).expired(now_us())
                        {
                            Some("nessun frame dalla finestra del gioco")
                        } else {
                            continue;
                        };
                        if let Some(why) = failed {
                            self.shared.stats.record_error(why);
                        }
                        *lock(&self.shared.target) = Target::Idle;
                    }
                }
                Target::Monitor => {
                    // Switch a DXGI: nessun frame da WGC entro il timeout, o item chiuso.
                    let wgc_failed = wgc
                        .as_ref()
                        .is_some_and(|w| w.is_closed() || lock(&self.watchdog).expired(now_us()));
                    if wgc_failed {
                        if let Some(w) = wgc.take() {
                            w.stop();
                        }
                        self.shared.set_backend(Backend::Dxgi);
                    }
                    // Dopo lo switch, riprova DXGI finché non parte (es. desktop sicuro UAC).
                    if wgc.is_none() && dxgi.is_none() {
                        match dxgi::DxgiCapture::start(&self.device, &id, self.sink.clone()) {
                            Ok(d) => dxgi = Some(d),
                            Err(e) => self.shared.stats.record_error(e),
                        }
                    }
                }
            }
        }

        if let Some((_, w)) = window {
            w.stop();
        }
        if let Some(a) = amd {
            a.stop();
        }
        if let Some(w) = wgc {
            w.stop();
        }
        if let Some(d) = dxgi {
            d.stop();
        }
    }

    /// Riapre la sessione WGC della finestra; se non si può, cattura ferma.
    fn open_window(&self, h: isize) -> Option<(isize, wgc::WgcCapture)> {
        match wgc::WgcCapture::start_window(&self.device, HWND(h as *mut c_void), self.sink.clone())
        {
            Ok(w) => {
                // Con lo schermo in uso questa sessione serve solo a sapere
                // quando tornare alla finestra.
                if self.only_foreground.load(Ordering::Acquire) == 0 {
                    self.shared.set_backend(Backend::WgcWindow);
                }
                Some((h, w))
            }
            Err(e) => {
                self.shared
                    .stats
                    .record_error(e.context("riapertura cattura del gioco"));
                *lock(&self.shared.target) = Target::Idle;
                None
            }
        }
    }

    /// Avvia la cattura del monitor: WGC, o DXGI se WGC non parte.
    fn start_monitor(
        &self,
        hmonitor: HMONITOR,
        id: &str,
    ) -> Result<(Option<wgc::WgcCapture>, Option<dxgi::DxgiCapture>)> {
        // Armato prima di StartCapture, così un frame immediato non va perso.
        lock(&self.watchdog).arm(now_us());
        match wgc::WgcCapture::start(&self.device, hmonitor, self.sink.clone()) {
            Ok(w) => {
                self.shared.set_backend(Backend::Wgc);
                Ok((Some(w), None))
            }
            Err(wgc_err) => match dxgi::DxgiCapture::start(&self.device, id, self.sink.clone()) {
                Ok(d) => {
                    self.shared.set_backend(Backend::Dxgi);
                    Ok((None, Some(d)))
                }
                Err(dxgi_err) => Err(anyhow!(
                    "cattura non disponibile su {id}: WGC: {wgc_err:#}; DXGI: {dxgi_err:#}"
                )),
            },
        }
    }
}
