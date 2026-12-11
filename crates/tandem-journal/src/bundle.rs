//! The diagnosis bundle: this machine's and the other's journal and text log for a window of
//! time, in one gzip file. Inside is plain text, so `zcat bundle.gz | less` works: a header
//! line per section (`=== section <name> bytes=<n> ===`), then the section's bytes.

use std::io::Read;
use std::path::Path;

use flate2::read::GzDecoder;
use serde_json::Value;

use crate::query::{self, Query};
use crate::retention::gzip_to;

const HEAD: &str = "=== section ";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    pub data: Vec<u8>,
}

impl Section {
    pub fn new(name: &str, data: impl Into<Vec<u8>>) -> Self {
        Self {
            name: name.into(),
            data: data.into(),
        }
    }
}

pub fn encode(sections: &[Section]) -> Vec<u8> {
    let mut out = Vec::new();
    for s in sections {
        out.extend_from_slice(format!("{HEAD}{} bytes={} ===\n", s.name, s.data.len()).as_bytes());
        out.extend_from_slice(&s.data);
        out.push(b'\n');
    }
    out
}

pub fn decode(bytes: &[u8]) -> Vec<Section> {
    let mut out = Vec::new();
    let mut rest = bytes;
    while let Some(nl) = rest.iter().position(|&b| b == b'\n') {
        let head = String::from_utf8_lossy(&rest[..nl]).into_owned();
        let body = &rest[nl + 1..];
        let parsed = head
            .strip_prefix(HEAD)
            .and_then(|h| h.strip_suffix(" ==="))
            .and_then(|h| h.rsplit_once(" bytes="))
            .and_then(|(name, n)| Some((name.to_owned(), n.parse::<usize>().ok()?)));
        let Some((name, n)) = parsed else { break };
        if body.len() < n {
            break;
        }
        out.push(Section {
            name,
            data: body[..n].to_vec(),
        });
        rest = body.get(n + 1..).unwrap_or(&[]);
    }
    out
}

pub fn write(path: &Path, sections: &[Section]) -> std::io::Result<()> {
    gzip_to(path, &encode(sections))
}

pub fn read(path: &Path) -> std::io::Result<Vec<Section>> {
    let mut raw = Vec::new();
    GzDecoder::new(std::fs::File::open(path)?).read_to_end(&mut raw)?;
    Ok(decode(&raw))
}

/// This machine's part of a bundle: `<name>.journal` and `<name>.text`.
pub fn collect(
    name: &str,
    journal_dir: &Path,
    text_dir: &Path,
    since: Option<u64>,
    until: Option<u64>,
) -> Vec<Section> {
    let found = query::journal(
        journal_dir,
        &Query {
            since,
            until,
            ..Query::default()
        },
    );
    let mut j = found.lines.join("\n");
    j.push('\n');
    let mut t = query::text(text_dir, since, until).join("\n");
    t.push('\n');
    vec![
        Section::new(&format!("{name}.journal"), j),
        Section::new(&format!("{name}.text"), t),
    ]
}

/// Both machines' journal sections as one timeline, ordered by timestamp. Each machine's
/// clock is its own: the `link.clock` records carry the estimated offset between them.
pub fn timeline(sections: &[Section]) -> Vec<String> {
    let mut rows: Vec<(String, String, u64, String)> = Vec::new();
    for s in sections.iter().filter(|s| s.name.ends_with(".journal")) {
        for line in String::from_utf8_lossy(&s.data).lines() {
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            rows.push((
                v["ts"].as_str().unwrap_or_default().to_owned(),
                v["machine"].as_str().unwrap_or_default().to_owned(),
                v["seq"].as_u64().unwrap_or(0),
                line.to_owned(),
            ));
        }
    }
    rows.sort_by(|a, b| (&a.0, &a.1, a.2).cmp(&(&b.0, &b.1, b.2)));
    rows.into_iter().map(|r| r.3).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections_round_trip_including_binary_looking_text() {
        let s = vec![
            Section::new("a.journal", "x\ny\n"),
            Section::new("b.text", ""),
            Section::new("c", "=== section fake bytes=3 ===\nabc"),
        ];
        assert_eq!(decode(&encode(&s)), s);
    }

    #[test]
    fn a_bundle_file_round_trips_and_merges_two_machines_by_time() {
        let a = Section::new(
            "local.journal",
            r#"{"ts":"2026-12-10T08:00:00.000Z","machine":"A","seq":1,"event":"focus.changed"}
{"ts":"2026-12-10T08:00:02.000Z","machine":"A","seq":2,"event":"link.active"}
"#,
        );
        let b = Section::new(
            "peer.journal",
            r#"{"ts":"2026-12-10T08:00:01.000Z","machine":"B","seq":7,"event":"focus.changed"}
"#,
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bundle.gz");
        write(&path, &[a, b]).unwrap();
        let back = read(&path).unwrap();
        let t = timeline(&back);
        let machines: Vec<&str> = t
            .iter()
            .map(|l| if l.contains("\"B\"") { "B" } else { "A" })
            .collect();
        assert_eq!(machines, ["A", "B", "A"]);
    }
}
