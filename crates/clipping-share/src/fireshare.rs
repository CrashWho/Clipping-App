//! Client per l'API di upload a token di Fireshare.
//!
//! Il file va su a pezzi da 8 MiB (`/api/upload/token/chunked`), letti dal disco
//! uno alla volta: la RAM non dipende dalla durata della clip. Prima si chiede
//! se il video c'è già (`exists`), così una clip già caricata non riparte.

use std::fmt;
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::Value;

/// Dimensione di un pezzo dell'upload.
pub const CHUNK: u64 = 8 * 1024 * 1024;
/// Fireshare identifica un video dai primi 16 MiB.
const ID_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShareError {
    /// 401: token mancante, sbagliato o revocato.
    Token,
    /// 429: troppi tentativi, secondi da aspettare.
    TooMany(u64),
    /// Server non raggiungibile o connessione caduta.
    Network(String),
    /// Risposta di errore del server: codice e testo.
    Server(u16, String),
    /// La clip non si legge dal disco.
    File(String),
    /// Annullato da chi ha chiesto l'upload.
    Cancelled,
}

impl ShareError {
    /// Problema passeggero: vale la pena riprovare lo stesso pezzo.
    fn is_transient(&self) -> bool {
        matches!(
            self,
            ShareError::Network(_) | ShareError::Server(502..=504, _)
        )
    }
}

impl fmt::Display for ShareError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ShareError::Token => write!(
                f,
                "Token Fireshare non valido o revocato: controllalo nelle impostazioni."
            ),
            ShareError::TooMany(s) => {
                write!(
                    f,
                    "Fireshare ha ricevuto troppi tentativi: riprova tra {s} s."
                )
            }
            ShareError::Network(e) => write!(
                f,
                "Fireshare non raggiungibile: controlla la connessione e l'indirizzo ({e})."
            ),
            ShareError::Server(c, m) if m.is_empty() => {
                write!(f, "Fireshare ha risposto con l'errore {c}.")
            }
            ShareError::Server(c, m) => write!(f, "Fireshare ha risposto con l'errore {c}: {m}"),
            ShareError::File(e) => write!(f, "Impossibile leggere la clip: {e}"),
            ShareError::Cancelled => write!(f, "Caricamento annullato."),
        }
    }
}

impl std::error::Error for ShareError {}

/// Id di Fireshare: xxh3_128 dei primi 16 MiB, esadecimale minuscolo.
pub fn video_id(path: &Path) -> io::Result<String> {
    let mut buf = Vec::new();
    File::open(path)?.take(ID_BYTES).read_to_end(&mut buf)?;
    Ok(format!("{:032x}", xxhash_rust::xxh3::xxh3_128(&buf)))
}

/// Tag di Fireshare.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub id: i64,
    pub name: String,
    /// Colore esadecimale (`#rrggbb`), se impostato.
    pub color: Option<String>,
}

pub struct Fireshare {
    base: String,
    token: String,
    agent: ureq::Agent,
    poll: Duration,
    poll_limit: Duration,
    /// Attese prima di rimandare un pezzo non arrivato.
    retry: Vec<Duration>,
    /// Risposta di `/options` (tag e giochi), chiesta una volta sola.
    options: std::sync::OnceLock<Value>,
}

impl Fireshare {
    /// `base` è l'indirizzo del server senza `/` finale.
    pub fn new(base: &str, token: &str) -> Self {
        Fireshare {
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
            agent: crate::agent(Duration::from_secs(120), Some(Duration::from_secs(120))),
            poll: Duration::from_secs(2),
            poll_limit: Duration::from_secs(90),
            retry: [2, 5, 15, 30].map(Duration::from_secs).to_vec(),
            options: std::sync::OnceLock::new(),
        }
    }

    /// Ogni quanto e per quanto aspettare il link dopo l'upload.
    pub fn with_poll(mut self, every: Duration, limit: Duration) -> Self {
        self.poll = every;
        self.poll_limit = limit;
        self
    }

    /// Attese prima di ogni nuovo tentativo di un pezzo.
    pub fn with_retry(mut self, waits: Vec<Duration>) -> Self {
        self.retry = waits;
        self
    }

    /// Il link è di questo server (non di uno usato prima).
    pub fn owns(&self, url: &str) -> bool {
        url.strip_prefix(&self.base)
            .is_some_and(|rest| rest.starts_with('/'))
    }

    fn get(&self, path: &str) -> ureq::Request {
        self.agent
            .get(&format!("{}{path}", self.base))
            .set("Authorization", &format!("Bearer {}", self.token))
    }

    /// Prova il token; restituisce il nome dell'utente.
    pub fn check(&self) -> Result<String, ShareError> {
        let v = json(call(self.get("/api/upload/token").call())?)?;
        Ok(v["username"].as_str().unwrap_or("").to_string())
    }

    /// Link assoluto del video se Fireshare lo ha già.
    pub fn exists(&self, id: &str) -> Result<Option<String>, ShareError> {
        let v = json(call(
            self.get(&format!("/api/upload/token/exists?video_id={id}"))
                .call(),
        )?)?;
        if v["exists"].as_bool() != Some(true) {
            return Ok(None);
        }
        let url = v["url"]
            .as_str()
            .map(str::to_string)
            .unwrap_or(format!("/w/{id}"));
        Ok(Some(self.absolute(&url)))
    }

    fn absolute(&self, url: &str) -> String {
        if url.starts_with("http://") || url.starts_with("https://") {
            url.to_string()
        } else {
            format!("{}{url}", self.base)
        }
    }

    /// Tag e giochi del server (una richiesta per istanza).
    fn options(&self) -> Result<&Value, ShareError> {
        if let Some(v) = self.options.get() {
            return Ok(v);
        }
        let v = json(call(self.get("/api/upload/token/options").call())?)?;
        Ok(self.options.get_or_init(|| v))
    }

    /// Tag che si possono dare a un upload.
    pub fn tags(&self) -> Result<Vec<Tag>, ShareError> {
        let v = self.options()?;
        Ok(v["tags"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|t| {
                        Some(Tag {
                            id: t["id"].as_i64()?,
                            name: t["name"].as_str()?.to_string(),
                            color: t["color"].as_str().map(str::to_string),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Gioco e cartella su Fireshare per la clip. Il gioco solo se esiste già
    /// (un nome sconosciuto farebbe rifiutare l'upload), vedi [`match_game`];
    /// la cartella è quella del gioco (vedi [`game_folder`]). Senza cartella
    /// Fireshare mette la clip in quella predefinita dell'admin.
    fn target(&self, game: &str) -> (Option<i64>, Option<String>) {
        let Ok(v) = self.options() else {
            return (None, None);
        };
        let games: Vec<ServerGame> = v["games"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|g| {
                Some(ServerGame {
                    id: g["id"].as_i64()?,
                    name: g["name"].as_str()?.to_string(),
                    steamgriddb_id: g["steamgriddb_id"].as_i64().unwrap_or(0),
                })
            })
            .collect();
        let Some(id) = match_game(game, &games) else {
            return (None, None);
        };
        let rules: Vec<(i64, String)> = v["folder_rules"]["video"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| Some((r["game_id"].as_i64()?, r["folder"].as_str()?.to_string())))
            .collect();
        let folders: Vec<String> = v["folders"]["video"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| f.as_str().map(str::to_string))
            .collect();
        let name = games.iter().find(|g| g.id == id).map(|g| g.name.as_str());
        let folder = game_folder(id, name.into_iter().chain([game]), &rules, &folders);
        (Some(id), folder)
    }

    /// Carica la clip e restituisce il link. `progress(inviati, totale)`
    /// restituisce `false` per annullare. Un pezzo che non arriva (rete
    /// caduta un attimo) si rimanda, senza ricominciare il file.
    pub fn upload(
        &self,
        path: &Path,
        title: &str,
        game: Option<&str>,
        tags: &[i64],
        progress: &mut dyn FnMut(u64, u64) -> bool,
    ) -> Result<String, ShareError> {
        let ferr = |e: io::Error| ShareError::File(e.to_string());
        let id = video_id(path).map_err(ferr)?;
        let meta = std::fs::metadata(path).map_err(ferr)?;
        let size = meta.len();
        if let Some(url) = self.exists(&id)? {
            progress(size, size);
            return Ok(url);
        }
        let (game_id, folder) = game.map(|g| self.target(g)).unwrap_or_default();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "clip.mp4".into());
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis().to_string())
            .unwrap_or_default();
        let total = size.div_ceil(CHUNK).max(1);
        let check = format!("clipping{id}{size}");
        let boundary = format!("----clipping{id}");
        let mut file = File::open(path).map_err(ferr)?;

        for part in 1..=total {
            let start = (part - 1) * CHUNK;
            let len = CHUNK.min(size - start);
            let mut fields = vec![
                ("chunkPart", part.to_string()),
                ("totalChunks", total.to_string()),
                ("checkSum", check.clone()),
                ("fileName", name.clone()),
                ("fileSize", size.to_string()),
                ("title", title.to_string()),
            ];
            if !modified.is_empty() {
                fields.push(("lastModified", modified.clone()));
            }
            if let Some(g) = game_id {
                fields.push(("game_id", g.to_string()));
            }
            if let Some(f) = &folder {
                fields.push(("folder", f.clone()));
            }
            if !tags.is_empty() {
                let list: Vec<String> = tags.iter().map(i64::to_string).collect();
                fields.push(("tag_ids", list.join(",")));
            }
            let mut head = String::new();
            for (k, v) in &fields {
                head.push_str(&format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n"
                ));
            }
            head.push_str(&format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"blob\"; filename=\"blob\"\r\nContent-Type: application/octet-stream\r\n\r\n"
            ));
            let tail = format!("\r\n--{boundary}--\r\n");
            let body_len = head.len() as u64 + len + tail.len() as u64;
            let mut waits = self.retry.iter();
            let mut retried = false;
            let r = loop {
                file.seek(SeekFrom::Start(start)).map_err(ferr)?;
                let mut cancelled = false;
                let blob = Counting {
                    inner: (&mut file).take(len),
                    sent: start,
                    total: size,
                    progress: &mut *progress,
                    cancelled: &mut cancelled,
                };
                let body = Cursor::new(head.as_bytes())
                    .chain(blob)
                    .chain(Cursor::new(tail.as_bytes()));
                let res = self
                    .agent
                    .post(&format!("{}/api/upload/token/chunked", self.base))
                    .set("Authorization", &format!("Bearer {}", self.token))
                    .set(
                        "Content-Type",
                        &format!("multipart/form-data; boundary={boundary}"),
                    )
                    .set("Content-Length", &body_len.to_string())
                    .send(body);
                if cancelled {
                    return Err(ShareError::Cancelled);
                }
                // 409: il video è già nella libreria; il link si trova comunque.
                if matches!(res, Err(ureq::Error::Status(409, _))) {
                    progress(size, size);
                    return Ok(self.wait_link(&id));
                }
                match (call(res), waits.next()) {
                    (Ok(r), _) => break r,
                    (Err(e), Some(wait)) if e.is_transient() => {
                        retried = true;
                        let until = Instant::now() + *wait;
                        while Instant::now() < until {
                            if !progress(start, size) {
                                return Err(ShareError::Cancelled);
                            }
                            std::thread::sleep(Duration::from_millis(100).min(*wait));
                        }
                    }
                    (Err(e), _) => return Err(e),
                }
            };
            // 202 sull'ultimo pezzo: il server ha perso i precedenti (es.
            // riavvio) e il file non è completo. Se però era un secondo invio
            // può averlo già montato: si cerca il link.
            if part == total && r.status() == 202 {
                if retried && let Some(url) = self.find_link(&id) {
                    return Ok(url);
                }
                return Err(ShareError::Server(
                    202,
                    "il server ha perso parte del file: riprova l'upload.".into(),
                ));
            }
        }
        progress(size, size);
        Ok(self.wait_link(&id))
    }

    /// Fireshare indicizza il video in background: si chiede il link finché
    /// compare, poi si usa quello costruito dall'id.
    fn wait_link(&self, id: &str) -> String {
        self.find_link(id)
            .unwrap_or_else(|| format!("{}/w/{id}", self.base))
    }

    fn find_link(&self, id: &str) -> Option<String> {
        let end = Instant::now() + self.poll_limit;
        while Instant::now() < end {
            if let Ok(Some(url)) = self.exists(id) {
                return Some(url);
            }
            std::thread::sleep(self.poll);
        }
        None
    }
}

/// Gioco della libreria Fireshare (da `/api/upload/token/options`).
#[derive(Debug, Clone)]
pub struct ServerGame {
    pub id: i64,
    pub name: String,
    pub steamgriddb_id: i64,
}

/// Parole del nome, minuscole, senza punteggiatura né simboli (™, ®, `:`).
fn words(name: &str) -> Vec<String> {
    name.to_lowercase()
        .replace(['\'', '’'], "")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Numero di seguito (`2`, `ii`, `iv`...): distingue un gioco dal suo seguito.
fn is_sequel(w: &str) -> bool {
    w.chars().all(|c| c.is_ascii_digit())
        || matches!(
            w,
            "ii" | "iii" | "iv" | "v" | "vi" | "vii" | "viii" | "ix" | "x"
        )
}

/// Gioco di Fireshare per il nome della clip (Discord o rinominato).
///
/// 1. Stesso nome, ignorando maiuscole e punteggiatura (`ROBLOX` = `Roblox`).
/// 2. Altrimenti un nome contiene tutte le parole dell'altro (`Minecraft` →
///    `Minecraft: Java Edition`, `Rainbow Six Siege` → `Tom Clancy's Rainbow
///    Six Siege`), ma non se la differenza è un numero di seguito (`Portal` ≠
///    `Portal 2`). Vince quello con meno parole in più.
///
/// A parità (es. due "Overwatch", 2016 e 2026) vince la voce SteamGridDB più
/// recente, cioè l'id più alto: è la versione attuale del gioco.
pub fn match_game(game: &str, games: &[ServerGame]) -> Option<i64> {
    let want = words(game);
    if want.is_empty() {
        return None;
    }
    let newest = |a: &&ServerGame, b: &&ServerGame| {
        a.steamgriddb_id
            .cmp(&b.steamgriddb_id)
            .then(a.id.cmp(&b.id))
    };
    if let Some(g) = games
        .iter()
        .filter(|g| words(&g.name) == want)
        .max_by(newest)
    {
        return Some(g.id);
    }
    games
        .iter()
        .filter_map(|g| {
            let have = words(&g.name);
            let (short, long) = if have.len() < want.len() {
                (&have, &want)
            } else {
                (&want, &have)
            };
            if short.is_empty() || short.iter().map(String::len).sum::<usize>() < 4 {
                return None;
            }
            let extra: Vec<&String> = long.iter().filter(|w| !short.contains(w)).collect();
            let covered = short.iter().all(|w| long.contains(w));
            (covered && !extra.iter().any(|w| is_sequel(w))).then_some((extra.len(), g))
        })
        .min_by(|(ea, a), (eb, b)| ea.cmp(eb).then(newest(b, a)))
        .map(|(_, g)| g.id)
}

/// Cartella Fireshare del gioco `id`: prima quella con la regola "cartella →
/// gioco" (Impostazioni di Fireshare), poi una cartella esistente con lo
/// stesso nome del gioco (`names`: nome su Fireshare e nome nell'app). Solo
/// cartelle di primo livello: l'upload non accetta sottocartelle.
pub fn game_folder<'a>(
    id: i64,
    names: impl IntoIterator<Item = &'a str>,
    rules: &[(i64, String)],
    folders: &[String],
) -> Option<String> {
    let top = |f: &&String| !f.is_empty() && !f.contains(['/', '\\']);
    if let Some((_, f)) = rules
        .iter()
        .filter(|(g, _)| *g == id)
        .find(|(_, f)| top(&f))
    {
        return Some(f.clone());
    }
    let names: Vec<Vec<String>> = names
        .into_iter()
        .map(words)
        .filter(|w| !w.is_empty())
        .collect();
    folders
        .iter()
        .filter(top)
        .find(|f| names.contains(&words(f)))
        .cloned()
}

/// Lettore che riferisce quanti byte del file sono partiti.
struct Counting<'a, R> {
    inner: R,
    sent: u64,
    total: u64,
    progress: &'a mut dyn FnMut(u64, u64) -> bool,
    cancelled: &'a mut bool,
}

impl<R: Read> Read for Counting<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.sent += n as u64;
            if !(self.progress)(self.sent, self.total) {
                *self.cancelled = true;
                return Err(io::Error::other("annullato"));
            }
        }
        Ok(n)
    }
}

fn call(r: Result<ureq::Response, ureq::Error>) -> Result<ureq::Response, ShareError> {
    match r {
        Ok(r) => Ok(r),
        Err(ureq::Error::Status(401, _)) => Err(ShareError::Token),
        Err(ureq::Error::Status(429, r)) => Err(ShareError::TooMany(
            r.header("Retry-After")
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(60),
        )),
        Err(ureq::Error::Status(c, r)) => {
            let text = r.into_string().unwrap_or_default();
            let text: String = text.trim().chars().take(200).collect();
            Err(ShareError::Server(c, text))
        }
        Err(ureq::Error::Transport(t)) => Err(ShareError::Network(t.to_string())),
    }
}

fn json(r: ureq::Response) -> Result<Value, ShareError> {
    let text = r
        .into_string()
        .map_err(|e| ShareError::Network(e.to_string()))?;
    serde_json::from_str(&text).map_err(|_| {
        ShareError::Server(
            200,
            "risposta non valida: l'indirizzo è davvero un server Fireshare?".into(),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lib() -> Vec<ServerGame> {
        [
            (1, "Overwatch", 21000),
            (5, "Overwatch", 5517549),
            (18, "Roblox", 35464),
            (10, "Minecraft: Java Edition", 5248835),
            (7, "Tom Clancy's Rainbow Six Siege", 7154),
            (30, "Portal 2", 100),
            (2, "Rocket League", 3113),
        ]
        .into_iter()
        .map(|(id, name, s)| ServerGame {
            id,
            name: name.into(),
            steamgriddb_id: s,
        })
        .collect()
    }

    #[test]
    fn same_name_any_case() {
        assert_eq!(match_game("ROBLOX", &lib()), Some(18));
        assert_eq!(match_game("rocket league", &lib()), Some(2));
    }

    #[test]
    fn duplicate_name_takes_newest() {
        assert_eq!(match_game("Overwatch", &lib()), Some(5));
        let mut rev = lib();
        rev.reverse();
        assert_eq!(match_game("Overwatch", &rev), Some(5));
    }

    #[test]
    fn partial_names() {
        assert_eq!(match_game("Minecraft", &lib()), Some(10));
        assert_eq!(match_game("Rainbow Six Siege", &lib()), Some(7));
        assert_eq!(match_game("Overwatch 2", &lib()), None);
    }

    #[test]
    fn folder_from_rule_then_name() {
        let rules = vec![(7, "R6".to_string()), (5, "a/b".to_string())];
        let folders: Vec<String> = ["admin clip", "Minecraft", "Overwatch", "R6"]
            .map(String::from)
            .into();
        assert_eq!(
            game_folder(7, ["Tom Clancy's Rainbow Six Siege"], &rules, &folders).as_deref(),
            Some("R6")
        );
        // Regola con sottocartella ignorata, poi cartella con lo stesso nome.
        assert_eq!(
            game_folder(5, ["Overwatch"], &rules, &folders).as_deref(),
            Some("Overwatch")
        );
        // Nome Fireshare non combacia, nome dell'app sì.
        assert_eq!(
            game_folder(
                10,
                ["Minecraft: Java Edition", "Minecraft"],
                &rules,
                &folders
            )
            .as_deref(),
            Some("Minecraft")
        );
        assert_eq!(game_folder(18, ["Roblox"], &rules, &folders), None);
    }

    #[test]
    fn sequel_or_unknown_is_not_linked() {
        assert_eq!(match_game("Portal", &lib()), None);
        assert_eq!(match_game("Fortnite", &lib()), None);
        assert_eq!(match_game("", &lib()), None);
        assert_eq!(match_game("™", &lib()), None);
    }
}
