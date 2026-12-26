//! Sezione Progetti: riassunto di un `.clipproj` per l'elenco (timeline in
//! miniatura, cosa contiene, stato dell'export). Solo lettura dal disco.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::project::{Project, Source, TrackKind, adopt_old_project, project_path};

/// Tipo di un elemento, per il colore nella miniatura (come nell'editor).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Swatch {
    /// La clip da cui nasce il progetto.
    Main,
    /// Altri video (riquadri, clip aggiunte).
    Video,
    Image,
    /// Prima traccia audio del file (gioco o mix).
    Audio,
    /// Altre tracce audio (microfono, musica).
    Mic,
}

/// Un elemento in miniatura: inizio e larghezza in frazione della durata.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub start: f32,
    pub len: f32,
    pub swatch: Swatch,
    pub missing: bool,
}

/// Stato dell'export rispetto all'ultima modifica.
#[derive(Debug, Clone, PartialEq)]
pub enum ExportState {
    /// Mai esportato.
    Never,
    /// L'ultimo export è più recente del progetto.
    Done {
        file: PathBuf,
        at: SystemTime,
        bytes: u64,
    },
    /// Il progetto è cambiato dopo l'ultimo export.
    Stale { at: SystemTime },
}

/// Riassunto di un progetto.
#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub file: PathBuf,
    pub modified: SystemTime,
    pub dur_us: i64,
    /// Righe dall'alto: video dalla traccia più alta, poi audio.
    pub lanes: Vec<Vec<Block>>,
    pub videos: usize,
    pub images: usize,
    pub audios: usize,
    pub missing: Vec<PathBuf>,
    pub export: ExportState,
}

/// Righe al massimo nella miniatura (le altre si tagliano).
pub const MAX_LANES: usize = 6;

/// Righe della miniatura. Le tracce vuote restano fuori.
pub fn lanes(p: &Project, main: &Path) -> Vec<Vec<Block>> {
    let dur = p.duration_us().max(1) as f32;
    let mut order: Vec<usize> = (0..p.tracks.len())
        .filter(|&i| p.tracks[i].kind == TrackKind::Video)
        .rev()
        .collect();
    order.extend((0..p.tracks.len()).filter(|&i| p.tracks[i].kind == TrackKind::Audio));
    order
        .into_iter()
        .map(|i| &p.tracks[i])
        .filter(|t| !t.items.is_empty())
        .take(MAX_LANES)
        .map(|t| {
            t.items
                .iter()
                .map(|it| Block {
                    start: it.start_us as f32 / dur,
                    len: it.dur_us as f32 / dur,
                    swatch: swatch(&it.source, main),
                    missing: it.source.file().is_some_and(|f| !f.exists()),
                })
                .collect()
        })
        .collect()
}

fn swatch(s: &Source, main: &Path) -> Swatch {
    match s {
        Source::Video { path, .. } if path == main => Swatch::Main,
        Source::Video { .. } => Swatch::Video,
        Source::Image { .. } | Source::Text { .. } => Swatch::Image,
        Source::Audio { stream, .. } if *stream <= 1 => Swatch::Audio,
        Source::Audio { .. } => Swatch::Mic,
    }
}

/// "2 video, 1 immagine, 3 audio".
pub fn contents(videos: usize, images: usize, audios: usize) -> String {
    let mut v = Vec::new();
    if videos > 0 {
        v.push(format!("{videos} video"));
    }
    if images > 0 {
        v.push(format!(
            "{images} {}",
            if images == 1 { "immagine" } else { "immagini" }
        ));
    }
    if audios > 0 {
        v.push(format!("{audios} audio"));
    }
    if v.is_empty() {
        "Timeline vuota".into()
    } else {
        v.join(", ")
    }
}

/// Export della clip (`<stem> (modifica).mp4`, `<stem> (modifica 2).mp4`…):
/// il più recente, con data e peso.
pub fn latest_export(clip: &Path) -> Option<(PathBuf, SystemTime, u64)> {
    let dir = clip.parent()?;
    let stem = clip.file_stem()?.to_string_lossy().into_owned();
    let prefix = format!("{stem} (modifica");
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let rest = name.strip_prefix(&prefix)?.strip_suffix(").mp4")?;
            // Solo "" o " <numero>": niente "(modifica) (modifica)".
            if !(rest.is_empty()
                || rest
                    .strip_prefix(' ')
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())))
            {
                return None;
            }
            let meta = e.metadata().ok()?;
            Some((e.path(), meta.modified().ok()?, meta.len()))
        })
        .max_by_key(|e| e.1)
}

/// Stato dell'export dati la modifica del progetto e l'ultimo export.
pub fn export_state(
    modified: SystemTime,
    export: Option<(PathBuf, SystemTime, u64)>,
) -> ExportState {
    match export {
        None => ExportState::Never,
        Some((file, at, bytes)) if at >= modified => ExportState::Done { file, at, bytes },
        Some((_, at, _)) => ExportState::Stale { at },
    }
}

/// Riassunto del progetto della clip, se esiste ed è leggibile.
pub fn summarize(clip: &Path) -> Option<Summary> {
    adopt_old_project(clip);
    let file = project_path(clip);
    let modified = std::fs::metadata(&file).ok()?.modified().ok()?;
    let p = Project::load(&file).ok()?;
    let items = || p.tracks.iter().flat_map(|t| t.items.iter());
    let count = |f: fn(&Source) -> bool| items().filter(|i| f(&i.source)).count();
    Some(Summary {
        dur_us: p.duration_us(),
        lanes: lanes(&p, clip),
        videos: count(|s| matches!(s, Source::Video { .. })),
        images: count(|s| matches!(s, Source::Image { .. })),
        audios: count(|s| matches!(s, Source::Audio { .. })),
        missing: p.missing_sources(),
        export: export_state(modified, latest_export(clip)),
        file,
        modified,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::Item;
    use std::time::Duration;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("clipping-proj-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn lanes_order_and_colors() {
        let d = tmpdir("lanes");
        let clip = d.join("R6.mp4");
        std::fs::write(&clip, b"x").unwrap();
        let mut p = Project::from_clip(&clip, 1920, 1080, 60, 10_000_000, 3);
        // V2 con un'immagine che non c'è più.
        let v2 = p.add_track(TrackKind::Video);
        p.tracks[v2].items.push(Item::new(
            Source::Image {
                path: d.join("manca.png"),
                w: 10,
                h: 10,
            },
            2_500_000,
            0,
            2_500_000,
        ));
        let l = lanes(&p, &clip);
        // V2, V1, Gioco, Mic.
        assert_eq!(l.len(), 4);
        assert_eq!(l[0][0].swatch, Swatch::Image);
        assert!(l[0][0].missing);
        assert!((l[0][0].start - 0.25).abs() < 1e-6 && (l[0][0].len - 0.25).abs() < 1e-6);
        assert_eq!(l[1][0].swatch, Swatch::Main);
        assert!(!l[1][0].missing);
        assert_eq!(l[2][0].swatch, Swatch::Audio);
        assert_eq!(l[3][0].swatch, Swatch::Mic);
    }

    #[test]
    fn contents_text() {
        assert_eq!(contents(2, 1, 3), "2 video, 1 immagine, 3 audio");
        assert_eq!(contents(1, 2, 0), "1 video, 2 immagini");
        assert_eq!(contents(0, 0, 0), "Timeline vuota");
    }

    #[test]
    fn exports_found_and_compared() {
        let d = tmpdir("exp");
        let clip = d.join("R6 2026.mp4");
        std::fs::write(&clip, b"x").unwrap();
        assert!(latest_export(&clip).is_none());
        std::fs::write(d.join("R6 2026 (modifica).mp4"), b"abc").unwrap();
        std::fs::write(d.join("R6 2026 (modifica 2).mp4"), b"abcd").unwrap();
        // Non sono export di questa clip.
        std::fs::write(d.join("R6 2026 (taglio).mp4"), b"x").unwrap();
        std::fs::write(d.join("R6 2026 (modifica) (modifica).mp4"), b"x").unwrap();
        let (file, at, _) = latest_export(&clip).unwrap();
        assert!(
            file.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("R6 2026 (modifica")
        );
        let older = at - Duration::from_secs(60);
        let newer = at + Duration::from_secs(60);
        assert!(matches!(
            export_state(older, latest_export(&clip)),
            ExportState::Done { .. }
        ));
        assert!(matches!(
            export_state(newer, latest_export(&clip)),
            ExportState::Stale { .. }
        ));
        assert_eq!(export_state(newer, None), ExportState::Never);
    }

    #[test]
    fn summary_from_disk() {
        let d = tmpdir("sum");
        let clip = d.join("OW.mp4");
        std::fs::write(&clip, b"x").unwrap();
        assert!(summarize(&clip).is_none());
        let p = Project::from_clip(&clip, 1920, 1080, 60, 38_000_000, 1);
        p.save(&project_path(&clip)).unwrap();
        let s = summarize(&clip).unwrap();
        assert_eq!(s.dur_us, 38_000_000);
        assert_eq!((s.videos, s.images, s.audios), (1, 0, 1));
        assert!(s.missing.is_empty());
        assert_eq!(s.export, ExportState::Never);
    }
}
