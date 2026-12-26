//! Avanzamento di `ffmpeg.exe` (taglio rapido). L'export dell'editor non usa
//! più FFmpeg da riga di comando: compone con lo stesso compositor
//! dell'anteprima (vedi `scene`) e codifica con l'encoder del motore.

/// `out_time_us=` da una riga di `-progress`.
pub fn parse_progress(line: &str) -> Option<i64> {
    line.trim()
        .strip_prefix("out_time_us=")?
        .trim()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_lines() {
        assert_eq!(parse_progress("out_time_us=1500000"), Some(1_500_000));
        assert_eq!(parse_progress(" out_time_us=42 \r"), Some(42));
        assert_eq!(parse_progress("out_time_us=N/A"), None);
        assert_eq!(parse_progress("frame=12"), None);
    }
}
