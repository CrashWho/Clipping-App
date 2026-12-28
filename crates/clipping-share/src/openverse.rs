//! Ricerca di suoni e immagini liberi su Openverse. Solo CC0: si usano senza
//! dover scrivere i crediti.

use std::io::{self, Read};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde::de::DeserializeOwned;

const API: &str = "https://api.openverse.org/v1/";
/// Risultati di una ricerca (di più li dà solo a chi ha accordi con loro).
const PAGE: usize = 20;
/// Sotto questo numero di adesivi si aggiungono le immagini di Wikimedia.
const FEW: usize = 8;
const MAX_JSON: u64 = 4 * 1024 * 1024;
const MAX_THUMB: u64 = 4 * 1024 * 1024;
/// File più grande che si scarica.
const MAX_FILE: u64 = 25 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Sound,
    Image,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub id: String,
    pub title: String,
    pub url: String,
    /// Estensione del file, minuscola.
    pub ext: String,
    /// Miniatura (solo immagini).
    pub thumb: Option<String>,
    /// 0 per le immagini.
    pub dur_us: i64,
}

#[derive(Debug, PartialEq)]
pub enum SearchError {
    /// Finite le richieste concesse.
    TooMany,
    Network(String),
}

impl std::fmt::Display for SearchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SearchError::TooMany => f.write_str("troppe richieste"),
            SearchError::Network(e) => f.write_str(e),
        }
    }
}

fn net(e: impl ToString) -> SearchError {
    SearchError::Network(e.to_string())
}

#[derive(Deserialize)]
struct Page {
    results: Vec<Raw>,
}

#[derive(Deserialize)]
struct Raw {
    id: String,
    title: Option<String>,
    url: Option<String>,
    thumbnail: Option<String>,
    /// Millisecondi.
    duration: Option<i64>,
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
    expires_in: u64,
}

pub struct Openverse {
    agent: ureq::Agent,
    base: String,
    /// Id e segreto dell'app registrata. Senza, il limite è di poche
    /// ricerche al giorno.
    key: Option<(String, String)>,
    token: Mutex<Option<(String, Instant)>>,
    key_problem: Mutex<Option<String>>,
}

impl Openverse {
    pub fn new(key: Option<(&str, &str)>) -> Self {
        Self::at(API, key)
    }

    fn at(base: &str, key: Option<(&str, &str)>) -> Self {
        Openverse {
            agent: crate::agent(Duration::from_secs(20), None),
            base: base.to_string(),
            key: key.map(|(id, secret)| (id.to_string(), secret.to_string())),
            token: Mutex::new(None),
            key_problem: Mutex::new(None),
        }
    }

    pub fn search(&self, kind: Kind, text: &str) -> Result<Vec<Found>, SearchError> {
        let size = PAGE.to_string();
        let page = |path: &str, extra: &[(&str, &str)]| -> Result<Vec<Found>, SearchError> {
            let mut q = vec![("q", text), ("license", "cc0"), ("page_size", &size)];
            q.extend_from_slice(extra);
            let p: Page = self.json(path, &q)?;
            Ok(p.results
                .into_iter()
                .filter_map(|r| self.found(r, kind))
                .collect())
        };
        match kind {
            // Freesound: effetti veri; "shortest" = sotto i 30 secondi.
            Kind::Sound => page("audio/", &[("source", "freesound"), ("length", "shortest")]),
            Kind::Image => {
                // Rawpixel: figure ritagliate, già senza sfondo.
                let mut v = page("images/", &[("source", "rawpixel"), ("extension", "png")])?;
                if v.len() < FEW {
                    let more = page(
                        "images/",
                        &[("source", "wikimedia"), ("extension", "png,gif,jpg")],
                    );
                    match more {
                        Ok(more) => v.extend(more),
                        Err(e) if v.is_empty() => return Err(e),
                        Err(_) => {}
                    }
                    v.truncate(PAGE);
                }
                Ok(v)
            }
        }
    }

    /// Perché l'ultima richiesta del token è fallita (una volta sola).
    pub fn key_problem(&self) -> Option<String> {
        self.key_problem.lock().unwrap().take()
    }

    /// Byte di una miniatura.
    pub fn thumb(&self, url: &str) -> Result<Vec<u8>, SearchError> {
        let mut out = Vec::new();
        self.call(url, &[])?
            .into_reader()
            .take(MAX_THUMB)
            .read_to_end(&mut out)
            .map_err(net)?;
        Ok(out)
    }

    /// Scarica il file in `dest` (la cartella si crea). Se qualcosa va
    /// storto non resta niente.
    pub fn download(&self, f: &Found, dest: &Path) -> Result<(), SearchError> {
        let resp = self.call(&f.url, &[])?;
        if let Some(dir) = dest.parent() {
            std::fs::create_dir_all(dir).map_err(net)?;
        }
        let tmp = dest.with_extension("parte");
        let done = (|| -> io::Result<()> {
            let mut out = std::fs::File::create(&tmp)?;
            let n = io::copy(&mut resp.into_reader().take(MAX_FILE + 1), &mut out)?;
            drop(out);
            if n == 0 || n > MAX_FILE {
                return Err(io::Error::other("file vuoto o troppo grande"));
            }
            std::fs::rename(&tmp, dest)
        })();
        done.map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            net(e)
        })
    }

    fn json<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, &str)],
    ) -> Result<T, SearchError> {
        let r = self.call(&format!("{}{path}", self.base), query)?;
        serde_json::from_reader(r.into_reader().take(MAX_JSON)).map_err(net)
    }

    fn call(&self, url: &str, query: &[(&str, &str)]) -> Result<ureq::Response, SearchError> {
        // Il token è di Openverse: agli altri siti non si manda.
        let ours = url.starts_with(&self.base);
        let send = |token: Option<&str>| {
            let mut r = self.agent.get(url);
            for (k, v) in query {
                r = r.query(k, v);
            }
            if let Some(t) = token {
                r = r.set("Authorization", &format!("Bearer {t}"));
            }
            r.call().map_err(Box::new)
        };
        let token = if ours { self.token() } else { None };
        let mut res = send(token.as_deref());
        if token.is_some()
            && res
                .as_ref()
                .is_err_and(|e| matches!(**e, ureq::Error::Status(401, _)))
        {
            *self.token.lock().unwrap() = None;
            res = send(self.token().as_deref());
        }
        res.map_err(|e| match *e {
            ureq::Error::Status(429, _) => SearchError::TooMany,
            e => net(e),
        })
    }

    /// Token dell'app, chiesto una volta e tenuto finché vale. Se non arriva
    /// si cerca senza.
    fn token(&self) -> Option<String> {
        let (id, secret) = self.key.as_ref()?;
        let mut kept = self.token.lock().unwrap();
        if let Some((t, until)) = kept.as_ref()
            && Instant::now() < *until
        {
            return Some(t.clone());
        }
        let asked = self
            .agent
            .post(&format!("{}auth_tokens/token/", self.base))
            .send_form(&[
                ("client_id", id),
                ("client_secret", secret),
                ("grant_type", "client_credentials"),
            ])
            .map_err(|e| e.to_string())
            .and_then(|r| {
                serde_json::from_reader(r.into_reader().take(MAX_JSON)).map_err(|e| e.to_string())
            });
        let t: Token = match asked {
            Ok(t) => t,
            Err(e) => {
                *self.key_problem.lock().unwrap() = Some(e);
                return None;
            }
        };
        let lasts = Duration::from_secs(t.expires_in.saturating_sub(60));
        *kept = Some((t.access_token.clone(), Instant::now() + lasts));
        Some(t.access_token)
    }

    /// Risultato usabile: indirizzo sicuro e formato che l'editor apre.
    fn found(&self, r: Raw, kind: Kind) -> Option<Found> {
        let safe = |u: &String| u.starts_with("https://") || u.starts_with(&self.base);
        let url = r.url.filter(safe)?;
        let ext = extension(&url)?;
        let good: &[&str] = match kind {
            Kind::Sound => &["mp3", "wav", "ogg", "flac"],
            Kind::Image => &["png", "jpg", "jpeg", "gif"],
        };
        if !good.contains(&ext.as_str()) {
            return None;
        }
        // L'id diventa il nome di una cartella.
        if r.id.is_empty() || !r.id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            return None;
        }
        Some(Found {
            title: clean_title(r.title.as_deref().unwrap_or_default()),
            id: r.id,
            url,
            ext,
            thumb: r.thumbnail.filter(safe).filter(|_| kind == Kind::Image),
            dur_us: r.duration.unwrap_or(0).max(0).saturating_mul(1000),
        })
    }
}

fn extension(url: &str) -> Option<String> {
    let path = url.split(['?', '#']).next()?;
    let name = path.rsplit('/').next()?;
    Some(name.rsplit_once('.')?.1.to_ascii_lowercase())
}

/// Titolo senza estensione e senza le parole di catalogo di Rawpixel
/// ("Cat png sticker, transparent background").
fn clean_title(t: &str) -> String {
    let mut t = t.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((stem, ext)) = t.rsplit_once('.')
        && matches!(
            ext.to_ascii_lowercase().as_str(),
            "wav"
                | "mp3"
                | "ogg"
                | "flac"
                | "aif"
                | "aiff"
                | "m4a"
                | "png"
                | "jpg"
                | "jpeg"
                | "gif"
        )
    {
        t = stem.trim_end().to_string();
    }
    let t = t.strip_prefix("File:").unwrap_or(&t);
    let t = t.strip_prefix("PNG ").unwrap_or(t);
    // I byte restano allineati: cambia solo l'ASCII.
    let cut = t.to_ascii_lowercase().find(" png ").filter(|&i| i > 0);
    let t = cut.map_or(t, |i| &t[..i]).trim();
    if t.is_empty() {
        "Senza nome".into()
    } else {
        t.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn cleans_titles_and_extensions() {
        assert_eq!(clean_title("BOOM - 1.wav"), "BOOM - 1");
        assert_eq!(
            clean_title("Cat silhouette png sticker animal"),
            "Cat silhouette"
        );
        assert_eq!(clean_title("PNG skull ornament"), "skull ornament");
        assert_eq!(clean_title("È un  boom v1.2"), "È un boom v1.2");
        assert_eq!(clean_title(" "), "Senza nome");
        assert_eq!(
            extension("https://a.b/c/d.PNG?x=1.jpg").as_deref(),
            Some("png")
        );
        assert_eq!(extension("https://a.b/c/d"), None);
    }

    /// Server finto: registra le richieste e risponde con `answer`.
    fn server(
        answer: impl Fn(&str, Option<&str>) -> (u16, String) + Send + 'static,
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let s = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}/", s.server_addr());
        let log = Arc::new(Mutex::new(Vec::new()));
        let l = log.clone();
        std::thread::spawn(move || {
            for r in s.incoming_requests() {
                let auth = r
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv("Authorization"))
                    .map(|h| h.value.to_string());
                l.lock().unwrap().push(r.url().to_string());
                let (code, body) = answer(r.url(), auth.as_deref());
                let _ = r.respond(tiny_http::Response::from_string(body).with_status_code(code));
            }
        });
        (base, log)
    }

    #[test]
    fn searches_with_a_token_kept_between_calls() {
        let (base, log) = server(|url, auth| {
            if url.starts_with("/auth_tokens") {
                return (200, r#"{"access_token":"T","expires_in":3600}"#.into());
            }
            assert_eq!(auth, Some("Bearer T"));
            let r = r#"{"results":[
                {"id":"a-1","title":"Boom.wav","url":"https://x.org/p/1.mp3","duration":2500},
                {"id":"a-2","title":"No","url":"http://x.org/p/2.mp3"},
                {"id":"../a","title":"No","url":"https://x.org/p/3.mp3"},
                {"id":"a-4","title":"No","url":"https://x.org/p/4.mid"},
                {"id":"a-5","title":null,"url":null}]}"#;
            (200, r.into())
        });
        let o = Openverse::at(&base, Some(("id", "segreto")));
        let v = o.search(Kind::Sound, "sad boom").unwrap();
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].title.as_str(), v[0].dur_us), ("Boom", 2_500_000));
        o.search(Kind::Sound, "x").unwrap();
        let log = log.lock().unwrap();
        assert_eq!(log.iter().filter(|u| u.starts_with("/auth")).count(), 1);
        assert!(log[1].contains("license=cc0") && log[1].contains("sad"));
    }

    #[test]
    fn few_stickers_add_wikimedia() {
        let (base, _) = server(|url, _| {
            let (id, ext) = if url.contains("rawpixel") {
                ("r", "png")
            } else {
                ("w", "gif")
            };
            (
                200,
                format!(
                    r#"{{"results":[{{"id":"{id}","title":"t","url":"https://x/{id}.{ext}"}}]}}"#
                ),
            )
        });
        let v = Openverse::at(&base, None).search(Kind::Image, "x").unwrap();
        let ids: Vec<&str> = v.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["r", "w"]);
    }

    #[test]
    fn says_when_the_limit_is_over_and_leaves_no_half_files() {
        let (base, _) = server(|url, _| {
            if url.starts_with("/vuoto") {
                (200, String::new())
            } else if url.starts_with("/ok") {
                (200, "dati".into())
            } else {
                (429, String::new())
            }
        });
        let o = Openverse::at(&base, None);
        assert_eq!(o.search(Kind::Sound, "x"), Err(SearchError::TooMany));
        let d = std::env::temp_dir().join(format!("clipping-ov-{}", std::process::id()));
        let f = |name: &str| Found {
            id: "a".into(),
            title: "t".into(),
            url: format!("{base}{name}"),
            ext: "mp3".into(),
            thumb: None,
            dur_us: 0,
        };
        assert!(o.download(&f("vuoto.mp3"), &d.join("t.mp3")).is_err());
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        o.download(&f("ok.mp3"), &d.join("t.mp3")).unwrap();
        assert_eq!(std::fs::read(d.join("t.mp3")).unwrap(), b"dati");
        std::fs::remove_dir_all(&d).unwrap();
    }
}
