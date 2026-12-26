//! LUT `.cube` (formato Adobe/Resolve): solo 3D.

/// LUT 3D: `data` ha `size³` colori, rosso che varia più in fretta.
#[derive(Debug, Clone, PartialEq)]
pub struct Cube {
    pub size: u32,
    pub domain_min: [f32; 3],
    pub domain_max: [f32; 3],
    pub data: Vec<[f32; 3]>,
}

/// Lato massimo accettato (le LUT comuni sono 17, 33 o 65).
const MAX_SIZE: u32 = 128;

fn triple(parts: &[&str], line: usize) -> Result<[f32; 3], String> {
    if parts.len() != 3 {
        return Err(format!("riga {line}: servono 3 numeri"));
    }
    let mut v = [0f32; 3];
    for (o, p) in v.iter_mut().zip(parts) {
        *o = p
            .parse()
            .map_err(|_| format!("riga {line}: numero non valido \"{p}\""))?;
    }
    Ok(v)
}

/// Legge il testo di un file `.cube`. Commenti (`#`), `TITLE` e righe vuote
/// si ignorano.
pub fn parse_cube(text: &str) -> Result<Cube, String> {
    let mut size = None;
    let mut domain_min = [0.0; 3];
    let mut domain_max = [1.0; 3];
    let mut data = Vec::new();
    for (i, raw) in text.lines().enumerate() {
        let line = i + 1;
        let l = raw.split('#').next().unwrap_or("").trim();
        if l.is_empty() {
            continue;
        }
        let parts: Vec<&str> = l.split_whitespace().collect();
        match parts[0] {
            "TITLE" => {}
            "LUT_1D_SIZE" => return Err("solo LUT 3D".into()),
            "LUT_3D_SIZE" => {
                let n: u32 = parts
                    .get(1)
                    .and_then(|s| s.parse().ok())
                    .ok_or_else(|| format!("riga {line}: LUT_3D_SIZE non valido"))?;
                if !(2..=MAX_SIZE).contains(&n) {
                    return Err(format!("riga {line}: lato {n} non supportato"));
                }
                size = Some(n);
            }
            "DOMAIN_MIN" => domain_min = triple(&parts[1..], line)?,
            "DOMAIN_MAX" => domain_max = triple(&parts[1..], line)?,
            k if k.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) => {
                // Parole chiave sconosciute (es. LUT_3D_INPUT_RANGE): ignorate.
            }
            _ => {
                let Some(n) = size else {
                    return Err(format!("riga {line}: dati prima di LUT_3D_SIZE"));
                };
                if data.len() == (n * n * n) as usize {
                    return Err(format!("riga {line}: righe in più (attese {})", n * n * n));
                }
                data.push(triple(&parts, line)?);
            }
        }
    }
    let size = size.ok_or("LUT_3D_SIZE mancante")?;
    let want = (size * size * size) as usize;
    if data.len() != want {
        return Err(format!(
            "riga {}: {} colori invece di {want}",
            text.lines().count(),
            data.len()
        ));
    }
    Ok(Cube {
        size,
        domain_min,
        domain_max,
        data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDENTITY: &str = "# commento\nTITLE \"prova\"\nLUT_3D_SIZE 2\n\n\
        0 0 0\n1 0 0\n0 1 0\n1 1 0\n0 0 1\n1 0 1\n0 1 1\n1 1 1\n";

    #[test]
    fn identity_2x2x2() {
        let c = parse_cube(IDENTITY).unwrap();
        assert_eq!(c.size, 2);
        assert_eq!(c.data.len(), 8);
        assert_eq!(c.data[1], [1.0, 0.0, 0.0]);
        assert_eq!(c.data[7], [1.0, 1.0, 1.0]);
        assert_eq!((c.domain_min, c.domain_max), ([0.0; 3], [1.0; 3]));
    }

    #[test]
    fn missing_size_is_error() {
        let e = parse_cube("0 0 0\n").unwrap_err();
        assert!(e.contains("LUT_3D_SIZE"), "{e}");
        let e = parse_cube("TITLE x\n").unwrap_err();
        assert!(e.contains("LUT_3D_SIZE mancante"), "{e}");
    }

    #[test]
    fn wrong_row_count_names_line() {
        let short = "LUT_3D_SIZE 2\n0 0 0\n1 0 0\n";
        let e = parse_cube(short).unwrap_err();
        assert!(e.contains("riga 3") && e.contains("2 colori"), "{e}");
        let bad = "LUT_3D_SIZE 2\n0 0 0\n1 x 0\n";
        let e = parse_cube(bad).unwrap_err();
        assert!(e.starts_with("riga 3"), "{e}");
    }

    #[test]
    fn lut_1d_rejected() {
        assert_eq!(parse_cube("LUT_1D_SIZE 4\n").unwrap_err(), "solo LUT 3D");
    }

    #[test]
    fn domain_is_read() {
        let t = IDENTITY.replace(
            "LUT_3D_SIZE 2",
            "DOMAIN_MIN 0 0 0\nDOMAIN_MAX 2 2 2\nLUT_3D_SIZE 2",
        );
        assert_eq!(parse_cube(&t).unwrap().domain_max, [2.0; 3]);
    }
}
