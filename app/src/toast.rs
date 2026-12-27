//! Notifica "Clip salvata" in alto a destra del monitor catturato.

/// Durata della clip come la mostra la notifica.
pub fn format_duration(secs: u32) -> String {
    match secs {
        60 => "Ultimo minuto".into(),
        s if s < 60 => format!("{s} s"),
        s if s % 60 == 0 => format!("{} min", s / 60),
        s => format!("{}:{:02}", s / 60, s % 60),
    }
}

/// Secondi interi (arrotondati, almeno 1) di una clip lunga `duration_us`.
pub fn clip_secs(duration_us: i64) -> u32 {
    ((duration_us.max(0) + 500_000) / 1_000_000).clamp(1, i64::from(u32::MAX)) as u32
}

/// Testo accanto a "Clip salvata": la durata, es. `1:00`.
pub fn saved_subtitle(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// Il motivo più preciso scritto per l'utente: la causa ultima, o quella
/// sopra se l'ultima è un codice di Windows o un errore di libreria.
pub fn plain_reason(e: &anyhow::Error) -> String {
    let texts: Vec<String> = e.chain().map(|c| c.to_string()).collect();
    texts
        .iter()
        .rev()
        .find(|t| !t.contains("0x") && !t.contains("rror"))
        .or(texts.last())
        .cloned()
        .unwrap_or_default()
}

/// Motivo d'errore corto per la notifica: una riga, al massimo `max` caratteri.
pub fn short_reason(reason: &str, max: usize) -> String {
    let line = reason.lines().next().unwrap_or("").trim();
    // Maiuscola: spesso è la parte finale di un messaggio più lungo.
    let mut chars = line.chars();
    let line = chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect::<String>())
        .unwrap_or_default();
    if line.chars().count() <= max {
        return line;
    }
    let cut: String = line.chars().take(max.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

#[cfg(windows)]
pub use win::{Kind, TIMER_ID, Toast};

/// Finestra layered disegnata con Direct2D/DirectWrite (ruling R4: GPUI non
/// crea finestre senza attivazione e vorrebbe il proprio loop di messaggi).
/// `WS_EX_NOACTIVATE | WS_EX_TRANSPARENT`: non ruba mai il focus al gioco e
/// lascia passare i clic.
#[cfg(windows)]
mod win {
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result};
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
    use windows::Win32::Graphics::Direct2D::Common::{
        D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
    };
    use windows::Win32::Graphics::Direct2D::{
        D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT,
        D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE,
        D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
        D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory,
    };
    use windows::Win32::Graphics::DirectWrite::{
        DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
        DWRITE_TEXT_METRICS, DWRITE_WORD_WRAPPING_NO_WRAP, DWriteCreateFactory, IDWriteFactory,
        IDWriteTextLayout,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::Win32::Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
        CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
        EnumDisplayMonitors, GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, HMONITOR,
        MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MONITORINFOEXW, MonitorFromPoint, SelectObject,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, HTTRANSPARENT, HWND_TOPMOST, KillTimer,
        MA_NOACTIVATE, RegisterClassW, SW_HIDE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
        SWP_SHOWWINDOW, SetTimer, SetWindowPos, ShowWindow, ULW_ALPHA, UpdateLayeredWindow,
        WM_MOUSEACTIVATE, WM_NCHITTEST, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };
    use windows::core::{BOOL, w};
    use windows_numerics::Vector2;

    /// Timer (sulla finestra proprietaria) che fa avanzare l'animazione.
    pub const TIMER_ID: usize = 0x7057;
    const FRAME: Duration = Duration::from_millis(15);
    // Entra scendendo di pochi pixel mentre compare, poi svanisce sul posto.
    const FADE_IN: f32 = 0.18;
    const HOLD: f32 = 1.8;
    /// Avvisi da leggere (scadenze, disco): più a lungo.
    const HOLD_LONG: f32 = 4.5;
    const FADE_OUT: f32 = 0.22;
    const RISE: f32 = 6.0;

    // Capsula su una riga, misure in pixel a 96 dpi.
    const MARGIN: f32 = 20.0;
    const PAD_L: f32 = 14.0;
    const PAD_R: f32 = 16.0;
    const CUT_W: f32 = 3.0;
    const CUT_H: f32 = 16.0;
    const GAP: f32 = 10.0;
    const CARD_H: f32 = 36.0;
    const MAX_SUB_W: f32 = 320.0;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Kind {
        Saved,
        Error,
        /// Notizia (clip in scadenza).
        Info,
        /// Avviso da leggere (disco quasi pieno).
        Warning,
    }

    fn rgba(hex: u32, a: f32) -> D2D1_COLOR_F {
        let c = |s: u32| ((hex >> s) & 0xff) as f32 / 255.0;
        D2D1_COLOR_F {
            r: c(16),
            g: c(8),
            b: c(0),
            a,
        }
    }

    /// Superficie GDI 32 bpp premoltiplicata su cui disegna il render target.
    struct Surface {
        dc: HDC,
        bitmap: HBITMAP,
        old: HGDIOBJ,
        w: i32,
        h: i32,
    }

    impl Drop for Surface {
        fn drop(&mut self) {
            // SAFETY: oggetti GDI creati da `Surface::new`.
            unsafe {
                SelectObject(self.dc, self.old);
                let _ = DeleteObject(self.bitmap.into());
                let _ = DeleteDC(self.dc);
            }
        }
    }

    impl Surface {
        fn new(w: i32, h: i32) -> Result<Surface> {
            let info = BITMAPINFO {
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
            // SAFETY: DC e bitmap restano di proprietà di `Surface`.
            unsafe {
                let dc = CreateCompatibleDC(None);
                if dc.is_invalid() {
                    anyhow::bail!("CreateCompatibleDC");
                }
                let mut bits = std::ptr::null_mut();
                let bitmap =
                    match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                        Ok(b) => b,
                        Err(e) => {
                            let _ = DeleteDC(dc);
                            return Err(e).context("CreateDIBSection");
                        }
                    };
                let old = SelectObject(dc, bitmap.into());
                Ok(Surface {
                    dc,
                    bitmap,
                    old,
                    w,
                    h,
                })
            }
        }
    }

    struct Shown {
        kind: Kind,
        title: IDWriteTextLayout,
        subtitle: IDWriteTextLayout,
        /// Larghezza del titolo e altezza della riga, in pixel.
        title_w: f32,
        text_h: f32,
        scale: f32,
        surface: Surface,
        pos: POINT,
        start: Instant,
    }

    pub struct Toast {
        hwnd: HWND,
        owner: HWND,
        dwrite: IDWriteFactory,
        target: ID2D1DCRenderTarget,
        shown: Option<Shown>,
    }

    impl Drop for Toast {
        fn drop(&mut self) {
            // SAFETY: timer e finestra creati da questo `Toast`.
            unsafe {
                let _ = KillTimer(Some(self.owner), TIMER_ID);
                let _ = DestroyWindow(self.hwnd);
            }
        }
    }

    unsafe extern "system" fn toast_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        match msg {
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
            // SAFETY: inoltro standard.
            _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
        }
    }

    impl Toast {
        /// `owner` riceve `WM_TIMER` con id [`TIMER_ID`] e deve chiamare
        /// [`Toast::tick`].
        pub fn new(owner: HWND) -> Result<Toast> {
            // SAFETY: classe e finestra registrate/create sul thread corrente.
            unsafe {
                let instance = GetModuleHandleW(None)?.into();
                let class = w!("ClippingToast");
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(toast_proc),
                    hInstance: instance,
                    lpszClassName: class,
                    ..Default::default()
                };
                RegisterClassW(&wc);
                let hwnd = CreateWindowExW(
                    WS_EX_LAYERED
                        | WS_EX_TRANSPARENT
                        | WS_EX_NOACTIVATE
                        | WS_EX_TOOLWINDOW
                        | WS_EX_TOPMOST,
                    class,
                    w!("Clipping"),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    None,
                    None,
                    Some(instance),
                    None,
                )
                .context("CreateWindowExW (notifica)")?;
                let d2d: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
                let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
                // Software: superficie minuscola, niente lavoro sulla GPU del gioco.
                let props = D2D1_RENDER_TARGET_PROPERTIES {
                    r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: 96.0,
                    dpiY: 96.0,
                    usage: D2D1_RENDER_TARGET_USAGE_NONE,
                    minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
                };
                let target = d2d.CreateDCRenderTarget(&props)?;
                target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                Ok(Toast {
                    hwnd,
                    owner,
                    dwrite,
                    target,
                    shown: None,
                })
            }
        }

        fn layout(
            &self,
            text: &str,
            weight: DWRITE_FONT_WEIGHT,
            size: f32,
        ) -> Result<(IDWriteTextLayout, f32, f32)> {
            let text: Vec<u16> = text.encode_utf16().collect();
            // SAFETY: chiamate DirectWrite con buffer validi.
            unsafe {
                let format = self.dwrite.CreateTextFormat(
                    w!("Segoe UI"),
                    None,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!("it-it"),
                )?;
                format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                let layout = self
                    .dwrite
                    .CreateTextLayout(&text, &format, 4096.0, 512.0)?;
                let mut m = DWRITE_TEXT_METRICS::default();
                layout.GetMetrics(&mut m)?;
                Ok((layout, m.widthIncludingTrailingWhitespace, m.height))
            }
        }

        /// Mostra (o rimpiazza) la notifica in alto a destra del monitor con
        /// nome GDI `monitor` (es. `\\.\DISPLAY1`), o del primario.
        pub fn show(
            &mut self,
            kind: Kind,
            title: &str,
            subtitle: &str,
            monitor: Option<&str>,
        ) -> Result<()> {
            let (area, dpi) = monitor_area(monitor);
            let scale = dpi as f32 / 96.0;
            let (title, title_w, title_h) =
                self.layout(title, DWRITE_FONT_WEIGHT_SEMI_BOLD, 13.0 * scale)?;
            let (subtitle, sub_w, _) =
                self.layout(subtitle, DWRITE_FONT_WEIGHT_NORMAL, 13.0 * scale)?;
            let sub_w = sub_w.min(MAX_SUB_W * scale);
            let w =
                ((PAD_L + CUT_W + GAP + GAP + PAD_R) * scale + title_w + sub_w + 2.0).ceil() as i32;
            let h = (CARD_H * scale).ceil() as i32;
            let surface = Surface::new(w, h)?;
            let pos = POINT {
                x: area.right - (MARGIN * scale) as i32 - w,
                y: area.top + (MARGIN * scale) as i32,
            };
            self.shown = Some(Shown {
                kind,
                title,
                subtitle,
                title_w,
                text_h: title_h,
                scale,
                surface,
                pos,
                start: Instant::now(),
            });
            // SAFETY: finestre del thread corrente.
            unsafe {
                SetTimer(Some(self.owner), TIMER_ID, FRAME.as_millis() as u32, None);
            }
            self.tick();
            if self.shown.is_none() {
                anyhow::bail!("disegno della notifica fallito");
            }
            // SAFETY: come sopra; nessuna attivazione.
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                )?;
            }
            Ok(())
        }

        /// Avanza l'animazione; a fine corsa nasconde la finestra e ferma il timer.
        pub fn tick(&mut self) {
            let Some(s) = &self.shown else {
                // SAFETY: timer della finestra proprietaria.
                let _ = unsafe { KillTimer(Some(self.owner), TIMER_ID) };
                return;
            };
            let t = s.start.elapsed().as_secs_f32();
            let hold = match s.kind {
                Kind::Saved | Kind::Error => HOLD,
                Kind::Info | Kind::Warning => HOLD_LONG,
            };
            // (avanzamento dell'entrata 0..1, opacità 0..1)
            let (enter, alpha) = if t < FADE_IN {
                let e = 1.0 - (1.0 - t / FADE_IN).powi(3);
                (e, e)
            } else if t < FADE_IN + hold {
                (1.0, 1.0)
            } else if t < FADE_IN + hold + FADE_OUT {
                let p = (t - FADE_IN - hold) / FADE_OUT;
                (1.0, 1.0 - p * p)
            } else {
                self.shown = None;
                // SAFETY: finestra e timer di questo `Toast`.
                unsafe {
                    let _ = KillTimer(Some(self.owner), TIMER_ID);
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
                return;
            };
            if let Err(e) = self.draw(enter).and_then(|()| self.present(enter, alpha)) {
                crate::log_msg(&format!("notifica: {e:#}"));
                self.shown = None;
                // SAFETY: come sopra.
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
            }
        }

        /// Disegna la capsula; il taglio arancio cresce con `enter` (0..1).
        fn draw(&self, enter: f32) -> Result<()> {
            let Some(s) = &self.shown else {
                return Ok(());
            };
            let k = s.scale;
            let (w, h) = (s.surface.w as f32, s.surface.h as f32);
            let rt = &self.target;
            // SAFETY: render target legato alla DIB di `s.surface`, viva qui.
            unsafe {
                rt.BindDC(
                    s.surface.dc,
                    &RECT {
                        left: 0,
                        top: 0,
                        right: s.surface.w,
                        bottom: s.surface.h,
                    },
                )?;
                rt.BeginDraw();
                rt.Clear(Some(&rgba(0, 0.0)));

                let card = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: 0.5,
                        top: 0.5,
                        right: w - 0.5,
                        bottom: h - 0.5,
                    },
                    radiusX: h / 2.0,
                    radiusY: h / 2.0,
                };
                let bg = rt.CreateSolidColorBrush(&rgba(0x17181d, 0.92), None)?;
                rt.FillRoundedRectangle(&card, &bg);
                let border = rt.CreateSolidColorBrush(&rgba(0xffffff, 0.08), None)?;
                rt.DrawRoundedRectangle(&card, &border, 1.0, None);

                // Il taglio: barretta arancio (rossa in errore) che si allunga.
                let accent = match s.kind {
                    Kind::Saved => 0xff6b2c,
                    Kind::Error | Kind::Warning => 0xff6470,
                    Kind::Info => 0xf2ece4,
                };
                let x0 = 1.0 + PAD_L * k;
                let half = CUT_H * k / 2.0 * enter.max(0.15);
                let cut = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: x0,
                        top: h / 2.0 - half,
                        right: x0 + CUT_W * k,
                        bottom: h / 2.0 + half,
                    },
                    radiusX: CUT_W * k / 2.0,
                    radiusY: CUT_W * k / 2.0,
                };
                let brush = rt.CreateSolidColorBrush(&rgba(accent, 1.0), None)?;
                rt.FillRoundedRectangle(&cut, &brush);

                // Testo su una riga: titolo pieno, dettaglio attenuato.
                let tx = x0 + (CUT_W + GAP) * k;
                let ty = (h - s.text_h) / 2.0;
                let clip = D2D_RECT_F {
                    left: tx,
                    top: 0.0,
                    right: w - PAD_R * k,
                    bottom: h,
                };
                rt.PushAxisAlignedClip(
                    &clip,
                    windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                );
                let bone = rt.CreateSolidColorBrush(&rgba(0xeee6da, 1.0), None)?;
                rt.DrawTextLayout(
                    Vector2::new(tx, ty),
                    &s.title,
                    &bone,
                    D2D1_DRAW_TEXT_OPTIONS_NONE,
                );
                let muted = rt.CreateSolidColorBrush(&rgba(0xa19ea3, 1.0), None)?;
                rt.DrawTextLayout(
                    Vector2::new(tx + s.title_w + GAP * k, ty),
                    &s.subtitle,
                    &muted,
                    D2D1_DRAW_TEXT_OPTIONS_NONE,
                );
                rt.PopAxisAlignedClip();
                rt.EndDraw(None, None)?;
            }
            Ok(())
        }

        fn present(&self, enter: f32, alpha: f32) -> Result<()> {
            let Some(s) = &self.shown else {
                return Ok(());
            };
            let pos = POINT {
                x: s.pos.x,
                y: s.pos.y - ((1.0 - enter) * RISE * s.scale).round() as i32,
            };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            // SAFETY: DC sorgente valida per la durata della chiamata.
            unsafe {
                UpdateLayeredWindow(
                    self.hwnd,
                    None,
                    Some(&pos),
                    Some(&SIZE {
                        cx: s.surface.w,
                        cy: s.surface.h,
                    }),
                    Some(s.surface.dc),
                    Some(&POINT::default()),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                )
                .context("UpdateLayeredWindow")
            }
        }
    }

    /// Rettangolo e dpi del monitor con nome GDI `name`, o del primario.
    fn monitor_area(name: Option<&str>) -> (RECT, u32) {
        unsafe extern "system" fn collect(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
            // SAFETY: `data` è il `Vec` passato da `monitor_area`.
            unsafe { (*(data.0 as *mut Vec<HMONITOR>)).push(m) };
            true.into()
        }
        // SAFETY: il `Vec` vive per tutta l'enumerazione sincrona.
        unsafe {
            let mut all: Vec<HMONITOR> = Vec::new();
            let _ = EnumDisplayMonitors(None, None, Some(collect), LPARAM(&raw mut all as isize));
            let info = |m: HMONITOR| {
                let mut mi = MONITORINFOEXW::default();
                mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
                GetMonitorInfoW(m, (&raw mut mi).cast::<MONITORINFO>())
                    .as_bool()
                    .then_some(mi)
            };
            let wanted = name.and_then(|name| {
                all.iter().copied().find_map(|m| {
                    let mi = info(m)?;
                    let len = mi.szDevice.iter().position(|c| *c == 0).unwrap_or(0);
                    (String::from_utf16_lossy(&mi.szDevice[..len]) == name).then_some((m, mi))
                })
            });
            let (m, mi) = match wanted {
                Some(x) => x,
                None => {
                    let m = MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY);
                    (m, info(m).unwrap_or_default())
                }
            };
            let (mut dx, mut dy) = (96, 96);
            if GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dx, &mut dy).is_err() {
                dx = 96;
            }
            (mi.monitorInfo.rcMonitor, dx)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_duration_values() {
        assert_eq!(format_duration(30), "30 s");
        assert_eq!(format_duration(60), "Ultimo minuto");
        assert_eq!(format_duration(90), "1:30");
        assert_eq!(format_duration(600), "10 min");
    }

    #[test]
    fn plain_reason_skips_technical_causes() {
        use anyhow::{Context, anyhow};
        let e = Err::<(), _>(anyhow!("ZBus Error: no such file"))
            .context("portale non disponibile")
            .context("avvio cattura")
            .unwrap_err();
        assert_eq!(plain_reason(&e), "portale non disponibile");
        assert_eq!(plain_reason(&anyhow!("buffer vuoto")), "buffer vuoto");
        let only = anyhow!("Element not found (0x80070490)");
        assert_eq!(plain_reason(&only), "Element not found (0x80070490)");
    }

    #[test]
    fn short_reason_values() {
        assert_eq!(short_reason("buffer vuoto", 60), "Buffer vuoto");
        assert_eq!(short_reason("riga uno\nriga due", 60), "Riga uno");
        assert_eq!(short_reason("abcdefghij", 6), "Abcde…");
        assert_eq!(short_reason("àèìòù àèìòù", 7), "Àèìòù…");
    }

    #[test]
    fn clip_secs_rounds_real_duration() {
        assert_eq!(clip_secs(1_999_920), 2);
        assert_eq!(clip_secs(59_983_400), 60);
        assert_eq!(clip_secs(4_400_000), 4);
        assert_eq!(clip_secs(100_000), 1);
        assert_eq!(clip_secs(0), 1);
    }

    #[test]
    fn saved_subtitle_values() {
        assert_eq!(saved_subtitle(60), "1:00");
        assert_eq!(saved_subtitle(90), "1:30");
        assert_eq!(saved_subtitle(5), "0:05");
    }
}
