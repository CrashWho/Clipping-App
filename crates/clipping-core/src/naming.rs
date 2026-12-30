//! Risoluzione del nome del gioco e dei percorsi delle clip.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config::Container;

pub const DESKTOP: &str = "Desktop";

/// Caratteri massimi di un nome preso dal titolo della finestra.
const MAX_TITLE_CHARS: usize = 64;

const NON_GAMES: &[&str] = &[
    "explorer.exe",
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "discord.exe",
    "clipping.exe",
    "code.exe",
    "steam.exe",
    "steamwebhelper.exe",
    // Browser: video a schermo intero (YouTube, anime) non sono giochi.
    "opera.exe",
    "opera_gx.exe",
    "brave.exe",
    "vivaldi.exe",
    "chromium.exe",
    "thorium.exe",
    "arc.exe",
    "zen.exe",
    "librewolf.exe",
    "waterfox.exe",
    "floorp.exe",
    "browser.exe",
    "iexplore.exe",
    // Player video e app di streaming.
    "vlc.exe",
    "mpv.exe",
    "mpc-hc.exe",
    "mpc-hc64.exe",
    "mpc-be.exe",
    "mpc-be64.exe",
    "potplayer.exe",
    "potplayer64.exe",
    "potplayermini.exe",
    "potplayermini64.exe",
    "kmplayer.exe",
    "kmplayer64x.exe",
    "wmplayer.exe",
    "microsoft.media.player.exe",
    "video.ui.exe",
    "stremio.exe",
    "plex.exe",
    "plex htpc.exe",
    "jellyfinmediaplayer.exe",
    "kodi.exe",
    "spotify.exe",
    "crunchyroll.exe",
    "netflix.exe",
    "obs64.exe",
    "zoom.exe",
    "ms-teams.exe",
    "teams.exe",
    "powerpnt.exe",
    // Chat vocale e stream: una stream a schermo intero non è un gioco.
    "ts3client_win64.exe",
    "ts3client_win32.exe",
    "teamspeak.exe",
    "mumble.exe",
    "twitch.exe",
    "streamlabs obs.exe",
    "whatsapp.exe",
    "telegram.exe",
    // Launcher: la loro finestra non è il gioco.
    "epicgameslauncher.exe",
    "battle.net.exe",
    "upc.exe",
    "ubisoftconnect.exe",
    "eadesktop.exe",
    "riotclientux.exe",
    "riotclientservices.exe",
    "galaxyclient.exe",
    // Programmi che si installano da Steam ma non sono giochi.
    "wallpaper32.exe",
    "wallpaper64.exe",
    "vrmonitor.exe",
    "vrdashboard.exe",
    "vrcompositor.exe",
    "blender.exe",
    "krita.exe",
    "aseprite.exe",
    "godot.exe",
    "soundpad.exe",
    "voicemod.exe",
    "vtube studio.exe",
    "3dmark.exe",
    "borderlessgaming.exe",
    "losslessscaling.exe",
    "displayfusion.exe",
];

/// Cartelle in cui i launcher installano i giochi (minuscolo, separatore `/`).
const LAUNCHER_DIRS: &[&str] = &[
    "/steamapps/common/",
    "/epic games/",
    "/ubisoft game launcher/games/",
    "/ea games/",
    "/origin games/",
    "/riot games/",
    "/xboxgames/",
    "/gog galaxy/games/",
    "/gog games/",
    "/rockstar games/",
    "/amazon games/library/",
    "/itch/apps/",
];

/// File che un launcher lascia accanto al gioco: Battle.net (`.build.info`,
/// giochi in `Program Files (x86)\<gioco>`), Epic (`.egstore`), Steam.
const LAUNCHER_MARKERS: &[&str] = &[
    ".build.info",
    ".egstore",
    "steam_api64.dll",
    "steam_api.dll",
];

/// Cartelle sopra l'eseguibile in cui cercare i segni del launcher (es.
/// `Overwatch\_retail_\Overwatch.exe`).
const MARKER_DEPTH: usize = 3;

/// Nomi di prodotto che sono il motore e non il gioco (es. Fortnite dichiara
/// "Unreal Engine"): si ignorano e si passa al percorso.
const ENGINE_PRODUCTS: &[&str] = &[
    "unreal engine",
    "unrealengine",
    "unreal",
    "ue4",
    "ue5",
    "ue4game",
    "ue5game",
    "unity",
    "unity player",
    "unityplayer",
    "godot",
    "godot engine",
    "cryengine",
    "source engine",
    "gamemaker",
    "game maker",
    "rpg maker",
    "ren'py",
];

/// Suffissi dei nomi di eseguibile di Unreal (es.
/// `FortniteClient-Win64-Shipping.exe`), dal più lungo.
const UE_SUFFIXES: &[&str] = &[
    "-win64-shipping",
    "-wingdk-shipping",
    "-win64-test",
    "-win64-development",
    "-win64",
];

/// Parole nel nome del prodotto che indicano un browser o un player.
const NON_GAME_PRODUCTS: &[&str] = &["browser", "media player", "video player", "vlc"];

const RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    /// Vuoto se il processo non si può interrogare (es. protetto da anti-cheat).
    pub exe_path: PathBuf,
    pub product_name: Option<String>,
    pub window_title: String,
}

fn file_name(exe_path: &Path) -> String {
    let s = exe_path.to_string_lossy();
    s.rsplit(['\\', '/']).next().unwrap_or("").to_string()
}

pub fn resolve_game(p: Option<&ProcessInfo>, names: &BTreeMap<String, String>) -> String {
    resolve_game_with(p, names, |_| None)
}

/// Come [`resolve_game`], ma con `listed` (nome dall'elenco dei giochi di
/// Discord) che vale prima dei metadati dell'eseguibile. Ordine: nomi
/// dell'utente, Minecraft, app escluse, elenco, nome prodotto, percorso.
pub fn resolve_game_with(
    p: Option<&ProcessInfo>,
    names: &BTreeMap<String, String>,
    listed: impl FnOnce(&Path) -> Option<String>,
) -> String {
    let Some(p) = p else {
        return DESKTOP.to_string();
    };
    let file = file_name(&p.exe_path);
    let lower = file.to_lowercase();
    if let Some((_, v)) = names.iter().find(|(k, _)| k.to_lowercase() == lower) {
        return v.clone();
    }
    // Su Linux l'eseguibile è `java` e Minecraft lo segna `product_name`.
    let java = matches!(lower.as_str(), "javaw.exe" | "java.exe" | "java" | "javaw");
    if java
        && (p.window_title.starts_with("Minecraft")
            || p.product_name.as_deref() == Some("Minecraft"))
    {
        return "Minecraft".to_string();
    }
    if NON_GAMES.contains(&lower.as_str()) {
        return DESKTOP.to_string();
    }
    if !p.exe_path.as_os_str().is_empty()
        && let Some(n) = listed(&p.exe_path)
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
    {
        return n.to_string();
    }
    if let Some(n) = p
        .product_name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty() && !is_engine(n))
    {
        // Processi di sistema (shell, finestre UWP, ecc.): non sono giochi.
        if n.contains("Microsoft") && n.contains("Windows") && n.contains("Operating System") {
            return DESKTOP.to_string();
        }
        let ln = n.to_lowercase();
        if NON_GAME_PRODUCTS.iter().any(|w| ln.contains(w)) {
            return DESKTOP.to_string();
        }
        return n.to_string();
    }
    if let Some(n) = unreal_folder(&p.exe_path) {
        return n;
    }
    let stem = match file.rfind('.') {
        Some(i) if i > 0 => &file[..i],
        _ => file.as_str(),
    };
    let stem = strip_ue_suffix(stem);
    if !stem.is_empty() {
        return stem.to_string();
    }
    // Ultima risorsa (processo protetto, es. anti-cheat): il titolo della finestra.
    let title: String = p
        .window_title
        .trim()
        .chars()
        .take(MAX_TITLE_CHARS)
        .collect();
    sanitize_dir(&title)
}

fn is_engine(product: &str) -> bool {
    let l = product.trim().to_lowercase();
    let base = l.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.' || c == ' ');
    ENGINE_PRODUCTS.contains(&l.as_str()) || ENGINE_PRODUCTS.contains(&base)
}

fn strip_ue_suffix(stem: &str) -> &str {
    let l = stem.to_lowercase();
    UE_SUFFIXES
        .iter()
        .find(|s| l.ends_with(*s) && l.len() > s.len())
        .map_or(stem, |s| &stem[..stem.len() - s.len()])
}

/// Gioco Unreal (`<Gioco>\<Progetto>\Binaries\Win64\x.exe`): il nome della
/// cartella del gioco, es. `Epic Games\Fortnite\FortniteGame\...` → "Fortnite".
fn unreal_folder(exe_path: &Path) -> Option<String> {
    let s = exe_path.to_string_lossy().replace('\\', "/");
    let parts: Vec<&str> = s.split('/').filter(|x| !x.is_empty()).collect();
    // ... <gioco> / <progetto> / Binaries / <piattaforma> / x.exe
    let n = parts.len();
    if n < 5 || !parts[n - 3].eq_ignore_ascii_case("binaries") {
        return None;
    }
    let game = parts[n - 5];
    let bad = [
        "common",
        "games",
        "epic games",
        "steamapps",
        "program files",
        "program files (x86)",
    ];
    if game.ends_with(':') || bad.iter().any(|b| game.eq_ignore_ascii_case(b)) {
        return None;
    }
    Some(game.to_string())
}

/// Vero se l'eseguibile è stato installato da un launcher di giochi (Steam,
/// Epic, Battle.net, Ubisoft, EA, Riot, GOG, Xbox, ...): dal percorso o dai
/// file che il launcher lascia nella cartella. `exists` serve ai test.
pub fn from_launcher(exe_path: &Path, exists: impl Fn(&Path) -> bool) -> bool {
    let lower = exe_path.to_string_lossy().to_lowercase().replace('\\', "/");
    if LAUNCHER_DIRS.iter().any(|d| lower.contains(d)) {
        return true;
    }
    exe_path
        .ancestors()
        .skip(1)
        .take(MARKER_DEPTH)
        // Mai la radice del disco: un file lì non dice nulla.
        .filter(|dir| dir.parent().is_some_and(|p| !p.as_os_str().is_empty()))
        .any(|dir| LAUNCHER_MARKERS.iter().any(|m| exists(&dir.join(m))))
}

/// Vero se l'app in primo piano va registrata come gioco:
/// - mai se l'utente l'ha bloccata (`blocked`, nomi di eseguibile);
/// - sempre Minecraft e gli eseguibili in `names` (anche in finestra);
/// - mai browser, player, chat, launcher (vedi [`resolve_game`]);
/// - per il resto solo a schermo intero o senza bordi, e solo se installata
///   da un launcher (`launcher`) o protetta da anti-cheat (percorso illeggibile).
pub fn is_game(
    p: &ProcessInfo,
    names: &BTreeMap<String, String>,
    blocked: &[String],
    covers_monitor: bool,
    launcher: impl FnOnce(&Path) -> bool,
) -> bool {
    let exe = file_name(&p.exe_path).to_lowercase();
    if !exe.is_empty() && blocked.iter().any(|b| b.eq_ignore_ascii_case(&exe)) {
        return false;
    }
    let game = resolve_game(Some(p), names);
    if game == DESKTOP {
        return false;
    }
    if game == "Minecraft" || names.keys().any(|k| k.eq_ignore_ascii_case(&exe)) {
        return true;
    }
    if !covers_monitor {
        return false;
    }
    p.exe_path.as_os_str().is_empty() || launcher(&p.exe_path)
}

/// Nome dell'eseguibile in minuscolo (chiave di `game_names`/`blocked_apps`);
/// vuoto se il percorso non si conosce.
pub fn exe_key(exe_path: &Path) -> String {
    file_name(exe_path).to_lowercase()
}

pub fn sanitize_dir(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !c.is_control() && !"<>:\"/\\|?*".contains(*c))
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return DESKTOP.to_string();
    }
    let base = trimmed.split('.').next().unwrap_or("").trim_end();
    // Un gioco non registra nelle cartelle dei progetti e dei meme.
    let ours = [crate::project::PROJECTS_DIR, crate::memes::MEMES_DIR];
    if RESERVED.iter().any(|r| r.eq_ignore_ascii_case(base))
        || ours.iter().any(|r| r.eq_ignore_ascii_case(trimmed))
    {
        format!("{trimmed}_")
    } else {
        trimmed.to_string()
    }
}

pub fn clip_path(
    root: &Path,
    game: &str,
    at: chrono::NaiveDateTime,
    container: Container,
    exists: impl Fn(&Path) -> bool,
) -> PathBuf {
    let dir = sanitize_dir(game);
    let stamp = at.format("%Y-%m-%d_%H-%M-%S");
    let folder = root.join(&dir);
    let ext = container.ext();
    let mut candidate = folder.join(format!("{dir}_{stamp}.{ext}"));
    let mut n = 2u32;
    while exists(&candidate) {
        candidate = folder.join(format!("{dir}_{stamp}_{n}.{ext}"));
        n += 1;
    }
    candidate
}

/// Vero solo per i nomi scritti da [`clip_path`]:
/// `<Gioco>/<Gioco>_AAAA-MM-GG_HH-MM-SS[_N].<formato>`. Un video messo lì da altri,
/// o una clip rinominata a mano, non lo è.
pub fn is_clip_name(path: &Path) -> bool {
    let part = |p: Option<&std::ffi::OsStr>| p.and_then(|s| s.to_str()).map(str::to_lowercase);
    let (Some(dir), Some(stem)) = (
        part(path.parent().and_then(Path::file_name)),
        part(path.file_stem()),
    ) else {
        return false;
    };
    let Some(rest) = stem.strip_prefix(&dir).and_then(|r| r.strip_prefix('_')) else {
        return false;
    };
    const LEN: usize = 19; // AAAA-MM-GG_HH-MM-SS
    let (Some(stamp), Some(tail)) = (rest.get(..LEN), rest.get(LEN..)) else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%d_%H-%M-%S").is_ok()
        && (tail.is_empty() || tail.strip_prefix('_').is_some_and(digits))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn info(exe: &str, product: Option<&str>, title: &str) -> ProcessInfo {
        ProcessInfo {
            exe_path: PathBuf::from(exe),
            product_name: product.map(String::from),
            window_title: title.into(),
        }
    }

    #[test]
    fn only_our_names_are_clip_names() {
        let at = NaiveDate::from_ymd_opt(2026, 12, 2)
            .unwrap()
            .and_hms_opt(19, 1, 5)
            .unwrap();
        let first = clip_path(
            Path::new("/c"),
            "Rainbow: Six_Siege",
            at,
            Container::Mp4,
            |_| false,
        );
        assert!(is_clip_name(&first), "{}", first.display());
        let second = clip_path(Path::new("/c"), "R6", at, Container::Mp4, |p| {
            !p.to_string_lossy().contains("_2.mp4")
        });
        assert!(is_clip_name(&second), "{}", second.display());
        assert!(is_clip_name(Path::new("/c/r6/R6_2026-12-02_19-01-05.MP4")));
        for n in [
            "/v/Vacanze/IMG_001.mp4",
            "/v/Vacanze/VID_2026-12-02_19-01-05.mp4",
            "/c/R6/ace clutch.mp4",
            "/c/R6/R6_2026-12-02_19-01-05 ace.mp4",
            "/c/R6/R6_2026-12-02_19-01-05 2.mp4",
            "/c/R6/R6_2026-12-02_19-01-05_x.mp4",
            "/c/R6/ace R6_2026-12-02_19-01-05.mp4",
            "/c/R6/R6_2026-99-02_19-01-05.mp4",
            "/c/R6/R6_è.mp4",
            "x.mp4",
        ] {
            assert!(!is_clip_name(Path::new(n)), "{n}");
        }
    }

    #[test]
    fn user_map_wins() {
        let mut m = BTreeMap::new();
        m.insert("Game.EXE".to_string(), "Mio Gioco".to_string());
        let p = info(r"C:\Giochi\GAME.exe", Some("Altro"), "t");
        assert_eq!(resolve_game(Some(&p), &m), "Mio Gioco");
    }

    #[test]
    fn minecraft_java_by_title() {
        let p = info(r"C:\Java\bin\javaw.exe", Some("Java"), "Minecraft 1.21");
        assert_eq!(resolve_game(Some(&p), &BTreeMap::new()), "Minecraft");
        // Linux: `java` con product_name dal riconoscimento (Prism).
        let l = info("/usr/lib/jvm/bin/java", Some("Minecraft"), "");
        assert_eq!(resolve_game(Some(&l), &BTreeMap::new()), "Minecraft");
        assert!(is_game(&l, &BTreeMap::new(), &[], false, |_| false));
        let q = info(r"C:\Java\bin\javaw.exe", None, "Altro");
        assert_eq!(resolve_game(Some(&q), &BTreeMap::new()), "javaw");
    }

    #[test]
    fn browser_is_desktop() {
        let p = info(
            r"C:\Program Files\Google\Chrome\chrome.exe",
            Some("Chrome"),
            "x",
        );
        assert_eq!(resolve_game(Some(&p), &BTreeMap::new()), DESKTOP);
        assert_eq!(resolve_game(None, &BTreeMap::new()), DESKTOP);
    }

    #[test]
    fn video_apps_are_not_games() {
        let m = BTreeMap::new();
        for exe in [
            r"C:\Users\a\AppData\Local\Programs\Opera GX\opera.exe",
            r"C:\Program Files\BraveSoftware\brave.exe",
            r"C:\Program Files\VideoLAN\VLC\vlc.exe",
            r"C:\Program Files\MPC-HC\mpc-hc64.exe",
            r"C:\Program Files\DAUM\PotPlayer\PotPlayerMini64.exe",
            r"C:\Program Files\mpv\mpv.exe",
        ] {
            assert_eq!(
                resolve_game(Some(&info(exe, None, "x")), &m),
                DESKTOP,
                "{exe}"
            );
        }
        // Browser sconosciuti riconosciuti dal nome del prodotto.
        let p = info(r"C:\x\nuovo.exe", Some("Pippo Browser"), "x");
        assert_eq!(resolve_game(Some(&p), &m), DESKTOP);
        let p = info(r"C:\x\player.exe", Some("Super Media Player"), "x");
        assert_eq!(resolve_game(Some(&p), &m), DESKTOP);
        // Un gioco resta un gioco.
        let p = info(r"C:\Games\RainbowSix.exe", Some("Rainbow Six Siege"), "x");
        assert_eq!(resolve_game(Some(&p), &m), "Rainbow Six Siege");
    }

    #[test]
    fn product_name_fallback() {
        let p = info(r"C:\g\x.exe", Some("Cool Game"), "t");
        assert_eq!(resolve_game(Some(&p), &BTreeMap::new()), "Cool Game");
        let e = info(r"C:\g\x.exe", Some("  "), "t");
        assert_eq!(resolve_game(Some(&e), &BTreeMap::new()), "x");
    }

    #[test]
    fn engine_product_name_ignored() {
        let m = BTreeMap::new();
        // Fortnite dichiara "Unreal Engine": si prende la cartella del gioco.
        let p = info(
            r"C:\Program Files\Epic Games\Fortnite\FortniteGame\Binaries\Win64\FortniteClient-Win64-Shipping.exe",
            Some("Unreal Engine"),
            "Fortnite",
        );
        assert_eq!(resolve_game(Some(&p), &m), "Fortnite");
        // L'elenco di Discord vale prima di tutto il resto (tranne l'utente).
        assert_eq!(
            resolve_game_with(Some(&p), &m, |_| Some("Fortnite!".into())),
            "Fortnite!"
        );
        let mut u = BTreeMap::new();
        u.insert("fortniteclient-win64-shipping.exe".into(), "Mio".into());
        assert_eq!(
            resolve_game_with(Some(&p), &u, |_| Some("Fortnite!".into())),
            "Mio"
        );
        // Fuori dalla struttura Unreal: nome exe senza suffisso.
        let q = info(
            r"D:\x\Gioco-Win64-Shipping.exe",
            Some("Unreal Engine 5"),
            "t",
        );
        assert_eq!(resolve_game(Some(&q), &m), "Gioco");
        let r = info(r"D:\x\Gioco.exe", Some("Unity"), "t");
        assert_eq!(resolve_game(Some(&r), &m), "Gioco");
        // Gioco Unreal direttamente in common: niente "common".
        let s = info(
            r"C:\steamapps\common\Proj\Binaries\Win64\Proj-Win64-Shipping.exe",
            Some("UE4"),
            "t",
        );
        assert_eq!(resolve_game(Some(&s), &m), "Proj");
        // Un elenco senza voce lascia il nome prodotto.
        let t = info(r"C:\g\x.exe", Some("Cool Game"), "t");
        assert_eq!(resolve_game_with(Some(&t), &m, |_| None), "Cool Game");
    }

    #[test]
    fn exe_stem_fallback() {
        let p = info("/home/u/Hades.exe", None, "t");
        assert_eq!(resolve_game(Some(&p), &BTreeMap::new()), "Hades");
    }

    #[test]
    fn windows_system_process_is_desktop() {
        let p = info(
            "C:/Windows/ApplicationFrameHost.exe",
            Some("Microsoft® Windows® Operating System"),
            "Impostazioni",
        );
        assert_eq!(resolve_game(Some(&p), &BTreeMap::new()), DESKTOP);
    }

    #[test]
    fn protected_process_uses_window_title() {
        // Processo protetto (es. BattlEye): niente percorso, solo il titolo.
        let p = info("", None, "Rainbow Six Siege");
        assert_eq!(
            resolve_game(Some(&p), &BTreeMap::new()),
            "Rainbow Six Siege"
        );
        let q = info("", None, "Gioco: \"Edizione\"?");
        assert_eq!(resolve_game(Some(&q), &BTreeMap::new()), "Gioco Edizione");
        let r = info("", None, "  ");
        assert_eq!(resolve_game(Some(&r), &BTreeMap::new()), DESKTOP);
        let long = info("", None, &"x".repeat(200));
        assert_eq!(
            resolve_game(Some(&long), &BTreeMap::new()).chars().count(),
            64
        );
    }

    #[test]
    fn sanitize_invalid_chars() {
        assert_eq!(sanitize_dir("Half-Life: Alyx?"), "Half-Life Alyx");
        assert_eq!(sanitize_dir("a  <b>  c"), "a b c");
    }

    #[test]
    fn sanitize_reserved() {
        assert_eq!(sanitize_dir("CON"), "CON_");
        assert_eq!(sanitize_dir("lpt1"), "lpt1_");
        assert_eq!(sanitize_dir("Console"), "Console");
        assert_eq!(sanitize_dir("meme"), "meme_");
        assert_eq!(sanitize_dir("Progetti"), "Progetti_");
        assert_eq!(sanitize_dir("Meme Run"), "Meme Run");
    }

    #[test]
    fn sanitize_trailing_dot_space() {
        assert_eq!(sanitize_dir("Game. . "), "Game");
    }

    #[test]
    fn sanitize_empty() {
        assert_eq!(sanitize_dir(""), "Desktop");
        assert_eq!(sanitize_dir("???"), "Desktop");
        assert_eq!(sanitize_dir(" . "), "Desktop");
    }

    fn at() -> chrono::NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 2)
            .unwrap()
            .and_hms_opt(12, 41, 3)
            .unwrap()
    }

    #[test]
    fn clip_path_format() {
        let root = Path::new("root");
        let p = clip_path(root, "Overwatch 2", at(), Container::Mp4, |_| false);
        assert_eq!(
            p,
            root.join("Overwatch 2")
                .join("Overwatch 2_2026-12-02_12-41-03.mp4")
        );
    }

    #[test]
    fn clip_path_collision() {
        let root = Path::new("root");
        let base = root.join("G").join("G_2026-12-02_12-41-03.mp4");
        let b2 = base.clone();
        let p = clip_path(root, "G", at(), Container::Mp4, |x| x == b2);
        assert_eq!(p, root.join("G").join("G_2026-12-02_12-41-03_2.mp4"));
        let two = root.join("G").join("G_2026-12-02_12-41-03_2.mp4");
        let p = clip_path(root, "G", at(), Container::Mp4, |x| x == base || x == two);
        assert_eq!(p, root.join("G").join("G_2026-12-02_12-41-03_3.mp4"));
    }

    fn no_files(_: &Path) -> bool {
        false
    }

    #[test]
    fn launcher_paths_are_games() {
        for exe in [
            r"D:\SteamLibrary\steamapps\common\Apex Legends\r5apex.exe",
            r"C:\Program Files\Epic Games\Fortnite\FortniteGame\Binaries\Win64\x.exe",
            r"C:\Program Files (x86)\Ubisoft\Ubisoft Game Launcher\games\Tom Clancy's Rainbow Six Siege\RainbowSix.exe",
            r"C:\Riot Games\VALORANT\live\VALORANT.exe",
            r"C:\XboxGames\Forza\Content\forza.exe",
            r"C:\Program Files\EA Games\FC 25\FC25.exe",
        ] {
            assert!(from_launcher(Path::new(exe), no_files), "{exe}");
        }
        assert!(!from_launcher(
            Path::new(r"C:\Program Files\TeamSpeak\TeamSpeak.exe"),
            no_files
        ));
    }

    #[test]
    fn launcher_markers_near_exe() {
        // Battle.net: `.build.info` nella cartella del gioco, sopra `_retail_`.
        let exe = Path::new("/pf/Overwatch/_retail_/Overwatch.exe");
        assert!(from_launcher(exe, |p| p == Path::new("/pf/Overwatch/.build.info")));
        assert!(from_launcher(exe, |p| p
            == Path::new("/pf/Overwatch/_retail_/steam_api64.dll")));
        // Troppo in alto o nella radice: non conta.
        assert!(!from_launcher(exe, |p| p == Path::new("/.egstore")));
        assert!(!from_launcher(Path::new("/a/b/c/d/e/x.exe"), |p| p
            == Path::new("/a/.egstore")));
    }

    #[test]
    fn only_games_are_recorded() {
        let names = BTreeMap::from([(
            "rainbowsix.exe".to_string(),
            "Rainbow Six Siege".to_string(),
        )]);
        let none: Vec<String> = Vec::new();
        let steam = info(r"D:\steamapps\common\Game\game.exe", Some("Game"), "Game");
        assert!(is_game(&steam, &names, &none, true, |p| from_launcher(
            p, no_files
        )));
        // In finestra no, anche se da Steam.
        assert!(!is_game(&steam, &names, &none, false, |p| from_launcher(
            p, no_files
        )));
        // Stream di un amico a schermo intero in TeamSpeak: no.
        let ts = info(
            r"C:\Program Files\TeamSpeak\TeamSpeak.exe",
            Some("TeamSpeak"),
            "x",
        );
        assert!(!is_game(&ts, &names, &none, true, |_| true));
        // App sconosciuta a schermo intero, fuori dai launcher: no.
        let app = info(r"C:\Programmi\App\app.exe", Some("App"), "x");
        assert!(!is_game(&app, &names, &none, true, |p| from_launcher(
            p, no_files
        )));
        // Giochi aggiunti a mano e Minecraft: sì, anche in finestra.
        let r6 = info(r"C:\x\RainbowSix.exe", None, "Rainbow Six");
        assert!(is_game(&r6, &names, &none, false, |_| false));
        let mc = info(r"C:\Java\bin\javaw.exe", Some("Java"), "Minecraft 1.21.4");
        assert!(is_game(&mc, &names, &none, false, |_| false));
        // Processo protetto (anti-cheat), percorso illeggibile: sì se copre lo schermo.
        let prot = info("", None, "Gioco");
        assert!(is_game(&prot, &names, &none, true, |_| false));
        assert!(!is_game(&prot, &names, &none, false, |_| false));
    }

    #[test]
    fn user_lists_win() {
        let mut names = BTreeMap::new();
        let app = info(r"C:\Programmi\App\app.exe", Some("App"), "x");
        names.insert("APP.exe".into(), "App".into());
        assert!(is_game(&app, &names, &[], false, |_| false));
        // Bloccata: mai, nemmeno se è un gioco noto.
        let r6 = info(r"C:\x\RainbowSix.exe", None, "Rainbow Six");
        assert!(!is_game(
            &r6,
            &names,
            &["rainbowsix.exe".into()],
            true,
            |_| true
        ));
        assert_eq!(exe_key(Path::new(r"C:\x\RainbowSix.exe")), "rainbowsix.exe");
    }
}
