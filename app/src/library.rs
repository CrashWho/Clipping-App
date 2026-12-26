//! Servizio della libreria: un thread possiede l'indice SQLite, aggiorna
//! miniature e cestino, e pubblica un'istantanea delle clip per la UI.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use clipping_core::index::{ClipMeta, Index, dir_stamps, prune_thumbs, reconcile, thumb_path};
use clipping_core::library::Clip;
use clipping_core::project::{media_dir, project_path};

use crate::bridge::UiEvent;

/// Larghezza delle miniature in pixel.
pub const THUMB_WIDTH: u32 = 960;

#[derive(Debug, Clone, PartialEq)]
pub enum Job {
    /// Riallinea con la cartella; saltato se le cartelle non sono cambiate
    /// (giro periodico).
    Rescan(PathBuf),
    /// Riallinea sempre (apertura finestra, cambio cartella).
    Refresh(PathBuf),
    Add(PathBuf),
    SetTitle(i64, Option<String>),
    Delete(i64),
    /// Link Fireshare, o `None` se la clip non c'è più su Fireshare.
    SetUploaded(i64, Option<String>),
}

pub type ProbeFn = Box<dyn FnMut(&Path) -> Option<ClipMeta> + Send>;
/// (clip, miniatura da scrivere) → riuscita.
pub type ThumbFn = Box<dyn FnMut(&Path, &Path) -> bool + Send>;
pub type TrashFn = Box<dyn FnMut(&Path) -> bool + Send>;

/// Operazioni sui file, sostituibili nei test.
pub struct Parts {
    pub probe: ProbeFn,
    pub thumbnail: ThumbFn,
    pub trash: TrashFn,
    /// Attesa fra i tentativi di lettura di una clip appena salvata.
    pub retry_delay: Duration,
}

pub struct LibraryService {
    tx: Sender<Job>,
    snapshot: Arc<Mutex<Arc<Vec<Clip>>>>,
    thumbs: PathBuf,
    /// Problema da mostrare all'apertura della finestra (indice non aperto).
    warning: Option<String>,
}

impl LibraryService {
    /// Servizio reale: indice su disco, FFmpeg e Cestino di Windows.
    #[cfg(any(windows, target_os = "linux"))]
    pub fn start(
        db: &Path,
        thumbs: PathBuf,
        notify: impl Fn(UiEvent) + Send + 'static,
    ) -> anyhow::Result<LibraryService> {
        let (index, note) = Index::open_or_repair(db)?;
        if let Some(n) = note {
            notify(UiEvent::Error(n));
        }
        Ok(Self::with_parts(index, thumbs, real_parts(), notify))
    }

    /// Come [`start`](Self::start) ma con l'indice in memoria, se quello su
    /// disco non si apre. La finestra mostra `warning` all'apertura.
    #[cfg(any(windows, target_os = "linux"))]
    pub fn in_memory(
        thumbs: PathBuf,
        warning: String,
        notify: impl Fn(UiEvent) + Send + 'static,
    ) -> LibraryService {
        let index = Index::open_in_memory().expect("sqlite in memoria");
        let mut svc = Self::with_parts(index, thumbs, real_parts(), notify);
        svc.warning = Some(warning);
        svc
    }

    pub fn with_parts(
        index: Index,
        thumbs: PathBuf,
        parts: Parts,
        notify: impl Fn(UiEvent) + Send + 'static,
    ) -> LibraryService {
        let (tx, rx) = channel();
        let snapshot = Arc::new(Mutex::new(Arc::new(index.list().unwrap_or_default())));
        let worker = Worker {
            index,
            thumbs: thumbs.clone(),
            parts,
            snapshot: snapshot.clone(),
            notify: Box::new(notify),
            failed: HashSet::new(),
            last_full: None,
            force_next: false,
        };
        let _ = thread::Builder::new()
            .name("clipping-library".into())
            .spawn(move || worker.run(rx));
        LibraryService {
            tx,
            snapshot,
            thumbs,
            warning: None,
        }
    }

    pub fn send(&self, job: Job) {
        let _ = self.tx.send(job);
    }

    /// Clip attuali (non ordinate: l'ordine lo decide la UI).
    /// Per chi manda lavori da un altro thread (la coda di upload).
    pub fn sender(&self) -> Sender<Job> {
        self.tx.clone()
    }

    pub fn snapshot(&self) -> Arc<Vec<Clip>> {
        self.snapshot.lock().map(|s| s.clone()).unwrap_or_default()
    }

    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    pub fn thumbs_dir(&self) -> &Path {
        &self.thumbs
    }
}

/// Operazioni reali: FFmpeg per durata e miniature, Cestino del sistema.
#[cfg(any(windows, target_os = "linux"))]
fn real_parts() -> Parts {
    Parts {
        probe: Box::new(|p| {
            clipping_media::probe(p)
                .inspect_err(|e| crate::log_msg(&format!("libreria: {}: {e:#}", p.display())))
                .ok()
        }),
        thumbnail: Box::new(|clip, out| {
            clipping_media::thumbnail(clip, out, THUMB_WIDTH)
                .inspect_err(|e| crate::log_msg(&format!("miniatura di {}: {e:#}", clip.display())))
                .is_ok()
        }),
        trash: Box::new(move_to_trash),
        retry_delay: Duration::from_millis(300),
    }
}

fn db_err(e: clipping_core::index::Error) -> String {
    format!("Errore dell'indice della libreria: {e}")
}

/// Il thread della libreria decodifica video: priorità bassa (anche per il
/// disco), così non toglie risorse al gioco.
fn background_priority() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
        };
        // SAFETY: pseudo-handle del thread corrente.
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
    }
    #[cfg(target_os = "linux")]
    {
        // Nice 19 per questo thread (su Linux la priorità è per thread).
        // SAFETY: nessuna precondizione; 0 = thread corrente.
        unsafe {
            libc::setpriority(libc::PRIO_PROCESS, 0, 19);
        }
    }
}

struct Worker {
    index: Index,
    thumbs: PathBuf,
    parts: Parts,
    snapshot: Arc<Mutex<Arc<Vec<Clip>>>>,
    notify: Box<dyn Fn(UiEvent) + Send>,
    /// Clip la cui miniatura non si è potuta creare.
    failed: HashSet<PathBuf>,
    /// Ultima scansione completa: impronta della cartella e quando.
    last_full: Option<(DirStamps, Instant)>,
    /// Un `Refresh` arrivato durante una scansione: la prossima è completa.
    force_next: bool,
}

type DirStamps = Vec<(PathBuf, Option<SystemTime>)>;

/// Anche senza cambiamenti visibili nelle cartelle, una scansione completa
/// ogni tanto (clip copiate a mano che crescono, file illeggibili da
/// ritentare).
const FULL_SCAN_EVERY: Duration = Duration::from_secs(30);

impl Worker {
    fn run(mut self, rx: Receiver<Job>) {
        background_priority();
        // Scansioni arrivate mentre se ne faceva già una.
        let mut later: VecDeque<PathBuf> = VecDeque::new();
        loop {
            let job = match later.pop_front() {
                Some(root) => Job::Rescan(root),
                None => match rx.recv() {
                    Ok(job) => job,
                    Err(_) => break,
                },
            };
            if matches!(job, Job::Refresh(_)) {
                self.last_full = None;
            }
            match job {
                Job::Rescan(root) | Job::Refresh(root) => match self.rescan(&root, &rx, &mut later)
                {
                    Ok(None) => {}
                    Ok(Some(0)) => self.publish_if_changed(),
                    Ok(Some(_)) => self.publish(),
                    Err(msg) => {
                        (self.notify)(UiEvent::Error(msg));
                        self.publish();
                    }
                },
                job => self.quick(job),
            }
        }
    }

    /// Lavoro breve (nuova clip, titolo, elimina): eseguito e pubblicato subito.
    fn quick(&mut self, job: Job) {
        if let Err(msg) = self.handle(job) {
            (self.notify)(UiEvent::Error(msg));
        }
        self.publish();
    }

    /// Allinea l'indice alla cartella e pubblica subito; poi crea le miniature
    /// mancanti, lasciando passare avanti i lavori brevi che arrivano nel frattempo.
    fn rescan(
        &mut self,
        root: &Path,
        rx: &Receiver<Job>,
        later: &mut VecDeque<PathBuf>,
    ) -> Result<Option<usize>, String> {
        // Le scansioni periodiche (ogni 2 s a finestra aperta) costano poco
        // se nelle cartelle non è cambiato niente.
        let stamps = dir_stamps(root);
        if std::mem::take(&mut self.force_next) {
            self.last_full = None;
        }
        if let Some((last, at)) = &self.last_full
            && *last == stamps
            && at.elapsed() < FULL_SCAN_EVERY
        {
            return Ok(None);
        }
        let probe = &mut self.parts.probe;
        reconcile(&self.index, root, &mut |p| probe(p)).map_err(db_err)?;
        // Solo a scansione riuscita: se fallisce, la prossima riprova.
        self.last_full = Some((stamps, Instant::now()));
        self.publish_if_changed();
        let mut made = 0;
        for clip in self.index.list().map_err(db_err)? {
            while let Ok(job) = rx.try_recv() {
                match job {
                    Job::Rescan(r) => {
                        if !later.contains(&r) {
                            later.push_back(r);
                        }
                    }
                    Job::Refresh(r) => {
                        // Dopo questa scansione se ne rifà una completa.
                        self.force_next = true;
                        if !later.contains(&r) {
                            later.push_back(r);
                        }
                    }
                    job => self.quick(job),
                }
            }
            let thumb = thumb_path(&self.thumbs, &clip.path);
            // Una miniatura fallita non si ritenta a ogni scansione (la
            // finestra ne fa una ogni 2 s): solo quando la clip cambia.
            if !thumb.exists() && clip.path.exists() && !self.failed.contains(&clip.path) {
                if (self.parts.thumbnail)(&clip.path, &thumb) {
                    made += 1;
                    if made % 8 == 0 {
                        self.publish();
                    }
                } else {
                    self.failed.insert(clip.path.clone());
                }
            }
        }
        let live = self.index.paths().map_err(db_err)?;
        prune_thumbs(&self.thumbs, &live);
        Ok(Some(made))
    }

    /// Pubblica solo se le clip sono cambiate (scansioni periodiche silenziose).
    fn publish_if_changed(&self) {
        let list = self.index.list().unwrap_or_default();
        let same = self.snapshot.lock().map(|s| **s == list).unwrap_or(false);
        if !same {
            self.publish();
        }
    }

    fn publish(&self) {
        let list = self.index.list().unwrap_or_default();
        if let Ok(mut s) = self.snapshot.lock() {
            *s = Arc::new(list);
        }
        (self.notify)(UiEvent::LibraryChanged);
    }

    fn handle(&mut self, job: Job) -> Result<(), String> {
        match job {
            Job::Rescan(_) | Job::Refresh(_) => {}
            Job::Add(path) => {
                self.failed.remove(&path);
                let game = path
                    .parent()
                    .and_then(|d| d.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let mut meta = None;
                for attempt in 0..3 {
                    if attempt > 0 {
                        thread::sleep(self.parts.retry_delay);
                    }
                    meta = (self.parts.probe)(&path);
                    if meta.is_some() {
                        break;
                    }
                }
                let meta = meta.ok_or_else(|| {
                    format!(
                        "Non riesco a leggere la clip {}",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    )
                })?;
                self.index.upsert(&meta, &path, &game).map_err(db_err)?;
                (self.parts.thumbnail)(&path, &thumb_path(&self.thumbs, &path));
            }
            Job::SetUploaded(id, url) => {
                self.index
                    .set_uploaded(id, url.as_deref())
                    .map_err(db_err)?;
            }
            Job::SetTitle(id, title) => {
                let title = title.as_deref().map(str::trim).filter(|t| !t.is_empty());
                self.index.set_title(id, title).map_err(db_err)?;
            }
            Job::Delete(id) => {
                let Some(path) = self.index.path_of(id).map_err(db_err)? else {
                    return Ok(());
                };
                if path.exists() && !(self.parts.trash)(&path) {
                    return Err(
                        "Non ho spostato la clip nel Cestino: è aperta in un altro programma, \
                         oppure l'unità non ha il Cestino. La clip resta."
                            .into(),
                    );
                }
                self.index.remove(id).map_err(db_err)?;
                let _ = std::fs::remove_file(thumb_path(&self.thumbs, &path));
                // Il progetto senza la sua clip non si apre più: va con lei.
                for p in [project_path(&path), media_dir(&path)] {
                    if p.exists() {
                        (self.parts.trash)(&p);
                    }
                }
            }
        }
        Ok(())
    }
}

/// Sposta un file nel Cestino di freedesktop.org (`~/.local/share/Trash`).
/// Se il file è su un altro disco prova `gio trash`; mai cancellato per
/// sempre.
#[cfg(target_os = "linux")]
pub(crate) fn move_to_trash(path: &Path) -> bool {
    let ok = trash_home(path).or_else(|e| {
        crate::log_msg(&format!("cestino: {}: {e}", path.display()));
        let s = std::process::Command::new("gio")
            .arg("trash")
            .arg(path)
            .status()?;
        if s.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!("gio trash: {s}")))
        }
    });
    if let Err(e) = ok {
        crate::log_msg(&format!("cestino: {} non spostato: {e}", path.display()));
        return false;
    }
    !path.exists()
}

#[cfg(target_os = "linux")]
fn trash_home(path: &Path) -> std::io::Result<()> {
    use std::io::Write;
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .ok_or_else(|| std::io::Error::other("home sconosciuta"))?
        .join("Trash");
    let (files, info) = (base.join("files"), base.join("info"));
    std::fs::create_dir_all(&files)?;
    std::fs::create_dir_all(&info)?;
    let abs = std::fs::canonicalize(path)?;
    let name = abs
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip".into());
    // Nome libero: prima il file .trashinfo (create_new), poi lo spostamento.
    for n in 0..1000 {
        let candidate = if n == 0 {
            name.clone()
        } else {
            format!("{n}.{name}")
        };
        let info_path = info.join(format!("{candidate}.trashinfo"));
        let mut f = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&info_path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let mut enc = String::new();
        for b in abs.to_string_lossy().bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' => {
                    enc.push(b as char)
                }
                _ => enc.push_str(&format!("%{b:02X}")),
            }
        }
        writeln!(
            f,
            "[Trash Info]\nPath={enc}\nDeletionDate={}",
            chrono::Local::now().format("%Y-%m-%dT%H:%M:%S")
        )?;
        drop(f);
        return match std::fs::rename(&abs, files.join(&candidate)) {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = std::fs::remove_file(&info_path);
                Err(e)
            }
        };
    }
    Err(std::io::Error::other(
        "troppi file con lo stesso nome nel cestino",
    ))
}

/// Sposta un file nel Cestino. Chiede solo se il file andrebbe perso per sempre.
#[cfg(windows)]
pub(crate) fn move_to_trash(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
        FOF_WANTNUKEWARNING, SHFILEOPSTRUCTW, SHFileOperationW,
    };
    // Lista di percorsi terminata da due NUL.
    let mut from: Vec<u16> = path.as_os_str().encode_wide().collect();
    from.extend([0, 0]);
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: windows::core::PCWSTR(from.as_ptr()),
        // FOF_WANTNUKEWARNING: se il Cestino non può prendere il file (unità
        // USB o di rete, file troppo grande) Windows chiede prima di cancellarlo
        // per sempre; con un "No" l'operazione risulta annullata e la clip resta.
        fFlags: (FOF_ALLOWUNDO
            | FOF_NOCONFIRMATION
            | FOF_WANTNUKEWARNING
            | FOF_SILENT
            | FOF_NOERRORUI)
            .0 as u16,
        ..Default::default()
    };
    // SAFETY: `from` vive per tutta la chiamata.
    let r = unsafe { SHFileOperationW(&mut op) };
    if r != 0 || op.fAnyOperationsAborted.as_bool() {
        crate::log_msg(&format!("cestino: {} (codice {r})", path.display()));
        return false;
    }
    !path.exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("clipping-lib-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn fake_parts(trash_ok: bool) -> Parts {
        Parts {
            probe: Box::new(|p| {
                Some(ClipMeta {
                    duration_ms: 1000,
                    size_bytes: std::fs::metadata(p).ok()?.len(),
                    ..Default::default()
                })
            }),
            thumbnail: Box::new(|_, out| std::fs::write(out, b"jpg").is_ok()),
            trash: Box::new(move |p| trash_ok && std::fs::remove_file(p).is_ok()),
            retry_delay: Duration::from_millis(1),
        }
    }

    /// Aspetta che il servizio smetta di mandare eventi.
    fn settle(rx: &mpsc::Receiver<UiEvent>) {
        while rx.recv_timeout(Duration::from_millis(300)).is_ok() {}
    }

    /// Servizio con miniature lente che scrivono nel `log` cosa succede.
    fn logged(name: &str, log: Arc<Mutex<Vec<String>>>) -> (LibraryService, PathBuf) {
        let root = tmpdir(name);
        let mut parts = fake_parts(true);
        let (l1, l2, l3) = (log.clone(), log.clone(), log);
        parts.thumbnail = Box::new(move |clip, out| {
            thread::sleep(Duration::from_millis(40));
            l1.lock().unwrap().push(format!("thumb:{}", clip.display()));
            std::fs::write(out, b"jpg").is_ok()
        });
        parts.probe = Box::new(move |p| {
            l2.lock().unwrap().push(format!("probe:{}", p.display()));
            Some(ClipMeta {
                duration_ms: 1000,
                size_bytes: std::fs::metadata(p).ok()?.len(),
                ..Default::default()
            })
        });
        let svc = LibraryService::with_parts(
            Index::open_in_memory().unwrap(),
            root.join("thumbs"),
            parts,
            move |ev| {
                if ev == UiEvent::LibraryChanged {
                    l3.lock().unwrap().push("changed".into());
                }
            },
        );
        std::fs::create_dir_all(root.join("thumbs")).unwrap();
        (svc, root)
    }

    fn pos(log: &[String], f: impl Fn(&str) -> bool) -> usize {
        log.iter()
            .position(|l| f(l))
            .expect("voce mancante nel log")
    }

    #[test]
    fn rescan_publishes_before_thumbnails() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (svc, root) = logged("early", log.clone());
        for i in 0..3 {
            put(&root, "R6", &format!("R6_2026-12-02_10-00-0{i}.mp4"));
        }
        svc.send(Job::Rescan(root.join("clip")));
        thread::sleep(Duration::from_millis(600));
        let log = log.lock().unwrap();
        assert!(pos(&log, |l| l == "changed") < pos(&log, |l| l.starts_with("thumb:")));
    }

    #[test]
    fn new_clip_jumps_ahead_of_thumbnails() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (svc, root) = logged("urgent", log.clone());
        for i in 0..6 {
            put(&root, "R6", &format!("R6_2026-12-02_10-00-0{i}.mp4"));
        }
        let f = put(&root.join("nuove"), "OW", "OW_2026-12-02_11-00-00.mp4");
        svc.send(Job::Rescan(root.join("clip")));
        svc.send(Job::Add(f.clone()));
        thread::sleep(Duration::from_millis(900));
        let log = log.lock().unwrap();
        let add = pos(&log, |l| l == format!("probe:{}", f.display()));
        let last_thumb = log
            .iter()
            .rposition(|l| l.starts_with("thumb:") && l.contains("R6"))
            .unwrap();
        assert!(add < last_thumb, "{log:?}");
    }

    /// Aspetta il prossimo evento del servizio.
    fn wait(rx: &mpsc::Receiver<UiEvent>) -> UiEvent {
        rx.recv_timeout(Duration::from_secs(5))
            .expect("nessun evento")
    }

    fn service(name: &str, trash_ok: bool) -> (LibraryService, mpsc::Receiver<UiEvent>, PathBuf) {
        let root = tmpdir(name);
        let thumbs = root.join("thumbs");
        std::fs::create_dir_all(&thumbs).unwrap();
        let (tx, rx) = mpsc::channel();
        let svc = LibraryService::with_parts(
            Index::open_in_memory().unwrap(),
            thumbs,
            fake_parts(trash_ok),
            move |ev| {
                let _ = tx.send(ev);
            },
        );
        (svc, rx, root)
    }

    #[test]
    fn periodic_rescan_skips_unchanged_folders() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let (svc, root) = logged("skip", log.clone());
        let probes = |log: &Arc<Mutex<Vec<String>>>| {
            log.lock()
                .unwrap()
                .iter()
                .filter(|l| l.starts_with("probe:"))
                .count()
        };
        // Aspetta che il servizio abbia finito: un Rescan è sequenziale, una
        // pubblicazione arriva dopo ogni scansione completa.
        let settle = |n: usize| {
            for _ in 0..100 {
                if probes(&log) >= n {
                    break;
                }
                thread::sleep(Duration::from_millis(30));
            }
            thread::sleep(Duration::from_millis(100));
        };
        let a = put(&root, "R6", "R6_2026-12-02_10-00-00.mp4");
        svc.send(Job::Rescan(root.join("clip")));
        settle(1);
        assert_eq!(probes(&log), 1);
        // Il file cresce ma le cartelle non cambiano: scansione saltata.
        std::fs::write(&a, b"01234567890123456789").unwrap();
        svc.send(Job::Rescan(root.join("clip")));
        settle(2);
        assert_eq!(probes(&log), 1);
        // Refresh (apertura finestra) riallinea comunque.
        svc.send(Job::Refresh(root.join("clip")));
        settle(2);
        assert_eq!(probes(&log), 2);
    }

    fn put(root: &Path, game: &str, name: &str) -> PathBuf {
        let dir = root.join("clip").join(game);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, b"0123456789").unwrap();
        p
    }

    #[test]
    fn service_add_then_snapshot() {
        let (svc, rx, root) = service("add", true);
        let p = put(&root, "Minecraft", "Minecraft_2026-12-02_10-00-00.mp4");
        svc.send(Job::Add(p.clone()));
        assert_eq!(wait(&rx), UiEvent::LibraryChanged);
        let snap = svc.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].game, "Minecraft");
        assert!(thumb_path(svc.thumbs_dir(), &p).exists());

        svc.send(Job::SetTitle(snap[0].id, Some("  Base  ".into())));
        wait(&rx);
        assert_eq!(svc.snapshot()[0].title.as_deref(), Some("Base"));
        svc.send(Job::SetTitle(snap[0].id, Some("   ".into())));
        wait(&rx);
        assert_eq!(svc.snapshot()[0].title, None);

        svc.sender()
            .send(Job::SetUploaded(snap[0].id, Some("https://fs/w/1".into())))
            .unwrap();
        wait(&rx);
        assert_eq!(
            svc.snapshot()[0].uploaded_url.as_deref(),
            Some("https://fs/w/1")
        );
        svc.sender()
            .send(Job::SetUploaded(snap[0].id, None))
            .unwrap();
        wait(&rx);
        assert_eq!(svc.snapshot()[0].uploaded_url, None);
    }

    #[test]
    fn rescan_finds_and_forgets_files() {
        let (svc, rx, root) = service("rescan", true);
        let p = put(&root, "R6", "R6_2026-12-02_10-00-00.mp4");
        svc.send(Job::Rescan(root.join("clip")));
        wait(&rx);
        assert_eq!(svc.snapshot().len(), 1);
        settle(&rx);
        std::fs::remove_file(&p).unwrap();
        svc.send(Job::Rescan(root.join("clip")));
        settle(&rx);
        assert!(svc.snapshot().is_empty());
        assert!(!thumb_path(svc.thumbs_dir(), &p).exists());
    }

    #[test]
    fn rescan_without_changes_is_silent() {
        let (svc, rx, root) = service("quiet", true);
        put(&root, "R6", "R6_2026-12-02_10-00-00.mp4");
        svc.send(Job::Rescan(root.join("clip")));
        settle(&rx);
        svc.send(Job::Rescan(root.join("clip")));
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err());
    }

    #[test]
    fn delete_removes_only_when_trash_succeeds() {
        let (svc, rx, root) = service("del-fail", false);
        let p = put(&root, "R6", "R6_2026-12-02_10-00-00.mp4");
        svc.send(Job::Add(p.clone()));
        wait(&rx);
        let id = svc.snapshot()[0].id;
        svc.send(Job::Delete(id));
        assert!(matches!(wait(&rx), UiEvent::Error(_)));
        assert_eq!(wait(&rx), UiEvent::LibraryChanged);
        assert_eq!(svc.snapshot().len(), 1);
        assert!(p.exists());

        let (svc, rx, root) = service("del-ok", true);
        let p = put(&root, "R6", "R6_2026-12-02_10-00-00.mp4");
        let project = project_path(&p);
        std::fs::create_dir_all(project.parent().unwrap()).unwrap();
        std::fs::write(&project, b"{}").unwrap();
        svc.send(Job::Add(p.clone()));
        wait(&rx);
        svc.send(Job::Delete(svc.snapshot()[0].id));
        wait(&rx);
        assert!(svc.snapshot().is_empty());
        assert!(!p.exists());
        assert!(!project.exists(), "il progetto va nel Cestino con la clip");
    }

    #[test]
    fn add_unreadable_reports_error() {
        let root = tmpdir("bad");
        let (tx, rx) = mpsc::channel();
        let mut parts = fake_parts(true);
        parts.probe = Box::new(|_| None);
        let svc = LibraryService::with_parts(
            Index::open_in_memory().unwrap(),
            root.join("thumbs"),
            parts,
            move |ev| {
                let _ = tx.send(ev);
            },
        );
        svc.send(Job::Add(root.join("G").join("x.mp4")));
        assert!(matches!(wait(&rx), UiEvent::Error(_)));
        assert!(svc.snapshot().is_empty());
    }
}
