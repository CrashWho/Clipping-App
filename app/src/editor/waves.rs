//! Forme d'onda delle tracce audio della timeline, lette in background.

use std::path::Path;

use clipping_core::playback::Peaks;
use clipping_media::{AudioPick, Reader, Sample};

/// Picchi ogni 10 ms della traccia audio `stream` di `path`.
pub fn read_peaks(path: &Path, stream: usize) -> anyhow::Result<Vec<u8>> {
    let mut r = Reader::open_with(path, None, false, AudioPick::Only(stream))?;
    let mut acc = Peaks::default();
    while let Some(s) = r.read()? {
        if let Sample::Audio { pcm, .. } = s {
            acc.push(&pcm);
        }
    }
    Ok(acc.finish())
}
