//! File names for saved captures and the history of recent captures.
//!
//! Saved files are named from a strftime-like template (`file_name=` in the
//! preferences).  Every capture is also kept in
//! `$XDG_STATE_HOME/crabture/history/`, newest last, so `crabture --history`
//! can list them and copy one again.  The history keeps the last
//! `history=` captures; `history=0` turns it off.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use time::OffsetDateTime;

/// The file name template used when the preferences name none.
pub const DEFAULT_TEMPLATE: &str = "crabture_%Y-%m-%d_%H-%M-%S";

/// How many captures the history keeps when the preferences do not say.
pub const DEFAULT_KEEP: usize = 10;

/// The file name stem `template` gives for a capture taken `at`.
///
/// Supports `%Y %y %m %d %H %M %S %j` and `%%`; any other `%` sequence is
/// kept as written.  A `/` cannot be part of a file name, so it becomes `-`.
/// A template that renders to nothing falls back to the default.
pub fn render(template: &str, at: OffsetDateTime) -> String {
    let template = template.trim();
    if template.is_empty() {
        return render(DEFAULT_TEMPLATE, at);
    }
    let mut out = String::with_capacity(template.len() + 8);
    let mut chars = template.chars();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(if c == '/' { '-' } else { c });
            continue;
        }
        let Some(field) = chars.next() else {
            out.push('%');
            break;
        };
        match field {
            'Y' => out.push_str(&format!("{:04}", at.year())),
            'y' => out.push_str(&format!("{:02}", at.year().rem_euclid(100))),
            'm' => out.push_str(&format!("{:02}", at.month() as u8)),
            'd' => out.push_str(&format!("{:02}", at.day())),
            'H' => out.push_str(&format!("{:02}", at.hour())),
            'M' => out.push_str(&format!("{:02}", at.minute())),
            'S' => out.push_str(&format!("{:02}", at.second())),
            'j' => out.push_str(&format!("{:03}", at.ordinal())),
            '%' => out.push('%'),
            other => {
                out.push('%');
                out.push(if other == '/' { '-' } else { other });
            }
        }
    }
    out
}

/// The directory the history lives in.
pub fn dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .filter(|state| !state.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::home().join(".local").join("state"))
        .join("crabture")
        .join("history")
}

/// One capture in the history.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub path: PathBuf,
    /// When it was taken, in milliseconds since the Unix epoch.
    pub millis: u128,
}

/// The captures in `dir`, newest first.  Files that are not history entries
/// are left out.
pub fn entries(dir: &Path) -> Vec<Entry> {
    scan(dir)
        .into_iter()
        .map(|(millis, _, path)| Entry { path, millis })
        .collect()
}

/// Every entry in `dir` as (time, same-millisecond counter, path), newest
/// first.
fn scan(dir: &Path) -> Vec<(u128, u32, PathBuf)> {
    let Ok(read) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<(u128, u32, PathBuf)> = read
        .filter_map(|item| {
            let path = item.ok()?.path();
            let (millis, nth) = parse_name(path.file_stem()?.to_str()?)?;
            Some((millis, nth, path))
        })
        .collect();
    found.sort_by_key(|(millis, nth, _)| std::cmp::Reverse((*millis, *nth)));
    found
}

/// The time and the same-millisecond counter in an entry's file stem:
/// `0000000001000` or `0000000001000-2`.
fn parse_name(stem: &str) -> Option<(u128, u32)> {
    let (millis, nth) = match stem.split_once('-') {
        Some((millis, nth)) => (millis, nth.parse().ok()?),
        None => (stem, 1),
    };
    (millis.len() == 13 && millis.bytes().all(|b| b.is_ascii_digit()))
        .then(|| millis.parse().ok())
        .flatten()
        .map(|millis| (millis, nth))
}

/// A path in `dir` for a new entry taken at `millis`: after any entry
/// already taken in that same millisecond.
fn new_entry_path(dir: &Path, millis: u128, ext: &str) -> PathBuf {
    let taken = scan(dir)
        .into_iter()
        .filter(|(at, _, _)| *at == millis)
        .map(|(_, nth, _)| nth)
        .max();
    match taken {
        None => dir.join(format!("{millis:013}.{ext}")),
        Some(nth) => dir.join(format!("{millis:013}-{}.{ext}", nth + 1)),
    }
}

/// Remove all but the newest `keep` captures from `dir`.
pub fn prune(dir: &Path, keep: usize) {
    for entry in entries(dir).into_iter().skip(keep) {
        fs::remove_file(entry.path).ok();
    }
}

/// Keep the file at `source` in the history as a capture taken at `millis`,
/// then prune it to `keep`.  A hard link when the history is on the same
/// file system, so this costs no copy; a copy otherwise.  `None` when the
/// history is off or the file could not be kept.
pub fn record_file(dir: &Path, source: &Path, keep: usize, millis: u128) -> Option<PathBuf> {
    if keep == 0 {
        return None;
    }
    let ext = source.extension()?.to_str()?;
    record(dir, ext, keep, millis, |path| {
        fs::hard_link(source, path).or_else(|_| fs::copy(source, path).map(drop))
    })
}

fn record(
    dir: &Path,
    ext: &str,
    keep: usize,
    millis: u128,
    write: impl FnOnce(&Path) -> io::Result<()>,
) -> Option<PathBuf> {
    if keep == 0 {
        return None;
    }
    fs::create_dir_all(dir).ok()?;
    let path = new_entry_path(dir, millis, ext);
    write(&path).ok()?;
    prune(dir, keep);
    Some(path)
}

/// Keep `bytes`, an image in the `ext` format, in the history as a capture
/// taken at `millis`, then prune it to `keep`.
pub fn record_bytes(
    dir: &Path,
    bytes: &[u8],
    ext: &str,
    keep: usize,
    millis: u128,
) -> Option<PathBuf> {
    record(dir, ext, keep, millis, |path| fs::write(path, bytes))
}

/// The milliseconds since the Unix epoch, now.
pub fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or_default()
}

/// A path in `dir` for `stem.ext` that no file has yet: `stem_2.ext`,
/// `stem_3.ext`… when two captures fall in the same second.
pub fn unique_path(dir: &Path, stem: &str, ext: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.{ext}"));
    if !first.exists() {
        return first;
    }
    (2..)
        .map(|nth| dir.join(format!("{stem}_{nth}.{ext}")))
        .find(|path| !path.exists())
        .unwrap_or(first)
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "crabture-history-test-{}-{name}",
            std::process::id()
        ));
        fs::remove_dir_all(&dir).ok();
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn names(entries: &[Entry]) -> Vec<String> {
        entries
            .iter()
            .map(|entry| {
                entry
                    .path
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    #[test]
    fn the_default_template_names_the_capture_by_date_and_time() {
        let at = datetime!(2027-01-05 09:08:07 UTC);
        assert_eq!(render(DEFAULT_TEMPLATE, at), "crabture_2027-01-05_09-08-07");
    }

    #[test]
    fn every_supported_field_renders_and_others_are_kept() {
        let at = datetime!(2027-02-03 14:05:06 UTC);
        assert_eq!(render("%y%m%d %H%M%S %j", at), "270203 140506 034");
        assert_eq!(render("100%% %q %", at), "100% %q %");
    }

    #[test]
    fn a_slash_in_the_template_does_not_make_a_directory() {
        let at = datetime!(2027-01-05 09:08:07 UTC);
        assert_eq!(render("shots/%Y", at), "shots-2027");
    }

    #[test]
    fn an_empty_template_falls_back_to_the_default() {
        let at = datetime!(2027-01-05 09:08:07 UTC);
        assert_eq!(render("   ", at), render(DEFAULT_TEMPLATE, at));
    }

    #[test]
    fn a_second_capture_in_the_same_second_gets_its_own_name() {
        let dir = scratch("unique");
        let first = unique_path(&dir, "shot", "png");
        assert_eq!(first, dir.join("shot.png"));
        fs::write(&first, b"x").unwrap();
        assert_eq!(unique_path(&dir, "shot", "png"), dir.join("shot_2.png"));
        fs::write(dir.join("shot_2.png"), b"x").unwrap();
        assert_eq!(unique_path(&dir, "shot", "png"), dir.join("shot_3.png"));
    }

    #[test]
    fn entries_are_listed_newest_first_and_other_files_are_left_out() {
        let dir = scratch("list");
        record_bytes(&dir, b"a", "png", 10, 1_000).unwrap();
        record_bytes(&dir, b"b", "jpg", 10, 3_000).unwrap();
        record_bytes(&dir, b"c", "png", 10, 2_000).unwrap();
        fs::write(dir.join("notes.txt"), b"not a capture").unwrap();

        let listed = entries(&dir);
        assert_eq!(
            listed.iter().map(|entry| entry.millis).collect::<Vec<_>>(),
            [3_000, 2_000, 1_000]
        );
        assert_eq!(fs::read(&listed[0].path).unwrap(), b"b");
    }

    #[test]
    fn two_captures_in_the_same_millisecond_are_both_kept_in_order() {
        let dir = scratch("same-ms");
        let first = record_bytes(&dir, b"first", "png", 10, 5_000).unwrap();
        let second = record_bytes(&dir, b"second", "png", 10, 5_000).unwrap();
        assert_ne!(first, second);
        let listed = entries(&dir);
        assert_eq!(listed.len(), 2);
        assert_eq!(fs::read(&listed[0].path).unwrap(), b"second");
    }

    #[test]
    fn the_history_keeps_only_the_newest_captures() {
        let dir = scratch("rotate");
        for millis in 1..=5 {
            record_bytes(&dir, b"x", "png", 3, millis).unwrap();
        }
        assert_eq!(
            entries(&dir)
                .iter()
                .map(|entry| entry.millis)
                .collect::<Vec<_>>(),
            [5, 4, 3]
        );

        fs::write(dir.join("notes.txt"), b"not a capture").unwrap();
        prune(&dir, 1);
        assert_eq!(names(&entries(&dir)), ["0000000000005.png"]);
        assert!(dir.join("notes.txt").exists(), "only captures are pruned");
    }

    #[test]
    fn a_history_of_zero_keeps_nothing() {
        let dir = scratch("off");
        assert_eq!(record_bytes(&dir, b"x", "png", 0, 1), None);
        let source = dir.join("saved.png");
        fs::write(&source, b"saved").unwrap();
        assert_eq!(record_file(&dir, &source, 0, 1), None);
        assert!(entries(&dir).is_empty());
    }

    #[test]
    fn a_saved_file_is_kept_with_its_own_extension() {
        let dir = scratch("file");
        let source = dir.join("shot.jpg");
        fs::write(&source, b"jpeg bytes").unwrap();
        let history = dir.join("history");

        let kept = record_file(&history, &source, 10, 42).unwrap();
        assert_eq!(kept.extension().unwrap(), "jpg");
        assert_eq!(fs::read(&kept).unwrap(), b"jpeg bytes");
        assert_eq!(entries(&history).len(), 1);
    }
}
