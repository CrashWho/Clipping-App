//! Prototipo del compositor dell'editor (parte 5): decodifica fino a 3 video
//! a piena risoluzione, li compone a 1080p (il primo a tutto schermo, gli
//! altri due in picture-in-picture, uno ruotato e semitrasparente) e rilegge
//! il risultato a 720p, come farà l'anteprima. Due fasi da 15 s: video a
//! piena risoluzione, poi a 1280 px. Scrive fps, tempi, CPU e RAM in
//! `proto.txt` e salva l'ultimo frame in `proto.png`.
//!
//! Uso: `compositor_proto.exe a.mp4 [b.mp4] [c.mp4]` (con un solo file lo
//! usa tre volte). Trascinare i file sull'exe funziona.

#[cfg(windows)]
fn main() {
    if let Err(e) = proto::run() {
        eprintln!("errore: {e:#}");
    }
    eprintln!("\nPremi Invio per chiudere.");
    let _ = std::io::stdin().read_line(&mut String::new());
}

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
mod proto {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::mpsc::{Receiver, sync_channel};
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result, bail};
    use clipping_gfx::{Compositor, DrawGrade, DrawLayer, create_device};
    use clipping_media::{AudioPick, Reader, Sample};

    const SECS: u64 = 15;
    const CANVAS: (u32, u32) = (1920, 1080);
    const OUT: (u32, u32) = (1280, 720);
    const FRAME: Duration = Duration::from_nanos(1_000_000_000 / 60);

    struct Frame {
        w: u32,
        h: u32,
        bgra: Vec<u8>,
    }

    /// Thread di decodifica: frame in una coda di 2, ricomincia alla fine.
    fn decoder(
        path: PathBuf,
        max_width: Option<u32>,
        stop: Arc<AtomicBool>,
        count: Arc<AtomicU64>,
        notes: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> Result<Receiver<Frame>> {
        let mut r = Reader::open_with(&path, max_width, true, AudioPick::None)
            .with_context(|| format!("apertura {}", path.display()))?;
        let (w, h) = (r.width, r.height);
        let (tx, rx) = sync_channel(2);
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                match r.read() {
                    Ok(Some(Sample::Video { bgra, .. })) => {
                        if count.fetch_add(1, Ordering::Relaxed) == 0 {
                            let line = format!(
                                "{}: {w}×{h}, decodifica {}",
                                path.file_name().unwrap_or_default().to_string_lossy(),
                                if r.hw_decoding() { "GPU" } else { "CPU" }
                            );
                            println!("  {line}");
                            if let Ok(mut n) = notes.lock() {
                                n.push(line);
                            }
                        }
                        if tx.send(Frame { w, h, bgra }).is_err() {
                            break;
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        if r.seek(0).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        eprintln!("decodifica {}: {e:#}", path.display());
                        break;
                    }
                }
            }
        });
        Ok(rx)
    }

    fn cpu_secs() -> f64 {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let (mut a, mut b, mut k, mut u) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        unsafe {
            let _ = GetProcessTimes(GetCurrentProcess(), &mut a, &mut b, &mut k, &mut u);
        }
        let t = |f: FILETIME| {
            ((u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime)) as f64 / 1e7
        };
        t(k) + t(u)
    }

    fn peak_mb() -> (f64, f64) {
        use windows::Win32::System::ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
        };
        use windows::Win32::System::Threading::GetCurrentProcess;
        let mut c = PROCESS_MEMORY_COUNTERS_EX {
            cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        unsafe {
            let _ = K32GetProcessMemoryInfo(
                GetCurrentProcess(),
                (&raw mut c).cast::<PROCESS_MEMORY_COUNTERS>(),
                c.cb,
            );
        }
        let mb = |b: usize| b as f64 / 1048576.0;
        (mb(c.PeakWorkingSetSize), mb(c.PrivateUsage))
    }

    pub fn run() -> Result<()> {
        let mut files: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
        if files.is_empty() {
            bail!("trascina 1-3 file MP4 su compositor_proto.exe");
        }
        while files.len() < 3 {
            files.push(files[0].clone());
        }
        files.truncate(3);
        let base = peak_mb().1;
        let mut report = format!("RAM privata all'avvio: {base:.0} MB\n");
        for (title, width) in [
            ("Fase 1: video decodificati a piena risoluzione", None),
            (
                "Fase 2: video decodificati a 1280 px, come l'anteprima a 720p",
                Some(1280),
            ),
        ] {
            println!("{title}, {SECS} s…");
            let r = phase(&files, width, width.is_some())?;
            report.push_str(&format!("\n{title}\n{r}\n"));
        }
        println!("\n{report}");
        let _ = std::fs::write("proto.txt", &report);
        println!("Salvati proto.png e proto.txt nella cartella corrente.");
        Ok(())
    }

    fn phase(files: &[PathBuf], width: Option<u32>, save_png: bool) -> Result<String> {
        let stop = Arc::new(AtomicBool::new(false));
        let counts: Vec<Arc<AtomicU64>> = (0..3).map(|_| Arc::default()).collect();
        let notes: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let rxs = files
            .iter()
            .zip(&counts)
            .map(|(f, c)| decoder(f.clone(), width, stop.clone(), c.clone(), notes.clone()))
            .collect::<Result<Vec<_>>>()?;
        let ram_open = peak_mb().1;
        let device = create_device()?;
        let mut comp = Compositor::new(&device, CANVAS, OUT)?;
        let (cw, ch) = (CANVAS.0 as f32, CANVAS.1 as f32);
        let mut out = Vec::new();
        let mut work = Vec::new();
        let mut late = 0u32;
        let mut ram_max = 0f64;
        let cpu0 = cpu_secs();
        let start = Instant::now();
        let mut next = start;
        let mut frames = 0u64;
        while start.elapsed() < Duration::from_secs(SECS) {
            let t0 = Instant::now();
            let mut layers = Vec::new();
            let sec = start.elapsed().as_secs_f32();
            for (i, rx) in rxs.iter().enumerate() {
                if let Ok(f) = rx.try_recv() {
                    comp.upload(i as u64, f.w, f.h, &f.bgra)?;
                }
                // Scala per riempire il canvas qualunque sia la decodifica.
                let fit = |w: u32| cw / w.max(1) as f32;
                let w = width.unwrap_or(1920);
                layers.push(match i {
                    0 => DrawLayer {
                        slot: 0,
                        x: 0.0,
                        y: 0.0,
                        scale: fit(w),
                        rotation_deg: 0.0,
                        opacity: 1.0,
                        grade: DrawGrade::default(),
                        key: None,
                        wipe: None,
                    },
                    1 => DrawLayer {
                        slot: 1,
                        x: cw * 0.62,
                        y: ch * 0.05,
                        scale: fit(w) * 0.33,
                        rotation_deg: 0.0,
                        opacity: 1.0,
                        grade: DrawGrade::default(),
                        key: None,
                        wipe: None,
                    },
                    _ => DrawLayer {
                        slot: 2,
                        x: cw * 0.05,
                        y: ch * 0.6,
                        scale: fit(w) * 0.33,
                        rotation_deg: sec * 20.0,
                        opacity: 0.7,
                        grade: DrawGrade::default(),
                        key: None,
                        wipe: None,
                    },
                });
            }
            comp.draw(&layers)?;
            comp.read_bgra(&mut out)?;
            work.push(t0.elapsed().as_secs_f64() * 1000.0);
            frames += 1;
            if frames.is_multiple_of(60) {
                ram_max = ram_max.max(peak_mb().1);
            }
            next += FRAME;
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            } else {
                late += 1;
                next = now;
            }
        }
        let secs = start.elapsed().as_secs_f64();
        let cpu = (cpu_secs() - cpu0)
            / secs
            / std::thread::available_parallelism().map_or(1, |n| n.get()) as f64
            * 100.0;
        stop.store(true, Ordering::Relaxed);
        drop(rxs);
        work.sort_by(f64::total_cmp);
        let avg = work.iter().sum::<f64>() / work.len().max(1) as f64;
        let p99 = work[(work.len() * 99 / 100).min(work.len() - 1)];
        if save_png {
            for px in out.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
            image::save_buffer(
                "proto.png",
                &out,
                OUT.0,
                OUT.1,
                image::ExtendedColorType::Rgba8,
            )
            .context("salvataggio proto.png")?;
        }
        let notes = notes.lock().map(|n| n.join("\n")).unwrap_or_default();
        Ok(format!(
            "{notes}\nUscita: {:.1} fps (obiettivo 60), {late} frame in ritardo\n\
             Composizione + rilettura: media {avg:.2} ms, 99% {p99:.2} ms, max {:.2} ms\n\
             Decodifica: {} fps\n\
             CPU media: {cpu:.1}%\n\
             RAM privata: {ram_open:.0} MB coi decoder aperti, max {ram_max:.0} MB durante la prova",
            frames as f64 / secs,
            work.last().copied().unwrap_or(0.0),
            counts
                .iter()
                .map(|c| format!("{:.1}", c.load(Ordering::Relaxed) as f64 / secs))
                .collect::<Vec<_>>()
                .join(" / "),
        ))
    }
}
