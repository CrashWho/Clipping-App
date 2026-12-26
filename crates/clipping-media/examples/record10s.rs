//! Cattura il monitor primario per 10 s con l'encoder hardware e scrive
//! `test.mp4` nella cartella corrente (video + traccia AAC di silenzio).
//! Stampa encoder, backend, frame catturati e codificati, pacchetti, durata e
//! percorso. Esce con codice 1 e un messaggio chiaro a qualunque errore.

#[cfg(windows)]
fn main() {
    if let Err(e) = run() {
        eprintln!("ERRORE: {e:#}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
fn run() -> anyhow::Result<()> {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use anyhow::{Context, anyhow, bail};
    use clipping_capture::{Capture, list_monitors, now_us};
    use clipping_core::config::{Codec, Config, EncoderDevice};
    use clipping_core::media_math::video_kbps;
    use clipping_core::ring::Packet;
    use clipping_media::{AacEncoder, StreamInfo, VideoEncoder, write_mp4};
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
        D3D11CreateDevice,
    };

    const FPS: u32 = 60;
    const SECS: u64 = 10;

    let monitor = list_monitors()
        .into_iter()
        .find(|m| m.primary)
        .ok_or_else(|| anyhow!("nessun monitor primario"))?;
    let mut device = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .context("D3D11CreateDevice")?;
    }
    let device = device.ok_or_else(|| anyhow!("nessun device D3D11"))?;

    let (w, h) = (monitor.width, monitor.height);
    let kbps = video_kbps(&Config::default());
    let encoder = VideoEncoder::new(&device, w, h, FPS, Codec::Hevc, kbps, EncoderDevice::Gpu)
        .context("apertura encoder hardware")?;
    println!(
        "encoder: {} ({w}x{h} @ {FPS} fps, {kbps} kbps)",
        encoder.name()
    );
    let video = encoder.params();

    let start = now_us();
    // (encoder, pacchetti, frame codificati, primo errore)
    let state = Arc::new(Mutex::new((
        encoder,
        Vec::<Packet>::new(),
        0u64,
        None::<String>,
    )));
    let s = state.clone();
    let capture = Capture::start(
        &device,
        Some(&monitor.id),
        FPS,
        Box::new(move |mut f| {
            let mut s = s.lock().unwrap();
            f.time_us -= start;
            match s.0.encode(&f) {
                Ok(p) => {
                    s.1.extend(p);
                    s.2 += 1;
                }
                Err(e) => {
                    s.3.get_or_insert(format!("{e:#}"));
                }
            }
        }),
    )
    .context("avvio cattura")?;
    std::thread::sleep(Duration::from_secs(SECS));
    let elapsed = now_us() - start;
    let backend = capture.backend();
    let health = capture.health();
    capture.stop();

    let mut aac = AacEncoder::new(1)?;
    let silence = vec![0f32; 480 * 2];
    let mut packets = Vec::new();
    let mut t = 0;
    while t < elapsed {
        packets.extend(aac.encode(&silence, t)?);
        t += 10_000;
    }
    let (_, video_packets, frames, error) = &*state.lock().unwrap();
    packets.extend(video_packets.iter().cloned());
    packets.sort_by_key(|p| p.dts);
    let first_key = packets
        .iter()
        .position(|p| p.stream == 0 && p.keyframe)
        .context("nessun keyframe video (nessun frame codificato?)")?;
    let packets = &packets[first_key..];
    let info = StreamInfo {
        video,
        audio: vec![aac.params()],
    };
    let path = std::env::current_dir()?.join("test.mp4");
    write_mp4(&path, &info, packets).context("scrittura MP4")?;
    println!("backend: {backend:?}");
    println!(
        "frame catturati: {}, errori cattura: {}",
        health.frames_delivered, health.errors
    );
    println!("frame codificati: {frames}");
    println!(
        "pacchetti: {} video, {} totali scritti",
        video_packets.len(),
        packets.len()
    );
    println!("durata: {:.2} s", elapsed as f64 / 1e6);
    println!("file: {}", path.display());
    if let Some(e) = &health.last_error {
        println!("ultimo errore cattura: {e}");
    }
    if let Some(e) = error {
        bail!("errore di codifica durante la registrazione: {e}");
    }
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("record10s: solo Windows");
}
