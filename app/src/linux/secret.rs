//! Token di Fireshare nel portachiavi del desktop (Secret Service: GNOME
//! Keyring, KWallet, KeePassXC), voce "Clipping/Fireshare": mai nel config
//! né nel log.
//!
//! Senza portachiavi (es. niri senza gnome-keyring) ripiego su un file
//! cifrato con `systemd-creds --user` (systemd 256+): chiave del sistema o
//! TPM legata a utente e macchina, il file copiato altrove non si apre. Il
//! token passa per stdin/stdout, mai negli argomenti.

use std::collections::HashMap;

fn attrs() -> HashMap<&'static str, &'static str> {
    HashMap::from([("application", "clipping"), ("service", "fireshare")])
}

fn block_on<T>(f: impl std::future::Future<Output = T>) -> T {
    futures::executor::block_on(f)
}

/// Token salvato, se c'è.
pub fn token_get() -> Option<String> {
    keyring_get().or_else(creds_get).filter(|t| !t.is_empty())
}

fn keyring_get() -> Option<String> {
    block_on(async {
        let kr = oo7::Keyring::new().await.ok()?;
        let _ = kr.unlock().await;
        let items = kr.search_items(&attrs()).await.ok()?;
        let item = items.first()?;
        let _ = item.unlock().await;
        let secret = item.secret().await.ok()?;
        String::from_utf8(secret.as_bytes().to_vec()).ok()
    })
    .filter(|t| !t.is_empty())
}

/// Salva (o sostituisce) il token: portachiavi, altrimenti file cifrato.
pub fn token_set(token: &str) -> anyhow::Result<()> {
    let token = token.trim();
    match keyring_set(token) {
        Ok(()) => {
            // Una copia vecchia nel file non deve restare.
            let _ = std::fs::remove_file(creds_file());
            Ok(())
        }
        Err(k) => creds_set(token).map_err(|c| {
            anyhow::anyhow!(
                "nessun posto sicuro per il token. Portachiavi: {k:#}. \
                 File cifrato: {c:#}. Installa gnome-keyring o KWallet"
            )
        }),
    }
}

fn keyring_set(token: &str) -> anyhow::Result<()> {
    let token = token.to_string();
    block_on(async move {
        let kr = oo7::Keyring::new().await.map_err(|e| {
            anyhow::anyhow!("portachiavi non disponibile (installa gnome-keyring o KWallet): {e}")
        })?;
        let _ = kr.unlock().await;
        kr.create_item("Clipping/Fireshare", &attrs(), token.as_bytes(), true)
            .await
            .map_err(|e| anyhow::anyhow!("salvataggio nel portachiavi: {e}"))
    })
}

/// Toglie il token; nessun errore se non c'era.
pub fn token_clear() {
    let _ = std::fs::remove_file(creds_file());
    block_on(async {
        if let Ok(kr) = oo7::Keyring::new().await {
            let _ = kr.delete(&attrs()).await;
        }
    });
}

/// Nome legato al file cifrato (va ridato uguale per aprirlo).
const CREDS_NAME: &str = "clipping-fireshare";

fn creds_file() -> std::path::PathBuf {
    crate::app::app_data().join("fireshare-token.cred")
}

/// `systemd-creds --user` con `input` su stdin; stdout se riesce.
fn creds_run(args: &[&str], input: &[u8]) -> anyhow::Result<Vec<u8>> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut child = Command::new("systemd-creds")
        .args(["--user", &format!("--name={CREDS_NAME}")])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("systemd-creds non trovato: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input)?;
    }
    let out = child.wait_with_output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("systemd-creds: {}", err.trim());
    }
    Ok(out.stdout)
}

fn creds_get() -> Option<String> {
    let enc = std::fs::read(creds_file()).ok()?;
    let plain = creds_run(&["decrypt", "-", "-"], &enc).ok()?;
    String::from_utf8(plain).ok().map(|t| t.trim().to_string())
}

fn creds_set(token: &str) -> anyhow::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let enc = creds_run(&["encrypt", "-", "-"], token.as_bytes())?;
    let path = creds_file();
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    // Cifrato, ma comunque solo per l'utente.
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)?;
    f.write_all(&enc)?;
    // Prova subito che si riapre (es. servizio varlink assente).
    match creds_get() {
        Some(t) if t == token => Ok(()),
        _ => {
            let _ = std::fs::remove_file(&path);
            anyhow::bail!("il file cifrato non si riapre")
        }
    }
}
