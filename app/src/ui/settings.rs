//! Pagina Impostazioni: sottomenu a sinistra e modulo della sezione scelta.
//! Ogni modifica salva `config.toml` dopo 500 ms e avvisa la tray.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use clipping_core::config::RECORD_HEIGHTS;
use clipping_core::config::{AudioMode, Codec, Config, DeviceChoice, EncoderDevice};
use clipping_core::library::{Clip, fmt_duration, fmt_size};
use clipping_core::media_math::{ram_estimate_bytes, record_size};
use clipping_core::naming::sanitize_dir;
use gpui::{
    AnyElement, AppContext, Bounds, Context, Entity, Focusable, FontWeight, InteractiveElement,
    IntoElement, ParentElement, PathPromptOptions, Pixels, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, div, prelude::FluentBuilder,
    px, svg,
};

use super::input::{InputEvent, TextInput};
use super::shell::{Root, kbd};
use super::widgets::{
    button, dropdown, fraction_at, row, segmented, segmented_with, slider, toggle,
};
use super::{Ui, theme};
use crate::app::config_path;
use crate::bridge::{Bridge, TrayCmd};
use crate::engine::{audio_tracks, default_save_root};
use crate::library::Job;
use crate::ui_logic::{device_options, encoder_label, hotkey_text, parse_value, snap};

/// Larghezza minima dei blocchi di Registrazione: sotto vanno a capo.
const TILE_MIN_W: gpui::Pixels = gpui::px(240.);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Recording,
    Audio,
    Hotkey,
    Saving,
    Space,
    Fireshare,
    Games,
    App,
}

impl Section {
    const ALL: [Section; 8] = [
        Section::Recording,
        Section::Audio,
        Section::Hotkey,
        Section::Saving,
        Section::Space,
        Section::Fireshare,
        Section::Games,
        Section::App,
    ];

    fn label(self) -> &'static str {
        match self {
            Section::Recording => "Registrazione",
            Section::Audio => "Audio",
            Section::Hotkey => "Tasto e notifiche",
            Section::Saving => "Salvataggio",
            Section::Space => "Spazio",
            Section::Fireshare => "Fireshare",
            Section::Games => "Giochi",
            Section::App => "App",
        }
    }
}

/// Slider trascinabili.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Knob {
    Buffer,
    Bitrate,
    Volume,
    /// Limite della pulizia automatica (GB).
    Cleanup,
}

impl Knob {
    /// Minimo, massimo e passo.
    fn range(self) -> (u32, u32, u32) {
        match self {
            Knob::Buffer => (30, 600, 10),
            Knob::Bitrate => (5, 80, 1),
            Knob::Volume => (0, 100, 5),
            Knob::Cleanup => clipping_core::cleanup::LIMIT_GB,
        }
    }

    fn get(self, cfg: &Config) -> u32 {
        match self {
            Knob::Buffer => cfg.buffer_secs,
            Knob::Bitrate => cfg.bitrate_mbps,
            Knob::Volume => (cfg.sound_volume * 100.0).round() as u32,
            Knob::Cleanup => cfg.cleanup_gb,
        }
    }

    fn set(self, cfg: &mut Config, v: u32) {
        match self {
            Knob::Buffer => cfg.buffer_secs = v,
            Knob::Bitrate => cfg.bitrate_mbps = v,
            Knob::Volume => cfg.sound_volume = v as f32 / 100.0,
            Knob::Cleanup => cfg.cleanup_gb = v,
        }
    }

    fn fraction(self, cfg: &Config) -> f32 {
        let (min, max, _) = self.range();
        (self.get(cfg).saturating_sub(min)) as f32 / (max - min) as f32
    }
}

pub struct Settings {
    pub section: Section,
    pub cfg: Config,
    autostart: bool,
    /// Menu a tendina aperto (per id).
    pub open_menu: Option<&'static str>,
    /// Dispositivi audio attivi (ID, nome), letti all'apertura.
    outputs: Vec<(String, String)>,
    inputs: Vec<(String, String)>,
    /// Schede video presenti (nomi DXGI), lette all'apertura.
    gpus: Vec<String>,
    /// Risoluzione del monitor registrato, letta all'apertura: le altezze
    /// uguali o sopra sono in grigio (niente ingrandimento).
    monitor_size: Option<(u32, u32)>,
    /// Cartella delle clip all'ultimo salvataggio.
    saved_root: PathBuf,
    pub drag: Option<Knob>,
    /// Valore che si sta scrivendo da tastiera, col suo campo.
    pub(super) editing: Option<(Knob, Entity<TextInput>, Subscription)>,
    tracks: [Rc<Cell<Bounds<Pixels>>>; 4],
    save_task: Option<Task<()>>,
    pending: bool,
    /// Gruppo "Avanzate" di Registrazione aperto.
    advanced_open: bool,
    bridge: Arc<Bridge>,
    pub(super) fs: super::fireshare_form::FireshareForm,
    /// Attesa del nuovo tasto per salvare: il campo ha il focus.
    capture: Option<gpui::FocusHandle>,
    /// Gioco che si sta rinominando (eseguibile), col suo campo.
    rename: Option<(String, Entity<TextInput>, Subscription)>,
    /// Ricerca della sezione Giochi (creata alla prima apertura), col filtro.
    games_search: Option<(Entity<TextInput>, Subscription)>,
    games_filter: GameFilter,
    pub(super) space: super::space::SpaceView,
}

/// Tema scelto: scuro/chiaro e, su Linux, i colori di matugen.
pub(super) fn apply_theme(cfg: &Config) {
    theme::set_light(cfg.light_theme);
    #[cfg(target_os = "linux")]
    {
        use crate::linux::matugen;
        if cfg.matugen_theme {
            matugen::write_template();
            theme::set_custom(matugen::load());
        } else {
            theme::set_custom(None);
        }
    }
}

/// Dispositivi audio collegati ora: (id, nome).
fn device_pairs(mic: bool) -> Vec<(String, String)> {
    let v = if mic {
        clipping_audio::list_inputs()
    } else {
        clipping_audio::list_outputs()
    };
    v.into_iter().map(|d| (d.id, d.name)).collect()
}

impl Settings {
    /// `cleanup`: limite della pulizia automatica se è accesa.
    pub fn load(bridge: Arc<Bridge>, cleanup: Option<u32>) -> Settings {
        let mut cfg = Config::load(&config_path());
        cfg.cleanup_gb = cleanup.unwrap_or(cfg.cleanup_gb);
        let saved_root = cfg.save_root.clone().unwrap_or_else(default_save_root);
        apply_theme(&cfg);
        let monitor_size = recorded_monitor_size(&cfg);
        Settings {
            section: Section::Recording,
            cfg,
            autostart: crate::autostart::autostart_get(),
            open_menu: None,
            outputs: device_pairs(false),
            inputs: device_pairs(true),
            gpus: clipping_media::list_gpus()
                .into_iter()
                .map(|(_, g)| g.name)
                .collect(),
            monitor_size,
            saved_root,
            drag: None,
            editing: None,
            tracks: Default::default(),
            save_task: None,
            pending: false,
            advanced_open: false,
            bridge,
            fs: super::fireshare_form::FireshareForm::load(),
            capture: None,
            rename: None,
            games_search: None,
            games_filter: GameFilter::All,
            space: Default::default(),
        }
    }

    /// Limite della pulizia da mandare alla libreria, se è accesa e diverso.
    pub(super) fn new_limit(&self, lib: &crate::library::LibraryService) -> Option<u32> {
        let on = lib.cleanup().limit?;
        (on != self.cfg.cleanup_gb).then_some(self.cfg.cleanup_gb)
    }

    fn track(&self, k: Knob) -> Rc<Cell<Bounds<Pixels>>> {
        self.tracks[k as usize].clone()
    }

    /// Scrive il config e avvisa la tray. Ritorna la nuova cartella se è cambiata.
    fn flush(&mut self) -> Option<PathBuf> {
        if !self.pending {
            return None;
        }
        self.pending = false;
        // Scelte dall'editor e dalla tray, non da qui: si tiene il disco.
        let disk = Config::load(&config_path());
        self.cfg.editor_preview = disk.editor_preview;
        self.cfg.player_volume = disk.player_volume;
        self.cfg.game_names = disk.game_names;
        self.cfg.blocked_apps = disk.blocked_apps;
        self.cfg.renamed = disk.renamed;
        self.cfg.seen_games = disk.seen_games;
        self.cfg.last_played = disk.last_played;
        if let Err(e) = self.cfg.save(&config_path()) {
            crate::log_msg(&format!("config: salvataggio: {e}"));
            return None;
        }
        self.bridge.to_tray(TrayCmd::ConfigChanged);
        let root = self.cfg.save_root.clone().unwrap_or_else(default_save_root);
        (root != self.saved_root).then(|| {
            self.saved_root = root.clone();
            root
        })
    }
}

impl Drop for Settings {
    /// Finestra chiusa prima dei 500 ms: si salva subito.
    fn drop(&mut self) {
        self.flush();
    }
}

impl Root {
    /// Applica una modifica al config e programma il salvataggio.
    pub(super) fn change(&mut self, f: impl FnOnce(&mut Config), cx: &mut Context<Self>) {
        let before = self.settings.cfg.clone();
        f(&mut self.settings.cfg);
        self.settings.cfg = self.settings.cfg.clone().normalized();
        if self.settings.cfg == before {
            return;
        }
        apply_theme(&self.settings.cfg);
        self.settings.pending = true;
        cx.notify();
        self.settings.save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(500))
                .await;
            let _ = this.update(cx, |r, cx| r.flush_settings(cx));
        }));
    }

    fn flush_settings(&mut self, cx: &mut Context<Self>) {
        let root = self.settings.flush();
        let lib = cx.global::<Ui>().library.clone();
        if let Some(gb) = self.settings.new_limit(&lib) {
            lib.send(Job::SetLimit(gb));
        }
        cx.global_mut::<Ui>().fireshare_ready = super::fireshare_ready();
        if let Some(root) = root {
            let ui = cx.global_mut::<Ui>();
            ui.root = root.clone();
            ui.library.send(Job::Refresh(root));
        }
    }

    fn drag_to(&mut self, k: Knob, x: Pixels, cx: &mut Context<Self>) {
        let (min, max, step) = k.range();
        let f = fraction_at(self.settings.track(k).get(), x);
        let v = snap(min as f32 + f * (max - min) as f32, min, max, step);
        self.change(|c| k.set(c, v), cx);
    }

    /// Movimento del mouse sulla finestra: aggiorna lo slider trascinato.
    pub(super) fn settings_mouse_move(&mut self, x: Pixels, pressed: bool, cx: &mut Context<Self>) {
        match (self.settings.drag, pressed) {
            (Some(k), true) => self.drag_to(k, x, cx),
            (Some(_), false) => self.settings.drag = None,
            _ => {}
        }
    }

    pub(super) fn settings_mouse_up(&mut self) {
        self.settings.drag = None;
    }

    /// Valore sopra lo slider: con un clic diventa un campo da tastiera.
    fn value_field(
        &mut self,
        k: Knob,
        shown: String,
        range: &str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let value: AnyElement = match &self.settings.editing {
            Some((ek, input, _)) if *ek == k => div()
                .w(px(130.))
                .h(px(26.))
                .px(px(8.))
                .flex()
                .items_center()
                .rounded(px(6.))
                .bg(theme::graphite())
                .border_1()
                .border_color(theme::bone())
                .font_family(theme::MONO)
                .child(input.clone())
                .into_any_element(),
            _ => div()
                .id(SharedString::from(format!("value-{k:?}")))
                .px(px(6.))
                .ml(px(-6.))
                .rounded(px(6.))
                .border_1()
                .border_color(gpui::transparent_black())
                .cursor_text()
                .hover(|st| st.border_color(theme::line()))
                .font_family(theme::MONO)
                .font_weight(FontWeight::MEDIUM)
                .text_size(px(15.))
                .child(shown)
                .tooltip(super::shell::tip("Clic per scrivere il valore"))
                .on_click(cx.listener(move |this, _, window, cx| this.start_typing(k, window, cx)))
                .into_any_element(),
        };
        div()
            .flex()
            .justify_between()
            .items_end()
            .child(value)
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(theme::dim())
                    .child(range.to_string()),
            )
            .into_any_element()
    }

    pub(super) fn start_typing(&mut self, k: Knob, window: &mut Window, cx: &mut Context<Self>) {
        let current = k.get(&self.settings.cfg);
        let text = match k {
            Knob::Buffer => fmt_duration(u64::from(current) * 1000),
            _ => current.to_string(),
        };
        let input = cx.new(|cx| {
            let mut t = TextInput::new("", cx);
            t.set_text(&text, cx);
            t
        });
        let sub = cx.subscribe_in(
            &input,
            window,
            move |this, input, ev: &InputEvent, window, cx| match ev {
                InputEvent::Submit => {
                    let text = input.read(cx).text().to_string();
                    let (min, max, _) = k.range();
                    match parse_value(&text, k == Knob::Buffer) {
                        Some(v) => {
                            let v = snap(v, min, max, 1);
                            this.change(|c| k.set(c, v), cx);
                        }
                        None => this.show_error(
                            match k {
                                Knob::Buffer => "Scrivi la durata come 1:30, 90 o 2 min".into(),
                                _ => "Scrivi solo il numero".into(),
                            },
                            cx,
                        ),
                    }
                    this.stop_typing(window, cx);
                }
                InputEvent::Cancel => this.stop_typing(window, cx),
                InputEvent::Changed => {}
            },
        );
        window.focus(&input.read(cx).focus_handle(cx));
        self.settings.editing = Some((k, input, sub));
        cx.notify();
    }

    fn stop_typing(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.editing = None;
        window.focus(&self.focus);
        cx.notify();
    }

    pub(super) fn knob(&mut self, k: Knob, cx: &mut Context<Self>) -> AnyElement {
        let frac = k.fraction(&self.settings.cfg);
        slider(
            SharedString::from(format!("knob-{k:?}")),
            frac,
            self.settings.track(k),
            move |this, x, _, cx| {
                this.settings.drag = Some(k);
                this.drag_to(k, x, cx);
            },
            cx,
        )
        .into_any_element()
    }

    fn pick_folder(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Scegli".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(dir) = paths.into_iter().next()
            {
                let _ = this.update(cx, |r, cx| r.change(|c| c.save_root = Some(dir), cx));
            }
        })
        .detach();
    }

    pub(super) fn render_settings(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let current = self.settings.section;
        let mut nav = div()
            .w(px(240.))
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(
                div()
                    .px(px(14.))
                    .pb(px(18.))
                    .font_family(theme::DISPLAY)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(px(26.))
                    .line_height(px(32.))
                    .child("Impostazioni"),
            );
        for s in Section::ALL {
            let on = s == current;
            nav = nav.child(
                div()
                    .id(s.label())
                    .px(px(14.))
                    .py(px(10.))
                    .rounded(px(12.))
                    .text_size(px(14.))
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .when(on, |d| d.bg(theme::surf()).text_color(theme::bone()))
                    .when(!on, |d| {
                        d.text_color(theme::muted())
                            .hover(|st| st.text_color(theme::bone()))
                    })
                    .child(s.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings.section = s;
                        this.settings.space.reload();
                        cx.notify();
                    })),
            );
        }
        let tiles = match current {
            Section::Recording => Some(self.recording_tiles(cx)),
            Section::Games => Some(self.games_toolbar(cx)),
            Section::Space => Some(self.space_usage(cx)),
            _ => None,
        };
        let (title, lead, rows) = match current {
            Section::Recording => (
                "Registrazione",
                Some(
                    "Clipping registra solo i giochi a schermo intero o senza bordi, \
                     e cattura solo la loro finestra.",
                ),
                self.recording_rows(cx),
            ),
            Section::Audio => ("Audio", None, self.audio_rows(cx)),
            Section::Hotkey => ("Tasto e notifiche", None, self.hotkey_rows(cx)),
            Section::Saving => ("Salvataggio", None, self.saving_rows(cx)),
            Section::Space => (
                "Spazio",
                Some("Quanto occupano le clip e cosa fare quando sono troppe."),
                self.space_rows(cx),
            ),
            Section::Fireshare => (
                "Fireshare",
                Some(
                    "Carica le clip sul tuo Fireshare con un clic (o col tasto U): \
                     il link finisce negli appunti.",
                ),
                self.fireshare_rows(cx),
            ),
            Section::Games => (
                "Giochi",
                Some(
                    "Clipping riconosce da solo migliaia di giochi. Qui scegli il nome \
                     della cartella delle clip e cosa registrare.",
                ),
                self.games_rows(cx),
            ),
            Section::App => ("App", None, self.app_rows(cx)),
        };
        div()
            .id("settings")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .gap(px(36.))
                    .px(px(40.))
                    .pt(px(28.))
                    .pb(px(40.))
                    .child(nav)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .max_w(px(1000.))
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .font_family(theme::DISPLAY)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_size(px(40.))
                                    .line_height(px(44.))
                                    .child(title),
                            )
                            .child(
                                div()
                                    .mt(px(8.))
                                    .mb(px(20.))
                                    .text_size(px(14.))
                                    .text_color(theme::muted())
                                    .when_some(lead, |d, t| d.child(t)),
                            )
                            .children(tiles)
                            .child(
                                // Le righe hanno una linea sopra: quella della
                                // prima finisce sotto il bordo e non si vede.
                                div()
                                    .rounded(px(22.))
                                    .bg(theme::surf())
                                    .px(px(24.))
                                    .overflow_hidden()
                                    .child(div().mt(px(-1.)).flex().flex_col().children(rows)),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// Durata del buffer e bitrate: due blocchi col valore in grande, poi
    /// la stima di RAM e peso.
    fn recording_tiles(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let cfg = self.settings.cfg.clone();
        let est = fmt_size(ram_estimate_bytes(&cfg, audio_tracks(&cfg).len() as u32));
        let buffer = self.tile(
            Knob::Buffer,
            "Durata del buffer",
            fmt_duration(u64::from(cfg.buffer_secs) * 1000),
            None,
            ("30 s", "Quanto indietro arriva una clip", "10 min"),
            cx,
        );
        let bitrate = self.tile(
            Knob::Bitrate,
            "Bitrate video",
            cfg.bitrate_mbps.to_string(),
            Some("Mbps"),
            ("5", "Massimo: nelle scene semplici ne usa meno", "80"),
            cx,
        );
        let resolution = self.resolution_tile(cx);
        div()
            .flex()
            .flex_col()
            .gap(px(14.))
            .mb(px(16.))
            // Finestra stretta (es. colonna di niri): i blocchi vanno a capo
            // invece di schiacciarsi.
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(16.))
                    .child(buffer)
                    .child(bitrate)
                    .child(resolution),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(32.))
                    .px(px(24.))
                    .text_color(theme::muted())
                    .child(if cfg.buffer_on_disk {
                        estimate("Buffer su disco", est.clone())
                    } else {
                        estimate("RAM del buffer", est.clone())
                    })
                    .child(estimate("Una clip pesa circa", est)),
            )
            .into_any_element()
    }

    /// Blocco della risoluzione: altezza in grande e una tacca per ogni
    /// scelta, da Originale a 480p. Le altezze uguali o sopra il monitor
    /// sono in grigio: non si ingrandisce mai.
    fn resolution_tile(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let cur = self.settings.cfg.record_height;
        let native = self.settings.monitor_size;
        let usable = |h: u32| h == 0 || native.is_none_or(|(_, nh)| h < nh);
        // Scelta che il monitor attuale non permette: vale come originale.
        let cur = if usable(cur) { cur } else { 0 };
        let out = native.map(|(w, h)| record_size(w, h, cur));
        let big = match (cur, out) {
            (0, Some((_, h))) => format!("{h}p"),
            (0, None) => "Originale".to_string(),
            (h, _) => format!("{h}p"),
        };
        let size = out.map(|(w, h)| format!("{w}×{h}")).unwrap_or_default();
        let mut ticks = div().flex().gap(px(4.));
        for h in RECORD_HEIGHTS {
            let on = h == cur;
            let ok = usable(h);
            let bar = div().h(px(8.)).w_full().rounded_full().bg(if on {
                theme::bone()
            } else if ok {
                theme::raised()
            } else {
                theme::line()
            });
            let tick = div()
                .id(SharedString::from(format!("res-{h}")))
                .flex_1()
                .h(px(22.))
                .flex()
                .items_center()
                .child(bar)
                .tooltip(super::shell::tip(res_tip(h, ok)));
            ticks = ticks.child(if ok {
                tick.cursor_pointer()
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.change(|c| c.record_height = h, cx)),
                    )
                    .into_any_element()
            } else {
                tick.into_any_element()
            });
        }
        div()
            .flex_1()
            .min_w(TILE_MIN_W)
            .p(px(24.))
            .rounded(px(22.))
            .bg(theme::surf())
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(div().text_color(theme::muted()).child(if cur == 0 {
                "Risoluzione · originale"
            } else {
                "Risoluzione"
            }))
            .child(
                div()
                    .h(px(64.))
                    .flex()
                    .items_end()
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .font_family(theme::DISPLAY)
                    .font_weight(FontWeight::SEMIBOLD)
                    // "Originale" (monitor non ancora noto) è una parola: più piccola.
                    .text_size(px(if big.ends_with('p') { 64. } else { 40. }))
                    .line_height(px(64.))
                    .child(big),
            )
            .child(ticks)
            .child(
                div()
                    .flex()
                    .justify_between()
                    .gap(px(12.))
                    .text_size(px(12.))
                    .text_color(theme::dim())
                    .child("Originale")
                    .child(div().truncate().font_family(theme::MONO).child(size))
                    .child("480p"),
            )
            .into_any_element()
    }

    /// Blocco di un valore: etichetta, numero grande (clic per scriverlo),
    /// slider e limiti.
    fn tile(
        &mut self,
        k: Knob,
        label: &'static str,
        big: String,
        unit: Option<&'static str>,
        (lo, note, hi): (&'static str, &'static str, &'static str),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let value: AnyElement = match &self.settings.editing {
            Some((ek, input, _)) if *ek == k => div()
                .h(px(64.))
                .px(px(12.))
                .flex()
                .items_center()
                .rounded(px(14.))
                .bg(theme::graphite())
                .border_1()
                .border_color(theme::bone())
                .text_size(px(28.))
                .child(input.clone())
                .into_any_element(),
            _ => div()
                .id(SharedString::from(format!("value-{k:?}")))
                .flex()
                .items_baseline()
                .gap(px(8.))
                .h(px(64.))
                .cursor_text()
                .child(
                    div()
                        .font_family(theme::DISPLAY)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(64.))
                        .line_height(px(64.))
                        .whitespace_nowrap()
                        .child(big),
                )
                .when_some(unit, |d, u| {
                    // Rialzata: `items_baseline` allinea i bordi, non le lettere.
                    d.child(
                        div()
                            .pb(px(9.))
                            .text_size(px(24.))
                            .text_color(theme::dim())
                            .child(u),
                    )
                })
                .tooltip(super::shell::tip("Clic per scrivere il valore"))
                .on_click(cx.listener(move |this, _, window, cx| this.start_typing(k, window, cx)))
                .into_any_element(),
        };
        let knob = self.knob(k, cx);
        div()
            .flex_1()
            .min_w(TILE_MIN_W)
            .p(px(24.))
            .rounded(px(22.))
            .bg(theme::surf())
            .flex()
            .flex_col()
            .gap(px(14.))
            .child(div().text_color(theme::muted()).child(label))
            .child(value)
            .child(knob)
            .child(
                div()
                    .flex()
                    .justify_between()
                    .gap(px(12.))
                    .text_size(px(12.))
                    .text_color(theme::dim())
                    .child(div().flex_none().child(lo))
                    // Nota intera su più righe invece che tagliata.
                    .child(div().flex_1().min_w_0().text_center().child(note))
                    .child(div().flex_none().child(hi)),
            )
            .into_any_element()
    }

    fn recording_rows(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let cfg = self.settings.cfg.clone();
        let encoder = encoder_label(&self.buffer);
        // Scelta della scheda video solo con più di una GPU.
        let gpus = &self.settings.gpus;
        let gpu_row = if gpus.len() > 1 {
            let mut opts: Vec<(Option<usize>, SharedString)> = vec![(None, "Automatica".into())];
            opts.extend(
                gpus.iter()
                    .enumerate()
                    .map(|(i, n)| (Some(i), SharedString::from(n.clone()))),
            );
            let current = cfg
                .gpu
                .as_ref()
                .and_then(|g| gpus.iter().position(|n| n == g));
            let names = gpus.clone();
            let r = row(
                "Scheda video",
                Some(if cfg!(windows) {
                    "Cattura e codifica. Automatica = la predefinita di Windows"
                } else {
                    "Codifica. Automatica = la prima scheda video del sistema"
                }),
                segmented(
                    "gpu",
                    &opts,
                    current,
                    move |this, v, cx| {
                        let name = v.map(|i| names[i].clone());
                        this.change(|c| c.gpu = name, cx)
                    },
                    cx,
                ),
            )
            .into_any_element();
            Some(r)
        } else {
            None
        };
        let mut rows = vec![
            row(
                "Codec",
                Some(if cfg.encoder_device == EncoderDevice::Cpu {
                    "Con codifica sul processore solo H.264"
                } else if cfg.codec == Codec::Av1 {
                    "File più piccoli, serve una GPU recente (se no HEVC). Vale anche per l'export"
                } else {
                    "Vale anche per l'export"
                }),
                segmented_with(
                    "codec",
                    &[
                        (Codec::Hevc, Codec::Hevc.label().into()),
                        (Codec::H264, Codec::H264.label().into()),
                        (Codec::Av1, Codec::Av1.label().into()),
                    ],
                    cfg.codec,
                    // Su CPU solo OpenH264: HEVC e AV1 in grigio.
                    if cfg.encoder_device == EncoderDevice::Cpu {
                        &[Codec::Hevc, Codec::Av1]
                    } else {
                        &[]
                    },
                    |this, v, cx| this.change(|c| c.codec = v, cx),
                    cx,
                ),
            )
            .into_any_element(),
            row(
                "Fotogrammi al secondo",
                Some("Più fps, file più grandi a parità di bitrate"),
                segmented(
                    "fps",
                    &[
                        (30, "30".into()),
                        (60, "60".into()),
                        (120, "120".into()),
                        (144, "144".into()),
                    ],
                    cfg.fps,
                    |this, v, cx| this.change(|c| c.fps = v, cx),
                    cx,
                ),
            )
            .into_any_element(),
            row(
                "Dove sta il buffer",
                Some(if cfg.buffer_on_disk {
                    "RAM fissa anche con buffer lunghi; il disco scrive di continuo"
                } else {
                    "La RAM cresce con durata e bitrate del buffer"
                }),
                segmented(
                    "buffer_on_disk",
                    &[(false, "In RAM".into()), (true, "Su disco".into())],
                    cfg.buffer_on_disk,
                    |this, v, cx| this.change(|c| c.buffer_on_disk = v, cx),
                    cx,
                ),
            )
            .into_any_element(),
            row(
                "Codifica",
                Some("Scheda video consigliata. Processore solo se non c'è altro: pesa sul gioco"),
                segmented(
                    "encoder_device",
                    &[
                        (EncoderDevice::Gpu, "Scheda video".into()),
                        (EncoderDevice::Cpu, "Processore".into()),
                    ],
                    cfg.encoder_device,
                    |this, v, cx| this.change(|c| c.encoder_device = v, cx),
                    cx,
                ),
            )
            .into_any_element(),
            row(
                "In uso",
                Some(if cfg.encoder_device == EncoderDevice::Cpu {
                    "Software: OpenH264, sempre in H.264"
                } else {
                    "AMD (AMF), NVIDIA (NVENC) o Intel (Quick Sync)"
                }),
                div()
                    .text_color(if self.buffer.no_hw_encoder {
                        theme::danger()
                    } else {
                        theme::muted()
                    })
                    .child(encoder),
            )
            .into_any_element(),
        ];
        // Codec e fps restano fuori; il resto nel gruppo "Avanzate", aperto
        // da solo se manca l'encoder della scheda video (c'è da guardarci).
        let mut advanced = rows.split_off(2);
        // Codifica prima di "Dove sta il buffer", come nel mockup.
        advanced.swap(0, 1);
        let open = self.settings.advanced_open || self.buffer.no_hw_encoder;
        rows.push(self.advanced_toggle(open, cx));
        if open {
            rows.extend(gpu_row);
            rows.extend(advanced);
        }
        rows
    }

    /// Riga che apre e chiude il gruppo "Avanzate".
    fn advanced_toggle(&mut self, open: bool, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("advanced")
            .flex()
            .items_center()
            .gap(px(12.))
            .py(px(16.))
            .border_t_1()
            .border_color(theme::line())
            .cursor_pointer()
            .child(
                svg()
                    .path(theme::icon("chev"))
                    .size(px(16.))
                    .flex_none()
                    .text_color(theme::muted())
                    .with_transformation(gpui::Transformation::rotate(gpui::radians(if open {
                        0.0
                    } else {
                        -std::f32::consts::FRAC_PI_2
                    }))),
            )
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(FontWeight::MEDIUM)
                    .child("Avanzate"),
            )
            .child(
                div().min_w_0().truncate().text_color(theme::dim()).child(
                    "Scheda video, codifica, dove sta il buffer. Di solito non serve toccarle.",
                ),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.settings.advanced_open = !this.settings.advanced_open;
                cx.notify();
            }))
            .into_any_element()
    }

    fn audio_rows(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let cfg = &self.settings.cfg;
        let mode = cfg.audio_mode;
        let one_source = cfg.output_choice().is_on() != cfg.mic_choice().is_on();
        let open_menu = self.settings.open_menu;
        let device_row =
            |label: &str, note: &str, id: &'static str, mic: bool, cx: &mut Context<Self>| {
                let s = &self.settings;
                let (choice, devices) = if mic {
                    (s.cfg.mic_choice(), &s.inputs)
                } else {
                    (s.cfg.output_choice(), &s.outputs)
                };
                let (opts, cur) = device_options(&choice, devices);
                let labels: Vec<SharedString> =
                    opts.iter().map(|(_, l)| l.clone().into()).collect();
                let choices: Vec<DeviceChoice> = opts.into_iter().map(|(c, _)| c).collect();
                row(
                    label,
                    Some(note),
                    dropdown(
                        id,
                        &labels,
                        cur,
                        open_menu == Some(id),
                        move |this, cx| {
                            let s = &mut this.settings;
                            s.open_menu = if s.open_menu == Some(id) {
                                None
                            } else {
                                // Cuffie o microfono collegati a finestra aperta.
                                if mic {
                                    s.inputs = device_pairs(true);
                                } else {
                                    s.outputs = device_pairs(false);
                                }
                                Some(id)
                            };
                            cx.notify();
                        },
                        move |this, i, cx| {
                            let v = choices[i].to_cfg();
                            this.change(
                                |c| {
                                    if mic {
                                        c.mic_device = v
                                    } else {
                                        c.output_device = v
                                    }
                                },
                                cx,
                            )
                        },
                        cx,
                    ),
                )
                .into_any_element()
            };
        let mut rows = vec![
            device_row(
                "Audio del PC",
                "Gioco e tutto quello che senti",
                "output",
                false,
                cx,
            ),
            device_row("Microfono", "La tua voce", "mic", true, cx),
            row(
                "Tracce audio",
                Some(if one_source {
                    "Con una sola sorgente il file ha una traccia"
                } else {
                    "Separate servono per l'editor"
                }),
                segmented(
                    "tracks",
                    &[
                        (AudioMode::Single, "Traccia unica".into()),
                        (
                            AudioMode::Separate,
                            "Tracce separate (mix, gioco, microfono)".into(),
                        ),
                    ],
                    mode,
                    |this, v, cx| this.change(|c| c.audio_mode = v, cx),
                    cx,
                ),
            )
            .into_any_element(),
        ];
        if let Some(note) = self.buffer.audio_note.clone() {
            rows.push(
                div()
                    .text_color(theme::danger())
                    .text_size(px(12.))
                    .child(note)
                    .into_any_element(),
            );
        }
        rows
    }

    fn hotkey_rows(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let cfg = self.settings.cfg.clone();
        let volume = self.knob(Knob::Volume, cx);
        let volume_value = self.value_field(
            Knob::Volume,
            format!("{} %", Knob::Volume.get(&cfg)),
            "volume",
            cx,
        );
        vec![
            row(
                "Tasto per salvare",
                Some("Funziona anche dentro i giochi"),
                self.hotkey_field(&cfg.hotkey, cx),
            )
            .into_any_element(),
            row(
                "Suono",
                Some("Dopo il salvataggio"),
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(toggle(
                        "sound",
                        cfg.sound,
                        "Suono di conferma",
                        |this, _, cx| this.change(|c| c.sound = !c.sound, cx),
                        cx,
                    ))
                    .when(cfg.sound, |d| d.child(volume_value).child(volume)),
            )
            .into_any_element(),
            row(
                "Notifica",
                Some("In alto a destra, sopra il gioco"),
                toggle(
                    "notify",
                    cfg.notify,
                    "Mostra la notifica",
                    |this, _, cx| this.change(|c| c.notify = !c.notify, cx),
                    cx,
                ),
            )
            .into_any_element(),
            row(
                "Clip senza ripetizioni",
                Some("Ogni clip parte da dove finiva la precedente"),
                toggle(
                    "reset",
                    cfg.reset_after_save,
                    "Dopo il salvataggio il buffer riparte da zero",
                    |this, _, cx| this.change(|c| c.reset_after_save = !c.reset_after_save, cx),
                    cx,
                ),
            )
            .into_any_element(),
        ]
    }

    /// Tasto per salvare: clic, poi si preme la combinazione. Esc annulla.
    fn hotkey_field(&mut self, current: &str, cx: &mut Context<Self>) -> AnyElement {
        let capturing = self.settings.capture.is_some();
        let focus = self
            .settings
            .capture
            .clone()
            .unwrap_or_else(|| cx.focus_handle());
        let focus_click = focus.clone();
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(
                div()
                    .id("hotkey")
                    .key_context("HotkeyCapture")
                    .track_focus(&focus)
                    .h(px(32.))
                    .px(px(10.))
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .rounded(px(8.))
                    .border_1()
                    .cursor_pointer()
                    .when(capturing, |d| {
                        d.border_color(theme::bone()).bg(theme::graphite())
                    })
                    .when(!capturing, |d| {
                        d.border_color(theme::line())
                            .hover(|s| s.border_color(theme::line_strong()))
                    })
                    .when(capturing, |d| {
                        d.child(
                            div()
                                .text_color(theme::muted())
                                .child("Premi i tasti… (Esc annulla)"),
                        )
                    })
                    .when(!capturing, |d| {
                        d.child(kbd(current, false))
                            .child(div().text_color(theme::dim()).child("Clic per cambiarlo"))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        window.focus(&focus_click);
                        this.settings.capture = Some(focus_click.clone());
                        cx.notify();
                    }))
                    .on_mouse_down_out(cx.listener(|this, _, window, cx| {
                        if this.settings.capture.is_some() {
                            this.stop_capture(window, cx);
                        }
                    }))
                    .on_key_down(cx.listener(|this, ev: &gpui::KeyDownEvent, window, cx| {
                        if this.settings.capture.is_none() {
                            return;
                        }
                        cx.stop_propagation();
                        let k = &ev.keystroke;
                        if k.key == "escape" {
                            this.stop_capture(window, cx);
                            return;
                        }
                        let m = k.modifiers;
                        if let Some(text) =
                            hotkey_text(m.control, m.alt, m.shift, m.platform, &k.key)
                        {
                            this.change(|c| c.hotkey = text, cx);
                            this.stop_capture(window, cx);
                        } else if !matches!(
                            k.key.as_str(),
                            "control" | "alt" | "shift" | "platform" | "super" | "win"
                        ) {
                            this.show_error(
                                "Tasto non valido: usa F1-F12, Pag su/giù, Home, Fine, \
                                 oppure una lettera con Ctrl o Alt."
                                    .into(),
                                cx,
                            );
                        }
                    })),
            )
            .into_any_element()
    }

    fn stop_capture(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.capture = None;
        window.focus(&self.focus);
        cx.notify();
    }

    fn saving_rows(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let root = self
            .settings
            .cfg
            .save_root
            .clone()
            .unwrap_or_else(default_save_root);
        let open = root.clone();
        vec![
            row(
                "Cartella delle clip",
                Some("Una sottocartella per gioco"),
                div()
                    .flex()
                    .flex_col()
                    .gap(px(10.))
                    .child(
                        div()
                            .font_family(theme::MONO)
                            .text_size(px(12.))
                            .child(root.display().to_string()),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(8.))
                            .child(
                                button("folder-change", "Cambia…")
                                    .on_click(cx.listener(|this, _, _, cx| this.pick_folder(cx))),
                            )
                            .child(button("folder-open", "Apri").on_click(move |_, _, _| {
                                let _ = std::fs::create_dir_all(&open);
                                crate::shell_ops::open_file(&open);
                            })),
                    ),
            )
            .into_any_element(),
        ]
    }

    /// Barra sopra l'elenco dei giochi: ricerca e filtro con i conteggi.
    fn games_toolbar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let search = self.games_search(cx);
        let counts = {
            let all = game_entries(&self.settings.cfg, &[]);
            let n = |k: GameKind| all.iter().filter(|e| e.kind == k).count();
            [
                all.len(),
                n(GameKind::Seen),
                n(GameKind::Added),
                n(GameKind::Blocked),
            ]
        };
        let on = self.settings.games_filter;
        let mut seg = div()
            .flex()
            .flex_none()
            .gap(px(2.))
            .p(px(3.))
            .rounded_full()
            .bg(theme::surf());
        for (f, n) in GameFilter::ALL.into_iter().zip(counts) {
            let sel = f == on;
            seg = seg.child(
                div()
                    .id(SharedString::from(format!("games-f-{}", f.label())))
                    .h(px(30.))
                    .px(px(14.))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .gap(px(7.))
                    .text_size(px(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .when(sel, |d| d.bg(theme::bone()).text_color(theme::graphite()))
                    .when(!sel, |d| {
                        d.text_color(theme::muted())
                            .hover(|s| s.text_color(theme::bone()))
                    })
                    .child(f.label())
                    .child(
                        div()
                            .font_family(theme::MONO)
                            .text_size(px(12.))
                            .opacity(0.7)
                            .child(n.to_string()),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.settings.games_filter = f;
                        cx.notify();
                    })),
            );
        }
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(12.))
            .mb(px(12.))
            .child(
                div()
                    .id("games-search")
                    .flex_1()
                    .min_w(px(160.))
                    .max_w(px(260.))
                    .h(px(40.))
                    .overflow_hidden()
                    .rounded_full()
                    .bg(theme::surf())
                    .flex()
                    .items_center()
                    .gap(px(10.))
                    .px(px(14.))
                    .child(
                        svg()
                            .path(theme::icon("search"))
                            .size(px(16.))
                            .flex_none()
                            .text_color(theme::dim()),
                    )
                    .child(div().flex_1().min_w_0().child(search)),
            )
            .child(seg)
            .child(div().flex_1())
            .child(
                div()
                    .flex_none()
                    .text_size(px(13.))
                    .text_color(theme::muted())
                    .child("Dal più recente"),
            )
            .into_any_element()
    }

    /// Campo di ricerca della sezione Giochi, creato alla prima apertura.
    fn games_search(&mut self, cx: &mut Context<Self>) -> Entity<TextInput> {
        if let Some((input, _)) = &self.settings.games_search {
            return input.clone();
        }
        let input = cx.new(|cx| TextInput::new("Cerca per nome o .exe", cx));
        let sub = cx.subscribe(&input, |_, _, ev: &InputEvent, cx| {
            if *ev == InputEvent::Changed {
                cx.notify();
            }
        });
        self.settings.games_search = Some((input.clone(), sub));
        input
    }

    /// Giochi riconosciuti, aggiunti a mano e bloccati in un elenco unico,
    /// dal più recente: rinomina, blocca, togli. Ricerca e filtro sopra.
    fn games_rows(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let query = self
            .settings
            .games_search
            .as_ref()
            .map(|(i, _)| i.read(cx).text().trim().to_lowercase())
            .unwrap_or_default();
        let clips = cx.global::<Ui>().library.snapshot();
        let filter = self.settings.games_filter;
        let all = game_entries(&self.settings.cfg, &clips);
        let total = all.len();
        let entries: Vec<GameEntry> = all
            .into_iter()
            .filter(|e| filter.kind().is_none_or(|k| e.kind == k))
            .filter(|e| {
                query.is_empty() || e.name.to_lowercase().contains(&query) || e.exe.contains(&query)
            })
            .collect();
        let now = chrono::Utc::now().timestamp();
        let mut rows = Vec::new();
        if entries.is_empty() {
            let msg = if total == 0 {
                "Nessun gioco: compaiono qui dopo la prima registrazione."
            } else if !query.is_empty() {
                "Nessun gioco trovato. Se manca, aprilo e aggiungilo dal menu dell'icona nella tray."
            } else {
                "Nessun gioco in questa lista."
            };
            rows.push(
                div()
                    .py(px(28.))
                    .text_size(px(14.))
                    .text_color(theme::muted())
                    .child(msg)
                    .into_any_element(),
            );
        }
        for (i, e) in entries.into_iter().enumerate() {
            rows.push(self.game_row(i, e, now, cx));
        }
        rows
    }

    /// Riga compatta di un gioco: pallino della lista, nome ed exe, conteggio
    /// clip, ultima volta, azioni (o il campo del nome se lo si rinomina).
    fn game_row(&mut self, i: usize, e: GameEntry, now: i64, cx: &mut Context<Self>) -> AnyElement {
        let blocked = e.kind == GameKind::Blocked;
        let dot = div().size(px(8.)).flex_none().rounded_full();
        let dot = match e.kind {
            GameKind::Seen => dot.bg(theme::bone()),
            GameKind::Added => dot.border_1().border_color(theme::bone()),
            GameKind::Blocked => dot.bg(theme::line_strong()),
        };
        let renaming = self
            .settings
            .rename
            .as_ref()
            .filter(|r| r.0 == e.exe)
            .map(|r| r.1.clone());
        // Finestra stretta (niri, colonna ~600 px): le colonne di destra
        // vanno a capo sotto il nome invece di schiacciarlo a zero.
        let base = div()
            .min_h(px(52.))
            .py(px(6.))
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(px(16.))
            .gap_y(px(2.))
            .border_t_1()
            .border_color(theme::line());
        if let Some(input) = renaming {
            return base
                .child(dot)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(12.))
                        .child(div().w(px(300.)).child(super::fireshare_form::field(input)))
                        .child(
                            div()
                                .text_size(px(12.))
                                .text_color(theme::dim())
                                .child("Invio salva, Esc annulla. Vuoto torna al nome originale."),
                        ),
                )
                .into_any_element();
        }
        let sub = match &e.original {
            Some(o) => format!("{}  ·  era “{o}”", e.exe),
            None => e.exe.clone(),
        };
        let tag = match e.kind {
            GameKind::Seen => "",
            GameKind::Added => "Aggiunto a mano",
            GameKind::Blocked => "Mai registrare",
        };
        let key = e.exe.clone();
        let actions =
            match e.kind {
                GameKind::Blocked => {
                    div()
                        .flex()
                        .child(button(("game-unblock", i), "Registra di nuovo").on_click(
                            cx.listener(move |this, _, _, cx| {
                                let key = key.clone();
                                this.edit_game_lists(
                                    move |c| c.blocked_apps.retain(|b| *b != key),
                                    cx,
                                )
                            }),
                        ))
                }
                kind => {
                    let (exe, name) = (e.exe.clone(), e.name.clone());
                    let rename = icon_button(("game-rename", i), "edit", "Rinomina").on_click(
                        cx.listener(move |this, _, window, cx| {
                            this.start_game_rename(exe.clone(), &name, window, cx)
                        }),
                    );
                    let other = if kind == GameKind::Added {
                        icon_button(("game-remove", i), "trash", "Togli dall'elenco").on_click(
                            cx.listener(move |this, _, _, cx| {
                                let key = key.clone();
                                this.edit_game_lists(
                                    move |c| {
                                        c.game_names.remove(&key);
                                    },
                                    cx,
                                )
                            }),
                        )
                    } else {
                        icon_button(("game-block", i), "ban", "Non registrare").on_click(
                            cx.listener(move |this, _, _, cx| {
                                let key = key.clone();
                                this.edit_game_lists(move |c| c.blocked_apps.push(key.clone()), cx)
                            }),
                        )
                    };
                    div().flex().gap(px(2.)).child(rename).child(other)
                }
            };
        let small = |w: f32| {
            div()
                .w(px(w))
                .flex_none()
                .text_size(px(12.))
                .text_color(theme::muted())
        };
        base.child(
            div()
                .flex_1()
                .min_w(px(200.))
                .flex()
                .items_center()
                .gap(px(16.))
                .child(dot)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_baseline()
                        .gap(px(12.))
                        .overflow_hidden()
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(14.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(if blocked { theme::dim() } else { theme::bone() })
                                .child(e.name.clone()),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .text_size(px(12.))
                                .text_color(theme::dim())
                                .truncate()
                                .child(sub),
                        ),
                ),
        )
        .child(
            div()
                .ml_auto()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(16.))
                .child(small(110.).child(tag))
                .child(
                    small(64.)
                        .flex()
                        .justify_end()
                        .font_family(theme::MONO)
                        .when(!blocked, |d| d.child(format!("{} clip", e.clips))),
                )
                .child(
                    small(80.)
                        .flex()
                        .justify_end()
                        .child(e.last.map(|t| ago(now, t)).unwrap_or_default()),
                )
                .child(
                    div()
                        .w(px(150.))
                        .flex_none()
                        .flex()
                        .justify_end()
                        .child(actions),
                ),
        )
        .into_any_element()
    }

    fn start_game_rename(
        &mut self,
        exe: String,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input = cx.new(|cx| {
            let mut t = TextInput::new("Nome del gioco", cx);
            t.set_text(name, cx);
            t
        });
        let key = exe.clone();
        let sub = cx.subscribe_in(
            &input,
            window,
            move |this, input, ev: &InputEvent, window, cx| match ev {
                InputEvent::Submit => {
                    let text = input.read(cx).text().trim().to_string();
                    let key = key.clone();
                    this.edit_game_lists(
                        move |c| {
                            let auto = c.game_names.get(&key).or_else(|| c.seen_games.get(&key));
                            if text.is_empty() || auto == Some(&text) {
                                c.renamed.remove(&key);
                            } else {
                                c.renamed.insert(key.clone(), text.clone());
                            }
                        },
                        cx,
                    );
                    this.stop_game_rename(window, cx);
                }
                InputEvent::Cancel => this.stop_game_rename(window, cx),
                InputEvent::Changed => {}
            },
        );
        window.focus(&input.read(cx).focus_handle(cx));
        self.settings.rename = Some((exe, input, sub));
        cx.notify();
    }

    fn stop_game_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.rename = None;
        window.focus(&self.focus);
        cx.notify();
    }

    /// Cambia le liste dei giochi direttamente sul disco (le scrive anche la
    /// tray) e avvisa la tray.
    fn edit_game_lists(&mut self, f: impl Fn(&mut Config), cx: &mut Context<Self>) {
        let path = config_path();
        let (mut disk, err) = Config::load_checked(&path);
        if let Some(e) = err {
            self.show_error(format!("Impostazioni non leggibili: {e}"), cx);
            return;
        }
        f(&mut disk);
        if let Err(e) = disk.save(&path) {
            self.show_error(format!("Non riesco a salvare le impostazioni: {e}"), cx);
            return;
        }
        f(&mut self.settings.cfg);
        self.settings.bridge.to_tray(TrayCmd::ConfigChanged);
        cx.notify();
    }

    /// La tray ha cambiato le liste: si rileggono dal disco.
    pub(super) fn reload_game_lists(&mut self, cx: &mut Context<Self>) {
        let disk = Config::load(&config_path());
        self.settings.cfg.game_names = disk.game_names;
        self.settings.cfg.blocked_apps = disk.blocked_apps;
        self.settings.cfg.renamed = disk.renamed;
        self.settings.cfg.seen_games = disk.seen_games;
        self.settings.cfg.last_played = disk.last_played;
        cx.notify();
    }

    fn theme_row(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let cfg = &self.settings.cfg;
        // 0 scuro, 1 chiaro, 2 matugen (solo Linux).
        let current = if cfg.matugen_theme {
            2u8
        } else {
            u8::from(cfg.light_theme)
        };
        let mut options: Vec<(u8, SharedString)> = vec![(0, "Scuro".into()), (1, "Chiaro".into())];
        let mut note: SharedString = "Scuro con i colori del logo, o chiaro".into();
        if cfg!(target_os = "linux") {
            options.push((2, "Matugen".into()));
            note = "Scuro, chiaro, o i colori di matugen".into();
            #[cfg(target_os = "linux")]
            if cfg.matugen_theme && crate::linux::matugen::load().is_none() {
                note = format!(
                    "Aggiungi a matugen il template {} con output {}",
                    crate::linux::matugen::template_path().display(),
                    crate::linux::matugen::colors_path().display()
                )
                .into();
            }
        }
        row(
            "Tema",
            Some(note.as_ref()),
            segmented(
                "theme",
                &options,
                current,
                |this, v, cx| {
                    this.change(
                        |c| {
                            c.matugen_theme = v == 2;
                            if v < 2 {
                                c.light_theme = v == 1;
                            }
                        },
                        cx,
                    )
                },
                cx,
            ),
        )
        .into_any_element()
    }

    fn app_rows(&mut self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        vec![
            self.theme_row(cx),
            row(
                if cfg!(windows) {
                    "Avvio con Windows"
                } else {
                    "Avvio con il sistema"
                },
                Some("Parte in tray all'accesso"),
                toggle(
                    "autostart",
                    self.settings.autostart,
                    if cfg!(windows) {
                        "Avvia Clipping con Windows"
                    } else {
                        "Avvia Clipping all'accesso"
                    },
                    |this, _, cx| {
                        let want = !this.settings.autostart;
                        match crate::autostart::autostart_set(want) {
                            Ok(()) => this.settings.autostart = want,
                            Err(e) => this.show_error(
                                if cfg!(windows) {
                                    format!("Non riesco a cambiare l'avvio con Windows: {e}")
                                } else {
                                    format!("Non riesco a cambiare l'avvio automatico: {e}")
                                },
                                cx,
                            ),
                        }
                        cx.notify();
                    },
                    cx,
                ),
            )
            .into_any_element(),
            row(
                "Aggiornamenti automatici",
                Some("Scarica da solo le nuove build e chiede di riavviare"),
                toggle(
                    "auto-update",
                    self.settings.cfg.auto_update,
                    "Aggiornamenti automatici",
                    |this, _, cx| this.change(|c| c.auto_update = !c.auto_update, cx),
                    cx,
                ),
            )
            .into_any_element(),
            row(
                "Build di prova (Beta)",
                Some("Riceve subito le build nuove, anche quelle non ancora provate"),
                toggle(
                    "beta-updates",
                    self.settings.cfg.beta_updates,
                    "Build di prova (Beta)",
                    |this, _, cx| this.change(|c| c.beta_updates = !c.beta_updates, cx),
                    cx,
                ),
            )
            .into_any_element(),
            row(
                "Versione",
                None,
                div()
                    .font_family(theme::MONO)
                    .child(crate::updater::version()),
            )
            .into_any_element(),
        ]
    }
}

/// Lista a cui appartiene un gioco nella sezione Giochi.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum GameKind {
    Seen,
    Added,
    Blocked,
}

/// Filtro della sezione Giochi.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum GameFilter {
    #[default]
    All,
    Seen,
    Added,
    Blocked,
}

impl GameFilter {
    const ALL: [GameFilter; 4] = [
        GameFilter::All,
        GameFilter::Seen,
        GameFilter::Added,
        GameFilter::Blocked,
    ];

    fn label(self) -> &'static str {
        match self {
            GameFilter::All => "Tutti",
            GameFilter::Seen => "Riconosciuti",
            GameFilter::Added => "Aggiunti a mano",
            GameFilter::Blocked => "Mai registrare",
        }
    }

    fn kind(self) -> Option<GameKind> {
        match self {
            GameFilter::All => None,
            GameFilter::Seen => Some(GameKind::Seen),
            GameFilter::Added => Some(GameKind::Added),
            GameFilter::Blocked => Some(GameKind::Blocked),
        }
    }
}

/// Un gioco nell'elenco della sezione Giochi.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GameEntry {
    pub exe: String,
    /// Nome mostrato (quello scelto dall'utente, se c'è).
    pub name: String,
    /// Nome riconosciuto, se l'utente l'ha cambiato.
    pub original: Option<String>,
    pub kind: GameKind,
    /// Ultima volta giocato (secondi Unix), se noto.
    pub last: Option<i64>,
    pub clips: usize,
}

/// Elenco unico dei giochi: riconosciuti, aggiunti a mano e bloccati, dal più
/// recente (poi per nome). Le clip si contano dalla cartella del gioco.
pub(crate) fn game_entries(cfg: &Config, clips: &[Clip]) -> Vec<GameEntry> {
    let entry = |exe: &str, auto: Option<&String>, kind: GameKind| {
        let auto = auto.cloned().unwrap_or_else(|| exe.to_string());
        let (name, original) = match cfg.renamed.get(exe) {
            Some(n) if *n != auto => (n.clone(), Some(auto)),
            _ => (auto, None),
        };
        let dir = sanitize_dir(&name);
        GameEntry {
            exe: exe.to_string(),
            clips: clips
                .iter()
                .filter(|c| c.game == dir || c.game == name)
                .count(),
            name,
            original,
            kind,
            last: cfg.last_played.get(exe).copied(),
        }
    };
    let mut out: Vec<GameEntry> = cfg
        .seen_games
        .iter()
        .filter(|(k, _)| !cfg.game_names.contains_key(*k) && !cfg.blocked_apps.contains(*k))
        .map(|(k, v)| entry(k, Some(v), GameKind::Seen))
        .chain(
            cfg.game_names
                .iter()
                .map(|(k, v)| entry(k, Some(v), GameKind::Added)),
        )
        .chain(
            cfg.blocked_apps
                .iter()
                .map(|k| entry(k, cfg.seen_games.get(k), GameKind::Blocked)),
        )
        .collect();
    out.sort_by(|a, b| {
        b.last
            .cmp(&a.last)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    out
}

/// "Oggi", "Ieri", "3 giorni fa"... da secondi Unix, nel fuso locale.
pub(crate) fn ago(now: i64, t: i64) -> String {
    let day = |s: i64| {
        chrono::DateTime::from_timestamp(s, 0).map(|d| d.with_timezone(&chrono::Local).date_naive())
    };
    let (Some(today), Some(then)) = (day(now), day(t)) else {
        return String::new();
    };
    let days = (today - then).num_days().max(0);
    match days {
        0 => "Oggi".into(),
        1 => "Ieri".into(),
        2..=6 => format!("{days} giorni fa"),
        7..=13 => "1 settimana fa".into(),
        14..=29 => format!("{} settimane fa", days / 7),
        30..=59 => "1 mese fa".into(),
        60..=364 => format!("{} mesi fa", days / 30),
        _ => "Più di un anno fa".into(),
    }
}

/// Tasto rotondo con sola icona e suggerimento al passaggio.
fn icon_button(
    id: impl Into<gpui::ElementId>,
    icon: &str,
    tip: &'static str,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .size(px(34.))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .text_color(theme::muted())
        .cursor_pointer()
        .hover(|s| s.bg(theme::raised()).text_color(theme::bone()))
        .child(svg().path(theme::icon(icon)).size(px(16.)))
        .tooltip(super::shell::tip(tip))
}

/// Risoluzione del monitor che il motore registra (come `engine::build`).
fn recorded_monitor_size(cfg: &Config) -> Option<(u32, u32)> {
    let monitors = clipping_capture::list_monitors();
    let m = cfg
        .monitor
        .as_deref()
        .and_then(|id| monitors.iter().find(|m| m.id == id))
        .or_else(|| monitors.iter().find(|m| m.primary))
        .or(monitors.first())?;
    Some((m.width, m.height))
}

/// Suggerimento sulla tacca della risoluzione `h` (0 = originale).
fn res_tip(h: u32, usable: bool) -> &'static str {
    match (h, usable) {
        (0, _) => "Originale: come il monitor",
        (_, false) => "Uguale o sopra il monitor: niente ingrandimento",
        (2160, _) => "2160p",
        (1440, _) => "1440p",
        (1080, _) => "1080p",
        (900, _) => "900p",
        (720, _) => "720p",
        _ => "480p",
    }
}

fn estimate(label: &'static str, value: String) -> impl IntoElement {
    div().flex().gap(px(6.)).child(label).child(
        div()
            .font_family(theme::MONO)
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme::bone())
            .child(value),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn games_one_list_newest_first() {
        let mut c = Config::default();
        c.seen_games.insert("a.exe".into(), "Alfa".into());
        c.seen_games.insert("b.exe".into(), "Beta".into());
        c.seen_games.insert("ts.exe".into(), "TeamSpeak".into());
        c.game_names.insert("m.exe".into(), "Mano".into());
        c.blocked_apps.push("ts.exe".into());
        c.renamed.insert("b.exe".into(), "B2".into());
        c.last_played.insert("b.exe".into(), 200);
        c.last_played.insert("m.exe".into(), 100);
        let e = game_entries(&c, &[]);
        let names: Vec<&str> = e.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["B2", "Mano", "Alfa", "TeamSpeak"]);
        assert_eq!(e[0].original.as_deref(), Some("Beta"));
        assert_eq!(e[1].kind, GameKind::Added);
        assert_eq!(e[3].kind, GameKind::Blocked);
    }

    #[test]
    fn ago_days() {
        let now = chrono::Utc::now().timestamp();
        assert_eq!(ago(now, now), "Oggi");
        assert_eq!(ago(now, now - 3 * 86_400), "3 giorni fa");
        assert_eq!(ago(now, now - 20 * 86_400), "2 settimane fa");
    }
}
