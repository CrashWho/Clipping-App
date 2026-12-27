//! Comandi della timeline che spostano quello che viene dopo: duplica,
//! chiudi buchi e velocità. La regola è una sola: tutto ciò che inizia dopo
//! il punto cambiato si sposta insieme, su tutte le tracce; un elemento già
//! iniziato prima resta fermo. Se due elementi si scontrano il comando non
//! parte (vedi `Doc::edit`) e l'errore dice quale è in mezzo.

use std::collections::HashSet;

use crate::project::{Item, Project, Source, TrackKind};

pub const SPEED_MIN: f32 = 0.25;
pub const SPEED_MAX: f32 = 4.0;
/// Velocità a cui il cursore si aggancia.
pub const SPEED_SNAPS: [f32; 5] = [0.25, 0.5, 1.0, 2.0, 4.0];

/// Posizione 0..1 del cursore: ogni raddoppio occupa lo stesso spazio, 1x è
/// a metà.
pub fn speed_to_fraction(speed: f32) -> f32 {
    ((speed.clamp(SPEED_MIN, SPEED_MAX).log2() + 2.0) / 4.0).clamp(0.0, 1.0)
}

/// Velocità alla posizione `f` del cursore, a passi di 0,05 e con l'aggancio
/// ai valori tondi.
pub fn speed_from_fraction(f: f32) -> f32 {
    let f = f.clamp(0.0, 1.0);
    if let Some(s) = SPEED_SNAPS
        .into_iter()
        .find(|s| (speed_to_fraction(*s) - f).abs() <= 0.025)
    {
        return s;
    }
    let v = (f * 4.0 - 2.0).exp2();
    ((v * 20.0).round() / 20.0).clamp(SPEED_MIN, SPEED_MAX)
}

/// "0,5x", "1,25x", "2x".
pub fn speed_label(speed: f32) -> String {
    let s = format!("{speed:.2}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    format!("{}x", s.replace('.', ","))
}

/// Sovrapposizioni nate solo dagli arrotondamenti.
const ROUNDING_US: i64 = 20;

fn in_the_way(it: &Item, track: &str) -> String {
    format!(
        "Non si può: «{}» sulla traccia {track} è in mezzo. Spostalo o accorcialo.",
        name_of(it)
    )
}

/// Nome di un elemento negli avvisi: il file o la prima riga del titolo.
fn name_of(it: &Item) -> String {
    match &it.source {
        Source::Text { style, .. } => style.text.lines().next().unwrap_or("").to_string(),
        s => s
            .path()
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
    }
}

impl Project {
    /// Audio dello stesso file che suona insieme al video `id`: stesso punto
    /// del file allo stesso momento e stessa velocità.
    fn audio_of(&self, id: u64) -> Vec<u64> {
        let Some(v) = self.item(id) else {
            return Vec::new();
        };
        if !matches!(v.source, Source::Video { .. }) {
            return Vec::new();
        }
        let f = self.frame_us();
        self.tracks
            .iter()
            .filter(|t| t.kind == TrackKind::Audio)
            .flat_map(|t| &t.items)
            .filter(|a| {
                a.source.path() == v.source.path()
                    && a.speed == v.speed
                    && a.start_us < v.end_us()
                    && a.end_us() > v.start_us
                    && (a.src_time(v.start_us) - v.in_us).abs() <= f
            })
            .map(|a| a.id)
            .collect()
    }

    /// Come `audio_of`, dopo aver diviso quell'audio ai bordi del video: chi
    /// ha accorciato solo il video non perde il passo fra i due.
    fn take_audio_of(&mut self, id: u64) -> Vec<u64> {
        let f = self.frame_us();
        let (start, end) = match self.item(id) {
            Some(v) => (v.start_us, v.end_us()),
            None => return Vec::new(),
        };
        for at in [start, end] {
            for a in self.audio_of(id) {
                // Già tagliato lì (o a meno di un frame): resta com'è.
                let _ = self.split(a, at);
            }
        }
        self.audio_of(id)
            .into_iter()
            .filter(|a| {
                self.item(*a)
                    .is_some_and(|a| a.start_us >= start - f && a.end_us() <= end + f)
            })
            .collect()
    }

    /// Elementi da spostare quando cambia ciò che sta prima di `from`: tutti
    /// quelli che iniziano da lì in poi. L'audio segue il suo video: se era
    /// iniziato prima si divide in `from` e si sposta la parte dopo; se il
    /// video resta fermo, resta fermo anche lui.
    fn movers(&mut self, from: i64) -> HashSet<u64> {
        let f = self.frame_us();
        // Tempi arrotondati al microsecondo: un audio può iniziare un soffio
        // prima del suo video.
        let edge = from - f / 2;
        let videos: Vec<(u64, i64, i64)> = self
            .tracks
            .iter()
            .filter(|t| t.kind == TrackKind::Video)
            .flat_map(|t| &t.items)
            .map(|v| (v.id, v.start_us, v.end_us()))
            .collect();
        let mut still = HashSet::new();
        let mut own = HashSet::new();
        for (id, start, end) in videos {
            let audio = self.audio_of(id);
            if start < edge {
                if end > from + f {
                    still.extend(audio);
                }
                continue;
            }
            for a in audio {
                let early = self.item(a).is_some_and(|a| a.start_us < edge);
                own.insert(match self.split(a, from) {
                    Ok(right) if early => right,
                    _ => a,
                });
            }
        }
        let mut out: HashSet<u64> = self
            .tracks
            .iter()
            .flat_map(|t| &t.items)
            .filter(|i| i.start_us >= edge && !still.contains(&i.id))
            .map(|i| i.id)
            .collect();
        out.extend(own);
        out
    }

    /// Sposta di `delta` gli elementi `moved`. All'indietro nessuno può
    /// scavalcare chi resta fermo prima di lui.
    fn shift(&mut self, moved: &HashSet<u64>, delta: i64) -> Result<(), String> {
        for t in &mut self.tracks {
            let mut before: Option<&Item> = None;
            for it in &mut t.items {
                if !moved.contains(&it.id) {
                    before = Some(it);
                    continue;
                }
                it.start_us += delta;
                if let Some(b) = before
                    && it.start_us < b.end_us() - ROUNDING_US
                {
                    return Err(in_the_way(b, &t.name));
                }
            }
        }
        Ok(())
    }

    /// Rimette in ordine le tracce e controlla che nessuno si sovrapponga.
    /// `moved` sono gli elementi del comando: nell'errore si nomina l'altro.
    fn settle(&mut self, moved: &HashSet<u64>) -> Result<(), String> {
        for t in &mut self.tracks {
            t.items.sort_by_key(|i| i.start_us);
            if let Some(first) = t.items.first_mut()
                && first.start_us < 0
            {
                first.start_us = 0;
            }
            for i in 1..t.items.len() {
                let (a, b) = (&t.items[i - 1], &t.items[i]);
                let over = a.end_us() - b.start_us;
                if over <= 0 {
                    continue;
                }
                if over <= ROUNDING_US {
                    t.items[i - 1].dur_us -= over;
                    continue;
                }
                let still = if moved.contains(&a.id) { b } else { a };
                return Err(in_the_way(still, &t.name));
            }
        }
        self.prune_transitions();
        Ok(())
    }

    /// Copia gli elementi scelti subito dopo l'ultimo di loro, sulle stesse
    /// tracce; un video si porta dietro il suo audio. Restituisce le copie,
    /// nell'ordine di `ids` (gli audio aggiunti in fondo).
    pub fn duplicate(&mut self, ids: &[u64]) -> Result<Vec<u64>, String> {
        let mut all: Vec<u64> = ids
            .iter()
            .copied()
            .filter(|i| self.item(*i).is_some())
            .collect();
        for id in all.clone() {
            for a in self.take_audio_of(id) {
                if !all.contains(&a) {
                    all.push(a);
                }
            }
        }
        let items: Vec<(usize, Item)> = all
            .iter()
            .filter_map(|id| {
                let (t, i) = self.find(*id)?;
                Some((t, self.tracks[t].items[i].clone()))
            })
            .collect();
        let (Some(start), Some(end)) = (
            items.iter().map(|(_, i)| i.start_us).min(),
            items.iter().map(|(_, i)| i.end_us()).max(),
        ) else {
            return Err("Scegli un elemento da duplicare.".into());
        };
        let span = end - start;
        let mut moved = self.movers(end);
        self.shift(&moved, span)?;
        let mut out = Vec::new();
        for (t, mut it) in items {
            it.id = self.take_id();
            it.start_us += span;
            it.trans_in = None;
            out.push(it.id);
            moved.insert(it.id);
            self.tracks[t].items.push(it);
        }
        self.settle(&moved)?;
        Ok(out)
    }

    /// Buchi della traccia `track`: inizio e fine, compreso quello prima del
    /// primo elemento.
    pub fn gaps(&self, track: usize) -> Vec<(i64, i64)> {
        let min = self.frame_us() / 2;
        let mut at = 0;
        let mut out = Vec::new();
        let Some(t) = self.tracks.get(track) else {
            return out;
        };
        for it in &t.items {
            if it.start_us - at > min {
                out.push((at, it.start_us));
            }
            at = at.max(it.end_us());
        }
        out
    }

    /// Chiude il buco `from`..`to`: ciò che inizia da `to` in poi arretra.
    /// L'audio di un video accorciato, rimasto a suonare nel buco, se ne va
    /// col buco: il resto continua insieme al suo video.
    pub fn close_gap(&mut self, from: i64, to: i64) -> Result<(), String> {
        let f = self.frame_us();
        let beside: Vec<u64> = self
            .tracks
            .iter()
            .filter(|t| t.kind == TrackKind::Video)
            .flat_map(|t| &t.items)
            .filter(|v| v.end_us() <= from + f / 2 || v.start_us >= to - f / 2)
            .map(|v| v.id)
            .collect();
        let own: HashSet<u64> = beside.into_iter().flat_map(|v| self.audio_of(v)).collect();
        for a in own {
            let inside = self.split(a, from).unwrap_or(a);
            let _ = self.split(inside, to);
            for t in &mut self.tracks {
                t.items
                    .retain(|i| i.id != inside || i.start_us < from - f || i.end_us() > to + f);
            }
        }
        let moved = self.movers(to);
        self.shift(&moved, from - to)?;
        self.settle(&moved)
    }

    /// Un video, un'immagine o un titolo di un'altra traccia si vede nel buco.
    fn covered(&self, track: usize, from: i64, to: i64) -> bool {
        self.tracks
            .iter()
            .enumerate()
            .filter(|(i, t)| *i != track && t.kind == TrackKind::Video && !t.hidden)
            .flat_map(|(_, t)| &t.items)
            .any(|i| i.start_us < to && i.end_us() > from)
    }

    /// Chiude tutti i buchi della traccia principale, tranne quelli dove si
    /// vede qualcosa di un'altra traccia. Restituisce quanti ne ha chiusi.
    pub fn close_gaps(&mut self) -> Result<usize, String> {
        let main = self
            .tracks
            .iter()
            .position(|t| t.kind == TrackKind::Video)
            .ok_or("Nessuna traccia video.")?;
        let gaps = self.gaps(main);
        if gaps.is_empty() {
            return Err("Non ci sono buchi da chiudere su V1.".into());
        }
        // Dall'ultimo: i primi non cambiano posto mentre si lavora.
        let mut n = 0;
        for (a, b) in gaps.into_iter().rev() {
            if !self.covered(main, a, b) {
                self.close_gap(a, b)?;
                n += 1;
            }
        }
        if n == 0 {
            return Err(
                "Nei buchi di V1 si vede un'altra traccia: chiudili uno alla volta con \
                 «Chiudi buco»."
                    .into(),
            );
        }
        Ok(n)
    }

    /// Video o audio di un file: gli unici con una velocità.
    pub fn has_speed(it: &Item) -> bool {
        it.source.src_dur().is_some()
    }

    /// L'elemento che comanda la velocità di `id`: il video, se `id` è il suo
    /// audio.
    fn speed_lead(&self, id: u64) -> u64 {
        self.tracks
            .iter()
            .filter(|t| t.kind == TrackKind::Video)
            .flat_map(|t| &t.items)
            .map(|v| v.id)
            .find(|v| *v != id && self.audio_of(*v).contains(&id))
            .unwrap_or(id)
    }

    /// Chi cambia velocità insieme a `id`: prima l'elemento che comanda, poi
    /// il resto.
    fn speed_group(&mut self, id: u64) -> Vec<u64> {
        let lead = self.speed_lead(id);
        let mut out = vec![lead];
        out.extend(self.take_audio_of(lead));
        // L'audio scelto era più lungo del suo video: conta la parte rimasta
        // sotto il video.
        out
    }

    /// Porta `id` a `speed`, insieme all'audio (o al video) dello stesso
    /// punto. Volume, colore e dissolvenze restano; i key seguono il video.
    /// Restituisce l'elemento che comanda.
    pub fn set_speed(&mut self, id: u64, speed: f32) -> Result<u64, String> {
        let speed = speed.clamp(SPEED_MIN, SPEED_MAX);
        if !self.item(id).is_some_and(Self::has_speed) {
            return Err("Solo i video e gli audio hanno una velocità.".into());
        }
        let lead = self.speed_lead(id);
        if self.item(lead).is_some_and(|l| l.speed == speed) {
            return Ok(lead);
        }
        let group = self.speed_group(id);
        let lead_id = group[0];
        let lead = self.item(lead_id).expect("elemento");
        let (start, old_end) = (lead.start_us, lead.end_us());
        let ratio = f64::from(lead.speed) / f64::from(speed);
        let at = |t: i64| start + ((t - start) as f64 * ratio).round() as i64;
        let new_end = at(old_end);
        if new_end - start < self.frame_us() {
            return Err("L'elemento è troppo corto per questa velocità.".into());
        }
        let mut moved = self.movers(old_end);
        moved.retain(|m| !group.contains(m));
        for id in &group {
            let it = self.item_mut(*id).expect("elemento");
            // Un audio può sporgere dal video di meno di un frame: la
            // sporgenza non deve crescere e finire addosso al vicino.
            let end = at(it.end_us()).min(new_end + (it.end_us() - old_end).max(0));
            it.start_us = at(it.start_us);
            if it.start_us < start {
                it.in_us += ((start - it.start_us) as f64 * f64::from(speed)).round() as i64;
                it.start_us = start;
            }
            it.dur_us = (end - it.start_us).max(1);
            it.scale_keys(ratio);
            it.speed = speed;
            it.fade_in_us = it.fade_in_us.min(it.dur_us / 2);
            it.fade_out_us = it.fade_out_us.min(it.dur_us / 2);
        }
        self.shift(&moved, new_end - old_end)?;
        moved.extend(group);
        self.settle(&moved)?;
        Ok(lead_id)
    }

    /// Audio "Naturale" (`false`) o "Muto" quando la velocità non è 1.
    pub fn set_speed_mute(&mut self, id: u64, mute: bool) -> Result<(), String> {
        if self.item(id).is_none() {
            return Err("elemento sparito".into());
        }
        for id in self.speed_group(id) {
            if let Some(it) = self.item_mut(id) {
                it.speed_mute = mute;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keys::Prop;
    use crate::project::{Doc, TextStyle, TransKind, Transition};

    const S: i64 = 1_000_000;

    /// Una clip di 12 s con gioco e mic, divisa a 4 e 8 s.
    fn cut() -> Project {
        let mut p = Project::from_clip("/c/R6/a.mp4".as_ref(), 1920, 1080, 60, 12 * S, 3);
        assert_eq!(p.split_at(4 * S, &[]), 3);
        assert_eq!(p.split_at(8 * S, &[]), 3);
        p
    }

    fn at(p: &Project, t: usize) -> Vec<(i64, i64)> {
        p.tracks[t]
            .items
            .iter()
            .map(|i| (i.start_us, i.dur_us))
            .collect()
    }

    /// In ogni istante il video e il suo audio leggono lo stesso punto.
    fn in_sync(p: &Project) {
        for v in &p.tracks[0].items {
            let own = |t: &&crate::project::Track| {
                t.kind == TrackKind::Audio
                    && t.items.iter().all(|a| a.source.path() == v.source.path())
            };
            for t in p.tracks.iter().filter(own) {
                let mid = v.start_us + v.dur_us / 2;
                let a = t
                    .items
                    .iter()
                    .find(|a| {
                        a.start_us <= mid && mid < a.end_us() && a.source.path() == v.source.path()
                    })
                    .unwrap_or_else(|| panic!("niente audio a {mid} su {}", t.name));
                for x in [v.start_us, mid, v.end_us()] {
                    assert!(
                        (a.src_time(x) - v.src_time(x)).abs() <= 10,
                        "{} a {x}: {} e {}",
                        t.name,
                        a.src_time(x),
                        v.src_time(x)
                    );
                }
            }
        }
    }

    fn music(p: &mut Project, start: i64, dur: i64) -> (usize, u64) {
        let t = p.add_track(TrackKind::Audio);
        let src = Source::Audio {
            path: "/m/musica.mp3".into(),
            stream: 0,
            src_dur_us: 100 * S,
        };
        let id = p.add_item(t, Item::new(src, start, 0, dur)).unwrap();
        (t, id)
    }

    /// Montaggio di `n` clip da 10 s, con un audio ciascuna.
    fn montage(n: usize) -> Project {
        let pieces: Vec<_> = (0..n)
            .map(|i| crate::montage::Piece {
                path: format!("/c/R6/{i}.mp4").into(),
                width: 1920,
                height: 1080,
                fps: 60,
                dur_us: 10 * S,
                audio_tracks: 1,
            })
            .collect();
        Project::montage("M", &pieces)
    }

    #[test]
    fn close_gap_after_trimming_only_the_video() {
        // Inizio della seconda di tre, poi fine della prima.
        let mut p = montage(3);
        let v = p.tracks[0].items[1].id;
        p.trim_start(v, 13 * S);
        assert_eq!(p.close_gaps(), Ok(1));
        let want = [(0, 10 * S), (10 * S, 7 * S), (17 * S, 10 * S)];
        assert_eq!((at(&p, 0), at(&p, 1)), (want.to_vec(), want.to_vec()));
        for i in 0..3 {
            assert_eq!(p.tracks[0].items[i].in_us, p.tracks[1].items[i].in_us);
        }
        let mut p = montage(2);
        let v = p.tracks[0].items[0].id;
        p.trim_end(v, 6 * S);
        assert_eq!(p.close_gaps(), Ok(1));
        let want = [(0, 6 * S), (6 * S, 10 * S)];
        assert_eq!((at(&p, 0), at(&p, 1)), (want.to_vec(), want.to_vec()));
    }

    #[test]
    fn close_gap_keeps_music_playing() {
        let mut p = montage(2);
        let (t, _) = music(&mut p, 0, 30 * S);
        let v = p.tracks[0].items[1].id;
        p.trim_start(v, 13 * S);
        p.close_gaps().unwrap();
        assert_eq!(at(&p, t), [(0, 30 * S)]);
    }

    #[test]
    fn audio_started_before_its_video_is_not_left_behind() {
        // L'audio della seconda parte 3 s prima del suo video; la prima
        // raddoppia: si sposta solo la parte dopo il taglio.
        let mut p = montage(2);
        let (a, v) = (p.tracks[0].items[0].id, p.tracks[0].items[1].id);
        p.trim_start(v, 13 * S);
        p.duplicate(&[a]).unwrap();
        let (v, own) = (p.item(v).unwrap(), &p.tracks[1].items[2]);
        assert_eq!(v.start_us, 23 * S);
        assert_eq!(own.src_time(v.start_us), v.src_time(v.start_us));
    }

    #[test]
    fn nobody_jumps_over_a_still_item() {
        let mut p = montage(1);
        let t = p.add_track(TrackKind::Video);
        for (text, start) in [("Primo", 8), ("Secondo", 11)] {
            let style = TextStyle {
                text: text.into(),
                ..TextStyle::default()
            };
            let src = Source::Text {
                style,
                w: 10,
                h: 10,
            };
            p.add_item(t, Item::new(src, start * S, 0, S)).unwrap();
        }
        let v = p.tracks[0].items[0].id;
        let err = p.clone().set_speed(v, 2.0).unwrap_err();
        assert!(err.contains("«Primo»"), "{err}");
    }

    #[test]
    fn small_overhang_does_not_grow_with_the_speed() {
        for (d0, d1) in [(0, 10_000), (-10_000, 0), (10_000, -10_000)] {
            let mut p = montage(3);
            let v = p.tracks[0].items[1].id;
            let a = &mut p.tracks[1].items;
            a[0].dur_us += d0.min(0);
            a[1].start_us += d0;
            a[1].in_us += d0;
            a[1].dur_us += d1 - d0;
            a[2].start_us += d1.max(0);
            a[2].in_us += d1.max(0);
            a[2].dur_us -= d1.max(0);
            p.tracks[0].items[1].in_us = S;
            p.tracks[1].items[1].in_us += S;
            p.set_speed(v, 0.25).unwrap();
            let (v, a) = (&p.tracks[0].items[1], &p.tracks[1].items[1]);
            let mid = v.start_us + 5 * S;
            assert!((a.src_time(mid) - v.src_time(mid)).abs() <= 10);
        }
    }

    #[test]
    fn same_speed_changes_nothing_and_fades_fit() {
        let mut p = montage(1);
        let v = p.tracks[0].items[0].id;
        p.item_mut(v).unwrap().fade_in_us = 3 * S;
        p.trim_end(v, 6 * S);
        let before = p.clone();
        assert_eq!(p.set_speed(v, 1.0), Ok(v));
        assert_eq!(p, before);
        p.set_speed(v, 4.0).unwrap();
        assert_eq!(p.item(v).unwrap().fade_in_us, 750_000);
    }

    #[test]
    fn duplicate_takes_the_audio_and_pushes_the_rest() {
        let mut p = cut();
        let mid = p.tracks[0].items[1].id;
        p.item_mut(mid).unwrap().volume = 0.4;
        p.item_mut(mid).unwrap().set_key(Prop::X, S, 50.0);
        let new = p.duplicate(&[mid]).unwrap();
        assert_eq!(new.len(), 3);
        let want = [(0, 4 * S), (4 * S, 4 * S), (8 * S, 4 * S), (12 * S, 4 * S)];
        for t in 0..3 {
            assert_eq!(at(&p, t), want);
        }
        in_sync(&p);
        let (a, b) = (p.item(mid).unwrap(), p.item(new[0]).unwrap());
        assert_eq!((b.volume, &b.keys, b.in_us), (0.4, &a.keys, a.in_us));
    }

    #[test]
    fn duplicate_does_not_copy_the_transition() {
        let mut p = cut();
        let id = p.tracks[0].items[1].id;
        // Maniglie: i tre pezzi hanno materiale oltre i bordi.
        let tr = Transition {
            kind: TransKind::Dissolve,
            dur_us: 500_000,
        };
        assert!(p.set_transition(id, Some(tr)));
        let new = p.duplicate(&[id]).unwrap();
        assert!(p.item(id).unwrap().trans_in.is_some());
        assert!(p.item(new[0]).unwrap().trans_in.is_none());
    }

    #[test]
    fn duplicate_with_audio_longer_than_the_video() {
        // Accorciato solo il video: l'audio si divide lì e resta a tempo.
        let mut p = Project::from_clip("/c/R6/a.mp4".as_ref(), 1920, 1080, 60, 12 * S, 1);
        let v = p.tracks[0].items[0].id;
        p.trim_end(v, 5 * S);
        p.duplicate(&[v]).unwrap();
        assert_eq!(at(&p, 0), [(0, 5 * S), (5 * S, 5 * S)]);
        assert_eq!(at(&p, 1), [(0, 5 * S), (5 * S, 5 * S), (10 * S, 7 * S)]);
        in_sync(&p);
    }

    #[test]
    fn duplicate_several_and_nothing() {
        let mut p = cut();
        let ids: Vec<u64> = p.tracks[0].items[..2].iter().map(|i| i.id).collect();
        let new = p.duplicate(&ids).unwrap();
        assert_eq!(new.len(), 6);
        assert_eq!(p.duration_us(), 20 * S);
        in_sync(&p);
        assert!(p.duplicate(&[]).is_err());
        assert!(p.duplicate(&[9999]).is_err());
    }

    #[test]
    fn music_already_playing_stays_put() {
        let mut p = cut();
        let (t, id) = music(&mut p, 2 * S, 30 * S);
        p.set_speed(p.tracks[0].items[0].id, 0.5).unwrap();
        assert_eq!(at(&p, t), [(2 * S, 30 * S)]);
        assert_eq!(p.item(id).unwrap().speed, 1.0);
        assert_eq!(at(&p, 0), [(0, 8 * S), (8 * S, 4 * S), (12 * S, 4 * S)]);
        in_sync(&p);
    }

    #[test]
    fn collision_names_the_element_and_changes_nothing() {
        let mut p = cut();
        // Un effetto iniziato durante il pezzo di mezzo e uno subito dopo,
        // sulla stessa traccia.
        let (t, _) = music(&mut p, 5 * S, 3 * S);
        let src = Source::Audio {
            path: "/m/fine.mp3".into(),
            stream: 0,
            src_dur_us: 10 * S,
        };
        p.add_item(t, Item::new(src, 8 * S, 0, S)).unwrap();
        let id = p.tracks[0].items[1].id;
        let mut d = Doc::new(p);
        let before = d.project.clone();
        let err = d.edit(|p| p.set_speed(id, 2.0)).unwrap_err();
        assert!(err.contains("«musica.mp3»"), "{err}");
        assert_eq!(d.project, before);
        assert!(!d.can_undo());
    }

    #[test]
    fn close_one_gap_and_all() {
        let mut p = cut();
        for t in 0..3 {
            let id = p.tracks[t].items[1].id;
            p.delete(id).unwrap();
        }
        assert_eq!(p.gaps(0), [(4 * S, 8 * S)]);
        p.close_gap(4 * S, 8 * S).unwrap();
        assert!(p.gaps(0).is_empty());
        assert_eq!(p.duration_us(), 8 * S);
        in_sync(&p);

        // Due buchi, uno all'inizio.
        let mut p = cut();
        for t in 0..3 {
            for i in [2, 0] {
                let id = p.tracks[t].items[i].id;
                if i == 2 {
                    p.move_item(id, t, 10 * S).unwrap();
                } else {
                    p.delete(id).unwrap();
                }
            }
        }
        assert_eq!(p.gaps(0), [(0, 4 * S), (8 * S, 10 * S)]);
        assert_eq!(p.close_gaps(), Ok(2));
        for t in 0..3 {
            assert_eq!(at(&p, t), [(0, 4 * S), (4 * S, 4 * S)]);
        }
        in_sync(&p);
        assert!(p.close_gaps().unwrap_err().contains("Non ci sono buchi"));
    }

    #[test]
    fn covered_gap_is_left_to_the_user() {
        let mut p = cut();
        for t in 0..3 {
            let id = p.tracks[t].items[1].id;
            p.delete(id).unwrap();
        }
        p.add_text(TextStyle::default(), 100, 50, 4 * S + S / 2);
        let before = p.clone();
        assert!(p.close_gaps().unwrap_err().contains("un'altra traccia"));
        assert_eq!(p, before);
        // Il titolo iniziato prima resta fermo; V1 si chiude lo stesso.
        p.close_gap(4 * S, 8 * S).unwrap();
        assert!(p.gaps(0).is_empty());
    }

    #[test]
    fn gap_with_audio_still_there_is_refused() {
        let mut p = cut();
        p.delete(p.tracks[0].items[1].id).unwrap();
        let err = p.close_gap(4 * S, 8 * S).unwrap_err();
        assert!(err.contains("«a.mp4»") && err.contains("Gioco"), "{err}");
    }

    #[test]
    fn speed_changes_length_and_everything_after() {
        for (speed, len) in [(0.25, 16 * S), (0.5, 8 * S), (2.0, 2 * S), (4.0, S)] {
            let mut p = cut();
            let id = p.tracks[0].items[1].id;
            p.item_mut(id).unwrap().fade_in_us = 300_000;
            p.item_mut(id).unwrap().set_key(Prop::Scale, 2 * S, 1.5);
            p.set_speed(id, speed).unwrap();
            for t in 0..3 {
                assert_eq!(
                    at(&p, t),
                    [(0, 4 * S), (4 * S, len), (4 * S + len, 4 * S)],
                    "{speed}"
                );
            }
            in_sync(&p);
            let it = p.item(id).unwrap();
            assert_eq!(it.src_time(it.end_us()), 8 * S);
            assert_eq!(it.fade_in_us, 300_000);
            // Il key resta sullo stesso fotogramma.
            assert_eq!(it.keys[0].t_us, len / 2);
            // Dall'audio si comanda lo stesso gruppo, e si torna uguali.
            let a = p.tracks[1].items[1].id;
            p.set_speed(a, 1.0).unwrap();
            assert_eq!(at(&p, 0), [(0, 4 * S), (4 * S, 4 * S), (8 * S, 4 * S)]);
            in_sync(&p);
        }
    }

    #[test]
    fn odd_speeds_stay_aligned() {
        let mut p = Project::from_clip("/c/a.mp4".as_ref(), 1920, 1080, 60, 10_000_123, 3);
        p.split_at(3_333_337, &[]);
        p.split_at(7_000_001, &[]);
        for s in [0.35, 1.45, 3.05, 0.95, 0.25] {
            for i in 0..3 {
                p.set_speed(p.tracks[0].items[i].id, s).unwrap();
            }
            in_sync(&p);
            for t in &p.tracks {
                assert!(t.items.windows(2).all(|w| w[0].end_us() <= w[1].start_us));
                assert!(
                    t.items
                        .windows(2)
                        .all(|w| w[1].start_us - w[0].end_us() < 30)
                );
            }
        }
    }

    #[test]
    fn split_and_trim_respect_the_speed() {
        let mut p = cut();
        let id = p.tracks[0].items[1].id;
        p.set_speed(id, 0.5).unwrap();
        // L'elemento va da 4 a 12 s e copre 4..8 s del file.
        let right = p.split(id, 6 * S).unwrap();
        assert_eq!(p.item(right).unwrap().in_us, 5 * S);
        assert_eq!(p.item(right).unwrap().speed, 0.5);
        p.trim_start(right, 7 * S);
        assert_eq!(p.item(right).unwrap().in_us, 5 * S + S / 2);
        p.trim_start(right, 6 * S);
        assert_eq!(p.item(right).unwrap().in_us, 5 * S);
        // Oltre la fine del file non si va: 12 s di file a 0,5x.
        let last = p.tracks[0].items[3].id;
        p.delete(last).unwrap();
        p.trim_end(right, 100 * S);
        assert_eq!(p.item(right).unwrap().end_us(), 6 * S + 14 * S);
    }

    #[test]
    fn transition_handles_follow_the_speed() {
        let mut p = Project::from_clip("/c/a.mp4".as_ref(), 1920, 1080, 60, 10 * S, 0);
        p.split_at(5 * S, &[]);
        let (a, b) = (p.tracks[0].items[0].id, p.tracks[0].items[1].id);
        p.trim_end(a, 5 * S - 400_000);
        p.move_item(b, 0, 5 * S - 400_000).unwrap();
        // A ha 5,4 s di file oltre il taglio, B ne ha 5 prima.
        assert_eq!(p.trans_limit(b), 2 * S);
        p.set_speed(b, 4.0).unwrap();
        // A 4x i 5 s prima di B durano 1,25 s: resta la metà di B (1,25 s).
        assert_eq!(p.trans_limit(b), 1_250_000);
    }

    #[test]
    fn mute_applies_to_the_pair_only_off_speed() {
        let mut p = cut();
        let id = p.tracks[0].items[1].id;
        p.set_speed_mute(id, true).unwrap();
        assert!(p.tracks[1].items[1].speed_mute && !p.tracks[1].items[0].speed_mute);
        assert_eq!(crate::scene::audio_items(&p).len(), 6);
        p.set_speed(id, 0.5).unwrap();
        assert_eq!(crate::scene::audio_items(&p).len(), 4);
    }

    #[test]
    fn projects_saved_before_speed_open_the_same() {
        // Come li scriveva la versione 2: senza i campi nuovi.
        let p = cut();
        let mut v = serde_json::to_value(&p).unwrap();
        v["version"] = 2.into();
        for t in v["tracks"].as_array_mut().unwrap() {
            for i in t["items"].as_array_mut().unwrap() {
                let i = i.as_object_mut().unwrap();
                assert!(i.remove("speed").is_some() && i.remove("speed_mute").is_some());
            }
        }
        let f = std::env::temp_dir().join(format!("clipping-v2-{}.clipproj", std::process::id()));
        std::fs::write(&f, v.to_string()).unwrap();
        assert_eq!(Project::open(&f), Ok(Some(p)));
        std::fs::remove_file(&f).unwrap();
    }

    #[test]
    fn undo_restores_everything() {
        let mut d = Doc::new(cut());
        let start = d.project.clone();
        let id = d.project.tracks[0].items[1].id;
        d.edit(|p| p.duplicate(&[id])).unwrap();
        d.edit(|p| p.set_speed(id, 0.35)).unwrap();
        d.edit(|p| p.set_speed_mute(id, true)).unwrap();
        d.edit(|p| p.delete(id)).unwrap();
        let end = d.project.clone();
        while d.undo() {}
        assert_eq!(d.project, start);
        while d.redo() {}
        assert_eq!(d.project, end);
    }

    #[test]
    fn images_have_no_speed_and_too_short_is_refused() {
        let mut p = cut();
        let t = p.add_text(TextStyle::default(), 10, 10, 0);
        assert!(p.set_speed(t, 2.0).is_err());
        let id = p.tracks[0].items[0].id;
        p.trim_end(id, 30_000);
        assert!(p.set_speed(id, 4.0).unwrap_err().contains("troppo corto"));
    }

    #[test]
    fn slider_values() {
        for s in SPEED_SNAPS {
            assert_eq!(speed_from_fraction(speed_to_fraction(s)), s);
            assert_eq!(speed_from_fraction(speed_to_fraction(s) + 0.02), s);
        }
        assert_eq!(speed_to_fraction(1.0), 0.5);
        assert!((speed_from_fraction(0.65) - 1.5).abs() < 0.03);
        assert_eq!(speed_label(0.5), "0,5x");
        assert_eq!(speed_label(1.25), "1,25x");
        assert_eq!(speed_label(4.0), "4x");
    }
}
