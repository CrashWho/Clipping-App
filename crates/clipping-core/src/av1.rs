//! Lettura minima di un pacchetto AV1 (OBU con campo dimensione, come li
//! scrivono gli encoder e l'MP4).

/// Tipo OBU del sequence header (AV1 spec 5.3.1).
const OBU_SEQUENCE_HEADER: u8 = 1;

/// Legge un leb128 (al massimo 8 byte): valore e byte letti.
fn leb128(data: &[u8]) -> Option<(u64, usize)> {
    let mut v = 0u64;
    for (i, b) in data.iter().take(8).enumerate() {
        v |= u64::from(b & 0x7f) << (7 * i);
        if b & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    None
}

/// Il sequence header OBU (intestazione compresa) dentro `data`, se c'è.
///
/// Serve per l'`av1C` dell'MP4 quando l'encoder non dà l'header globale
/// all'apertura (Quick Sync lo mette solo nel primo pacchetto chiave).
/// OBU senza campo dimensione o troncati: `None`.
pub fn sequence_header(data: &[u8]) -> Option<&[u8]> {
    let mut pos = 0;
    while pos < data.len() {
        let h = data[pos];
        let kind = (h >> 3) & 0x0f;
        let ext = h & 0x04 != 0;
        if h & 0x02 == 0 {
            return None;
        }
        let head = 1 + usize::from(ext);
        let (size, n) = leb128(data.get(pos + head..)?)?;
        let end = (pos + head + n).checked_add(usize::try_from(size).ok()?)?;
        if end > data.len() {
            return None;
        }
        if kind == OBU_SEQUENCE_HEADER {
            return Some(&data[pos..end]);
        }
        pos = end;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_sequence_header_after_temporal_delimiter() {
        // Temporal delimiter (tipo 2, vuoto), sequence header da 3 byte,
        // frame (tipo 6) da 2 byte.
        let p = [
            0x12, 0x00, 0x0a, 0x03, 0xaa, 0xbb, 0xcc, 0x32, 0x02, 0x01, 0x02,
        ];
        assert_eq!(sequence_header(&p), Some(&p[2..7]));
    }

    #[test]
    fn extension_byte_and_long_size() {
        // Sequence header con byte di estensione e dimensione 130 (2 byte leb128).
        let mut p = vec![0x0e, 0x00, 0x82, 0x01];
        p.extend(std::iter::repeat_n(7u8, 130));
        assert_eq!(sequence_header(&p).map(<[u8]>::len), Some(134));
    }

    #[test]
    fn none_without_header_or_when_truncated() {
        assert_eq!(sequence_header(&[0x12, 0x00, 0x32, 0x01, 0x00]), None);
        assert_eq!(sequence_header(&[0x0a, 0x05, 0x01]), None);
        assert_eq!(sequence_header(&[0x08, 0x01]), None);
        assert_eq!(sequence_header(&[]), None);
    }
}
