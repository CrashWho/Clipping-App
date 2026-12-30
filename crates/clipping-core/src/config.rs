//! Configurazione persistente (TOML) con default e validazione.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Codec {
    Hevc,
    H264,
    /// AV1: file più piccoli a parità di qualità. Encoder hardware solo su
    /// GPU recenti (AMD RDNA3+, NVIDIA RTX 40+, Intel Arc).
    Av1,
}

impl Codec {
    /// Nome mostrato all'utente.
    pub fn label(self) -> &'static str {
        match self {
            Codec::Hevc => "HEVC",
            Codec::H264 => "H.264",
            Codec::Av1 => "AV1",
        }
    }
}

/// Formato (contenitore) dei file video: dentro ci sono gli stessi video e
/// audio, cambia solo chi li apre.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Container {
    #[default]
    Mp4,
    Mkv,
    Mov,
}

impl Container {
    pub const ALL: [Container; 3] = [Container::Mp4, Container::Mkv, Container::Mov];

    pub fn ext(self) -> &'static str {
        match self {
            Container::Mp4 => "mp4",
            Container::Mkv => "mkv",
            Container::Mov => "mov",
        }
    }

    /// Nome mostrato all'utente.
    pub fn label(self) -> &'static str {
        match self {
            Container::Mp4 => "MP4",
            Container::Mkv => "MKV",
            Container::Mov => "MOV",
        }
    }

    /// Il formato può contenere quel codec: AV1 in MOV non è previsto.
    pub fn holds(self, codec: Codec) -> bool {
        !(self == Container::Mov && codec == Codec::Av1)
    }

    /// Questo formato, o MP4 se non può contenere il codec.
    pub fn for_codec(self, codec: Codec) -> Container {
        if self.holds(codec) {
            self
        } else {
            Container::Mp4
        }
    }

    /// Formato di un file, dall'estensione.
    pub fn of(path: &Path) -> Option<Container> {
        let ext = path.extension()?.to_str()?;
        Self::ALL
            .into_iter()
            .find(|c| c.ext().eq_ignore_ascii_case(ext))
    }
}

/// C'è già un video con questo nome, in un formato qualsiasi: due clip che
/// cambiano solo nell'estensione avrebbero lo stesso progetto.
pub fn video_exists(path: &Path) -> bool {
    Container::ALL
        .iter()
        .any(|c| path.with_extension(c.ext()).exists())
}

/// Dove gira la codifica video. GPU di default; CPU è più pesante, per chi
/// non ha un encoder hardware o lo preferisce.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum EncoderDevice {
    #[default]
    Gpu,
    Cpu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioMode {
    Single,
    Separate,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub hotkey: String,
    pub buffer_secs: u32,
    pub fps: u32,
    pub codec: Codec,
    /// Formato dei file registrati.
    pub container: Container,
    /// Codifica su GPU (encoder hardware) o CPU (software).
    pub encoder_device: EncoderDevice,
    /// Scheda video per cattura e codifica, per nome (come la elenca
    /// Windows). Assente = automatica, la predefinita di Windows.
    pub gpu: Option<String>,
    /// Bitrate video in Mbps (5-80): più alto, più qualità e file più grandi.
    pub bitrate_mbps: u32,
    /// Altezza delle clip (una di [`RECORD_HEIGHTS`]); 0 = originale, cioè
    /// quella del monitor. Sopra il monitor l'immagine viene ingrandita.
    pub record_height: u32,
    pub monitor: Option<String>,
    pub audio_mode: AudioMode,
    /// Uscita da registrare: ID WASAPI del device, `"default"` o assente per
    /// quella predefinita, `"off"` per non registrare l'audio del PC.
    pub output_device: Option<String>,
    /// Microfono: ID WASAPI del device, `"default"` o assente per quello
    /// predefinito di Windows, `"off"` per nessun microfono (vedi
    /// [`DeviceChoice`]).
    pub mic_device: Option<String>,
    pub save_root: Option<PathBuf>,
    pub sound: bool,
    pub sound_volume: f32,
    pub notify: bool,
    /// Dopo F8 il buffer riparte: la clip successiva non ripete la precedente.
    pub reset_after_save: bool,
    /// Buffer su disco (file temporanei) invece che in RAM: RAM fissa anche
    /// con buffer lunghi, in cambio di scritture continue sul disco.
    pub buffer_on_disk: bool,
    /// Eseguibile (minuscolo) → nome: giochi aggiunti a mano, registrati
    /// sempre, anche in finestra.
    pub game_names: BTreeMap<String, String>,
    /// Eseguibili (minuscolo) da non registrare mai.
    pub blocked_apps: Vec<String>,
    /// Eseguibile (minuscolo) → nome scelto dall'utente. Cambia solo il nome
    /// (cartella delle clip), non se il gioco si registra.
    pub renamed: BTreeMap<String, String>,
    /// Eseguibile (minuscolo) → nome riconosciuto: giochi già registrati,
    /// mostrati nelle impostazioni per rinominarli o bloccarli.
    pub seen_games: BTreeMap<String, String>,
    /// Eseguibile (minuscolo) → ultima volta che il gioco è stato catturato
    /// (secondi Unix), per ordinare la sezione Giochi.
    pub last_played: BTreeMap<String, i64>,
    /// Indirizzo del server Fireshare, vuoto finché non lo scrive l'utente (il token sta nel Credential Manager).
    pub fireshare_url: String,
    /// Controlla e scarica da solo le nuove build.
    pub auto_update: bool,
    /// Riceve anche le build di prova (canale Beta), non solo le stabili.
    pub beta_updates: bool,
    /// Risoluzione dell'anteprima dell'editor (altezza: 540, 720 o 1080).
    /// L'export esce sempre a piena qualità.
    pub editor_preview: u32,
    /// Volume del player, 0..1.
    pub player_volume: f32,
    /// Tema chiaro (Gesso) al posto di quello scuro del logo.
    pub light_theme: bool,
    /// Linux: colori presi da matugen (file scritto dal suo template).
    pub matugen_theme: bool,
    /// Limite proposto per la pulizia automatica, in GB (10-1000). Se è
    /// accesa, e con quale limite, lo dice l'indice della libreria.
    pub cleanup_gb: u32,
    /// Ultime scelte della finestra di export dell'editor.
    pub export: crate::export::ExportPrefs,
}

/// Risoluzioni di registrazione (altezza), 0 = originale.
pub const RECORD_HEIGHTS: [u32; 7] = [0, 2160, 1440, 1080, 900, 720, 480];

/// Risoluzioni dell'anteprima dell'editor.
pub const EDITOR_PREVIEWS: [u32; 3] = [540, 720, 1080];

const ALLOWED_FPS: [u32; 4] = [30, 60, 120, 144];

impl Default for Config {
    fn default() -> Self {
        Config {
            hotkey: "F8".into(),
            buffer_secs: 60,
            fps: 60,
            codec: Codec::Hevc,
            container: Container::Mp4,
            encoder_device: EncoderDevice::Gpu,
            gpu: None,
            bitrate_mbps: 20,
            record_height: 0,
            monitor: None,
            audio_mode: AudioMode::Single,
            output_device: None,
            mic_device: None,
            save_root: None,
            sound: true,
            sound_volume: 0.6,
            notify: true,
            reset_after_save: true,
            buffer_on_disk: false,
            game_names: BTreeMap::new(),
            blocked_apps: Vec::new(),
            renamed: BTreeMap::new(),
            seen_games: BTreeMap::new(),
            last_played: BTreeMap::new(),
            fireshare_url: String::new(),
            auto_update: true,
            beta_updates: false,
            editor_preview: 720,
            player_volume: 1.0,
            light_theme: false,
            matugen_theme: false,
            cleanup_gb: crate::cleanup::DEFAULT_LIMIT_GB,
            export: Default::default(),
        }
    }
}

/// Indirizzo pulito: spazi e `/` finali tolti, `https://` se manca lo schema.
pub fn normalize_url(s: &str) -> String {
    let s = s.trim().trim_end_matches('/');
    if s.is_empty() {
        return String::new();
    }
    let lower = s.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        s.to_string()
    } else {
        format!("https://{s}")
    }
}

/// Valore di `output_device`/`mic_device` che indica il device predefinito.
pub const DEFAULT_DEVICE: &str = "default";

/// ID WASAPI da aprire per un device configurato; `None` = predefinito
/// (`"default"`, senza distinzione di maiuscole, o stringa vuota).
pub fn endpoint_id(device: &str) -> Option<&str> {
    let d = device.trim();
    (!d.is_empty() && !d.eq_ignore_ascii_case(DEFAULT_DEVICE)).then_some(device)
}

/// Valore di `output_device`/`mic_device` che spegne la sorgente.
pub const OFF_DEVICE: &str = "off";

/// Scelta di un dispositivo audio nel config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceChoice {
    /// Quello predefinito di Windows (campo assente, vuoto o `"default"`).
    Default,
    /// Sorgente spenta (`"off"`).
    Off,
    /// ID WASAPI di un dispositivo preciso.
    Id(String),
}

impl DeviceChoice {
    pub fn from_cfg(v: Option<&str>) -> DeviceChoice {
        match v.map(str::trim) {
            None | Some("") => DeviceChoice::Default,
            Some(d) if d.eq_ignore_ascii_case(DEFAULT_DEVICE) => DeviceChoice::Default,
            Some(d) if d.eq_ignore_ascii_case(OFF_DEVICE) => DeviceChoice::Off,
            Some(d) => DeviceChoice::Id(d.to_string()),
        }
    }

    pub fn to_cfg(&self) -> Option<String> {
        match self {
            DeviceChoice::Default => None,
            DeviceChoice::Off => Some(OFF_DEVICE.into()),
            DeviceChoice::Id(id) => Some(id.clone()),
        }
    }

    pub fn is_on(&self) -> bool {
        *self != DeviceChoice::Off
    }

    /// Dispositivo che il motore apre davvero con i dispositivi `active` e
    /// il predefinito `default` di adesso ("" = nessuno). Se cambia mentre
    /// il buffer gira (cuffie accese, mic scollegato o ricollegato) la
    /// sorgente va riaperta.
    pub fn resolve(&self, active: &[String], default: Option<&str>) -> String {
        let def = default.unwrap_or_default().to_string();
        match self {
            DeviceChoice::Off => String::new(),
            DeviceChoice::Default => def,
            DeviceChoice::Id(id) if active.contains(id) => id.clone(),
            DeviceChoice::Id(_) => def,
        }
    }

    /// ID da aprire; `None` = predefinito (o spento).
    pub fn endpoint(&self) -> Option<&str> {
        match self {
            DeviceChoice::Id(id) => Some(id),
            _ => None,
        }
    }
}

impl Config {
    pub fn output_choice(&self) -> DeviceChoice {
        DeviceChoice::from_cfg(self.output_device.as_deref())
    }

    pub fn mic_choice(&self) -> DeviceChoice {
        DeviceChoice::from_cfg(self.mic_device.as_deref())
    }

    /// Non fallisce mai: file assente o invalido -> default. Applica `normalized()`.
    pub fn load(path: &Path) -> Config {
        Config::load_checked(path).0
    }

    /// Come [`Config::load`], ma restituisce anche il motivo per cui il file
    /// esistente non è stato usato (lettura o TOML non validi), da mettere nel log.
    pub fn load_checked(path: &Path) -> (Config, Option<String>) {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return (Config::default(), None),
            Err(e) => {
                let msg = format!("lettura di {}: {e}", path.display());
                return (Config::default(), Some(msg));
            }
        };
        match toml::from_str::<Config>(&text) {
            Ok(c) => (c.normalized(), None),
            Err(e) => {
                // Una copia da parte: il prossimo salvataggio sovrascrive il file.
                let mut bad = path.as_os_str().to_owned();
                bad.push(".rovinato");
                let kept = std::fs::write(&bad, &text).is_ok();
                let msg = format!(
                    "{} non valido, uso i default{}: {e}",
                    path.display(),
                    if kept { " (copia in .rovinato)" } else { "" }
                );
                (Config::default(), Some(msg))
            }
        }
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let text = toml::to_string_pretty(self).map_err(io::Error::other)?;
        crate::fsutil::write_atomic(path, text.as_bytes())
    }

    /// Vero se il passaggio a `new` richiede di riavviare il motore. Suono e
    /// notifica li legge la tray a ogni salvataggio, quindi non contano.
    pub fn needs_restart(&self, new: &Config) -> bool {
        let strip = |c: &Config| Config {
            sound: true,
            sound_volume: 0.0,
            notify: true,
            hotkey: String::new(),
            fireshare_url: String::new(),
            auto_update: true,
            beta_updates: false,
            editor_preview: 0,
            player_volume: 0.0,
            light_theme: false,
            matugen_theme: false,
            cleanup_gb: 0,
            export: Default::default(),
            // Le liste dei giochi le rilegge `follow_game`.
            game_names: BTreeMap::new(),
            blocked_apps: Vec::new(),
            renamed: BTreeMap::new(),
            seen_games: BTreeMap::new(),
            last_played: BTreeMap::new(),
            ..c.clone()
        };
        strip(self) != strip(new)
    }

    pub fn normalized(mut self) -> Config {
        self.buffer_secs = self.buffer_secs.clamp(30, 600);
        self.bitrate_mbps = self.bitrate_mbps.clamp(5, 80);
        let (min, max, _) = crate::cleanup::LIMIT_GB;
        self.cleanup_gb = self.cleanup_gb.clamp(min, max);
        self.export = self.export.normalized();
        if !RECORD_HEIGHTS.contains(&self.record_height) {
            self.record_height = 0;
        }
        if !EDITOR_PREVIEWS.contains(&self.editor_preview) {
            self.editor_preview = 720;
        }
        self.player_volume = if self.player_volume.is_nan() {
            1.0
        } else {
            self.player_volume.clamp(0.0, 1.0)
        };
        // Su CPU c'è solo OpenH264: HEVC e AV1 non sono selezionabili.
        if self.encoder_device == EncoderDevice::Cpu {
            self.codec = Codec::H264;
        }
        self.container = self.container.for_codec(self.codec);
        // In caso di parita' vince il valore piu' basso (min_by_key e' stabile).
        self.fps = ALLOWED_FPS
            .into_iter()
            .min_by_key(|f| f.abs_diff(self.fps))
            .unwrap_or(60);
        self.fireshare_url = normalize_url(&self.fireshare_url);
        for b in &mut self.blocked_apps {
            *b = b.trim().to_lowercase();
        }
        self.blocked_apps.retain(|b| !b.is_empty());
        self.blocked_apps.sort();
        self.blocked_apps.dedup();
        self.renamed = std::mem::take(&mut self.renamed)
            .into_iter()
            .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string()))
            .filter(|(k, v)| !k.is_empty() && !v.is_empty())
            .collect();
        self.sound_volume = if self.sound_volume.is_nan() {
            0.6
        } else {
            self.sound_volume.clamp(0.0, 1.0)
        };
        self
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn device_choice_from_config() {
        use super::DeviceChoice as D;
        assert_eq!(D::from_cfg(None), D::Default);
        assert_eq!(D::from_cfg(Some("")), D::Default);
        assert_eq!(D::from_cfg(Some("default")), D::Default);
        assert_eq!(D::from_cfg(Some("off")), D::Off);
        assert_eq!(D::from_cfg(Some("OFF")), D::Off);
        assert_eq!(D::from_cfg(Some("{0.0.1}")), D::Id("{0.0.1}".into()));
        for d in [D::Default, D::Off, D::Id("{0.0.1}".into())] {
            assert_eq!(D::from_cfg(d.to_cfg().as_deref()), d);
        }
        assert!(D::Default.is_on() && !D::Off.is_on());
        assert_eq!(D::Id("x".into()).endpoint(), Some("x"));
        assert_eq!(D::Default.endpoint(), None);
    }

    #[test]
    fn container_from_path() {
        use super::Container as C;
        assert_eq!(C::of("a.b.MKV".as_ref()), Some(C::Mkv));
        assert_eq!(C::of("a.mov".as_ref()), Some(C::Mov));
        assert_eq!(C::of("a.mp4.tmp".as_ref()), None);
        assert_eq!(C::of("mp4".as_ref()), None);
        assert_eq!(C::Mov.for_codec(Codec::Av1), C::Mp4);
        assert_eq!(C::Mov.for_codec(Codec::Hevc), C::Mov);
        assert_eq!(C::Mkv.for_codec(Codec::Av1), C::Mkv);
        // Config di prima: MP4.
        let c: Config = toml::from_str("fps = 60").unwrap();
        assert_eq!(c.container, C::Mp4);
    }

    #[test]
    fn missing_mic_means_windows_default() {
        let c: Config = toml::from_str("fps = 60").unwrap();
        assert_eq!(c.mic_choice(), super::DeviceChoice::Default);
        assert_eq!(c.output_choice(), super::DeviceChoice::Default);
        let c: Config = toml::from_str("mic_device = \"off\"").unwrap();
        assert!(!c.mic_choice().is_on());
    }

    #[test]
    fn restart_only_for_engine_fields() {
        let a = Config::default();
        let mut b = a.clone();
        b.sound = false;
        b.sound_volume = 0.2;
        b.notify = false;
        assert!(!a.needs_restart(&b));
        b.bitrate_mbps = 50;
        assert!(a.needs_restart(&b));
        let mut c = a.clone();
        c.save_root = Some("D:/Clip".into());
        assert!(a.needs_restart(&c));
    }

    use super::*;

    #[test]
    fn fireshare_url_normalized() {
        assert_eq!(
            normalize_url(" clip.example.org/ "),
            "https://clip.example.org"
        );
        assert_eq!(
            normalize_url("http://192.168.1.5:8080//"),
            "http://192.168.1.5:8080"
        );
        assert_eq!(normalize_url("HTTPS://X.it"), "HTTPS://X.it");
        assert_eq!(normalize_url("  "), "");
    }

    #[test]
    fn editor_preview_default_and_bad_values() {
        let c = Config::default();
        assert_eq!(c.editor_preview, 720);
        let p = tmp("preview");
        std::fs::write(&p, "editor_preview = 333\n").unwrap();
        assert_eq!(Config::load(&p).editor_preview, 720);
        std::fs::write(&p, "editor_preview = 1080\n").unwrap();
        assert_eq!(Config::load(&p).editor_preview, 1080);
        // Non tocca la registrazione.
        let b = Config {
            editor_preview: 540,
            ..Config::default()
        };
        assert!(!c.needs_restart(&b));
    }

    #[test]
    fn damaged_config_is_kept_aside() {
        let p = tmp("rovinato");
        std::fs::write(&p, "buffer_secs = 90\nfps = = 60\n").unwrap();
        let (c, err) = Config::load_checked(&p);
        assert_eq!(c, Config::default());
        assert!(err.is_some());
        c.save(&p).unwrap();
        let mut bad = p.into_os_string();
        bad.push(".rovinato");
        let kept = std::fs::read_to_string(&bad).unwrap();
        assert!(kept.contains("buffer_secs = 90"));
        let _ = std::fs::remove_file(&bad);
    }

    #[test]
    fn record_height_default_bad_values_and_restart() {
        let c = Config::default();
        assert_eq!(c.record_height, 0, "di base risoluzione originale");
        let p = tmp("res");
        std::fs::write(&p, "record_height = 1000\n").unwrap();
        assert_eq!(Config::load(&p).record_height, 0);
        std::fs::write(&p, "record_height = 720\n").unwrap();
        assert_eq!(Config::load(&p).record_height, 720);
        let b = Config {
            record_height: 720,
            ..Config::default()
        };
        assert!(c.needs_restart(&b), "cambia l'encoder: riavvio");
    }

    #[test]
    fn default_url_and_auto_update() {
        let c = Config::default();
        assert_eq!(c.fireshare_url, "", "nessun server di base");
        assert!(c.auto_update);
        assert!(!c.beta_updates, "di base solo le build stabili");
        let p = tmp("fs");
        std::fs::write(&p, "fireshare_url = \"clip.example.org/\"\n").unwrap();
        let c = Config::load(&p);
        assert_eq!(c.fireshare_url, "https://clip.example.org");
        assert!(c.auto_update);
        let d = Config {
            fireshare_url: "https://altro".into(),
            auto_update: false,
            ..Default::default()
        };
        assert!(!Config::default().needs_restart(&d));
        // Cambiare il tasto non riavvia il motore: la tray lo registra di nuovo.
        let h = Config {
            hotkey: "Ctrl+F9".into(),
            ..Default::default()
        };
        assert!(!Config::default().needs_restart(&h));
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("clipping-cfg-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d.join("config.toml")
    }

    #[test]
    fn default_values() {
        let c = Config::default();
        assert_eq!(c.hotkey, "F8");
        assert_eq!(c.buffer_secs, 60);
        assert_eq!(c.fps, 60);
        assert_eq!(c.codec, Codec::Hevc);
        let cpu = Config {
            encoder_device: EncoderDevice::Cpu,
            ..Config::default()
        }
        .normalized();
        assert_eq!(cpu.codec, Codec::H264);
        let cpu_av1 = Config {
            codec: Codec::Av1,
            encoder_device: EncoderDevice::Cpu,
            ..Config::default()
        }
        .normalized();
        assert_eq!(cpu_av1.codec, Codec::H264);
        assert_eq!(c.bitrate_mbps, 20);
        assert_eq!(c.audio_mode, AudioMode::Single);
        assert!(c.sound);
        assert!(c.notify);
        assert_eq!(c.sound_volume, 0.6);
    }

    #[test]
    fn bitrate_default_20() {
        assert_eq!(Config::default().bitrate_mbps, 20);
    }

    #[test]
    fn bitrate_clamped() {
        let low = Config {
            bitrate_mbps: 2,
            ..Config::default()
        };
        let high = Config {
            bitrate_mbps: 200,
            ..Config::default()
        };
        assert_eq!(low.normalized().bitrate_mbps, 5);
        assert_eq!(high.normalized().bitrate_mbps, 80);
    }

    #[test]
    fn old_quality_key_ignored() {
        let p = tmp("old_quality.toml");
        std::fs::write(&p, "quality = \"Balanced\"\nbuffer_secs = 90\n").unwrap();
        let (c, err) = Config::load_checked(&p);
        assert!(err.is_none(), "{err:?}");
        assert_eq!(c.bitrate_mbps, 20);
        assert_eq!(c.buffer_secs, 90);
    }

    #[test]
    fn buffer_clamped() {
        let lo = Config {
            buffer_secs: 10,
            ..Config::default()
        }
        .normalized();
        let hi = Config {
            buffer_secs: 9999,
            ..Config::default()
        }
        .normalized();
        assert_eq!(lo.buffer_secs, 30);
        assert_eq!(hi.buffer_secs, 600);
    }

    #[test]
    fn fps_snapped() {
        assert_eq!(
            Config {
                fps: 75,
                ..Config::default()
            }
            .normalized()
            .fps,
            60
        );
        assert_eq!(
            Config {
                fps: 200,
                ..Config::default()
            }
            .normalized()
            .fps,
            144
        );
    }

    #[test]
    fn volume_clamped() {
        assert_eq!(
            Config {
                sound_volume: 3.0,
                ..Config::default()
            }
            .normalized()
            .sound_volume,
            1.0
        );
        assert_eq!(
            Config {
                sound_volume: -1.0,
                ..Config::default()
            }
            .normalized()
            .sound_volume,
            0.0
        );
    }

    #[test]
    fn roundtrip_toml() {
        let p = tmp("roundtrip");
        let mut c = Config {
            codec: Codec::H264,
            mic_device: Some("Mic".into()),
            ..Config::default()
        };
        c.game_names.insert("game.exe".into(), "Game".into());
        c.renamed.insert("overwatch.exe".into(), "OW".into());
        c.seen_games
            .insert("overwatch.exe".into(), "Overwatch".into());
        c.last_played.insert("overwatch.exe".into(), 1_765_000_000);
        c.save(&p).unwrap();
        assert_eq!(Config::load(&p), c);
    }

    #[test]
    fn renamed_cleaned() {
        let mut c = Config::default();
        c.renamed.insert(" OW.exe ".into(), " Overwatch ".into());
        c.renamed.insert("x.exe".into(), "  ".into());
        let c = c.normalized();
        assert_eq!(c.renamed.len(), 1);
        assert_eq!(c.renamed["ow.exe"], "Overwatch");
    }

    #[test]
    fn invalid_file_gives_default() {
        let p = tmp("invalid");
        std::fs::write(&p, "{{{").unwrap();
        assert_eq!(Config::load(&p), Config::default());
    }

    #[test]
    fn load_checked_reports_parse_error() {
        let p = tmp("checked-invalid");
        std::fs::write(&p, "buffer_secs = \"tanti\"\n").unwrap();
        let (c, err) = Config::load_checked(&p);
        assert_eq!(c, Config::default());
        let err = err.expect("errore di parsing");
        assert!(err.contains("buffer_secs"), "{err}");
    }

    #[test]
    fn load_checked_missing_file_is_not_an_error() {
        let p = tmp("checked-missing");
        let _ = std::fs::remove_file(&p);
        assert_eq!(Config::load_checked(&p), (Config::default(), None));
    }

    #[test]
    fn device_default_means_system_endpoint() {
        assert_eq!(endpoint_id("default"), None);
        assert_eq!(endpoint_id(" Default "), None);
        assert_eq!(endpoint_id(""), None);
        assert_eq!(
            endpoint_id("{0.0.1.00000000}.{abc}"),
            Some("{0.0.1.00000000}.{abc}")
        );
    }

    #[test]
    fn partial_file_keeps_defaults() {
        let p = tmp("partial");
        std::fs::write(&p, "buffer_secs = 120\n").unwrap();
        let c = Config::load(&p);
        assert_eq!(
            c,
            Config {
                buffer_secs: 120,
                ..Config::default()
            }
        );
    }

    #[test]
    fn resolved_device_follows_plug_and_default() {
        let active = vec!["a".to_string(), "b".to_string()];
        assert_eq!(DeviceChoice::Default.resolve(&active, Some("b")), "b");
        assert_eq!(DeviceChoice::Off.resolve(&active, Some("b")), "");
        assert_eq!(
            DeviceChoice::Id("a".into()).resolve(&active, Some("b")),
            "a"
        );
        // Scollegato: si usa il predefinito; ricollegato: torna il suo.
        assert_eq!(
            DeviceChoice::Id("c".into()).resolve(&active, Some("b")),
            "b"
        );
        assert_eq!(DeviceChoice::Default.resolve(&[], None), "");
    }

    #[test]
    fn game_lists_do_not_restart_and_are_clean() {
        let a = Config::default();
        let mut b = a.clone();
        b.game_names.insert("x.exe".into(), "X".into());
        b.blocked_apps.push("TeamSpeak.exe ".into());
        b.blocked_apps.push("teamspeak.exe".into());
        assert!(!a.needs_restart(&b));
        assert_eq!(
            b.normalized().blocked_apps,
            vec!["teamspeak.exe".to_string()]
        );
    }
}
