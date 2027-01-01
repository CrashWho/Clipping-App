//! Backend DXGI Desktop Duplication (fallback di WGC).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    IDXGIDevice, IDXGIOutput1, IDXGIOutput5, IDXGIOutputDuplication, IDXGIResource,
};
use windows::core::Interface;

use crate::win::{FrameSink, lock, now_us, qpc_ticks_to_us};

/// Timeout di `AcquireNextFrame` (ms): limita la latenza dello stop.
const ACQUIRE_TIMEOUT_MS: u32 = 100;
const RETRY_DELAY: Duration = Duration::from_millis(100);

/// Trova l'output con nome device `name` sull'adapter di `device`, e il suo
/// indice.
pub(crate) fn find_output(device: &ID3D11Device, name: &str) -> Result<(IDXGIOutput1, u32)> {
    let adapter = unsafe { device.cast::<IDXGIDevice>()?.GetAdapter() }?;
    for i in 0.. {
        let output = match unsafe { adapter.EnumOutputs(i) } {
            Ok(o) => o,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(e.into()),
        };
        let desc = unsafe { output.GetDesc() }?;
        let end = desc
            .DeviceName
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.DeviceName.len());
        if String::from_utf16_lossy(&desc.DeviceName[..end]).eq_ignore_ascii_case(name) {
            return Ok((output.cast()?, i));
        }
    }
    Err(anyhow!("output {name} non trovato sull'adapter del device"))
}

fn duplicate(output: &IDXGIOutput1, device: &ID3D11Device) -> Result<IDXGIOutputDuplication> {
    // DuplicateOutput1 permette di chiedere BGRA8 anche su desktop HDR/FP16.
    if let Ok(o5) = output.cast::<IDXGIOutput5>()
        && let Ok(d) = unsafe { o5.DuplicateOutput1(device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM]) }
    {
        return Ok(d);
    }
    unsafe { output.DuplicateOutput(device) }.context("DuplicateOutput")
}

pub(crate) struct DxgiCapture {
    stop: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

impl DxgiCapture {
    pub(crate) fn start(
        device: &ID3D11Device,
        monitor_id: &str,
        sink: Arc<Mutex<FrameSink>>,
    ) -> Result<Self> {
        let (output, _) = find_output(device, monitor_id)?;
        let dup = duplicate(&output, device)?;
        let stop = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            device: device.clone(),
            output,
            dup: Some(dup),
            sink,
            stop: stop.clone(),
        };
        let thread = thread::Builder::new()
            .name("clipping-capture-dxgi".into())
            .spawn(move || worker.run())
            .context("avvio thread DXGI")?;
        Ok(Self { stop, thread })
    }

    pub(crate) fn stop(self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.thread.join();
    }
}

struct Worker {
    device: ID3D11Device,
    output: IDXGIOutput1,
    dup: Option<IDXGIOutputDuplication>,
    sink: Arc<Mutex<FrameSink>>,
    stop: Arc<AtomicBool>,
}

impl Worker {
    fn run(mut self) {
        while !self.stop.load(Ordering::Acquire) {
            let Some(dup) = self.dup.clone() else {
                // Duplicazione persa (cambio modalità, desktop sicuro, ...): ricrea.
                thread::sleep(RETRY_DELAY);
                match duplicate(&self.output, &self.device) {
                    Ok(d) => self.dup = Some(d),
                    Err(e) => lock(&self.sink).record_error(e),
                }
                continue;
            };
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            match unsafe { dup.AcquireNextFrame(ACQUIRE_TIMEOUT_MS, &mut info, &mut resource) } {
                Ok(()) => {
                    // LastPresentTime == 0: solo aggiornamento del puntatore, immagine invariata.
                    if info.LastPresentTime != 0
                        && let Some(texture) =
                            resource.and_then(|r| r.cast::<ID3D11Texture2D>().ok())
                    {
                        let time_us = qpc_ticks_to_us(info.LastPresentTime);
                        let time_us = if time_us > 0 { time_us } else { now_us() };
                        lock(&self.sink).push(&texture, time_us);
                    }
                    let _ = unsafe { dup.ReleaseFrame() };
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => self.dup = None,
                Err(e) => {
                    lock(&self.sink).record_error(format!("AcquireNextFrame: {e}"));
                    self.dup = None;
                    thread::sleep(RETRY_DELAY);
                }
            }
        }
    }
}
