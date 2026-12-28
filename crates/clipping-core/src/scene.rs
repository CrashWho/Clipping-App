//! Scena del progetto a un istante: cosa disegnare e cosa mixare. La usano
//! sia l'anteprima sia l'export, così i due danno lo stesso risultato.

use std::path::PathBuf;

use crate::keys::Prop;
use crate::playback::{clamp_pcm, mix_add, us_to_frame};
use crate::project::{Item, Project, Source, TrackKind, TransKind};

/// Sorgente di un livello.
#[derive(Debug, Clone, PartialEq)]
pub enum LayerSrc {
    Video(PathBuf),
    Image(PathBuf),
    /// GIF animata: `src_us` è già il punto del giro.
    Gif(PathBuf),
    /// Titolo (id dell'elemento testo).
    Text(u64),
}

pub use crate::project::{Chroma, Grade};

/// Transizione in corso su un livello: `progress` 0→1 nella finestra,
/// `incoming` per l'elemento che entra (B). Posizione, scala e opacità sono
/// già risolte nel livello; il compositor usa questo solo per la tendina.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransDraw {
    pub kind: TransKind,
    pub progress: f32,
    pub incoming: bool,
}

/// Livello da disegnare, in pixel del canvas: `x`,`y` angolo in alto a
/// sinistra, dimensione nativa per `scale`, rotazione in gradi attorno al
/// centro.
#[derive(Debug, Clone, PartialEq)]
pub struct Layer {
    pub item_id: u64,
    pub src: LayerSrc,
    /// Tempo nel file (per i video).
    pub src_us: i64,
    pub x: f32,
    pub y: f32,
    pub scale: f32,
    pub rotation: f32,
    pub opacity: f32,
    pub grade: Grade,
    /// Sfondo da togliere, se acceso.
    pub chroma: Option<Chroma>,
    pub trans: Option<TransDraw>,
}

impl Layer {
    /// Avanzamento della tendina se il livello è il B di una tendina.
    pub fn wipe(&self) -> Option<f32> {
        self.trans
            .filter(|t| t.kind == TransKind::Wipe && t.incoming)
            .map(|t| t.progress)
    }
}

/// Livelli dal basso verso l'alto (V1 prima).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scene {
    pub layers: Vec<Layer>,
}

/// Livello di `it` al tempo `t` (anche fuori dall'elemento, per le
/// maniglie delle transizioni).
fn layer_of(it: &Item, t: i64) -> Option<Layer> {
    let src = match &it.source {
        Source::Video { path, .. } => LayerSrc::Video(path.clone()),
        Source::Image { path, gif_us, .. } if *gif_us > 0 => LayerSrc::Gif(path.clone()),
        Source::Image { path, .. } => LayerSrc::Image(path.clone()),
        Source::Text { .. } => LayerSrc::Text(it.id),
        Source::Audio { .. } => return None,
    };
    let inside = t.clamp(it.start_us, it.end_us() - 1);
    let rel = t - it.start_us;
    let v = |p| it.value_at(p, rel);
    let mut grade = it.grade.clone();
    grade.exposure = v(Prop::Exposure);
    grade.contrast = v(Prop::Contrast);
    grade.saturation = v(Prop::Saturation);
    grade.temperature = v(Prop::Temperature);
    grade.tint = v(Prop::Tint);
    grade.vignette = v(Prop::Vignette);
    Some(Layer {
        item_id: it.id,
        src,
        src_us: it.gif_time(t).unwrap_or_else(|| it.src_time(t)),
        x: v(Prop::X),
        y: v(Prop::Y),
        scale: v(Prop::Scale),
        rotation: v(Prop::Rotation),
        opacity: v(Prop::Opacity) * it.fade_gain(inside),
        grade,
        chroma: it.chroma.filter(|c| c.on),
        trans: None,
    })
}

/// Vero se il livello nasconde tutto quello che ha sotto: un video dritto,
/// opaco, senza sfondo tolto e grande almeno quanto il canvas (un'immagine
/// può essere trasparente).
fn covers(l: &Layer, it: &Item, w: f32, h: f32) -> bool {
    // Mezzo pixel di tolleranza sugli arrotondamenti della scala.
    const E: f32 = 0.5;
    let (nw, nh) = it.source.size();
    matches!(l.src, LayerSrc::Video(_))
        && l.chroma.is_none()
        && l.rotation == 0.0
        && l.opacity >= 0.999
        && l.x <= E
        && l.y <= E
        && l.x + nw as f32 * l.scale >= w - E
        && l.y + nh as f32 * l.scale >= h - E
}

/// Effetto della transizione `kind` a `p` (0→1) su un livello: `incoming`
/// per B, altrimenti A. `covered` = B copre tutto il canvas `w`×`h`.
fn apply_transition(
    l: &mut Layer,
    it: &Item,
    kind: TransKind,
    p: f32,
    incoming: bool,
    covered: bool,
    (w, h): (f32, f32),
) {
    let q = 1.0 - p;
    match (kind, incoming) {
        (TransKind::Dissolve, true) => l.opacity *= p,
        // Se B copre tutto, A resta pieno sotto: sfumandolo si vedrebbe il
        // nero a metà. Altrimenti (PiP, titoli, clip verticali) sfuma nella
        // seconda metà, così non sparisce di colpo.
        (TransKind::Dissolve | TransKind::Zoom | TransKind::Wipe, false) => {
            if !covered {
                l.opacity *= (2.0 * q).min(1.0)
            }
        }
        (TransKind::FadeBlack, false) => l.opacity *= (1.0 - 2.0 * p).clamp(0.0, 1.0),
        (TransKind::FadeBlack, true) => l.opacity *= (2.0 * p - 1.0).clamp(0.0, 1.0),
        (TransKind::SlideLeft, true) => l.x += w * q,
        (TransKind::SlideLeft, false) => l.x -= w * p,
        (TransKind::SlideRight, true) => l.x -= w * q,
        (TransKind::SlideRight, false) => l.x += w * p,
        (TransKind::SlideUp, true) => l.y += h * q,
        (TransKind::SlideUp, false) => l.y -= h * p,
        (TransKind::SlideDown, true) => l.y -= h * q,
        (TransKind::SlideDown, false) => l.y += h * p,
        (TransKind::Zoom, true) => {
            // Entra da più grande (130%) verso la misura vera, sfumando.
            let f = 1.0 + 0.3 * q;
            let (nw, nh) = it.source.size();
            let (sw, sh) = (nw as f32 * l.scale, nh as f32 * l.scale);
            l.x -= sw * (f - 1.0) / 2.0;
            l.y -= sh * (f - 1.0) / 2.0;
            l.scale *= f;
            l.opacity *= p;
        }
        _ => {}
    }
    l.trans = Some(TransDraw {
        kind,
        progress: p,
        incoming,
    });
}

/// Scena al tempo `t_us` della timeline. Nella finestra di una transizione
/// (centrata sul taglio) ci sono sia A sia B, A sotto.
pub fn scene_at(p: &Project, t_us: i64) -> Scene {
    let (w, h) = (p.width as f32, p.height as f32);
    let mut layers = Vec::new();
    for tr in p
        .tracks
        .iter()
        .filter(|tr| tr.kind == TrackKind::Video && !tr.hidden)
    {
        let pair = tr.items.iter().find_map(|b| {
            let (a, t) = p.active_transition(b.id)?;
            let from = b.start_us - t.dur_us / 2;
            (from..from + t.dur_us)
                .contains(&t_us)
                .then(|| (a, b, t, (t_us - from) as f32 / t.dur_us as f32))
        });
        if let Some((a, b, t, prog)) = pair {
            let covered = layer_of(b, t_us).is_some_and(|l| covers(&l, b, w, h));
            for (it, incoming) in [(a, false), (b, true)] {
                if let Some(mut l) = layer_of(it, t_us) {
                    apply_transition(&mut l, it, t.kind, prog, incoming, covered, (w, h));
                    layers.push(l);
                }
            }
        } else if let Some(it) = tr
            .items
            .iter()
            .find(|i| i.start_us <= t_us && t_us < i.end_us())
            && let Some(l) = layer_of(it, t_us)
        {
            layers.push(l);
        }
    }
    Scene { layers }
}

/// Elementi che hanno audio nel mix: (elemento, volume traccia, stream).
pub fn audio_items(p: &Project) -> Vec<(&Item, f32, usize)> {
    p.tracks
        .iter()
        .filter(|t| !t.muted)
        .flat_map(|t| {
            t.items.iter().filter_map(move |i| match &i.source {
                _ if i.speed_mute && !i.normal() => None,
                Source::Audio { stream, .. } => Some((i, t.volume, *stream)),
                Source::Video { audio: true, .. } => Some((i, t.volume, 0)),
                _ => None,
            })
        })
        .collect()
}

/// `n` frame stereo (48 kHz) del mix dal tempo `t_us`. `read(elemento,
/// tempo nel file, frame)` dà i campioni della sorgente; volume elemento ×
/// traccia e dissolvenze si applicano qui.
pub fn mix_at(
    p: &Project,
    t_us: i64,
    n: usize,
    mut read: impl FnMut(&Item, i64, usize) -> Vec<f32>,
) -> Vec<f32> {
    let mut mix = vec![0f32; n * 2];
    let span = (n as i64 * 1_000_000) / crate::playback::MIX_RATE as i64;
    let end = t_us + span;
    for (it, tvol, _) in audio_items(p) {
        // Transizioni: B parte mezza finestra prima, A finisce mezza dopo.
        let pre = p.active_transition(it.id).map_or(0, |(_, t)| t.dur_us / 2);
        let post = next_transition(p, it.id).map_or(0, |d| d / 2);
        let (lo, hi) = (it.start_us - pre, it.end_us() + post);
        if end <= lo || t_us >= hi {
            continue;
        }
        // Parte del blocco coperta dall'elemento.
        let from = t_us.max(lo);
        let to = end.min(hi);
        let off = us_to_frame(from - t_us) as usize;
        let len = (us_to_frame(to - t_us) as usize).min(n).saturating_sub(off);
        if len == 0 {
            continue;
        }
        let pcm = read(it, it.src_time(from), len);
        let mid = (from + to) / 2;
        let mut gain = it.value_at(Prop::Volume, mid - it.start_us)
            * tvol
            * it.fade_gain(mid.clamp(it.start_us, it.end_us() - 1));
        // Incrocio a potenza costante.
        let quarter = std::f32::consts::FRAC_PI_2;
        if pre > 0 && mid < it.start_us + pre {
            let x = (mid - lo) as f32 / (2 * pre) as f32;
            gain *= (x.clamp(0.0, 1.0) * quarter).sin();
        }
        if post > 0 && mid >= it.end_us() - post {
            let x = (mid - (it.end_us() - post)) as f32 / (2 * post) as f32;
            gain *= (x.clamp(0.0, 1.0) * quarter).cos();
        }
        mix_add(&mut mix[off * 2..], &pcm, gain);
    }
    clamp_pcm(&mut mix);
    mix
}

/// Durata della transizione dell'elemento che segue `id` (se `id` ne è il
/// partner).
fn next_transition(p: &Project, id: u64) -> Option<i64> {
    let (t, i) = p.find(id)?;
    let next = p.tracks[t].items.get(i + 1)?;
    let (a, tr) = p.active_transition(next.id)?;
    (a.id == id).then_some(tr.dur_us)
}

/// Elemento visibile sotto il punto `x`,`y` del canvas al tempo `t`, dal più
/// alto, tenendo conto della rotazione. Dà l'id e la distanza del punto
/// dall'angolo in alto a sinistra (per spostarlo trascinando).
pub fn hit_at(p: &Project, t: i64, x: f32, y: f32) -> Option<(u64, f32, f32)> {
    p.items_at(t).into_iter().rev().find_map(|it| {
        let v = |p| it.value_at(p, t - it.start_us);
        let (ix, iy, scale) = (v(Prop::X), v(Prop::Y), v(Prop::Scale));
        let (w, h) = it.source.size();
        let (w, h) = (w as f32 * scale, h as f32 * scale);
        let (cx, cy) = (ix + w / 2.0, iy + h / 2.0);
        // Punto riportato nel riquadro non ruotato.
        let (s, c) = (-v(Prop::Rotation)).to_radians().sin_cos();
        let (dx, dy) = (x - cx, y - cy);
        let (rx, ry) = (dx * c - dy * s, dx * s + dy * c);
        (rx.abs() <= w / 2.0 && ry.abs() <= h / 2.0).then_some((it.id, x - ix, y - iy))
    })
}

/// Rotazione (gradi, −180…180, oraria) che porta la maniglia sopra il
/// centro `cx`,`cy` verso il punto `x`,`y`. Vicino ai multipli di 45° si
/// aggancia.
pub fn rotation_toward(cx: f32, cy: f32, x: f32, y: f32) -> f32 {
    let deg = (x - cx).atan2(cy - y).to_degrees();
    let snapped = (deg / 45.0).round() * 45.0;
    let deg = if (deg - snapped).abs() <= 3.0 {
        snapped
    } else {
        deg
    };
    if deg > 180.0 { deg - 360.0 } else { deg }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{Item, Source, TrackKind};

    fn video(path: &str, start: i64, dur: i64) -> Item {
        Item::new(
            Source::Video {
                path: path.into(),
                src_dur_us: 60_000_000,
                w: 1920,
                h: 1080,
                audio: true,
            },
            start,
            0,
            dur,
        )
    }

    fn two_tracks() -> Project {
        let mut p = Project::from_clip("a.mp4".as_ref(), 1920, 1080, 60, 10_000_000, 0);
        let t = p.add_track(TrackKind::Video);
        let mut it = video("b.mp4", 1_000_000, 2_000_000);
        it.in_us = 5_000_000;
        it.fade_in_us = 1_000_000;
        p.add_item(t, it).unwrap();
        p
    }

    #[test]
    fn v1_below_v2_and_src_time() {
        let p = two_tracks();
        let s = scene_at(&p, 1_500_000);
        assert_eq!(s.layers.len(), 2);
        assert_eq!(s.layers[0].src, LayerSrc::Video("a.mp4".into()));
        assert_eq!(s.layers[1].src, LayerSrc::Video("b.mp4".into()));
        assert_eq!(s.layers[0].src_us, 1_500_000);
        // in 5 s + (1,5 - 1) s
        assert_eq!(s.layers[1].src_us, 5_500_000);
    }

    #[test]
    fn half_fade_is_half_opacity() {
        let p = two_tracks();
        let s = scene_at(&p, 1_500_000);
        assert!((s.layers[1].opacity - 0.5).abs() < 1e-4);
        assert_eq!(s.layers[0].opacity, 1.0);
    }

    #[test]
    fn hidden_track_is_absent() {
        let mut p = two_tracks();
        p.tracks[1].hidden = true;
        let s = scene_at(&p, 1_500_000);
        assert_eq!(s.layers.len(), 1);
        assert_eq!(s.layers[0].src, LayerSrc::Video("a.mp4".into()));
    }

    #[test]
    fn outside_every_item_is_empty() {
        let p = two_tracks();
        assert!(scene_at(&p, 20_000_000).layers.is_empty());
        assert!(scene_at(&p, -1).layers.is_empty());
    }

    #[test]
    fn v1_project_loads_with_same_scene() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/v1.clipproj");
        let p = Project::load(path.as_ref()).unwrap();
        let s = scene_at(&p, 2_500_000);
        assert_eq!(s.layers.len(), 2);
        assert_eq!(p.version, crate::project::VERSION);
        let img = &s.layers[1];
        assert_eq!(img.src, LayerSrc::Image("C:/Clip/img.png".into()));
        assert_eq!(
            (img.x, img.y, img.scale, img.rotation),
            (1200.0, 60.0, 0.5, 0.0)
        );
        assert!((img.opacity - 0.8).abs() < 1e-6);
        // Dissolvenza in uscita del primo video: a 9,5 s metà.
        let s = scene_at(&p, 9_500_000);
        assert!((s.layers[0].opacity - 0.5).abs() < 1e-4);
    }

    #[test]
    fn mix_applies_item_and_track_volume_and_offset() {
        let mut p = Project::from_clip("a.mp4".as_ref(), 1920, 1080, 60, 10_000_000, 0);
        let t = p.add_track(TrackKind::Audio);
        let mut it = Item::new(
            Source::Audio {
                path: "m.wav".into(),
                stream: 0,
                src_dur_us: 10_000_000,
            },
            10_000,
            0,
            1_000_000,
        );
        it.volume = 0.5;
        p.add_item(t, it).unwrap();
        p.tracks[t].volume = 0.5;
        let mut asked = Vec::new();
        // 20 ms dal tempo 0: l'elemento parte a 10 ms, cioè frame 480.
        let mix = mix_at(&p, 0, 960, |it, at, n| {
            asked.push((it.id, at, n));
            vec![1.0; n * 2]
        });
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].1, 0);
        assert_eq!(asked[0].2, 480);
        assert_eq!(mix[479 * 2], 0.0);
        assert!((mix[480 * 2] - 0.25).abs() < 1e-6);
        assert_eq!(mix.len(), 960 * 2);
    }

    #[test]
    fn mix_skips_muted_tracks_and_clamps() {
        let mut p = Project::from_clip("a.mp4".as_ref(), 1920, 1080, 60, 10_000_000, 0);
        let t = p.add_track(TrackKind::Video);
        p.add_item(t, video("b.mp4", 0, 1_000_000)).unwrap();
        let t2 = p.add_track(TrackKind::Video);
        p.add_item(t2, video("c.mp4", 0, 1_000_000)).unwrap();
        let mix = mix_at(&p, 0, 100, |_, _, n| vec![0.8; n * 2]);
        assert_eq!(mix[0], 1.0);
        p.tracks[t2].muted = true;
        let mix = mix_at(&p, 0, 100, |_, _, n| vec![0.8; n * 2]);
        assert!((mix[0] - 0.8).abs() < 1e-6);
    }

    #[test]
    fn hit_follows_rotation() {
        let mut p = Project::from_clip("a.mp4".as_ref(), 1920, 1080, 60, 10_000_000, 0);
        let t = p.add_track(TrackKind::Video);
        let mut it = video("b.mp4", 0, 1_000_000);
        // 192×108 centrato in (1000, 500).
        it.scale = 0.1;
        it.x = 904.0;
        it.y = 446.0;
        let id = p.add_item(t, it).unwrap();
        let v1 = p.tracks[0].items[0].id;
        // Dentro il riquadro: l'elemento sopra.
        assert_eq!(hit_at(&p, 0, 1090.0, 500.0).map(|h| h.0), Some(id));
        // Ruotato di 90°: il punto a destra cade fuori (prende V1 sotto),
        // quello sopra il centro dentro.
        p.item_mut(id).unwrap().rotation = 90.0;
        assert_eq!(hit_at(&p, 0, 1090.0, 500.0).map(|h| h.0), Some(v1));
        let h = hit_at(&p, 0, 1000.0, 420.0).unwrap();
        assert_eq!(h.0, id);
        assert_eq!((h.1, h.2), (96.0, -26.0));
        // Fuori da tutto.
        assert_eq!(hit_at(&p, 0, 5000.0, 5000.0), None);
    }

    #[test]
    fn gif_loops_or_stops_on_last_frame() {
        let mut p = Project::from_clip("a.mp4".as_ref(), 1920, 1080, 60, 10_000_000, 0);
        let id = p.paste_image_on("g.gif".as_ref(), 100, 100, 1_200_000, 1_000_000, None);
        assert_eq!(p.item(id).unwrap().dur_us, crate::project::IMAGE_US);
        let at = |p: &Project, t| {
            let l = scene_at(p, t).layers.remove(1);
            assert_eq!(l.src, LayerSrc::Gif("g.gif".into()));
            l.src_us
        };
        assert_eq!(at(&p, 1_000_000), 0);
        assert_eq!(at(&p, 2_300_000), 100_000);
        p.item_mut(id).unwrap().gif_once = true;
        assert_eq!(at(&p, 2_300_000), 1_199_999);
        // Diviso a metà giro, il secondo pezzo continua da lì.
        p.item_mut(id).unwrap().gif_once = false;
        p.split(id, 1_700_000).unwrap();
        assert_eq!(at(&p, 1_800_000), 800_000);
        // Una GIF lunga entra intera.
        let id = p.paste_image_on("h.gif".as_ref(), 10, 10, 5_000_000, 6_000_000, None);
        assert_eq!(p.item(id).unwrap().dur_us, 5_000_000);
    }

    #[test]
    fn chroma_reaches_the_layer_only_when_on() {
        let mut p = two_tracks();
        let id = p.tracks[1].items[0].id;
        assert_eq!(scene_at(&p, 1_500_000).layers[1].chroma, None);
        let key = Chroma::default();
        p.item_mut(id).unwrap().chroma = Some(key);
        assert_eq!(scene_at(&p, 1_500_000).layers[1].chroma, Some(key));
        let json = serde_json::to_string(&p).unwrap();
        assert_eq!(serde_json::from_str::<Project>(&json).unwrap(), p);
        p.item_mut(id).unwrap().chroma = Some(Chroma { on: false, ..key });
        assert_eq!(scene_at(&p, 1_500_000).layers[1].chroma, None);
    }

    #[test]
    fn rotation_toward_handle() {
        assert_eq!(rotation_toward(0.0, 0.0, 0.0, -10.0), 0.0);
        assert_eq!(rotation_toward(0.0, 0.0, 10.0, 0.0), 90.0);
        assert_eq!(rotation_toward(0.0, 0.0, -10.0, 0.0), -90.0);
        assert_eq!(rotation_toward(0.0, 0.0, 0.0, 10.0), 180.0);
        // 44° si aggancia a 45, 30° no.
        let a = 44f32.to_radians();
        assert_eq!(rotation_toward(0.0, 0.0, a.sin(), -a.cos()), 45.0);
        let a = 30f32.to_radians();
        assert!((rotation_toward(0.0, 0.0, a.sin(), -a.cos()) - 30.0).abs() < 1e-3);
    }

    #[test]
    fn text_item_is_text_layer_on_top() {
        use crate::project::{IMAGE_US, TextStyle};
        let mut p = two_tracks();
        let id = p.add_text(TextStyle::default(), 400, 100, 1_200_000);
        let it = p.item(id).unwrap();
        assert_eq!((it.start_us, it.dur_us), (1_200_000, IMAGE_US));
        assert_eq!((it.x, it.y), (760.0, 490.0));
        // Sopra il video di V2 che occupa 1–3 s: traccia nuova, la più alta.
        let t = p.track_of(id).unwrap();
        assert_eq!(
            t,
            p.tracks
                .iter()
                .rposition(|t| t.kind == TrackKind::Video)
                .unwrap()
        );
        let s = scene_at(&p, 1_500_000);
        assert_eq!(s.layers.last().unwrap().src, LayerSrc::Text(id));
        // Niente file: non è mancante e non è nei media.
        assert!(
            p.missing_sources()
                .iter()
                .all(|m| !m.as_os_str().is_empty())
        );
        assert!(!p.media_files().iter().any(|m| m.as_os_str().is_empty()));
    }

    #[test]
    fn text_source_roundtrips_json() {
        use crate::project::{Align, TextStyle};
        let mut p = two_tracks();
        let style = TextStyle {
            text: "Ace!".into(),
            outline: Some(([0, 0, 0, 255], 6.0)),
            align: Align::Left,
            ..TextStyle::default()
        };
        let id = p.add_text(style.clone(), 300, 120, 0);
        let json = serde_json::to_string(&p).unwrap();
        let back: Project = serde_json::from_str(&json).unwrap();
        assert_eq!(back, p);
        // Nuovo stile più largo: resta centrato.
        let (x0, w0) = (p.item(id).unwrap().x, 300.0);
        p.set_text_style(id, style, 500, 120);
        let it = p.item(id).unwrap();
        assert_eq!(it.x + 250.0, x0 + w0 / 2.0);
    }

    /// V1: due pezzi della stessa clip (taglio a 4 s), con file lungo 10 s.
    fn cut_at_4s() -> (Project, u64, u64) {
        let mut p = Project::from_clip("a.mp4".as_ref(), 1920, 1080, 60, 10_000_000, 0);
        let a = p.tracks[0].items[0].id;
        let b = p.split(a, 4_000_000).unwrap();
        // A finisce a 4 s nel file, B riparte da 6 s: maniglie da 2 s ai lati.
        p.trim_end(a, 3_000_000);
        p.trim_start(b, 3_000_000);
        p.item_mut(b).unwrap().in_us = 6_000_000;
        (p, a, b)
    }

    #[test]
    fn transition_needs_adjacent_item() {
        use crate::project::{TransKind, Transition};
        let mut p = two_tracks();
        let v2 = p.tracks[1].items[0].id;
        let t = Transition {
            kind: TransKind::Dissolve,
            dur_us: 500_000,
        };
        assert!(!p.set_transition(v2, Some(t)), "nessun elemento prima");
        let (mut p, a, b) = cut_at_4s();
        assert!(p.set_transition(b, Some(t)));
        // Niente si sposta: la transizione usa i frame oltre il taglio.
        assert_eq!(p.item(b).unwrap().start_us, 3_000_000);
        assert_eq!(p.item(a).unwrap().end_us(), 3_000_000);
        assert!(p.set_transition(b, None));
        assert_eq!(p.item(b).unwrap().trans_in, None);
    }

    #[test]
    fn transition_duration_is_limited() {
        use crate::project::{TransKind, Transition};
        let (mut p, a, b) = cut_at_4s();
        // Oltre 2 s si riduce al massimo; troppo corta sale al minimo.
        let t = Transition {
            kind: TransKind::Wipe,
            dur_us: 9_000_000,
        };
        assert!(p.set_transition(b, Some(t)));
        assert_eq!(p.item(b).unwrap().trans_in.unwrap().dur_us, 2_000_000);
        // Maniglia di A corta (0,3 s dopo la fine nel file): limite 0,6 s.
        let it = p.item_mut(a).unwrap();
        it.in_us = 6_700_000;
        p.trim_end(a, 3_000_000);
        assert!(p.set_transition(b, Some(t)));
        assert_eq!(p.item(b).unwrap().trans_in.unwrap().dur_us, 600_000);
        // Nessuna maniglia: impossibile.
        p.item_mut(a).unwrap().in_us = 7_000_000;
        assert!(!p.set_transition(b, Some(t)));
    }

    #[test]
    fn deleting_or_moving_partner_drops_transition() {
        use crate::project::{TransKind, Transition};
        let t = Transition {
            kind: TransKind::Dissolve,
            dur_us: 500_000,
        };
        let (mut p, a, b) = cut_at_4s();
        p.set_transition(b, Some(t));
        p.delete(a).unwrap();
        assert_eq!(p.item(b).unwrap().trans_in, None);
        assert_eq!(p.item(b).unwrap().start_us, 3_000_000, "B non si sposta");
        let (mut p, _, b) = cut_at_4s();
        p.set_transition(b, Some(t));
        p.move_item(b, 0, 3_500_000).unwrap();
        assert_eq!(p.item(b).unwrap().trans_in, None);
        // Dividere B: la metà destra non eredita la transizione.
        let (mut p, _, b) = cut_at_4s();
        p.set_transition(b, Some(t));
        let r = p.split(b, 5_000_000).unwrap();
        assert!(p.item(b).unwrap().trans_in.is_some());
        assert_eq!(p.item(r).unwrap().trans_in, None);
    }

    #[test]
    fn scene_draws_both_items_during_transition() {
        use crate::project::{TransKind, Transition};
        let (mut p, a, b) = cut_at_4s();
        let t = Transition {
            kind: TransKind::Dissolve,
            dur_us: 1_000_000,
        };
        p.set_transition(b, Some(t));
        // Finestra 2,5–3,5 s attorno al taglio (3 s).
        let s = scene_at(&p, 2_400_000);
        assert_eq!(s.layers.len(), 1);
        let s = scene_at(&p, 2_750_000);
        assert_eq!(s.layers.len(), 2);
        assert_eq!((s.layers[0].item_id, s.layers[1].item_id), (a, b));
        let (la, lb) = (&s.layers[0], &s.layers[1]);
        let pr = lb.trans.unwrap().progress;
        assert!((pr - 0.25).abs() < 1e-4);
        assert!(lb.trans.unwrap().incoming && !la.trans.unwrap().incoming);
        // B prima del suo inizio: 0,25 s prima di 6 s nel file.
        assert_eq!(lb.src_us, 5_750_000);
        assert!((lb.opacity - 0.25).abs() < 1e-4);
        // A dopo la sua fine: 3,25 s nel file.
        let s = scene_at(&p, 3_250_000);
        assert_eq!(s.layers[0].src_us, 3_250_000);
        assert!((s.layers[1].trans.unwrap().progress - 0.75).abs() < 1e-4);
        assert_eq!(scene_at(&p, 3_500_000).layers.len(), 1);
    }

    #[test]
    fn slide_moves_both_layers() {
        use crate::project::{TransKind, Transition};
        let (mut p, _, b) = cut_at_4s();
        let t = Transition {
            kind: TransKind::SlideLeft,
            dur_us: 1_000_000,
        };
        p.set_transition(b, Some(t));
        let s = scene_at(&p, 3_000_000);
        // A metà: A spostato di mezza larghezza a sinistra, B a destra.
        assert_eq!(s.layers[0].x, -960.0);
        assert_eq!(s.layers[1].x, 960.0);
        assert_eq!(s.layers[1].opacity, 1.0);
    }

    #[test]
    fn mix_crossfades_at_constant_power() {
        use crate::project::{TransKind, Transition};
        // Audio su traccia audio: due pezzi tagliati a 3 s con maniglie.
        let mut p = Project::from_clip("a.mp4".as_ref(), 1920, 1080, 60, 10_000_000, 2);
        let at = p
            .tracks
            .iter()
            .position(|t| t.kind == TrackKind::Audio)
            .unwrap();
        let a = p.tracks[at].items[0].id;
        let b = p.split(a, 4_000_000).unwrap();
        p.trim_end(a, 3_000_000);
        p.trim_start(b, 3_000_000);
        p.item_mut(b).unwrap().in_us = 6_000_000;
        let t = Transition {
            kind: TransKind::Dissolve,
            dur_us: 1_000_000,
        };
        assert!(p.set_transition(b, Some(t)));
        // A metà della finestra entrambi a √½: somma 2·0,5·√½ ≈ 0,707.
        let mut asked = Vec::new();
        let mix = mix_at(&p, 2_990_000, 960, |it, at, n| {
            asked.push((it.id, at));
            vec![0.5; n * 2]
        });
        assert_eq!(asked.len(), 2);
        assert!(asked.contains(&(a, 2_990_000)), "{asked:?}");
        assert!(asked.contains(&(b, 5_990_000)), "{asked:?}");
        assert!((mix[0] - 0.707).abs() < 0.01, "{}", mix[0]);
        // Fuori dalla finestra solo uno.
        let mut n = 0;
        mix_at(&p, 4_000_000, 960, |_, _, k| {
            n += 1;
            vec![0.0; k * 2]
        });
        assert_eq!(n, 1);
    }

    #[test]
    fn scene_and_mix_follow_keyframes() {
        use crate::keys::Prop;
        let (mut p, a, _) = cut_at_4s();
        let it = p.item_mut(a).unwrap();
        it.set_key(Prop::X, 0, 0.0);
        it.set_key(Prop::X, 2_000_000, 200.0);
        it.set_key(Prop::Exposure, 0, 1.0);
        let l = &scene_at(&p, 1_000_000).layers[0];
        assert_eq!(l.x, 100.0);
        assert_eq!(l.grade.exposure, 1.0);
        // Volume animato su una traccia audio.
        let mut p = Project::from_clip("a.mp4".as_ref(), 1920, 1080, 60, 10_000_000, 1);
        for it in p.tracks.iter_mut().flat_map(|t| t.items.iter_mut()) {
            it.set_key(Prop::Volume, 0, 0.0);
            it.set_key(Prop::Volume, 2_000_000, 1.0);
        }
        let mix = mix_at(&p, 1_000_000, 4, |_, _, n| vec![1.0; n * 2]);
        assert!((mix[0] - 0.5).abs() < 0.01, "{}", mix[0]);
    }

    #[test]
    fn outgoing_item_fades_out_too() {
        use crate::project::{TransKind, Transition};
        // B più piccolo del canvas (PiP, clip verticale): A non deve restare
        // pieno fino alla fine e poi sparire di colpo.
        for kind in [TransKind::Dissolve, TransKind::Zoom, TransKind::Wipe] {
            let (mut p, a, b) = cut_at_4s();
            p.item_mut(b).unwrap().scale = 0.5;
            let t = Transition {
                kind,
                dur_us: 1_000_000,
            };
            assert!(p.set_transition(b, Some(t)));
            let at = |t| {
                scene_at(&p, t)
                    .layers
                    .iter()
                    .find(|l| l.item_id == a)
                    .map(|l| l.opacity)
            };
            assert_eq!(at(2_600_000), Some(1.0), "{kind:?} all'inizio A è pieno");
            assert!(
                at(3_450_000).unwrap() < 0.2,
                "{kind:?} alla fine A è quasi sparito"
            );
        }
    }

    #[test]
    fn full_frame_cross_dissolve_never_darkens() {
        use crate::project::{TransKind, Transition};
        for kind in [TransKind::Dissolve, TransKind::Zoom, TransKind::Wipe] {
            let (mut p, a, b) = cut_at_4s();
            let t = Transition {
                kind,
                dur_us: 1_000_000,
            };
            assert!(p.set_transition(b, Some(t)));
            for t in [2_600_000, 3_000_000, 3_450_000] {
                let s = scene_at(&p, t);
                let l = s.layers.iter().find(|l| l.item_id == a).unwrap();
                assert_eq!(l.opacity, 1.0, "{kind:?} a {t}");
            }
        }
    }
}
