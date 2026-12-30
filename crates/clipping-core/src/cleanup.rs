//! Regole della pulizia automatica: quali clip non si toccano mai, quali
//! vanno in scadenza e quali sono scadute. Qui non si cancella niente.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use chrono::{Duration, NaiveDateTime};

use crate::config::Container;
use crate::library::{Clip, is_edited_name};
use crate::naming::is_clip_name;
use crate::project::{OpenError, PROJECTS_DIR, Project};

/// Giorni fra l'avviso e l'eliminazione.
pub const KEEP_DAYS: i64 = 7;
/// Limite in GB: minimo, massimo, passo dello slider e valore proposto.
pub const LIMIT_GB: (u32, u32, u32) = (10, 1000, 10);
pub const DEFAULT_LIMIT_GB: u32 = 100;
pub const GB: u64 = 1024 * 1024 * 1024;

/// Perché la pulizia non può lavorare: nel dubbio non si elimina niente.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocked {
    /// Cartella non raggiungibile (disco scollegato, permessi).
    Folder(PathBuf),
    /// Progetto rovinato o di una versione più nuova: non si sa quali clip usa.
    Project(PathBuf),
}

impl std::fmt::Display for Blocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Blocked::Folder(p) => write!(
                f,
                "Pulizia ferma: non riesco a leggere la cartella {}",
                p.display()
            ),
            Blocked::Project(p) => write!(
                f,
                "Pulizia ferma: non riesco a leggere il progetto {}",
                p.file_name().unwrap_or(p.as_os_str()).to_string_lossy()
            ),
        }
    }
}

/// Clip da tenere per quello che si sa fuori dalla loro riga dell'indice. Nel
/// dubbio ne protegge una di troppo.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Used {
    /// Usate nei progetti, per `<gioco>/<nome>` in minuscolo: vale anche se la
    /// cartella ha cambiato lettera di unità o ci si arriva da un link.
    projects: HashSet<String>,
    /// Nome e peso delle clip protette: lo stesso file può stare nell'indice
    /// con due percorsi (link, unità di rete, copia), e la stella su uno solo.
    kept: HashSet<(String, u64)>,
}

/// Con che cosa si riconosce lo stesso file sotto un altro percorso.
pub(crate) fn twin_key(path: &Path, size: u64) -> (String, u64) {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    (name.to_lowercase(), size)
}

impl Used {
    fn key(path: &Path) -> Option<String> {
        let game = path.parent()?.file_name()?.to_string_lossy();
        let name = path.file_stem()?.to_string_lossy();
        Some(format!("{game}/{name}").to_lowercase())
    }

    /// Legge i progetti di tutte le cartelle con clip (`clips` è l'indice
    /// intero, `current` la cartella attuale).
    pub fn read(clips: &[Clip], current: &Path) -> Result<Used, Blocked> {
        let games = clips
            .iter()
            .filter_map(|c| c.path.parent())
            .map(Path::to_path_buf)
            .collect();
        let mut used = used_in_projects(&roots(clips, current), &games)?;
        used.kept = clips
            .iter()
            .filter(|c| marked(c))
            .map(|c| twin_key(&c.path, c.size_bytes))
            .collect();
        Ok(used)
    }

    pub fn in_project(&self, clip: &Path) -> bool {
        Self::key(clip).is_none_or(|k| self.projects.contains(&k))
    }
}

/// Cartelle che contengono quelle dei giochi: l'attuale più quelle delle clip
/// rimaste altrove (cartella cambiata nelle impostazioni).
fn roots(clips: &[Clip], current: &Path) -> BTreeSet<PathBuf> {
    let mut out: BTreeSet<PathBuf> = clips
        .iter()
        .filter_map(|c| c.path.parent()?.parent())
        .map(Path::to_path_buf)
        .collect();
    out.insert(current.to_path_buf());
    out
}

/// Legge tutti i progetti sotto `roots`. Se anche solo uno non si legge, o
/// una cartella che conta non risponde, è un errore: la pulizia deve fermarsi.
/// Contano `Progetti` e le cartelle con clip (`games`); le altre no, o su un
/// disco intero basterebbe `System Volume Information` a bloccare tutto.
fn used_in_projects(roots: &BTreeSet<PathBuf>, games: &HashSet<PathBuf>) -> Result<Used, Blocked> {
    let mut used = Used::default();
    for root in roots {
        for e in entries(root)? {
            let dir = e.path();
            // Progetti in `Progetti/<Gioco>`; accanto alle clip ci sono quelli
            // delle versioni vecchie.
            if e.file_name().eq_ignore_ascii_case(PROJECTS_DIR) {
                for e in entries(&dir)? {
                    if is_dir(&e.path())? {
                        read_projects(&e.path(), &mut used)?;
                    }
                }
                continue;
            }
            let read = match is_dir(&dir) {
                Ok(false) => continue,
                Ok(true) => read_projects(&dir, &mut used),
                Err(why) => Err(why),
            };
            match read {
                Err(Blocked::Folder(_)) if !games.contains(&dir) => {}
                r => r?,
            }
        }
    }
    Ok(used)
}

fn entries(dir: &Path) -> Result<Vec<std::fs::DirEntry>, Blocked> {
    std::fs::read_dir(dir)
        .and_then(|d| d.collect())
        .map_err(|_| Blocked::Folder(dir.to_path_buf()))
}

/// Come `Path::is_dir`, ma un link verso un disco scollegato è un errore.
fn is_dir(path: &Path) -> Result<bool, Blocked> {
    std::fs::metadata(path)
        .map(|m| m.is_dir())
        .map_err(|_| Blocked::Folder(path.to_path_buf()))
}

fn read_projects(dir: &Path, used: &mut Used) -> Result<(), Blocked> {
    for e in entries(dir)? {
        let path = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        // Anche `x.clipproj.rovinato` protegge la clip x.
        let Some((stem, rest)) = name.split_once(".clipproj") else {
            continue;
        };
        // Un nome finto con estensione: il titolo può avere dei punti.
        used.projects.extend(
            Container::ALL
                .iter()
                .filter_map(|c| Used::key(&dir.join(format!("{stem}.{}", c.ext())))),
        );
        if !rest.is_empty() {
            continue;
        }
        match Project::open(&path) {
            Ok(Some(p)) => used
                .projects
                .extend(p.media_files().iter().filter_map(|m| Used::key(m))),
            // Sparito nel frattempo.
            Ok(None) => {}
            Err(OpenError::Newer | OpenError::Unreadable(_)) => {
                return Err(Blocked::Project(path));
            }
        }
    }
    Ok(())
}

/// Scelta dall'utente: preferita, rinominata o caricata su Fireshare.
pub(crate) fn marked(c: &Clip) -> bool {
    c.favorite
        || c.title.as_deref().is_some_and(|t| !t.trim().is_empty())
        || c.uploaded_url.is_some()
}

/// Clip che la pulizia non tocca mai: preferite, rinominate, caricate su
/// Fireshare, usate in un progetto, tagli ed export, e ogni file che non ha
/// il nome dato da Clipping (video dell'utente, clip rinominate a mano).
pub fn is_protected(c: &Clip, used: &Used) -> bool {
    marked(c)
        || c.edited.is_some()
        || is_edited_name(&c.path)
        || !is_clip_name(&c.path)
        || used.in_project(&c.path)
        || used.kept.contains(&twin_key(&c.path, c.size_bytes))
}

/// Toglie le clip che sono lo stesso file di un'altra, visto da un altro
/// percorso: contarle due volte farebbe eliminare clip di troppo. Ritorna
/// anche gli id tolti. I file spariti
/// non contano.
pub fn distinct(clips: Vec<Clip>) -> (Vec<Clip>, Vec<i64>) {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut dropped = Vec::new();
    for c in clips {
        // Certi dischi (RAM, rete) non danno il percorso vero.
        let real = std::fs::canonicalize(&c.path).unwrap_or_else(|_| c.path.clone());
        if c.path.is_file() && seen.insert(real) {
            out.push(c);
        } else {
            dropped.push(c.id);
        }
    }
    (out, dropped)
}

/// Quanto può stare spenta la pulizia (o saltare l'orologio) prima che le
/// scadenze ripartano.
const MAX_GAP_DAYS: i64 = 30;

/// Dopo un salto di oltre 30 giorni dall'ultimo controllo (orologio corretto
/// da internet dopo un avvio col 2015, o un mese di pausa) l'avviso non è mai
/// stato visto davvero: chi risulta scaduto riparte da 7 giorni.
pub fn after_gap(clips: &mut [Clip], last: Option<NaiveDateTime>, now: NaiveDateTime) {
    if last.is_some_and(|t| now - t <= Duration::days(MAX_GAP_DAYS)) {
        return;
    }
    for c in clips {
        if c.expires.is_some_and(|t| t <= now) {
            // Più in là di 7 giorni: `plan` la rimette in scadenza da adesso.
            c.expires = Some(now + Duration::days(KEEP_DAYS * 2));
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Plan {
    /// Peso di tutte le clip.
    pub total: u64,
    /// Clip protette.
    pub kept: usize,
    /// Tutte quelle da eliminare per tornare sotto il limite, dalla più
    /// vecchia, col loro peso.
    pub over: Vec<i64>,
    pub over_bytes: u64,
    /// Da mettere in scadenza adesso.
    pub expire: Vec<i64>,
    /// Non più in scadenza.
    pub cancel: Vec<i64>,
    /// Scadute: si possono eliminare.
    pub due: Vec<i64>,
    /// Anche eliminando tutto il possibile si resta sopra il limite.
    pub short: bool,
}

/// Cosa fare con queste clip e un limite di `limit` byte.
pub fn plan(clips: &[Clip], used: &Used, limit: u64, now: NaiveDateTime) -> Plan {
    let mut p = Plan {
        total: clips.iter().map(|c| c.size_bytes).sum(),
        ..Plan::default()
    };
    let mut free: Vec<&Clip> = Vec::new();
    for c in clips {
        if is_protected(c, used) {
            p.kept += 1;
            p.cancel.extend(c.expires.map(|_| c.id));
        } else {
            free.push(c);
        }
    }
    free.sort_by_key(|c| (c.created, c.id));
    for c in free {
        if p.total - p.over_bytes <= limit {
            p.cancel.extend(c.expires.map(|_| c.id));
            continue;
        }
        p.over.push(c.id);
        p.over_bytes += c.size_bytes;
        match c.expires {
            Some(t) if t <= now => p.due.push(c.id),
            // Più in là di 7 giorni: l'orologio è tornato indietro.
            Some(t) if t <= expiry(now) => {}
            _ => p.expire.push(c.id),
        }
    }
    p.short = p.total - p.over_bytes > limit;
    p
}

/// Quando si elimina una clip messa in scadenza adesso.
pub fn expiry(now: NaiveDateTime) -> NaiveDateTime {
    now + Duration::days(KEEP_DAYS)
}

/// Testo sulla miniatura: "Eliminata tra 5 giorni".
pub fn expiry_label(expires: NaiveDateTime, now: NaiveDateTime) -> String {
    let secs = (expires - now).num_seconds();
    if secs <= 0 {
        return "Scaduta".into();
    }
    match (secs + 86_399) / 86_400 {
        1 => "Eliminata tra 1 giorno".into(),
        n => format!("Eliminata tra {n} giorni"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::project_path;
    use std::fs;

    fn day(d: u32) -> NaiveDateTime {
        chrono::NaiveDate::from_ymd_opt(2026, 12, d)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap()
    }

    /// Clip di 1 GB registrata il giorno `d`; `id` = giorno.
    fn clip(d: u32) -> Clip {
        Clip {
            id: d.into(),
            path: format!("/c/R6/R6_2026-12-{d:02}_10-00-00.mp4").into(),
            game: "R6".into(),
            title: None,
            created: day(d),
            duration_ms: 60_000,
            size_bytes: GB,
            width: 1920,
            height: 1080,
            fps: 60,
            codec: "hevc".into(),
            bitrate_kbps: 20_000,
            audio_tracks: 1,
            uploaded_url: None,
            edited: None,
            favorite: false,
            expires: None,
        }
    }

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("clipping-clean-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn oldest_first_and_only_as_many_as_needed() {
        let clips = [clip(4), clip(2), clip(3), clip(1)];
        let p = plan(&clips, &Used::default(), 2 * GB, day(20));
        assert_eq!(p.total, 4 * GB);
        assert_eq!(p.over, [1, 2]);
        assert_eq!(p.expire, [1, 2]);
        assert!(p.due.is_empty() && p.cancel.is_empty() && !p.short);
        // Sotto o pari al limite: niente.
        let p = plan(&clips, &Used::default(), 4 * GB, day(20));
        assert!(p.over.is_empty());
    }

    #[test]
    fn every_protection_counts() {
        let mut v: Vec<Clip> = (1..=7).map(clip).collect();
        v[0].favorite = true;
        v[1].title = Some("Clutch".into());
        v[2].uploaded_url = Some("https://fs/w/1".into());
        v[3].edited = Some(day(9));
        v[4].path = "/c/R6/R6_2026-12-05_10-00-00 (taglio).mp4".into();
        let used = Used {
            projects: [Used::key(&v[5].path).unwrap()].into(),
            ..Default::default()
        };
        let p = plan(&v, &used, 0, day(20));
        assert_eq!(p.kept, 6);
        assert_eq!(p.expire, [7]);
        assert!(p.short, "le protette da sole superano il limite");
        // Titolo di soli spazi: non è una clip rinominata.
        let mut c = clip(1);
        c.title = Some("  ".into());
        assert!(!is_protected(&c, &Used::default()));
    }

    #[test]
    fn expiry_is_kept_cancelled_or_due() {
        let mut v: Vec<Clip> = (1..=3).map(clip).collect();
        v[0].expires = Some(day(19));
        v[1].expires = Some(day(22));
        v[2].expires = Some(day(22));
        let p = plan(&v, &Used::default(), GB, day(20));
        assert_eq!(p.due, [1]);
        assert!(p.expire.is_empty());
        assert_eq!(p.cancel, [3], "basta eliminarne due");
        // Tornati sotto il limite: si annulla anche quella già scaduta.
        let p = plan(&v, &Used::default(), 5 * GB, day(20));
        assert!(p.due.is_empty());
        assert_eq!(p.cancel, [1, 2, 3]);
        // Diventata preferita dopo l'avviso.
        v[0].favorite = true;
        let p = plan(&v, &Used::default(), 0, day(20));
        assert!(p.due.is_empty() && p.cancel == [1]);
    }

    #[test]
    fn clock_moved_back_restarts_the_seven_days() {
        let mut c = clip(1);
        c.expires = Some(day(28));
        let p = plan(&[c.clone()], &Used::default(), 0, day(20));
        assert_eq!(p.expire, [1]);
        c.expires = Some(expiry(day(20)));
        let p = plan(&[c], &Used::default(), 0, day(20));
        assert!(p.expire.is_empty() && p.due.is_empty());
    }

    #[test]
    fn other_peoples_videos_are_protected() {
        let mut v = [clip(1), clip(2)];
        v[0].path = "/c/Vacanze/IMG_001.mp4".into();
        v[1].path = "/c/R6/ace clutch.mp4".into();
        let p = plan(&v, &Used::default(), 0, day(20));
        assert!(p.expire.is_empty() && p.kept == 2);
    }

    #[test]
    fn a_star_protects_every_path_of_the_file() {
        let root = tmpdir("twins");
        let mut a = clip(1);
        a.favorite = true;
        let mut b = clip(1);
        b.id = 9;
        b.path = root.join("r6/r6_2026-12-01_10-00-00.mp4");
        a.path = root.join("R6").join("R6_2026-12-01_10-00-00.mp4");
        let used = Used::read(&[a, b.clone()], &root).unwrap();
        assert!(is_protected(&b, &used));
        b.size_bytes += 1;
        assert!(!is_protected(&b, &used), "un altro file");
    }

    #[cfg(unix)]
    #[test]
    fn the_same_file_counts_once() {
        let root = tmpdir("distinct");
        fs::create_dir_all(root.join("vero/R6")).unwrap();
        std::os::unix::fs::symlink(root.join("vero"), root.join("link")).unwrap();
        fs::write(root.join("vero/R6/a.mp4"), b"x").unwrap();
        let mut v = [clip(1), clip(2), clip(3)];
        v[0].path = root.join("vero/R6/a.mp4");
        v[1].path = root.join("link/R6/a.mp4");
        v[2].path = root.join("vero/R6/sparita.mp4");
        let (left, dropped) = distinct(v.to_vec());
        assert_eq!((left.len(), left[0].id), (1, 1));
        assert_eq!(dropped, [2, 3]);
    }

    #[test]
    fn a_big_clock_jump_restarts_the_grace() {
        let check = |last: Option<NaiveDateTime>| {
            let mut v = [clip(1)];
            v[0].expires = Some(day(10));
            after_gap(&mut v, last, day(20));
            plan(&v, &Used::default(), 0, day(20))
        };
        assert_eq!(check(Some(day(19))).due, [1]);
        // PC spento per dieci giorni: l'avviso era stato dato.
        assert_eq!(check(Some(day(10))).due, [1]);
        for last in [None, Some(day(1) - Duration::days(4000))] {
            let p = check(last);
            assert!(p.due.is_empty() && p.expire == [1], "{last:?}");
        }
    }

    #[test]
    fn labels() {
        assert_eq!(expiry_label(day(27), day(20)), "Eliminata tra 7 giorni");
        assert_eq!(expiry_label(day(21), day(20)), "Eliminata tra 1 giorno");
        assert_eq!(expiry_label(day(20), day(20)), "Scaduta");
    }

    fn project_with(clip: &Path, media: &[&Path]) -> PathBuf {
        let mut p = Project::from_clip(clip, 1920, 1080, 60, 1_000_000, 1);
        for m in media {
            p.add_media_file(m);
        }
        let out = project_path(clip);
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        p.save(&out).unwrap();
        out
    }

    fn read(root: &Path) -> Result<Used, Blocked> {
        Used::read(&[], root)
    }

    #[test]
    fn projects_protect_their_clips() {
        let root = tmpdir("used");
        for g in ["R6", "MC"] {
            fs::create_dir_all(root.join(g)).unwrap();
        }
        let (a, b, c, d) = (
            root.join("R6/a.b.mp4"),
            root.join("MC/b.mp4"),
            root.join("MC/c.mp4"),
            root.join("MC/d.mp4"),
        );
        let file = project_with(&a, &[&b]);
        let used = read(&root).unwrap();
        assert!(used.in_project(&a) && used.in_project(&b) && !used.in_project(&c));
        // La stessa clip vista da un'altra unità, con altre maiuscole.
        assert!(used.in_project(Path::new("/altro/disco/mc/B.MP4")));
        // Progetto vecchio, accanto alla clip.
        fs::copy(&file, root.join("MC/c.clipproj")).unwrap();
        assert!(read(&root).unwrap().in_project(&c));
        // Messo da parte perché rovinato: la sua clip resta protetta.
        fs::write(root.join("Progetti/R6/d.clipproj.rovinato"), b"no").unwrap();
        let used = read(&root).unwrap();
        assert!(used.in_project(&root.join("R6/d.mp4")) && !used.in_project(&d));
    }

    #[test]
    fn unreadable_project_or_folder_blocks() {
        let root = tmpdir("blocked");
        fs::create_dir_all(root.join("R6")).unwrap();
        assert!(read(&root).is_ok());
        let bad = root.join("Progetti/R6/x.clipproj");
        fs::create_dir_all(bad.parent().unwrap()).unwrap();
        for content in ["{", r#"{"version": 9999}"#] {
            fs::write(&bad, content).unwrap();
            let e = read(&root).unwrap_err();
            assert_eq!(e, Blocked::Project(bad.clone()));
            assert!(e.to_string().ends_with("x.clipproj"));
        }
        let away = root.join("scollegato");
        assert_eq!(read(&away).unwrap_err(), Blocked::Folder(away));
    }

    #[cfg(unix)]
    #[test]
    fn only_folders_that_matter_block() {
        use std::os::unix::fs::symlink;
        let root = tmpdir("matter");
        fs::create_dir_all(root.join("R6")).unwrap();
        // Link verso un disco scollegato, senza clip: non conta.
        symlink("/disco-scollegato", root.join("Altro")).unwrap();
        assert!(read(&root).is_ok());
        let mut c = clip(1);
        c.path = root.join("Altro/Altro_2026-12-01_10-00-00.mp4");
        assert!(Used::read(&[c], &root).is_err(), "lì ci sono clip");
        // I progetti contano sempre.
        fs::create_dir_all(root.join("Progetti")).unwrap();
        symlink("/disco-scollegato", root.join("Progetti/R6")).unwrap();
        assert_eq!(
            read(&root).unwrap_err(),
            Blocked::Folder(root.join("Progetti/R6"))
        );
    }

    #[test]
    fn roots_include_the_old_folder() {
        let r = roots(&[clip(1)], Path::new("/nuova"));
        assert_eq!(
            r.into_iter().collect::<Vec<_>>(),
            [PathBuf::from("/c"), PathBuf::from("/nuova")]
        );
    }
}
