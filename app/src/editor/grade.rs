//! Correzione colore verso il compositor: le LUT `.cube` si leggono una
//! volta e restano nel compositor (al massimo `MAX_LUTS`).

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use clipping_core::cube::{Cube, parse_cube};
use clipping_core::project::Grade;
use clipping_gfx::{Compositor, DrawGrade};

/// Legge e controlla un file `.cube`.
pub fn load_cube(path: &Path) -> Result<Cube, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("lettura: {e}"))?;
    parse_cube(&text)
}

fn key_of(path: &Path) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut h);
    h.finish()
}

/// LUT che non si sono caricate: non si riprova a ogni frame.
#[derive(Default)]
pub struct Luts {
    failed: HashMap<PathBuf, String>,
}

impl Luts {
    /// Parametri per il compositor; carica la LUT se manca.
    pub fn draw_grade(&mut self, g: &Grade, comp: &mut Compositor) -> DrawGrade {
        let lut = g.lut.as_deref().filter(|_| g.lut_mix > 0.0).and_then(|p| {
            let key = key_of(p);
            if comp.has_lut(key) {
                return Some(key);
            }
            if self.failed.contains_key(p) {
                return None;
            }
            let loaded = load_cube(p).and_then(|c| {
                comp.load_lut(key, c.size, (c.domain_min, c.domain_max), &c.data)
                    .map_err(|e| format!("{e:#}"))
            });
            match loaded {
                Ok(()) => Some(key),
                Err(e) => {
                    crate::log_msg(&format!("LUT {}: {e}", p.display()));
                    self.failed.insert(p.to_path_buf(), e);
                    None
                }
            }
        });
        DrawGrade {
            exposure: g.exposure,
            contrast: g.contrast,
            saturation: g.saturation,
            temperature: g.temperature,
            tint: g.tint,
            vignette: g.vignette,
            lut,
            lut_mix: g.lut_mix,
        }
    }
}
