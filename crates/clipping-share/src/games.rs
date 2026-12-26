//! Elenco pubblico dei giochi riconosciuti da Discord ("detectable
//! applications"): eseguibile → nome del gioco. Si scarica ogni tanto e si
//! tiene solo una riga di testo per eseguibile Windows, così in memoria non
//! resta nulla: la ricerca legge il file solo quando serve.

use std::io::Read;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;

/// Indirizzo dell'elenco (endpoint pubblico, non documentato da Discord).
pub const DETECTABLE_URL: &str = "https://discord.com/api/v10/applications/detectable";

/// Limite alla risposta, contro risposte anomale.
const MAX_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Deserialize)]
struct App {
    name: String,
    #[serde(default)]
    executables: Option<Vec<Exe>>,
}

#[derive(Deserialize)]
struct Exe {
    #[serde(default)]
    os: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    is_launcher: bool,
}

/// Chiave di un eseguibile dell'elenco: minuscolo, `/` come separatore,
/// senza i prefissi speciali di Discord (`>`).
fn clean_key(name: &str) -> String {
    name.trim()
        .trim_start_matches('>')
        .replace('\\', "/")
        .trim_start_matches('/')
        .to_lowercase()
}

/// Dal JSON di Discord alle righe `eseguibile\tnome` (solo Windows, niente
/// launcher), ordinate e senza doppioni. Legge a flusso: niente albero JSON
/// intero in memoria.
pub fn parse_detectable(json: impl Read) -> Result<String, String> {
    let apps: Vec<App> = serde_json::from_reader(std::io::BufReader::new(json))
        .map_err(|e| format!("elenco non valido: {e}"))?;
    let mut lines: Vec<String> = Vec::new();
    for app in apps {
        let game: String = app
            .name
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let game = game.trim();
        if game.is_empty() {
            continue;
        }
        for exe in app.executables.unwrap_or_default() {
            if exe.os != "win32" || exe.is_launcher {
                continue;
            }
            let key = clean_key(&exe.name);
            if key.is_empty() || key.contains(['\t', '\n', '\r']) || !key.ends_with(".exe") {
                continue;
            }
            lines.push(format!("{key}\t{game}"));
        }
    }
    if lines.is_empty() {
        return Err("elenco vuoto".into());
    }
    lines.sort();
    lines.dedup_by(|a, b| a.split('\t').next() == b.split('\t').next());
    let mut out = lines.join("\n");
    out.push('\n');
    Ok(out)
}

/// Nome del gioco per l'eseguibile `exe_path`, se è nell'elenco `list` (righe
/// di [`parse_detectable`]). Una chiave con cartelle (es.
/// `overwatch/overwatch.exe`) deve combaciare con la fine del percorso.
pub fn lookup(list: &str, exe_path: &Path) -> Option<String> {
    let path = format!(
        "/{}",
        exe_path.to_string_lossy().replace('\\', "/").to_lowercase()
    );
    let file = path.rsplit('/').next().unwrap_or("");
    if file.is_empty() {
        return None;
    }
    list.lines().find_map(|line| {
        let (key, name) = line.split_once('\t')?;
        let hit = if key.contains('/') {
            path.ends_with(&format!("/{key}"))
        } else {
            key == file
        };
        hit.then(|| name.to_string())
    })
}

/// Scarica l'elenco e lo restituisce già ridotto (vedi [`parse_detectable`]).
pub fn fetch_detectable() -> Result<String, String> {
    let resp = crate::agent(Duration::from_secs(60), None)
        .get(DETECTABLE_URL)
        .call()
        .map_err(|e| e.to_string())?;
    parse_detectable(resp.into_reader().take(MAX_BYTES))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"[
        {"id":"1","name":"Rainbow Six Siege","executables":[
            {"os":"win32","name":"rainbowsix.exe","is_launcher":false},
            {"os":"win32","name":"RainbowSix_BE.exe"}]},
        {"id":"2","name":"Overwatch 2","executables":[
            {"os":"win32","name":"overwatch/overwatch.exe","is_launcher":false},
            {"os":"darwin","name":"overwatch.app"}]},
        {"id":"3","name":"Battle.net","executables":[
            {"os":"win32","name":"battle.net.exe","is_launcher":true}]},
        {"id":"4","name":"Strano","executables":null},
        {"id":"5","name":"Apex Legends","executables":[{"os":"win32","name":">r5apex.exe"}],
         "aliases":["Apex"],"hook":true}
    ]"#;

    #[test]
    fn keeps_windows_games_only() {
        let list = parse_detectable(SAMPLE.as_bytes()).unwrap();
        assert_eq!(
            list,
            "overwatch/overwatch.exe\tOverwatch 2\nr5apex.exe\tApex Legends\n\
             rainbowsix.exe\tRainbow Six Siege\nrainbowsix_be.exe\tRainbow Six Siege\n"
        );
    }

    #[test]
    fn lookup_by_name_and_folder() {
        let list = parse_detectable(SAMPLE.as_bytes()).unwrap();
        let find = |p: &str| lookup(&list, Path::new(p));
        assert_eq!(
            find(r"D:\Giochi\R6\RainbowSix.exe").as_deref(),
            Some("Rainbow Six Siege")
        );
        assert_eq!(
            find(r"C:\Games\r5apex.exe").as_deref(),
            Some("Apex Legends")
        );
        assert_eq!(
            find(r"C:\Program Files (x86)\Overwatch\overwatch.exe").as_deref(),
            Some("Overwatch 2")
        );
        // Cartella diversa: non è Overwatch.
        assert_eq!(find(r"C:\Altro\overwatch.exe"), None);
        assert_eq!(find(r"C:\Program Files\TeamSpeak\TeamSpeak.exe"), None);
        assert_eq!(find(r"C:\x\battle.net.exe"), None);
        assert_eq!(find(""), None);
    }

    #[test]
    fn bad_or_empty_list_is_an_error() {
        assert!(parse_detectable("{}".as_bytes()).is_err());
        assert!(parse_detectable("[]".as_bytes()).is_err());
    }
}
