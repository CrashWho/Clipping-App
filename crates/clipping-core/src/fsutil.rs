//! Utilità per i file.

use std::fs::File;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};

/// Scrive `data` in `path` passando da un file temporaneo accanto
/// (`<nome>.tmp`) e rinominandolo: chi legge vede il file vecchio o quello
/// nuovo, mai uno a metà (es. crash o disco pieno durante la scrittura).
pub fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = tmp_of(path);
    // Su disco prima della rinomina: dopo un blackout c'è il file vecchio o
    // quello nuovo intero.
    let written = std::fs::File::create(&tmp).and_then(|mut f| {
        f.write_all(data)?;
        f.sync_all()
    });
    if let Err(e) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    std::fs::rename(&tmp, path)
}

/// `<percorso>.tmp`.
pub fn tmp_of(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".tmp");
    PathBuf::from(s)
}

/// Copia `src` in `dir` col suo nome. Un file uguale già presente si riusa;
/// con lo stesso nome ma diverso si aggiunge " (2)", " (3)"… Una copia
/// interrotta non lascia un file a metà.
pub fn copy_into(src: &Path, dir: &Path) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let stem = src.file_stem().unwrap_or_default().to_string_lossy();
    let ext = src.extension().unwrap_or_default().to_string_lossy();
    for n in 1..1000 {
        let dest = dir.join(if n == 1 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem} ({n}).{ext}")
        });
        if dest.exists() {
            if dest.is_file() && same_content(src, &dest)? {
                return Ok(dest);
            }
            continue;
        }
        let tmp = tmp_of(&dest);
        let done = std::fs::copy(src, &tmp).and_then(|_| std::fs::rename(&tmp, &dest));
        if let Err(e) = done {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        return Ok(dest);
    }
    Err(io::Error::other("troppe copie con lo stesso nome"))
}

/// Confronto a pezzi: un video non finisce tutto in memoria.
fn same_content(a: &Path, b: &Path) -> io::Result<bool> {
    let (a, b) = (File::open(a)?, File::open(b)?);
    let mut left = a.metadata()?.len();
    if left != b.metadata()?.len() {
        return Ok(false);
    }
    let (mut a, mut b) = (BufReader::new(a), BufReader::new(b));
    let (mut x, mut y) = ([0u8; 16 * 1024], [0u8; 16 * 1024]);
    while left > 0 {
        let n = left.min(x.len() as u64) as usize;
        a.read_exact(&mut x[..n])?;
        b.read_exact(&mut y[..n])?;
        if x[..n] != y[..n] {
            return Ok(false);
        }
        left -= n as u64;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_and_replaces_without_leftovers() {
        let d = std::env::temp_dir().join(format!("clipping-fsutil-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let p = d.join("sub/config.toml");
        write_atomic(&p, b"uno").unwrap();
        write_atomic(&p, b"due").unwrap();
        assert_eq!(std::fs::read(&p).unwrap(), b"due");
        assert!(!tmp_of(&p).exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
