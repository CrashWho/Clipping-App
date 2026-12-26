//! Icona del gioco su Linux, salvata come PNG per la libreria (come
//! `game_icon` su Windows). Fonti, in ordine:
//! 1. il `.exe` Windows (Proton/Wine): icona dalle risorse PE;
//! 2. Steam: `steam_icon_<appid>` del tema icone (scorciatoie Steam);
//! 3. file `.desktop` che lancia l'eseguibile: la sua `Icon=`;
//! 4. Steam: icona piccola in `appcache/librarycache`.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use super::app::xdg;

/// Lato massimo del PNG salvato.
const SIZE: u32 = 128;
/// Risorse PE oltre questa misura non si leggono.
const MAX_RSRC: u32 = 64 << 20;

/// Salva in `out` l'icona del gioco `exe` (percorso come in `ProcessInfo`,
/// anche `Z:/...` di Wine). Non fa nulla se c'è già.
pub fn save_game_icon(exe: &Path, out: &Path) -> Result<()> {
    if out.exists() {
        return Ok(());
    }
    let img = find(exe).context("nessuna icona trovata")?;
    let img = if img.width() > SIZE || img.height() > SIZE {
        img.resize(SIZE, SIZE, image::imageops::FilterType::Lanczos3)
    } else {
        img
    };
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = out.with_extension("png.tmp");
    img.to_rgba8()
        .save_with_format(&tmp, image::ImageFormat::Png)
        .context("scrittura icona")?;
    std::fs::rename(&tmp, out).context("rinomina icona")?;
    Ok(())
}

fn find(exe: &Path) -> Option<image::DynamicImage> {
    let real = unix_path(exe);
    let is_exe = exe
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    if is_exe
        && let Some(p) = &real
        && let Ok(img) = pe_icon(p)
    {
        return Some(img);
    }
    let appid = real.as_deref().and_then(steam_appid);
    if let Some(id) = &appid
        && let Some(img) = theme_icon(&format!("steam_icon_{id}"))
    {
        return Some(img);
    }
    if let Some(img) = desktop_icon(exe) {
        return Some(img);
    }
    appid.and_then(|id| steam_library_icon(&id))
}

/// Percorso Linux di un eseguibile: `Z:/...` di Wine è la radice, gli altri
/// dischi stanno nel prefisso del processo (`WINEPREFIX`, Proton).
fn unix_path(exe: &Path) -> Option<PathBuf> {
    let s = exe.to_string_lossy().replace('\\', "/");
    let b = s.as_bytes();
    if b.len() >= 3 && b[1] == b':' && b[2] == b'/' {
        let drive = (b[0] as char).to_ascii_lowercase();
        let rest = &s[3..];
        if drive == 'z' {
            return Some(PathBuf::from("/").join(rest));
        }
        let prefix = wine_prefix(exe)?;
        return Some(prefix.join(format!("drive_{drive}")).join(rest));
    }
    exe.is_absolute().then(|| exe.to_path_buf())
}

/// Prefisso Wine del processo che esegue `exe` (cercato in `/proc`).
fn wine_prefix(exe: &Path) -> Option<PathBuf> {
    let name = exe.file_name()?.to_string_lossy().to_lowercase();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let pid = entry.file_name();
        if !pid.to_string_lossy().bytes().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Ok(cmd) = std::fs::read(entry.path().join("cmdline")) else {
            continue;
        };
        if !String::from_utf8_lossy(&cmd).to_lowercase().contains(&name) {
            continue;
        }
        let Ok(env) = std::fs::read(entry.path().join("environ")) else {
            continue;
        };
        let var = |k: &str| {
            env.split(|c| *c == 0).find_map(|kv| {
                let kv = String::from_utf8_lossy(kv);
                kv.strip_prefix(k)?
                    .strip_prefix('=')
                    .map(|v| PathBuf::from(v.to_string()))
            })
        };
        if let Some(p) = var("WINEPREFIX") {
            return Some(p);
        }
        if let Some(p) = var("STEAM_COMPAT_DATA_PATH") {
            return Some(p.join("pfx"));
        }
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".wine"))
}

// --- Risorse PE ---------------------------------------------------------

const RT_ICON: u32 = 3;
const RT_GROUP_ICON: u32 = 14;

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}

/// Icona principale di un `.exe`: il gruppo di icone, la più grande.
fn pe_icon(path: &Path) -> Result<image::DynamicImage> {
    let mut f = File::open(path).with_context(|| format!("apertura {}", path.display()))?;
    let mut head = vec![0u8; 4096];
    let n = f.read(&mut head)?;
    head.truncate(n);
    if head.get(..2) != Some(b"MZ") {
        bail!("non è un eseguibile Windows");
    }
    let pe = u32_at(&head, 0x3c).context("intestazione")? as usize;
    if head.get(pe..pe + 4) != Some(b"PE\0\0") {
        bail!("intestazione PE mancante");
    }
    let sections = u16_at(&head, pe + 6).context("intestazione")? as usize;
    let opt_size = u16_at(&head, pe + 20).context("intestazione")? as usize;
    let opt = pe + 24;
    let dirs = match u16_at(&head, opt).context("intestazione")? {
        0x10b => opt + 96,
        0x20b => opt + 112,
        m => bail!("formato PE sconosciuto {m:#x}"),
    };
    let rsrc_rva = u32_at(&head, dirs + 16).context("intestazione")?;
    if rsrc_rva == 0 {
        bail!("nessuna risorsa");
    }
    // Sezione che contiene le risorse.
    let table = opt + opt_size;
    let (va, raw_off, raw_len) = (0..sections)
        .filter_map(|i| {
            let s = table + i * 40;
            let vsize = u32_at(&head, s + 8)?;
            let va = u32_at(&head, s + 12)?;
            let raw_len = u32_at(&head, s + 16)?;
            let raw_off = u32_at(&head, s + 20)?;
            (rsrc_rva >= va && rsrc_rva < va + vsize.max(raw_len)).then_some((va, raw_off, raw_len))
        })
        .next()
        .context("sezione risorse")?;
    if raw_len > MAX_RSRC {
        bail!("risorse troppo grandi");
    }
    let mut sec = vec![0u8; raw_len as usize];
    f.seek(SeekFrom::Start(raw_off as u64))?;
    f.read_exact(&mut sec)?;
    let base = (rsrc_rva - va) as usize;
    let rsrc = Rsrc {
        sec: &sec,
        base,
        va,
    };

    let group = rsrc
        .first_data(RT_GROUP_ICON, None)
        .context("nessun gruppo di icone")?;
    let count = u16_at(group, 4).context("gruppo")? as usize;
    let best = (0..count)
        .filter_map(|i| {
            let e = 6 + i * 14;
            let w = *group.get(e)? as u32;
            let bits = u16_at(group, e + 6)?;
            let id = u16_at(group, e + 12)?;
            Some((if w == 0 { 256 } else { w }, bits, id, e))
        })
        .max_by_key(|(w, bits, _, _)| (*w, *bits))
        .context("gruppo vuoto")?;
    let data = rsrc
        .first_data(RT_ICON, Some(best.2 as u32))
        .context("icona del gruppo mancante")?;
    // File .ico con una sola immagine: lo decodifica `image` (PNG o BMP).
    let e = best.3;
    let mut ico = Vec::with_capacity(22 + data.len());
    ico.extend_from_slice(&[0, 0, 1, 0, 1, 0]);
    ico.extend_from_slice(group.get(e..e + 8).context("gruppo")?);
    ico.extend_from_slice(&(data.len() as u32).to_le_bytes());
    ico.extend_from_slice(&22u32.to_le_bytes());
    ico.extend_from_slice(data);
    image::load_from_memory_with_format(&ico, image::ImageFormat::Ico).context("decodifica icona")
}

struct Rsrc<'a> {
    sec: &'a [u8],
    /// Inizio della directory delle risorse nella sezione.
    base: usize,
    /// Indirizzo virtuale della sezione.
    va: u32,
}

impl<'a> Rsrc<'a> {
    /// Voci di una directory: (nome/id, offset, è sottodirectory).
    fn entries(&self, dir: usize) -> Vec<(u32, usize, bool)> {
        let at = self.base + dir;
        let named = u16_at(self.sec, at + 12).unwrap_or(0) as usize;
        let ids = u16_at(self.sec, at + 14).unwrap_or(0) as usize;
        (0..(named + ids).min(4096))
            .filter_map(|i| {
                let e = at + 16 + i * 8;
                let name = u32_at(self.sec, e)?;
                let off = u32_at(self.sec, e + 4)?;
                Some((name, (off & 0x7fff_ffff) as usize, off & 0x8000_0000 != 0))
            })
            .collect()
    }

    /// Dati della prima risorsa di tipo `kind` (con id `id`, se dato),
    /// prima lingua.
    fn first_data(&self, kind: u32, id: Option<u32>) -> Option<&'a [u8]> {
        let (_, types, _) = self
            .entries(0)
            .into_iter()
            .find(|(n, _, d)| *n == kind && *d)?;
        let (_, names, _) = self
            .entries(types)
            .into_iter()
            .find(|(n, _, d)| *d && id.is_none_or(|id| *n == id))?;
        let (_, leaf, _) = self.entries(names).into_iter().find(|(_, _, d)| !*d)?;
        let at = self.base + leaf;
        let rva = u32_at(self.sec, at)?;
        let size = u32_at(self.sec, at + 4)? as usize;
        let start = rva.checked_sub(self.va)? as usize;
        self.sec.get(start..start.checked_add(size)?)
    }
}

// --- Steam --------------------------------------------------------------

fn steam_roots() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    [
        xdg("XDG_DATA_HOME", ".local/share").join("Steam"),
        home.join(".steam/steam"),
        home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"),
    ]
    .into_iter()
    .filter(|p| p.is_dir())
    .collect()
}

/// App id Steam dal percorso `.../steamapps/common/<cartella>/...`, letto
/// dall'`appmanifest_<id>.acf` con quella `installdir`.
fn steam_appid(exe: &Path) -> Option<String> {
    let mut parts = exe.components().map(|c| c.as_os_str().to_string_lossy());
    let mut steamapps = PathBuf::from("/");
    loop {
        let c = parts.next()?;
        steamapps.push(c.as_ref());
        if c.eq_ignore_ascii_case("steamapps") {
            break;
        }
    }
    if !parts.next()?.eq_ignore_ascii_case("common") {
        return None;
    }
    let dir = parts.next()?.to_string();
    for entry in std::fs::read_dir(&steamapps).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name
            .strip_prefix("appmanifest_")
            .and_then(|n| n.strip_suffix(".acf"))
        else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        if acf_value(&text, "installdir").is_some_and(|d| d.eq_ignore_ascii_case(&dir)) {
            return Some(id.to_string());
        }
    }
    None
}

/// Valore di una chiave in un file `.acf` (`"chiave"  "valore"`).
fn acf_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|l| {
        let mut q = l.split('"').skip(1).step_by(2);
        (q.next()?.eq_ignore_ascii_case(key))
            .then(|| q.next())
            .flatten()
    })
}

/// Icona piccola della libreria di Steam (`<id>/<hash>.jpg` o `<id>_icon.jpg`).
fn steam_library_icon(id: &str) -> Option<image::DynamicImage> {
    for root in steam_roots() {
        let cache = root.join("appcache/librarycache");
        let old = cache.join(format!("{id}_icon.jpg"));
        if let Ok(img) = image::open(&old) {
            return Some(img);
        }
        let Ok(dir) = std::fs::read_dir(cache.join(id)) else {
            continue;
        };
        for f in dir.flatten() {
            let p = f.path();
            let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned());
            if p.extension().is_some_and(|e| e == "jpg")
                && stem.is_some_and(|s| s.len() == 40 && s.bytes().all(|c| c.is_ascii_hexdigit()))
                && let Ok(img) = image::open(&p)
            {
                return Some(img);
            }
        }
    }
    None
}

// --- Tema icone e file .desktop -----------------------------------------

/// Cartelle dati XDG (utente prima), più le esportazioni Flatpak.
fn data_dirs() -> Vec<PathBuf> {
    let mut v = vec![xdg("XDG_DATA_HOME", ".local/share")];
    let sys = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    v.extend(sys.split(':').filter(|s| !s.is_empty()).map(PathBuf::from));
    v.push(xdg("XDG_DATA_HOME", ".local/share").join("flatpak/exports/share"));
    v.push(PathBuf::from("/var/lib/flatpak/exports/share"));
    v.dedup();
    v
}

/// Icona `name` del tema (PNG, la più grande fino a 256), o un percorso.
fn theme_icon(name: &str) -> Option<image::DynamicImage> {
    if name.starts_with('/') {
        return image::open(name).ok();
    }
    const SIZES: [&str; 9] = [
        "256x256", "512x512", "192x192", "128x128", "96x96", "64x64", "48x48", "32x32", "scalable",
    ];
    let mut bases: Vec<PathBuf> = Vec::new();
    if let Some(h) = std::env::var_os("HOME") {
        bases.push(PathBuf::from(h).join(".icons"));
    }
    bases.extend(data_dirs().into_iter().map(|d| d.join("icons")));
    for size in SIZES {
        for base in &bases {
            let p = base
                .join("hicolor")
                .join(size)
                .join("apps")
                .join(format!("{name}.png"));
            if let Ok(img) = image::open(&p) {
                return Some(img);
            }
        }
    }
    data_dirs()
        .into_iter()
        .map(|d| d.join("pixmaps").join(format!("{name}.png")))
        .chain(std::iter::once(PathBuf::from(format!(
            "/usr/share/pixmaps/{name}.png"
        ))))
        .find_map(|p| image::open(p).ok())
}

/// `Icon=` del primo `.desktop` che lancia `exe` (per nome di eseguibile
/// nell'`Exec=`/`TryExec=` o per `StartupWMClass`).
fn desktop_icon(exe: &Path) -> Option<image::DynamicImage> {
    let base = exe.file_name()?.to_string_lossy().to_lowercase();
    let stem = exe.file_stem()?.to_string_lossy().to_lowercase();
    if stem.len() < 3 {
        return None;
    }
    for dir in data_dirs() {
        let Ok(rd) = std::fs::read_dir(dir.join("applications")) else {
            continue;
        };
        for f in rd.flatten() {
            let p = f.path();
            if p.extension().is_none_or(|e| e != "desktop") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&p) else {
                continue;
            };
            if let Some(icon) = desktop_match(&text, &base, &stem)
                && let Some(img) = theme_icon(icon)
            {
                return Some(img);
            }
        }
    }
    None
}

/// `Icon=` della sezione principale se il file lancia `base`.
fn desktop_match<'a>(text: &'a str, base: &str, stem: &str) -> Option<&'a str> {
    let mut icon = None;
    let mut hit = false;
    let mut main = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            main = line == "[Desktop Entry]";
            continue;
        }
        if !main {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        match k.trim() {
            "Icon" => icon = Some(v.trim()),
            "Exec" | "TryExec" => {
                // Primo argomento che non è `env` né una variabile.
                let prog = v
                    .split_whitespace()
                    .map(|a| a.trim_matches('"'))
                    .find(|a| *a != "env" && !a.contains('='))
                    .unwrap_or("");
                let prog = prog.rsplit('/').next().unwrap_or("").to_lowercase();
                hit |= prog == base;
            }
            "StartupWMClass" => hit |= v.trim().eq_ignore_ascii_case(stem),
            _ => {}
        }
    }
    if hit {
        icon.filter(|i| !i.is_empty())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wine_z_drive_is_root() {
        assert_eq!(
            unix_path(Path::new("Z:/home/a/.steam/steamapps/common/G/G.exe")).unwrap(),
            PathBuf::from("/home/a/.steam/steamapps/common/G/G.exe")
        );
        assert_eq!(
            unix_path(Path::new("/usr/bin/x")).unwrap(),
            PathBuf::from("/usr/bin/x")
        );
    }

    #[test]
    fn acf_reads_installdir() {
        let t = "\"AppState\"\n{\n\t\"appid\"\t\t\"123\"\n\t\"installdir\"\t\t\"My Game\"\n}";
        assert_eq!(acf_value(t, "installdir"), Some("My Game"));
        assert_eq!(acf_value(t, "appid"), Some("123"));
    }

    #[test]
    fn steam_appid_from_manifest() {
        let d = std::env::temp_dir().join(format!("clipping-icon-{}", std::process::id()));
        let sa = d.join("steamapps");
        std::fs::create_dir_all(sa.join("common/My Game/bin")).unwrap();
        std::fs::write(sa.join("appmanifest_42.acf"), "\"installdir\" \"My Game\"").unwrap();
        let id = steam_appid(&sa.join("common/My Game/bin/game.x86_64"));
        let _ = std::fs::remove_dir_all(&d);
        assert_eq!(id.as_deref(), Some("42"));
    }

    #[test]
    fn desktop_entry_matches_exec_or_class() {
        let t = "[Desktop Entry]\nExec=env FOO=1 /opt/g/Game.x86_64 %U\nIcon=game\n[Desktop Action x]\nIcon=no";
        assert_eq!(desktop_match(t, "game.x86_64", "game"), Some("game"));
        let t = "[Desktop Entry]\nExec=steam steam://rungameid/42\nIcon=steam_icon_42\nStartupWMClass=Hades";
        assert_eq!(
            desktop_match(t, "hades.exe", "hades"),
            Some("steam_icon_42")
        );
        assert_eq!(desktop_match(t, "other", "other"), None);
    }

    /// Un PE minimo con un gruppo di icone e un'icona PNG 2x2.
    #[test]
    fn pe_icon_reads_group() {
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        // Sezione risorse a file 0x200, VA 0x1000.
        let va = 0x1000u32;
        let mut r = vec![0u8; 0x200];
        let dir = |r: &mut Vec<u8>, at: usize, entries: &[(u32, u32)]| {
            r[at + 14..at + 16].copy_from_slice(&(entries.len() as u16).to_le_bytes());
            for (i, (n, o)) in entries.iter().enumerate() {
                let e = at + 16 + i * 8;
                r[e..e + 4].copy_from_slice(&n.to_le_bytes());
                r[e + 4..e + 8].copy_from_slice(&o.to_le_bytes());
            }
        };
        const D: u32 = 0x8000_0000;
        dir(&mut r, 0, &[(3, D | 0x20), (14, D | 0x38)]);
        dir(&mut r, 0x20, &[(1, D | 0x50)]);
        dir(&mut r, 0x38, &[(1, D | 0x68)]);
        dir(&mut r, 0x50, &[(1033, 0x80)]);
        dir(&mut r, 0x68, &[(1033, 0x90)]);
        let mut grp = vec![0, 0, 1, 0, 1, 0, 2, 2, 0, 0, 1, 0, 32, 0];
        grp.extend_from_slice(&(png.len() as u32).to_le_bytes());
        grp.extend_from_slice(&1u16.to_le_bytes());
        let (icon_at, grp_at) = (0x100u32, 0xc0u32);
        let leaf = |r: &mut Vec<u8>, at: usize, rva: u32, size: usize| {
            r[at..at + 4].copy_from_slice(&rva.to_le_bytes());
            r[at + 4..at + 8].copy_from_slice(&(size as u32).to_le_bytes());
        };
        leaf(&mut r, 0x80, va + icon_at, png.len());
        leaf(&mut r, 0x90, va + grp_at, grp.len());
        r[grp_at as usize..grp_at as usize + grp.len()].copy_from_slice(&grp);
        r.resize(icon_at as usize, 0);
        r.extend_from_slice(&png);
        r.resize(r.len().div_ceil(0x200) * 0x200, 0);

        let mut f = vec![0u8; 0x200];
        f[0..2].copy_from_slice(b"MZ");
        f[0x3c..0x40].copy_from_slice(&0x40u32.to_le_bytes());
        f[0x40..0x44].copy_from_slice(b"PE\0\0");
        f[0x46..0x48].copy_from_slice(&1u16.to_le_bytes());
        f[0x54..0x56].copy_from_slice(&240u16.to_le_bytes());
        let opt = 0x58;
        f[opt..opt + 2].copy_from_slice(&0x20bu16.to_le_bytes());
        f[opt + 112 + 16..opt + 112 + 20].copy_from_slice(&va.to_le_bytes());
        let s = opt + 240;
        f[s..s + 5].copy_from_slice(b".rsrc");
        f[s + 8..s + 12].copy_from_slice(&(r.len() as u32).to_le_bytes());
        f[s + 12..s + 16].copy_from_slice(&va.to_le_bytes());
        f[s + 16..s + 20].copy_from_slice(&(r.len() as u32).to_le_bytes());
        f[s + 20..s + 24].copy_from_slice(&0x200u32.to_le_bytes());
        f.extend_from_slice(&r);

        let p = std::env::temp_dir().join(format!("clipping-pe-{}.exe", std::process::id()));
        std::fs::write(&p, &f).unwrap();
        let img = pe_icon(&p);
        let _ = std::fs::remove_file(&p);
        let img = img.unwrap();
        assert_eq!((img.width(), img.height()), (2, 2));
    }
}
