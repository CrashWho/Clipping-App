//! Client Fireshare contro un server finto in locale.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clipping_share::{Fireshare, ShareError, video_id};

#[derive(Debug, Clone)]
struct Req {
    method: String,
    url: String,
    auth: Option<String>,
    fields: HashMap<String, Vec<u8>>,
}

type Handler = dyn Fn(&Req, usize) -> (u16, String) + Send + Sync;

/// Avvia un server che registra ogni richiesta e risponde con `handler`
/// (riceve la richiesta e quante ne ha viste prima con lo stesso percorso).
fn serve(handler: Box<Handler>) -> (String, Arc<Mutex<Vec<Req>>>) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.server_addr().to_ip().unwrap());
    let log = Arc::new(Mutex::new(Vec::<Req>::new()));
    let log2 = log.clone();
    std::thread::spawn(move || {
        for mut rq in server.incoming_requests() {
            let mut body = Vec::new();
            rq.as_reader().read_to_end(&mut body).unwrap();
            let header = |name: &str| {
                rq.headers()
                    .iter()
                    .find(|h| h.field.as_str().as_str().eq_ignore_ascii_case(name))
                    .map(|h| h.value.as_str().to_string())
            };
            let fields = header("content-type")
                .and_then(|ct| ct.split("boundary=").nth(1).map(str::to_string))
                .map(|b| multipart(&body, &b))
                .unwrap_or_default();
            let req = Req {
                method: rq.method().as_str().to_string(),
                url: rq.url().to_string(),
                auth: header("authorization"),
                fields,
            };
            let path = req.url.split('?').next().unwrap().to_string();
            let seen = log2
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.url.split('?').next().unwrap() == path)
                .count();
            log2.lock().unwrap().push(req.clone());
            let (code, text) = handler(&req, seen);
            let resp = tiny_http::Response::from_string(text).with_status_code(code);
            let _ = rq.respond(resp);
        }
    });
    (base, log)
}

fn multipart(body: &[u8], boundary: &str) -> HashMap<String, Vec<u8>> {
    let sep = format!("--{boundary}");
    let mut out = HashMap::new();
    let mut rest = body;
    while let Some(i) = find(rest, sep.as_bytes()) {
        rest = &rest[i + sep.len()..];
        if rest.starts_with(b"--") {
            break;
        }
        let head_end = find(rest, b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&rest[..head_end]).to_string();
        let name = head
            .split("name=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
            .to_string();
        let data = &rest[head_end + 4..];
        let end = find(data, format!("\r\n{sep}").as_bytes()).unwrap();
        out.insert(name, data[..end].to_vec());
        rest = &data[end + 2..];
    }
    out
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn text(r: &Req, k: &str) -> String {
    String::from_utf8(r.fields.get(k).cloned().unwrap_or_default()).unwrap()
}

fn temp_file(name: &str, len: usize) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("clipping-share-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("Clip 2026-12-02 22-10-05.mp4");
    let mut f = std::fs::File::create(&p).unwrap();
    let data: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
    f.write_all(&data).unwrap();
    p
}

fn client(base: &str) -> Fireshare {
    Fireshare::new(base, "segreto")
        .with_poll(Duration::from_millis(10), Duration::from_secs(2))
        .with_retry(vec![Duration::from_millis(20); 2])
}

const OPTIONS: &str = r#"{"games":[{"id":7,"name":"Minecraft"}],"tags":[],
"folders":{"video":["admin clip","Minecraft"]},"folder_rules":{"video":[]}}"#;

#[test]
fn video_id_matches_known_digest() {
    let p = temp_file("vid", 10);
    let data: Vec<u8> = (0..10).map(|i| (i * 31 % 251) as u8).collect();
    let want = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(&data));
    assert_eq!(video_id(&p).unwrap(), want);
    assert_eq!(want.len(), 32);
}

#[test]
fn upload_sends_chunks_with_exact_sizes() {
    let (base, log) = serve(Box::new(|r, seen| match r.url.split('?').next().unwrap() {
        "/api/upload/token/options" => (200, OPTIONS.into()),
        "/api/upload/token/exists" if seen == 0 => (200, r#"{"exists":false}"#.into()),
        "/api/upload/token/exists" => (200, r#"{"exists":true,"url":"/w/abc"}"#.into()),
        "/api/upload/token/chunked" => {
            let part: u32 = text(r, "chunkPart").parse().unwrap();
            if part < 3 {
                (202, r#"{"status":"partial"}"#.into())
            } else {
                (201, r#"{"status":"accepted"}"#.into())
            }
        }
        _ => (404, String::new()),
    }));
    let size = 20 * 1024 * 1024;
    let p = temp_file("chunks", size);
    let mut last = (0, 0);
    let url = client(&base)
        .upload(&p, "Bel colpo", Some("minecraft"), &[3, 5], &mut |s, t| {
            last = (s, t);
            true
        })
        .unwrap();
    assert_eq!(url, format!("{base}/w/abc"));
    assert_eq!(last, (size as u64, size as u64));

    let log = log.lock().unwrap();
    let chunks: Vec<_> = log
        .iter()
        .filter(|r| r.url == "/api/upload/token/chunked")
        .collect();
    assert_eq!(chunks.len(), 3);
    let mb = 1024 * 1024;
    let sizes: Vec<_> = chunks.iter().map(|r| r.fields["blob"].len()).collect();
    assert_eq!(sizes, vec![8 * mb, 8 * mb, 4 * mb]);
    let check = text(chunks[0], "checkSum");
    for (i, r) in chunks.iter().enumerate() {
        assert_eq!(r.method, "POST");
        assert_eq!(r.auth.as_deref(), Some("Bearer segreto"));
        assert_eq!(text(r, "chunkPart"), (i + 1).to_string());
        assert_eq!(text(r, "totalChunks"), "3");
        assert_eq!(text(r, "fileSize"), size.to_string());
        assert_eq!(text(r, "fileName"), "Clip 2026-12-02 22-10-05.mp4");
        assert_eq!(text(r, "title"), "Bel colpo");
        assert_eq!(text(r, "game_id"), "7");
        assert_eq!(text(r, "folder"), "Minecraft");
        assert_eq!(text(r, "tag_ids"), "3,5");
        assert_eq!(text(r, "checkSum"), check);
        assert!(!text(r, "lastModified").is_empty());
    }
    assert!(
        check
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    );
    // Il blob è il pezzo giusto del file.
    let data = std::fs::read(&p).unwrap();
    assert_eq!(chunks[2].fields["blob"], data[16 * mb..]);
}

#[test]
fn existing_video_skips_upload() {
    let (base, log) = serve(Box::new(|r, _| match r.url.split('?').next().unwrap() {
        "/api/upload/token/exists" => (200, r#"{"exists":true,"url":"/w/xyz"}"#.into()),
        _ => (500, String::new()),
    }));
    let p = temp_file("exists", 1000);
    let url = client(&base)
        .upload(&p, "t", None, &[], &mut |_, _| true)
        .unwrap();
    assert_eq!(url, format!("{base}/w/xyz"));
    let log = log.lock().unwrap();
    assert!(log.iter().all(|r| !r.url.contains("chunked")));
    let id = video_id(&p).unwrap();
    assert_eq!(
        log[0].url,
        format!("/api/upload/token/exists?video_id={id}")
    );
}

#[test]
fn conflict_still_returns_link() {
    let (base, _) = serve(Box::new(|r, seen| match r.url.split('?').next().unwrap() {
        "/api/upload/token/options" => (200, OPTIONS.into()),
        "/api/upload/token/exists" if seen == 0 => (200, r#"{"exists":false}"#.into()),
        "/api/upload/token/exists" => (200, r#"{"exists":true,"url":"/w/dup"}"#.into()),
        "/api/upload/token/chunked" => (409, "already".into()),
        _ => (404, String::new()),
    }));
    let p = temp_file("conflict", 1000);
    let url = client(&base)
        .upload(&p, "t", None, &[], &mut |_, _| true)
        .unwrap();
    assert_eq!(url, format!("{base}/w/dup"));
}

#[test]
fn link_falls_back_to_video_id_when_not_indexed() {
    let (base, _) = serve(Box::new(|r, _| match r.url.split('?').next().unwrap() {
        "/api/upload/token/options" => (200, OPTIONS.into()),
        "/api/upload/token/exists" => (200, r#"{"exists":false}"#.into()),
        "/api/upload/token/chunked" => (201, "{}".into()),
        _ => (404, String::new()),
    }));
    let p = temp_file("fallback", 1000);
    let id = video_id(&p).unwrap();
    let c = Fireshare::new(&base, "segreto")
        .with_poll(Duration::from_millis(5), Duration::from_millis(50));
    let url = c.upload(&p, "t", None, &[], &mut |_, _| true).unwrap();
    assert_eq!(url, format!("{base}/w/{id}"));
}

#[test]
fn unauthorized_is_token_error() {
    let (base, _) = serve(Box::new(|_, _| (401, "Invalid upload token".into())));
    let p = temp_file("401", 100);
    let e = client(&base)
        .upload(&p, "t", None, &[], &mut |_, _| true)
        .unwrap_err();
    assert!(matches!(e, ShareError::Token), "{e:?}");
    assert!(e.to_string().contains("Token"));
    assert!(matches!(client(&base).check(), Err(ShareError::Token)));
}

#[test]
fn server_error_is_reported() {
    let (base, _) = serve(Box::new(|r, _| match r.url.split('?').next().unwrap() {
        "/api/upload/token/options" => (200, OPTIONS.into()),
        "/api/upload/token/exists" => (200, r#"{"exists":false}"#.into()),
        _ => (500, "boom".into()),
    }));
    let p = temp_file("500", 100);
    let e = client(&base)
        .upload(&p, "t", None, &[], &mut |_, _| true)
        .unwrap_err();
    assert!(matches!(e, ShareError::Server(500, _)), "{e:?}");
}

#[test]
fn network_down_is_network_error() {
    // Porta chiusa: nessuno ascolta.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    drop(l);
    let e = client(&base).check().unwrap_err();
    assert!(matches!(e, ShareError::Network(_)), "{e:?}");
}

#[test]
fn too_many_requests_carries_retry() {
    let (base, _) = serve(Box::new(|_, _| (429, String::new())));
    let e = client(&base).check().unwrap_err();
    assert!(matches!(e, ShareError::TooMany(_)), "{e:?}");
}

#[test]
fn check_returns_username() {
    let (base, log) = serve(Box::new(|_, _| {
        (200, r#"{"ok":true,"username":"crash"}"#.into())
    }));
    assert_eq!(client(&base).check().unwrap(), "crash");
    let log = log.lock().unwrap();
    assert_eq!(log[0].url, "/api/upload/token");
    assert_eq!(log[0].method, "GET");
}

#[test]
fn missing_file_is_file_error() {
    let e = client("http://127.0.0.1:1")
        .upload(
            std::path::Path::new("/non/esiste.mp4"),
            "t",
            None,
            &[],
            &mut |_, _| true,
        )
        .unwrap_err();
    assert!(matches!(e, ShareError::File(_)), "{e:?}");
}

#[test]
fn lost_parts_on_last_chunk_is_an_error() {
    // Il server ha perso i pezzi (es. riavvio): risponde 202 anche all'ultimo.
    let (base, _) = serve(Box::new(|r, _| match r.url.split('?').next().unwrap() {
        "/api/upload/token/options" => (200, OPTIONS.into()),
        "/api/upload/token/exists" => (200, r#"{"exists":false}"#.into()),
        "/api/upload/token/chunked" => {
            (202, r#"{"status":"partial","received":1,"total":2}"#.into())
        }
        _ => (404, String::new()),
    }));
    let p = temp_file("lost", 1000);
    let e = client(&base)
        .upload(&p, "t", None, &[], &mut |_, _| true)
        .unwrap_err();
    assert!(matches!(e, ShareError::Server(202, _)), "{e:?}");
}

#[test]
fn lost_chunk_is_sent_again() {
    // Il secondo pezzo trova il server occupato una volta (503).
    let failed = std::sync::atomic::AtomicBool::new(false);
    let (base, log) = serve(Box::new(move |r, seen| {
        match r.url.split('?').next().unwrap() {
            "/api/upload/token/options" => (200, OPTIONS.into()),
            "/api/upload/token/exists" if seen == 0 => (200, r#"{"exists":false}"#.into()),
            "/api/upload/token/exists" => (200, r#"{"exists":true,"url":"/w/abc"}"#.into()),
            "/api/upload/token/chunked" => match text(r, "chunkPart").as_str() {
                "1" => (202, "{}".into()),
                _ if !failed.swap(true, std::sync::atomic::Ordering::SeqCst) => {
                    (503, "riavvio".into())
                }
                _ => (201, "{}".into()),
            },
            _ => (404, String::new()),
        }
    }));
    let p = temp_file("retry", 10 * 1024 * 1024);
    let url = client(&base)
        .upload(&p, "t", None, &[], &mut |_, _| true)
        .unwrap();
    assert_eq!(url, format!("{base}/w/abc"));
    let log = log.lock().unwrap();
    let parts: Vec<&Req> = log
        .iter()
        .filter(|r| r.url == "/api/upload/token/chunked")
        .collect();
    let numbers: Vec<String> = parts.iter().map(|r| text(r, "chunkPart")).collect();
    assert_eq!(numbers, ["1", "2", "2"], "solo il pezzo perso");
    assert_eq!(parts[1].fields["blob"], parts[2].fields["blob"]);
}

#[test]
fn upload_can_be_cancelled() {
    let (base, _) = serve(Box::new(|r, _| match r.url.split('?').next().unwrap() {
        "/api/upload/token/options" => (200, OPTIONS.into()),
        "/api/upload/token/exists" => (200, r#"{"exists":false}"#.into()),
        _ => (202, "{}".into()),
    }));
    let p = temp_file("cancel", 20 * 1024 * 1024);
    let e = client(&base)
        .upload(&p, "t", None, &[], &mut |s, _| s < 9 * 1024 * 1024)
        .unwrap_err();
    assert_eq!(e, ShareError::Cancelled);
}

#[test]
fn links_of_other_servers_are_not_ours() {
    let f = Fireshare::new("https://clip.esempio.it/", "t");
    assert!(f.owns("https://clip.esempio.it/w/abc"));
    assert!(!f.owns("https://clip.esempio.it.altro.com/w/abc"));
    assert!(!f.owns("https://vecchio.esempio.it/w/abc"));
}

#[test]
fn tags_come_from_options() {
    let (base, _) = serve(Box::new(|_, _| {
        (
            200,
            r##"{"games":[],"tags":[{"id":3,"name":"Clutch","color":"#ff0000"},{"id":5,"name":"Fail","color":null}]}"##.into(),
        )
    }));
    let tags = client(&base).tags().unwrap();
    assert_eq!(tags.len(), 2);
    assert_eq!((tags[0].id, tags[0].name.as_str()), (3, "Clutch"));
    assert_eq!(tags[0].color.as_deref(), Some("#ff0000"));
    assert_eq!(tags[1].color, None);
}

#[test]
fn no_tags_no_field() {
    let (base, log) = serve(Box::new(|r, seen| match r.url.split('?').next().unwrap() {
        "/api/upload/token/options" => (200, OPTIONS.into()),
        "/api/upload/token/exists" if seen == 0 => (200, r#"{"exists":false}"#.into()),
        "/api/upload/token/exists" => (200, r#"{"exists":true,"url":"/w/a"}"#.into()),
        _ => (201, "{}".into()),
    }));
    let p = temp_file("notags", 100);
    client(&base)
        .upload(&p, "t", None, &[], &mut |_, _| true)
        .unwrap();
    let log = log.lock().unwrap();
    let c = log.iter().find(|r| r.url.contains("chunked")).unwrap();
    assert!(!c.fields.contains_key("tag_ids"));
}
