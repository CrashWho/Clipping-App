//! Utilità per i file.

use std::io::{self, Write};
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
