//! Codec che la scheda video sa scrivere: si prova ad aprire l'encoder, una
//! volta per avvio, la prima volta che serve.

use std::sync::OnceLock;

use clipping_core::config::{Codec, EncoderDevice};
use clipping_core::media_math::encoder_codec;
use clipping_media::VideoEncoder;

static MISSING: OnceLock<Vec<Codec>> = OnceLock::new();

/// Codec non disponibili; vuoto finché [`probe`] non ha finito.
pub fn missing() -> &'static [Codec] {
    MISSING.get().map_or(&[], Vec::as_slice)
}

pub fn known() -> bool {
    MISSING.get().is_some()
}

/// Prova HEVC e AV1 (H.264 c'è sempre, al peggio su CPU). Lento la prima
/// volta: non dal thread della finestra.
pub fn probe() {
    MISSING.get_or_init(|| {
        let missing: Vec<Codec> = [Codec::Hevc, Codec::Av1]
            .into_iter()
            .filter(|c| !works(*c))
            .collect();
        crate::log_msg(&format!("export: codec non disponibili: {missing:?}"));
        missing
    });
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
