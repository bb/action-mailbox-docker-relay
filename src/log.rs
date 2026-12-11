//! Minimal stdout logger producing the same line format as the Ruby version:
//! `2026-12-10 22:38:34 +0000: [WARN] message`

use std::fmt::Arguments;
use std::io::Write;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Same order as Ruby's `Logger::SEV_LABEL`.
pub const LABELS: [&str; 6] = ["DEBUG", "INFO", "WARN", "ERROR", "FATAL", "ANY"];

pub const DEBUG: u8 = 0;
pub const INFO: u8 = 1;
pub const WARN: u8 = 2;
pub const ERROR: u8 = 3;

static THRESHOLD: AtomicU8 = AtomicU8::new(WARN);

pub fn set_threshold(level: u8) {
    THRESHOLD.store(level, Ordering::Relaxed);
}

#[inline]
pub fn enabled(level: u8) -> bool {
    level >= THRESHOLD.load(Ordering::Relaxed)
}

pub fn write(level: u8, args: Arguments) {
    let mut line = String::with_capacity(128);
    use std::fmt::Write as _;
    let _ = write!(
        line,
        "{}: [{}] {}",
        timestamp(),
        LABELS[level as usize],
        args
    );
    // Ruby's formatter chomps one trailing line break
    if line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
    line.push('\n');
    let _ = std::io::stdout().lock().write_all(line.as_bytes());
}

#[macro_export]
macro_rules! log {
    ($level:expr, $($arg:tt)*) => {
        if $crate::log::enabled($level) {
            $crate::log::write($level, format_args!($($arg)*))
        }
    };
}

/// UTC timestamp formatted like Ruby's `Time#to_s`.
fn timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02} +0000",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Howard Hinnant's days-to-civil algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// Formats a list of byte strings like Ruby's `Array#inspect` does for binary strings.
pub fn ruby_inspect(items: &[Vec<u8>]) -> String {
    let mut out = String::from("[");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push('"');
        for (j, &b) in item.iter().enumerate() {
            match b {
                b'"' => out.push_str("\\\""),
                b'\\' => out.push_str("\\\\"),
                b'\n' => out.push_str("\\n"),
                b'\t' => out.push_str("\\t"),
                b'\r' => out.push_str("\\r"),
                0x1b => out.push_str("\\e"),
                b'#' if matches!(item.get(j + 1), Some(b'{' | b'$' | b'@')) => out.push_str("\\#"),
                0x20..=0x7e => out.push(b as char),
                _ => out.push_str(&format!("\\x{b:02X}")),
            }
        }
        out.push('"');
    }
    out.push(']');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_797), (2026, 12, 10));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
    }

    #[test]
    fn inspect_like_ruby() {
        let items = vec![b"<b@x.test>".to_vec(), b"a\"b#{c}\x01\xc3".to_vec()];
        assert_eq!(
            ruby_inspect(&items),
            r#"["<b@x.test>", "a\"b\#{c}\x01\xC3"]"#
        );
        assert_eq!(ruby_inspect(&[]), "[]");
    }
}
