//! Editor: anteprima ed export del progetto (la logica pura è in
//! `clipping_core::project` e `clipping_core::scene`).

pub mod codecs;
pub mod export;
pub mod gif;
pub mod grade;
pub mod memes;
pub mod preview;
#[cfg(windows)]
pub mod text;
#[cfg(not(windows))]
#[path = "text_linux.rs"]
pub mod text;
pub mod waves;
