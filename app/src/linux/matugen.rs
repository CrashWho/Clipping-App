//! Tema da matugen: matugen riempie il nostro template a ogni cambio di
//! sfondo e scrive `~/.config/clipping/matugen.json`; la finestra lo rilegge.
//! Senza quel file si usano i colori di DankMaterialShell
//! (`~/.cache/dms/dms-colors.json`, scritti da DMS a ogni cambio sfondo).

use std::path::PathBuf;

use serde_json::Value;

use crate::ui::theme::Palette;

/// Template per matugen (Material You → token di Clipping).
pub const TEMPLATE: &str = r#"{
  "graphite": "{{colors.surface.default.hex}}",
  "surf": "{{colors.surface_container_low.default.hex}}",
  "raised": "{{colors.surface_container_high.default.hex}}",
  "line": "{{colors.outline_variant.default.hex}}",
  "line_menu": "{{colors.outline_variant.default.hex}}",
  "line_strong": "{{colors.outline.default.hex}}",
  "bone": "{{colors.on_surface.default.hex}}",
  "muted": "{{colors.on_surface_variant.default.hex}}",
  "dim": "{{colors.on_surface_variant.default.hex}}",
  "flame": "{{colors.primary.default.hex}}",
  "flame_ink": "{{colors.on_primary.default.hex}}",
  "danger": "{{colors.error.default.hex}}"
}
"#;

fn dir() -> PathBuf {
    crate::app::config_path()
        .parent()
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// File scritto da matugen.
pub fn colors_path() -> PathBuf {
    dir().join("matugen.json")
}

/// Template da indicare a matugen (`input_path`).
pub fn template_path() -> PathBuf {
    dir().join("matugen-template.json")
}

/// Scrive il template se manca o è vecchio.
pub fn write_template() {
    let path = template_path();
    if std::fs::read_to_string(&path).ok().as_deref() != Some(TEMPLATE) {
        let _ = std::fs::create_dir_all(dir());
        if let Err(e) = std::fs::write(&path, TEMPLATE) {
            crate::log_msg(&format!("matugen: template: {e}"));
        }
    }
}

fn dms_colors() -> PathBuf {
    crate::linux::app::xdg("XDG_CACHE_HOME", ".cache").join("dms/dms-colors.json")
}

fn dms_session() -> PathBuf {
    crate::linux::app::xdg("XDG_STATE_HOME", ".local/state").join("dms/session.json")
}

/// Colori attuali: nostro file di matugen, altrimenti quelli di DMS.
pub fn load() -> Option<Palette> {
    if let Some(p) = std::fs::read_to_string(colors_path())
        .ok()
        .and_then(|t| parse(&t))
    {
        return Some(p);
    }
    let light = std::fs::read_to_string(dms_session())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.get("isLightMode")?.as_bool())
        .unwrap_or(false);
    parse_dms(&std::fs::read_to_string(dms_colors()).ok()?, light)
}

/// Ultima modifica dei file dei colori (per accorgersi dei cambi).
pub fn stamp() -> Option<std::time::SystemTime> {
    [colors_path(), dms_colors(), dms_session()]
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok()?.modified().ok())
        .max()
}

/// `dms-colors.json`: `{"colors": {"dark": {ruolo: "#rrggbb"}, "light": ...}}`.
pub fn parse_dms(text: &str, light: bool) -> Option<Palette> {
    let v: Value = serde_json::from_str(text).ok()?;
    let roles = v.get("colors")?.get(if light { "light" } else { "dark" })?;
    let h = |k| hex(roles, k);
    palette(|k| {
        h(match k {
            "graphite" => "surface",
            "surf" => "surface_container_low",
            "raised" => "surface_container_high",
            "line" | "line_menu" => "outline_variant",
            "line_strong" => "outline",
            "bone" => "on_surface",
            "muted" | "dim" => "on_surface_variant",
            "flame" => "primary",
            "flame_ink" => "on_primary",
            "danger" => "error",
            _ => return None,
        })
    })
}

fn hex(v: &Value, key: &str) -> Option<u32> {
    let s = v.get(key)?.as_str()?.trim().trim_start_matches('#');
    (s.len() == 6).then(|| u32::from_str_radix(s, 16).ok())?
}

pub fn parse(text: &str) -> Option<Palette> {
    let v: Value = serde_json::from_str(text).ok()?;
    palette(|k| hex(&v, k))
}

fn palette(h: impl Fn(&str) -> Option<u32>) -> Option<Palette> {
    let graphite = h("graphite")?;
    // Verde di "ok": matugen non ne ha uno, si sceglie dalla luce del fondo.
    let dark = luma(graphite) < 0.5;
    Some(Palette {
        graphite,
        surf: h("surf")?,
        raised: h("raised")?,
        line: h("line")?,
        line_menu: h("line_menu")?,
        line_strong: h("line_strong")?,
        bone: h("bone")?,
        muted: h("muted")?,
        dim: h("dim")?,
        flame: h("flame")?,
        flame_ink: h("flame_ink")?,
        ok: h("ok").unwrap_or(if dark { 0x5ccb8f } else { 0x1f8a52 }),
        danger: h("danger")?,
    })
}

fn luma(c: u32) -> f32 {
    let ch = |s: u32| ((c >> s) & 0xff) as f32 / 255.0;
    0.2126 * ch(16) + 0.7152 * ch(8) + 0.0722 * ch(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_filled_template() {
        let filled = TEMPLATE
            .replace("{{colors.surface.default.hex}}", "#141218")
            .replace("{{colors.primary.default.hex}}", "#D0BCFF");
        let filled = regex_fill(&filled, "#2b2930");
        let p = parse(&filled).expect("palette");
        assert_eq!(p.graphite, 0x141218);
        assert_eq!(p.flame, 0xd0bcff);
        assert_eq!(p.surf, 0x2b2930);
        assert_eq!(p.ok, 0x5ccb8f);
    }

    #[test]
    fn parses_dms_colors() {
        let t = r##"{"colors":{"dark":{"surface":"#111111","surface_container_low":"#121212",
            "surface_container_high":"#131313","outline_variant":"#141414","outline":"#151515",
            "on_surface":"#eeeeee","on_surface_variant":"#cccccc","primary":"#69b2ff",
            "on_primary":"#003055","error":"#ff0000"},"light":{}}}"##;
        let p = parse_dms(t, false).expect("palette");
        assert_eq!(p.flame, 0x69b2ff);
        assert_eq!(p.graphite, 0x111111);
        assert!(parse_dms(t, true).is_none());
    }

    #[test]
    fn rejects_unfilled_template() {
        assert!(parse(TEMPLATE).is_none());
        assert!(parse("non json").is_none());
    }

    /// Sostituisce i segnaposto rimasti con `color`.
    fn regex_fill(s: &str, color: &str) -> String {
        let mut out = String::new();
        let mut rest = s;
        while let Some(i) = rest.find("{{") {
            out.push_str(&rest[..i]);
            let j = rest[i..].find("}}").map_or(rest.len(), |j| i + j + 2);
            out.push_str(color);
            rest = &rest[j..];
        }
        out.push_str(rest);
        out
    }
}
