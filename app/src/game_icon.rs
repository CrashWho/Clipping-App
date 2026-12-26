//! Icona del gioco: estratta dal suo .exe e salvata come PNG, per mostrarla
//! nella libreria al posto della sigla.

use std::ffi::c_void;
use std::path::Path;

use anyhow::{Context, Result, bail};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
    GetObjectW, HGDIOBJ, ReleaseDC,
};
use windows::Win32::UI::Shell::SHDefExtractIconW;
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, HICON, ICONINFO};
use windows::core::HSTRING;

/// Lato dell'icona richiesta in pixel.
const SIZE: u32 = 128;

/// Salva in `out` l'icona principale di `exe`. Non fa nulla se c'è già.
pub fn save_exe_icon(exe: &Path, out: &Path) -> Result<()> {
    if out.exists() {
        return Ok(());
    }
    let (w, h, rgba) = extract(exe)?;
    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = out.with_extension("png.tmp");
    {
        let file = std::fs::File::create(&tmp)?;
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()?.write_image_data(&rgba)?;
    }
    std::fs::rename(&tmp, out).context("rinomina icona")?;
    Ok(())
}

fn extract(exe: &Path) -> Result<(u32, u32, Vec<u8>)> {
    let mut icon = HICON::default();
    // SAFETY: percorso valido per la chiamata; l'icona è nostra e va distrutta.
    unsafe {
        SHDefExtractIconW(
            &HSTRING::from(exe.as_os_str()),
            0,
            0,
            Some(&mut icon),
            None,
            SIZE,
        )
    }
    .ok()
    .context("estrazione icona")?;
    let result = pixels(icon);
    // SAFETY: icona creata sopra.
    let _ = unsafe { DestroyIcon(icon) };
    result
}

fn pixels(icon: HICON) -> Result<(u32, u32, Vec<u8>)> {
    let mut info = ICONINFO::default();
    // SAFETY: `info` riceve due bitmap che liberiamo sotto.
    unsafe { GetIconInfo(icon, &mut info) }.context("GetIconInfo")?;
    let color = info.hbmColor;
    let result = (|| {
        if color.is_invalid() {
            bail!("icona senza colori");
        }
        let mut bm = BITMAP::default();
        // SAFETY: `bm` ha la dimensione dichiarata.
        let n = unsafe {
            GetObjectW(
                HGDIOBJ(color.0),
                size_of::<BITMAP>() as i32,
                Some(&mut bm as *mut BITMAP as *mut c_void),
            )
        };
        if n == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
            bail!("bitmap dell'icona non valida");
        }
        let (w, h) = (bm.bmWidth, bm.bmHeight);
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut buf = vec![0u8; (w * h * 4) as usize];
        // SAFETY: DC dello schermo, rilasciato subito; `buf` contiene w*h pixel a 32 bit.
        let lines = unsafe {
            let dc = GetDC(None);
            let lines = GetDIBits(
                dc,
                color,
                0,
                h as u32,
                Some(buf.as_mut_ptr() as *mut c_void),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            ReleaseDC(None, dc);
            lines
        };
        if lines == 0 {
            bail!("GetDIBits fallita");
        }
        // BGRA → RGBA; le icone vecchie senza alfa diventano opache.
        let has_alpha = buf.chunks_exact(4).any(|p| p[3] != 0);
        for p in buf.chunks_exact_mut(4) {
            p.swap(0, 2);
            if !has_alpha {
                p[3] = 255;
            }
        }
        Ok((w as u32, h as u32, buf))
    })();
    // SAFETY: bitmap restituite da GetIconInfo, nostre.
    unsafe {
        if !info.hbmColor.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(info.hbmColor.0));
        }
        if !info.hbmMask.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(info.hbmMask.0));
        }
    }
    result
}
