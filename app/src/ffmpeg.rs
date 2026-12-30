//! `ffmpeg.exe` accanto a `clipping.exe` (su Linux `ffmpeg` accanto a
//! `clipping`): taglio rapido (l'export dell'editor non lo usa più).

/// Ultime `n` righe non vuote di `text`, unite da a capo.
pub fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

#[cfg(any(windows, target_os = "linux"))]
pub use imp::run;

/// Il video di `path` è HEVC.
#[cfg(any(windows, target_os = "linux"))]
pub fn is_hevc(path: &std::path::Path) -> bool {
    clipping_media::probe(path).is_ok_and(|m| m.codec == "hevc")
}

#[cfg(any(windows, target_os = "linux"))]
mod imp {
    use std::io::{BufRead, BufReader, Read};
    #[cfg(windows)]
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::last_lines;

    /// `CREATE_NO_WINDOW`: niente console che lampeggia.
    #[cfg(windows)]
    const NO_WINDOW: u32 = 0x0800_0000;

    /// Nome del programma nella cartella dell'app.
    #[cfg(windows)]
    const EXE: &str = "ffmpeg.exe";
    #[cfg(not(windows))]
    const EXE: &str = "ffmpeg";

    /// Job Object con `KILL_ON_JOB_CLOSE`: l'handle resta aperto finché vive
    /// l'app, e quando l'app si chiude (anche per un crash) Windows chiude i
    /// processi ffmpeg ancora attivi.
    #[cfg(windows)]
    fn job() -> Option<windows::Win32::Foundation::HANDLE> {
        use std::sync::OnceLock;
        use windows::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        static JOB: OnceLock<Option<usize>> = OnceLock::new();
        let raw = *JOB.get_or_init(|| unsafe {
            let job = CreateJobObjectW(None, None).ok()?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .ok()?;
            Some(job.0 as usize)
        });
        raw.map(|h| windows::Win32::Foundation::HANDLE(h as *mut _))
    }

    /// Mette `child` nel Job Object dell'app (vedi [`job`]).
    #[cfg(windows)]
    fn bind_to_app(child: &std::process::Child) {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::AssignProcessToJobObject;
        let Some(job) = job() else { return };
        let proc = HANDLE(child.as_raw_handle());
        if let Err(e) = unsafe { AssignProcessToJobObject(job, proc) } {
            crate::log_msg(&format!("ffmpeg: job object: {e}"));
        }
    }

    /// Percorso di ffmpeg (nella cartella dell'app).
    fn exe() -> PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join(EXE)))
            .unwrap_or_else(|| PathBuf::from(EXE))
    }

    /// Lancia ffmpeg con `args`. `on_progress` riceve `out_time_us` dalle
    /// righe di `-progress pipe:1`. Con `cancel` alzato il processo si chiude.
    /// L'errore contiene le ultime righe di ffmpeg.
    pub fn run(
        args: &[String],
        mut on_progress: impl FnMut(i64),
        cancel: &AtomicBool,
    ) -> Result<(), String> {
        let exe = exe();
        if !exe.exists() {
            return Err(format!(
                "{EXE} non trovato nella cartella di Clipping: reinstalla l'app."
            ));
        }
        let mut cmd = Command::new(&exe);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        cmd.creation_flags(NO_WINDOW);
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            // Se l'app si chiude (anche per un crash) ffmpeg riceve SIGKILL.
            // SAFETY: solo una chiamata di sistema async-signal-safe.
            unsafe {
                cmd.pre_exec(|| {
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                    Ok(())
                });
            }
        }
        let mut child = cmd.spawn().map_err(|e| format!("ffmpeg non parte: {e}"))?;
        #[cfg(windows)]
        bind_to_app(&child);
        let mut err = child.stderr.take().expect("stderr");
        let err_thread = std::thread::spawn(move || {
            let mut s = Vec::new();
            let _ = err.read_to_end(&mut s);
            String::from_utf8_lossy(&s).into_owned()
        });
        let out = child.stdout.take().expect("stdout");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if let Some(us) = clipping_core::export::parse_progress(&line)
                    && tx.send(us).is_err()
                {
                    break;
                }
            }
        });
        let status = loop {
            while let Ok(us) = rx.try_recv() {
                on_progress(us);
            }
            if cancel.load(Ordering::Acquire) {
                let _ = child.kill();
                let _ = child.wait();
                return Err("annullato".into());
            }
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => return Err(e.to_string()),
            }
        };
        while let Ok(us) = rx.try_recv() {
            on_progress(us);
        }
        let stderr = err_thread.join().unwrap_or_default();
        if status.success() {
            Ok(())
        } else {
            let tail = last_lines(&stderr, 5);
            Err(if tail.is_empty() {
                format!("ffmpeg è uscito con {status}")
            } else {
                tail
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::last_lines;

    #[test]
    fn keeps_last_non_empty_lines() {
        let s = "a\n\nb\n  c  \n\n";
        assert_eq!(last_lines(s, 2), "b\nc");
        assert_eq!(last_lines(s, 9), "a\nb\nc");
        assert_eq!(last_lines("", 3), "");
    }
}
