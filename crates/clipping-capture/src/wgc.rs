//! Backend Windows.Graphics.Capture (monitor intero, frame pool free-threaded).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{IInspectable, Interface};

use crate::win::{FrameSink, lock};

const PIXEL_FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
/// Surface del frame pool WGC: con 3 il compositore ha sempre un buffer
/// libero mentre il nostro callback copia quello precedente.
const BUFFERS: i32 = 4;

fn winrt_device(device: &ID3D11Device) -> Result<IDirect3DDevice> {
    let dxgi: IDXGIDevice = device.cast()?;
    let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }?;
    Ok(inspectable.cast()?)
}

pub(crate) struct WgcCapture {
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    frame_token: i64,
    closed_token: i64,
    closed: Arc<AtomicBool>,
}

impl WgcCapture {
    pub(crate) fn start(
        device: &ID3D11Device,
        monitor: HMONITOR,
        sink: Arc<Mutex<FrameSink>>,
    ) -> Result<Self> {
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            bail!("Windows.Graphics.Capture non supportato");
        }
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem =
            unsafe { interop.CreateForMonitor(monitor) }.context("CreateForMonitor")?;
        Self::start_item(device, item, sink)
    }

    /// Cattura di una sola finestra (il gioco): riceve ogni frame che la
    /// finestra presenta, anche quando non è in primo piano.
    pub(crate) fn start_window(
        device: &ID3D11Device,
        hwnd: HWND,
        sink: Arc<Mutex<FrameSink>>,
    ) -> Result<Self> {
        if !GraphicsCaptureSession::IsSupported().unwrap_or(false) {
            bail!("Windows.Graphics.Capture non supportato");
        }
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        let item: GraphicsCaptureItem =
            unsafe { interop.CreateForWindow(hwnd) }.context("CreateForWindow")?;
        Self::start_item(device, item, sink)
    }

    fn start_item(
        device: &ID3D11Device,
        item: GraphicsCaptureItem,
        sink: Arc<Mutex<FrameSink>>,
    ) -> Result<Self> {
        let d3d = winrt_device(device).context("IDirect3DDevice")?;
        let size = item.Size()?;
        let pool =
            Direct3D11CaptureFramePool::CreateFreeThreaded(&d3d, PIXEL_FORMAT, BUFFERS, size)
                .context("CreateFreeThreaded")?;
        let session = pool.CreateCaptureSession(&item)?;
        // Disponibili solo su build recenti: ignorati dove non supportati.
        let _ = session.SetIsBorderRequired(false);
        // Cursore escluso: con la cattura del cursore attiva DWM passa al
        // cursore software, e quando la sessione si chiude/riapre (alt-tab,
        // cambio gioco) può restare a schermo una copia ferma del puntatore.
        // Nei giochi il puntatore di sistema è nascosto o disegnato dal gioco.
        let _ = session.SetIsCursorCaptureEnabled(false);
        // Su Windows 11 recenti WGC può limitare la frequenza degli aggiornamenti:
        // si chiede il minimo (1 ms) per avere ogni frame che il gioco presenta.
        let _ = session.SetMinUpdateInterval(windows::Foundation::TimeSpan { Duration: 10_000 });

        let device = device.clone();
        let mut pool_size = size;
        let handler =
            TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |sender, _| {
                let pool = sender.ok()?;
                if let Err(e) = on_frame_arrived(pool, &device, &sink, &mut pool_size) {
                    lock(&sink).record_error(e);
                }
                Ok(())
            });
        let frame_token = pool.FrameArrived(&handler)?;

        // Item chiuso (monitor scollegato, ...): il thread di controllo passa a DXGI.
        let closed = Arc::new(AtomicBool::new(false));
        let flag = closed.clone();
        let closed_token = item.Closed(
            &TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(move |_, _| {
                flag.store(true, Ordering::Release);
                Ok(())
            }),
        )?;

        if let Err(e) = session.StartCapture() {
            let _ = item.RemoveClosed(closed_token);
            let _ = pool.RemoveFrameArrived(frame_token);
            let _ = session.Close();
            let _ = pool.Close();
            return Err(anyhow::Error::from(e).context("StartCapture"));
        }
        Ok(Self {
            item,
            pool,
            session,
            frame_token,
            closed_token,
            closed,
        })
    }

    /// `true` se il `GraphicsCaptureItem` è stato chiuso dal sistema.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(crate) fn stop(self) {
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.pool.RemoveFrameArrived(self.frame_token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

/// Gestisce un frame WGC: ricrea il pool al cambio di dimensione, altrimenti
/// copia la surface nel pool interno del sink.
fn on_frame_arrived(
    pool: &Direct3D11CaptureFramePool,
    device: &ID3D11Device,
    sink: &Mutex<FrameSink>,
    pool_size: &mut SizeInt32,
) -> Result<()> {
    let started = crate::win::now_us();
    let frame = pool.TryGetNextFrame()?;
    let content = frame.ContentSize()?;
    if content.Width != pool_size.Width || content.Height != pool_size.Height {
        // Risoluzione cambiata: si ricrea il frame pool e si scarta questo frame
        // (la sua surface ha ancora la dimensione vecchia). `pool_size` cambia
        // solo a ricreazione riuscita, così un errore viene ritentato al frame dopo.
        frame.Close()?;
        let d3d = winrt_device(device)?;
        lock(sink).rearm_watchdog();
        pool.Recreate(&d3d, PIXEL_FORMAT, BUFFERS, content)?;
        *pool_size = content;
        return Ok(());
    }
    // SystemRelativeTime è basato su QPC, in unità da 100 ns.
    let time_us = frame.SystemRelativeTime()?.Duration / 10;
    let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
    let texture: ID3D11Texture2D = unsafe { access.GetInterface() }?;
    // La copia nel pool interno avviene qui: il buffer WGC si libera alla Close.
    let mut sink = lock(sink);
    sink.push_wgc(&texture, time_us);
    drop(texture);
    frame.Close()?;
    let done = crate::win::now_us();
    sink.record_timing(done - started, started - time_us);
    Ok(())
}
