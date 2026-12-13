//! Reading the journal and the text logs back, for `tandem logs` and the bundle.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use serde_json::Value;

use crate::clock;
use crate::retention::{Family, JOURNAL, TEXT};

#[derive(Debug, Clone, Default)]
pub struct Query {
    /// Inclusive, milliseconds since the epoch.
    pub since: Option<u64>,
    pub until: Option<u64>,
    /// `focus` matches `focus.changed` and `focus`; `focus.changed` only that one. Empty
    /// matches everything.
    pub events: Vec<String>,
    /// Keep only the last `tail` matches.
    pub tail: Option<usize>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Found {
    /// The records as written, one JSON object each.
    pub lines: Vec<String>,
    /// Lines that were not valid records (a torn write after a crash).
    pub skipped: usize,
}

fn matches(wanted: &[String], event: &str) -> bool {
    wanted.is_empty()
        || wanted.iter().any(|w| {
            event == w
                || event
                    .strip_prefix(w.as_str())
                    .is_some_and(|r| r.starts_with('.'))
        })
}

/// The files of a family, oldest first, with their names.
fn files(dir: &Path, family: &Family) -> Vec<(String, PathBuf)> {
    let mut v: Vec<(String, PathBuf)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| {
            let e = e.ok()?;
            let name = e.file_name().into_string().ok()?;
            let rest = name.strip_prefix(family.prefix)?;
            let stem = rest
                .strip_suffix(".gz")
                .unwrap_or(rest)
                .strip_suffix(family.ext)?;
            (!stem.is_empty()).then(|| (stem.to_owned(), e.path()))
        })
        .collect();
    v.sort();
    v
}

fn open_lines(path: &Path) -> io::Result<Box<dyn BufRead>> {
    let f = File::open(path)?;
    Ok(if path.extension().is_some_and(|e| e == "gz") {
        Box::new(BufReader::new(GzDecoder::new(f)))
    } else {
        Box::new(BufReader::new(f))
    })
}

/// Every line of a file, lossily decoded. A read error (a truncated gzip) ends the file, not
/// the query: what was readable is kept.
fn each_line(path: &Path, mut f: impl FnMut(String)) {
    let Ok(mut r) = open_lines(path) else { return };
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match r.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => return,
            Ok(_) => {
                let s = String::from_utf8_lossy(&buf);
                f(s.trim_end_matches(['\n', '\r']).to_owned());
            }
        }
    }
}

/// The journal's records in `dir` that satisfy `q`, in file order (oldest first).
pub fn journal(dir: &Path, q: &Query) -> Found {
    let (from, to) = (q.since.map(clock::date), q.until.map(clock::date));
    let (since, until) = (q.since.map(clock::rfc3339), q.until.map(clock::rfc3339));
    let mut out = Found::default();
    for (day, path) in files(dir, &JOURNAL) {
        if from.as_ref().is_some_and(|f| day < *f) || to.as_ref().is_some_and(|t| day > *t) {
            continue;
        }
        each_line(&path, |line| {
            if line.is_empty() {
                return;
            }
            let Ok(v) = serde_json::from_str::<Value>(&line) else {
                out.skipped += 1;
                return;
            };
            let (Some(ts), Some(event)) = (v["ts"].as_str(), v["event"].as_str()) else {
                out.skipped += 1;
                return;
            };
            if since.as_deref().is_some_and(|s| ts < s)
                || until.as_deref().is_some_and(|u| ts > u)
                || !matches(&q.events, event)
            {
                return;
            }
            out.lines.push(line);
            if let Some(n) = q.tail
                && out.lines.len() > n.saturating_mul(2).max(1024)
            {
                out.lines.drain(..out.lines.len() - n);
            }
        });
    }
    if let Some(n) = q.tail
        && out.lines.len() > n
    {
        out.lines.drain(..out.lines.len() - n);
    }
    out
}

/// The lines of the text logs (`tandemd.log` and the rolled `tandemd-*.log[.gz]`) between
/// `since` and `until`. A line without a timestamp (a continuation) follows its neighbour.
pub fn text(dir: &Path, since: Option<u64>, until: Option<u64>) -> Vec<String> {
    let (s, u) = (
        since.map(|t| clock::rfc3339(t)[..23].to_owned()),
        until.map(|t| clock::rfc3339(t)[..23].to_owned()),
    );
    let mut paths: Vec<PathBuf> = Vec::new();
    for (stamp, path) in files(dir, &TEXT) {
        // A rolled file's name is when it closed: nothing in it is newer.
        let closed = since.is_some_and(|t| stamp.as_str() < clock::compact(t).as_str());
        if !closed {
            paths.push(path);
        }
    }
    paths.push(dir.join("tandemd.log"));
    let mut out = Vec::new();
    let mut keep = true;
    for p in paths {
        each_line(&p, |line| {
            if let Some(ts) = line.get(..23).filter(|t| looks_like_time(t)) {
                keep = s.as_deref().is_none_or(|s| ts >= s) && u.as_deref().is_none_or(|u| ts <= u);
            }
            if keep {
                out.push(line);
            }
        });
    }
    out
}

fn looks_like_time(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 23 && b[4] == b'-' && b[7] == b'-' && b[10] == b'T' && b[13] == b':'
}

/// Reads a whole file, decompressing `.gz`.
pub fn read_all(path: &Path) -> io::Result<Vec<u8>> {
    let mut v = Vec::new();
    let f = File::open(path)?;
    if path.extension().is_some_and(|e| e == "gz") {
        GzDecoder::new(f).read_to_end(&mut v)?;
    } else {
        BufReader::new(f).read_to_end(&mut v)?;
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;

    use super::*;
    use crate::retention::gzip_to;

    fn rec(ts: &str, seq: u64, event: &str) -> String {
        format!(r#"{{"ts":"{ts}","seq":{seq},"event":"{event}","f":{{}}}}"#)
    }

    fn setup() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let day1 = [
            rec("2026-12-09T10:00:00.000Z", 1, "agent.start"),
            rec("2026-12-09T10:00:05.000Z", 2, "focus.changed"),
        ]
        .join("\n");
        gzip_to(
            &dir.path().join("journal-2026-12-09.jsonl.gz"),
            day1.as_bytes(),
        )
        .unwrap();
        let mut f = File::create(dir.path().join("journal-2026-12-10.jsonl")).unwrap();
        writeln!(f, "{}", rec("2026-12-10T08:00:00.000Z", 1, "link.active")).unwrap();
        writeln!(f, "{}", rec("2026-12-10T08:00:01.000Z", 2, "focus.changed")).unwrap();
        // A torn line at the end, as after a crash.
        write!(f, r#"{{"ts":"2026-12-10T08:00:02"#).unwrap();
        dir
    }

    #[test]
    fn reads_plain_and_compressed_files_and_skips_a_torn_line() {
        let dir = setup();
        let r = journal(dir.path(), &Query::default());
        assert_eq!(r.lines.len(), 4);
        assert_eq!(r.skipped, 1);
    }

    #[test]
    fn filters_by_time_and_event_prefix() {
        let dir = setup();
        let q = Query {
            since: clock::parse_when("2026-12-09T10:00:01Z", 0).ok(),
            until: clock::parse_when("2026-12-10T08:00:00.500Z", 0).ok(),
            ..Query::default()
        };
        assert_eq!(journal(dir.path(), &q).lines.len(), 2);
        let q = Query {
            events: vec!["focus".into()],
            ..Query::default()
        };
        assert_eq!(journal(dir.path(), &q).lines.len(), 2);
        let q = Query {
            events: vec!["foc".into()],
            ..Query::default()
        };
        assert!(journal(dir.path(), &q).lines.is_empty());
    }

    /// T-385: `tandem logs --event input.focus` shows the focus entries and exits.
    #[test]
    fn the_input_focus_prefix_matches_enter_and_leave() {
        let wanted = vec!["input.focus".to_string()];
        assert!(matches(&wanted, "input.focus.enter"));
        assert!(matches(&wanted, "input.focus.leave"));
        assert!(!matches(&wanted, "input.session.start"));
        assert!(!matches(&wanted, "input.focused"));
    }

    #[test]
    fn tail_keeps_the_last_matches() {
        let dir = setup();
        let q = Query {
            tail: Some(2),
            ..Query::default()
        };
        let r = journal(dir.path(), &q);
        assert_eq!(r.lines.len(), 2);
        assert!(r.lines[1].contains("focus.changed"));
    }

    #[test]
    fn text_logs_are_cut_by_time_and_keep_continuations() {
        let dir = tempfile::tempdir().unwrap();
        let old = "2026-12-09T10:00:00.000000Z  INFO a: one\n2026-12-09T10:00:09.000000Z  WARN a: two\n  continuation\n";
        gzip_to(
            &dir.path().join("tandemd-20261209-235959.log.gz"),
            old.as_bytes(),
        )
        .unwrap();
        fs::write(
            dir.path().join("tandemd.log"),
            "2026-12-10T08:00:00.000000Z  INFO a: three\n",
        )
        .unwrap();
        let since = clock::parse_when("2026-12-09T10:00:05Z", 0).ok();
        let lines = text(dir.path(), since, None);
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(lines[0].contains("two") && lines[1].contains("continuation"));
        // A window after the rolled file's close skips it entirely.
        let since = clock::parse_when("2026-12-10", 0).ok();
        assert_eq!(text(dir.path(), since, None).len(), 1);
    }
}
