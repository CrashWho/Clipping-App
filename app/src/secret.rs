//! Token di Fireshare nel Credential Manager di Windows (Credenziali
//! generiche, voce `Clipping/Fireshare`): mai nel config né nel log.

use windows::Win32::Foundation::FILETIME;
use windows::Win32::Security::Credentials::{
    CRED_FLAGS, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree,
    CredReadW, CredWriteW,
};
use windows::core::{PWSTR, w};

const TARGET: windows::core::PCWSTR = w!("Clipping/Fireshare");

/// Token salvato, se c'è.
pub fn token_get() -> Option<String> {
    let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: `cred` riceve un buffer allocato da Windows, liberato con CredFree.
    unsafe { CredReadW(TARGET, CRED_TYPE_GENERIC, None, &mut cred) }.ok()?;
    // SAFETY: CredReadW riuscita: `cred` punta a una CREDENTIALW valida.
    let token = unsafe {
        let c = &*cred;
        // Un blob vuoto può avere puntatore nullo: niente slice in quel caso.
        let s = if c.CredentialBlob.is_null() || c.CredentialBlobSize == 0 {
            None
        } else {
            let blob = std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize);
            String::from_utf8(blob.to_vec()).ok()
        };
        CredFree(cred as *const _);
        s
    };
    token.filter(|t| !t.is_empty())
}

/// Salva (o sostituisce) il token.
pub fn token_set(token: &str) -> anyhow::Result<()> {
    let mut blob = token.trim().as_bytes().to_vec();
    let mut user: Vec<u16> = "Clipping".encode_utf16().chain(Some(0)).collect();
    let cred = CREDENTIALW {
        Flags: CRED_FLAGS(0),
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(TARGET.0 as *mut u16),
        Comment: PWSTR::null(),
        LastWritten: FILETIME::default(),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        AttributeCount: 0,
        Attributes: std::ptr::null_mut(),
        TargetAlias: PWSTR::null(),
        UserName: PWSTR(user.as_mut_ptr()),
    };
    // SAFETY: tutti i puntatori restano validi per la durata della chiamata.
    unsafe { CredWriteW(&cred, 0) }?;
    Ok(())
}

/// Toglie il token; nessun errore se non c'era.
pub fn token_clear() {
    // SAFETY: solo il nome della voce.
    let _ = unsafe { CredDeleteW(TARGET, CRED_TYPE_GENERIC, None) };
}
