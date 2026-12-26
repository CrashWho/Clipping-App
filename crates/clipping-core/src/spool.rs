//! Buffer su disco: i byte dei pacchetti del ring vanno in file temporanei a
//! segmenti, in RAM restano solo i tempi e la posizione. Con 10 minuti a
//! 20 Mbps la RAM resta di pochi MB invece di ~1,5 GB.
//!
//! Ogni segmento è un file da circa [`SEGMENT_BYTES`], scritto in coda. Un
//! segmento si cancella quando nessun pacchetto lo usa più (né il ring né una
//! clip in salvataggio): lo tengono vivo gli `Arc` nei pacchetti. Su Windows
//! i file nascono "temporanei" (Windows prova a non scriverli davvero sul
//! disco finché c'è memoria libera, nella cache di sistema e non in quella
//! dell'app) e si cancellano da soli alla chiusura, anche dopo un crash.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Dimensione oltre cui si apre un segmento nuovo (~6 s a 20 Mbps).
pub const SEGMENT_BYTES: u64 = 16 * 1024 * 1024;

/// File di un segmento; cancellato quando l'ultimo pacchetto lo lascia.
#[derive(Debug)]
pub struct Segment {
    file: Option<File>,
    path: PathBuf,
}

impl Segment {
    /// Legge `len` byte da `off`.
    pub fn read(&self, off: u64, len: usize) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; len];
        let f = self
            .file
            .as_ref()
            .ok_or_else(|| io::Error::other("segmento chiuso"))?;
        read_exact_at(f, &mut buf, off)?;
        Ok(buf)
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        drop(self.file.take());
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Scrittore dei segmenti di un ring.
#[derive(Debug)]
pub struct Spool {
    dir: PathBuf,
    cur: Option<(Arc<Segment>, u64)>,
    segment_bytes: u64,
}

impl Spool {
    /// Segmenti in `dir` (creata se manca). I file rimasti da un'esecuzione
    /// precedente si cancellano.
    pub fn new(dir: &Path) -> io::Result<Spool> {
        std::fs::create_dir_all(dir)?;
        clean_dir(dir);
        Ok(Spool {
            dir: dir.to_path_buf(),
            cur: None,
            segment_bytes: SEGMENT_BYTES,
        })
    }

    #[cfg(test)]
    fn with_segment_bytes(mut self, n: u64) -> Spool {
        self.segment_bytes = n;
        self
    }

    /// Scrive `data` in coda al segmento corrente (o in uno nuovo) e ne
    /// restituisce la posizione.
    pub fn store(&mut self, data: &[u8]) -> io::Result<(Arc<Segment>, u64)> {
        let full = self
            .cur
            .as_ref()
            .is_none_or(|(_, used)| *used > 0 && used + data.len() as u64 > self.segment_bytes);
        if full {
            self.cur = Some((Arc::new(self.open_segment()?), 0));
        }
        let Some((seg, used)) = self.cur.as_mut() else {
            unreachable!()
        };
        let f = seg
            .file
            .as_ref()
            .ok_or_else(|| io::Error::other("segmento chiuso"))?;
        write_all_at(f, data, *used)?;
        let at = *used;
        *used += data.len() as u64;
        Ok((seg.clone(), at))
    }

    /// Chiude il segmento corrente (es. buffer svuotato): si cancella appena
    /// nessun pacchetto lo usa.
    pub fn reset(&mut self) {
        self.cur = None;
    }

    fn open_segment(&mut self) -> io::Result<Segment> {
        // Numeri unici nel processo: un motore riavviato non riusa il nome di
        // un segmento ancora aperto da quello vecchio.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = self
            .dir
            .join(format!("seg-{}-{id}.bin", std::process::id()));
        let mut o = OpenOptions::new();
        o.read(true).write(true).create(true).truncate(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x100;
            const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
            o.attributes(FILE_ATTRIBUTE_TEMPORARY)
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE);
        }
        // La cartella può sparire mentre l'app gira (pulizia a mano): si ricrea.
        let file = match o.open(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                std::fs::create_dir_all(&self.dir)?;
                o.open(&path)?
            }
            r => r?,
        };
        Ok(Segment {
            file: Some(file),
            path,
        })
    }
}

/// Cancella i segmenti lasciati da un'esecuzione chiusa male (solo i nostri
/// `seg-*.bin`).
fn clean_dir(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("seg-") && name.ends_with(".bin") {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[cfg(unix)]
fn write_all_at(f: &File, buf: &[u8], off: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.write_all_at(buf, off)
}

#[cfg(unix)]
fn read_exact_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.read_exact_at(buf, off)
}

#[cfg(windows)]
fn write_all_at(f: &File, mut buf: &[u8], mut off: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_write(buf, off)?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n..];
        off += n as u64;
    }
    Ok(())
}

#[cfg(windows)]
fn read_exact_at(f: &File, mut buf: &mut [u8], mut off: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_read(buf, off)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        off += n as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("clipping-spool-{name}-{}", std::process::id()))
    }

    fn count(dir: &Path) -> usize {
        std::fs::read_dir(dir).map(|r| r.count()).unwrap_or(0)
    }

    #[test]
    fn stores_reads_and_deletes_unused_segments() {
        let dir = tmp("rw");
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = Spool::new(&dir).unwrap().with_segment_bytes(10);
        let a = s.store(b"abcdef").unwrap();
        let b = s.store(b"ghij").unwrap();
        // 6 + 4 = 10: ancora nello stesso segmento.
        assert!(Arc::ptr_eq(&a.0, &b.0));
        let c = s.store(b"klm").unwrap();
        assert!(!Arc::ptr_eq(&a.0, &c.0));
        assert_eq!(a.0.read(a.1, 6).unwrap(), b"abcdef");
        assert_eq!(b.0.read(b.1, 4).unwrap(), b"ghij");
        assert_eq!(c.0.read(c.1, 3).unwrap(), b"klm");
        assert_eq!(count(&dir), 2);
        drop((a, b));
        assert_eq!(count(&dir), 1, "segmento non più usato cancellato");
        s.reset();
        drop(c);
        assert_eq!(count(&dir), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn big_packet_gets_its_own_segment() {
        let dir = tmp("big");
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = Spool::new(&dir).unwrap().with_segment_bytes(4);
        let (seg, off) = s.store(b"0123456789").unwrap();
        assert_eq!((off, seg.read(0, 10).unwrap()), (0, b"0123456789".to_vec()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn leftovers_are_cleaned() {
        let dir = tmp("clean");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("seg-1-0.bin"), b"x").unwrap();
        std::fs::write(dir.join("altro.txt"), b"x").unwrap();
        let _s = Spool::new(&dir).unwrap();
        assert!(!dir.join("seg-1-0.bin").exists());
        assert!(dir.join("altro.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
