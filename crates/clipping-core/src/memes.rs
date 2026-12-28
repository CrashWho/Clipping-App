//! Raccolta dei meme: una cartella accanto a quelle dei giochi, uguale per
//! tutti i progetti. I file si copiano dentro, così l'originale si può
//! cancellare.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Nome della cartella, dentro quella delle clip.
pub const MEMES_DIR: &str = "Meme";

pub fn memes_dir(root: &Path) -> PathBuf {
    root.join(MEMES_DIR)
}

/// File della raccolta che passano `keep`, in ordine alfabetico. Cartella
/// assente = raccolta vuota.
pub fn list(dir: &Path, keep: impl Fn(&Path) -> bool) -> io::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut v: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && keep(p))
        .collect();
    v.sort_by_cached_key(|p| title(p).to_lowercase());
    Ok(v)
}

/// Nome da mostrare: quello del file, senza estensione.
pub fn title(path: &Path) -> String {
    path.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

/// Nome di file per un titolo preso da internet.
pub fn file_name(title: &str, ext: &str) -> String {
    let short: String = title.chars().take(60).collect();
    // Una lettera davanti: `sanitize_dir` ha un nome suo per i titoli vuoti.
    let safe = crate::naming::sanitize_dir(&format!("x{short}"));
    let safe = safe[1..].trim();
    let safe = if safe.is_empty() { "Senza nome" } else { safe };
    // Di nuovo, senza la lettera: "CON" su Windows non è un nome valido.
    format!("{}.{ext}", crate::naming::sanitize_dir(safe))
}

/// Copia `src` nella raccolta (vedi [`crate::fsutil::copy_into`]).
pub fn add(src: &Path, dir: &Path) -> io::Result<PathBuf> {
    if src.parent() == Some(dir) {
        return Ok(src.to_path_buf());
    }
    // Una alla volta: due file con lo stesso nome non si coprono.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    crate::fsutil::copy_into(src, dir)
}

/// Verde del telo in un'immagine BGRA: il colore medio dei bordi (sopra e ai
/// lati, il soggetto spesso tocca il fondo) se almeno il 60% è verde pieno.
pub fn green_screen(bgra: &[u8], w: u32, h: u32) -> Option<[u8; 3]> {
    let (w, h) = (w as usize, h as usize);
    if w < 2 || h < 2 || bgra.len() < w * h * 4 {
        return None;
    }
    let top = (0..w).map(|x| (x, 0));
    let sides = (0..h).flat_map(|y| [(0, y), (w - 1, y)]);
    let (mut all, mut green) = (0u32, 0u32);
    let mut sum = [0u32; 3];
    for (x, y) in top.chain(sides) {
        let p = &bgra[(y * w + x) * 4..][..4];
        let (r, g, b) = (u32::from(p[2]), u32::from(p[1]), u32::from(p[0]));
        all += 1;
        // Verde da telo: acceso e ben sopra rosso e blu (un prato non lo è).
        if p[3] > 200 && g >= 100 && g * 10 > r * 17 && g * 10 > b * 15 {
            green += 1;
            sum = [sum[0] + r, sum[1] + g, sum[2] + b];
        }
    }
    (green * 10 >= all * 6).then(|| sum.map(|s| (s / green) as u8))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("clipping-memes-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn adds_reuses_and_renames() {
        let d = dir("add");
        let memes = memes_dir(&d);
        assert!(list(&memes, |_| true).unwrap().is_empty());
        let (a, b) = (d.join("gatto.gif"), d.join("sub/gatto.gif"));
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(&a, b"uno").unwrap();
        std::fs::write(&b, b"due").unwrap();
        let first = add(&a, &memes).unwrap();
        assert_eq!(first, memes.join("gatto.gif"));
        assert_eq!(add(&a, &memes).unwrap(), first);
        assert_eq!(add(&first, &memes).unwrap(), first);
        assert_eq!(add(&b, &memes).unwrap(), memes.join("gatto (2).gif"));
        assert_eq!(add(&b, &memes).unwrap(), memes.join("gatto (2).gif"));
        std::fs::write(memes.join("appunti.txt"), b"x").unwrap();
        let gifs = |p: &Path| p.extension().is_some_and(|e| e == "gif");
        assert_eq!(list(&memes, gifs).unwrap().len(), 2);
        assert_eq!(title(&first), "gatto");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn names_files_from_titles() {
        assert_eq!(
            file_name("Boom: \"grande\" / 2", "mp3"),
            "Boom grande 2.mp3"
        );
        assert_eq!(file_name("???", "png"), "Senza nome.png");
        assert_eq!(file_name("con", "png"), "con_.png");
        assert_eq!(file_name("..", "png"), "Senza nome.png");
        assert_eq!(file_name(&"è".repeat(200), "gif").chars().count(), 64);
    }

    /// Immagine 20×10 dal colore di ogni punto (RGB).
    fn image(px: impl Fn(usize, usize) -> [u8; 3]) -> Vec<u8> {
        (0..10)
            .flat_map(|y| (0..20).map(move |x| (x, y)))
            .flat_map(|(x, y)| {
                let [r, g, b] = px(x, y);
                [b, g, r, 255]
            })
            .collect()
    }

    #[test]
    fn finds_green_screen_only() {
        let key = [0, 177, 64];
        // Soggetto rosso al centro e fino al bordo sotto.
        let img = image(|x, y| {
            if (6..14).contains(&x) && y > 2 {
                [200, 30, 30]
            } else {
                key
            }
        });
        assert_eq!(green_screen(&img, 20, 10), Some(key));
        let grass = image(|_, _| [95, 140, 60]);
        assert_eq!(green_screen(&grass, 20, 10), None);
        let sky = image(|_, y| if y < 5 { [80, 140, 230] } else { key });
        assert_eq!(green_screen(&sky, 20, 10), None);
        assert_eq!(green_screen(&[], 0, 0), None);
    }
}
