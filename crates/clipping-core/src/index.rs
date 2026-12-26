//! Indice SQLite della libreria e riconciliazione con la cartella delle clip.

use crate::library::{Clip, created_from_name, is_edited_name};
use rusqlite::{Connection, ErrorCode, OptionalExtension, params};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

pub use rusqlite::Error;
pub type Result<T> = std::result::Result<T, Error>;

/// Metadati letti dal file (FFmpeg, o finti nei test).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ClipMeta {
    pub duration_ms: u64,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: String,
    pub bitrate_kbps: u32,
    pub audio_tracks: u32,
}

#[derive(Debug, Default, PartialEq)]
pub struct ReconcileReport {
    pub added: Vec<i64>,
    pub removed: Vec<PathBuf>,
}

pub struct Index {
    db: Connection,
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS clips (
    id INTEGER PRIMARY KEY,
    path TEXT NOT NULL UNIQUE,
    game TEXT NOT NULL,
    title TEXT,
    created TEXT NOT NULL,
    duration_ms INTEGER NOT NULL,
    size_bytes INTEGER NOT NULL,
    width INTEGER NOT NULL,
    height INTEGER NOT NULL,
    fps INTEGER NOT NULL,
    codec TEXT NOT NULL,
    bitrate_kbps INTEGER NOT NULL,
    audio_tracks INTEGER NOT NULL,
    uploaded_url TEXT,
    edited TEXT
);
";
/// Versione dello schema: 2 aggiunge `edited`.
const VERSION: i32 = 2;

const COLS: &str = "id, path, game, title, created, duration_ms, size_bytes, width, height, fps, codec, bitrate_kbps, audio_tracks, uploaded_url, edited";
const TIME_FMT: &str = "%Y-%m-%d %H:%M:%S";

/// Taglio o export: la data della modifica è quella del file.
fn edited_time(path: &Path) -> Option<String> {
    if !is_edited_name(path) {
        return None;
    }
    let t = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    Some(
        chrono::DateTime::<chrono::Local>::from(t)
            .naive_local()
            .format(TIME_FMT)
            .to_string(),
    )
}

fn path_key(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

impl Index {
    pub fn open(path: &Path) -> Result<Index> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        Self::init(Connection::open(path)?)
    }

    /// Come [`open`](Self::open), ma un indice rovinato va da parte
    /// (`.rovinato`) e si riparte dall'ultima copia buona (`.copia`, rifatta a
    /// ogni apertura) o da vuoto. Il testo, se c'è, va detto all'utente.
    pub fn open_or_repair(path: &Path) -> Result<(Index, Option<String>)> {
        let sibling = |ext: &str| {
            let mut s = path.as_os_str().to_owned();
            s.push(ext);
            PathBuf::from(s)
        };
        let copy = sibling(".copia");
        let damaged = |e: &rusqlite::Error| {
            matches!(
                e.sqlite_error_code(),
                Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
            )
        };
        match Self::open(path).and_then(|i| i.check().map(|()| i)) {
            Ok(index) => {
                index.backup(&copy);
                Ok((index, None))
            }
            Err(e) if damaged(&e) => {
                let io = |e: std::io::Error| rusqlite::Error::ToSqlConversionFailure(Box::new(e));
                let bad = sibling(".rovinato");
                // `rename` sostituisce un eventuale file rovinato di prima.
                std::fs::rename(path, &bad).map_err(io)?;
                // Il diario del file rovinato non va applicato a quello nuovo.
                let _ = std::fs::remove_file(sibling("-journal"));
                if copy.exists() {
                    std::fs::copy(&copy, path).map_err(io)?;
                    if let Ok(i) = Self::open(path).and_then(|i| i.check().map(|()| i)) {
                        return Ok((
                            i,
                            Some(
                                "L'indice della libreria era rovinato: ho rimesso l'ultima \
                                 copia. Qualche titolo recente può mancare."
                                    .into(),
                            ),
                        ));
                    }
                    let _ = std::fs::remove_file(path);
                }
                Ok((
                    Self::open(path)?,
                    Some(
                        "L'indice della libreria era rovinato e l'ho rifatto: le clip ci sono \
                         tutte, titoli e link di Fireshare no."
                            .into(),
                    ),
                ))
            }
            Err(e) => Err(e),
        }
    }

    /// Errore `DatabaseCorrupt` se il file non è integro.
    fn check(&self) -> Result<()> {
        let r: String = self
            .db
            .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        if r == "ok" {
            return Ok(());
        }
        Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
            Some(r),
        ))
    }

    /// Copia compatta dell'indice; se non riesce resta quella di prima.
    fn backup(&self, to: &Path) {
        let tmp = crate::fsutil::tmp_of(to);
        let _ = std::fs::remove_file(&tmp);
        if self.db.execute("VACUUM INTO ?1", [path_key(&tmp)]).is_ok() {
            let _ = std::fs::rename(&tmp, to);
        }
    }

    pub fn open_in_memory() -> Result<Index> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(db: Connection) -> Result<Index> {
        db.execute_batch(SCHEMA)?;
        let v: i32 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if v < 2 {
            // Indice della v1: la tabella c'era già senza `edited`.
            let has: bool = db
                .prepare("SELECT 1 FROM pragma_table_info('clips') WHERE name = 'edited'")?
                .exists([])?;
            if !has {
                db.execute_batch("ALTER TABLE clips ADD COLUMN edited TEXT")?;
            }
            // Tagli ed export già in libreria: data di modifica dal file.
            let paths: Vec<String> = db
                .prepare("SELECT path FROM clips")?
                .query_map([], |r| r.get(0))?
                .collect::<Result<_>>()?;
            for p in paths {
                if let Some(t) = edited_time(Path::new(&p)) {
                    db.execute(
                        "UPDATE clips SET edited = ?1 WHERE path = ?2",
                        params![t, p],
                    )?;
                }
            }
        }
        db.execute_batch(&format!("PRAGMA user_version = {VERSION}"))?;
        Ok(Index { db })
    }

    pub fn list(&self) -> Result<Vec<Clip>> {
        let mut st = self.db.prepare(&format!("SELECT {COLS} FROM clips"))?;
        let rows = st.query_map([], |r| {
            let created: String = r.get(4)?;
            Ok(Clip {
                id: r.get(0)?,
                path: PathBuf::from(r.get::<_, String>(1)?),
                game: r.get(2)?,
                title: r.get(3)?,
                created: chrono::NaiveDateTime::parse_from_str(&created, TIME_FMT)
                    .unwrap_or_default(),
                duration_ms: r.get::<_, i64>(5)? as u64,
                size_bytes: r.get::<_, i64>(6)? as u64,
                width: r.get(7)?,
                height: r.get(8)?,
                fps: r.get(9)?,
                codec: r.get(10)?,
                bitrate_kbps: r.get(11)?,
                audio_tracks: r.get(12)?,
                uploaded_url: r.get(13)?,
                edited: r
                    .get::<_, Option<String>>(14)?
                    .and_then(|t| chrono::NaiveDateTime::parse_from_str(&t, TIME_FMT).ok()),
            })
        })?;
        rows.collect()
    }

    /// Inserisce o aggiorna i metadati di un file; titolo e upload restano.
    pub fn upsert(&self, meta: &ClipMeta, path: &Path, game: &str) -> Result<i64> {
        let created = created_from_name(path)
            .or_else(|| {
                let t = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
                Some(chrono::DateTime::<chrono::Local>::from(t).naive_local())
            })
            .unwrap_or_default()
            .format(TIME_FMT)
            .to_string();
        let edited = edited_time(path);
        self.db.execute(
            "INSERT INTO clips (path, game, created, duration_ms, size_bytes, width, height, fps, codec, bitrate_kbps, audio_tracks, edited)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(path) DO UPDATE SET game = ?2, created = ?3, duration_ms = ?4, size_bytes = ?5,
               width = ?6, height = ?7, fps = ?8, codec = ?9, bitrate_kbps = ?10, audio_tracks = ?11, edited = ?12",
            params![
                path_key(path),
                game,
                created,
                meta.duration_ms as i64,
                meta.size_bytes as i64,
                meta.width,
                meta.height,
                meta.fps,
                meta.codec,
                meta.bitrate_kbps,
                meta.audio_tracks,
                edited
            ],
        )?;
        self.db.query_row(
            "SELECT id FROM clips WHERE path = ?1",
            [path_key(path)],
            |r| r.get(0),
        )
    }

    pub fn set_title(&self, id: i64, title: Option<&str>) -> Result<()> {
        self.db.execute(
            "UPDATE clips SET title = ?2 WHERE id = ?1",
            params![id, title],
        )?;
        Ok(())
    }

    pub fn set_uploaded(&self, id: i64, url: Option<&str>) -> Result<()> {
        self.db.execute(
            "UPDATE clips SET uploaded_url = ?2 WHERE id = ?1",
            params![id, url],
        )?;
        Ok(())
    }

    pub fn remove(&self, id: i64) -> Result<()> {
        self.db.execute("DELETE FROM clips WHERE id = ?1", [id])?;
        Ok(())
    }

    pub fn path_of(&self, id: i64) -> Result<Option<PathBuf>> {
        self.db
            .query_row("SELECT path FROM clips WHERE id = ?1", [id], |r| {
                r.get::<_, String>(0)
            })
            .optional()
            .map(|p| p.map(PathBuf::from))
    }

    pub fn paths(&self) -> Result<HashSet<PathBuf>> {
        let mut st = self.db.prepare("SELECT path FROM clips")?;
        let rows = st.query_map([], |r| r.get::<_, String>(0))?;
        rows.map(|r| r.map(PathBuf::from)).collect()
    }

    fn size_of(&self, path: &Path) -> Result<Option<u64>> {
        self.db
            .query_row(
                "SELECT size_bytes FROM clips WHERE path = ?1",
                [path_key(path)],
                |r| r.get::<_, i64>(0),
            )
            .optional()
            .map(|s| s.map(|s| s as u64))
    }
}

/// Ogni `root/<Gioco>/*.mp4`: (percorso, gioco = nome della cartella).
pub fn scan_files(root: &Path) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let Ok(dirs) = std::fs::read_dir(root) else {
        return out;
    };
    for dir in dirs.flatten() {
        if !dir.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let game = dir.file_name().to_string_lossy().into_owned();
        // Progetti dell'editor, non clip.
        if game == crate::project::PROJECTS_DIR {
            continue;
        }
        let Ok(files) = std::fs::read_dir(dir.path()) else {
            continue;
        };
        for f in files.flatten() {
            let p = f.path();
            let is_mp4 = p
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("mp4"));
            if is_mp4 && f.file_type().is_ok_and(|t| t.is_file()) {
                out.push((p, game.clone()));
            }
        }
    }
    out.sort();
    out
}

/// Impronta economica della cartella delle clip: data di modifica della
/// radice e di ogni cartella gioco. Cambia quando un file viene creato,
/// cancellato o rinominato lì dentro (non quando cresce): basta per saltare
/// le scansioni periodiche quando non è cambiato niente.
pub fn dir_stamps(root: &Path) -> Vec<(PathBuf, Option<std::time::SystemTime>)> {
    let stamp = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let mut out = vec![(root.to_path_buf(), stamp(root))];
    if let Ok(dirs) = std::fs::read_dir(root) {
        for d in dirs.flatten() {
            // I progetti dell'editor non sono clip (vedi `scan_files`).
            if d.file_type().is_ok_and(|t| t.is_dir())
                && d.file_name() != crate::project::PROJECTS_DIR
            {
                let p = d.path();
                let t = stamp(&p);
                out.push((p, t));
            }
        }
    }
    out.sort();
    out
}

/// Allinea l'indice alla cartella: aggiunge i file nuovi leggibili, toglie
/// le righe dei file spariti. I file non leggibili si ritentano la volta dopo.
/// Se la cartella delle clip non è raggiungibile (disco scollegato, rete
/// assente) le sue righe restano: ci sono dentro titoli, tag e link.
pub fn reconcile(
    index: &Index,
    root: &Path,
    probe: &mut dyn FnMut(&Path) -> Option<ClipMeta>,
) -> Result<ReconcileReport> {
    let mut report = ReconcileReport::default();
    let files = scan_files(root);
    for (path, game) in &files {
        let size = std::fs::metadata(path).map(|m| m.len()).ok();
        if size.is_some() && index.size_of(path)? == size {
            continue;
        }
        if let Some(meta) = probe(path) {
            report.added.push(index.upsert(&meta, path, game)?);
        }
    }
    for clip in index.list()? {
        if is_gone(&clip.path) {
            index.remove(clip.id)?;
            report.removed.push(clip.path);
        }
    }
    Ok(report)
}

/// Il file non c'è più, ma la cartella che contiene quelle dei giochi sì.
fn is_gone(clip: &Path) -> bool {
    if !matches!(clip.try_exists(), Ok(false)) {
        return false;
    }
    let root = clip.parent().and_then(Path::parent);
    root.is_some_and(|r| std::fs::read_dir(r).is_ok())
}

/// FNV-1a 64 del testo in minuscolo.
fn fnv_lower(text: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in text.to_lowercase().bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Icona di un gioco, per nome della sua cartella di clip.
pub fn icon_path(icons_dir: &Path, game_dir: &str) -> PathBuf {
    icons_dir.join(format!("{:016x}.png", fnv_lower(game_dir.trim())))
}

/// Miniatura di una clip: hash FNV-1a 64 del percorso in minuscolo.
pub fn thumb_path(thumbs_dir: &Path, clip_path: &Path) -> PathBuf {
    let h = fnv_lower(&clip_path.to_string_lossy());
    // Il suffisso è la larghezza più una versione: cambiandolo le vecchie si
    // rigenerano ("b": colori BT.709 giusti).
    thumbs_dir.join(format!("{h:016x}-960b.jpg"))
}

/// Cancella le miniature che non appartengono a nessuna clip.
pub fn prune_thumbs(thumbs_dir: &Path, live: &HashSet<PathBuf>) -> usize {
    let keep: HashSet<PathBuf> = live.iter().map(|p| thumb_path(thumbs_dir, p)).collect();
    let Ok(entries) = std::fs::read_dir(thumbs_dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "jpg") && !keep.contains(p))
        .filter(|p| std::fs::remove_file(p).is_ok())
        .count()
}

#[cfg(test)]
mod tests {
    #[test]
    fn icon_path_ignores_case() {
        let d = Path::new("/i");
        assert_eq!(icon_path(d, "Minecraft"), icon_path(d, "minecraft "));
        assert_ne!(icon_path(d, "Minecraft"), icon_path(d, "Overwatch 2"));
        assert_eq!(icon_path(d, "X").extension().unwrap(), "png");
    }

    use super::*;
    use std::fs;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("clipping-index-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(root: &Path, game: &str, name: &str, bytes: usize) -> PathBuf {
        let dir = root.join(game);
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        fs::write(&p, vec![0u8; bytes]).unwrap();
        p
    }

    fn meta(p: &Path) -> Option<ClipMeta> {
        Some(ClipMeta {
            duration_ms: 60_000,
            size_bytes: fs::metadata(p).ok()?.len(),
            width: 1920,
            height: 1080,
            fps: 60,
            codec: "hevc".into(),
            bitrate_kbps: 20_000,
            audio_tracks: 1,
        })
    }

    #[test]
    fn reconcile_adds_new_files() {
        let root = tmpdir("add");
        put(&root, "Minecraft", "Minecraft_2026-11-30_10-00-00.mp4", 10);
        put(
            &root,
            "Rainbow Six Siege",
            "Rainbow Six Siege_2026-12-02_19-01-15.mp4",
            20,
        );
        let idx = Index::open_in_memory().unwrap();
        let r = reconcile(&idx, &root, &mut meta).unwrap();
        assert_eq!(r.added.len(), 2);
        let clips = idx.list().unwrap();
        let mc = clips.iter().find(|c| c.game == "Minecraft").unwrap();
        assert_eq!(mc.created.to_string(), "2026-11-30 10:00:00");
        assert_eq!(mc.size_bytes, 10);
        // Seconda passata: niente da fare.
        assert_eq!(
            reconcile(&idx, &root, &mut meta).unwrap(),
            ReconcileReport::default()
        );
    }

    #[test]
    fn edited_clip_gets_edit_time_and_old_db_migrates() {
        let root = tmpdir("edited");
        put(&root, "R6", "R6_2026-11-30_10-00-00 (modifica).mp4", 10);
        // Indice della versione 1 (senza colonna `edited`).
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE clips (id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, game TEXT NOT NULL,
             title TEXT, created TEXT NOT NULL, duration_ms INTEGER NOT NULL, size_bytes INTEGER NOT NULL,
             width INTEGER NOT NULL, height INTEGER NOT NULL, fps INTEGER NOT NULL, codec TEXT NOT NULL,
             bitrate_kbps INTEGER NOT NULL, audio_tracks INTEGER NOT NULL, uploaded_url TEXT);
             PRAGMA user_version = 1;",
        )
        .unwrap();
        let idx = Index::init(db).unwrap();
        reconcile(&idx, &root, &mut meta).unwrap();
        let c = &idx.list().unwrap()[0];
        assert_eq!(c.created.to_string(), "2026-11-30 10:00:00");
        let edited = c.edited.expect("data di modifica");
        assert!(edited > c.created);
    }

    #[test]
    fn reconcile_removes_missing() {
        let root = tmpdir("rm");
        let p = put(&root, "Minecraft", "Minecraft_2026-11-30_10-00-00.mp4", 10);
        let idx = Index::open_in_memory().unwrap();
        reconcile(&idx, &root, &mut meta).unwrap();
        fs::remove_file(&p).unwrap();
        let r = reconcile(&idx, &root, &mut meta).unwrap();
        assert_eq!(r.removed, vec![p]);
        assert!(idx.list().unwrap().is_empty());
    }

    #[test]
    fn reconcile_keeps_clips_of_an_unplugged_disk() {
        let root = tmpdir("unplugged");
        let p = put(&root, "Minecraft", "Minecraft_2026-11-30_10-00-00.mp4", 10);
        let idx = Index::open_in_memory().unwrap();
        let id = reconcile(&idx, &root, &mut meta).unwrap().added[0];
        idx.set_title(id, Some("Base")).unwrap();
        // Disco scollegato: sparisce tutta la cartella delle clip.
        let away = root.with_extension("via");
        let _ = fs::remove_dir_all(&away);
        fs::rename(&root, &away).unwrap();
        let r = reconcile(&idx, &root, &mut meta).unwrap();
        assert!(r.removed.is_empty());
        fs::rename(&away, &root).unwrap();
        assert_eq!(
            reconcile(&idx, &root, &mut meta).unwrap(),
            ReconcileReport::default()
        );
        assert_eq!(idx.list().unwrap()[0].title.as_deref(), Some("Base"));
        // Tolta solo la cartella del gioco: clip davvero cancellate.
        fs::remove_dir_all(p.parent().unwrap()).unwrap();
        assert_eq!(reconcile(&idx, &root, &mut meta).unwrap().removed, vec![p]);
    }

    #[test]
    fn reconcile_skips_unprobeable_and_retries() {
        let root = tmpdir("retry");
        put(&root, "Minecraft", "Minecraft_2026-11-30_10-00-00.mp4", 0);
        let idx = Index::open_in_memory().unwrap();
        let r = reconcile(&idx, &root, &mut |_| None).unwrap();
        assert!(r.added.is_empty());
        assert!(idx.list().unwrap().is_empty());
        let r = reconcile(&idx, &root, &mut meta).unwrap();
        assert_eq!(r.added.len(), 1);
    }

    #[test]
    fn title_survives_rescan() {
        let root = tmpdir("title");
        let p = put(&root, "Minecraft", "Minecraft_2026-11-30_10-00-00.mp4", 10);
        let idx = Index::open_in_memory().unwrap();
        let id = reconcile(&idx, &root, &mut meta).unwrap().added[0];
        idx.set_title(id, Some("Base sul fiume")).unwrap();
        idx.set_uploaded(id, Some("https://clip/w/1")).unwrap();
        // Il file cambia dimensione: si rilegge, ma titolo e link restano.
        fs::write(&p, vec![0u8; 50]).unwrap();
        let r = reconcile(&idx, &root, &mut meta).unwrap();
        assert_eq!(r.added, vec![id]);
        let c = &idx.list().unwrap()[0];
        assert_eq!(c.title.as_deref(), Some("Base sul fiume"));
        assert_eq!(c.uploaded_url.as_deref(), Some("https://clip/w/1"));
        assert_eq!(c.size_bytes, 50);
        assert_eq!(idx.path_of(id).unwrap(), Some(p));
    }

    #[test]
    fn scan_ignores_non_mp4_and_root_files() {
        let root = tmpdir("scan");
        fs::write(root.join("sciolto.mp4"), b"x").unwrap();
        put(&root, "Minecraft", "note.txt", 1);
        put(&root, "Minecraft", "Minecraft_2026-11-30_10-00-00.MP4", 1);
        put(&root, "Minecraft", "x.mp4.part", 1);
        let files = scan_files(&root);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].1, "Minecraft");
    }

    #[test]
    fn thumb_path_stable_and_case_insensitive() {
        let d = Path::new("/thumbs");
        let a = thumb_path(d, Path::new("C:/Clip/Minecraft/a.mp4"));
        assert_eq!(a, thumb_path(d, Path::new("C:/Clip/minecraft/A.MP4")));
        assert_ne!(a, thumb_path(d, Path::new("C:/Clip/Minecraft/b.mp4")));
        assert_eq!(a.extension().unwrap(), "jpg");
    }

    #[test]
    fn prune_removes_orphans() {
        let d = tmpdir("prune");
        let live = Path::new("C:/Clip/Minecraft/a.mp4").to_path_buf();
        fs::write(thumb_path(&d, &live), b"x").unwrap();
        fs::write(thumb_path(&d, Path::new("C:/Clip/old.mp4")), b"x").unwrap();
        let set: HashSet<PathBuf> = [live.clone()].into();
        assert_eq!(prune_thumbs(&d, &set), 1);
        assert!(thumb_path(&d, &live).exists());
    }

    #[test]
    fn damaged_index_comes_back_from_the_copy() {
        let dir = std::env::temp_dir().join(format!("clipping-idx-bad-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("library.db");
        let (idx, note) = Index::open_or_repair(&db).unwrap();
        assert_eq!(note, None);
        idx.db.execute("CREATE TABLE prova (t TEXT)", []).unwrap();
        drop(idx);
        // La copia si rifà a ogni apertura buona.
        drop(Index::open_or_repair(&db).unwrap());
        std::fs::write(&db, vec![7u8; 8192]).unwrap();
        let (idx, note) = Index::open_or_repair(&db).unwrap();
        assert!(note.unwrap().contains("ultima copia"));
        idx.db.prepare("SELECT t FROM prova").unwrap();
        drop(idx);
        assert!(dir.join("library.db.rovinato").exists());
        // Senza copia buona: indice nuovo, vuoto.
        std::fs::write(&db, vec![7u8; 8192]).unwrap();
        std::fs::write(dir.join("library.db.copia"), b"no").unwrap();
        let (idx, note) = Index::open_or_repair(&db).unwrap();
        assert!(note.unwrap().contains("rifatto"));
        assert!(idx.list().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_creates_file_and_reopens() {
        let d = tmpdir("open");
        let db = d.join("sub").join("library.db");
        let idx = Index::open(&db).unwrap();
        let p = put(&d, "G", "G_2026-12-02_10-00-00.mp4", 3);
        idx.upsert(&meta(&p).unwrap(), &p, "G").unwrap();
        drop(idx);
        assert_eq!(Index::open(&db).unwrap().list().unwrap().len(), 1);
    }
}
