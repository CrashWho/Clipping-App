//! Gioco in primo piano su Linux.
//!
//! - niri (`$NIRI_SOCKET`): finestra a fuoco dall'IPC (pid, titolo, misure);
//!   la "Dynamic Cast Target" del portale si sposta sulla finestra del gioco.
//! - altri desktop (Wayland non dice a nessuno la finestra a fuoco): si
//!   cercano in `/proc` i processi di gioco (Steam/Proton, elenco Discord,
//!   giochi dell'utente) e si registra mentre uno è aperto.
//!
//! L'id di una finestra è l'id niri, o il pid del processo senza niri.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use clipping_core::naming::ProcessInfo;
use serde_json::{Value, json};

/// Finestra (o processo) candidata.
pub struct Focus {
    pub id: isize,
    pub info: ProcessInfo,
    /// Copre tutto lo schermo (niri); sempre vero per i processi trovati in `/proc`.
    pub covers: bool,
}

fn niri_socket() -> Option<PathBuf> {
    std::env::var_os("NIRI_SOCKET")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())
}

/// Vero sotto niri: c'è la finestra a fuoco.
pub fn niri() -> bool {
    niri_socket().is_some()
}

/// Una richiesta all'IPC di niri: una riga JSON, una riga di risposta.
fn niri_request(req: &Value) -> Option<Value> {
    let mut s = UnixStream::connect(niri_socket()?).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
    let mut line = serde_json::to_string(req).ok()?;
    line.push('\n');
    s.write_all(line.as_bytes()).ok()?;
    let mut out = String::new();
    BufReader::new(s).read_line(&mut out).ok()?;
    let v: Value = serde_json::from_str(&out).ok()?;
    v.get("Ok").cloned()
}

/// Finestra a fuoco sotto niri.
fn niri_focused() -> Option<Focus> {
    let w = niri_request(&json!("FocusedWindow"))?
        .get("FocusedWindow")?
        .clone();
    if w.is_null() {
        return None;
    }
    let id = w.get("id")?.as_u64()? as isize;
    let title = w
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let pid = w.get("pid").and_then(Value::as_i64).unwrap_or(0) as u32;
    let app_id = w.get("app_id").and_then(Value::as_str).unwrap_or("");
    let size = w.get("layout").and_then(|l| l.get("window_size"));
    let (ww, wh) = (
        size.and_then(|s| s.get(0))
            .and_then(Value::as_i64)
            .unwrap_or(0),
        size.and_then(|s| s.get(1))
            .and_then(Value::as_i64)
            .unwrap_or(0),
    );
    let out = niri_request(&json!("FocusedOutput"))
        .and_then(|v| v.get("FocusedOutput")?.get("logical").cloned());
    let (ow, oh) = (
        out.as_ref()
            .and_then(|o| o.get("width")?.as_i64())
            .unwrap_or(i64::MAX),
        out.as_ref()
            .and_then(|o| o.get("height")?.as_i64())
            .unwrap_or(i64::MAX),
    );
    let info = if pid > 0 {
        process_info_app(pid, &title, app_id)?
    } else {
        ProcessInfo {
            exe_path: PathBuf::new(),
            product_name: None,
            window_title: title,
        }
    };
    Some(Focus {
        id,
        info,
        // Qualche pixel di bordo o di barra non conta.
        covers: ww + 4 >= ow && wh + 4 >= oh,
    })
}

/// Solo l'id della finestra a fuoco (niri), senza leggere il processo:
/// abbastanza leggero da chiederlo più volte al secondo.
pub fn niri_focused_id() -> Option<isize> {
    let w = niri_request(&json!("FocusedWindow"))?
        .get("FocusedWindow")?
        .clone();
    Some(w.get("id")?.as_u64()? as isize)
}

/// Vista d'insieme di niri aperta (Win+Tab di base). Il fuoco resta sul
/// gioco ma a schermo c'è altro.
pub fn niri_overview_open() -> bool {
    niri_request(&json!("OverviewState"))
        .and_then(|r| r.get("OverviewState")?.get("is_open")?.as_bool())
        .unwrap_or(false)
}

/// Sposta la "Dynamic Cast Target" di niri sulla finestra del gioco (se
/// l'utente l'ha scelta nel portale la cattura segue solo il gioco).
pub fn niri_cast_window(id: isize) {
    let _ = niri_request(&json!({"Action": {"SetDynamicCastWindow": {"id": id as u64}}}));
}

/// Risoluzione dello schermo a fuoco (niri), in pixel veri.
pub fn niri_output_size() -> Option<(u32, u32)> {
    let o = niri_request(&json!("FocusedOutput"))?
        .get("FocusedOutput")?
        .clone();
    let i = o.get("current_mode")?.as_u64()? as usize;
    let m = o.get("modes")?.get(i)?;
    Some((
        m.get("width")?.as_u64()? as u32,
        m.get("height")?.as_u64()? as u32,
    ))
}

/// Dynamic Cast Target sullo schermo a fuoco.
pub fn niri_cast_monitor() {
    let _ = niri_request(&json!({"Action": {"SetDynamicCastMonitor": {"output": null}}}));
}

/// Vero se la finestra è di un server X (xwayland-satellite, Xwayland):
/// il pid non è quello del gioco.
pub fn is_xwayland(info: &ProcessInfo) -> bool {
    let base = info
        .exe_path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    base == "xwayland-satellite" || base == "xwayland"
}

/// Finestra a fuoco (niri), altrimenti `None`.
pub fn focused() -> Option<Focus> {
    if niri() { niri_focused() } else { None }
}

/// Vero se la finestra (niri) o il processo (pid) c'è ancora.
pub fn alive(id: isize) -> bool {
    if niri() {
        let Some(list) = niri_request(&json!("Windows")) else {
            // IPC giù per un attimo: meglio non fermare la registrazione.
            return true;
        };
        return list
            .get("Windows")
            .and_then(Value::as_array)
            .is_some_and(|ws| {
                ws.iter()
                    .any(|w| w.get("id").and_then(Value::as_u64) == Some(id as u64))
            });
    }
    Path::new(&format!("/proc/{id}")).exists()
}

/// Argomenti del processo (`/proc/<pid>/cmdline`).
fn cmdline(pid: u32) -> Vec<String> {
    std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|b| {
            b.split(|c| *c == 0)
                .filter(|a| !a.is_empty())
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// Eseguibile "vero" di un processo: per Wine/Proton il `.exe` di Windows
/// negli argomenti (così valgono elenco Discord e nomi utente).
fn exe_of(exe: &Path, args: &[String]) -> PathBuf {
    let base = exe
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if (base.starts_with("wine") || base.contains("preloader"))
        && let Some(w) = args.iter().find(|a| {
            let l = a.to_lowercase().replace('\\', "/");
            l.ends_with(".exe") && !HELPERS.contains(&l.rsplit('/').next().unwrap_or(""))
        })
    {
        return PathBuf::from(w.replace('\\', "/"));
    }
    exe.to_path_buf()
}

/// Minecraft gira dentro Java: lo si riconosce dagli argomenti o, se il
/// launcher li passa da stdin (Prism, MultiMC), dall'app id / titolo della
/// finestra (`com.mojang.minecraft`, "Minecraft 1.21 - ...").
fn is_minecraft(exe: &Path, args: &[String], app_id: &str, title: &str) -> bool {
    let base = exe
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if !base.starts_with("java") {
        return false;
    }
    let launcher_args = args.iter().any(|a| {
        let l = a.to_lowercase();
        l.contains("net.minecraft")
            || l.contains("minecraft.client")
            || l.contains("--gamedir")
            || l.contains("org.prismlauncher")
            || l.contains("org.multimc")
            || l.contains("org.polymc")
    });
    launcher_args || app_id.to_lowercase().contains("minecraft") || title.starts_with("Minecraft")
}

/// Dati del processo `pid` (eseguibile, titolo). `None` se non c'è più.
pub fn process_info(pid: u32, title: &str) -> Option<ProcessInfo> {
    process_info_app(pid, title, "")
}

/// Come [`process_info`], con l'app id della finestra (niri).
fn process_info_app(pid: u32, title: &str, app_id: &str) -> Option<ProcessInfo> {
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).unwrap_or_default();
    let args = cmdline(pid);
    if exe.as_os_str().is_empty() && args.is_empty() {
        return None;
    }
    let mc = is_minecraft(&exe, &args, app_id, title);
    Some(ProcessInfo {
        exe_path: exe_of(&exe, &args),
        product_name: mc.then(|| "Minecraft".to_string()),
        window_title: if mc && title.is_empty() {
            "Minecraft".into()
        } else {
            title.to_string()
        },
    })
}

/// Processi che non sono mai il gioco (Steam, Wine, runtime).
const HELPERS: &[&str] = &[
    "steam",
    "steamwebhelper",
    "wineserver",
    "pressure-vessel",
    "srt-bwrap",
    "reaper",
    "gameoverlayui",
    "explorer.exe",
    "services.exe",
    "winedevice.exe",
    "plugplay.exe",
    "rpcss.exe",
    "svchost.exe",
    "tabtip.exe",
    "conhost.exe",
    "start.exe",
    "steam.exe",
    "steamerrorreporter.exe",
    "crashpad_handler",
    "unitycrashhandler64.exe",
];

/// Primo processo dell'utente che `is_game` riconosce, il più recente prima.
pub fn scan(mut is_game: impl FnMut(&ProcessInfo) -> bool) -> Option<Focus> {
    let uid = unsafe { libc::getuid() };
    let me = std::process::id();
    let mut pids: Vec<u32> = std::fs::read_dir("/proc")
        .ok()?
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .filter(|p| *p != me)
        .collect();
    // Pid più alti = processi più recenti (di solito): il gioco aperto per
    // ultimo vince.
    pids.sort_unstable_by(|a, b| b.cmp(a));
    for pid in pids {
        let owner = std::fs::metadata(format!("/proc/{pid}"))
            .map(|m| std::os::unix::fs::MetadataExt::uid(&m))
            .ok();
        if owner != Some(uid) {
            continue;
        }
        let Some(info) = process_info(pid, "") else {
            continue;
        };
        let name = info
            .exe_path
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if name.is_empty() || HELPERS.contains(&name.as_str()) {
            continue;
        }
        if is_game(&info) {
            return Some(Focus {
                id: pid as isize,
                info,
                covers: true,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proton_exe_from_args() {
        let args = vec![
            "C:\\windows\\system32\\start.exe".into(),
            "Z:\\home\\a\\.steam\\steamapps\\common\\Game\\Game.exe".into(),
        ];
        let p = exe_of(Path::new("/usr/bin/wine64-preloader"), &args);
        assert!(p.to_string_lossy().ends_with("common/Game/Game.exe"));
        // Eseguibile nativo: resta quello.
        let p = exe_of(Path::new("/games/x/bin"), &args);
        assert_eq!(p, Path::new("/games/x/bin"));
    }

    #[test]
    fn minecraft_from_java() {
        let java = Path::new("/usr/lib/jvm/bin/java");
        let args = vec!["java".into(), "net.minecraft.client.main.Main".into()];
        assert!(is_minecraft(java, &args, "", ""));
        assert!(!is_minecraft(Path::new("/usr/bin/python3"), &args, "", ""));
        // Prism: argomenti da stdin, si riconosce da app id o titolo.
        let prism = vec!["java".into(), "org.prismlauncher.EntryPoint".into()];
        assert!(is_minecraft(java, &prism, "", ""));
        let bare: Vec<String> = vec!["java".into()];
        assert!(is_minecraft(java, &bare, "com.mojang.minecraft", ""));
        assert!(is_minecraft(
            java,
            &bare,
            "",
            "Minecraft 26.4 - Multiplayer"
        ));
        assert!(!is_minecraft(java, &bare, "org.jetbrains", "IntelliJ"));
    }

    #[test]
    fn own_process_info() {
        let info = process_info(std::process::id(), "t").expect("processo");
        assert!(!info.exe_path.as_os_str().is_empty());
        assert_eq!(info.window_title, "t");
    }
}
