//! Parti solo Linux: controller, finestra in processo a parte, tasto,
//! tray, avvisi, gioco in primo piano, portachiavi e shell.

pub mod app;
pub mod foreground;
pub mod game_icon;
pub mod hotkey;
mod hotkey_wl;
pub mod ipc;
pub mod matugen;
pub mod memtrim;
pub mod secret;
pub mod shell_ops;
pub mod toast;
pub mod tray;
pub mod ui_process;
