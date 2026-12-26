//! Audio: cattura (uscita e microfono) e riproduzione per il player.
//! Windows: WASAPI. Linux: PipeWire. Stessa API sulle due piattaforme.

#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use win::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;
