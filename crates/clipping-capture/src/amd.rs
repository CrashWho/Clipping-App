//! AMD Direct Capture: lo schermo ripreso dal driver AMD (AMF), senza passare
//! da Desktop Duplication. Solo schede AMD; altrove `start` fallisce e si usa
//! DXGI.
//!
//! Il runtime (`amfrt64.dll`) arriva col driver e si carica a mano. Le
//! interfacce AMF sono tabelle di funzioni C: qui ci sono solo gli indici che
//! servono, presi dalle strutture `*Vtbl` degli header pubblici
//! (GPUOpen-LibrariesAndSDKs/AMF, `amf/public/include`).

use std::ffi::c_void;
use std::mem::transmute_copy;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{Interface, PCWSTR, s, w};

use crate::dxgi::find_output;
use crate::win::{FrameSink, lock, now_us};

const VENDOR_AMD: u32 = 0x1002;
/// Attesa quando non c'è un frame nuovo.
const POLL: Duration = Duration::from_millis(1);
const RETRY_DELAY: Duration = Duration::from_millis(100);
/// Scarto massimo fra l'istante dichiarato da AMF e adesso: oltre, l'orologio
/// non è quello di `now_us` e si usa adesso.
const MAX_AGE_US: i64 = 100_000;

type Obj = *mut c_void;
type AmfResult = i32;
const AMF_OK: AmfResult = 0;
const AMF_REPEAT: AmfResult = 24;
const AMF_DX11_0: i32 = 110;
const AMF_MEMORY_DX11: i32 = 3;
const AMF_SURFACE_UNKNOWN: i32 = 0;
const AMF_SURFACE_BGRA: i32 = 3;
/// La cattura consegna un frame a ogni presentazione (gioco o DWM).
const MODE_WAIT_FOR_PRESENT: i64 = 1;

/// Posizione delle funzioni nelle tabelle (Release è sempre la 1).
mod slot {
    pub const RELEASE: usize = 1;
    pub const QUERY_INTERFACE: usize = 2;
    pub const FACTORY_CREATE_CONTEXT: usize = 0;
    pub const FACTORY_CREATE_COMPONENT: usize = 1;
    pub const CONTEXT_TERMINATE: usize = 13;
    pub const CONTEXT_INIT_DX11: usize = 18;
    pub const COMPONENT_SET_PROPERTY: usize = 3;
    pub const COMPONENT_GET_PROPERTY: usize = 4;
    pub const COMPONENT_INIT: usize = 17;
    pub const COMPONENT_TERMINATE: usize = 19;
    pub const COMPONENT_QUERY_OUTPUT: usize = 23;
    pub const SURFACE_GET_MEMORY_TYPE: usize = 13;
    pub const SURFACE_GET_PTS: usize = 20;
    pub const SURFACE_GET_PLANE_AT: usize = 25;
    pub const PLANE_GET_NATIVE: usize = 4;
}

/// `AMFVariantStruct`: tipo e unione da 16 byte.
#[repr(C)]
#[derive(Clone, Copy)]
struct Variant {
    kind: i32,
    value: [u64; 2],
}

impl Variant {
    const EMPTY: Variant = Variant {
        kind: 0,
        value: [0; 2],
    };

    fn bool(v: bool) -> Self {
        Variant {
            kind: 1,
            value: [u64::from(v), 0],
        }
    }

    fn int(v: i64) -> Self {
        Variant {
            kind: 2,
            value: [v as u64, 0],
        }
    }

    /// `AMFRate`: due u32, numeratore e denominatore.
    fn rate(num: u32, den: u32) -> Self {
        Variant {
            kind: 7,
            value: [u64::from(num) | u64::from(den) << 32, 0],
        }
    }
}

#[repr(C)]
struct Guid(u32, u16, u16, [u8; 8]);

const IID_SURFACE: Guid = Guid(
    0x3075dbe3,
    0x8718,
    0x4cfa,
    [0x86, 0xfb, 0x21, 0x14, 0xc0, 0xa5, 0xa4, 0x51],
);

/// Funzione `index` della tabella di `obj`.
///
/// # Safety
/// `obj` è un oggetto AMF valido e `F` il tipo vero della funzione.
unsafe fn method<F: Copy>(obj: Obj, index: usize) -> F {
    const { assert!(size_of::<F>() == size_of::<usize>()) };
    // SAFETY: garantito dal chiamante; il primo campo è la tabella.
    unsafe {
        let table = *obj.cast::<*const usize>();
        transmute_copy(&*table.add(index))
    }
}

/// Oggetto AMF col suo riferimento.
struct Owned(Obj);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: riferimento nostro, rilasciato una volta sola.
        unsafe { method::<unsafe extern "system" fn(Obj) -> i32>(self.0, slot::RELEASE)(self.0) };
    }
}

fn check(what: &str, r: AmfResult) -> Result<()> {
    if r != AMF_OK {
        bail!("AMF {what}: errore {r}");
    }
    Ok(())
}

/// Frame restituito da [`Session::poll`]; la texture vale finché vive.
struct AmfFrame {
    /// `ID3D11Texture2D` di AMF, senza riferimento nostro.
    native: Obj,
    pts: i64,
    _surface: Owned,
}

/// Sessione di cattura: i campi si chiudono in quest'ordine.
struct Session {
    capture: Component,
    _context: ContextGuard,
}

struct Component(Owned);

impl Drop for Component {
    fn drop(&mut self) {
        let o = self.0.0;
        // SAFETY: componente valido fino alla Release che segue.
        unsafe {
            method::<unsafe extern "system" fn(Obj) -> AmfResult>(o, slot::COMPONENT_TERMINATE)(o)
        };
    }
}

struct ContextGuard(Owned);

impl Drop for ContextGuard {
    fn drop(&mut self) {
        let o = self.0.0;
        // SAFETY: contesto valido fino alla Release che segue.
        unsafe {
            method::<unsafe extern "system" fn(Obj) -> AmfResult>(o, slot::CONTEXT_TERMINATE)(o)
        };
    }
}

impl Component {
    fn set(&self, name: PCWSTR, v: Variant) -> Result<()> {
        type F = unsafe extern "system" fn(Obj, PCWSTR, Variant) -> AmfResult;
        let o = self.0.0;
        // SAFETY: componente valido, `name` è una costante.
        check("SetProperty", unsafe {
            method::<F>(o, slot::COMPONENT_SET_PROPERTY)(o, name, v)
        })
    }

    fn get_int(&self, name: PCWSTR) -> Option<i64> {
        type F = unsafe extern "system" fn(Obj, PCWSTR, *mut Variant) -> AmfResult;
        let o = self.0.0;
        let mut v = Variant::EMPTY;
        // SAFETY: come sopra; `v` è una struttura locale.
        let r = unsafe { method::<F>(o, slot::COMPONENT_GET_PROPERTY)(o, name, &mut v) };
        (r == AMF_OK && v.kind == 2).then_some(v.value[0] as i64)
    }
}

/// Factory del runtime installato col driver.
fn factory() -> Result<Obj> {
    // SAFETY: firme di `AMFQueryVersion` e `AMFInit` da core/Factory.h. La DLL
    // resta caricata: la usa anche l'encoder.
    unsafe {
        let dll = LoadLibraryExW(w!("amfrt64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
            .context("amfrt64.dll")?;
        let query = GetProcAddress(dll, s!("AMFQueryVersion")).context("AMFQueryVersion")?;
        let init = GetProcAddress(dll, s!("AMFInit")).context("AMFInit")?;
        let query: unsafe extern "C" fn(*mut u64) -> AmfResult = transmute_copy(&query);
        let init: unsafe extern "C" fn(u64, *mut Obj) -> AmfResult = transmute_copy(&init);
        let mut version = 0u64;
        check("AMFQueryVersion", query(&mut version))?;
        let mut factory = null_mut();
        check("AMFInit", init(version, &mut factory))?;
        if factory.is_null() {
            bail!("AMFInit senza factory");
        }
        Ok(factory)
    }
}

impl Session {
    /// `device` è un `ID3D11Device` che vive più della sessione.
    fn open(factory: Obj, device: Obj, monitor: i64) -> Result<Session> {
        type CreateContext = unsafe extern "system" fn(Obj, *mut Obj) -> AmfResult;
        type InitDx11 = unsafe extern "system" fn(Obj, Obj, i32) -> AmfResult;
        type CreateComponent = unsafe extern "system" fn(Obj, Obj, PCWSTR, *mut Obj) -> AmfResult;
        type Init = unsafe extern "system" fn(Obj, i32, i32, i32) -> AmfResult;
        // SAFETY: oggetti appena creati dal runtime e controllati non nulli.
        unsafe {
            let mut o = null_mut();
            check(
                "CreateContext",
                method::<CreateContext>(factory, slot::FACTORY_CREATE_CONTEXT)(factory, &mut o),
            )?;
            if o.is_null() {
                bail!("AMF CreateContext senza contesto");
            }
            let context = ContextGuard(Owned(o));
            check(
                "InitDX11",
                method::<InitDx11>(o, slot::CONTEXT_INIT_DX11)(o, device, AMF_DX11_0),
            )?;
            let mut c = null_mut();
            check(
                "CreateComponent",
                method::<CreateComponent>(factory, slot::FACTORY_CREATE_COMPONENT)(
                    factory,
                    o,
                    w!("AMFDisplayCapture"),
                    &mut c,
                ),
            )?;
            if c.is_null() {
                bail!("AMF CreateComponent senza componente");
            }
            let capture = Component(Owned(c));
            capture.set(w!("MonitorIndex"), Variant::int(monitor))?;
            // 0 = al ritmo delle presentazioni; al limite di fps pensa il sink.
            capture.set(w!("FrameRate"), Variant::rate(0, 1))?;
            capture.set(w!("CaptureMode"), Variant::int(MODE_WAIT_FOR_PRESENT))?;
            // Copia del driver: quella a schermo può cambiare mentre si legge.
            capture.set(w!("DuplicateOutput"), Variant::bool(true))?;
            check(
                "Init",
                method::<Init>(c, slot::COMPONENT_INIT)(c, AMF_SURFACE_UNKNOWN, 0, 0),
            )?;
            // Il resto della catena lavora in BGRA8 (niente HDR): meglio DXGI.
            if let Some(f) = capture.get_int(w!("CurrentFormat"))
                && f != i64::from(AMF_SURFACE_BGRA)
            {
                bail!("AMF: formato dello schermo {f}, serve BGRA");
            }
            Ok(Session {
                capture,
                _context: context,
            })
        }
    }

    /// Prossimo frame; `None` se non ce n'è uno nuovo.
    fn poll(&self) -> Result<Option<AmfFrame>> {
        type QueryOutput = unsafe extern "system" fn(Obj, *mut Obj) -> AmfResult;
        type QueryInterface = unsafe extern "system" fn(Obj, *const Guid, *mut Obj) -> AmfResult;
        type GetPts = unsafe extern "system" fn(Obj) -> i64;
        type GetMemoryType = unsafe extern "system" fn(Obj) -> i32;
        type GetPlaneAt = unsafe extern "system" fn(Obj, usize) -> Obj;
        type GetNative = unsafe extern "system" fn(Obj) -> Obj;
        let o = self.capture.0.0;
        // SAFETY: componente valido; ogni oggetto ricevuto è controllato.
        unsafe {
            let mut data = null_mut();
            let r = method::<QueryOutput>(o, slot::COMPONENT_QUERY_OUTPUT)(o, &mut data);
            let data = (!data.is_null()).then(|| Owned(data));
            if r == AMF_REPEAT {
                return Ok(None);
            }
            check("QueryOutput", r)?;
            let Some(data) = data else { return Ok(None) };
            let mut s = null_mut();
            check(
                "QueryInterface",
                method::<QueryInterface>(data.0, slot::QUERY_INTERFACE)(
                    data.0,
                    &IID_SURFACE,
                    &mut s,
                ),
            )?;
            if s.is_null() {
                bail!("AMF: frame senza superficie");
            }
            let surface = Owned(s);
            let memory = method::<GetMemoryType>(s, slot::SURFACE_GET_MEMORY_TYPE)(s);
            if memory != AMF_MEMORY_DX11 {
                bail!("AMF: superficie non DX11 ({memory})");
            }
            // Il piano resta della superficie: niente Release.
            let plane = method::<GetPlaneAt>(s, slot::SURFACE_GET_PLANE_AT)(s, 0);
            if plane.is_null() {
                bail!("AMF: superficie senza piani");
            }
            let native = method::<GetNative>(plane, slot::PLANE_GET_NATIVE)(plane);
            if native.is_null() {
                bail!("AMF: piano senza texture");
            }
            Ok(Some(AmfFrame {
                native,
                pts: method::<GetPts>(s, slot::SURFACE_GET_PTS)(s),
                _surface: surface,
            }))
        }
    }
}

/// Istante del frame in µs: quello di AMF (100 ns, QPC) se è credibile.
fn frame_time(pts: i64, now: i64) -> i64 {
    let t = pts / 10;
    if (0..=MAX_AGE_US).contains(&(now - t)) {
        t
    } else {
        now
    }
}

pub(crate) struct AmdCapture {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl AmdCapture {
    pub(crate) fn start(
        device: &ID3D11Device,
        monitor_id: &str,
        sink: Arc<Mutex<FrameSink>>,
    ) -> Result<Self> {
        // SAFETY: device valido.
        let vendor = unsafe { device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()? }.VendorId;
        if vendor != VENDOR_AMD {
            bail!("la scheda video non è AMD");
        }
        let (_, monitor) = find_output(device, monitor_id)?;
        let device = device.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        // La sessione nasce, lavora e si chiude sullo stesso thread.
        let (tx, rx) = std::sync::mpsc::channel();
        let thread = thread::Builder::new()
            .name("clipping-capture-amd".into())
            .spawn(move || {
                let open = || Session::open(factory()?, device.as_raw(), i64::from(monitor));
                let first = open();
                let mut session = match first {
                    Ok(s) => {
                        let _ = tx.send(Ok(()));
                        Some(s)
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                };
                while !flag.load(Ordering::Acquire) {
                    let Some(s) = &session else {
                        // Cambio di modo o risoluzione: sessione nuova.
                        thread::sleep(RETRY_DELAY);
                        match open() {
                            Ok(s) => session = Some(s),
                            Err(e) => lock(&sink).record_error(e),
                        }
                        continue;
                    };
                    match s.poll() {
                        Ok(Some(f)) => {
                            // SAFETY: AMF usa DX11 sul nostro device, quindi è
                            // una ID3D11Texture2D; `f` la tiene viva.
                            if let Some(t) =
                                unsafe { ID3D11Texture2D::from_raw_borrowed(&f.native) }
                            {
                                lock(&sink).push(t, frame_time(f.pts, now_us()));
                            }
                        }
                        Ok(None) => thread::sleep(POLL),
                        Err(e) => {
                            lock(&sink).record_error(e);
                            session = None;
                        }
                    }
                }
            })
            .context("avvio thread AMD")?;
        match rx.recv() {
            Ok(Ok(())) => Ok(Self { stop, thread }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(anyhow!("thread AMD terminato")),
        }
    }

    pub(crate) fn stop(self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.thread.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variant_layout_matches_amf() {
        assert_eq!(size_of::<Variant>(), 24);
        assert_eq!(std::mem::offset_of!(Variant, value), 8);
        assert_eq!(size_of::<Guid>(), 16);
    }

    #[test]
    fn frame_time_trusts_only_recent_pts() {
        assert_eq!(frame_time(9_990_000, 1_000_000), 999_000);
        assert_eq!(frame_time(0, 1_000_000), 1_000_000);
        assert_eq!(frame_time(20_000_000, 1_000_000), 1_000_000);
    }
}
