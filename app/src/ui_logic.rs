//! Calcoli della UI senza GPUI, testati anche su Linux.

use std::ops::Range;

use clipping_core::cleanup::Plan;
use clipping_core::config::{Codec, DeviceChoice};
use clipping_core::library::{Clip, fmt_duration, fmt_size};
use clipping_core::media_math::encoder_codec;

use crate::bridge::BufferStatus;
use crate::upload::UploadState;

/// Intervallo minimo fra due controlli degli aggiornamenti.
pub const UPDATE_CHECK_GAP: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// Nome del file (senza cartella) da mostrare; vuoto se non c'è.
pub fn file_name(p: &std::path::Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Vero se dall'ultimo controllo degli aggiornamenti è passato abbastanza.
pub fn should_check(last: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= UPDATE_CHECK_GAP)
}

/// Voce del dispositivo predefinito.
const DEFAULT_DEVICE: &str = if cfg!(windows) {
    "Predefinito di Windows"
} else {
    "Predefinito del sistema"
};

/// Voci del menu di un dispositivo audio (`devices` = coppie ID, nome) e
/// indice di quella scelta. Un ID salvato che non c'è più resta come
/// "Non collegato", così la scelta non cambia da sola.
pub fn device_options(
    choice: &DeviceChoice,
    devices: &[(String, String)],
) -> (Vec<(DeviceChoice, String)>, usize) {
    let mut opts = vec![(DeviceChoice::Default, DEFAULT_DEVICE.to_string())];
    opts.extend(
        devices
            .iter()
            .map(|(id, name)| (DeviceChoice::Id(id.clone()), name.clone())),
    );
    if let DeviceChoice::Id(id) = choice
        && !devices.iter().any(|(d, _)| d == id)
    {
        opts.push((choice.clone(), "Non collegato".into()));
    }
    opts.push((DeviceChoice::Off, "Disattivato".into()));
    let cur = opts.iter().position(|(c, _)| c == choice).unwrap_or(0);
    (opts, cur)
}

/// Testo della riga "In uso" (encoder) delle impostazioni.
pub fn encoder_label(st: &BufferStatus) -> String {
    if st.no_hw_encoder {
        return "Nessun encoder hardware trovato: Clipping non può registrare. \
                Serve una GPU AMD, NVIDIA o Intel con i driver aggiornati, \
                oppure scegli la codifica su CPU."
            .into();
    }
    if st.encoder.is_empty() {
        return "Si vede quando il buffer è attivo".into();
    }
    let cpu = st.encoder.starts_with("lib");
    let name = if cpu {
        format!("{} (CPU)", st.encoder)
    } else {
        st.encoder.clone()
    };
    if let Some(wanted) = st.codec_fallback {
        let why = if cpu {
            "su CPU si registra sempre in H.264".to_string()
        } else {
            let got = encoder_codec(&st.encoder).map_or("H.264", Codec::label);
            format!("la GPU non fa {}, registra in {got}", wanted.label())
        };
        return format!("{name}: {why}");
    }
    name
}

/// Le due righe accanto all'anello: gioco e numeri del buffer, o una frase
/// che dice cosa succede. `wide`: c'è spazio per le frasi intere.
pub fn buffer_lines(st: &BufferStatus, wide: bool) -> (String, String) {
    let pick = |long: &str, short: &str| if wide { long } else { short }.to_string();
    if st.starting {
        return (pick("Avvio del buffer", "Buffer"), "Un momento…".into());
    }
    if st.paused {
        return match &st.problem {
            Some(why) => (
                pick("Buffer fermo, riprovo da solo", "Buffer fermo"),
                why.clone(),
            ),
            None => (
                pick("Buffer in pausa", "Buffer"),
                pick("Nessuna registrazione", "In pausa"),
            ),
        };
    }
    let Some(game) = &st.game else {
        return (
            pick("In attesa di un gioco", "Nessun gioco"),
            pick("A schermo intero o senza bordi", "In attesa"),
        );
    };
    let game = if st.audio_missing {
        format!("Senza audio · {game}")
    } else {
        game.clone()
    };
    let filled = fmt_duration((st.filled_secs.min(st.total_secs as f32) * 1000.0) as u64);
    let total = fmt_duration(u64::from(st.total_secs) * 1000);
    let sep = if wide { "di" } else { "/" };
    (game, format!("{filled} {sep} {total}"))
}

/// Quota riempita dell'anello (0..1) per `filled` secondi su `total`.
pub fn fill_fraction(filled: f32, total: u32) -> f32 {
    if total == 0 || filled <= 0.0 {
        return 0.0;
    }
    (filled / total as f32).clamp(0.0, 1.0)
}

/// Misure della schermata Clip: video grande, colonna accanto e spazi.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Stage {
    pub video: (f32, f32),
    pub side: f32,
    pub gap: f32,
}

/// Altezza sotto il video: taglio, striscia di clip e margini.
pub const STAGE_BELOW: f32 = 228.0;
/// Oltre, il fotogramma (960 px da fermo) si vedrebbe sgranato.
const STAGE_MAX: f32 = 1440.0;

/// Video 16:9 più grande possibile in `width`×`height` px, lasciando posto
/// alla colonna delle azioni e a quello che sta sotto.
pub fn stage_size(width: f32, height: f32) -> Stage {
    let (side, gap) = if width < 1040.0 {
        (250.0, 22.0)
    } else {
        (300.0, 28.0)
    };
    let by_height = (height - STAGE_BELOW) * 16.0 / 9.0;
    let w = (width - gap - side)
        .min(by_height)
        .clamp(320.0, STAGE_MAX)
        .floor();
    Stage {
        video: (w, (w * 9.0 / 16.0).round()),
        side: (width - gap - w).min(420.0),
        gap,
    }
}

/// Home: video, spazio e larghezza dell'elenco accanto. `below` = altezza di
/// tutto quello che sta sotto il video.
pub fn home_size(width: f32, height: f32, below: f32) -> Stage {
    let (side, gap) = if width < 1040.0 {
        (320.0, 20.0)
    } else {
        (348.0, 28.0)
    };
    let w = (width - gap - side)
        .min((height - below) * 16.0 / 9.0)
        .clamp(320.0, STAGE_MAX)
        .floor();
    Stage {
        video: (w, (w * 9.0 / 16.0).round()),
        side: (width - gap - w).min(520.0),
        gap,
    }
}

/// Tempo del player: "0:20", "1:02:03".
pub fn clock(us: i64) -> String {
    fmt_duration((us.max(0) / 1000) as u64)
}

/// Elementi di fila con la stessa chiave (le clip di un giorno).
pub fn groups<K: PartialEq>(keys: &[K]) -> Vec<Range<usize>> {
    let mut out: Vec<Range<usize>> = Vec::new();
    for i in 0..keys.len() {
        match out.last_mut() {
            Some(g) if keys[g.start] == keys[i] => g.end = i + 1,
            _ => out.push(i..i + 1),
        }
    }
    out
}

/// Righe della griglia: ogni gruppo comincia a capo.
pub fn grid_rows(groups: &[Range<usize>], cols: usize) -> Vec<Range<usize>> {
    let cols = cols.max(1);
    groups
        .iter()
        .flat_map(|g| {
            let end = g.end;
            g.clone().step_by(cols).map(move |s| s..(s + cols).min(end))
        })
        .collect()
}

/// Notifica "in scadenza": titolo e testo.
pub fn expiring_text(n: usize) -> (String, String) {
    (
        format!("{n} clip in scadenza"),
        format!(
            "{} tra 7 giorni. Con la stella {} tieni.",
            if n == 1 { "Eliminata" } else { "Eliminate" },
            if n == 1 { "la" } else { "le" }
        ),
    )
}

/// Colonne della griglia per una larghezza di contenuto in pixel.
pub fn columns(width_px: f32) -> usize {
    (((width_px + 16.0) / 236.0).floor() as usize).max(1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuItem {
    Edit,
    Upload,
    /// Al posto di Carica mentre la clip è in coda o in caricamento.
    CancelUpload,
    CopyLink,
    Favorite,
    Unfavorite,
    Rename,
    OpenFolder,
    Properties,
    /// Entra nel modo selezione con questa clip.
    SelectMany,
    Delete,
}

impl MenuItem {
    pub fn label(self) -> &'static str {
        match self {
            MenuItem::Edit => "Modifica",
            MenuItem::Upload => "Carica su Fireshare",
            MenuItem::CancelUpload => "Annulla caricamento",
            MenuItem::CopyLink => "Copia link",
            MenuItem::Favorite => "Aggiungi alle preferite",
            MenuItem::Unfavorite => "Togli dalle preferite",
            MenuItem::Rename => "Rinomina",
            MenuItem::OpenFolder => "Apri cartella",
            MenuItem::Properties => "Proprietà",
            MenuItem::SelectMany => "Seleziona più clip",
            MenuItem::Delete => "Elimina",
        }
    }

    pub fn shortcut(self) -> Option<&'static str> {
        match self {
            MenuItem::Edit => Some("E"),
            MenuItem::Upload => Some("U"),
            MenuItem::Favorite | MenuItem::Unfavorite => Some("P"),
            MenuItem::Rename => Some("F2"),
            MenuItem::Properties => Some("Alt+Invio"),
            MenuItem::Delete => Some("Canc"),
            MenuItem::SelectMany => Some("Ctrl+clic"),
            _ => None,
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            MenuItem::Edit => "edit",
            MenuItem::Upload => "upload",
            MenuItem::CancelUpload => "x",
            MenuItem::CopyLink => "link",
            MenuItem::Favorite => "star",
            MenuItem::Unfavorite => "star-on",
            MenuItem::Rename => "rename",
            MenuItem::OpenFolder => "folder",
            MenuItem::Properties => "eye",
            MenuItem::SelectMany => "check",
            MenuItem::Delete => "trash",
        }
    }
}

/// Voci del menu tasto destro, nell'ordine del mockup, con lo stato abilitato.
/// `can_upload`: Fireshare configurato; `busy`: clip già in coda o in caricamento.
pub fn menu_items(clip: &Clip, can_upload: bool, busy: bool) -> Vec<(MenuItem, bool)> {
    let mut v = vec![
        (MenuItem::Edit, true),
        if busy {
            (MenuItem::CancelUpload, true)
        } else {
            (MenuItem::Upload, can_upload)
        },
    ];
    if clip.uploaded_url.is_some() {
        v.push((MenuItem::CopyLink, true));
    }
    v.push(if clip.favorite {
        (MenuItem::Unfavorite, true)
    } else {
        (MenuItem::Favorite, true)
    });
    // Il taglio rapido sta solo nel player (scelta utente 2026-12-04).
    v.extend([
        (MenuItem::Rename, true),
        (MenuItem::OpenFolder, true),
        (MenuItem::Properties, true),
        (MenuItem::SelectMany, true),
        (MenuItem::Delete, true),
    ]);
    v
}

/// Peso delle clip per gioco, dal più pesante: al massimo `max` voci, le
/// altre insieme in fondo (`None`).
pub fn by_game(clips: &[Clip], max: usize) -> Vec<(Option<String>, u64)> {
    let mut sum = std::collections::BTreeMap::<&str, u64>::new();
    for c in clips {
        *sum.entry(&c.game).or_default() += c.size_bytes;
    }
    let mut v: Vec<(Option<String>, u64)> = sum
        .into_iter()
        .map(|(g, b)| (Some(g.to_string()), b))
        .collect();
    v.sort_by_key(|(_, b)| std::cmp::Reverse(*b));
    if v.len() > max {
        let rest = v.split_off(max.saturating_sub(1));
        v.push((None, rest.iter().map(|(_, b)| b).sum()));
    }
    v
}

/// Nota sotto "Limite" in Impostazioni → Spazio. `first`: quando si eliminano
/// le prime ("il 3 gen").
pub fn limit_note(p: &Plan, limit: u64, on: bool, first: Option<&str>) -> String {
    if p.total <= limit {
        return format!("Restano {} prima del limite", fmt_size(limit - p.total));
    }
    let over = fmt_size(p.total - limit);
    let n = p.over.len();
    if n == 0 {
        return format!("{over} oltre, ma sono tutte clip da tenere: niente da eliminare");
    }
    let mut s = match (on, first) {
        (true, Some(when)) if n == 1 => {
            format!("{over} oltre: 1 clip in scadenza, eliminata {when}")
        }
        (true, Some(when)) => {
            format!("{over} oltre: {n} clip in scadenza, le prime eliminate {when}")
        }
        (true, None) => format!("{over} oltre: {n} clip in scadenza"),
        (false, _) if n == 1 => format!("{over} oltre: 1 clip andrebbe in scadenza"),
        (false, _) => format!("{over} oltre: {n} clip andrebbero in scadenza"),
    };
    if p.short {
        s += ". Le altre sono da tenere: si resta sopra il limite";
    }
    s
}

/// Cosa fa il tasto delle preferite su più clip: se una sola non ha la
/// stella la mette a tutte, altrimenti la toglie a tutte.
pub fn star_on(stars: &[bool]) -> bool {
    stars.iter().any(|s| !s)
}

/// Valore di uno slider: arrotondato al passo e dentro i limiti.
pub fn snap(v: f32, min: u32, max: u32, step: u32) -> u32 {
    let step = step.max(1) as f32;
    let snapped = ((v - min as f32) / step).round() * step + min as f32;
    (snapped.max(min as f32) as u32).min(max)
}

/// Nome del codec di un file come lo scrive FFmpeg (`hevc`, `av1`…).
pub fn codec_label(codec: &str) -> String {
    match codec {
        "hevc" => "HEVC".into(),
        "h264" => "H.264".into(),
        "av1" => "AV1".into(),
        other => other.to_uppercase(),
    }
}

/// Riga "Video" dei dettagli: `1080p 60 fps, HEVC, media 20 Mbps`. Il bitrate
/// è quello misurato nel file: nelle scene semplici sta sotto quello impostato.
pub fn video_line(c: &Clip) -> String {
    let codec = codec_label(&c.codec);
    let mbps = (c.bitrate_kbps as f32 / 1000.0).round() as u32;
    format!("{}p {} fps, {codec}, media {mbps} Mbps", c.height, c.fps)
}

/// Riga "Audio" dei dettagli.
pub fn audio_line(c: &Clip) -> String {
    match c.audio_tracks {
        0 => "Nessuna traccia".into(),
        1 => "1 traccia".into(),
        3 => "3 tracce, mix, gioco e microfono".into(),
        n => format!("{n} tracce"),
    }
}

/// Valore scritto a mano in un campo delle impostazioni. Con `duration` accetta
/// `1:30`, `90`, `90 s`, `2 min`; altrimenti un numero (`50`, `50 Mbps`, `60 %`).
pub fn parse_value(text: &str, duration: bool) -> Option<f32> {
    let t = text.trim().to_lowercase().replace(',', ".");
    if duration {
        if let Some((m, s)) = t.split_once(':') {
            let m: f32 = m.trim().parse().ok()?;
            let s: f32 = s.trim().parse().ok()?;
            return (s < 60.0 && m >= 0.0 && s >= 0.0).then_some(m * 60.0 + s);
        }
        let num: String = t
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        let v: f32 = num.parse().ok()?;
        let unit = t[num.len()..].trim();
        return match unit {
            "" | "s" | "sec" | "secondi" => Some(v),
            "m" | "min" | "minuti" | "minuto" => Some(v * 60.0),
            _ => None,
        };
    }
    let num: String = t
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    num.parse().ok()
}

/// Testo sulla card durante l'upload.
pub fn upload_label(s: UploadState) -> String {
    match s {
        UploadState::Queued => "In coda".into(),
        UploadState::Sending { sent, total } => {
            let pct = (sent * 100).checked_div(total).unwrap_or(0);
            format!("Carico… {pct}%")
        }
        UploadState::Linking => "Attendo il link…".into(),
    }
}

/// Riempimento della barra di avanzamento (0..1).
pub fn upload_fraction(s: UploadState) -> f32 {
    match s {
        UploadState::Queued => 0.0,
        UploadState::Sending { sent, total } if total > 0 => sent as f32 / total as f32,
        UploadState::Sending { .. } => 0.0,
        UploadState::Linking => 1.0,
    }
}

/// Tasto premuto nella finestra (nomi di GPUI: `f8`, `a`, `pageup`…) →
/// testo per il config (`Ctrl+Shift+F8`). `None` se il tasto non va bene:
/// modificatori da soli, tasti non gestiti, oppure lettere, cifre e spazio
/// senza Ctrl/Alt/Win (bloccherebbero la scrittura in tutto Windows).
pub fn hotkey_text(ctrl: bool, alt: bool, shift: bool, win: bool, key: &str) -> Option<String> {
    let k = key.to_ascii_lowercase();
    let name = match k.as_str() {
        "pageup" => "PageUp".to_string(),
        "pagedown" => "PageDown".to_string(),
        "home" => "Home".to_string(),
        "end" => "End".to_string(),
        "insert" => "Insert".to_string(),
        "delete" => "Delete".to_string(),
        "pause" => "Pause".to_string(),
        "printscreen" => "PrintScreen".to_string(),
        "scrolllock" => "ScrollLock".to_string(),
        "space" => "Space".to_string(),
        _ if k.len() == 1 && k.chars().all(|c| c.is_ascii_alphanumeric()) => k.to_uppercase(),
        _ if k.starts_with('f') && k[1..].parse::<u32>().is_ok_and(|n| (1..=24).contains(&n)) => {
            k.to_uppercase()
        }
        _ => return None,
    };
    let typing = name.len() == 1 || name == "Space";
    if typing && !(ctrl || alt || win) {
        return None;
    }
    let mut parts = Vec::new();
    if ctrl {
        parts.push("Ctrl");
    }
    if alt {
        parts.push("Alt");
    }
    if shift {
        parts.push("Shift");
    }
    if win {
        parts.push("Win");
    }
    parts.push(&name);
    let text = parts.join("+");
    crate::hotkey::parse(&text).map(|_| text)
}

// ---- Timeline dell'editor ----

/// Tempo (µs) a `x` pixel dall'inizio della vista; `zoom` in pixel al secondo.
pub fn x_to_us(x: f32, zoom: f32, scroll_us: i64) -> i64 {
    (scroll_us + (x as f64 / zoom.max(0.001) as f64 * 1e6) as i64).max(0)
}

/// Pixel dall'inizio della vista del tempo `us`.
pub fn us_to_x(us: i64, zoom: f32, scroll_us: i64) -> f32 {
    ((us - scroll_us) as f64 / 1e6 * zoom as f64) as f32
}

/// Passo delle tacche del righello: il più piccolo con almeno 80 px.
pub fn ruler_step_us(zoom: f32) -> i64 {
    const STEPS: [i64; 7] = [1, 2, 5, 10, 30, 60, 300];
    STEPS
        .iter()
        .map(|s| s * 1_000_000)
        .find(|s| *s as f32 / 1e6 * zoom >= 80.0)
        .unwrap_or(600_000_000)
}

/// Zoom (px/s) che mostra tutto il progetto in `width` pixel.
pub fn fit_zoom(dur_us: i64, width: f32) -> f32 {
    if dur_us <= 0 {
        return 60.0;
    }
    (width / (dur_us as f32 / 1e6)).clamp(0.5, 400.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    Image,
    Audio,
}

/// Tipo di un file trascinato nell'editor, dall'estensione.
pub fn media_kind(path: &std::path::Path) -> Option<MediaKind> {
    let ext = path.extension()?.to_string_lossy().to_ascii_lowercase();
    match ext.as_str() {
        "mp4" | "mkv" | "mov" | "webm" | "avi" => Some(MediaKind::Video),
        "png" | "jpg" | "jpeg" => Some(MediaKind::Image),
        "mp3" | "wav" | "ogg" | "flac" | "m4a" | "aac" => Some(MediaKind::Audio),
        _ => None,
    }
}

/// Messaggio unico per "Fireshare non configurato" (menu, avvisi, export).
pub const FIRESHARE_MISSING: &str =
    "Fireshare non è configurato: aggiungi l'indirizzo in Impostazioni → Fireshare.";

/// Titolo da mandare a Fireshare: quello scritto, su una riga e senza
/// caratteri di controllo; se è vuoto resta `was`.
pub fn upload_title(typed: &str, was: &str) -> String {
    let t = typed.replace(|c: char| c.is_control(), " ");
    let t = t.trim();
    if t.is_empty() { was } else { t }.to_string()
}

/// Clip fra `a` e `b` compresi, nell'ordine della griglia (Maiusc+clic).
/// Se una delle due non c'è più, solo `b`.
pub fn id_range(order: &[i64], a: i64, b: i64) -> Vec<i64> {
    let (Some(i), Some(j)) = (
        order.iter().position(|x| *x == a),
        order.iter().position(|x| *x == b),
    ) else {
        return vec![b];
    };
    let (lo, hi) = if i <= j { (i, j) } else { (j, i) };
    order[lo..=hi].to_vec()
}

/// Aggiunge o toglie `id` dalla scelta multipla (Ctrl+clic).
pub fn toggle_id(set: &mut Vec<i64>, id: i64) {
    if let Some(i) = set.iter().position(|x| *x == id) {
        set.remove(i);
    } else {
        set.push(id);
    }
}

/// Posizione dopo una freccia: `dx` ±1 nell'elenco, `dy` ±1 riga nella stessa
/// colonna (o l'ultima, se la riga è più corta). Ai bordi resta dov'è.
pub fn step_in_rows(rows: &[Range<usize>], cur: usize, dx: i32, dy: i32) -> usize {
    let len = rows.last().map_or(0, |r| r.end);
    let Some(row) = rows.iter().position(|r| r.contains(&cur)) else {
        return 0;
    };
    if dy != 0 {
        let to = row as i64 + i64::from(dy);
        return match usize::try_from(to).ok().and_then(|t| rows.get(t)) {
            Some(r) => (r.start + cur - rows[row].start).min(r.end - 1),
            None => cur,
        };
    }
    (cur as i64 + i64::from(dx)).clamp(0, len as i64 - 1) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_check_at_most_every_ten_minutes() {
        let now = std::time::Instant::now() + std::time::Duration::from_secs(3600);
        let ago = |m: u64| Some(now - std::time::Duration::from_secs(m * 60));
        assert!(should_check(None, now));
        assert!(!should_check(ago(9), now));
        assert!(should_check(ago(10), now));
    }

    #[test]
    fn device_menu_lists_default_devices_and_off() {
        use clipping_core::config::DeviceChoice as D;
        let devs = vec![
            ("a".to_string(), "Cuffie".to_string()),
            ("b".into(), "Casse".into()),
        ];
        let (opts, cur) = device_options(&D::Default, &devs);
        let labels: Vec<&str> = opts.iter().map(|(_, l)| l.as_str()).collect();
        assert_eq!(labels, [DEFAULT_DEVICE, "Cuffie", "Casse", "Disattivato"]);
        assert_eq!(cur, 0);
        assert_eq!(device_options(&D::Off, &devs).1, 3);
        assert_eq!(device_options(&D::Id("b".into()), &devs).1, 2);
        // ID salvato che non c'è più: voce in più, selezionata.
        let (opts, cur) = device_options(&D::Id("z".into()), &devs);
        assert_eq!(opts.len(), 5);
        assert_eq!(opts[cur], (D::Id("z".into()), "Non collegato".to_string()));
    }

    #[test]
    fn timeline_mapping() {
        // 100 px al secondo, vista che parte da 2 s.
        assert_eq!(x_to_us(150.0, 100.0, 2_000_000), 3_500_000);
        assert_eq!(us_to_x(3_500_000, 100.0, 2_000_000), 150.0);
        assert_eq!(x_to_us(-50.0, 100.0, 0), 0, "mai prima dello zero");
    }

    #[test]
    fn ruler_steps() {
        // Almeno ~80 px tra due tacche.
        assert_eq!(ruler_step_us(100.0), 1_000_000);
        assert_eq!(ruler_step_us(40.0), 2_000_000);
        assert_eq!(ruler_step_us(30.0), 5_000_000);
        assert_eq!(ruler_step_us(10.0), 10_000_000);
        assert_eq!(ruler_step_us(2.0), 60_000_000);
        assert_eq!(ruler_step_us(0.5), 300_000_000);
    }

    #[test]
    fn fit_zoom_shows_whole_project() {
        assert_eq!(fit_zoom(60_000_000, 600.0), 10.0);
        assert_eq!(fit_zoom(0, 600.0), 60.0, "progetto vuoto: zoom di default");
        assert_eq!(fit_zoom(1_000, 600.0), 400.0, "tetto");
    }

    #[test]
    fn media_kinds() {
        use std::path::Path;
        assert_eq!(media_kind(Path::new("a.MP4")), Some(MediaKind::Video));
        assert_eq!(media_kind(Path::new("a.mkv")), Some(MediaKind::Video));
        assert_eq!(media_kind(Path::new("a.png")), Some(MediaKind::Image));
        assert_eq!(media_kind(Path::new("a.jpeg")), Some(MediaKind::Image));
        assert_eq!(media_kind(Path::new("a.mp3")), Some(MediaKind::Audio));
        assert_eq!(media_kind(Path::new("a.wav")), Some(MediaKind::Audio));
        assert_eq!(media_kind(Path::new("a.txt")), None);
    }

    fn clip() -> Clip {
        Clip {
            id: 1,
            path: "a.mp4".into(),
            game: "G".into(),
            title: None,
            created: Default::default(),
            duration_ms: 60_000,
            size_bytes: 1,
            width: 1920,
            height: 1080,
            fps: 60,
            codec: "hevc".into(),
            bitrate_kbps: 20_300,
            audio_tracks: 1,
            uploaded_url: None,
            favorite: false,
            expires: None,
            edited: None,
        }
    }

    #[test]
    fn ring_ticks() {
        assert_eq!(fill_fraction(0.0, 60), 0.0);
        assert_eq!(fill_fraction(30.0, 60), 0.5);
        assert_eq!(fill_fraction(90.0, 60), 1.0);
        assert_eq!(fill_fraction(150.0, 600), 0.25);
        assert_eq!(fill_fraction(5.0, 0), 0.0);
    }

    #[test]
    fn grid_columns() {
        assert_eq!(columns(219.0), 1);
        // Finestra minima (960) e di partenza (1280), margini tolti.
        assert_eq!(columns(896.0), 3);
        assert_eq!(columns(1216.0), 5);
    }

    #[test]
    fn upload_title_typed_or_kept() {
        assert_eq!(upload_title("  Ace su Oregon ", "R6"), "Ace su Oregon");
        assert_eq!(upload_title("R6", "R6"), "R6");
        assert_eq!(upload_title("   ", "R6"), "R6");
        assert_eq!(upload_title("a\r\nb", "R6"), "a  b");
    }

    #[test]
    fn menu_for_local_and_uploaded() {
        let mut c = clip();
        let items = menu_items(&c, false, false);
        assert_eq!(items.len(), 8);
        assert!(items.contains(&(MenuItem::Favorite, true)));
        assert!(items.contains(&(MenuItem::SelectMany, true)));
        assert!(!items.iter().any(|(i, _)| *i == MenuItem::CopyLink));
        assert!(items.contains(&(MenuItem::Upload, false)));
        let items = menu_items(&c, true, false);
        assert!(items.contains(&(MenuItem::Upload, true)));
        // In coda o in caricamento: niente secondo upload.
        let items = menu_items(&c, true, true);
        assert!(items.contains(&(MenuItem::CancelUpload, true)));
        assert!(!items.iter().any(|(i, _)| *i == MenuItem::Upload));
        c.uploaded_url = Some("https://x/w/1".into());
        let items = menu_items(&c, true, false);
        assert_eq!(items.len(), 9);
        assert!(items.contains(&(MenuItem::Properties, true)));
        assert!(items.contains(&(MenuItem::CopyLink, true)));
        assert!(items.contains(&(MenuItem::Upload, true)));
        assert!(items.contains(&(MenuItem::Edit, true)));
        assert_eq!(items.last(), Some(&(MenuItem::Delete, true)));
    }

    #[test]
    fn favorites_menu_and_many() {
        let mut c = clip();
        c.favorite = true;
        let items = menu_items(&c, true, false);
        assert!(items.contains(&(MenuItem::Unfavorite, true)));
        assert!(!items.iter().any(|(i, _)| *i == MenuItem::Favorite));
        assert!(star_on(&[true, false]) && star_on(&[false]));
        assert!(!star_on(&[true, true]));
    }

    #[test]
    fn space_by_game_groups_the_rest() {
        let clips: Vec<Clip> = [("A", 1), ("B", 5), ("A", 3), ("C", 2), ("D", 1)]
            .into_iter()
            .map(|(g, b)| Clip {
                game: g.into(),
                size_bytes: b,
                ..clip()
            })
            .collect();
        let v = by_game(&clips, 3);
        assert_eq!(v, [(Some("B".into()), 5), (Some("A".into()), 4), (None, 3)]);
        assert_eq!(by_game(&clips, 4).len(), 4);
        assert!(by_game(&[], 4).is_empty());
    }

    #[test]
    fn limit_notes() {
        const GB: u64 = 1024 * 1024 * 1024;
        let mut p = Plan {
            total: 94 * GB,
            ..Default::default()
        };
        assert_eq!(
            limit_note(&p, 100 * GB, true, None),
            "Restano 6,0 GB prima del limite"
        );
        p.over = vec![1, 2];
        assert_eq!(
            limit_note(&p, 90 * GB, true, Some("il 3 gen")),
            "4,0 GB oltre: 2 clip in scadenza, le prime eliminate il 3 gen"
        );
        assert_eq!(
            limit_note(&p, 90 * GB, false, None),
            "4,0 GB oltre: 2 clip andrebbero in scadenza"
        );
        p.over.clear();
        assert!(limit_note(&p, 90 * GB, true, None).ends_with("niente da eliminare"));
        assert_eq!(
            expiring_text(1).1,
            "Eliminata tra 7 giorni. Con la stella la tieni."
        );
        assert_eq!(expiring_text(3).0, "3 clip in scadenza");
    }

    #[test]
    fn upload_labels() {
        assert_eq!(upload_label(UploadState::Queued), "In coda");
        assert_eq!(
            upload_label(UploadState::Sending { sent: 0, total: 0 }),
            "Carico… 0%"
        );
        assert_eq!(
            upload_label(UploadState::Sending {
                sent: 42,
                total: 100
            }),
            "Carico… 42%"
        );
        assert_eq!(upload_label(UploadState::Linking), "Attendo il link…");
        assert_eq!(upload_fraction(UploadState::Queued), 0.0);
        assert_eq!(
            upload_fraction(UploadState::Sending { sent: 1, total: 4 }),
            0.25
        );
        assert_eq!(upload_fraction(UploadState::Linking), 1.0);
    }

    #[test]
    fn slider_value_snaps() {
        assert_eq!(snap(47.0, 30, 600, 10), 50);
        assert_eq!(snap(10.0, 30, 600, 10), 30);
        assert_eq!(snap(9999.0, 30, 600, 10), 600);
        assert_eq!(snap(20.4, 5, 80, 1), 20);
    }

    #[test]
    fn detail_lines() {
        let mut c = clip();
        assert_eq!(video_line(&c), "1080p 60 fps, HEVC, media 20 Mbps");
        assert_eq!(audio_line(&c), "1 traccia");
        c.audio_tracks = 3;
        assert_eq!(audio_line(&c), "3 tracce, mix, gioco e microfono");
    }

    #[test]
    fn typed_values() {
        assert_eq!(parse_value("1:30", true), Some(90.0));
        assert_eq!(parse_value(" 90 ", true), Some(90.0));
        assert_eq!(parse_value("2 min", true), Some(120.0));
        assert_eq!(parse_value("45s", true), Some(45.0));
        assert_eq!(parse_value("1:75", true), None);
        assert_eq!(parse_value("ciao", true), None);
        assert_eq!(parse_value("50", false), Some(50.0));
        assert_eq!(parse_value("50 Mbps", false), Some(50.0));
        assert_eq!(parse_value("12,5", false), Some(12.5));
        assert_eq!(parse_value("", false), None);
    }

    #[test]
    fn encoder_label_cases() {
        let mut st = BufferStatus::default();
        assert_eq!(encoder_label(&st), "Si vede quando il buffer è attivo");
        st.encoder = "hevc_nvenc".into();
        assert_eq!(encoder_label(&st), "hevc_nvenc");
        // H.264 scelto dall'utente (o motore vecchio durante il riavvio):
        // nessun avviso.
        st.encoder = "h264_amf".into();
        assert_eq!(encoder_label(&st), "h264_amf");
        // Ripiego vero: chiesto HEVC, aperto H.264.
        st.encoder = "h264_qsv".into();
        st.codec_fallback = Some(Codec::Hevc);
        assert!(encoder_label(&st).contains("la GPU non fa HEVC, registra in H.264"));
        // Chiesto AV1, aperto HEVC.
        st.encoder = "hevc_amf".into();
        st.codec_fallback = Some(Codec::Av1);
        assert!(encoder_label(&st).contains("la GPU non fa AV1, registra in HEVC"));
        st.encoder = "libopenh264".into();
        assert!(encoder_label(&st).contains("su CPU si registra sempre in H.264"));
        st.codec_fallback = None;
        assert_eq!(encoder_label(&st), "libopenh264 (CPU)");
        st.no_hw_encoder = true;
        assert!(encoder_label(&st).starts_with("Nessun encoder hardware"));
    }

    #[test]
    fn hotkey_from_keys() {
        assert_eq!(
            hotkey_text(false, false, false, false, "f8").as_deref(),
            Some("F8")
        );
        assert_eq!(
            hotkey_text(true, false, true, false, "f9").as_deref(),
            Some("Ctrl+Shift+F9")
        );
        assert_eq!(
            hotkey_text(false, true, false, false, "c").as_deref(),
            Some("Alt+C")
        );
        assert_eq!(
            hotkey_text(false, false, false, false, "pageup").as_deref(),
            Some("PageUp")
        );
        // Lettere, cifre e spazio da soli bloccherebbero la scrittura.
        assert_eq!(hotkey_text(false, false, false, false, "c"), None);
        assert_eq!(hotkey_text(false, false, true, false, "c"), None);
        assert_eq!(hotkey_text(false, false, false, false, "space"), None);
        // Modificatori da soli e tasti non gestiti.
        assert_eq!(hotkey_text(true, false, false, false, "control"), None);
        assert_eq!(hotkey_text(false, false, false, false, "enter"), None);
        assert_eq!(hotkey_text(false, false, false, false, "f25"), None);
    }

    #[test]
    fn shift_range_both_directions() {
        let o = [5, 6, 7, 8];
        assert_eq!(id_range(&o, 6, 8), vec![6, 7, 8]);
        assert_eq!(id_range(&o, 8, 6), vec![6, 7, 8]);
        assert_eq!(id_range(&o, 99, 7), vec![7]);
    }

    #[test]
    fn ctrl_toggle() {
        let mut s = vec![1, 2];
        toggle_id(&mut s, 2);
        assert_eq!(s, vec![1]);
        toggle_id(&mut s, 3);
        assert_eq!(s, vec![1, 3]);
    }

    #[test]
    fn days_start_a_new_row() {
        let days = [27, 27, 27, 27, 16, 16, 2];
        let g = groups(&days);
        assert_eq!(g, [0..4, 4..6, 6..7]);
        assert_eq!(grid_rows(&g, 3), [0..3, 3..4, 4..6, 6..7]);
        assert!(groups::<u32>(&[]).is_empty());
    }

    #[test]
    fn arrows_on_grid() {
        let rows = [0..3, 3..4, 4..6, 6..7];
        assert_eq!(step_in_rows(&rows, 0, 1, 0), 1);
        // Le frecce laterali passano da una riga all'altra.
        assert_eq!(step_in_rows(&rows, 3, 1, 0), 4);
        assert_eq!(step_in_rows(&rows, 0, -1, 0), 0);
        assert_eq!(step_in_rows(&rows, 6, 1, 0), 6);
        // Riga più corta: l'ultima clip.
        assert_eq!(step_in_rows(&rows, 2, 0, 1), 3);
        assert_eq!(step_in_rows(&rows, 5, 0, -1), 3);
        assert_eq!(step_in_rows(&rows, 1, 0, -1), 1);
        assert_eq!(step_in_rows(&rows, 6, 0, 1), 6);
        assert_eq!(step_in_rows(&[], 0, 0, 1), 0);
    }

    #[test]
    fn stage_fits_the_window() {
        // 1280×800, tolta la barra in alto e i margini.
        let s = stage_size(1216.0, 728.0);
        assert_eq!(s.video, (888.0, 500.0));
        assert_eq!(s.side, 300.0);
        // Finestra minima: comanda l'altezza, il video resta intero.
        let s = stage_size(896.0, 528.0);
        assert_eq!(s.video, (533.0, 300.0));
        assert!(s.side >= 250.0);
        // Finestra enorme: il video non si ingrandisce oltre il limite.
        assert_eq!(stage_size(3000.0, 2000.0).video.0, 1440.0);
    }

    #[test]
    fn home_leaves_room_for_the_list_and_what_is_below() {
        let s = home_size(1216.0, 728.0, 240.0);
        assert_eq!(s.video, (840.0, 473.0));
        assert_eq!(s.side, 348.0);
        // Finestra bassa: il video si stringe, sotto resta tutto.
        let s = home_size(896.0, 528.0, 240.0);
        assert!(s.video.1 + 240.0 <= 528.0);
        assert!(s.side >= 320.0);
        // Finestra enorme: né video sgranato né elenco sperduto.
        let s = home_size(3000.0, 2000.0, 240.0);
        assert_eq!((s.video.0, s.side), (1440.0, 520.0));
    }

    #[test]
    fn buffer_lines_say_what_happens() {
        let mut st = BufferStatus {
            game: Some("R6".into()),
            filled_secs: 42.0,
            total_secs: 60,
            ..BufferStatus::default()
        };
        let lines = |st: &BufferStatus, w| {
            let (a, b) = buffer_lines(st, w);
            format!("{a}|{b}")
        };
        assert_eq!(lines(&st, true), "R6|0:42 di 1:00");
        assert_eq!(lines(&st, false), "R6|0:42 / 1:00");
        st.audio_missing = true;
        assert_eq!(lines(&st, true), "Senza audio · R6|0:42 di 1:00");
        st.game = None;
        assert_eq!(lines(&st, false), "Nessun gioco|In attesa");
        st.paused = true;
        assert_eq!(lines(&st, false), "Buffer|In pausa");
        st.problem = Some("Errore della scheda video".into());
        assert_eq!(
            lines(&st, true),
            "Buffer fermo, riprovo da solo|Errore della scheda video"
        );
        st.starting = true;
        assert_eq!(lines(&st, true), "Avvio del buffer|Un momento…");
    }
}
