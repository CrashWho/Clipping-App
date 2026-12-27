//! Modello delle clip della libreria: formattazione italiana, filtri, ordinamento.

use chrono::{Datelike, NaiveDate, NaiveDateTime, Timelike};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Clip {
    pub id: i64,
    pub path: PathBuf,
    pub game: String,
    pub title: Option<String>,
    pub created: NaiveDateTime,
    pub duration_ms: u64,
    pub size_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub codec: String,
    pub bitrate_kbps: u32,
    pub audio_tracks: u32,
    pub uploaded_url: Option<String>,
    /// Per tagli ed export dell'editor: quando è stata fatta la modifica.
    pub edited: Option<NaiveDateTime>,
    pub favorite: bool,
    /// In scadenza: la pulizia automatica la elimina da questo momento.
    pub expires: Option<NaiveDateTime>,
}

impl Clip {
    /// Tempo per l'ordinamento: la modifica, se c'è, altrimenti la registrazione.
    pub fn sort_time(&self) -> NaiveDateTime {
        self.edited.unwrap_or(self.created)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Filter {
    All,
    Uploaded,
    Favorites,
    /// Quelle che la pulizia automatica sta per eliminare.
    Expiring,
    Game(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    Newest,
    Oldest,
    Longest,
    Largest,
}

impl Sort {
    pub const ALL: [Sort; 4] = [Sort::Newest, Sort::Oldest, Sort::Longest, Sort::Largest];

    pub fn label(self) -> &'static str {
        match self {
            Sort::Newest => "Più recenti",
            Sort::Oldest => "Meno recenti",
            Sort::Longest => "Più lunghe",
            Sort::Largest => "Più pesanti",
        }
    }
}

const MONTHS: [&str; 12] = [
    "gen", "feb", "mar", "apr", "mag", "giu", "lug", "ago", "set", "ott", "nov", "dic",
];

/// Data dal nome file `<Gioco>_AAAA-MM-GG_HH-MM-SS[ _N].mp4`, se presente.
pub fn created_from_name(path: &Path) -> Option<NaiveDateTime> {
    let stem = path.file_stem()?.to_str()?;
    // Cerca il primo `_AAAA-MM-GG_HH-MM-SS` partendo da destra.
    let bytes = stem.as_bytes();
    const LEN: usize = 19; // AAAA-MM-GG_HH-MM-SS
    (0..stem.len().saturating_sub(LEN - 1)).rev().find_map(|i| {
        if i > 0 && bytes[i - 1] != b'_' {
            return None;
        }
        let s = stem.get(i..i + LEN)?;
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d_%H-%M-%S").ok()
    })
}

/// File fatto da Clipping a partire da un'altra clip: `… (taglio)`,
/// `… (modifica 2)` (vedi `playback::unique_name`).
pub fn is_edited_name(path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let Some(inner) = stem.strip_suffix(')') else {
        return false;
    };
    ["taglio", "modifica"].iter().any(|w| {
        inner.rsplit_once(" (").is_some_and(|(_, tag)| {
            tag == *w
                || tag
                    .strip_prefix(w)
                    .and_then(|n| n.strip_prefix(' '))
                    .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
    })
}

pub fn display_title(c: &Clip) -> String {
    match &c.title {
        Some(t) if !t.trim().is_empty() => t.clone(),
        _ => c.game.clone(),
    }
}

/// Nome di una clip fra altre dello stesso gioco: il titolo, o gioco e ora.
pub fn clip_label(c: &Clip, now: NaiveDateTime) -> String {
    if c.title.as_deref().is_some_and(|t| !t.trim().is_empty()) {
        return display_title(c);
    }
    let when = fmt_when(c.created, now);
    let hm = c.created.format("%H:%M");
    if when.contains(':') {
        format!("{}, {when}", c.game)
    } else {
        format!("{}, {when} {hm}", c.game)
    }
}

pub fn fmt_duration(ms: u64) -> String {
    let s = (ms + 500) / 1000;
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

pub fn fmt_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    let (v, unit) = if b >= KB * KB * KB {
        (b / (KB * KB * KB), "GB")
    } else if b >= KB * KB {
        (b / (KB * KB), "MB")
    } else {
        return format!("{} KB", (b / KB).round() as u64);
    };
    format!("{:.1} {unit}", v).replace('.', ",")
}

fn day_month(d: NaiveDate) -> String {
    format!("{} {}", d.day(), MONTHS[d.month0() as usize])
}

pub fn fmt_when(created: NaiveDateTime, now: NaiveDateTime) -> String {
    let (d, today) = (created.date(), now.date());
    let hm = format!("{}:{:02}", created.hour(), created.minute());
    if d == today {
        format!("oggi {hm}")
    } else if today.pred_opt() == Some(d) {
        format!("ieri {hm}")
    } else if d.year() == today.year() {
        day_month(d)
    } else {
        format!("{} {}", day_month(d), d.year())
    }
}

/// Giorno di una clip come titolo di un gruppo: "Oggi", "Ieri", "16 dic".
pub fn fmt_day(d: NaiveDate, today: NaiveDate) -> String {
    if d == today {
        "Oggi".into()
    } else if today.pred_opt() == Some(d) {
        "Ieri".into()
    } else if d.year() == today.year() {
        day_month(d)
    } else {
        format!("{} {}", day_month(d), d.year())
    }
}

pub fn fmt_when_long(created: NaiveDateTime) -> String {
    format!(
        "{} alle {}:{:02}",
        day_month(created.date()),
        created.hour(),
        created.minute()
    )
}

pub fn fmt_ago(created: NaiveDateTime, now: NaiveDateTime) -> String {
    let mins = (now - created).num_minutes();
    match mins {
        i64::MIN..=0 => "adesso".into(),
        1 => "1 minuto fa".into(),
        2..=59 => format!("{mins} minuti fa"),
        60..=119 => "1 ora fa".into(),
        120..=1439 => format!("{} ore fa", mins / 60),
        _ => fmt_when(created, now),
    }
}

pub fn query<'a>(clips: &'a [Clip], filter: &Filter, search: &str, sort: Sort) -> Vec<&'a Clip> {
    let needle = search.trim().to_lowercase();
    let mut out: Vec<&Clip> = clips
        .iter()
        .filter(|c| match filter {
            Filter::All => true,
            Filter::Uploaded => c.uploaded_url.is_some(),
            Filter::Favorites => c.favorite,
            Filter::Expiring => c.expires.is_some(),
            Filter::Game(g) => &c.game == g,
        })
        .filter(|c| {
            needle.is_empty()
                || c.game.to_lowercase().contains(&needle)
                || c.title
                    .as_deref()
                    .is_some_and(|t| t.to_lowercase().contains(&needle))
                || c.path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.to_lowercase().contains(&needle))
        })
        .collect();
    match sort {
        Sort::Newest => out.sort_by_key(|c| std::cmp::Reverse(c.sort_time())),
        Sort::Oldest => out.sort_by_key(|c| c.sort_time()),
        Sort::Longest => out.sort_by_key(|c| std::cmp::Reverse(c.duration_ms)),
        Sort::Largest => out.sort_by_key(|c| std::cmp::Reverse(c.size_bytes)),
    }
    out
}

pub fn games(clips: &[Clip]) -> Vec<(String, usize)> {
    let mut map = std::collections::BTreeMap::<&str, usize>::new();
    for c in clips {
        *map.entry(&c.game).or_default() += 1;
    }
    let mut v: Vec<(String, usize)> = map.into_iter().map(|(g, n)| (g.to_string(), n)).collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v
}

pub fn game_badge(game: &str) -> String {
    match game {
        "Rainbow Six Siege" => return "R6".into(),
        "Overwatch 2" | "Overwatch" => return "OW".into(),
        "Minecraft" => return "MC".into(),
        crate::naming::DESKTOP => return "D".into(),
        _ => {}
    }
    let words: Vec<&str> = game.split_whitespace().collect();
    match words.as_slice() {
        [] => "?".into(),
        [one] => {
            let mut ch = one.chars();
            let first: String = ch.next().into_iter().flat_map(char::to_uppercase).collect();
            let second: String = ch.next().into_iter().collect();
            first + &second
        }
        [a, b, ..] => [a, b]
            .iter()
            .filter_map(|w| w.chars().next())
            .flat_map(char::to_uppercase)
            .collect(),
    }
}

pub fn total_size(clips: &[Clip]) -> u64 {
    clips.iter().map(|c| c.size_bytes).sum()
}

#[cfg(test)]
pub(crate) fn sample(id: i64, game: &str, created: &str) -> Clip {
    let created = NaiveDateTime::parse_from_str(created, "%Y-%m-%d %H:%M").unwrap();
    Clip {
        id,
        path: PathBuf::from(format!(
            "C:/Clip/{game}/{game}_{}.mp4",
            created.format("%Y-%m-%d_%H-%M-%S")
        )),
        game: game.into(),
        title: None,
        created,
        duration_ms: 60_000,
        size_bytes: 150_000_000,
        width: 1920,
        height: 1080,
        fps: 60,
        codec: "hevc".into(),
        bitrate_kbps: 20_000,
        audio_tracks: 1,
        uploaded_url: None,
        favorite: false,
        expires: None,
        edited: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dt(s: &str) -> NaiveDateTime {
        NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
    }

    #[test]
    fn edited_names_and_sort_by_edit_time() {
        for n in [
            "R6_2026-12-03_20-00-00 (taglio).mp4",
            "R6_2026-12-03_20-00-00 (taglio 2).mp4",
            "R6_2026-12-03_20-00-00 (modifica).mp4",
            "R6_2026-12-03_20-00-00 (modifica 12).mp4",
        ] {
            assert!(is_edited_name(Path::new(n)), "{n}");
        }
        for n in [
            "R6_2026-12-03_20-00-00.mp4",
            "taglio.mp4",
            "x (tagliolino).mp4",
        ] {
            assert!(!is_edited_name(Path::new(n)), "{n}");
        }
        // Clip vecchia modificata oggi: in cima con "Più recenti".
        let mut old = sample(1, "R6", "2026-11-01 10:00");
        old.edited = Some(dt("2026-12-03 22:00"));
        let new = sample(2, "R6", "2026-12-03 20:00");
        let clips = vec![new, old];
        let q = query(&clips, &Filter::All, "", Sort::Newest);
        assert_eq!(q[0].id, 1);
        assert_eq!(q[0].sort_time(), dt("2026-12-03 22:00"));
    }

    #[test]
    fn created_parsed_from_file_name() {
        let p = Path::new("C:/x/Rainbow Six Siege_2026-12-02_19-34-55.mp4");
        assert_eq!(
            created_from_name(p),
            NaiveDateTime::parse_from_str("2026-12-02 19:34:55", "%Y-%m-%d %H:%M:%S").ok()
        );
        let p2 = Path::new("C:/x/Minecraft_2026-11-30_08-01-02_2.mp4");
        assert!(created_from_name(p2).is_some());
        assert_eq!(created_from_name(Path::new("video.mp4")), None);
    }

    #[test]
    fn title_falls_back_to_game() {
        let mut c = sample(1, "Minecraft", "2026-12-02 10:00");
        assert_eq!(display_title(&c), "Minecraft");
        c.title = Some("Base sul fiume".into());
        assert_eq!(display_title(&c), "Base sul fiume");
        c.title = Some("  ".into());
        assert_eq!(display_title(&c), "Minecraft");
    }

    #[test]
    fn durations() {
        assert_eq!(fmt_duration(45_000), "0:45");
        assert_eq!(fmt_duration(60_000), "1:00");
        assert_eq!(fmt_duration(600_000), "10:00");
        assert_eq!(fmt_duration(3_723_000), "1:02:03");
    }

    #[test]
    fn sizes() {
        assert_eq!(fmt_size(155_919_565), "148,7 MB");
        assert_eq!(fmt_size(4_187_593_113), "3,9 GB");
        assert_eq!(fmt_size(524_288), "512 KB");
    }

    #[test]
    fn when() {
        let now = dt("2026-12-02 20:00");
        assert_eq!(fmt_when(dt("2026-12-02 19:01"), now), "oggi 19:01");
        let day = |s| fmt_day(dt(s).date(), now.date());
        assert_eq!(day("2026-12-02 00:01"), "Oggi");
        assert_eq!(day("2026-12-01 23:59"), "Ieri");
        assert_eq!(day("2026-11-30 08:00"), "30 nov");
        assert_eq!(day("2025-11-30 08:00"), "30 nov 2025");
        assert_eq!(fmt_when(dt("2026-12-01 22:14"), now), "ieri 22:14");
        assert_eq!(fmt_when(dt("2026-11-30 08:00"), now), "30 nov");
        assert_eq!(fmt_when(dt("2025-11-30 08:00"), now), "30 nov 2025");
        assert_eq!(fmt_when_long(dt("2026-12-02 19:34")), "2 dic alle 19:34");
        assert_eq!(fmt_when(dt("2026-01-05 08:00"), now), "5 gen");
    }

    #[test]
    fn ago() {
        let now = dt("2026-12-02 20:00");
        assert_eq!(fmt_ago(dt("2026-12-02 20:00"), now), "adesso");
        assert_eq!(fmt_ago(dt("2026-12-02 19:57"), now), "3 minuti fa");
        assert_eq!(fmt_ago(dt("2026-12-02 19:00"), now), "1 ora fa");
        assert_eq!(fmt_ago(dt("2026-12-02 15:00"), now), "5 ore fa");
        assert_eq!(fmt_ago(dt("2026-11-30 15:00"), now), "30 nov");
    }

    #[test]
    fn query_filters_searches_sorts() {
        let mut a = sample(1, "Rainbow Six Siege", "2026-12-02 19:01");
        a.title = Some("Clutch 1v3".into());
        let b = sample(2, "Minecraft", "2026-11-30 10:00");
        let mut c = sample(3, "Minecraft", "2026-12-01 10:00");
        c.title = Some("Clutch col creeper".into());
        c.uploaded_url = Some("https://x/w/1".into());
        let all = vec![a, b, c];

        let ids = |v: Vec<&Clip>| v.iter().map(|c| c.id).collect::<Vec<_>>();
        assert_eq!(ids(query(&all, &Filter::All, "", Sort::Newest)), [1, 3, 2]);
        assert_eq!(ids(query(&all, &Filter::All, "", Sort::Oldest)), [2, 3, 1]);
        assert_eq!(
            ids(query(&all, &Filter::All, "clutch", Sort::Newest)),
            [1, 3]
        );
        assert_eq!(
            ids(query(
                &all,
                &Filter::Game("Minecraft".into()),
                "CLUTCH",
                Sort::Newest
            )),
            [3]
        );
        assert_eq!(ids(query(&all, &Filter::Uploaded, "", Sort::Newest)), [3]);
        let mut all = all;
        all[0].favorite = true;
        all[1].expires = Some(all[1].created);
        assert_eq!(
            ids(query(&all, &Filter::Favorites, "", Sort::Newest)),
            [all[0].id]
        );
        assert_eq!(
            ids(query(&all, &Filter::Expiring, "", Sort::Newest)),
            [all[1].id]
        );
        assert_eq!(
            ids(query(&all, &Filter::All, "2026-11-30", Sort::Newest)),
            [2]
        );
    }

    #[test]
    fn games_by_count() {
        let all = vec![
            sample(1, "Minecraft", "2026-12-02 10:00"),
            sample(2, "Rainbow Six Siege", "2026-12-02 10:00"),
            sample(3, "Rainbow Six Siege", "2026-12-02 10:00"),
            sample(4, "Apex Legends", "2026-12-02 10:00"),
        ];
        assert_eq!(
            games(&all),
            vec![
                ("Rainbow Six Siege".to_string(), 2),
                ("Apex Legends".to_string(), 1),
                ("Minecraft".to_string(), 1)
            ]
        );
        assert_eq!(total_size(&all), 600_000_000);
    }

    #[test]
    fn badges() {
        assert_eq!(game_badge("Rainbow Six Siege"), "R6");
        assert_eq!(game_badge("Overwatch 2"), "OW");
        assert_eq!(game_badge("Minecraft"), "MC");
        assert_eq!(game_badge("Desktop"), "D");
        assert_eq!(game_badge("apex legends"), "AL");
        assert_eq!(game_badge("valorant"), "Va");
    }
}
