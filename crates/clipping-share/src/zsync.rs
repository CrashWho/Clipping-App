//! Aggiornamento a pezzi (formato zsync, come `zsyncmake`): del file nuovo
//! si scaricano solo i blocchi che il file vecchio non ha già (FFmpeg e il
//! resto dell'AppImage di solito non cambiano). Il risultato si controlla
//! sempre con lo SHA-256 del manifest firmato: un `.zsync` sbagliato o
//! manomesso dà al massimo un errore, mai un file diverso.

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use md4::{Digest, Md4};

/// Limite al file `.zsync` (≈ 20 byte per blocco da 2 KB: 80 MB → 800 KB).
pub const MAX_CONTROL: u64 = 16 * 1024 * 1024;
/// Buchi fra blocchi mancanti più piccoli di così si scaricano insieme
/// (meno richieste HTTP).
const MERGE_GAP: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Control {
    pub blocksize: usize,
    pub length: u64,
    pub seq_matches: usize,
    pub rsum_bytes: usize,
    pub checksum_bytes: usize,
    /// Per blocco: rsum (ultimi `rsum_bytes` di a‖b big-endian) e MD4 troncato.
    pub blocks: Vec<(u32, Vec<u8>)>,
}

/// Legge un file `.zsync`.
pub fn parse_control(data: &[u8]) -> Result<Control, String> {
    let mut pos = 0;
    let mut hdr: HashMap<String, String> = HashMap::new();
    loop {
        let end = data[pos..]
            .iter()
            .position(|&c| c == b'\n')
            .ok_or("zsync: intestazione troncata")?;
        let line = std::str::from_utf8(&data[pos..pos + end]).map_err(|_| "zsync: intestazione")?;
        pos += end + 1;
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            hdr.insert(k.trim().to_string(), v.trim().to_string());
        }
    }
    let num = |k: &str| -> Result<u64, String> {
        hdr.get(k)
            .and_then(|v| v.parse().ok())
            .ok_or(format!("zsync: manca {k}"))
    };
    let blocksize = num("Blocksize")? as usize;
    let length = num("Length")?;
    if !blocksize.is_power_of_two() || !(512..=1 << 20).contains(&blocksize) {
        return Err("zsync: blocchi non validi".into());
    }
    let hl: Vec<usize> = hdr
        .get("Hash-Lengths")
        .ok_or("zsync: manca Hash-Lengths")?
        .split(',')
        .filter_map(|x| x.trim().parse().ok())
        .collect();
    let [seq_matches, rsum_bytes, checksum_bytes] = hl[..] else {
        return Err("zsync: Hash-Lengths non valido".into());
    };
    if !(1..=2).contains(&seq_matches)
        || !(1..=4).contains(&rsum_bytes)
        || !(3..=16).contains(&checksum_bytes)
    {
        return Err("zsync: Hash-Lengths fuori scala".into());
    }
    let n = length.div_ceil(blocksize as u64) as usize;
    let per = rsum_bytes + checksum_bytes;
    if data.len() - pos < n * per {
        return Err("zsync: blocchi troncati".into());
    }
    let mut blocks = Vec::with_capacity(n);
    for i in 0..n {
        let b = &data[pos + i * per..pos + (i + 1) * per];
        let mut r = 0u32;
        for &x in &b[..rsum_bytes] {
            r = (r << 8) | u32::from(x);
        }
        blocks.push((r, b[rsum_bytes..].to_vec()));
    }
    Ok(Control {
        blocksize,
        length,
        seq_matches,
        rsum_bytes,
        checksum_bytes,
        blocks,
    })
}

/// rsum di zsync: a = Σ byte, b = Σ (len - i)·byte, entrambi a 16 bit.
fn rsum(block: &[u8]) -> (u16, u16) {
    let (mut a, mut b) = (0u16, 0u16);
    let mut len = block.len() as u16;
    for &c in block {
        a = a.wrapping_add(u16::from(c));
        b = b.wrapping_add(len.wrapping_mul(u16::from(c)));
        len = len.wrapping_sub(1);
    }
    (a, b)
}

fn mask(rsum_bytes: usize) -> u32 {
    if rsum_bytes >= 4 {
        u32::MAX
    } else {
        (1u32 << (rsum_bytes * 8)) - 1
    }
}

fn key((a, b): (u16, u16), m: u32) -> u32 {
    ((u32::from(a) << 16) | u32::from(b)) & m
}

fn md4(block: &[u8]) -> [u8; 16] {
    Md4::digest(block).into()
}

/// File `.zsync` per `data` (come `zsyncmake`: per i test e per la CI
/// senza zsyncmake).
pub fn make_control(data: &[u8], blocksize: usize, url: &str) -> Vec<u8> {
    let (seq, rb, cb) = (2usize, 4usize, 16usize);
    let mut out = format!(
        "zsync: 0.6.2\nFilename: {url}\nBlocksize: {blocksize}\nLength: {}\nHash-Lengths: {seq},{rb},{cb}\nURL: {url}\n\n",
        data.len()
    )
    .into_bytes();
    for chunk in data.chunks(blocksize) {
        let mut block = chunk.to_vec();
        block.resize(blocksize, 0);
        let (a, b) = rsum(&block);
        out.extend_from_slice(&a.to_be_bytes());
        out.extend_from_slice(&b.to_be_bytes());
        out.extend_from_slice(&md4(&block)[..cb]);
    }
    out
}

/// Ricostruisce il file in `out` usando `seed` (il file vecchio) e
/// `fetch(inizio, fine_esclusa)` per i pezzi che mancano. Restituisce i
/// byte scaricati.
pub fn rebuild(
    c: &Control,
    seed: &Path,
    out: &Path,
    mut fetch: impl FnMut(u64, u64) -> io::Result<Vec<u8>>,
) -> io::Result<u64> {
    let bs = c.blocksize;
    let n = c.blocks.len();
    let m = mask(c.rsum_bytes);
    let mut by_key: HashMap<u32, Vec<usize>> = HashMap::new();
    for (i, (r, _)) in c.blocks.iter().enumerate() {
        by_key.entry(*r).or_default().push(i);
    }
    let mut have = vec![false; n];
    let mut dst = File::create(out)?;
    dst.set_len(n as u64 * bs as u64)?;

    // Il file vecchio intero in memoria solo per la durata della ricerca
    // (≈ dimensione dell'AppImage), poi liberato.
    let mut old = Vec::new();
    File::open(seed)?.read_to_end(&mut old)?;
    let matches = |pos: usize, j: usize| -> bool {
        let w = &old[pos..pos + bs];
        if md4(w)[..c.checksum_bytes] != c.blocks[j].1[..] {
            return false;
        }
        // Con seq_matches = 2 anche il blocco dopo deve tornare (salvo l'ultimo).
        if c.seq_matches > 1 && j + 1 < n {
            let next = pos + bs;
            if next + bs > old.len() {
                return false;
            }
            return md4(&old[next..next + bs])[..c.checksum_bytes] == c.blocks[j + 1].1[..];
        }
        true
    };
    if old.len() >= bs {
        let mut pos = 0usize;
        let (mut a, mut b) = rsum(&old[..bs]);
        let shift = bs.trailing_zeros();
        loop {
            let mut jumped = false;
            if let Some(list) = by_key.get(&key((a, b), m)) {
                let mut hit = false;
                for &j in list {
                    if !have[j] && matches(pos, j) {
                        dst.seek(SeekFrom::Start((j * bs) as u64))?;
                        dst.write_all(&old[pos..pos + bs])?;
                        have[j] = true;
                        hit = true;
                    }
                }
                if hit && pos + 2 * bs <= old.len() {
                    pos += bs;
                    (a, b) = rsum(&old[pos..pos + bs]);
                    jumped = true;
                }
            }
            if !jumped {
                if pos + bs >= old.len() {
                    break;
                }
                let (out_b, in_b) = (u16::from(old[pos]), u16::from(old[pos + bs]));
                a = a.wrapping_sub(out_b).wrapping_add(in_b);
                b = b.wrapping_sub(out_b.wrapping_shl(shift)).wrapping_add(a);
                pos += 1;
            }
        }
    }
    drop(old);

    // Pezzi mancanti, uniti se vicini.
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for (j, h) in have.iter().enumerate() {
        if *h {
            continue;
        }
        let s = (j * bs) as u64;
        let e = ((j + 1) * bs) as u64;
        match ranges.last_mut() {
            Some(last) if s <= last.1 + MERGE_GAP => last.1 = e,
            _ => ranges.push((s, e)),
        }
    }
    let mut got = 0u64;
    for (s, e) in ranges {
        let e = e.min(c.length);
        if s >= e {
            continue;
        }
        let data = fetch(s, e)?;
        if data.len() as u64 != e - s {
            return Err(io::Error::other("zsync: pezzo di lunghezza sbagliata"));
        }
        dst.seek(SeekFrom::Start(s))?;
        dst.write_all(&data)?;
        got += data.len() as u64;
    }
    dst.set_len(c.length)?;
    dst.flush()?;
    Ok(got)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("clipping-zsync-{}-{name}", std::process::id()))
    }

    fn noise(n: usize, seed: u64) -> Vec<u8> {
        let mut x = seed;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    #[test]
    fn rebuilds_with_few_downloads() {
        // File nuovo = vecchio con un pezzo inserito all'inizio (tutto
        // slitta) e uno cambiato in mezzo.
        let old = noise(300_000, 7);
        let mut new = noise(5_000, 9);
        new.extend_from_slice(&old[..150_000]);
        new.extend_from_slice(&noise(3_000, 11));
        new.extend_from_slice(&old[150_000..]);
        let ctl = parse_control(&make_control(&new, 2048, "x")).unwrap();
        let (seed, out) = (tmp("seed"), tmp("out"));
        std::fs::write(&seed, &old).unwrap();
        let got = rebuild(&ctl, &seed, &out, |s, e| {
            Ok(new[s as usize..e as usize].to_vec())
        })
        .unwrap();
        assert_eq!(std::fs::read(&out).unwrap(), new);
        assert!(got < 40_000, "scaricati {got} byte");
        let _ = std::fs::remove_file(seed);
        let _ = std::fs::remove_file(out);
    }

    #[test]
    fn parses_zsyncmake_shape() {
        let ctl = parse_control(&make_control(&[1, 2, 3], 1024, "f")).unwrap();
        assert_eq!(ctl.blocks.len(), 1);
        assert_eq!(ctl.length, 3);
        assert!(parse_control(b"zsync: 1\n").is_err());
    }
}
