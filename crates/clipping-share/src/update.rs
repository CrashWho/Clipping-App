//! Aggiornamenti automatici dalla Release `aggiornamenti` di GitHub.
//!
//! La CI pubblica lì (basta una cartella qualsiasi servita via HTTPS):
//! - `latest.json`: `{"build": n, "file": "clipping-win64-<n>.zip", "sha256": "..."}`
//! - `latest.json.sig`: firma Ed25519 (hex, 128 caratteri) dei byte esatti
//!   di `latest.json`, fatta con la chiave privata che sta solo nei segreti
//!   della CI.
//! - lo zip portable.
//!
//! L'app scarica manifest e firma, rifiuta tutto se la firma non torna con la
//! chiave pubblica compilata nell'exe, poi scarica lo zip e ne controlla lo
//! SHA-256 (che, essendo nel manifest firmato, è firmato anch'esso). Chi
//! riesce a scrivere in quella cartella o ruba le credenziali di pubblicazione non
//! può quindi spingere un aggiornamento: gli serve la chiave privata.
//! Lo zip si estrae in una cartella a parte e al riavvio sostituisce i file:
//! quelli vecchi diventano `*.old` e si cancellano all'avvio successivo.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use ed25519_dalek::{Signature, VerifyingKey};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Nome dell'asset zip nelle release.
pub const ZIP_NAME: &str = "clipping-win64.zip";
const OLD_EXT: &str = "old";
/// Dimensione massima dello zip scaricato (oggi ~50 MB).
const MAX_ZIP: u64 = 512 * 1024 * 1024;

/// Release disponibile, già verificata con la firma.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub build: u32,
    pub zip_url: String,
    pub sha256: String,
    /// Linux: AppImage intera (URL, SHA-256) e il suo `.zsync`, per
    /// scaricare solo i pezzi cambiati. Firmati col manifest.
    pub appimage: Option<(String, String)>,
    pub zsync_url: Option<String>,
}

/// Verifica la firma del manifest e ne legge i campi. `None` se la firma non
/// torna, il JSON è rotto, il nome file esce dalla cartella o la build non è
/// più nuova di `current`. Basta la firma di una delle `keys` (due durante un
/// cambio di chiave). `base` finisce con `/`.
pub fn parse_manifest(
    manifest: &[u8],
    sig_hex: &str,
    keys: &[[u8; 32]],
    base: &str,
    current: u32,
) -> Result<Option<Release>, String> {
    let sig = hex64(sig_hex.trim()).ok_or("firma in formato non valido")?;
    let sig = Signature::from_bytes(&sig);
    let signed = keys.iter().any(|k| {
        VerifyingKey::from_bytes(k).is_ok_and(|k| k.verify_strict(manifest, &sig).is_ok())
    });
    if !signed {
        return Err("firma dell'aggiornamento non valida: rifiutato".into());
    }
    let v: Value = serde_json::from_slice(manifest).map_err(|e| e.to_string())?;
    let build = v["build"].as_u64().ok_or("manca build")?;
    let file = v["file"].as_str().ok_or("manca file")?;
    let sha256 = v["sha256"].as_str().ok_or("manca sha256")?;
    let safe = |c: char| c.is_ascii_alphanumeric() || "-_.".contains(c);
    if file.is_empty() || file.starts_with('.') || !file.chars().all(safe) {
        return Err("nome file non valido nel manifest".into());
    }
    if sha256.len() != 64 || !sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("sha256 non valido nel manifest".into());
    }
    let Ok(build) = u32::try_from(build) else {
        return Err("build fuori scala".into());
    };
    if build <= current {
        return Ok(None);
    }
    let name_ok = |f: &str| !f.is_empty() && !f.starts_with('.') && f.chars().all(safe);
    let hex_ok = |h: &str| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit());
    let appimage = match (v["appimage"].as_str(), v["appimage_sha256"].as_str()) {
        (Some(f), Some(h)) if name_ok(f) && hex_ok(h) => {
            Some((format!("{base}{f}"), h.to_ascii_lowercase()))
        }
        _ => None,
    };
    let zsync_url = v["zsync"]
        .as_str()
        .filter(|f| name_ok(f) && appimage.is_some())
        .map(|f| format!("{base}{f}"));
    Ok(Some(Release {
        build,
        zip_url: format!("{base}{file}"),
        sha256: sha256.to_ascii_lowercase(),
        appimage,
        zsync_url,
    }))
}

fn hex64(s: &str) -> Option<[u8; 64]> {
    if s.len() != 128 {
        return None;
    }
    let mut out = [0u8; 64];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

/// Vero se il file ha l'hash atteso. `expected` può essere nel formato di
/// `sha256sum` (`<hash>  <nome>`).
pub fn verify_sha256(path: &Path, expected: &str) -> io::Result<bool> {
    let want = expected
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let mut f = File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    let got: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok(want.len() == 64 && got == want)
}

/// Estrae lo zip in `dest` (vuotata prima). Rifiuta percorsi che escono dalla
/// cartella.
pub fn extract(zip_path: &Path, dest: &Path) -> io::Result<()> {
    let _ = fs::remove_dir_all(dest);
    fs::create_dir_all(dest)?;
    let mut zip = zip::ZipArchive::new(File::open(zip_path)?).map_err(io::Error::other)?;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).map_err(io::Error::other)?;
        let Some(rel) = entry.enclosed_name() else {
            return Err(io::Error::other("percorso non valido nello zip"));
        };
        let out = dest.join(rel);
        if entry.is_dir() {
            fs::create_dir_all(&out)?;
            continue;
        }
        if let Some(dir) = out.parent() {
            fs::create_dir_all(dir)?;
        }
        io::copy(&mut entry, &mut File::create(&out)?)?;
    }
    Ok(())
}

fn files(dir: &Path, base: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for e in fs::read_dir(dir)? {
        let p = e?.path();
        if p.is_dir() {
            files(&p, base, out)?;
        } else if let Ok(rel) = p.strip_prefix(base) {
            out.push(rel.to_path_buf());
        }
    }
    Ok(())
}

fn old_of(p: &Path) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".");
    s.push(OLD_EXT);
    PathBuf::from(s)
}

/// Mette i file di `staged` in `install`. Ogni file sostituito diventa
/// `*.old` (su Windows un exe in esecuzione si può rinominare, non
/// sovrascrivere). Se qualcosa va storto rimette tutto com'era.
/// Restituisce i file sostituiti (relativi a `install`), da passare a
/// [`cleanup_old`] al prossimo avvio.
pub fn apply(staged: &Path, install: &Path) -> io::Result<Vec<PathBuf>> {
    let mut list = Vec::new();
    files(staged, staged, &mut list)?;
    if list.is_empty() {
        return Err(io::Error::other("aggiornamento vuoto"));
    }
    // (destinazione, aveva un file vecchio)
    let mut done: Vec<(PathBuf, bool)> = Vec::new();
    let step = |rel: &Path, done: &mut Vec<(PathBuf, bool)>| -> io::Result<()> {
        let dst = install.join(rel);
        if let Some(dir) = dst.parent() {
            fs::create_dir_all(dir)?;
        }
        let had_old = dst.exists();
        if had_old {
            let old = old_of(&dst);
            let _ = fs::remove_file(&old);
            fs::rename(&dst, &old)?;
        }
        done.push((dst.clone(), had_old));
        fs::copy(staged.join(rel), &dst)?;
        Ok(())
    };
    for rel in &list {
        if let Err(e) = step(rel, &mut done) {
            for (dst, had_old) in done.into_iter().rev() {
                let _ = fs::remove_file(&dst);
                if had_old {
                    let _ = fs::rename(old_of(&dst), &dst);
                }
            }
            return Err(e);
        }
    }
    let replaced = done
        .into_iter()
        .filter(|(_, had_old)| *had_old)
        .filter_map(|(dst, _)| dst.strip_prefix(install).ok().map(Path::to_path_buf))
        .collect();
    Ok(replaced)
}

/// Cancella i `*.old` dei soli file sostituiti dall'aggiornamento
/// precedente: altri `*.old` nella cartella non sono nostri e restano.
pub fn cleanup_old(install: &Path, replaced: &[PathBuf]) {
    for rel in replaced {
        if rel.is_absolute()
            || rel
                .components()
                .any(|c| c == std::path::Component::ParentDir)
        {
            continue;
        }
        let _ = fs::remove_file(old_of(&install.join(rel)));
    }
}

/// File messi nella cartella dalle versioni fino alla 1.0.15 e non più usati:
/// un aggiornamento non li toglie, perché sostituisce solo quelli che porta.
const OBSOLETE: [&str; 6] = [
    "ffmpeg.exe",
    "avfilter-11.dll",
    "avdevice-62.dll",
    "probe.exe",
    "record10s.exe",
    "compositor_proto.exe",
];

/// Toglie i file [`OBSOLETE`] da `install`, dopo un aggiornamento.
pub fn remove_obsolete(install: &Path) {
    for f in OBSOLETE {
        let _ = fs::remove_file(install.join(f));
    }
}

fn agent() -> ureq::Agent {
    crate::agent(Duration::from_secs(60), None)
}

/// Legge `latest.json` e la sua firma da `base` (URL della cartella, con o
/// senza `/` finale). Release solo se firmata con `key` e più nuova di
/// `current`.
/// Manifest del canale stabile (build promosse) e di quello Beta (tutte).
pub const STABLE: &str = "latest";
pub const BETA: &str = "latest-beta";

/// Ultima release del canale `channel` ([`STABLE`] o [`BETA`]) se è più
/// nuova di `current`.
pub fn latest(
    base: &str,
    channel: &str,
    keys: &[[u8; 32]],
    current: u32,
) -> Result<Option<Release>, String> {
    let base = if base.ends_with('/') {
        base.to_string()
    } else {
        format!("{base}/")
    };
    let a = agent();
    let get = |name: &str, limit: u64| -> Result<Vec<u8>, String> {
        let resp = a
            .get(&format!("{base}{name}"))
            .call()
            .map_err(|e| e.to_string())?;
        let mut buf = Vec::new();
        resp.into_reader()
            .take(limit)
            .read_to_end(&mut buf)
            .map_err(|e| e.to_string())?;
        Ok(buf)
    };
    let manifest = get(&format!("{channel}.json"), 64 * 1024)?;
    let sig = get(&format!("{channel}.json.sig"), 1024)?;
    let sig = String::from_utf8(sig).map_err(|_| "firma non è testo")?;
    parse_manifest(&manifest, &sig, keys, &base, current)
}

/// Scarica la release in `dir`, ne verifica l'hash e la estrae in
/// `dir/staged`. Restituisce la cartella estratta.
pub fn download(rel: &Release, dir: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let a = agent();
    let zip = dir.join(ZIP_NAME);
    {
        let resp = a.get(&rel.zip_url).call().map_err(|e| e.to_string())?;
        let mut f = File::create(&zip).map_err(|e| e.to_string())?;
        // Limite prima dell'hash: un server ostile non riempie il disco.
        let n = io::copy(&mut resp.into_reader().take(MAX_ZIP + 1), &mut f)
            .map_err(|e| e.to_string())?;
        f.flush().map_err(|e| e.to_string())?;
        if n > MAX_ZIP {
            drop(f);
            let _ = fs::remove_file(&zip);
            return Err("aggiornamento troppo grande: rifiutato".into());
        }
    }
    if !verify_sha256(&zip, &rel.sha256).map_err(|e| e.to_string())? {
        let _ = fs::remove_file(&zip);
        return Err("hash dello zip diverso da quello firmato".into());
    }
    let staged = dir.join("staged");
    extract(&zip, &staged).map_err(|e| e.to_string())?;
    let _ = fs::remove_file(&zip);
    Ok(staged)
}

/// Linux: ricostruisce l'AppImage nuova in `dir/staged/Clipping.AppImage`
/// partendo da `seed` (quella in uso) e scaricando solo i pezzi cambiati.
/// Errore = si ripiega sullo zip intero.
pub fn download_delta(rel: &Release, seed: &Path, dir: &Path) -> Result<(PathBuf, u64), String> {
    let (Some((app_url, app_sha)), Some(zurl)) = (&rel.appimage, &rel.zsync_url) else {
        return Err("manifest senza zsync".into());
    };
    let a = agent();
    let mut control = Vec::new();
    a.get(zurl)
        .call()
        .map_err(|e| e.to_string())?
        .into_reader()
        .take(crate::zsync::MAX_CONTROL)
        .read_to_end(&mut control)
        .map_err(|e| e.to_string())?;
    let ctl = crate::zsync::parse_control(&control)?;
    if ctl.length > MAX_ZIP {
        return Err("aggiornamento troppo grande: rifiutato".into());
    }
    let staged = dir.join("staged");
    let _ = fs::remove_dir_all(&staged);
    fs::create_dir_all(&staged).map_err(|e| e.to_string())?;
    let out = staged.join("Clipping.AppImage");
    // Dal secondo pezzo si va dritti all'indirizzo finale: GitHub rinvia
    // a un altro host, inutile rifare il rinvio ogni volta.
    let mut url = app_url.clone();
    let got = crate::zsync::rebuild(&ctl, seed, &out, |s, e| {
        let resp = a
            .get(&url)
            .set("Range", &format!("bytes={s}-{}", e - 1))
            .call()
            .map_err(io::Error::other)?;
        // Server che ignora Range: niente download intero da qui.
        if resp.status() != 206 {
            return Err(io::Error::other("il server non accetta Range"));
        }
        url = resp.get_url().to_string();
        let mut buf = Vec::with_capacity((e - s) as usize);
        resp.into_reader().take(e - s + 1).read_to_end(&mut buf)?;
        Ok(buf)
    })
    .map_err(|e| e.to_string())?;
    if !verify_sha256(&out, app_sha).map_err(|e| e.to_string())? {
        let _ = fs::remove_dir_all(&staged);
        return Err("AppImage ricostruita con hash diverso da quello firmato".into());
    }
    Ok((staged, got))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("clipping-upd-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    use ed25519_dalek::{Signer, SigningKey};

    fn signed(json: &str, sk: &SigningKey) -> String {
        sk.sign(json.as_bytes())
            .to_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    const SHA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn manifest(build: u32, file: &str) -> String {
        format!(r#"{{"build":{build},"file":"{file}","sha256":"{SHA}"}}"#)
    }

    #[test]
    fn good_signature_accepted() {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let key = sk.verifying_key().to_bytes();
        let m = manifest(57, "clipping-win64-57.zip");
        let r = parse_manifest(m.as_bytes(), &signed(&m, &sk), &[key], "https://x/u/", 56)
            .unwrap()
            .unwrap();
        assert_eq!(r.build, 57);
        assert_eq!(r.zip_url, "https://x/u/clipping-win64-57.zip");
        assert_eq!(r.sha256, SHA);
        // Non più nuova: niente da fare.
        assert_eq!(
            parse_manifest(m.as_bytes(), &signed(&m, &sk), &[key], "https://x/u/", 57).unwrap(),
            None
        );
    }

    #[test]
    fn bad_signature_rejected() {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let other = SigningKey::from_bytes(&[8u8; 32]);
        let key = sk.verifying_key().to_bytes();
        let m = manifest(57, "clipping-win64-57.zip");
        // Firmato da un'altra chiave.
        assert!(parse_manifest(m.as_bytes(), &signed(&m, &other), &[key], "b/", 1).is_err());
        // Manifest cambiato dopo la firma.
        let sig = signed(&m, &sk);
        let evil = manifest(99, "clipping-win64-57.zip");
        assert!(parse_manifest(evil.as_bytes(), &sig, &[key], "b/", 1).is_err());
        // Firma assente o rotta.
        assert!(parse_manifest(m.as_bytes(), "", &[key], "b/", 1).is_err());
        assert!(parse_manifest(m.as_bytes(), &"zz".repeat(64), &[key], "b/", 1).is_err());
    }

    #[test]
    fn key_change_accepts_old_and_new_only() {
        let old = SigningKey::from_bytes(&[7u8; 32]);
        let new = SigningKey::from_bytes(&[8u8; 32]);
        let other = SigningKey::from_bytes(&[9u8; 32]);
        let keys = [&old, &new].map(|k| k.verifying_key().to_bytes());
        let m = manifest(57, "clipping-win64-57.zip");
        for sk in [&old, &new] {
            assert!(parse_manifest(m.as_bytes(), &signed(&m, sk), &keys, "b/", 1).is_ok());
        }
        assert!(parse_manifest(m.as_bytes(), &signed(&m, &other), &keys, "b/", 1).is_err());
        assert!(parse_manifest(m.as_bytes(), &signed(&m, &old), &[], "b/", 1).is_err());
    }

    #[test]
    fn signed_but_unsafe_file_name_rejected() {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let key = sk.verifying_key().to_bytes();
        for file in ["../x.zip", "a/b.zip", "", ".zip", "https://evil/x.zip"] {
            let m = manifest(57, file);
            assert!(
                parse_manifest(m.as_bytes(), &signed(&m, &sk), &[key], "b/", 1).is_err(),
                "{file}"
            );
        }
    }

    #[test]
    fn sha_mismatch_rejected() {
        let d = tmp("sha");
        let f = d.join("z");
        fs::write(&f, b"abc").unwrap();
        let good = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(verify_sha256(&f, good).unwrap());
        assert!(
            verify_sha256(
                &f,
                &format!("{}  clipping-win64.zip\n", good.to_uppercase())
            )
            .unwrap()
        );
        assert!(!verify_sha256(&f, &good.replace('a', "b")).unwrap());
        assert!(!verify_sha256(&f, "").unwrap());
    }

    #[test]
    fn apply_replaces_files_and_keeps_old() {
        let d = tmp("apply");
        let (staged, install) = (d.join("staged"), d.join("install"));
        fs::create_dir_all(staged.join("sub")).unwrap();
        fs::create_dir_all(&install).unwrap();
        fs::write(staged.join("clipping.exe"), b"nuovo").unwrap();
        fs::write(staged.join("nuova.dll"), b"dll").unwrap();
        fs::write(staged.join("sub/x.txt"), b"x").unwrap();
        fs::write(install.join("clipping.exe"), b"vecchio").unwrap();
        fs::write(install.join("clipping.exe.old"), b"vecchissimo").unwrap();
        fs::write(install.join("config.toml"), b"resta").unwrap();

        let replaced = apply(&staged, &install).unwrap();
        assert_eq!(replaced, vec![PathBuf::from("clipping.exe")]);
        assert_eq!(fs::read(install.join("clipping.exe")).unwrap(), b"nuovo");
        assert_eq!(
            fs::read(install.join("clipping.exe.old")).unwrap(),
            b"vecchio"
        );
        assert_eq!(fs::read(install.join("nuova.dll")).unwrap(), b"dll");
        assert_eq!(fs::read(install.join("sub/x.txt")).unwrap(), b"x");
        assert_eq!(fs::read(install.join("config.toml")).unwrap(), b"resta");

        fs::write(install.join("foto.jpg.old"), b"dell'utente").unwrap();
        cleanup_old(&install, &replaced);
        assert!(!install.join("clipping.exe.old").exists());
        assert!(
            install.join("foto.jpg.old").exists(),
            "file non nostri restano"
        );
        assert!(install.join("clipping.exe").exists());
    }

    #[test]
    fn obsolete_files_are_removed() {
        let d = tmp("obsoleti");
        for f in OBSOLETE.iter().chain(&["clipping.exe", "avcodec-62.dll"]) {
            fs::write(d.join(f), b"x").unwrap();
        }
        remove_obsolete(&d);
        let mut left: Vec<_> = fs::read_dir(&d)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["avcodec-62.dll", "clipping.exe"]);
    }

    /// Server HTTP minimo: `/r/<nome>` rinvia a `/f/<nome>`, che dà il file
    /// (anche a pezzi). Restituisce la base e le richieste ricevute.
    fn redirecting_server(
        files: Vec<(&'static str, Vec<u8>)>,
    ) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{BufRead, BufReader};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (b, seen) = (base.clone(), log.clone());
        std::thread::spawn(move || {
            for s in l.incoming() {
                let mut s = s.unwrap();
                let mut lines = BufReader::new(s.try_clone().unwrap()).lines();
                let first = lines.next().unwrap().unwrap();
                let path = first.split(' ').nth(1).unwrap().to_string();
                let mut range = None;
                for h in lines.map(|h| h.unwrap()).take_while(|h| !h.is_empty()) {
                    if let Some(r) = h.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        let (a, z) = r.split_once('-').unwrap();
                        range = Some((a.parse::<usize>().unwrap(), z.parse::<usize>().unwrap()));
                    }
                }
                seen.lock().unwrap().push(path.clone());
                if let Some(name) = path.strip_prefix("/r/") {
                    write!(s, "HTTP/1.1 302 Found\r\nLocation: {b}/f/{name}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                    continue;
                }
                let body = &files
                    .iter()
                    .find(|f| path == format!("/f/{}", f.0))
                    .unwrap()
                    .1;
                let (status, body) = match range {
                    Some((a, z)) => ("206 Partial Content", &body[a..=z]),
                    None => ("200 OK", &body[..]),
                };
                write!(
                    s,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                s.write_all(body).unwrap();
            }
        });
        (base, log)
    }

    fn sha(data: &[u8]) -> String {
        Sha256::digest(data)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// Gli asset di una Release GitHub arrivano sempre con un rinvio.
    #[test]
    fn downloads_follow_redirects() {
        let d = tmp("redirect");
        let mut zip = Vec::new();
        {
            let mut w = zip::ZipWriter::new(io::Cursor::new(&mut zip));
            w.start_file("clipping.exe", zip::write::SimpleFileOptions::default())
                .unwrap();
            w.write_all(b"exe").unwrap();
            w.finish().unwrap();
        }
        // AppImage nuova: due pezzi lontani cambiati.
        let old: Vec<u8> = (0..400_000u32)
            .flat_map(|i| i.wrapping_mul(2_654_435_761).to_le_bytes())
            .collect();
        let mut new = old.clone();
        new[10_000..10_100].fill(1);
        new[1_000_000..1_000_100].fill(2);
        let seed = d.join("seed");
        fs::write(&seed, &old).unwrap();
        let (base, log) = redirecting_server(vec![
            ("z.zip", zip.clone()),
            ("a", new.clone()),
            ("a.zsync", crate::zsync::make_control(&new, 2048, "a")),
        ]);
        let rel = Release {
            build: 2,
            zip_url: format!("{base}/r/z.zip"),
            sha256: sha(&zip),
            appimage: Some((format!("{base}/r/a"), sha(&new))),
            zsync_url: Some(format!("{base}/r/a.zsync")),
        };
        let staged = download(&rel, &d).unwrap();
        assert_eq!(fs::read(staged.join("clipping.exe")).unwrap(), b"exe");

        let (staged, got) = download_delta(&rel, &seed, &d).unwrap();
        assert_eq!(fs::read(staged.join("Clipping.AppImage")).unwrap(), new);
        assert!(got < 100_000, "scaricati {got} byte");
        let log = log.lock().unwrap();
        let count = |p: &str| log.iter().filter(|x| *x == p).count();
        // Più pezzi, un rinvio solo.
        assert_eq!(count("/r/a"), 1);
        assert!(count("/f/a") >= 2);
    }

    #[test]
    fn empty_update_is_refused() {
        let d = tmp("empty");
        fs::create_dir_all(d.join("staged")).unwrap();
        assert!(apply(&d.join("staged"), &d.join("install")).is_err());
    }

    #[test]
    fn extract_rejects_bad_zip() {
        let d = tmp("badzip");
        let z = d.join("z.zip");
        fs::write(&z, b"non sono uno zip").unwrap();
        assert!(extract(&z, &d.join("out")).is_err());
    }

    #[test]
    fn extract_roundtrip() {
        let d = tmp("zip");
        let z = d.join("z.zip");
        {
            let mut w = zip::ZipWriter::new(File::create(&z).unwrap());
            let o = zip::write::SimpleFileOptions::default();
            w.start_file("clipping.exe", o).unwrap();
            w.write_all(b"exe").unwrap();
            w.start_file("avcodec-62.dll", o).unwrap();
            w.write_all(b"dll").unwrap();
            w.finish().unwrap();
        }
        extract(&z, &d.join("out")).unwrap();
        assert_eq!(fs::read(d.join("out/clipping.exe")).unwrap(), b"exe");
        assert_eq!(fs::read(d.join("out/avcodec-62.dll")).unwrap(), b"dll");
    }
}
