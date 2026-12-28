//! Progetto dell'editor (`.clipproj`): tracce, elementi, operazioni sulla
//! timeline e annulla/ripeti. La clip originale non viene mai toccata.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Versione del formato `.clipproj` (3: velocità degli elementi e montaggi;
/// 4: GIF animate e sfondo verde).
pub const VERSION: u32 = 4;
/// Passi di annulla tenuti in memoria.
pub const MAX_UNDO: usize = 100;
/// Durata di un'immagine incollata.
pub const IMAGE_US: i64 = 3_000_000;
/// Una GIF entra lunga quanto un suo giro, ma non oltre questa durata.
const GIF_MAX_US: i64 = 15_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TrackKind {
    Video,
    Audio,
}

/// Da dove viene un elemento. Le dimensioni servono a anteprima ed export.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Source {
    /// Video; con `audio` il suo audio entra nel mix (video trascinati).
    Video {
        path: PathBuf,
        src_dur_us: i64,
        w: u32,
        h: u32,
        audio: bool,
    },
    Image {
        path: PathBuf,
        w: u32,
        h: u32,
        /// Durata di un giro della GIF; 0 = immagine ferma.
        #[serde(default)]
        gif_us: i64,
    },
    /// Una traccia audio (`stream` conta solo gli stream audio del file).
    Audio {
        path: PathBuf,
        stream: usize,
        src_dur_us: i64,
    },
    /// Titolo: `w`×`h` è la misura del testo disegnato (la aggiorna l'editor
    /// quando cambia lo stile).
    Text { style: TextStyle, w: u32, h: u32 },
}

/// Allineamento delle righe di un titolo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Align {
    Left,
    #[default]
    Center,
    Right,
}

/// Aspetto di un titolo. Colori RGBA.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TextStyle {
    pub text: String,
    pub font: String,
    /// Pixel del canvas.
    pub size: f32,
    pub bold: bool,
    pub color: [u8; 4],
    /// Colore e spessore (px).
    pub outline: Option<([u8; 4], f32)>,
    /// Colore e spostamento x, y (px).
    pub shadow: Option<([u8; 4], f32, f32)>,
    pub background: Option<[u8; 4]>,
    pub align: Align,
}

impl Default for TextStyle {
    fn default() -> TextStyle {
        TextStyle {
            text: "Titolo".into(),
            font: "Sora".into(),
            size: 96.0,
            bold: true,
            color: [255, 255, 255, 255],
            outline: None,
            shadow: Some(([0, 0, 0, 160], 4.0, 4.0)),
            background: None,
            align: Align::Center,
        }
    }
}

impl Source {
    /// File della sorgente (vuoto per i titoli: vedi `file`).
    pub fn path(&self) -> &Path {
        self.file().unwrap_or(Path::new(""))
    }

    /// File della sorgente; i titoli non ne hanno.
    pub fn file(&self) -> Option<&Path> {
        match self {
            Source::Video { path, .. }
            | Source::Image { path, .. }
            | Source::Audio { path, .. } => Some(path),
            Source::Text { .. } => None,
        }
    }

    /// Durata del file, se ha un limite (le immagini no).
    pub fn src_dur(&self) -> Option<i64> {
        match self {
            Source::Video { src_dur_us, .. } | Source::Audio { src_dur_us, .. } => {
                Some(*src_dur_us)
            }
            Source::Image { .. } | Source::Text { .. } => None,
        }
    }

    /// Dimensioni native (0 per l'audio).
    pub fn size(&self) -> (u32, u32) {
        match self {
            Source::Video { w, h, .. } | Source::Image { w, h, .. } | Source::Text { w, h, .. } => {
                (*w, *h)
            }
            Source::Audio { .. } => (0, 0),
        }
    }

    pub fn kind(&self) -> TrackKind {
        match self {
            Source::Audio { .. } => TrackKind::Audio,
            _ => TrackKind::Video,
        }
    }
}

/// Tipo di transizione.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransKind {
    Dissolve,
    FadeBlack,
    SlideLeft,
    SlideRight,
    SlideUp,
    SlideDown,
    Zoom,
    Wipe,
}

impl TransKind {
    pub const ALL: [TransKind; 8] = [
        TransKind::Dissolve,
        TransKind::FadeBlack,
        TransKind::SlideLeft,
        TransKind::SlideRight,
        TransKind::SlideUp,
        TransKind::SlideDown,
        TransKind::Zoom,
        TransKind::Wipe,
    ];

    pub fn label(self) -> &'static str {
        match self {
            TransKind::Dissolve => "Dissolvenza incrociata",
            TransKind::FadeBlack => "Dissolvenza al nero",
            TransKind::SlideLeft => "Scorrimento a sinistra",
            TransKind::SlideRight => "Scorrimento a destra",
            TransKind::SlideUp => "Scorrimento in su",
            TransKind::SlideDown => "Scorrimento in giù",
            TransKind::Zoom => "Zoom",
            TransKind::Wipe => "Tendina",
        }
    }
}

/// Transizione in entrata di un elemento B dall'elemento A che lo precede
/// sulla stessa traccia. È centrata sul taglio: A continua oltre la sua fine
/// e B parte prima del suo inizio usando i frame del file oltre i bordi
/// (maniglie), così nessun elemento si sposta e l'audio resta a tempo.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Transition {
    pub kind: TransKind,
    pub dur_us: i64,
}

pub const TRANS_MIN_US: i64 = 200_000;
pub const TRANS_MAX_US: i64 = 2_000_000;
pub const TRANS_DEFAULT_US: i64 = 500_000;

/// Correzione colore di un elemento. I valori neutri lasciano il colore
/// com'è: esposizione 0 EV, contrasto e saturazione 1, temperatura, tinta e
/// vignettatura 0. La LUT (`.cube` copiata nei media del progetto) si
/// mescola all'originale con `lut_mix` (0…1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Grade {
    /// −2…+2 EV.
    pub exposure: f32,
    /// 0…2, attorno al grigio medio.
    pub contrast: f32,
    /// 0…2.
    pub saturation: f32,
    /// −1 (freddo)…+1 (caldo).
    pub temperature: f32,
    /// −1 (verde)…+1 (magenta).
    pub tint: f32,
    /// 0…1.
    pub vignette: f32,
    pub lut: Option<PathBuf>,
    pub lut_mix: f32,
}

impl Default for Grade {
    fn default() -> Grade {
        Grade {
            exposure: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            temperature: 0.0,
            tint: 0.0,
            vignette: 0.0,
            lut: None,
            lut_mix: 1.0,
        }
    }
}

impl Grade {
    /// Nessuna correzione: il compositor salta il passaggio.
    pub fn is_neutral(&self) -> bool {
        let n = Grade::default();
        self.exposure == n.exposure
            && self.contrast == n.contrast
            && self.saturation == n.saturation
            && self.temperature == n.temperature
            && self.tint == n.tint
            && self.vignette == n.vignette
            && (self.lut.is_none() || self.lut_mix <= 0.0)
    }
}

/// Sfondo da rendere trasparente (video e GIF col telo verde).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Chroma {
    /// Spento, lo sfondo si vede ma colore e regolazioni restano.
    pub on: bool,
    /// Colore da togliere (RGB).
    pub color: [u8; 3],
    /// Quanto togliere, 0…1.
    pub amount: f32,
    /// Bordo morbido, 0…1.
    pub soft: f32,
}

impl Default for Chroma {
    fn default() -> Chroma {
        Chroma {
            on: true,
            color: [0, 177, 64],
            amount: 0.4,
            soft: 0.12,
        }
    }
}

/// Elemento sulla timeline. Posizione e scala in pixel del canvas: `x`,`y`
/// è l'angolo in alto a sinistra, la dimensione è quella nativa per `scale`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: u64,
    pub source: Source,
    /// Inizio sulla timeline.
    pub start_us: i64,
    /// Punto del file da cui parte.
    pub in_us: i64,
    pub dur_us: i64,
    pub volume: f32,
    pub x: f32,
    pub y: f32,
    pub scale: f32,
    pub opacity: f32,
    pub fade_in_us: i64,
    pub fade_out_us: i64,
    /// Gradi in senso orario attorno al centro (v2; i progetti v1 hanno 0).
    #[serde(default)]
    pub rotation: f32,
    #[serde(default)]
    pub grade: Grade,
    #[serde(default)]
    pub trans_in: Option<Transition>,
    /// Keyframe (v2), tempi dall'inizio dell'elemento.
    #[serde(default)]
    pub keys: Vec<crate::keys::Key>,
    /// Velocità (v3): 0,5 = rallentato a metà. `dur_us` è già la durata sulla
    /// timeline; nel file l'elemento copre `dur_us * speed`.
    #[serde(default = "normal_speed")]
    pub speed: f32,
    /// Con velocità diversa da 1 l'audio tace, invece di seguirla.
    #[serde(default)]
    pub speed_mute: bool,
    /// Sfondo verde (v4); `None` = mai trovato né chiesto.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chroma: Option<Chroma>,
    /// La GIF fa un giro solo e resta sull'ultimo fotogramma (v4).
    #[serde(default)]
    pub gif_once: bool,
}

fn normal_speed() -> f32 {
    1.0
}

impl Item {
    pub fn new(source: Source, start_us: i64, in_us: i64, dur_us: i64) -> Item {
        Item {
            id: 0,
            source,
            start_us,
            in_us,
            dur_us,
            volume: 1.0,
            x: 0.0,
            y: 0.0,
            scale: 1.0,
            opacity: 1.0,
            fade_in_us: 0,
            fade_out_us: 0,
            rotation: 0.0,
            grade: Grade::default(),
            trans_in: None,
            keys: Vec::new(),
            speed: 1.0,
            speed_mute: false,
            chroma: None,
            gif_once: false,
        }
    }

    /// Tempo nel file percorso in `us` di timeline.
    pub fn to_src(&self, us: i64) -> i64 {
        (us as f64 * f64::from(self.speed)).round() as i64
    }

    /// Tempo sulla timeline occupato da `us` di file.
    pub fn to_timeline(&self, us: i64) -> i64 {
        (us as f64 / f64::from(self.speed)).round() as i64
    }

    /// Alla velocità del file: niente da allungare o accorciare.
    pub fn normal(&self) -> bool {
        (self.speed - 1.0).abs() < 1e-3
    }

    pub fn end_us(&self) -> i64 {
        self.start_us + self.dur_us
    }

    /// Tempo nel file al tempo `t` della timeline.
    pub fn src_time(&self, t: i64) -> i64 {
        self.in_us + self.to_src(t - self.start_us)
    }

    /// Punto del giro della GIF al tempo `t` della timeline; `None` se
    /// l'elemento non è una GIF animata.
    pub fn gif_time(&self, t: i64) -> Option<i64> {
        let Source::Image { gif_us, .. } = self.source else {
            return None;
        };
        let at = self.src_time(t);
        (gif_us > 0).then(|| {
            if self.gif_once {
                at.clamp(0, gif_us - 1)
            } else {
                at.rem_euclid(gif_us)
            }
        })
    }

    /// Entro `margin` dall'elemento (per aprire per tempo le sorgenti).
    pub fn near(&self, t: i64, margin: i64) -> bool {
        t >= self.start_us - margin && t <= self.end_us() + margin
    }

    /// Fattore 0..1 delle dissolvenze al tempo `t` della timeline.
    pub fn fade_gain(&self, t: i64) -> f32 {
        let rel = t - self.start_us;
        let mut g = 1.0f32;
        if self.fade_in_us > 0 && rel < self.fade_in_us {
            g = g.min(rel.max(0) as f32 / self.fade_in_us as f32);
        }
        let left = self.end_us() - t;
        if self.fade_out_us > 0 && left < self.fade_out_us {
            g = g.min(left.max(0) as f32 / self.fade_out_us as f32);
        }
        g
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub kind: TrackKind,
    pub name: String,
    pub muted: bool,
    pub hidden: bool,
    pub volume: f32,
    pub items: Vec<Item>,
}

impl Track {
    pub(crate) fn new(kind: TrackKind, name: String) -> Track {
        Track {
            kind,
            name,
            muted: false,
            hidden: false,
            volume: 1.0,
            items: Vec::new(),
        }
    }

    /// Libera nell'intervallo, ignorando l'elemento `except`.
    fn free(&self, start: i64, end: i64, except: Option<u64>) -> bool {
        self.items
            .iter()
            .filter(|i| Some(i.id) != except)
            .all(|i| i.end_us() <= start || i.start_us >= end)
    }
}

/// Scala e posizione per far stare `w`×`h` intero nel canvas `cw`×`ch`,
/// centrato (bande nere ai lati se le proporzioni sono diverse).
pub fn fit_rect(w: u32, h: u32, cw: u32, ch: u32) -> (f32, f32, f32) {
    let (w, h, cw, ch) = (w.max(1) as f32, h.max(1) as f32, cw as f32, ch as f32);
    let s = (cw / w).min(ch / h);
    (s, (cw - w * s) / 2.0, (ch - h * s) / 2.0)
}

/// Progetto: tracce video (dal basso verso l'alto) poi tracce audio.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub version: u32,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub tracks: Vec<Track>,
    pub next_id: u64,
    /// File usati nel progetto: restano qui anche se l'elemento si toglie
    /// dalla timeline.
    #[serde(default)]
    pub media: Vec<PathBuf>,
    /// Nome del montaggio; `None` nei progetti di una clip, che prendono il
    /// nome da lei.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Ultimo file esportato da un montaggio (il suo nome può cambiare).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exported: Option<PathBuf>,
}

/// Cartella dei progetti, dentro quella delle clip.
pub const PROJECTS_DIR: &str = "Progetti";

/// Progetto della clip `<root>/<Gioco>/<stem>.mp4`:
/// `<root>/Progetti/<Gioco>/<stem>.clipproj`, separato dalle clip.
pub fn project_path(clip: &Path) -> PathBuf {
    let dir = clip.parent();
    let game = dir.and_then(Path::file_name);
    let root = dir
        .and_then(Path::parent)
        .filter(|r| !r.as_os_str().is_empty());
    let name = clip.with_extension("clipproj");
    match (root, game, name.file_name()) {
        (Some(root), Some(game), Some(name)) => root.join(PROJECTS_DIR).join(game).join(name),
        _ => name,
    }
}

/// Dove finiscono le immagini incollate: una cartella per progetto
/// (`<stem>.media` accanto al `.clipproj`), così la pulizia non tocca gli altri.
pub fn media_dir(clip: &Path) -> PathBuf {
    project_path(clip).with_extension("media")
}

/// File nella cartella media del progetto che il progetto non usa più
/// (immagini incollate e poi tolte). Da cancellare alla chiusura dell'editor,
/// quando Ctrl+Z non può più rimetterle.
pub fn orphan_media(clip: &Path, project: &Project) -> Vec<PathBuf> {
    let mut used = project.media_files();
    used.extend(project.lut_files());
    let Ok(dir) = std::fs::read_dir(media_dir(clip)) else {
        return Vec::new();
    };
    dir.flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && !used.contains(p))
        .collect()
}

/// Progetto salvato accanto alla clip (versioni vecchie): lo sposta nella
/// cartella dei progetti, se lì non ce n'è già uno.
pub fn adopt_old_project(clip: &Path) {
    let old = clip.with_extension("clipproj");
    let new = project_path(clip);
    if old == new || !old.exists() || new.exists() {
        return;
    }
    if let Some(dir) = new.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if std::fs::rename(&old, &new).is_err() && std::fs::copy(&old, &new).is_ok() {
        let _ = std::fs::remove_file(&old);
    }
}

/// Il valore di `targets` più vicino a `t` entro `tol`, altrimenti `t`.
pub fn snap(t: i64, targets: &[i64], tol: i64) -> i64 {
    targets
        .iter()
        .copied()
        .filter(|v| (v - t).abs() <= tol)
        .min_by_key(|v| (v - t).abs())
        .unwrap_or(t)
}

impl Project {
    /// Progetto nuovo su una clip: V1 a tutto schermo, una traccia audio per
    /// traccia separata della clip ("Gioco" e "Mic"), senza il mix registrato.
    pub fn from_clip(
        path: &Path,
        width: u32,
        height: u32,
        fps: u32,
        dur_us: i64,
        audio_tracks: usize,
    ) -> Project {
        let mut p = Project {
            version: VERSION,
            width,
            height,
            fps: fps.max(1),
            tracks: vec![Track::new(TrackKind::Video, "V1".into())],
            next_id: 1,
            media: vec![path.to_path_buf()],
            title: None,
            exported: None,
        };
        let src = Source::Video {
            path: path.to_path_buf(),
            src_dur_us: dur_us,
            w: width,
            h: height,
            audio: false,
        };
        let id = p.take_id();
        p.tracks[0].items.push(Item {
            id,
            ..Item::new(src, 0, 0, dur_us)
        });
        // Clipping registra [mix] o, a tracce separate, [mix, sistema, mic]:
        // con più stream il mix (0) resta fuori, altrimenti si sente doppio.
        let first = usize::from(audio_tracks >= 2);
        for k in first..audio_tracks {
            let name = match (audio_tracks, k) {
                (1, _) => "Audio".to_string(),
                (2 | 3, 1) => "Gioco".to_string(),
                (3, 2) => "Mic".to_string(),
                _ => format!("Audio {k}"),
            };
            let mut t = Track::new(TrackKind::Audio, name);
            let src = Source::Audio {
                path: path.to_path_buf(),
                stream: k,
                src_dur_us: dur_us,
            };
            t.items.push(Item {
                id: p.take_id(),
                ..Item::new(src, 0, 0, dur_us)
            });
            p.tracks.push(t);
        }
        p
    }

    pub(crate) fn take_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Un frame del canvas.
    pub fn frame_us(&self) -> i64 {
        1_000_000 / self.fps.max(1) as i64
    }

    pub fn find(&self, id: u64) -> Option<(usize, usize)> {
        self.tracks
            .iter()
            .enumerate()
            .find_map(|(t, tr)| tr.items.iter().position(|i| i.id == id).map(|i| (t, i)))
    }

    pub fn item(&self, id: u64) -> Option<&Item> {
        self.find(id).map(|(t, i)| &self.tracks[t].items[i])
    }

    pub fn item_mut(&mut self, id: u64) -> Option<&mut Item> {
        let (t, i) = self.find(id)?;
        Some(&mut self.tracks[t].items[i])
    }

    pub fn track_of(&self, id: u64) -> Option<usize> {
        self.find(id).map(|(t, _)| t)
    }

    pub fn duration_us(&self) -> i64 {
        self.tracks
            .iter()
            .flat_map(|t| t.items.iter().map(Item::end_us))
            .max()
            .unwrap_or(0)
    }

    /// Divide l'elemento `id` in `at`; restituisce l'id della parte destra.
    pub fn split(&mut self, id: u64, at: i64) -> Result<u64, &'static str> {
        let f = self.frame_us();
        let (t, i) = self.find(id).ok_or("elemento sparito")?;
        let it = &self.tracks[t].items[i];
        if at < it.start_us + f || at > it.end_us() - f {
            return Err("la testina non è dentro l'elemento");
        }
        let new_id = self.take_id();
        let it = &mut self.tracks[t].items[i];
        let cut = at - it.start_us;
        let mut right = it.clone();
        right.id = new_id;
        right.start_us = at;
        right.in_us += it.to_src(cut);
        right.dur_us -= cut;
        right.fade_in_us = 0;
        right.trans_in = None;
        right.keys = it.split_keys(cut);
        it.dur_us = cut;
        it.fade_out_us = 0;
        self.tracks[t].items.insert(i + 1, right);
        self.prune_transitions();
        Ok(new_id)
    }

    /// Divide alla testina gli elementi scelti, o tutti quelli sotto la testina.
    pub fn split_at(&mut self, at: i64, selected: &[u64]) -> usize {
        let ids: Vec<u64> = match selected {
            [] => self
                .tracks
                .iter()
                .flat_map(|t| t.items.iter())
                .filter(|i| i.start_us < at && at < i.end_us())
                .map(|i| i.id)
                .collect(),
            ids => ids.to_vec(),
        };
        ids.into_iter()
            .filter(|&id| self.split(id, at).is_ok())
            .count()
    }

    /// Fine dell'elemento prima e inizio di quello dopo sulla stessa traccia.
    fn neighbours(&self, t: usize, id: u64) -> (i64, i64) {
        let it = self.item(id).expect("elemento");
        let others = self.tracks[t].items.iter().filter(|i| i.id != id);
        let prev = others
            .clone()
            .filter(|i| i.end_us() <= it.start_us)
            .map(Item::end_us)
            .max()
            .unwrap_or(0);
        let next = others
            .filter(|i| i.start_us >= it.end_us())
            .map(|i| i.start_us)
            .min()
            .unwrap_or(i64::MAX);
        (prev, next)
    }

    /// Sposta l'inizio dell'elemento (la fine resta), dentro il file e i vicini.
    pub fn trim_start(&mut self, id: u64, new_start: i64) {
        let f = self.frame_us();
        let Some((t, _)) = self.find(id) else { return };
        let (prev, _) = self.neighbours(t, id);
        let it = self.item_mut(id).expect("elemento");
        let end = it.end_us();
        let mut lo = prev.max(0);
        if it.source.src_dur().is_some() {
            lo = lo.max(it.start_us - it.to_timeline(it.in_us));
        }
        let s = new_start.clamp(lo, end - f);
        let delta = s - it.start_us;
        it.start_us = s;
        it.in_us = (it.in_us + it.to_src(delta)).max(0);
        it.dur_us = end - s;
        it.shift_keys(delta);
        self.prune_transitions();
    }

    /// Sposta la fine dell'elemento, dentro il file e i vicini.
    pub fn trim_end(&mut self, id: u64, new_end: i64) {
        let f = self.frame_us();
        let Some((t, _)) = self.find(id) else { return };
        let (_, next) = self.neighbours(t, id);
        let it = self.item_mut(id).expect("elemento");
        let mut hi = next;
        if let Some(d) = it.source.src_dur() {
            hi = hi.min(it.start_us + it.to_timeline(d - it.in_us));
        }
        let e = new_end.clamp(it.start_us + f, hi.max(it.start_us + f));
        it.dur_us = e - it.start_us;
        self.prune_transitions();
    }

    /// Sposta l'elemento su `track` a `new_start`.
    pub fn move_item(&mut self, id: u64, track: usize, new_start: i64) -> Result<(), &'static str> {
        let (t, i) = self.find(id).ok_or("elemento sparito")?;
        let it = self.tracks[t].items[i].clone();
        let dest = self.tracks.get(track).ok_or("traccia sparita")?;
        if dest.kind != it.source.kind() {
            return Err("tipo di traccia diverso");
        }
        if new_start < 0 {
            return Err("prima dell'inizio");
        }
        if !dest.free(new_start, new_start + it.dur_us, Some(id)) {
            return Err("si sovrappone a un altro elemento");
        }
        let mut it = self.tracks[t].items.remove(i);
        it.start_us = new_start;
        let items = &mut self.tracks[track].items;
        let pos = items.partition_point(|x| x.start_us < new_start);
        items.insert(pos, it);
        self.drop_if_empty(t);
        self.prune_transitions();
        Ok(())
    }

    pub fn delete(&mut self, id: u64) -> Result<(), &'static str> {
        let (t, i) = self.find(id).ok_or("elemento sparito")?;
        self.tracks[t].items.remove(i);
        self.drop_if_empty(t);
        self.prune_transitions();
        Ok(())
    }

    /// Elemento che precede `id` sulla stessa traccia e finisce dove `id`
    /// inizia (entro un frame): il partner di una transizione.
    pub fn partner(&self, id: u64) -> Option<&Item> {
        let (t, i) = self.find(id)?;
        let items = &self.tracks[t].items;
        let b = &items[i];
        let a = items[..i].last()?;
        ((b.start_us - a.end_us()).abs() <= self.frame_us()).then_some(a)
    }

    /// Durata massima di una transizione su `id` (0 = impossibile): metà
    /// per lato deve stare nelle maniglie dei file, e non oltre la durata
    /// di A o di B.
    pub fn trans_limit(&self, id: u64) -> i64 {
        let (Some(a), Some(b)) = (self.partner(id), self.item(id)) else {
            return 0;
        };
        let tail = a.source.src_dur().map_or(i64::MAX / 4, |d| {
            a.to_timeline(d - a.in_us - a.to_src(a.dur_us)).max(0)
        });
        let head = if b.source.src_dur().is_some() {
            b.to_timeline(b.in_us).max(0)
        } else {
            i64::MAX / 4
        };
        let limit = (2 * tail)
            .min(2 * head)
            .min(a.dur_us)
            .min(b.dur_us)
            .min(TRANS_MAX_US);
        if limit < TRANS_MIN_US { 0 } else { limit }
    }

    /// Mette (o toglie, con `None`) la transizione in entrata di `id`. La
    /// durata si porta fra il minimo e il limite; `false` se non si può.
    pub fn set_transition(&mut self, id: u64, t: Option<Transition>) -> bool {
        let Some(t) = t else {
            return match self.item_mut(id) {
                Some(it) => {
                    it.trans_in = None;
                    true
                }
                None => false,
            };
        };
        let limit = self.trans_limit(id);
        if limit == 0 {
            return false;
        }
        let dur = t.dur_us.clamp(TRANS_MIN_US, limit);
        match self.item_mut(id) {
            Some(it) => {
                it.trans_in = Some(Transition { dur_us: dur, ..t });
                true
            }
            None => false,
        }
    }

    /// Transizione in corso su `id` col suo partner (durata entro il limite).
    pub fn active_transition(&self, id: u64) -> Option<(&Item, Transition)> {
        let t = self.item(id)?.trans_in?;
        let limit = self.trans_limit(id);
        if limit == 0 {
            return None;
        }
        Some((
            self.partner(id)?,
            Transition {
                dur_us: t.dur_us.min(limit),
                ..t
            },
        ))
    }

    /// Dopo una modifica: via le transizioni senza più partner o maniglie,
    /// le altre accorciate al limite. Mai un elemento spostato.
    pub(crate) fn prune_transitions(&mut self) {
        let ids: Vec<u64> = self
            .tracks
            .iter()
            .flat_map(|t| t.items.iter())
            .filter(|i| i.trans_in.is_some())
            .map(|i| i.id)
            .collect();
        for id in ids {
            let limit = self.trans_limit(id);
            if let Some(it) = self.item_mut(id) {
                it.trans_in = it.trans_in.filter(|_| limit > 0).map(|t| Transition {
                    dur_us: t.dur_us.min(limit),
                    ..t
                });
            }
        }
    }

    /// Una traccia rimasta vuota sparisce, tranne V1 (la clip principale).
    fn drop_if_empty(&mut self, t: usize) {
        let main = self.tracks.iter().position(|x| x.kind == TrackKind::Video);
        if Some(t) != main && self.tracks.get(t).is_some_and(|x| x.items.is_empty()) {
            self.tracks.remove(t);
        }
    }

    /// Toglie a mano una traccia con quello che contiene (i file restano nei
    /// media). V1 non si toglie.
    pub fn remove_track(&mut self, t: usize) -> Result<(), &'static str> {
        let main = self.tracks.iter().position(|x| x.kind == TrackKind::Video);
        if Some(t) == main {
            return Err("V1 è la traccia principale e resta.");
        }
        if t >= self.tracks.len() {
            return Err("traccia sparita");
        }
        self.tracks.remove(t);
        self.prune_transitions();
        Ok(())
    }

    /// File aggiunto solo ai media del progetto (non in timeline).
    pub fn add_media_file(&mut self, path: &Path) {
        if !self.media.iter().any(|m| m == path) {
            self.media.push(path.to_path_buf());
        }
    }

    /// Aggiunge `item` su `track`; restituisce il nuovo id.
    pub fn add_item(&mut self, track: usize, mut item: Item) -> Result<u64, &'static str> {
        let dest = self.tracks.get(track).ok_or("traccia sparita")?;
        if dest.kind != item.source.kind() {
            return Err("tipo di traccia diverso");
        }
        if !dest.free(item.start_us, item.end_us(), None) {
            return Err("si sovrappone a un altro elemento");
        }
        item.id = self.take_id();
        let id = item.id;
        if let Some(path) = item.source.file()
            && !self.media.iter().any(|m| m == path)
        {
            self.media.push(path.to_path_buf());
        }
        let items = &mut self.tracks[track].items;
        let pos = items.partition_point(|x| x.start_us < item.start_us);
        items.insert(pos, item);
        Ok(id)
    }

    /// Impronta di ciò che decide quale frame e quale audio si leggono
    /// (file, tempi, tracce attive). Volume, dissolvenze, posizione, scala e
    /// opacità non ci entrano: cambiarli non obbliga l'anteprima a ripartire.
    pub fn timing_key(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for t in &self.tracks {
            (t.kind, t.muted, t.hidden).hash(&mut h);
            for i in &t.items {
                (i.id, i.start_us, i.in_us, i.dur_us).hash(&mut h);
                (i.speed.to_bits(), i.speed_mute).hash(&mut h);
                i.source.path().hash(&mut h);
            }
        }
        h.finish()
    }

    /// File del pannello Media: quelli registrati più quelli usati in
    /// timeline (progetti salvati prima che `media` esistesse).
    pub fn media_files(&self) -> Vec<PathBuf> {
        let mut out = self.media.clone();
        for it in self.tracks.iter().flat_map(|t| t.items.iter()) {
            let Some(p) = it.source.file() else { continue };
            if !out.iter().any(|m| m == p) {
                out.push(p.to_path_buf());
            }
        }
        out
    }

    /// LUT usate dagli elementi.
    pub fn lut_files(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = self
            .tracks
            .iter()
            .flat_map(|t| t.items.iter())
            .filter_map(|i| i.grade.lut.clone())
            .collect();
        v.sort();
        v.dedup();
        v
    }

    /// Nuova traccia: le video sopra le altre video, le audio in fondo.
    pub fn add_track(&mut self, kind: TrackKind) -> usize {
        // Primo numero libero: dopo che una traccia sparisce i nomi non si ripetono.
        let prefix = match kind {
            TrackKind::Video => "V",
            TrackKind::Audio => "A",
        };
        let name = (1..)
            .map(|n| format!("{prefix}{n}"))
            .find(|n| !self.tracks.iter().any(|t| &t.name == n))
            .expect("nome libero");
        let pos = match kind {
            TrackKind::Video => self.tracks.iter().filter(|t| t.kind == kind).count(),
            TrackKind::Audio => self.tracks.len(),
        };
        self.tracks.insert(pos, Track::new(kind, name));
        pos
    }

    /// Traccia video più alta libera in [start, end), o una nuova in cima.
    /// Mai la prima (V1, la clip principale): immagini e PiP vanno sopra.
    pub fn free_video_track(&mut self, start: i64, end: i64) -> usize {
        let top = self
            .tracks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.kind == TrackKind::Video)
            .map(|(i, _)| i)
            .skip(1)
            .last();
        match top {
            Some(i) if self.tracks[i].free(start, end, None) => i,
            _ => self.add_track(TrackKind::Video),
        }
    }

    /// Traccia per un elemento `kind` in [start, end): `prefer` (dove è stato
    /// lasciato col mouse) se è dello stesso tipo e libera; altrimenti la
    /// video libera più alta sopra V1, o la prima audio libera, o una nuova.
    pub fn pick_track(
        &mut self,
        kind: TrackKind,
        start: i64,
        end: i64,
        prefer: Option<usize>,
    ) -> usize {
        if let Some(t) = prefer
            && self
                .tracks
                .get(t)
                .is_some_and(|tr| tr.kind == kind && tr.free(start, end, None))
        {
            return t;
        }
        match kind {
            TrackKind::Video => self.free_video_track(start, end),
            TrackKind::Audio => (0..self.tracks.len())
                .find(|&i| {
                    self.tracks[i].kind == TrackKind::Audio && self.tracks[i].free(start, end, None)
                })
                .unwrap_or_else(|| self.add_track(TrackKind::Audio)),
        }
    }

    /// Toglie un file dal progetto: dai media e da tutta la timeline.
    pub fn remove_media(&mut self, path: &Path) {
        self.media.retain(|m| m != path);
        for t in (0..self.tracks.len()).rev() {
            let had = self.tracks[t].items.len();
            self.tracks[t].items.retain(|i| i.source.path() != path);
            if self.tracks[t].items.len() != had {
                self.drop_if_empty(t);
            }
        }
    }

    /// Immagine incollata: 3 s alla testina sulla traccia video libera più
    /// alta, centrata e ridotta a stare in metà canvas.
    pub fn paste_image(&mut self, path: &Path, w: u32, h: u32, at: i64) -> u64 {
        self.paste_image_on(path, w, h, 0, at, None)
    }

    /// Come `paste_image`, sulla traccia `prefer` se possibile. `gif_us` =
    /// durata di un giro della GIF, 0 per un'immagine ferma.
    pub fn paste_image_on(
        &mut self,
        path: &Path,
        w: u32,
        h: u32,
        gif_us: i64,
        at: i64,
        prefer: Option<usize>,
    ) -> u64 {
        let at = at.max(0);
        let dur = gif_us.clamp(IMAGE_US, GIF_MAX_US);
        let t = self.pick_track(TrackKind::Video, at, at + dur, prefer);
        let (w, h) = (w.max(1), h.max(1));
        let mut it = Item::new(
            Source::Image {
                path: path.to_path_buf(),
                w,
                h,
                gif_us: gif_us.max(0),
            },
            at,
            0,
            dur,
        );
        (it.scale, it.x, it.y) = self.half_rect(w, h, 1.0);
        self.add_item(t, it).expect("traccia libera")
    }

    /// Scala (al più `max`) e posizione per stare al centro in metà canvas.
    fn half_rect(&self, w: u32, h: u32, max: f32) -> (f32, f32, f32) {
        let (cw, ch) = (self.width as f32, self.height as f32);
        let (w, h) = (w.max(1) as f32, h.max(1) as f32);
        let s = (cw / 2.0 / w).min(ch / 2.0 / h).min(max);
        (s, (cw - w * s) / 2.0, (ch - h * s) / 2.0)
    }

    /// Un meme appena messo: al centro in metà canvas (le GIF piccole si
    /// ingrandiscono) e, col telo verde, senza sfondo.
    pub fn dress_meme(&mut self, id: u64, green: Option<[u8; 3]>) {
        let Some((w, h)) = self.item(id).map(|it| it.source.size()) else {
            return;
        };
        if w == 0 || h == 0 {
            return;
        }
        let place = self.half_rect(w, h, f32::MAX);
        if let Some(it) = self.item_mut(id) {
            (it.scale, it.x, it.y) = place;
            it.chroma = green.map(|color| Chroma {
                color,
                ..Default::default()
            });
        }
    }

    /// Titolo nuovo alla testina (`IMAGE_US`), sulla traccia video libera più
    /// alta, centrato. `w`×`h` = misura del testo disegnato.
    pub fn add_text(&mut self, style: TextStyle, w: u32, h: u32, at: i64) -> u64 {
        let at = at.max(0);
        let t = self.pick_track(TrackKind::Video, at, at + IMAGE_US, None);
        let (w, h) = (w.max(1), h.max(1));
        let mut it = Item::new(Source::Text { style, w, h }, at, 0, IMAGE_US);
        it.x = ((self.width as f32 - w as f32) / 2.0).round();
        it.y = ((self.height as f32 - h as f32) / 2.0).round();
        self.add_item(t, it).expect("traccia libera")
    }

    /// Nuovo stile di un titolo con la sua nuova misura: resta centrato
    /// dove era.
    pub fn set_text_style(&mut self, id: u64, style: TextStyle, w: u32, h: u32) {
        let Some(it) = self.item_mut(id) else { return };
        let Source::Text { w: ow, h: oh, .. } = it.source else {
            return;
        };
        let (cx, cy) = (
            it.x + ow as f32 * it.scale / 2.0,
            it.y + oh as f32 * it.scale / 2.0,
        );
        let (w, h) = (w.max(1), h.max(1));
        it.source = Source::Text { style, w, h };
        it.x = (cx - w as f32 * it.scale / 2.0).round();
        it.y = (cy - h as f32 * it.scale / 2.0).round();
    }

    /// Elementi visibili a `t`, in ordine di disegno (dal basso).
    pub fn items_at(&self, t: i64) -> Vec<&Item> {
        self.tracks
            .iter()
            .filter(|tr| tr.kind == TrackKind::Video && !tr.hidden)
            .flat_map(|tr| tr.items.iter())
            .filter(|i| i.start_us <= t && t < i.end_us())
            .collect()
    }

    /// Bordi degli altri elementi, l'inizio e la testina: punti di aggancio.
    pub fn snap_targets(&self, exclude: Option<u64>, playhead: i64) -> Vec<i64> {
        let mut v = vec![0, playhead];
        for it in self.tracks.iter().flat_map(|t| t.items.iter()) {
            if Some(it.id) != exclude {
                v.push(it.start_us);
                v.push(it.end_us());
            }
        }
        v.sort_unstable();
        v.dedup();
        v
    }

    /// File usati che non ci sono più.
    pub fn missing_sources(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = self
            .tracks
            .iter()
            .flat_map(|t| t.items.iter())
            .filter_map(|i| i.source.file())
            .filter(|p| !p.exists())
            .map(Path::to_path_buf)
            .collect();
        v.sort();
        v.dedup();
        v
    }

    /// Salva in JSON (file temporaneo e rinomina: mai un progetto a metà).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let json = serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?;
        crate::fsutil::write_atomic(path, &json)
    }

    pub fn load(path: &Path) -> std::io::Result<Project> {
        let data = std::fs::read(path)?;
        let mut p: Project = serde_json::from_slice(&data).map_err(std::io::Error::other)?;
        // I campi nuovi hanno già i default: al salvataggio diventa v3.
        p.version = p.version.max(VERSION);
        Ok(p)
    }
}

/// Perché un progetto che c'è non si può aprire.
#[derive(Debug, PartialEq)]
pub enum OpenError {
    /// Fatto con una versione più nuova di Clipping.
    Newer,
    /// File rovinato o non leggibile, col motivo.
    Unreadable(String),
}

impl Project {
    /// Progetto salvato; `Ok(None)` solo se il file non c'è davvero.
    pub fn open(path: &Path) -> Result<Option<Project>, OpenError> {
        let bad = |e: &dyn std::fmt::Display| OpenError::Unreadable(e.to_string());
        let data = match std::fs::read(path) {
            Ok(d) => d,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(bad(&e)),
        };
        // La versione prima di tutto: un formato nuovo può non leggersi.
        #[derive(serde::Deserialize)]
        struct Head {
            version: u32,
        }
        if serde_json::from_slice::<Head>(&data).is_ok_and(|h| h.version > VERSION) {
            return Err(OpenError::Newer);
        }
        let mut p: Project = serde_json::from_slice(&data).map_err(|e| bad(&e))?;
        p.version = VERSION;
        Ok(Some(p))
    }

    /// Mette da parte il progetto rovinato di `clip` e le sue immagini
    /// (`.rovinato`), così se ne può cominciare uno nuovo.
    pub fn set_aside(clip: &Path) -> std::io::Result<()> {
        for p in [project_path(clip), media_dir(clip)] {
            if !p.exists() {
                continue;
            }
            let mut n = 1;
            let to = loop {
                let mut name = p.clone().into_os_string();
                name.push(".rovinato");
                if n > 1 {
                    name.push(n.to_string());
                }
                if !Path::new(&name).exists() {
                    break name;
                }
                n += 1;
            };
            std::fs::rename(&p, to)?;
        }
        Ok(())
    }
}

/// Progetto con annulla e ripeti.
pub struct Doc {
    pub project: Project,
    undo: Vec<Project>,
    redo: Vec<Project>,
}

impl Doc {
    pub fn new(project: Project) -> Doc {
        Doc {
            project,
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    /// Salva lo stato attuale come passo da annullare (prima di una modifica
    /// fatta a mano, es. all'inizio di un trascinamento).
    pub fn checkpoint(&mut self) {
        self.undo.push(self.project.clone());
        if self.undo.len() > MAX_UNDO {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    /// Applica `f`; se fallisce il progetto torna com'era e non resta un passo.
    pub fn edit<T, E>(&mut self, f: impl FnOnce(&mut Project) -> Result<T, E>) -> Result<T, E> {
        let before = self.project.clone();
        match f(&mut self.project) {
            Ok(v) => {
                self.undo.push(before);
                if self.undo.len() > MAX_UNDO {
                    self.undo.remove(0);
                }
                self.redo.clear();
                Ok(v)
            }
            Err(e) => {
                self.project = before;
                Err(e)
            }
        }
    }

    /// Toglie l'ultimo passo se il progetto non è cambiato da lì (un
    /// trascinamento finito dove era partito).
    pub fn drop_noop(&mut self) {
        if self.undo.last() == Some(&self.project) {
            self.undo.pop();
        }
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Mette `p` al posto del progetto attuale, che restituisce. L'export
    /// fatto nel frattempo resta fatto.
    fn swap(&mut self, mut p: Project) -> Project {
        p.exported = self.project.exported.clone();
        std::mem::replace(&mut self.project, p)
    }

    /// Progetto prima della modifica in corso (l'ultimo `checkpoint`).
    pub fn before(&self) -> Option<&Project> {
        self.undo.last()
    }

    pub fn undo(&mut self) -> bool {
        match self.undo.pop() {
            Some(p) => {
                let now = self.swap(p);
                self.redo.push(now);
                true
            }
            None => false,
        }
    }

    pub fn redo(&mut self) -> bool {
        match self.redo.pop() {
            Some(p) => {
                let now = self.swap(p);
                self.undo.push(now);
                true
            }
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 1_000_000;

    fn clip() -> Project {
        Project::from_clip(Path::new("C:/clip/R6/a.mp4"), 1920, 1080, 60, 10 * S, 3)
    }

    fn v1(p: &Project) -> &Track {
        &p.tracks[0]
    }

    #[test]
    fn item_time_helpers() {
        let mut it = Item::new(
            Source::Image {
                path: "x".into(),
                w: 1,
                h: 1,
                gif_us: 0,
            },
            2 * S,
            5 * S,
            4 * S,
        );
        assert_eq!(it.src_time(3 * S), 6 * S);
        assert!(it.near(S, S) && it.near(7 * S, S) && !it.near(8 * S, S));
        assert!(!it.near(500_000, S));
        it.fade_in_us = S;
        it.fade_out_us = 2 * S;
        assert_eq!(it.fade_gain(2 * S), 0.0);
        assert!((it.fade_gain(2 * S + S / 2) - 0.5).abs() < 1e-6);
        assert_eq!(it.fade_gain(4 * S), 1.0);
        assert!((it.fade_gain(5 * S) - 0.5).abs() < 1e-6);
        assert_eq!(it.fade_gain(6 * S), 0.0);
    }

    #[test]
    fn from_clip_has_video_and_split_audio() {
        let p = clip();
        assert_eq!(p.version, VERSION);
        assert_eq!((p.width, p.height, p.fps), (1920, 1080, 60));
        let names: Vec<_> = p.tracks.iter().map(|t| (t.kind, t.name.as_str())).collect();
        assert_eq!(
            names,
            [
                (TrackKind::Video, "V1"),
                (TrackKind::Audio, "Gioco"),
                (TrackKind::Audio, "Mic")
            ]
        );
        let it = &v1(&p).items[0];
        assert_eq!((it.start_us, it.in_us, it.dur_us), (0, 0, 10 * S));
        assert_eq!((it.x, it.y, it.scale, it.opacity), (0.0, 0.0, 1.0, 1.0));
        assert!(matches!(
            &p.tracks[2].items[0].source,
            Source::Audio { stream: 2, .. }
        ));
        assert!(matches!(
            &p.tracks[1].items[0].source,
            Source::Audio { stream: 1, .. }
        ));
        assert_eq!(p.duration_us(), 10 * S);
        // Tracce separate senza mic: [mix, sistema] → solo "Gioco" dal sistema,
        // il mix (stream 0) non entra o l'audio si sentirebbe doppio.
        let two = Project::from_clip(Path::new("a.mp4"), 1280, 720, 30, S, 2);
        assert_eq!(two.tracks.len(), 2);
        assert_eq!(two.tracks[1].name, "Gioco");
        assert!(matches!(
            &two.tracks[1].items[0].source,
            Source::Audio { stream: 1, .. }
        ));
        // Una sola traccia audio: si chiama "Audio".
        let one = Project::from_clip(Path::new("a.mp4"), 1280, 720, 30, S, 1);
        assert_eq!(one.tracks[1].name, "Audio");
    }

    #[test]
    fn split_keeps_source_continuity() {
        let mut p = clip();
        let id = v1(&p).items[0].id;
        let new = p.split(id, 4 * S).unwrap();
        let items = &v1(&p).items;
        assert_eq!(items.len(), 2);
        assert_eq!((items[0].start_us, items[0].dur_us), (0, 4 * S));
        let r = items.iter().find(|i| i.id == new).unwrap();
        assert_eq!((r.start_us, r.in_us, r.dur_us), (4 * S, 4 * S, 6 * S));
        // Fuori dall'elemento o sul bordo: rifiutato.
        assert!(p.split(id, 0).is_err());
        assert!(p.split(id, 4 * S).is_err());
        assert!(p.split(id, 20 * S).is_err());
    }

    #[test]
    fn split_at_playhead_cuts_everything_under_it() {
        let mut p = clip();
        assert_eq!(p.split_at(5 * S, &[]), 3);
        assert!(p.tracks.iter().all(|t| t.items.len() == 2));
        // Selezione multipla: solo quelli scelti (video + Gioco, non Mic).
        let mut q = clip();
        let sel = [q.tracks[0].items[0].id, q.tracks[1].items[0].id];
        assert_eq!(q.split_at(5 * S, &sel), 2);
        assert_eq!(q.tracks[2].items.len(), 1);
    }

    #[test]
    fn trims_clamp_to_source_and_neighbours() {
        let mut p = clip();
        let id = v1(&p).items[0].id;
        // Inizio prima di 0 nel file: si ferma a 0.
        p.trim_start(id, -3 * S);
        assert_eq!(v1(&p).items[0].start_us, 0);
        p.trim_start(id, 2 * S);
        let it = &v1(&p).items[0];
        assert_eq!((it.start_us, it.in_us, it.dur_us), (2 * S, 2 * S, 8 * S));
        // Fine oltre il file: si ferma alla fine del file.
        p.trim_end(id, 30 * S);
        assert_eq!(v1(&p).items[0].dur_us, 8 * S);
        p.trim_end(id, 6 * S);
        assert_eq!(v1(&p).items[0].dur_us, 4 * S);
        // Mai sotto un frame.
        p.trim_end(id, 0);
        assert_eq!(v1(&p).items[0].dur_us, S / 60);
        // Non si allarga sopra il vicino.
        let mut p = clip();
        let id = v1(&p).items[0].id;
        let right = p.split(id, 5 * S).unwrap();
        p.trim_start(right, 6 * S);
        p.trim_end(id, 9 * S);
        assert_eq!(p.item(id).unwrap().dur_us, 6 * S, "fermo sul vicino a 6 s");
        p.trim_start(right, 2 * S);
        assert_eq!(p.item(right).unwrap().start_us, 6 * S);
    }

    #[test]
    fn moves_reject_overlaps_and_wrong_tracks() {
        let mut p = clip();
        let v = v1(&p).items[0].id;
        let right = p.split(v, 5 * S).unwrap();
        assert!(p.move_item(right, 0, 3 * S).is_err(), "sovrapposto");
        assert!(
            p.move_item(right, 1, 6 * S).is_err(),
            "video su traccia audio"
        );
        assert!(p.move_item(right, 0, -S).is_err());
        p.move_item(right, 0, 7 * S).unwrap();
        assert_eq!(p.item(right).unwrap().start_us, 7 * S);
        let v2 = p.add_track(TrackKind::Video);
        assert_eq!(v2, 1, "le tracce video stanno prima di quelle audio");
        assert_eq!(p.tracks[1].name, "V2");
        p.move_item(right, v2, 0).unwrap();
        assert_eq!(p.tracks[1].items.len(), 1);
        assert_eq!(p.add_track(TrackKind::Audio), 4);
        assert_eq!(p.tracks[4].name, "A1");
    }

    #[test]
    fn paste_image_goes_on_highest_free_video_track() {
        let mut p = clip();
        let id = p.paste_image(Path::new("x.png"), 800, 800, 2 * S);
        // V1 occupata: nasce V2 sopra.
        assert_eq!(p.tracks[1].name, "V2");
        let it = p.item(id).unwrap().clone();
        assert_eq!((it.start_us, it.dur_us), (2 * S, 3 * S));
        // Sta in metà canvas (540 / 800) ed è centrata.
        assert!((it.scale - 0.675).abs() < 1e-4, "{}", it.scale);
        assert!((it.x - (1920.0 - 540.0) / 2.0).abs() < 0.01);
        assert!((it.y - (1080.0 - 540.0) / 2.0).abs() < 0.01);
        // Seconda immagine sovrapposta nel tempo: V2 è occupata, nasce V3.
        let b = p.paste_image(Path::new("y.png"), 100, 100, 3 * S);
        assert_eq!(p.track_of(b), Some(2));
        assert_eq!(p.tracks[2].name, "V3");
        // Più avanti V3 è libera: ci va lei (la più alta).
        let c = p.paste_image(Path::new("z.png"), 100, 100, 7 * S);
        assert_eq!(p.track_of(c), Some(2));
        assert_eq!(p.item(b).unwrap().scale, 1.0, "piccola: non si ingrandisce");
    }

    #[test]
    fn timing_key_ignores_looks_and_volume() {
        let mut p = clip();
        let k = p.timing_key();
        let id = p.tracks[1].items[0].id;
        {
            let it = p.item_mut(id).unwrap();
            it.volume = 0.3;
            it.fade_in_us = S;
            it.x = 50.0;
            it.opacity = 0.5;
        }
        p.tracks[1].volume = 0.5;
        assert_eq!(p.timing_key(), k);
        p.tracks[2].muted = true;
        assert_ne!(p.timing_key(), k);
        p.tracks[2].muted = false;
        p.move_item(id, 1, S).unwrap();
        assert_ne!(p.timing_key(), k);
    }

    #[test]
    fn meme_goes_half_size_without_its_green() {
        let mut p = clip();
        let id = p.paste_image_on(Path::new("m.gif"), 1920, 1080, S, 0, None);
        p.dress_meme(id, Some([1, 200, 3]));
        let it = p.item(id).unwrap();
        assert_eq!(it.scale, 0.5);
        assert_eq!((it.x, it.y), (480.0, 270.0));
        let c = it.chroma.unwrap();
        assert!(c.on && c.color == [1, 200, 3]);
        p.dress_meme(id, None);
        assert_eq!(p.item(id).unwrap().chroma, None);
        let small = p.paste_image_on(Path::new("s.gif"), 192, 108, S, 0, None);
        p.dress_meme(small, None);
        assert_eq!(p.item(small).unwrap().scale, 5.0);
        // Un suono resta com'è.
        let a = p
            .tracks
            .iter()
            .find(|t| t.kind == TrackKind::Audio)
            .unwrap()
            .items[0]
            .clone();
        p.dress_meme(a.id, None);
        assert_eq!(p.item(a.id), Some(&a));
    }

    #[test]
    fn drop_on_chosen_track_or_fallback() {
        let mut p = clip();
        // V1 scelta ma occupata: va sopra.
        let a = p.paste_image_on(Path::new("a.png"), 10, 10, 0, S, Some(0));
        assert_eq!(p.track_of(a), Some(1));
        // V1 scelta e libera (dopo la clip): l'utente l'ha voluta lì.
        let b = p.paste_image_on(Path::new("b.png"), 10, 10, 0, 11 * S, Some(0));
        assert_eq!(p.track_of(b), Some(0));
        // Traccia audio per un'immagine: non va bene, si ripiega.
        let audio = p
            .tracks
            .iter()
            .position(|t| t.kind == TrackKind::Audio)
            .unwrap();
        let c = p.paste_image_on(Path::new("c.png"), 10, 10, 0, 20 * S, Some(audio));
        assert_eq!(p.tracks[p.track_of(c).unwrap()].kind, TrackKind::Video);
        // Audio: la prima traccia audio libera.
        assert_eq!(p.pick_track(TrackKind::Audio, 20 * S, 21 * S, None), audio);
    }

    #[test]
    fn emptied_tracks_go_away_except_v1() {
        let mut p = clip();
        let img = p.paste_image(Path::new("x.png"), 10, 10, S);
        assert_eq!(p.tracks.len(), 4);
        p.delete(img).unwrap();
        assert_eq!(p.tracks.len(), 3, "V2 vuota sparita");
        // Mic svuotata: sparisce anche lei.
        let mic = p.tracks[2].items[0].id;
        p.delete(mic).unwrap();
        assert_eq!(p.tracks.len(), 2);
        // V1 resta anche vuota.
        let main = p.tracks[0].items[0].id;
        p.delete(main).unwrap();
        assert_eq!(p.tracks[0].name, "V1");
        // Spostato da V2 a V3: V2 sparisce, il nome nuovo non si ripete.
        let a = p.paste_image(Path::new("a.png"), 10, 10, S);
        let b = p.paste_image(Path::new("b.png"), 10, 10, S);
        assert_eq!(p.tracks[p.track_of(b).unwrap()].name, "V3");
        p.move_item(a, p.track_of(b).unwrap(), 9 * S).unwrap();
        assert_eq!(p.track_of(a), p.track_of(b));
        assert_eq!(
            p.tracks
                .iter()
                .filter(|t| t.kind == TrackKind::Video)
                .count(),
            2
        );
        assert_eq!(p.add_track(TrackKind::Video), 2);
        assert_eq!(p.tracks[2].name, "V2");
        // Aggiunta solo ai media.
        p.add_media_file(Path::new("solo.png"));
        assert!(p.media_files().contains(&PathBuf::from("solo.png")));
        assert!(
            p.tracks
                .iter()
                .flat_map(|t| &t.items)
                .all(|i| i.source.path() != Path::new("solo.png"))
        );
    }

    #[test]
    fn remove_track_by_hand() {
        let mut p = clip();
        assert!(p.remove_track(0).is_err(), "V1 resta");
        let n = p.media_files().len();
        p.remove_track(2).unwrap();
        assert_eq!(p.tracks.len(), 2);
        assert_eq!(p.media_files().len(), n, "i file restano nei media");
        p.add_track(TrackKind::Audio);
        assert!(p.remove_track(2).is_ok(), "anche vuota");
        assert!(p.remove_track(9).is_err());
    }

    #[test]
    fn remove_media_takes_it_off_everywhere() {
        let mut p = clip();
        p.paste_image(Path::new("x.png"), 10, 10, S);
        p.paste_image(Path::new("x.png"), 10, 10, 5 * S);
        p.remove_media(Path::new("x.png"));
        assert_eq!(p.media_files(), [PathBuf::from("C:/clip/R6/a.mp4")]);
        assert!(
            p.tracks
                .iter()
                .flat_map(|t| &t.items)
                .all(|i| i.source.path() != Path::new("x.png"))
        );
    }

    #[test]
    fn deleting_from_timeline_keeps_media() {
        let mut p = clip();
        let id = p.paste_image(Path::new("x.png"), 10, 10, S);
        assert_eq!(
            p.media_files(),
            [PathBuf::from("C:/clip/R6/a.mp4"), PathBuf::from("x.png")]
        );
        p.delete(id).unwrap();
        assert_eq!(p.media_files().len(), 2, "resta nei media");
        // Progetto vecchio senza `media`: si ricostruisce dalla timeline.
        let mut old = clip();
        old.media.clear();
        assert_eq!(old.media_files(), [PathBuf::from("C:/clip/R6/a.mp4")]);
    }

    #[test]
    fn fit_rect_fills_canvas() {
        assert_eq!(fit_rect(1920, 1080, 1920, 1080), (1.0, 0.0, 0.0));
        assert_eq!(fit_rect(1280, 720, 1920, 1080), (1.5, 0.0, 0.0));
        // 4:3 in 16:9: bande ai lati.
        assert_eq!(fit_rect(1440, 1080, 1920, 1080), (1.0, 240.0, 0.0));
    }

    #[test]
    fn overlays_never_go_on_main_track() {
        let mut p = clip();
        // Testina dopo la fine della clip: V1 è libera ma resta la principale.
        let id = p.paste_image(Path::new("x.png"), 100, 100, 10 * S);
        assert_eq!(p.track_of(id), Some(1));
        assert_eq!(p.tracks[1].name, "V2");
        // Progetto senza tracce video sopra: la prima nasce comunque.
        let mut q = clip();
        assert_eq!(q.free_video_track(20 * S, 21 * S), 1);
    }

    #[test]
    fn undo_redo() {
        let mut d = Doc::new(clip());
        let id = d.project.tracks[0].items[0].id;
        d.edit(|p| p.split(id, 3 * S).map(|_| ())).unwrap();
        d.edit(|p| p.split(id, S).map(|_| ())).unwrap();
        assert!(d.edit(|p| p.split(id, 99 * S).map(|_| ())).is_err());
        assert_eq!(d.project.tracks[0].items.len(), 3);
        assert!(d.undo());
        assert_eq!(d.project.tracks[0].items.len(), 2);
        assert!(d.undo());
        assert_eq!(d.project.tracks[0].items.len(), 1);
        assert!(!d.undo(), "l'errore non ha lasciato passi");
        assert!(d.redo());
        assert!(d.redo());
        assert!(!d.redo());
        assert_eq!(d.project.tracks[0].items.len(), 3);
        // Una modifica nuova cancella i ripeti.
        d.undo();
        d.checkpoint();
        d.project.tracks[0].muted = true;
        assert!(!d.redo());
        assert!(d.undo());
        assert!(!d.project.tracks[0].muted);
    }

    #[test]
    fn noop_drag_leaves_no_step() {
        let mut d = Doc::new(clip());
        d.checkpoint();
        d.drop_noop();
        assert!(!d.can_undo());
        d.checkpoint();
        d.project.tracks[0].hidden = true;
        d.drop_noop();
        assert!(d.can_undo());
    }

    #[test]
    fn history_is_capped() {
        let mut d = Doc::new(clip());
        for _ in 0..150 {
            d.checkpoint();
        }
        let mut n = 0;
        while d.undo() {
            n += 1;
        }
        assert_eq!(n, MAX_UNDO);
    }

    #[test]
    fn items_at_in_draw_order() {
        let mut p = clip();
        let img = p.paste_image(Path::new("x.png"), 10, 10, 2 * S);
        let ids: Vec<u64> = p.items_at(3 * S).iter().map(|i| i.id).collect();
        assert_eq!(ids, [p.tracks[0].items[0].id, img]);
        p.tracks[1].hidden = true;
        assert_eq!(p.items_at(3 * S).len(), 1);
        assert!(p.items_at(10 * S).is_empty(), "fine esclusa");
    }

    #[test]
    fn snapping() {
        assert_eq!(snap(1_020_000, &[1_000_000, 5_000_000], 50_000), 1_000_000);
        assert_eq!(snap(1_200_000, &[1_000_000], 50_000), 1_200_000);
        let mut p = clip();
        let id = p.tracks[0].items[0].id;
        let r = p.split(id, 4 * S).unwrap();
        let t = p.snap_targets(Some(r), 7 * S);
        assert!(t.contains(&0) && t.contains(&(4 * S)) && t.contains(&(7 * S)));
    }

    #[test]
    fn projects_live_in_their_own_folder() {
        let clip = Path::new("C:/Video/Clipping/R6/R6_2026.mp4");
        assert_eq!(
            project_path(clip),
            PathBuf::from("C:/Video/Clipping/Progetti/R6/R6_2026.clipproj")
        );
        assert_eq!(
            media_dir(clip),
            PathBuf::from("C:/Video/Clipping/Progetti/R6/R6_2026.media")
        );
        // Clip senza cartella sopra: accanto alla clip.
        assert_eq!(
            project_path(Path::new("a.mp4")),
            PathBuf::from("a.clipproj")
        );
        // Progetto vecchio accanto alla clip: spostato.
        let root = std::env::temp_dir().join(format!("clipping-adopt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("R6")).unwrap();
        let clip = root.join("R6").join("x.mp4");
        std::fs::write(clip.with_extension("clipproj"), b"{}").unwrap();
        adopt_old_project(&clip);
        assert!(!clip.with_extension("clipproj").exists());
        assert_eq!(std::fs::read(project_path(&clip)).unwrap(), b"{}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn unused_pasted_images_are_orphans() {
        let root = std::env::temp_dir().join(format!("clipping-orphan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let clip = root.join("R6").join("c.mp4");
        let media = media_dir(&clip);
        std::fs::create_dir_all(&media).unwrap();
        let (a, b) = (media.join("a.png"), media.join("b.png"));
        std::fs::write(&a, b"a").unwrap();
        std::fs::write(&b, b"b").unwrap();
        let mut p = Project::from_clip(&clip, 1920, 1080, 60, 10 * S, 1);
        p.paste_image(&a, 10, 10, 0);
        assert_eq!(orphan_media(&clip, &p), vec![b.clone()]);
        // Una LUT usata da un elemento non è orfana.
        let lut = media.join("look.cube");
        std::fs::write(&lut, b"LUT_3D_SIZE 2").unwrap();
        let v1 = p.tracks[0].items[0].id;
        p.item_mut(v1).unwrap().grade.lut = Some(lut.clone());
        assert_eq!(orphan_media(&clip, &p), vec![b.clone()]);
        p.item_mut(v1).unwrap().grade.lut = None;
        let mut o = orphan_media(&clip, &p);
        o.sort();
        assert_eq!(o, vec![b.clone(), lut]);
        // Nessuna cartella media: niente da fare.
        assert!(orphan_media(&root.join("X").join("y.mp4"), &p).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn damaged_or_newer_project_is_never_replaced() {
        let root = std::env::temp_dir().join(format!("clipping-open-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let clip = root.join("R6").join("a.mp4");
        let file = project_path(&clip);
        assert_eq!(Project::open(&file), Ok(None), "progetto mai fatto");
        std::fs::create_dir_all(media_dir(&clip)).unwrap();
        std::fs::write(media_dir(&clip).join("img.png"), b"x").unwrap();
        std::fs::write(&file, b"{ \"version\": 2, \"tra").unwrap();
        assert!(matches!(
            Project::open(&file),
            Err(OpenError::Unreadable(_))
        ));
        std::fs::write(&file, b"{ \"version\": 99, \"altro\": true }").unwrap();
        assert_eq!(Project::open(&file), Err(OpenError::Newer));
        // Messo da parte: posto libero, niente perso.
        Project::set_aside(&clip).unwrap();
        assert_eq!(Project::open(&file), Ok(None));
        assert!(!media_dir(&clip).exists());
        let kept = std::fs::read_dir(file.parent().unwrap()).unwrap().count();
        assert_eq!(kept, 2);
        let p = Project::from_clip(&clip, 1920, 1080, 60, 1_000_000, 1);
        p.save(&file).unwrap();
        assert_eq!(Project::open(&file), Ok(Some(p)));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn save_load_and_missing_sources() {
        let dir = std::env::temp_dir().join(format!("clipping-proj-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let media = dir.join("a.mp4");
        std::fs::write(&media, b"x").unwrap();
        let mut p = Project::from_clip(&media, 1920, 1080, 60, 10 * S, 1);
        p.paste_image(&dir.join("sparita.png"), 10, 10, 0);
        let file = project_path(&media);
        p.save(&file).unwrap();
        assert!(!crate::fsutil::tmp_of(&file).exists());
        let q = Project::load(&file).unwrap();
        assert_eq!(p, q);
        assert_eq!(q.missing_sources(), vec![dir.join("sparita.png")]);
        std::fs::write(&file, b"{rotto").unwrap();
        assert!(Project::load(&file).is_err());
        let _: PathBuf = file;
    }

    #[test]
    fn grade_default_is_neutral() {
        let g = Grade::default();
        assert!(g.is_neutral());
        assert!(
            !Grade {
                exposure: 0.5,
                ..Grade::default()
            }
            .is_neutral()
        );
        let lut = Grade {
            lut: Some("a.cube".into()),
            ..Grade::default()
        };
        assert!(!lut.is_neutral());
        assert!(
            Grade {
                lut_mix: 0.0,
                ..lut
            }
            .is_neutral()
        );
        // Progetto v1 senza `grade`: neutro.
        let it: Item = serde_json::from_str(
            r#"{"id":1,"source":{"Image":{"path":"a.png","w":1,"h":1}},"start_us":0,"in_us":0,
            "dur_us":1,"volume":1.0,"x":0.0,"y":0.0,"scale":1.0,"opacity":1.0,
            "fade_in_us":0,"fade_out_us":0}"#,
        )
        .unwrap();
        assert!(it.grade.is_neutral());
    }
}
