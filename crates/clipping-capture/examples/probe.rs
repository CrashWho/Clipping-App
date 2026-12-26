//! Elenca monitor e device audio (nome e ID, da copiare in `config.toml`),
//! poi cattura il monitor primario per 5 s e stampa backend, frame ricevuti e
//! risoluzione.

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::time::Duration;

    use clipping_capture::{Capture, list_monitors};
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
    };

    for m in list_monitors() {
        println!(
            "monitor {} \"{}\" {}x{}{}",
            m.id,
            m.name,
            m.width,
            m.height,
            if m.primary { " (primario)" } else { "" }
        );
    }

    for (kind, devices) in [
        ("uscita", clipping_audio::list_outputs()),
        ("ingresso", clipping_audio::list_inputs()),
    ] {
        for d in devices {
            println!("audio {kind} \"{}\" id = \"{}\"", d.name, d.id);
        }
    }

    let mut device = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
    }
    let device = device.ok_or_else(|| anyhow::anyhow!("nessun device D3D11"))?;

    // (frame ricevuti, ultima risoluzione)
    let stats = Arc::new(Mutex::new((0u64, (0u32, 0u32))));
    let s = stats.clone();
    let capture = Capture::start(
        &device,
        None,
        60,
        Box::new(move |f| {
            let mut s = s.lock().unwrap();
            s.0 += 1;
            s.1 = (f.width, f.height);
        }),
    )?;
    std::thread::sleep(Duration::from_secs(5));
    let backend = capture.backend();
    let health = capture.health();
    capture.stop();
    let (frames, (w, h)) = *stats.lock().unwrap();
    println!("backend: {backend:?}, frame ricevuti: {frames}, risoluzione: {w}x{h}");
    println!("errori: {}, ultimo: {:?}", health.errors, health.last_error);
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("probe: solo Windows");
}
