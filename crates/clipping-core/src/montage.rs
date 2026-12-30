//! Montaggi: progetti fatti con più clip in fila, che non appartengono a
//! nessuna clip. Il file sta in `Progetti/Montaggi/<nome>.montaggio.clipproj`;
//! per trovare media ed export si usa il percorso della clip che il montaggio
//! avrebbe, `<cartella>/Montaggi/<nome>.montaggio.mp4` (vedi
//! [`montage_clip`]), così valgono le stesse funzioni dei progetti di una
//! clip. Il suffisso lo tiene separato dal progetto del video esportato, che
//! sta in `<cartella>/Montaggi/<nome>.mp4` e si può eliminare da solo.

use std::path::{Path, PathBuf};

use chrono::{Datelike, NaiveDate};

use crate::config::video_exists;
use crate::project::{
    Item, PROJECTS_DIR, Project, Source, Track, TrackKind, VERSION, fit_rect, media_dir,
    project_path,
};

/// Cartella dei montaggi, sia fra i progetti sia fra le clip.
pub const MONTAGES_DIR: &str = "Montaggi";
/// In coda al nome dei progetti montaggio.
const SUFFIX: &str = ".montaggio";

/// Una clip da mettere in fila.
#[derive(Debug, Clone, PartialEq)]
pub struct Piece {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub dur_us: i64,
    pub audio_tracks: usize,
}

const MONTHS: [&str; 12] = [
    "gen", "feb", "mar", "apr", "mag", "giu", "lug", "ago", "set", "ott", "nov", "dic",
];

/// Nome di un montaggio nuovo: "Montaggio 27 dic", poi "Montaggio 27 dic 2".
/// Salta anche quello di `removed`, un progetto eliminato che si può ancora
/// ripristinare, e quelli con un export o delle immagini rimaste.
pub fn new_name(root: &Path, day: NaiveDate, removed: Option<&Path>) -> String {
    let base = format!("Montaggio {} {}", day.day(), MONTHS[day.month0() as usize]);
    let taken = |n: &str| {
        let clip = montage_clip(root, n);
        let file = project_path(&clip);
        removed == Some(&file)
            || file.exists()
            || media_dir(&clip).exists()
            || video_exists(&root.join(MONTAGES_DIR).join(format!("{n}.mp4")))
    };
    (1..)
        .map(|n| match n {
            1 => base.clone(),
            n => format!("{base} {n}"),
        })
        .find(|n| !taken(n))
        .expect("nome libero")
}

/// Percorso della clip che il montaggio `name` avrebbe.
pub fn montage_clip(root: &Path, name: &str) -> PathBuf {
    root.join(MONTAGES_DIR).join(format!("{name}{SUFFIX}.mp4"))
}

/// Dal file di un montaggio alla clip che avrebbe.
pub fn clip_of_project(file: &Path) -> Option<PathBuf> {
    let root = file.parent()?.parent()?.parent()?;
    let stem = file.file_stem()?.to_string_lossy();
    Some(montage_clip(root, stem.strip_suffix(SUFFIX)?))
}

/// I montaggi salvati sotto `root`.
pub fn list(root: &Path) -> Vec<PathBuf> {
    let Ok(dir) = std::fs::read_dir(root.join(PROJECTS_DIR).join(MONTAGES_DIR)) else {
        return Vec::new();
    };
    dir.flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "clipproj"))
        .filter(|p| clip_of_project(p).is_some())
        .collect()
}

/// Cartella in cui salvare un montaggio di queste clip: quella della prima,
/// anche se intanto è cambiata nelle impostazioni. Finché la clip è in
/// libreria la pulizia automatica legge i progetti di lì.
pub fn root_for(pieces: &[Piece], current: &Path) -> PathBuf {
    pieces
        .first()
        .and_then(|p| p.path.parent()?.parent())
        .unwrap_or(current)
        .to_path_buf()
}

/// Cambia il montaggio in `file` senza farlo sembrare modificato: conta per
/// sapere se è da esportare di nuovo.
pub fn patch(file: &Path, f: impl FnOnce(&mut Project)) -> std::io::Result<()> {
    let modified = std::fs::metadata(file)?.modified()?;
    let mut p = match Project::open(file) {
        Ok(Some(p)) => p,
        Ok(None) => return Err(std::io::ErrorKind::NotFound.into()),
        Err(e) => return Err(std::io::Error::other(format!("{e:?}"))),
    };
    f(&mut p);
    p.save(file)?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(file)?
        .set_modified(modified)
}

/// Nome dell'export sul disco: quello del montaggio senza i caratteri che
/// Windows non accetta.
pub fn file_stem(title: &str) -> String {
    let s: String = title
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '-',
            c if c.is_control() => ' ',
            c => c,
        })
        .take(100)
        .collect();
    let s = s.trim().trim_end_matches(['.', ' ']);
    // CON, NUL… su Windows non sono nomi di file.
    let upper = s.to_ascii_uppercase();
    let device = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.ends_with(|c: char| c.is_ascii_digit()));
    if s.is_empty() || device {
        "Montaggio".into()
    } else {
        s.to_string()
    }
}

impl Project {
    /// Le clip `pieces` una dopo l'altra. Il formato è quello della clip più
    /// grande, coi fps della più fluida; le altre ci stanno intere, con le
    /// bande nere. Gioco e microfono su due tracce.
    pub fn montage(title: &str, pieces: &[Piece]) -> Project {
        let big = pieces
            .iter()
            .max_by_key(|p| u64::from(p.width) * u64::from(p.height));
        let (width, height) = big.map_or((1920, 1080), |p| (p.width.max(1), p.height.max(1)));
        let fps = pieces.iter().map(|p| p.fps).max().unwrap_or(60).max(1);
        let mut p = Project {
            version: VERSION,
            width,
            height,
            fps,
            tracks: Vec::new(),
            next_id: 1,
            media: Vec::new(),
            title: Some(title.to_string()),
            exported: None,
        };
        let mut video = Track::new(TrackKind::Video, "V1".into());
        let mut game = Track::new(TrackKind::Audio, "Gioco".into());
        let mut mic = Track::new(TrackKind::Audio, "Mic".into());
        let mut at = 0;
        for c in pieces {
            let mut it = Item::new(
                Source::Video {
                    path: c.path.clone(),
                    src_dur_us: c.dur_us,
                    w: c.width,
                    h: c.height,
                    audio: false,
                },
                at,
                0,
                c.dur_us,
            );
            (it.scale, it.x, it.y) = fit_rect(c.width, c.height, width, height);
            it.id = p.take_id();
            video.items.push(it);
            // Come in `from_clip`: con più tracce la prima è il mix.
            let streams: &[(usize, bool)] = match c.audio_tracks {
                0 => &[],
                1 => &[(0, false)],
                2 => &[(1, false)],
                _ => &[(1, false), (2, true)],
            };
            for &(stream, is_mic) in streams {
                let src = Source::Audio {
                    path: c.path.clone(),
                    stream,
                    src_dur_us: c.dur_us,
                };
                let mut a = Item::new(src, at, 0, c.dur_us);
                a.id = p.take_id();
                if is_mic { &mut mic } else { &mut game }.items.push(a);
            }
            p.add_media_file(&c.path);
            at += c.dur_us;
        }
        p.tracks.push(video);
        p.tracks
            .extend([game, mic].into_iter().filter(|t| !t.items.is_empty()));
        p
    }

    /// Cartella dell'export di un montaggio sotto `root`: quella del gioco se
    /// le clip sono tutte dello stesso, altrimenti "Montaggi".
    pub fn montage_dir(&self, root: &Path) -> PathBuf {
        let mut dirs: Vec<&Path> = self
            .tracks
            .iter()
            .flat_map(|t| &t.items)
            .filter(|i| matches!(i.source, Source::Video { .. }))
            .filter_map(|i| i.source.path().parent())
            .filter(|d| d.parent() == Some(root))
            .collect();
        dirs.sort_unstable();
        dirs.dedup();
        match dirs.as_slice() {
            [one] => one.to_path_buf(),
            _ => root.join(MONTAGES_DIR),
        }
    }

    /// Clip video diverse in timeline.
    pub fn clip_count(&self) -> usize {
        let mut v: Vec<&Path> = self
            .tracks
            .iter()
            .flat_map(|t| &t.items)
            .filter(|i| matches!(i.source, Source::Video { .. }))
            .map(|i| i.source.path())
            .collect();
        v.sort_unstable();
        v.dedup();
        v.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 1_000_000;

    fn piece(path: &str, (width, height): (u32, u32), fps: u32, secs: i64, tracks: usize) -> Piece {
        Piece {
            path: path.into(),
            width,
            height,
            fps,
            dur_us: secs * S,
            audio_tracks: tracks,
        }
    }

    #[test]
    fn clips_in_a_row_with_biggest_format() {
        let p = Project::montage(
            "M",
            &[
                piece("/c/R6/a.mp4", (1280, 720), 60, 10, 3),
                piece("/c/R6/b.mp4", (1920, 1080), 30, 5, 1),
                piece("/c/R6/c.mp4", (1080, 1080), 144, 7, 0),
                piece("/c/R6/d.mp4", (1920, 1080), 60, 3, 2),
            ],
        );
        assert_eq!((p.width, p.height, p.fps), (1920, 1080, 144));
        let names: Vec<_> = p.tracks.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, ["V1", "Gioco", "Mic"]);
        let at = |t: usize| -> Vec<_> {
            p.tracks[t]
                .items
                .iter()
                .map(|i| (i.start_us / S, i.dur_us / S))
                .collect()
        };
        assert_eq!(at(0), [(0, 10), (10, 5), (15, 7), (22, 3)]);
        assert_eq!(at(1), [(0, 10), (10, 5), (22, 3)]);
        assert_eq!(at(2), [(0, 10)]);
        // La traccia unica è lo stream 0; con più tracce il mix resta fuori.
        let streams: Vec<_> = p.tracks[1]
            .items
            .iter()
            .map(|i| match i.source {
                Source::Audio { stream, .. } => stream,
                _ => 9,
            })
            .collect();
        assert_eq!(streams, [1, 0, 1]);
        let (a, c) = (&p.tracks[0].items[0], &p.tracks[0].items[2]);
        assert_eq!((a.scale, a.x, a.y), (1.5, 0.0, 0.0));
        assert_eq!((c.scale, c.x, c.y), (1.0, 420.0, 0.0));
        let mut ids: Vec<_> = p
            .tracks
            .iter()
            .flat_map(|t| t.items.iter().map(|i| i.id))
            .collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), 8);
        assert_eq!(p.clip_count(), 4);
        assert_eq!(p.duration_us(), 25 * S);
    }

    #[test]
    fn no_audio_no_audio_tracks() {
        let p = Project::montage("M", &[piece("/c/R6/a.mp4", (1920, 1080), 60, 1, 0)]);
        assert_eq!(p.tracks.len(), 1);
    }

    #[test]
    fn export_folder_follows_the_games() {
        let root = Path::new("/c");
        let one = |a: &str, b: &str| {
            Project::montage(
                "M",
                &[
                    piece(a, (1920, 1080), 60, 1, 0),
                    piece(b, (1920, 1080), 60, 1, 0),
                ],
            )
            .montage_dir(root)
        };
        assert_eq!(one("/c/R6/a.mp4", "/c/R6/b.mp4"), Path::new("/c/R6"));
        assert_eq!(one("/c/R6/a.mp4", "/c/OW/b.mp4"), Path::new("/c/Montaggi"));
        // Clip fuori dalla cartella: conta solo quella dentro.
        assert_eq!(one("/c/R6/a.mp4", "/altro/x/b.mp4"), Path::new("/c/R6"));
    }

    #[test]
    fn names_are_numbered_and_files_found() {
        let root = std::env::temp_dir().join(format!("clipping-montage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let day = NaiveDate::from_ymd_opt(2026, 12, 27).unwrap();
        assert!(list(&root).is_empty());
        let first = new_name(&root, day, None);
        assert_eq!(first, "Montaggio 27 dic");
        let clip = montage_clip(&root, &first);
        let file = project_path(&clip);
        assert_eq!(
            file,
            root.join("Progetti")
                .join("Montaggi")
                .join("Montaggio 27 dic.montaggio.clipproj")
        );
        Project::montage(&first, &[]).save(&file).unwrap();
        assert_eq!(new_name(&root, day, None), "Montaggio 27 dic 2");
        // Il video esportato ha un progetto suo, che non è un montaggio.
        let export = root.join("Montaggi").join("Montaggio 27 dic.mp4");
        assert_ne!(project_path(&export), file);
        Project::from_clip(&export, 1920, 1080, 60, S, 1)
            .save(&project_path(&export))
            .unwrap();
        assert_eq!(list(&root), std::slice::from_ref(&file));
        assert_eq!(clip_of_project(&file), Some(clip));
        let back = Project::open(&file).unwrap().unwrap();
        assert_eq!(back.title.as_deref(), Some("Montaggio 27 dic"));
        // Rinominare non lo fa sembrare modificato.
        let modified = || std::fs::metadata(&file).unwrap().modified().unwrap();
        let before = modified();
        std::thread::sleep(std::time::Duration::from_millis(20));
        patch(&file, |p| p.title = Some("Clutch".into())).unwrap();
        assert_eq!(modified(), before);
        let back = Project::open(&file).unwrap().unwrap();
        assert_eq!(back.title.as_deref(), Some("Clutch"));
        // Eliminato: il nome resta occupato finché si può annullare, poi se
        // sono rimasti l'export o le immagini.
        std::fs::remove_file(&file).unwrap();
        assert_eq!(new_name(&root, day, None), "Montaggio 27 dic");
        assert_eq!(new_name(&root, day, Some(&file)), "Montaggio 27 dic 2");
        std::fs::create_dir_all(file.with_extension("media")).unwrap();
        assert_eq!(new_name(&root, day, None), "Montaggio 27 dic 2");
        std::fs::remove_dir(file.with_extension("media")).unwrap();
        std::fs::create_dir_all(export.parent().unwrap()).unwrap();
        std::fs::write(&export, b"x").unwrap();
        assert_eq!(new_name(&root, day, None), "Montaggio 27 dic 2");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn saved_next_to_its_clips() {
        let p = [piece("/vecchia/R6/a.mp4", (1920, 1080), 60, 1, 0)];
        assert_eq!(root_for(&p, Path::new("/nuova")), Path::new("/vecchia"));
        assert_eq!(root_for(&[], Path::new("/nuova")), Path::new("/nuova"));
    }

    #[test]
    fn export_names_are_valid_files() {
        assert_eq!(file_stem("Clutch: 1v5?"), "Clutch- 1v5-");
        assert_eq!(file_stem("a/b\\c."), "a-b-c");
        assert_eq!(file_stem("  "), "Montaggio");
        assert_eq!(file_stem("nul"), "Montaggio");
        assert_eq!(file_stem("com1"), "Montaggio");
        assert_eq!(file_stem("Perché no"), "Perché no");
    }
}
