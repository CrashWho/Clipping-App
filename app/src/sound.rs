//! Suoni di conferma incorporati nell'eseguibile, riprodotti in modo
//! asincrono al volume configurato.

/// Suono di clip salvata.
pub const SAVED: &[u8] = include_bytes!("../assets/saved.wav");
/// Suono di errore.
pub const ERROR: &[u8] = include_bytes!("../assets/error.wav");

/// Formato PCM di un WAV: (canali, campioni al secondo, bit per campione).
fn pcm_format(wav: &[u8]) -> Option<(u16, u32, u16)> {
    let (fmt, _) = chunk(wav, b"fmt ")?;
    let le16 = |i: usize| u16::from_le_bytes([fmt[i], fmt[i + 1]]);
    if fmt.len() < 16 || le16(0) != 1 {
        return None; // solo PCM intero
    }
    let rate = u32::from_le_bytes(fmt[4..8].try_into().ok()?);
    Some((le16(2), rate, le16(14)))
}

/// Contenuto e posizione del primo chunk `id` di un file RIFF/WAVE.
fn chunk<'a>(wav: &'a [u8], id: &[u8; 4]) -> Option<(&'a [u8], usize)> {
    if wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12;
    while pos + 8 <= wav.len() {
        let len = u32::from_le_bytes(wav[pos + 4..pos + 8].try_into().ok()?) as usize;
        let start = pos + 8;
        let end = start.checked_add(len)?.min(wav.len());
        if &wav[pos..pos + 4] == id {
            return Some((&wav[start..end], start));
        }
        pos = start + len + (len & 1);
    }
    None
}

/// Copia di un WAV PCM 16 bit con i campioni scalati di `volume` (0..=1).
#[cfg_attr(not(windows), allow(dead_code))]
pub fn scaled_wav(wav: &[u8], volume: f32) -> Option<Vec<u8>> {
    let (_, _, bits) = pcm_format(wav)?;
    if bits != 16 {
        return None;
    }
    let (data, start) = chunk(wav, b"data")?;
    let gain = volume.clamp(0.0, 1.0);
    let mut out = wav.to_vec();
    for (i, s) in data.chunks_exact(2).enumerate() {
        let v = f32::from(i16::from_le_bytes([s[0], s[1]])) * gain;
        let o = start + 2 * i;
        out[o..o + 2].copy_from_slice(&(v.round() as i16).to_le_bytes());
    }
    Some(out)
}

#[cfg(windows)]
pub use win::play;

#[cfg(windows)]
mod win {
    use std::sync::Mutex;

    use windows::Win32::Media::Audio::{
        PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT, SND_SYNC,
    };
    use windows::core::PCWSTR;

    /// Il WAV in riproduzione: con `SND_MEMORY | SND_ASYNC` Windows legge dal
    /// buffer mentre suona, quindi resta qui finché il suono successivo non
    /// ferma il precedente.
    static PLAYING: Mutex<Vec<u8>> = Mutex::new(Vec::new());

    /// Riproduce `wav` (uno dei suoni incorporati) senza bloccare.
    pub fn play(wav: &'static [u8], volume: f32) {
        let Some(scaled) = super::scaled_wav(wav, volume) else {
            crate::log_msg("suono: WAV non valido");
            return;
        };
        let mut playing = PLAYING.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: `PlaySoundW(NULL)` ferma il suono in corso prima che il suo
        // buffer venga sostituito; il nuovo buffer vive in `PLAYING`.
        unsafe {
            let _ = PlaySoundW(PCWSTR::null(), None, SND_SYNC);
            *playing = scaled;
            let ok = PlaySoundW(
                PCWSTR(playing.as_ptr().cast()),
                None,
                SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
            );
            if !ok.as_bool() {
                crate::log_msg("suono: PlaySoundW fallita");
            }
        }
    }
}

/// Campioni mono 48 kHz di un WAV PCM 16 bit → stereo f32 interleaved.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn stereo_f32(wav: &[u8], volume: f32) -> Option<Vec<f32>> {
    let (channels, rate, bits) = pcm_format(wav)?;
    if bits != 16 || rate != 48_000 || channels == 0 {
        return None;
    }
    let (data, _) = chunk(wav, b"data")?;
    let gain = volume.clamp(0.0, 1.0) / 32768.0;
    let frames = data.chunks_exact(2 * channels as usize);
    let mut out = Vec::with_capacity(frames.len() * 2);
    for f in frames {
        let l = f32::from(i16::from_le_bytes([f[0], f[1]])) * gain;
        let r = if channels > 1 {
            f32::from(i16::from_le_bytes([f[2], f[3]])) * gain
        } else {
            l
        };
        out.push(l);
        out.push(r);
    }
    Some(out)
}

#[cfg(target_os = "linux")]
pub use linux::play;

#[cfg(target_os = "linux")]
mod linux {
    use std::sync::Mutex;

    /// Uscita del suono in corso: il successivo la ferma.
    static PLAYING: Mutex<Option<clipping_audio::AudioOut>> = Mutex::new(None);

    /// Riproduce `wav` (uno dei suoni incorporati) senza bloccare.
    pub fn play(wav: &'static [u8], volume: f32) {
        let Some(pcm) = super::stereo_f32(wav, volume) else {
            crate::log_msg("suono: WAV non valido");
            return;
        };
        let _ = std::thread::Builder::new()
            .name("clipping-sound".into())
            .spawn(move || {
                let mut playing = PLAYING.lock().unwrap_or_else(|e| e.into_inner());
                // Il suono precedente si ferma (drop dell'uscita).
                *playing = None;
                let out = match clipping_audio::AudioOut::start() {
                    Ok(o) => o,
                    Err(e) => {
                        crate::log_msg(&format!("suono: {e:#}"));
                        return;
                    }
                };
                out.push(&pcm);
                out.resume();
                let secs = pcm.len() as f64 / 2.0 / 48_000.0;
                *playing = Some(out);
                drop(playing);
                // Chiude l'uscita dopo il suono (più il buffer di PipeWire).
                std::thread::sleep(std::time::Duration::from_secs_f64(secs + 0.3));
                let mut playing = PLAYING.lock().unwrap_or_else(|e| e.into_inner());
                if playing.as_ref().is_some_and(|o| o.queued_us() == 0) {
                    *playing = None;
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_from_mono() {
        let pcm = stereo_f32(SAVED, 1.0).unwrap();
        assert_eq!(pcm.len() % 2, 0);
        assert!(pcm.iter().all(|v| v.abs() <= 1.0));
        assert!(pcm.chunks_exact(2).all(|f| f[0] == f[1]));
    }

    fn samples(wav: &[u8]) -> Vec<i16> {
        let (data, _) = chunk(wav, b"data").unwrap();
        data.chunks_exact(2)
            .map(|s| i16::from_le_bytes([s[0], s[1]]))
            .collect()
    }

    #[test]
    fn embedded_sounds_format() {
        for wav in [SAVED, ERROR] {
            assert_eq!(pcm_format(wav), Some((1, 48_000, 16)));
            let n = samples(wav).len();
            assert!(n > 0 && n < 48_000 * 4 / 10, "durata {n} campioni");
        }
    }

    #[test]
    fn scaled_wav_volume() {
        let orig = samples(SAVED);
        let half = samples(&scaled_wav(SAVED, 0.5).unwrap());
        assert_eq!(orig.len(), half.len());
        for (o, h) in orig.iter().zip(&half) {
            assert!((f32::from(*o) * 0.5 - f32::from(*h)).abs() <= 0.5);
        }
        let full = scaled_wav(SAVED, 1.0).unwrap();
        assert_eq!(full, SAVED);
        assert!(
            samples(&scaled_wav(SAVED, 0.0).unwrap())
                .iter()
                .all(|s| *s == 0)
        );
    }

    #[test]
    fn scaled_wav_rejects_garbage() {
        assert_eq!(scaled_wav(b"", 1.0), None);
        assert_eq!(scaled_wav(b"RIFF\0\0\0\0WAVEjunk", 1.0), None);
    }
}
