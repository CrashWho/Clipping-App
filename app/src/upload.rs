//! Coda di upload su Fireshare: un thread, un upload alla volta, gli altri in
//! attesa. Lo stato (in coda, percentuale, attesa del link) lo legge la UI;
//! a fine upload la clip è segnata come caricata e la UI copia il link.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread;

use clipping_core::config::Container;

use crate::bridge::UiEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadState {
    Queued,
    Sending {
        sent: u64,
        total: u64,
    },
    /// File arrivato, Fireshare lo sta indicizzando.
    Linking,
}

/// Chi carica davvero (Fireshare, o un finto nei test).
pub trait Uploader {
    /// Restituisce il link, oppure il messaggio d'errore per l'utente.
    /// `progress` restituisce `false` per annullare.
    fn upload(
        &mut self,
        path: &std::path::Path,
        title: &str,
        game: Option<&str>,
        tags: &[i64],
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<String, String>;

    /// Il link è del server configurato ora: di uno cambiato non si può dire
    /// niente.
    fn owns(&self, url: &str) -> bool;

    /// Link del video se Fireshare lo ha ancora (`None` = eliminato).
    fn exists(&mut self, video_id: &str) -> Result<Option<String>, String>;
}

/// Crea l'uploader a ogni lavoro: indirizzo e token si leggono al momento,
/// così un cambio nelle impostazioni vale subito.
pub type MakeUploader = Box<dyn Fn() -> Result<Box<dyn Uploader>, String> + Send>;

impl Uploader for clipping_share::Fireshare {
    fn upload(
        &mut self,
        path: &std::path::Path,
        title: &str,
        game: Option<&str>,
        tags: &[i64],
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<String, String> {
        // Fireshare non prende gli MKV: ne va una copia in MP4.
        let copy = match Container::of(path) {
            Some(Container::Mkv) => Some(Mp4Copy::of(path)?),
            _ => None,
        };
        let path = copy.as_ref().map_or(path, |c| &c.file);
        clipping_share::Fireshare::upload(self, path, title, game, tags, progress)
            .map_err(|e| e.to_string())
    }

    fn owns(&self, url: &str) -> bool {
        clipping_share::Fireshare::owns(self, url)
    }

    fn exists(&mut self, video_id: &str) -> Result<Option<String>, String> {
        clipping_share::Fireshare::exists(self, video_id).map_err(|e| e.to_string())
    }
}

/// Copia in MP4 di una clip, senza ricodifica, in una cartella temporanea che
/// sparisce con lei. Il nome resta: Fireshare ci cerca il gioco.
struct Mp4Copy {
    dir: PathBuf,
    file: PathBuf,
}

impl Mp4Copy {
    fn of(clip: &Path) -> Result<Mp4Copy, String> {
        let err = |e: &dyn std::fmt::Display| format!("Copia in MP4 non riuscita: {e}");
        let stem = clip.file_stem().unwrap_or_default().to_string_lossy();
        // Accanto alla clip e non in /tmp, che su Linux sta spesso in RAM.
        let dir = clip.with_file_name(".clipping-fireshare");
        // Rimasta da un crash.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| err(&e))?;
        let copy = Mp4Copy {
            file: dir.join(format!("{stem}.mp4")),
            dir,
        };
        clipping_media::copy_clip(
            clip,
            &copy.file,
            Container::Mp4,
            None,
            &AtomicBool::new(false),
        )
        .map_err(|e| err(&format!("{e:#}")))?;
        Ok(copy)
    }
}

impl Drop for Mp4Copy {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.file);
        let _ = std::fs::remove_dir(&self.dir);
    }
}

/// Id Fireshare dentro un link `…/w/<id>`.
pub fn link_id(url: &str) -> Option<&str> {
    let id = url.rsplit_once("/w/")?.1.split(['?', '#', '/']).next()?;
    (!id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric())).then_some(id)
}

pub struct UploadReq {
    pub id: i64,
    pub path: PathBuf,
    pub title: String,
    pub game: Option<String>,
    /// Tag di Fireshare scelti prima di caricare.
    pub tags: Vec<i64>,
}

enum Work {
    Upload(UploadReq),
    /// Clip segnate caricate (id, link): si controlla che ci siano ancora.
    Verify(Vec<(i64, String)>),
}

pub struct UploadService {
    tx: Sender<Work>,
    states: Arc<Mutex<HashMap<i64, UploadState>>>,
    /// Clip da non caricare più.
    cancelled: Cancelled,
}

type Cancelled = Arc<Mutex<HashSet<i64>>>;

impl UploadService {
    /// `mark(id, Some(url))` segna la clip come caricata nella libreria,
    /// `mark(id, None)` la riporta a non caricata (eliminata su Fireshare).
    pub fn start(
        make: MakeUploader,
        mark: impl Fn(i64, Option<String>) + Send + 'static,
        notify: impl Fn(UiEvent) + Send + 'static,
    ) -> Self {
        let (tx, rx) = channel();
        let states = Arc::new(Mutex::new(HashMap::new()));
        let cancelled = Cancelled::default();
        let (st, ca) = (states.clone(), cancelled.clone());
        thread::Builder::new()
            .name("clipping-upload".into())
            .spawn(move || run(rx, st, ca, make, mark, notify))
            .expect("thread upload");
        UploadService {
            tx,
            states,
            cancelled,
        }
    }

    /// Mette in coda; una clip già in coda o in caricamento è ignorata.
    pub fn send(&self, req: UploadReq) -> bool {
        {
            let mut s = self.states.lock().unwrap();
            if s.contains_key(&req.id) {
                return false;
            }
            s.insert(req.id, UploadState::Queued);
        }
        self.cancelled.lock().unwrap().remove(&req.id);
        self.tx.send(Work::Upload(req)).is_ok()
    }

    /// Ferma l'upload di una clip, in coda o in corso (dopo l'ultimo byte non
    /// si torna indietro: resta solo da avere il link).
    pub fn cancel(&self, id: i64) {
        if self.states.lock().unwrap().contains_key(&id) {
            self.cancelled.lock().unwrap().insert(id);
        }
    }

    /// Ci sono upload in coda o in corso.
    pub fn busy(&self) -> bool {
        !self.states.lock().unwrap().is_empty()
    }

    /// Controlla in background che le clip caricate siano ancora su Fireshare.
    pub fn verify(&self, uploaded: Vec<(i64, String)>) {
        if !uploaded.is_empty() {
            let _ = self.tx.send(Work::Verify(uploaded));
        }
    }

    pub fn states(&self) -> HashMap<i64, UploadState> {
        self.states.lock().unwrap().clone()
    }
}

fn run(
    rx: Receiver<Work>,
    states: Arc<Mutex<HashMap<i64, UploadState>>>,
    cancelled: Cancelled,
    make: MakeUploader,
    mark: impl Fn(i64, Option<String>),
    notify: impl Fn(UiEvent),
) {
    let set = |id: i64, s: Option<UploadState>| {
        let mut m = states.lock().unwrap();
        match s {
            Some(s) => m.insert(id, s),
            None => m.remove(&id),
        };
    };
    while let Ok(work) = rx.recv() {
        let req = match work {
            Work::Upload(req) => req,
            Work::Verify(list) => {
                verify(&make, &states, &mark, &notify, list);
                continue;
            }
        };
        let stopped = || cancelled.lock().unwrap().contains(&req.id);
        if stopped() {
            set(req.id, None);
            notify(UiEvent::Uploads);
            continue;
        }
        let name = req
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        set(req.id, Some(UploadState::Sending { sent: 0, total: 0 }));
        notify(UiEvent::Uploads);
        let result = make().and_then(|mut up| {
            let mut last_pct = u64::MAX;
            let mut progress = |sent: u64, total: u64| {
                let pct = (sent * 100).checked_div(total).unwrap_or(100);
                if sent >= total {
                    set(req.id, Some(UploadState::Linking));
                } else {
                    set(req.id, Some(UploadState::Sending { sent, total }));
                }
                if pct != last_pct {
                    last_pct = pct;
                    notify(UiEvent::Uploads);
                }
                sent >= total || !stopped()
            };
            up.upload(
                &req.path,
                &req.title,
                req.game.as_deref(),
                &req.tags,
                &mut progress,
            )
        });
        // Prima il link, poi lo stato: la pulizia automatica non deve mai
        // vedere una clip né in caricamento né caricata.
        if let Ok(url) = &result {
            mark(req.id, Some(url.clone()));
        }
        set(req.id, None);
        match result {
            Ok(url) => {
                notify(UiEvent::Uploaded { id: req.id, url });
            }
            Err(_) if stopped() => notify(UiEvent::Uploads),
            Err(msg) => {
                notify(UiEvent::Uploads);
                notify(UiEvent::UploadFailed {
                    id: req.id,
                    msg: format!("{name}: {msg}"),
                });
            }
        }
    }
}

/// Riporta a "non caricata" le clip che Fireshare non ha più. Errori di rete
/// o token: non si cambia nulla (meglio un badge di troppo che uno perso).
fn verify(
    make: &MakeUploader,
    states: &Mutex<HashMap<i64, UploadState>>,
    mark: &impl Fn(i64, Option<String>),
    notify: &impl Fn(UiEvent),
    list: Vec<(i64, String)>,
) {
    let Ok(mut up) = make() else { return };
    let mut changed = false;
    for (id, url) in list {
        // Una clip in caricamento ora ha già il suo stato.
        if states.lock().unwrap().contains_key(&id) {
            continue;
        }
        if !up.owns(&url) {
            continue;
        }
        let Some(vid) = link_id(&url) else { continue };
        if let Ok(None) = up.exists(vid) {
            mark(id, None);
            changed = true;
        }
    }
    if changed {
        notify(UiEvent::Uploads);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::Duration;

    /// Uploader finto: scrive nel log inizio e fine, fallisce sui file "rotto".
    struct Fake {
        log: Arc<Mutex<Vec<String>>>,
    }

    impl Uploader for Fake {
        fn upload(
            &mut self,
            path: &Path,
            title: &str,
            _game: Option<&str>,
            _tags: &[i64],
            progress: &mut dyn FnMut(u64, u64) -> bool,
        ) -> Result<String, String> {
            let n = path.to_string_lossy().into_owned();
            self.log.lock().unwrap().push(format!("start {n}"));
            thread::sleep(Duration::from_millis(30));
            if !progress(50, 100) {
                return Err("annullato".into());
            }
            thread::sleep(Duration::from_millis(30));
            progress(100, 100);
            thread::sleep(Duration::from_millis(30));
            self.log.lock().unwrap().push(format!("end {n}"));
            if n.contains("rotto") {
                Err("Fireshare ha risposto con l'errore 500.".into())
            } else {
                Ok(format!("https://fs/w/{title}"))
            }
        }

        fn owns(&self, url: &str) -> bool {
            url.starts_with("https://fs/")
        }

        fn exists(&mut self, id: &str) -> Result<Option<String>, String> {
            match id {
                "gone" => Ok(None),
                "offline" => Err("rete".into()),
                _ => Ok(Some(format!("https://fs/w/{id}"))),
            }
        }
    }

    type Harness = (
        UploadService,
        Arc<Mutex<Vec<String>>>,
        mpsc::Receiver<UiEvent>,
        mpsc::Receiver<(i64, Option<String>)>,
    );

    fn service() -> Harness {
        let log = Arc::new(Mutex::new(Vec::new()));
        let l = log.clone();
        let (ev_tx, ev_rx) = mpsc::channel();
        let (mk_tx, mk_rx) = mpsc::channel();
        let svc = UploadService::start(
            Box::new(move || Ok(Box::new(Fake { log: l.clone() }) as Box<dyn Uploader>)),
            move |id, url| mk_tx.send((id, url)).unwrap(),
            move |e| {
                let _ = ev_tx.send(e);
            },
        );
        (svc, log, ev_rx, mk_rx)
    }

    fn req(id: i64, name: &str) -> UploadReq {
        UploadReq {
            id,
            path: PathBuf::from(name),
            title: format!("t{id}"),
            game: None,
            tags: Vec::new(),
        }
    }

    fn wait_idle(svc: &UploadService) {
        for _ in 0..200 {
            if svc.states().is_empty() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("coda non finita");
    }

    #[test]
    fn queue_runs_one_at_a_time() {
        let (svc, log, _ev, _mk) = service();
        assert!(svc.send(req(1, "a")));
        assert!(svc.send(req(2, "b")));
        assert!(svc.send(req(3, "c")));
        assert_eq!(svc.states().len(), 3);
        wait_idle(&svc);
        let log = log.lock().unwrap();
        assert_eq!(
            *log,
            vec!["start a", "end a", "start b", "end b", "start c", "end c"]
        );
    }

    #[test]
    fn success_marks_uploaded_and_notifies_url() {
        let (svc, _log, ev, mk) = service();
        svc.send(req(7, "a"));
        let (id, url) = mk.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!((id, url.as_deref()), (7, Some("https://fs/w/t7")));
        // `mark` arriva prima di `Uploaded`: si aspetta l'evento, non lo si
        // legge subito (race vista in CI Windows).
        let want = UiEvent::Uploaded {
            id: 7,
            url: "https://fs/w/t7".into(),
        };
        let mut events = Vec::new();
        while !events.contains(&want) {
            events.push(ev.recv_timeout(Duration::from_secs(2)).unwrap());
        }
        assert!(events.contains(&UiEvent::Uploads));
        wait_idle(&svc);
    }

    #[test]
    fn progress_is_visible_while_sending() {
        let (svc, _log, _ev, _mk) = service();
        svc.send(req(1, "a"));
        let mut seen = Vec::new();
        for _ in 0..100 {
            if let Some(s) = svc.states().get(&1)
                && !seen.contains(s)
            {
                seen.push(*s);
            }
            thread::sleep(Duration::from_millis(3));
        }
        assert!(seen.contains(&UploadState::Sending {
            sent: 50,
            total: 100
        }));
        assert!(seen.contains(&UploadState::Linking));
    }

    #[test]
    fn failure_reports_error_and_continues() {
        let (svc, log, ev, mk) = service();
        svc.send(req(1, "rotto.mp4"));
        svc.send(req(2, "b"));
        wait_idle(&svc);
        let (id, _) = mk.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(id, 2);
        assert!(mk.try_recv().is_err());
        let errs: Vec<(i64, String)> = ev
            .try_iter()
            .filter_map(|e| match e {
                UiEvent::UploadFailed { id, msg } => Some((id, msg)),
                _ => None,
            })
            .collect();
        assert_eq!(
            errs,
            vec![(
                1,
                "rotto.mp4: Fireshare ha risposto con l'errore 500.".to_string()
            )]
        );
        assert_eq!(log.lock().unwrap().len(), 4);
    }

    #[test]
    fn cancel_stops_running_and_queued() {
        let (svc, log, ev, mk) = service();
        svc.send(req(1, "a"));
        svc.send(req(2, "b"));
        svc.send(req(3, "c"));
        svc.cancel(1);
        svc.cancel(2);
        wait_idle(&svc);
        let (id, _) = mk.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(id, 3, "solo la terza arriva in fondo");
        assert!(!log.lock().unwrap().contains(&"start b".to_string()));
        assert!(
            !ev.try_iter()
                .any(|e| matches!(e, UiEvent::UploadFailed { .. })),
            "annullare non è un errore"
        );
        // Si può ricaricare dopo un annullo.
        assert!(svc.send(req(1, "a")));
        assert_eq!(mk.recv_timeout(Duration::from_secs(2)).unwrap().0, 1);
    }

    #[test]
    fn duplicate_request_ignored() {
        let (svc, log, _ev, _mk) = service();
        assert!(svc.send(req(1, "a")));
        assert!(!svc.send(req(1, "a")));
        wait_idle(&svc);
        assert_eq!(log.lock().unwrap().len(), 2);
        // Finito: si può ricaricare.
        assert!(svc.send(req(1, "a")));
        wait_idle(&svc);
    }

    #[test]
    fn missing_configuration_is_an_error() {
        let (ev_tx, ev_rx) = mpsc::channel();
        let svc = UploadService::start(
            Box::new(|| Err("Configura Fireshare nelle impostazioni.".into())),
            |_, _| panic!("non deve segnare"),
            move |e| {
                let _ = ev_tx.send(e);
            },
        );
        svc.send(req(1, "a.mp4"));
        wait_idle(&svc);
        thread::sleep(Duration::from_millis(20));
        assert!(ev_rx.try_iter().any(|e| e
            == UiEvent::UploadFailed {
                id: 1,
                msg: "a.mp4: Configura Fireshare nelle impostazioni.".into()
            }));
    }

    #[test]
    fn link_ids() {
        assert_eq!(link_id("https://clip.x.it/w/abc123"), Some("abc123"));
        assert_eq!(link_id("https://clip.x.it/w/abc123?t=4"), Some("abc123"));
        assert_eq!(link_id("https://clip.x.it/altro"), None);
        assert_eq!(link_id("https://clip.x.it/w/"), None);
    }

    #[test]
    fn verify_unmarks_only_deleted_clips() {
        let (svc, _log, _ev, mk) = service();
        svc.verify(vec![
            (1, "https://fs/w/gone".into()),
            (2, "https://fs/w/abc".into()),
            (3, "https://fs/w/offline".into()),
            (4, "https://fs/altro".into()),
        ]);
        let (id, url) = mk.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!((id, url), (1, None));
        assert!(mk.recv_timeout(Duration::from_millis(200)).is_err());
    }
}
