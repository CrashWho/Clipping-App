//! Icona nella tray (StatusNotifierItem: KDE, waybar, GNOME con
//! l'estensione AppIndicator) con lo stesso menu di Windows. Senza tray
//! l'app funziona lo stesso: si apre rilanciando `clipping`.

use std::sync::mpsc::Sender;

use anyhow::{Result, anyhow};
use ksni::blocking::TrayMethods;

/// Icona: segno chiaro (pannelli scuri, i più comuni).
const ICON: &[u8] = include_bytes!("../../assets/linux/tray-32.png");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuCmd {
    Open,
    TogglePause,
    OpenFolder,
    PickScreen,
    Exit,
    AddGame,
    BlockGame,
}

/// Voci del menu sui giochi, coi nomi da mostrare.
#[derive(Debug, Default, Clone)]
pub struct GameItems {
    pub add: Option<String>,
    pub block: Option<String>,
}

struct Model {
    tip: String,
    paused: bool,
    busy: bool,
    games: GameItems,
    icon: Vec<ksni::Icon>,
    tx: Sender<MenuCmd>,
}

impl Model {
    fn send(&self, c: MenuCmd) {
        let _ = self.tx.send(c);
    }
}

fn short(name: &str) -> String {
    name.chars().take(40).collect()
}

impl ksni::Tray for Model {
    fn id(&self) -> String {
        "clipping".into()
    }

    fn title(&self) -> String {
        "Clipping".into()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        self.icon.clone()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "Clipping".into(),
            description: self.tip.clone(),
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.send(MenuCmd::Open);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        use ksni::menu::*;
        let mut items: Vec<ksni::MenuItem<Self>> = vec![
            StandardItem {
                label: "Apri Clipping".into(),
                activate: Box::new(|m: &mut Self| m.send(MenuCmd::Open)),
                ..Default::default()
            }
            .into(),
            CheckmarkItem {
                label: "Pausa buffer".into(),
                checked: self.paused,
                enabled: !self.busy,
                activate: Box::new(|m: &mut Self| m.send(MenuCmd::TogglePause)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Apri cartella clip".into(),
                activate: Box::new(|m: &mut Self| m.send(MenuCmd::OpenFolder)),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "Cambia schermo o finestra…".into(),
                activate: Box::new(|m: &mut Self| m.send(MenuCmd::PickScreen)),
                ..Default::default()
            }
            .into(),
        ];
        if self.games.add.is_some() || self.games.block.is_some() {
            items.push(MenuItem::Separator);
        }
        if let Some(n) = &self.games.add {
            items.push(
                StandardItem {
                    label: format!("Registra come gioco: {}", short(n)),
                    activate: Box::new(|m: &mut Self| m.send(MenuCmd::AddGame)),
                    ..Default::default()
                }
                .into(),
            );
        }
        if let Some(n) = &self.games.block {
            items.push(
                StandardItem {
                    label: format!("Non registrare {}", short(n)),
                    activate: Box::new(|m: &mut Self| m.send(MenuCmd::BlockGame)),
                    ..Default::default()
                }
                .into(),
            );
        }
        items.push(MenuItem::Separator);
        items.push(
            StandardItem {
                label: "Esci".into(),
                activate: Box::new(|m: &mut Self| m.send(MenuCmd::Exit)),
                ..Default::default()
            }
            .into(),
        );
        items
    }
}

/// PNG RGBA → ARGB32 big-endian come vuole StatusNotifierItem.
fn argb(png_bytes: &[u8]) -> Option<ksni::Icon> {
    let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.color_type != png::ColorType::Rgba || info.bit_depth != png::BitDepth::Eight {
        return None;
    }
    let mut data = Vec::with_capacity(buf.len());
    for px in buf[..info.buffer_size()].chunks_exact(4) {
        data.extend_from_slice(&[px[3], px[0], px[1], px[2]]);
    }
    Some(ksni::Icon {
        width: info.width as i32,
        height: info.height as i32,
        data,
    })
}

pub struct Tray {
    handle: ksni::blocking::Handle<Model>,
}

impl Tray {
    /// Registra l'icona. Errore se non c'è nessun host della tray.
    pub fn new(tip: &str, tx: Sender<MenuCmd>) -> Result<Tray> {
        let model = Model {
            tip: tip.into(),
            paused: false,
            busy: true,
            games: GameItems::default(),
            icon: argb(ICON).into_iter().collect(),
            tx,
        };
        let handle = model
            .spawn()
            .map_err(|e| anyhow!("tray non disponibile: {e}"))?;
        Ok(Tray { handle })
    }

    pub fn set_tip(&mut self, tip: &str) {
        let tip = tip.to_string();
        self.handle.update(move |m| m.tip = tip);
    }

    /// Stato del menu (pausa, avvio in corso, voci dei giochi).
    pub fn set_state(&mut self, paused: bool, busy: bool, games: GameItems) {
        self.handle.update(move |m| {
            m.paused = paused;
            m.busy = busy;
            m.games = games;
        });
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.handle.shutdown().wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_decodes() {
        let i = argb(ICON).unwrap();
        assert_eq!((i.width, i.height), (32, 32));
        assert_eq!(i.data.len(), 32 * 32 * 4);
    }
}
