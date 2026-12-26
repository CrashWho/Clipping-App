//! Ring buffer di pacchetti codificati, potato per GOP video intero.
//! Tutti i tempi sono in microsecondi.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::io;
use std::sync::Arc;

use crate::spool::{Segment, Spool};

/// Audio tenuto prima del primo keyframe video (circa due frame AAC): senza
/// il frame precedente il decoder AAC fa un gracchio all'inizio della clip.
/// Il mux lo mette prima dello zero, così si sente solo da lì in poi.
pub const AUDIO_PREROLL_US: i64 = 45_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub stream: usize,
    pub pts: i64,
    pub dts: i64,
    pub duration: i64,
    pub keyframe: bool,
    pub data: Payload,
}

/// Byte di un pacchetto: in RAM o in un segmento del buffer su disco.
#[derive(Debug, Clone)]
pub enum Payload {
    Mem(Arc<[u8]>),
    Disk {
        seg: Arc<Segment>,
        off: u64,
        len: usize,
    },
}

impl Payload {
    pub fn len(&self) -> usize {
        match self {
            Payload::Mem(b) => b.len(),
            Payload::Disk { len, .. } => *len,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// I byte: presi in prestito dalla RAM o letti dal disco.
    pub fn bytes(&self) -> io::Result<Cow<'_, [u8]>> {
        match self {
            Payload::Mem(b) => Ok(Cow::Borrowed(b)),
            Payload::Disk { seg, off, len } => seg.read(*off, *len).map(Cow::Owned),
        }
    }

    /// Vero se i byte stanno in RAM.
    pub fn in_memory(&self) -> bool {
        matches!(self, Payload::Mem(_))
    }
}

impl From<Arc<[u8]>> for Payload {
    fn from(b: Arc<[u8]>) -> Self {
        Payload::Mem(b)
    }
}

impl From<Vec<u8>> for Payload {
    fn from(b: Vec<u8>) -> Self {
        Payload::Mem(b.into())
    }
}

impl PartialEq for Payload {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Payload::Mem(a), Payload::Mem(b)) => a == b,
            (
                Payload::Disk {
                    seg: a,
                    off: x,
                    len: l,
                },
                Payload::Disk {
                    seg: b,
                    off: y,
                    len: m,
                },
            ) => Arc::ptr_eq(a, b) && x == y && l == m,
            _ => false,
        }
    }
}

impl Eq for Payload {}

pub struct PacketRing {
    video_stream: usize,
    retain_us: i64,
    packets: VecDeque<Packet>,
    bytes: usize,
    /// Parte di `bytes` che sta in RAM (tutta, senza buffer su disco).
    mem: usize,
    last_video_pts: Option<i64>,
    /// Keyframe video presenti: (indice assoluto del pacchetto, pts).
    keyframes: VecDeque<(u64, i64)>,
    /// Indice assoluto del pacchetto in testa a `packets`.
    base: u64,
    /// Buffer su disco: i byte dei pacchetti vanno lì, in RAM solo i tempi.
    spool: Option<Spool>,
    /// Ultimo errore del disco (il pacchetto resta in RAM).
    spool_error: Option<String>,
}

impl PacketRing {
    pub fn new(video_stream: usize, retain_us: i64) -> Self {
        Self {
            video_stream,
            retain_us,
            packets: VecDeque::new(),
            bytes: 0,
            mem: 0,
            last_video_pts: None,
            keyframes: VecDeque::new(),
            base: 0,
            spool: None,
            spool_error: None,
        }
    }

    /// Tiene i byte dei pacchetti su disco invece che in RAM.
    pub fn set_spool(&mut self, spool: Spool) {
        self.spool = Some(spool);
    }

    /// Errore di scrittura del buffer su disco, se c'è stato (una volta).
    pub fn take_spool_error(&mut self) -> Option<String> {
        self.spool_error.take()
    }

    /// Svuota il buffer (es. inizio o fine di una sessione di gioco).
    pub fn clear(&mut self) {
        self.packets.clear();
        self.keyframes.clear();
        self.bytes = 0;
        self.mem = 0;
        self.last_video_pts = None;
        if let Some(s) = &mut self.spool {
            s.reset();
        }
    }

    /// Cambia la finestra di ritenzione; la potatura avviene alla prossima `push`.
    pub fn set_retain(&mut self, retain_us: i64) {
        self.retain_us = retain_us;
    }

    pub fn push(&mut self, p: Packet) {
        let is_video = p.stream == self.video_stream;
        // Il ring deve iniziare con un keyframe video: scarta quanto lo precede.
        if self.packets.is_empty() && !(is_video && p.keyframe) {
            return;
        }
        // Video fermo da più di due ritenzioni (nessun gioco, ma un pacchetto
        // video arrivato a cavallo dello svuotamento): la potatura segue il
        // video, quindi l'audio crescerebbe senza fine. Si riparte da zero.
        if !is_video
            && self
                .last_video_pts
                .is_some_and(|v| p.pts.saturating_sub(v) > self.retain_us.saturating_mul(2))
        {
            self.clear();
            return;
        }
        if is_video {
            self.last_video_pts = Some(p.pts);
        }
        if is_video && p.keyframe {
            self.keyframes
                .push_back((self.base + self.packets.len() as u64, p.pts));
        }
        let mut p = p;
        if let (Some(spool), Payload::Mem(b)) = (&mut self.spool, &p.data) {
            match spool.store(b) {
                Ok((seg, off)) => {
                    p.data = Payload::Disk {
                        seg,
                        off,
                        len: b.len(),
                    }
                }
                // Disco pieno o file non scrivibile: il pacchetto resta in RAM.
                Err(e) => self.spool_error = Some(e.to_string()),
            }
        }
        self.bytes += p.data.len();
        if p.data.in_memory() {
            self.mem += p.data.len();
        }
        self.packets.push_back(p);
        self.prune();
    }

    fn is_video_keyframe(&self, p: &Packet) -> bool {
        p.stream == self.video_stream && p.keyframe
    }

    /// Ammortizzato O(1): scarta GOP interi finche' il secondo keyframe
    /// e' ancora fuori dalla finestra di ritenzione.
    fn prune(&mut self) {
        let Some(last) = self.last_video_pts else {
            return;
        };
        let limit = last.saturating_sub(self.retain_us);
        let mut cut = None;
        while self.keyframes.len() >= 2 && self.keyframes[1].1 <= limit {
            self.keyframes.pop_front();
            cut = Some(self.keyframes[0].0);
        }
        if let Some(abs) = cut {
            let n = (abs - self.base) as usize;
            for p in self.packets.drain(..n) {
                self.bytes -= p.data.len();
                if p.data.in_memory() {
                    self.mem -= p.data.len();
                }
            }
            self.base = abs;
        }
    }

    /// Copia degli ultimi `duration_us` (a partire da un keyframe video); non consuma.
    pub fn snapshot(&self, duration_us: i64) -> Vec<Packet> {
        self.snapshot_since(duration_us, None)
    }

    /// Come [`PacketRing::snapshot`], ma mai più indietro di quanto serve per
    /// ripartire da `since_pts` (fine della clip precedente): dal keyframe
    /// prima di lì, che serve a decodificare; i frame in mezzo li nasconde
    /// chi scrive il file. Vuoto se dopo `since_pts` non c'è video.
    pub fn snapshot_since(&self, duration_us: i64, since_pts: Option<i64>) -> Vec<Packet> {
        let Some(last) = self.last_video_pts else {
            return Vec::new();
        };
        let limit = last.saturating_sub(duration_us);
        if since_pts.is_some_and(|s| last < s) {
            return Vec::new();
        }
        let from = since_pts.map_or(limit, |s| s.max(limit));
        let start = self
            .packets
            .iter()
            .rposition(|p| self.is_video_keyframe(p) && p.pts <= from)
            .or_else(|| self.packets.iter().position(|p| self.is_video_keyframe(p)));
        let Some(start) = start else {
            return Vec::new();
        };
        let start_pts = self.packets[start].pts;
        let audio_from = start_pts - AUDIO_PREROLL_US;
        let mut out: Vec<Packet> = self
            .packets
            .iter()
            .enumerate()
            .filter(|(i, p)| {
                if p.stream == self.video_stream {
                    *i >= start
                } else {
                    p.pts >= audio_from
                }
            })
            .map(|(_, p)| p.clone())
            .collect();
        out.sort_by_key(|p| p.dts); // stabile
        out
    }

    /// Durata coperta dal ring dopo `since_pts` (fine dell'ultima clip), in µs.
    pub fn filled_us(&self, since_pts: Option<i64>) -> i64 {
        let (Some(last), Some(first)) = (self.last_video_pts, self.keyframes.front()) else {
            return 0;
        };
        let start = since_pts.map_or(first.1, |s| s.max(first.1));
        (last - start).max(0)
    }

    /// Byte dei pacchetti nel ring (in RAM o su disco).
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Byte dei pacchetti tenuti in RAM.
    pub fn ram_bytes(&self) -> usize {
        self.mem
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VIDEO: usize = 0;
    const AUDIO: usize = 1;
    const FRAME_US: i64 = 1_000_000 / 60;
    const AUDIO_US: i64 = 21_333;

    fn pkt(stream: usize, t: i64, keyframe: bool) -> Packet {
        Packet {
            stream,
            pts: t,
            dts: t,
            duration: 1,
            keyframe,
            data: vec![0u8; 100].into(),
        }
    }

    #[test]
    fn audio_senza_video_non_cresce() {
        let mut ring = PacketRing::new(VIDEO, 5_000_000);
        ring.push(pkt(VIDEO, 0, true));
        // Un'ora di solo audio: il ring non deve tenerlo.
        let mut t = 0;
        while t < 3_600_000_000 {
            ring.push(pkt(AUDIO, t, true));
            t += AUDIO_US;
        }
        assert!(ring.packets.len() < 300, "{} pacchetti", ring.packets.len());
        // Torna il video: il ring riparte normale.
        fill(&mut ring, 2);
        assert!(!ring.packets.is_empty());
    }

    /// Spinge `secs` secondi di video 60 fps (keyframe ogni 60) e audio, interlacciati per tempo.
    fn fill(ring: &mut PacketRing, secs: i64) {
        let end = secs * 1_000_000;
        let (mut v, mut a) = (0i64, 0i64);
        let (mut vi, mut ai) = (0i64, 0i64);
        while v < end || a < end {
            if v <= a && v < end {
                ring.push(pkt(VIDEO, v, vi % 60 == 0));
                vi += 1;
                v = vi * 1_000_000 / 60;
            } else if a < end {
                ring.push(pkt(AUDIO, a, true));
                ai += 1;
                a = ai * AUDIO_US;
            } else {
                ring.push(pkt(VIDEO, v, vi % 60 == 0));
                vi += 1;
                v = vi * 1_000_000 / 60;
            }
        }
    }

    fn last_video_pts(r: &PacketRing) -> i64 {
        r.packets
            .iter()
            .filter(|p| p.stream == VIDEO)
            .map(|p| p.pts)
            .max()
            .unwrap()
    }

    #[test]
    fn filled_counts_from_cutoff() {
        let mut r = PacketRing::new(VIDEO, 60_000_000);
        assert_eq!(r.filled_us(None), 0);
        fill(&mut r, 10);
        let last = last_video_pts(&r);
        assert_eq!(r.filled_us(None), last);
        assert_eq!(r.filled_us(Some(4_000_000)), last - 4_000_000);
        assert_eq!(r.filled_us(Some(last + 1)), 0);
        // Oltre la ritenzione conta solo quello che resta nel ring.
        let mut big = PacketRing::new(VIDEO, 5_000_000);
        fill(&mut big, 20);
        assert!(big.filled_us(None) <= 6_100_000);
    }

    #[test]
    fn retains_at_least_window() {
        let mut r = PacketRing::new(VIDEO, 60_000_000);
        fill(&mut r, 130);
        let first = r.packets.front().unwrap();
        assert!(first.stream == VIDEO && first.keyframe);
        let coverage = last_video_pts(&r) - first.pts;
        assert!(
            (60_000_000..=61_000_000).contains(&coverage),
            "copertura {coverage}"
        );
    }

    #[test]
    fn snapshot_since_skips_previous_clip() {
        let mut r = PacketRing::new(VIDEO, 60_000_000);
        fill(&mut r, 30);
        let all = r.snapshot(60_000_000);
        let last = all
            .iter()
            .filter(|p| p.stream == VIDEO)
            .map(|p| p.pts)
            .max()
            .unwrap();
        // Cut-off a metà di un GOP: si parte dal keyframe appena prima, così
        // fra una clip e l'altra non manca niente.
        let since = last / 2 + 300_000;
        let s = r.snapshot_since(60_000_000, Some(since));
        let first_video = s.iter().find(|p| p.stream == VIDEO).unwrap();
        assert!(first_video.keyframe);
        assert!(first_video.pts <= since && since - first_video.pts < 1_100_000);
        assert!(
            s.iter()
                .all(|p| p.pts >= first_video.pts - AUDIO_PREROLL_US)
        );
        // Cut-off più vecchio della durata: si comporta come snapshot().
        assert_eq!(
            r.snapshot_since(10_000_000, Some(0)).len(),
            r.snapshot(10_000_000).len()
        );
        // Niente video dopo il cut-off: vuoto.
        assert!(r.snapshot_since(60_000_000, Some(last + 1)).is_empty());
    }

    #[test]
    fn snapshot_keeps_audio_preroll() {
        let mut r = PacketRing::new(VIDEO, 60_000_000);
        fill(&mut r, 30);
        let s = r.snapshot(10_000_000);
        let first_video = s.iter().find(|p| p.stream == VIDEO).unwrap().pts;
        let before: Vec<i64> = s
            .iter()
            .filter(|p| p.stream == AUDIO && p.pts < first_video)
            .map(|p| p.pts)
            .collect();
        // Uno o due frame AAC prima del video: il decoder li usa per
        // partire pulito, il mux li mette prima dello zero (edit list).
        assert!(!before.is_empty() && before.len() <= 3, "{before:?}");
        assert!(before.iter().all(|t| *t >= first_video - AUDIO_PREROLL_US));
        assert!(s.windows(2).all(|w| w[0].dts <= w[1].dts));
    }

    #[test]
    fn snapshot_starts_with_video_keyframe() {
        let mut r = PacketRing::new(VIDEO, 60_000_000);
        fill(&mut r, 30);
        let s = r.snapshot(10_000_000);
        let first_video = s.iter().find(|p| p.stream == VIDEO).unwrap();
        assert!(first_video.keyframe);
        assert!(
            s.iter()
                .all(|p| p.pts >= first_video.pts - AUDIO_PREROLL_US)
        );
        assert!(s.windows(2).all(|w| w[0].dts <= w[1].dts));
        let cov = last_video_pts(&r) - first_video.pts;
        assert!((10_000_000..11_000_000 + FRAME_US).contains(&cov));
    }

    #[test]
    fn snapshot_longer_than_content() {
        let mut r = PacketRing::new(VIDEO, 60_000_000);
        fill(&mut r, 5);
        let s = r.snapshot(60_000_000);
        assert_eq!(s.first().unwrap().pts, 0);
        assert!(s.first().unwrap().keyframe);
        assert_eq!(s.len(), r.packets.len());
    }

    #[test]
    fn snapshot_empty_ring() {
        let r = PacketRing::new(VIDEO, 60_000_000);
        assert!(r.snapshot(10_000_000).is_empty());
    }

    #[test]
    fn snapshot_does_not_consume() {
        let mut r = PacketRing::new(VIDEO, 60_000_000);
        fill(&mut r, 20);
        let before = r.bytes();
        let a = r.snapshot(10_000_000);
        let b = r.snapshot(10_000_000);
        assert_eq!(a, b);
        assert!(!a.is_empty());
        assert_eq!(r.bytes(), before);
    }

    #[test]
    fn audio_before_first_keyframe_dropped() {
        let mut r = PacketRing::new(VIDEO, 60_000_000);
        r.push(pkt(AUDIO, 0, true));
        r.push(pkt(VIDEO, 5, false));
        assert_eq!(r.bytes(), 0);
        r.push(pkt(VIDEO, 10, true));
        r.push(pkt(AUDIO, 12, true));
        assert_eq!(r.packets.len(), 2);
        assert!(r.packets.front().unwrap().stream == VIDEO);
    }

    #[test]
    fn set_retain_shrinks() {
        let mut r = PacketRing::new(VIDEO, 600_000_000);
        fill(&mut r, 120);
        let before = r.bytes();
        r.set_retain(30_000_000);
        assert_eq!(
            r.bytes(),
            before,
            "la potatura avviene alla push successiva"
        );
        r.push(pkt(VIDEO, 120_000_000, false));
        assert!(r.bytes() < before);
        let first = r.packets.front().unwrap();
        assert!(first.stream == VIDEO && first.keyframe);
        let coverage = 120_000_000 - first.pts;
        assert!(coverage >= 30_000_000, "copertura {coverage}");
        assert!(coverage <= 31_000_000, "copertura {coverage}");
    }

    #[test]
    fn disk_buffer_keeps_ram_low_and_snapshot_readable() {
        let dir = std::env::temp_dir().join(format!("clipping-ring-spool-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut r = PacketRing::new(VIDEO, 2_000_000);
        r.set_spool(Spool::new(&dir).unwrap());
        for i in 0..240i64 {
            let mut p = pkt(VIDEO, i * FRAME_US, i % 60 == 0);
            p.data = vec![(i % 251) as u8; 100].into();
            r.push(p);
        }
        assert_eq!(r.ram_bytes(), 0);
        assert!(r.bytes() > 0);
        let snap = r.snapshot(1_000_000);
        assert!(!snap.is_empty());
        for p in &snap {
            let i = p.pts / FRAME_US;
            assert_eq!(&*p.data.bytes().unwrap(), &vec![(i % 251) as u8; 100][..]);
        }
        r.clear();
        drop(snap);
        assert_eq!(
            std::fs::read_dir(&dir).unwrap().count(),
            0,
            "segmenti cancellati"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
