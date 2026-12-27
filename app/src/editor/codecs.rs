//! Codec che la scheda video sa scrivere: si prova ad aprire l'encoder la
//! prima volta che serve.

use std::sync::Mutex;

use clipping_core::config::{Codec, EncoderDevice};
use clipping_core::media_math::encoder_codec;
use clipping_media::VideoEncoder;

static MISSING: Mutex<Option<Vec<Codec>>> = Mutex::new(None);

fn state() -> std::sync::MutexGuard<'static, Option<Vec<Codec>>> {
    MISSING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Codec non disponibili; vuoto finché [`probe`] non ha finito.
pub fn missing() -> Vec<Codec> {
    state().clone().unwrap_or_default()
}

pub fn known() -> bool {
    state().is_some()
}

/// Da provare: mai fatto, o qualcosa non andava. Può essere un problema
/// passeggero (encoder tutti occupati), quindi un "no" si ricontrolla.
pub fn needs_probe() -> bool {
    state().as_ref().is_none_or(|m| !m.is_empty())
}

/// Prova HEVC e AV1 (H.264 c'è sempre, al peggio su CPU). Lento: non dal
/// thread della finestra.
pub fn probe() {
    let missing: Vec<Codec> = [Codec::Hevc, Codec::Av1]
        .into_iter()
        .filter(|c| !works(*c))
        .collect();
    crate::log_msg(&format!("export: codec non disponibili: {missing:?}"));
    *state() = Some(missing);
}

/// L'encoder ripiega da solo su un altro codec: conta quello che si apre.
fn works(codec: Codec) -> bool {
    #[cfg(windows)]
    let Ok(device) = clipping_gfx::create_device() else {
        return false;
    };
    #[cfg(windows)]
    let gpu = &device;
    #[cfg(not(windows))]
    let gpu = None;
    VideoEncoder::new(gpu, 1280, 720, 30, codec, 8_000, EncoderDevice::Gpu)
        .is_ok_and(|e| encoder_codec(e.name()) == Some(codec))
}
