//! Servizio della libreria: un thread possiede l'indice SQLite, aggiorna
//! miniature e cestino, e pubblica un'istantanea delle clip per la UI.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use clipping_core::cleanup::{self, GB, Used, is_protected, plan};
use clipping_core::index::{ClipMeta, Index, dir_stamps, prune_thumbs, reconcile, thumb_path};
use clipping_core::library::Clip;
use clipping_core::project::{media_dir, project_path};

use crate::bridge::UiEvent;

/// Larghezza delle miniature in pixel.
pub const THUMB_WIDTH: u32 = 960;

#[derive(Debug, Clone)]
pub enum Job {
    /// Riallinea con la cartella; saltato se le cartelle non sono cambiate
    /// (giro periodico).
    Rescan(PathBuf),
    /// Riallinea sempre (apertura finestra, cambio cartella).
    Refresh(PathBuf),
    Add(PathBuf),
    /// Come `Add`, con un titolo (export di un montaggio).
    AddTitled(PathBuf, String),
    SetTitle(i64, Option<String>),
    Delete(i64),
    /// Link Fireshare, o `None` se la clip non c'è più su Fireshare.
    SetUploaded(i64, Option<String>),
    /// Mette o toglie la stella.
    SetFavorite(Vec<i64>, bool),
    /// Limite in GB della pulizia automatica; `None` = spenta.
    SetCleanup(Option<u32>),
    /// Cambia il limite solo se la pulizia è accesa: spostare lo slider non
    /// deve mai riaccenderla.
    SetLimit(u32),
    /// Risponde quando i lavori mandati prima sono finiti.
    Flush(Sender<()>),
}

/// Stato della pulizia automatica, per la finestra.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CleanupState {
    /// Limite in GB; `None` = spenta.
    pub limit: Option<u32>,
    /// Perché è ferma.
    pub problem: Option<String>,
    /// Sopra il limite anche senza più niente da eliminare.
    pub short: bool,
}

/// Clip aperte adesso nella finestra: la pulizia le aspetta.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct InUse {
    /// Editor aperto: può usare qualunque clip, non si elimina niente.
    pub editor: bool,
    pub clip: Option<i64>,
}

type UploadingFn = Box<dyn Fn() -> HashSet<i64> + Send>;

/// Cosa la finestra sta usando, letto dal thread della libreria.
#[derive(Default)]
struct Shared {
    snapshot: Mutex<Arc<Vec<Clip>>>,
    cleanup: Mutex<CleanupState>,
    in_use: Mutex<InUse>,
    uploading: Mutex<Option<UploadingFn>>,
    /// Il programma si chiude: la scansione in corso non legge altri file.
    closing: AtomicBool,
    /// Indice in memoria perché quello su disco non si apre.
    volatile: AtomicBool,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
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
    /// Cancella per sempre (solo per la pulizia automatica).
    pub remove: TrashFn,
    /// Export in corso: per ora non si elimina niente.
    pub exporting: Box<dyn Fn() -> bool + Send>,
    /// Attesa fra i tentativi di lettura di una clip appena salvata.
    pub retry_delay: Duration,
    /// Attesa fra un cambiamento e il controllo della pulizia automatica.
    pub tidy_delay: Duration,
}

pub struct LibraryService {
    tx: Sender<Job>,
    shared: Arc<Shared>,
    thumbs: PathBuf,
    /// Problema da mostrare all'apertura della finestra (indice non aperto).
    warning: Option<String>,
    /// Indice rimesso a posto: da dire una volta, alla prima apertura.
    note: Mutex<Option<String>>,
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
        if let Some(n) = &note {
            crate::log_msg(&format!("libreria: {n}"));
        }
        let svc = Self::with_parts(index, thumbs, real_parts(), notify);
        *lock(&svc.note) = note;
        Ok(svc)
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
        svc.shared.volatile.store(true, Ordering::Relaxed);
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
        let worker = Worker::new(index, thumbs.clone(), parts, Box::new(notify));
        let shared = worker.shared.clone();
        let _ = thread::Builder::new()
            .name("clipping-library".into())
            .spawn(move || worker.run(rx));
        LibraryService {
            tx,
            shared,
            thumbs,
            warning: None,
            note: Mutex::new(None),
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
        lock(&self.shared.snapshot).clone()
    }

    /// Prima di uscire: aspetta (qualche secondo al massimo) che i lavori già
    /// mandati siano nell'indice. Perdere una stella o il limite nuovo
    /// farebbe eliminare clip da tenere.
    pub fn finish(&self) {
        self.shared.closing.store(true, Ordering::Relaxed);
        let (tx, rx) = channel();
        self.send(Job::Flush(tx));
        let _ = rx.recv_timeout(Duration::from_secs(5));
    }

    pub fn cleanup(&self) -> CleanupState {
        lock(&self.shared.cleanup).clone()
    }

    /// Clip o editor aperti nella finestra.
    pub fn set_in_use(&self, what: InUse) {
        *lock(&self.shared.in_use) = what;
    }

    /// Da dove si sa quali clip sono in coda o in caricamento.
    pub fn set_uploading(&self, f: impl Fn() -> HashSet<i64> + Send + 'static) {
        *lock(&self.shared.uploading) = Some(Box::new(f));
    }

    /// Avviso sull'indice rimesso a posto, una volta sola.
    pub fn take_note(&self) -> Option<String> {
        lock(&self.note).take()
    }

    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    pub fn thumbs_dir(&self) -> &Path {
        &self.thumbs
    }
}

/// Un giro di pulizia senza finestra (Linux, dove la libreria vive solo con
/// la finestra aperta): riallinea l'indice, aggiorna le scadenze, elimina le
/// scadute. Ritorna gli eventi da mostrare.
#[cfg(target_os = "linux")]
pub fn tidy_once(db: &Path, thumbs: PathBuf, root: &Path) -> anyhow::Result<Vec<UiEvent>> {
    background_priority();
    let (index, note) = Index::open_or_repair(db)?;
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let mut parts = real_parts();
    reconcile(&index, root, &mut |p| (parts.probe)(p))?;
    let mut worker = Worker::new(
        index,
        thumbs,
        parts,
        Box::new(move |ev| lock(&sink).push(ev)),
    );
    worker.root = Some(root.to_path_buf());
    let (_tx, rx) = channel();
    let done = worker.tidy(&rx).map(|_| ());
    let mut out = std::mem::take(&mut *lock(&events));
    out.extend(note.into_iter().chain(done.err()).map(UiEvent::Error));
    Ok(out)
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
        remove: Box::new(|p| {
            std::fs::remove_file(p)
                .inspect_err(|e| crate::log_msg(&format!("pulizia: {}: {e}", p.display())))
                .is_ok()
        }),
        exporting: Box::new(crate::editor::export::busy),
        retry_delay: Duration::from_millis(300),
        tidy_delay: Duration::from_secs(3),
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
    shared: Arc<Shared>,
    notify: Box<dyn Fn(UiEvent) + Send>,
    /// Clip la cui miniatura non si è potuta creare.
    failed: HashSet<PathBuf>,
    /// Ultima scansione completa: impronta della cartella e quando.
    last_full: Option<(DirStamps, Instant)>,
    /// Un `Refresh` arrivato durante una scansione: la prossima è completa.
    force_next: bool,
    /// Cartella delle clip (dall'ultima scansione).
    root: Option<PathBuf>,
    /// Lavori arrivati durante la pulizia: passano prima loro.
    stash: VecDeque<Job>,
    /// Lavori fatti durante una scansione: la pulizia va riguardata.
    touched: bool,
}

type DirStamps = Vec<(PathBuf, Option<SystemTime>)>;

/// Anche senza cambiamenti visibili nelle cartelle, una scansione completa
/// ogni tanto (clip copiate a mano che crescono, file illeggibili da
/// ritentare).
const FULL_SCAN_EVERY: Duration = Duration::from_secs(30);
/// Ogni quanto si guardano le scadenze se non cambia niente.
const TIDY_EVERY: Duration = Duration::from_secs(30 * 60);
/// Una clip scaduta era in uso: si riprova dopo un po'.
const TIDY_RETRY: Duration = Duration::from_secs(60);
/// Chiave in `meta`: giorno dell'ultima notifica "in scadenza".
const NOTICE_KEY: &str = "expire_notice";
/// Chiave in `meta`: ora dell'ultimo controllo (vedi `cleanup::after_gap`).
const CLOCK_KEY: &str = "cleanup_clock";

impl Worker {
    fn new(
        index: Index,
        thumbs: PathBuf,
        parts: Parts,
        notify: Box<dyn Fn(UiEvent) + Send>,
    ) -> Worker {
        let shared = Shared {
            snapshot: Mutex::new(Arc::new(index.list().unwrap_or_default())),
            cleanup: Mutex::new(CleanupState {
                limit: index.cleanup().unwrap_or_default(),
                ..Default::default()
            }),
            ..Default::default()
        };
        Worker {
            index,
            thumbs,
            parts,
            shared: Arc::new(shared),
            notify,
            failed: HashSet::new(),
            last_full: None,
            force_next: false,
            root: None,
            stash: VecDeque::new(),
            touched: false,
        }
    }

    fn run(mut self, rx: Receiver<Job>) {
        background_priority();
        // Scansioni arrivate mentre se ne faceva già una.
        let mut later: VecDeque<PathBuf> = VecDeque::new();
        let mut tidy_at = Instant::now() + self.parts.tidy_delay;
        loop {
            let job = if let Some(job) = self.stash.pop_front() {
                job
            } else if let Some(root) = later.pop_front() {
                Job::Rescan(root)
            } else {
                match rx.recv_timeout(tidy_at.saturating_duration_since(Instant::now())) {
                    Ok(job) => job,
                    Err(RecvTimeoutError::Timeout) => {
                        let next = self.tidy(&rx).unwrap_or_else(|msg| {
                            (self.notify)(UiEvent::Error(msg));
                            TIDY_EVERY
                        });
                        self.publish_if_changed();
                        tidy_at = Instant::now() + next;
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            };
            if matches!(job, Job::Refresh(_)) {
                self.last_full = None;
            }
            let soon = Instant::now() + self.parts.tidy_delay;
            let changed = match job {
                Job::Rescan(root) | Job::Refresh(root) => {
                    let new_root = self.root.as_ref() != Some(&root);
                    self.root = Some(root.clone());
                    let changed = match self.rescan(&root, &rx, &mut later) {
                        Ok(None) => false,
                        Ok(Some(0)) => self.publish_if_changed(),
                        Ok(Some(_)) => {
                            self.publish();
                            true
                        }
                        Err(msg) => {
                            (self.notify)(UiEvent::Error(msg));
                            self.publish();
                            false
                        }
                    };
                    changed || new_root
                }
                job => {
                    if matches!(job, Job::SetCleanup(_) | Job::SetLimit(_)) {
                        // L'utente sta guardando: le scadenze si vedono subito.
                        tidy_at = Instant::now();
                    }
                    self.quick(job);
                    true
                }
            };
            if changed | std::mem::take(&mut self.touched) {
                tidy_at = tidy_at.min(soon);
            }
        }
    }

    /// Lavoro breve (nuova clip, titolo, elimina): eseguito e pubblicato subito.
    fn quick(&mut self, job: Job) {
        self.touched = true;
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
        let closing = &self.shared.closing;
        reconcile(&self.index, root, &mut |p| {
            // Le clip non lette si ritentano alla prossima apertura.
            if closing.load(Ordering::Relaxed) {
                return None;
            }
            probe(p)
        })
        .map_err(db_err)?;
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
            if self.shared.closing.load(Ordering::Relaxed) {
                break;
            }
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
    /// Vero se sono cambiate.
    fn publish_if_changed(&self) -> bool {
        let list = self.index.list().unwrap_or_default();
        let same = **lock(&self.shared.snapshot) == list;
        if !same {
            self.publish();
        }
        !same
    }

    fn publish(&self) {
        let list = self.index.list().unwrap_or_default();
        *lock(&self.shared.snapshot) = Arc::new(list);
        (self.notify)(UiEvent::LibraryChanged);
    }

    /// Pulizia automatica: aggiorna le scadenze ed elimina le clip scadute.
    /// Nel dubbio (progetto illeggibile, disco assente, clip in uso) non
    /// elimina. Ritorna fra quanto riguardare.
    fn tidy(&mut self, rx: &Receiver<Job>) -> Result<Duration, String> {
        let mut st = CleanupState {
            limit: self.index.cleanup().map_err(db_err)?,
            ..Default::default()
        };
        let (Some(gb), Some(root)) = (st.limit, self.root.clone()) else {
            self.set_cleanup_state(st);
            return Ok(TIDY_EVERY);
        };
        let now = chrono::Local::now().naive_local();
        let last = self.index.meta(CLOCK_KEY).map_err(db_err)?;
        let last = last.and_then(|t| t.parse().ok());
        self.index
            .set_meta(CLOCK_KEY, Some(&format!("{now:?}")))
            .map_err(db_err)?;
        let all = self.index.list().map_err(db_err)?;
        // File cancellati a mano e non ancora tolti dall'indice, o lo stesso
        // file con due percorsi: contarli farebbe eliminare clip di troppo.
        let (mut clips, dropped) = cleanup::distinct(all.clone());
        cleanup::after_gap(&mut clips, last, now);
        let limit = u64::from(gb) * GB;
        let total: u64 = clips.iter().map(|c| c.size_bytes).sum();
        if total <= limit && clips.iter().all(|c| c.expires.is_none()) {
            self.set_cleanup_state(st);
            return Ok(TIDY_EVERY);
        }
        // Prima di leggere i progetti: un editor chiuso subito dopo può averne
        // salvato uno che qui non si vede.
        let editing = lock(&self.shared.in_use).editor || (self.parts.exporting)();
        let used = match Used::read(&all, &root) {
            Ok(u) => u,
            Err(why) => {
                st.problem = Some(why.to_string());
                self.set_cleanup_state(st);
                return Ok(TIDY_EVERY);
            }
        };
        let plan = plan(&clips, &used, limit, now);
        self.index
            .set_expires(&dropped, None)
            .and_then(|()| self.index.set_expires(&plan.cancel, None))
            .and_then(|()| {
                self.index
                    .set_expires(&plan.expire, Some(cleanup::expiry(now)))
            })
            .map_err(db_err)?;
        st.short = plan.short;
        self.set_cleanup_state(st);
        if !plan.expire.is_empty() {
            // Una notifica al giorno, non a ogni clip salvata.
            let today = now.date().to_string();
            if self.index.meta(NOTICE_KEY).map_err(db_err)?.as_ref() != Some(&today) {
                self.index
                    .set_meta(NOTICE_KEY, Some(&today))
                    .map_err(db_err)?;
                (self.notify)(UiEvent::Expiring(plan.expire.len()));
            }
        }
        for id in plan.due {
            if editing || self.in_use(id) {
                return Ok(TIDY_RETRY);
            }
            // Una stella o un titolo appena messi sono ancora in coda: prima
            // si applicano, poi si ricontrolla tutto. (Dopo `in_use`: un
            // upload finito mette il link in coda e poi libera la clip.)
            if let Ok(job) = rx.try_recv() {
                self.stash.push_back(job);
                return Ok(self.parts.tidy_delay);
            }
            let Some(clip) = self.index.get(id).map_err(db_err)? else {
                continue;
            };
            if clip.expires.is_none_or(|t| t > now)
                || is_protected(&clip, &used)
                || !matches!(project_path(&clip.path).try_exists(), Ok(false))
            {
                continue;
            }
            // File aperto da un altro programma: resta, si riprova più tardi.
            if !(self.parts.remove)(&clip.path) {
                continue;
            }
            crate::log_msg(&format!(
                "pulizia: eliminata {} (registrata il {})",
                clip.path.display(),
                clip.created.format("%Y-%m-%d %H:%M")
            ));
            self.index.remove(id).map_err(db_err)?;
            let _ = std::fs::remove_file(thumb_path(&self.thumbs, &clip.path));
        }
        Ok(TIDY_EVERY)
    }

    /// La clip è aperta, in caricamento, o potrebbe servire a editor o export.
    fn in_use(&self, id: i64) -> bool {
        let open = *lock(&self.shared.in_use);
        open.editor
            || open.clip == Some(id)
            || (self.parts.exporting)()
            || lock(&self.shared.uploading)
                .as_ref()
                .is_some_and(|f| f().contains(&id))
    }

    fn set_cleanup_state(&self, st: CleanupState) {
        let mut cur = lock(&self.shared.cleanup);
        if *cur == st {
            return;
        }
        if let Some(why) = &st.problem
            && cur.problem != st.problem
        {
            crate::log_msg(why);
        }
        *cur = st;
        drop(cur);
        (self.notify)(UiEvent::LibraryChanged);
    }

    fn handle(&mut self, job: Job) -> Result<(), String> {
        match job {
            Job::Rescan(_) | Job::Refresh(_) => {}
            Job::Flush(done) => {
                let _ = done.send(());
            }
            Job::AddTitled(path, title) => {
                self.handle(Job::Add(path.clone()))?;
                if let Some(id) = self.index.id_of(&path).map_err(db_err)? {
                    self.handle(Job::SetTitle(id, Some(title)))?;
                }
            }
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
            Job::SetFavorite(ids, on) => {
                self.index.set_favorite(&ids, on).map_err(db_err)?;
            }
            Job::SetCleanup(gb) => {
                if gb.is_some() && self.shared.volatile.load(Ordering::Relaxed) {
                    // Qui le preferite non ci sono: eliminerebbe anche quelle.
                    return Err(
                        "La pulizia automatica non si accende: l'indice della libreria non si \
                         è aperto. Riavvia Clipping."
                            .into(),
                    );
                }
                self.index.set_cleanup(gb).map_err(db_err)?;
                self.set_cleanup_state(CleanupState {
                    limit: gb,
                    ..Default::default()
                });
            }
            Job::SetLimit(gb) => {
                if self.index.cleanup().map_err(db_err)?.is_some() {
                    self.index.set_cleanup(Some(gb)).map_err(db_err)?;
                    lock(&self.shared.cleanup).limit = Some(gb);
                }
            }
            Job::SetTitle(id, title) => {
                let title = title.as_deref().map(str::trim).filter(|t| !t.is_empty());
                self.index.set_title(id, title).map_err(db_err)?;
            }
            Job::Delete(id) => {
                let Some(clip) = self.index.get(id).map_err(db_err)? else {
                    return Ok(());
                };
                let path = clip.path.clone();
                if path.exists() && !(self.parts.trash)(&path) {
                    return Err(
                        "Non ho spostato la clip nel Cestino: è aperta in un altro programma, \
                         oppure l'unità non ha il Cestino. La clip resta."
                            .into(),
                    );
                }
                // Rimessa a posto dal Cestino, ritrova stella e titolo.
                self.index.forget(&clip).map_err(db_err)?;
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
            remove: Box::new(|p| std::fs::remove_file(p).is_ok()),
            exporting: Box::new(|| false),
            retry_delay: Duration::from_millis(1),
            tidy_delay: Duration::from_millis(50),
        }
    }

    /// Aspetta che il servizio smetta di mandare eventi.
    fn settle(rx: &mpsc::Receiver<UiEvent>) {
        while rx.recv_timeout(Duration::from_millis(300)).is_ok() {}
    }

    /// Aspetta che `ok` diventi vero. A differenza di [`settle`] regge un
    /// computer lento, dove fra due eventi passano più di 300 ms.
    fn until(what: &str, ok: impl Fn() -> bool) {
        let start = std::time::Instant::now();
        while !ok() {
            assert!(start.elapsed() < Duration::from_secs(10), "mai: {what}");
            thread::sleep(Duration::from_millis(5));
        }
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
    fn exported_montage_gets_its_name() {
        let (svc, rx, root) = service("titled", true);
        let p = put(&root, "Montaggi", "Clutch.mp4");
        svc.send(Job::AddTitled(p.clone(), "Clutch".into()));
        settle(&rx);
        let snap = svc.snapshot();
        assert_eq!(snap[0].title.as_deref(), Some("Clutch"));
        assert_eq!(snap[0].game, "Montaggi");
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

    // --- pulizia automatica ---

    use clipping_core::project::Project;

    /// Worker senza thread: si chiama `tidy` a mano. Le clip pesano 60 GB
    /// ciascuna (solo nell'indice) e il limite è 100 GB: con tre clip la più
    /// vecchia è di troppo... e la seconda anche.
    struct Tidy {
        w: Worker,
        root: PathBuf,
        events: Arc<Mutex<Vec<UiEvent>>>,
        ids: Vec<i64>,
        paths: Vec<PathBuf>,
        tx: Sender<Job>,
        rx: Receiver<Job>,
    }

    impl Tidy {
        fn new(name: &str, n: u32) -> Tidy {
            let base = tmpdir(name);
            std::fs::create_dir_all(base.join("thumbs")).unwrap();
            let events = Arc::new(Mutex::new(Vec::new()));
            let sink = events.clone();
            let mut w = Worker::new(
                Index::open_in_memory().unwrap(),
                base.join("thumbs"),
                fake_parts(true),
                Box::new(move |e| sink.lock().unwrap().push(e)),
            );
            let root = base.join("clip");
            w.root = Some(root.clone());
            w.index.set_cleanup(Some(100)).unwrap();
            let (tx, rx) = channel();
            let mut t = Tidy {
                w,
                root,
                events,
                ids: vec![],
                paths: vec![],
                tx,
                rx,
            };
            for i in 0..n {
                let p = put(&base, "R6", &format!("R6_2026-12-02_10-00-0{i}.mp4"));
                std::fs::write(thumb_path(&t.w.thumbs, &p), b"jpg").unwrap();
                let meta = ClipMeta {
                    size_bytes: 60 * GB,
                    ..Default::default()
                };
                t.ids.push(t.w.index.upsert(&meta, &p, "R6").unwrap());
                t.paths.push(p);
            }
            t
        }

        fn run(&mut self) -> Duration {
            self.w.tidy(&self.rx).unwrap()
        }

        /// Come se i 7 giorni fossero passati.
        fn expire_all(&mut self) {
            let past = chrono::Local::now().naive_local() - chrono::Duration::hours(1);
            for c in self.w.index.list().unwrap() {
                if c.expires.is_some() {
                    self.w.index.set_expires(&[c.id], Some(past)).unwrap();
                }
            }
        }

        fn expiring(&self) -> Vec<i64> {
            let mut v: Vec<i64> = self
                .w
                .index
                .list()
                .unwrap()
                .iter()
                .filter(|c| c.expires.is_some())
                .map(|c| c.id)
                .collect();
            v.sort();
            v
        }

        fn state(&self) -> CleanupState {
            lock(&self.w.shared.cleanup).clone()
        }
    }

    #[test]
    fn tidy_warns_then_deletes_after_seven_days() {
        let mut t = Tidy::new("tidy", 3);
        t.run();
        assert_eq!(t.expiring(), t.ids[..2]);
        assert!(t.paths.iter().all(|p| p.exists()));
        assert!(t.events.lock().unwrap().contains(&UiEvent::Expiring(2)));
        // Secondo giro: niente di nuovo, nessun'altra notifica.
        t.events.lock().unwrap().clear();
        t.run();
        assert!(t.events.lock().unwrap().is_empty());
        t.expire_all();
        assert_eq!(t.run(), TIDY_EVERY);
        assert!(!t.paths[0].exists() && !t.paths[1].exists() && t.paths[2].exists());
        assert!(!thumb_path(&t.w.thumbs, &t.paths[0]).exists());
        assert!(thumb_path(&t.w.thumbs, &t.paths[2]).exists());
        assert_eq!(t.w.index.list().unwrap().len(), 1);
    }

    #[test]
    fn tidy_off_or_under_the_limit_does_nothing() {
        let mut t = Tidy::new("tidy-off", 3);
        t.w.index.set_cleanup(None).unwrap();
        t.run();
        assert!(t.expiring().is_empty());
        t.w.index.set_cleanup(Some(100)).unwrap();
        t.run();
        t.expire_all();
        // Limite alzato prima dell'eliminazione: scadenze annullate.
        t.w.index.set_cleanup(Some(200)).unwrap();
        t.run();
        assert!(t.expiring().is_empty() && t.paths.iter().all(|p| p.exists()));
    }

    #[test]
    fn tidy_spares_clips_in_use() {
        let mut t = Tidy::new("tidy-use", 3);
        t.run();
        t.expire_all();
        let shared = t.w.shared.clone();
        let spared = |t: &mut Tidy| {
            assert_eq!(t.run(), TIDY_RETRY);
            assert!(t.paths[0].exists());
        };
        lock(&shared.in_use).clip = Some(t.ids[0]);
        spared(&mut t);
        *lock(&shared.in_use) = InUse {
            editor: true,
            clip: None,
        };
        spared(&mut t);
        *lock(&shared.in_use) = InUse::default();
        let id = t.ids[0];
        *lock(&shared.uploading) = Some(Box::new(move || [id].into()));
        spared(&mut t);
        *lock(&shared.uploading) = None;
        t.w.parts.exporting = Box::new(|| true);
        spared(&mut t);
        t.w.parts.exporting = Box::new(|| false);
        t.run();
        assert!(!t.paths[0].exists());
    }

    #[test]
    fn a_star_still_in_the_queue_saves_the_clip() {
        let mut t = Tidy::new("tidy-star", 3);
        t.run();
        t.expire_all();
        t.tx.send(Job::SetFavorite(vec![t.ids[0]], true)).unwrap();
        t.run();
        assert!(t.paths.iter().all(|p| p.exists()));
        let job = t.w.stash.pop_front().unwrap();
        t.w.handle(job).unwrap();
        t.run();
        assert!(t.paths[0].exists(), "la preferita resta");
        assert!(!t.paths[1].exists());
    }

    #[test]
    fn tidy_stops_on_unreadable_project_or_missing_disk() {
        let mut t = Tidy::new("tidy-stop", 3);
        t.run();
        t.expire_all();
        let bad = t.root.join("Progetti/R6/altro.clipproj");
        std::fs::create_dir_all(bad.parent().unwrap()).unwrap();
        std::fs::write(&bad, b"{").unwrap();
        t.run();
        assert!(t.state().problem.unwrap().contains("altro.clipproj"));
        assert!(t.paths.iter().all(|p| p.exists()));
        std::fs::remove_file(&bad).unwrap();
        // Una clip su un disco scollegato: anche i progetti di là non si leggono.
        let away = PathBuf::from("/disco-scollegato/R6/R6_2026-12-01_10-00-00.mp4");
        t.w.index.upsert(&ClipMeta::default(), &away, "R6").unwrap();
        t.run();
        assert!(t.state().problem.unwrap().contains("disco-scollegato"));
        assert!(t.paths.iter().all(|p| p.exists()));
    }

    #[test]
    fn tidy_respects_projects_made_in_the_meantime() {
        let mut t = Tidy::new("tidy-proj", 3);
        t.run();
        t.expire_all();
        // Un progetto della clip più nuova che usa anche la più vecchia.
        let mut p = Project::from_clip(&t.paths[2], 1920, 1080, 60, 1_000_000, 1);
        p.add_media_file(&t.paths[0]);
        let out = project_path(&t.paths[2]);
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        p.save(&out).unwrap();
        t.run();
        assert!(t.paths[0].exists() && t.paths[2].exists());
        assert!(!t.paths[1].exists());
        assert!(t.state().short, "le protette pesano 120 GB su 100");
    }

    #[test]
    fn files_already_gone_do_not_count() {
        let mut t = Tidy::new("tidy-gone", 2);
        // Cancellata da Esplora file, l'indice non lo sa ancora: 60 GB su 100.
        std::fs::remove_file(&t.paths[0]).unwrap();
        t.run();
        assert!(t.expiring().is_empty());
    }

    #[test]
    fn a_locked_file_stays() {
        let mut t = Tidy::new("tidy-lock", 3);
        t.run();
        t.expire_all();
        t.w.parts.remove = Box::new(|_| false);
        t.run();
        assert!(t.paths.iter().all(|p| p.exists()));
        assert_eq!(t.w.index.list().unwrap().len(), 3);
    }

    #[test]
    fn a_wrong_clock_does_not_skip_the_warning() {
        let mut t = Tidy::new("tidy-clock", 3);
        t.run();
        t.expire_all();
        // Ultimo controllo nel 2015: le scadenze erano di quell'orologio.
        let old = "2015-01-01T00:00:00";
        t.w.index.set_meta(CLOCK_KEY, Some(old)).unwrap();
        t.run();
        assert!(t.paths.iter().all(|p| p.exists()));
        let now = chrono::Local::now().naive_local();
        let left = t.w.index.get(t.ids[0]).unwrap().unwrap().expires.unwrap() - now;
        assert!(left.num_days() >= 6, "{left}");
        t.expire_all();
        t.run();
        assert!(!t.paths[0].exists());
    }

    #[test]
    fn finish_waits_for_queued_jobs() {
        let (svc, _rx, root) = service("finish", true);
        let db = root.join("clip");
        put(&root, "R6", "R6_2026-12-02_10-00-00.mp4");
        svc.send(Job::Refresh(db));
        svc.send(Job::SetCleanup(Some(70)));
        svc.finish();
        assert_eq!(svc.cleanup().limit, Some(70));
        svc.shared.volatile.store(true, Ordering::Relaxed);
        svc.send(Job::SetCleanup(None));
        svc.send(Job::SetCleanup(Some(70)));
        svc.finish();
        assert_eq!(svc.cleanup().limit, None, "indice in memoria");
    }

    #[test]
    fn service_turns_cleanup_on_and_off() {
        let (svc, _rx, root) = service("clean-job", true);
        let p = put(&root, "R6", "R6_2026-12-02_10-00-00.mp4");
        let expiring = || svc.snapshot()[0].expires.is_some();
        svc.send(Job::Refresh(root.join("clip")));
        until("clip in libreria", || !svc.snapshot().is_empty());
        assert_eq!(svc.cleanup(), CleanupState::default());
        // Limite 0 GB: tutto è di troppo.
        svc.send(Job::SetCleanup(Some(0)));
        until("clip in scadenza", expiring);
        assert_eq!(svc.cleanup().limit, Some(0));
        let id = svc.snapshot()[0].id;
        svc.send(Job::SetFavorite(vec![id], true));
        until("preferita salva", || {
            svc.snapshot()[0].favorite && !expiring()
        });
        svc.send(Job::SetFavorite(vec![id], false));
        until("di nuovo in scadenza", expiring);
        svc.send(Job::SetLimit(50));
        until("limite alzato", || !expiring());
        assert_eq!(svc.cleanup().limit, Some(50));
        svc.send(Job::SetLimit(0));
        until("limite abbassato", expiring);
        svc.send(Job::SetCleanup(None));
        svc.send(Job::SetLimit(0));
        until("pulizia spenta", || !expiring());
        svc.finish();
        assert_eq!(svc.cleanup(), CleanupState::default());
        assert!(p.exists());
    }
}
