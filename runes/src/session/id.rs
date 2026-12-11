//! Session ids and project folder names.
//!
//! An id is the UTC start time plus a random suffix, e.g. `2026-12-10T14-32-05Z-a7f3c1`,
//! so ids sort by time as plain strings and two sessions in the same second differ.

use std::io::Read;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};

/// Length of the time part, `YYYY-MM-DDTHH-MM-SSZ`.
pub const TIME_LEN: usize = 20;

/// The id for a session started at `now` with these 3 random bytes.
pub fn make(now: SystemTime, suffix: [u8; 3]) -> Result<String> {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .context("system clock is before 1970")?
        .as_secs() as i64;
    let (y, mo, d) = civil_from_days(secs.div_euclid(86_400));
    let s = secs.rem_euclid(86_400);
    let [a, b, c] = suffix;
    Ok(format!(
        "{y:04}-{mo:02}-{d:02}T{:02}-{:02}-{:02}Z-{a:02x}{b:02x}{c:02x}",
        s / 3600,
        s / 60 % 60,
        s % 60
    ))
}

/// Year, month, day for a count of days since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // day of era, 0..=146096
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // year of era
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // day of year, from March 1
    let mp = (5 * doy + 2) / 153; // month, March = 0
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// Whether `stem` has the shape of a new-style id (not an old `<secs>` one).
pub fn is_id(stem: &str) -> bool {
    let b = stem.as_bytes();
    let digit = |i: usize| b[i].is_ascii_digit();
    let hex = |i: usize| b[i].is_ascii_digit() || (b'a'..=b'f').contains(&b[i]);
    b.len() == TIME_LEN + 7
        && [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18]
            .iter()
            .all(|&i| digit(i))
        && [4, 7, 13, 16, 20].iter().all(|&i| b[i] == b'-')
        && b[10] == b'T'
        && b[19] == b'Z'
        && (21..27).all(hex)
}

/// The folder name for a project: the path without its leading `/`, with every `/`
/// turned into `-`. `/` itself is `root`.
pub fn slug(cwd: &Path) -> String {
    let s = cwd.to_string_lossy();
    let s = s.trim_start_matches('/');
    if s.is_empty() {
        "root".into()
    } else {
        s.replace('/', "-")
    }
}

/// 3 bytes from the OS random source.
pub fn random_suffix() -> std::io::Result<[u8; 3]> {
    let mut buf = [0u8; 3];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf)
}
