//! Sezione Progetti: riassunto di un `.clipproj` per l'elenco (timeline in
//! miniatura, cosa contiene, stato dell'export). Solo lettura dal disco.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::config::Container;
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
    /// File usati, compresi quelli solo nei media.
    pub files: Vec<PathBuf>,
    /// Nome del montaggio; `None` per il progetto di una clip.
    pub title: Option<String>,
    /// Clip diverse in timeline, nell'ordine in cui si vedono.
    pub clips: Vec<PathBuf>,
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
    // In un montaggio le clip in fila sono tutte principali.
    let montage = p
        .title
        .as_ref()
        .and_then(|_| p.tracks.iter().position(|t| t.kind == TrackKind::Video));
    order
        .into_iter()
        .map(|i| (Some(i) == montage, &p.tracks[i]))
        .filter(|(_, t)| !t.items.is_empty())
        .take(MAX_LANES)
        .map(|(row, t)| {
            t.items
                .iter()
                .map(|it| Block {
                    start: it.start_us as f32 / dur,
                    len: it.dur_us as f32 / dur,
                    swatch: match &it.source {
                        Source::Video { .. } if row => Swatch::Main,
                        s => swatch(s, main),
                    },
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

/// Export della clip (`<stem> (modifica).mp4`, `<stem> (modifica 2).mkv`…):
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
            Container::of(Path::new(&name))?;
            let (stem, _) = name.rsplit_once('.')?;
            let rest = stem.strip_prefix(&prefix)?.strip_suffix(')')?;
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
    let export = export_state(modified, latest_export(clip));
    Some(summary(p, clip, file, modified, export))
}

/// Riassunto del montaggio salvato in `file`.
pub fn summarize_montage(file: &Path) -> Option<Summary> {
    let clip = crate::montage::clip_of_project(file)?;
    let modified = std::fs::metadata(file).ok()?.modified().ok()?;
    let mut p = Project::load(file).ok()?;
    // Un progetto finito qui senza nome si chiama come il suo file.
    if p.title.is_none() {
        p.title = Some(file.file_stem()?.to_string_lossy().into_owned());
    }
    let export = p.exported.as_ref().and_then(|out| {
        let meta = std::fs::metadata(out).ok()?;
        Some((out.clone(), meta.modified().ok()?, meta.len()))
    });
    let export = export_state(modified, export);
    Some(summary(p, &clip, file.to_path_buf(), modified, export))
}

fn summary(
    p: Project,
    clip: &Path,
    file: PathBuf,
    modified: SystemTime,
    export: ExportState,
) -> Summary {
    let items = || p.tracks.iter().flat_map(|t| t.items.iter());
    let count = |f: fn(&Source) -> bool| items().filter(|i| f(&i.source)).count();
    let main = p.tracks.iter().find(|t| t.kind == TrackKind::Video);
    let mut clips: Vec<PathBuf> = Vec::new();
    for it in main.iter().flat_map(|t| &t.items) {
        if let Source::Video { path, .. } = &it.source
            && !clips.contains(path)
        {
            clips.push(path.clone());
        }
    }
    Summary {
        dur_us: p.duration_us(),
        lanes: lanes(&p, clip),
        videos: count(|s| matches!(s, Source::Video { .. })),
        images: count(|s| matches!(s, Source::Image { .. })),
        audios: count(|s| matches!(s, Source::Audio { .. })),
        missing: p.missing_sources(),
        files: p.media_files(),
        clips,
        title: p.title,
        export,
        file,
        modified,
    }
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
                gif_us: 0,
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
        std::fs::write(d.join("R6 2026 (modifica 2).mkv"), b"abcd").unwrap();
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

    #[test]
    fn montage_summary_and_export() {
        use crate::montage::{Piece, montage_clip, patch};
        let d = tmpdir("montage");
        let mut pieces = Vec::new();
        for (game, n) in [("R6", "a.mp4"), ("OW", "b.mp4")] {
            std::fs::create_dir_all(d.join(game)).unwrap();
            let path = d.join(game).join(n);
            std::fs::write(&path, b"x").unwrap();
            pieces.push(Piece {
                path,
                width: 1920,
                height: 1080,
                fps: 60,
                dur_us: 5_000_000,
                audio_tracks: 1,
            });
        }
        let file = project_path(&montage_clip(&d, "Montaggio 27 dic"));
        Project::montage("Clutch", &pieces).save(&file).unwrap();
        let s = summarize_montage(&file).unwrap();
        assert_eq!(s.title.as_deref(), Some("Clutch"));
        assert_eq!((s.videos, s.audios, s.clips.len()), (2, 2, 2));
        assert_eq!(s.lanes[0][1].swatch, Swatch::Main);
        assert_eq!(s.export, ExportState::Never);

        let out = d.join("Montaggi").join("Clutch.mp4");
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&out, b"video").unwrap();
        patch(&file, |p| p.exported = Some(out.clone())).unwrap();
        assert!(matches!(
            summarize_montage(&file).unwrap().export,
            ExportState::Done { bytes: 5, .. }
        ));
        // Clip eliminata: il montaggio resta e lo segnala.
        std::fs::remove_file(&pieces[0].path).unwrap();
        assert_eq!(
            summarize_montage(&file).unwrap().missing,
            [pieces[0].path.clone()]
        );
        std::fs::remove_dir_all(&d).unwrap();
    }
}
