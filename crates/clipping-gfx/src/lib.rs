//! Compositor GPU (D3D11) dell'editor: disegna i livelli della scena in una
//! texture BGRA. Le coordinate dei livelli sono in pixel del canvas (la
//! risoluzione della clip); l'uscita può essere più piccola (anteprima) e il
//! viewport la scala da solo. Gli shader si compilano all'avvio con
//! `D3DCompile` (d3dcompiler_47.dll è in Windows 10 e 11). Su Linux lo stesso
//! compositor è in wgpu (Vulkan), con lo shader tradotto in WGSL.

#[cfg(windows)]
mod d3d;
#[cfg(windows)]
pub use d3d::*;

#[cfg(target_os = "linux")]
mod wgpu_impl;
#[cfg(target_os = "linux")]
pub use wgpu_impl::*;

#[cfg(not(any(windows, target_os = "linux")))]
mod stub;
#[cfg(not(any(windows, target_os = "linux")))]
pub use stub::*;

/// Un livello da disegnare. `x`, `y` = angolo in alto a sinistra in pixel
/// del canvas; la dimensione è quella della texture per `scale`; la
/// rotazione è attorno al centro.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DrawLayer {
    pub slot: u64,
    pub x: f32,
    pub y: f32,
    pub scale: f32,
    pub rotation_deg: f32,
    pub opacity: f32,
    pub grade: DrawGrade,
    /// Colore di sfondo da rendere trasparente.
    pub key: Option<DrawKey>,
    /// Tendina: avanzamento 0→1, il livello si scopre da sinistra a destra
    /// con un bordo morbido. `None` = livello intero.
    pub wipe: Option<f32>,
}

/// Sfondo da togliere (telo verde): `color` RGB 0…1, `amount` quanto
/// togliere e `soft` quanto sfumare il bordo, 0…1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DrawKey {
    pub color: [f32; 3],
    pub amount: f32,
    pub soft: f32,
}

impl DrawKey {
    /// Parametri dello shader: colore e soglia (−1 = niente da togliere),
    /// larghezza del bordo.
    fn params(key: Option<DrawKey>) -> ([f32; 4], [f32; 4]) {
        match key {
            Some(k) => (
                [
                    k.color[0],
                    k.color[1],
                    k.color[2],
                    k.amount.clamp(0.0, 1.0) * 0.5,
                ],
                [0.01 + k.soft.clamp(0.0, 1.0) * 0.3, 0.0, 0.0, 0.0],
            ),
            None => ([0.0, 0.0, 0.0, -1.0], [0.0; 4]),
        }
    }
}

/// Correzione colore di un livello, valori come `clipping_core::project::Grade`
/// (neutri: esposizione 0, contrasto 1, saturazione 1, il resto 0). `lut` è
/// la chiave di una LUT caricata con `Compositor::load_lut`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DrawGrade {
    pub exposure: f32,
    pub contrast: f32,
    pub saturation: f32,
    pub temperature: f32,
    pub tint: f32,
    pub vignette: f32,
    pub lut: Option<u64>,
    pub lut_mix: f32,
}

impl Default for DrawGrade {
    fn default() -> DrawGrade {
        DrawGrade {
            exposure: 0.0,
            contrast: 1.0,
            saturation: 1.0,
            temperature: 0.0,
            tint: 0.0,
            vignette: 0.0,
            lut: None,
            lut_mix: 0.0,
        }
    }
}

impl DrawGrade {
    pub fn is_neutral(&self) -> bool {
        *self
            == DrawGrade {
                lut: self.lut,
                lut_mix: self.lut_mix,
                ..DrawGrade::default()
            }
            && (self.lut.is_none() || self.lut_mix <= 0.0)
    }
}

/// LUT 3D tenute in memoria dal compositor (le meno usate escono).
pub const MAX_LUTS: usize = 4;

/// `f32` → bit di un half float (arrotondamento al più vicino; fuori scala
/// satura a ±65504, sotto la minima normale va a zero: per i colori basta).
pub fn f16_bits(v: f32) -> u16 {
    let b = v.to_bits();
    let sign = ((b >> 16) & 0x8000) as u16;
    if v.is_nan() {
        return 0x7e00;
    }
    let a = v.abs();
    if a >= 65504.0 {
        return sign | 0x7bff;
    }
    if a < 6.103_515_6e-5 {
        return sign;
    }
    let exp = ((b >> 23) & 0xff) as i32 - 127 + 15;
    let man = b & 0x7f_ffff;
    // 13 bit in meno di mantissa, arrotondati.
    let mut h = ((exp as u32) << 10) | (man >> 13);
    if man & 0x1000 != 0 {
        h += 1;
    }
    sign | h.min(0x7bff) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_floats() {
        assert_eq!(f16_bits(0.0), 0);
        assert_eq!(f16_bits(1.0), 0x3c00);
        assert_eq!(f16_bits(0.5), 0x3800);
        assert_eq!(f16_bits(-2.0), 0xc000);
        assert_eq!(f16_bits(1e6), 0x7bff);
        // 0,1 ≈ 0x2e66
        assert_eq!(f16_bits(0.1), 0x2e66);
    }

    #[test]
    fn neutral_grade() {
        assert!(DrawGrade::default().is_neutral());
        let g = DrawGrade {
            lut: Some(1),
            lut_mix: 1.0,
            ..DrawGrade::default()
        };
        assert!(!g.is_neutral());
        assert!(
            !DrawGrade {
                tint: 0.1,
                ..DrawGrade::default()
            }
            .is_neutral()
        );
    }
}
