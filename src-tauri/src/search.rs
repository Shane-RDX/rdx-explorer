// Search a folder (and its subfolders) with several filters at once: name, type, size,
// date modified and text inside files. Every filter that is set must match.
// No Tauri or Windows calls in here, so it is unit-tested on its own (like compare.rs).

use crate::transfers::{is_cancelled, Control};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, MAIN_SEPARATOR_STR};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

/// More results than this and the search stops: the list would be too long to use anyway.
pub const MAX_RESULTS: usize = 5000;
/// Files bigger than this are not read for "Containing text".
pub const MAX_TEXT_BYTES: u64 = 50 * 1024 * 1024;

/// What to look for. Empty or missing fields don't filter.
#[derive(Deserialize, Debug, Default, Clone)]
#[serde(default, rename_all = "camelCase")]
pub struct Query {
    /// Words that must all be in the name, or a pattern with * and ? matched against the whole name.
    pub name: String,
    /// "any" (default), "files" or "folders".
    pub kind: String,
    /// File extensions without the dot, any case. Empty: any. Folders never match a list.
    pub exts: Vec<String>,
    /// Bytes, files only.
    pub min_size: Option<u64>,
    pub max_size: Option<u64>,
    /// Milliseconds since 1970.
    pub after: Option<f64>,
    pub before: Option<f64>,
    /// Text that must be inside the file (not case-sensitive). Only files are read.
    pub text: String,
    /// Look in subfolders too (the default).
    pub subfolders: Option<bool>,
    pub hidden: bool,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Hit {
    /// Path below the searched folder, e.g. "Drawings\\Rev C\\part.SLDPRT".
    pub rel: String,
    pub name: String,
    pub dir: bool,
    pub size: u64,
    pub mtime: f64,
    pub hidden: bool,
}

#[derive(Serialize, Debug, Default)]
pub struct Report {
    pub hits: Vec<Hit>,
    /// Files and folders looked at.
    pub scanned: u64,
    pub cancelled: bool,
    /// Stopped at MAX_RESULTS.
    pub truncated: bool,
    /// Folders that couldn't be read.
    pub errors: Vec<String>,
}

/// Sent as "search-progress" while searching.
#[derive(Serialize, Clone, Debug)]
pub struct Progress {
    pub id: u32,
    pub scanned: u64,
    pub found: u64,
    pub at: String,
}

pub type Emit = Box<dyn Fn(Progress) + Send>;

/// The query, prepared once.
struct Matcher {
    words: Vec<String>,
    glob: Option<Vec<char>>,
    files: bool,
    folders: bool,
    exts: Vec<String>,
    min_size: Option<u64>,
    max_size: Option<u64>,
    after: Option<f64>,
    before: Option<f64>,
    text: Option<Vec<u8>>,
    hidden: bool,
}

impl Matcher {
    fn new(q: &Query) -> Self {
        let name = q.name.trim().to_lowercase();
        let glob = (name.contains('*') || name.contains('?')).then(|| name.chars().collect());
        let words = if glob.is_some() { vec![] } else { name.split_whitespace().map(str::to_string).collect() };
        let text = q.text.trim();
        Matcher {
            words,
            glob,
            files: q.kind != "folders",
            folders: q.kind != "files",
            exts: q.exts.iter().map(|e| e.trim().trim_start_matches('.').to_lowercase()).filter(|e| !e.is_empty()).collect(),
            min_size: q.min_size,
            max_size: q.max_size,
            after: q.after,
            before: q.before,
            text: (!text.is_empty()).then(|| text.to_lowercase().into_bytes()),
            hidden: q.hidden,
        }
    }

    /// Everything but the file's contents, which are read last because it is slow.
    fn matches(&self, it: &Item) -> bool {
        if if it.dir { !self.folders } else { !self.files } {
            return false;
        }
        let lower = it.name.to_lowercase();
        if let Some(g) = &self.glob {
            if !glob(g, &lower.chars().collect::<Vec<_>>()) {
                return false;
            }
        } else if !self.words.iter().all(|w| lower.contains(w.as_str())) {
            return false;
        }
        if !self.exts.is_empty() {
            if it.dir {
                return false;
            }
            let ext = lower.rsplit_once('.').map(|(b, e)| if b.is_empty() { "" } else { e }).unwrap_or("");
            if !self.exts.iter().any(|e| e == ext) {
                return false;
            }
        }
        // Folders have no size of their own here, so size limits leave them out.
        if (self.min_size.is_some() || self.max_size.is_some() || self.text.is_some()) && it.dir {
            return false;
        }
        if self.min_size.is_some_and(|m| it.size < m) || self.max_size.is_some_and(|m| it.size > m) {
            return false;
        }
        if self.after.is_some_and(|t| it.mtime < t) || self.before.is_some_and(|t| it.mtime > t) {
            return false;
        }
        true
    }
}

/// `*` any run of characters, `?` one character. Both sides already lower case.
fn glob(p: &[char], s: &[char]) -> bool {
    let (mut pi, mut si, mut star, mut mark) = (0, 0, None, 0);
    while si < s.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = si;
            pi += 1;
        } else if let Some(st) = star {
            pi = st + 1;
            mark += 1;
            si = mark;
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

struct Item {
    name: String,
    dir: bool,
    size: u64,
    mtime: f64,
    hidden: bool,
}

#[cfg(windows)]
fn is_hidden(md: &fs::Metadata, _name: &str) -> bool {
    use std::os::windows::fs::MetadataExt;
    md.file_attributes() & 0x2 != 0
}
#[cfg(not(windows))]
fn is_hidden(_md: &fs::Metadata, name: &str) -> bool {
    name.starts_with('.')
}

/// A folder's entries. Links and junctions are skipped, so a search never loops.
fn list(dir: &Path) -> io::Result<Vec<Item>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir)? {
        let Ok(e) = e else { continue };
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let Ok(md) = e.metadata() else { continue };
        let name = e.file_name().to_string_lossy().into_owned();
        let mtime = md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_millis() as f64).unwrap_or(0.0);
        out.push(Item { hidden: is_hidden(&md, &name), dir: ft.is_dir(), size: if ft.is_dir() { 0 } else { md.len() }, mtime, name });
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(out)
}

/// True if the file holds `needle` (lower case), ignoring ASCII case. Reads in chunks with an
/// overlap so a match across two chunks is found. Checks for Stop between chunks.
fn contains_text(path: &Path, needle: &[u8], ctl: &Control) -> io::Result<bool> {
    let mut f = fs::File::open(path)?;
    let mut buf = vec![0u8; 256 * 1024];
    let keep = needle.len().saturating_sub(1);
    let mut have = 0;
    loop {
        ctl.check()?;
        let n = f.read(&mut buf[have..])?;
        if n == 0 {
            return Ok(false);
        }
        let end = have + n;
        if buf[..end].windows(needle.len()).any(|w| w.iter().zip(needle).all(|(a, b)| a.to_ascii_lowercase() == *b)) {
            return Ok(true);
        }
        let from = end.saturating_sub(keep);
        buf.copy_within(from..end, 0);
        have = end - from;
    }
}

struct Walk {
    emit: Option<Emit>,
    ctl: Arc<Control>,
    id: u32,
    m: Matcher,
    sub: bool,
    last: Instant,
    report: Report,
}

fn join(rel: &str, name: &str) -> String {
    if rel.is_empty() {
        name.to_string()
    } else {
        format!("{rel}{MAIN_SEPARATOR_STR}{name}")
    }
}

impl Walk {
    fn tick(&mut self, at: &str) -> io::Result<()> {
        self.report.scanned += 1;
        if self.last.elapsed() >= Duration::from_millis(150) {
            self.last = Instant::now();
            if let Some(emit) = &self.emit {
                emit(Progress { id: self.id, scanned: self.report.scanned, found: self.report.hits.len() as u64, at: at.to_string() });
            }
        }
        self.ctl.check()
    }

    /// Returns false once MAX_RESULTS is reached.
    fn dir(&mut self, path: &Path, rel: &str) -> io::Result<bool> {
        let items = match list(path) {
            Ok(v) => v,
            Err(e) => {
                self.report.errors.push(format!("{}: {e}", path.display()));
                return Ok(true);
            }
        };
        for it in items {
            if it.hidden && !self.m.hidden {
                continue;
            }
            let here = join(rel, &it.name);
            self.tick(&here)?;
            let full = path.join(&it.name);
            if self.m.matches(&it) {
                let found = match &self.m.text {
                    None => true,
                    Some(t) => it.size <= MAX_TEXT_BYTES && contains_text(&full, t, &self.ctl).or_else(|e| if is_cancelled(&e) { Err(e) } else { Ok(false) })?,
                };
                if found {
                    if self.report.hits.len() >= MAX_RESULTS {
                        self.report.truncated = true;
                        return Ok(false);
                    }
                    self.report.hits.push(Hit { rel: here.clone(), name: it.name.clone(), dir: it.dir, size: it.size, mtime: it.mtime, hidden: it.hidden });
                }
            }
            if it.dir && self.sub && !self.dir(&full, &here)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// Searches `root`. Stop it with `ctl.set("cancel")`: what was found so far comes back with
/// `cancelled` set.
pub fn run(emit: Option<Emit>, ctl: Arc<Control>, id: u32, root: &str, q: &Query) -> Result<Report, String> {
    let root = Path::new(root);
    if !root.is_dir() {
        return Err(format!("{} isn't a folder that can be searched.", root.display()));
    }
    let mut w = Walk { emit, ctl, id, m: Matcher::new(q), sub: q.subfolders.unwrap_or(true), last: Instant::now(), report: Report::default() };
    match w.dir(root, "") {
        Ok(_) => {}
        Err(e) if is_cancelled(&e) => w.report.cancelled = true,
        Err(e) => return Err(e.to_string()),
    }
    Ok(w.report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::SystemTime;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rdx-search-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }
    fn write(p: &Path, s: &str, age_secs: u64) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
        let t = SystemTime::now() - Duration::from_secs(age_secs);
        fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
    }
    /// Bench Vice/
    ///   Jaw Plate.SLDPRT (100 B, 1 day old), Jaw Plate.SLDDRW (2 KB, 40 days old),
    ///   Notes.txt ("Torque the M8 screws", today), Parts/Screw M8.SLDPRT (10 B, today),
    ///   Parts/Old/Screw M6.sldprt (10 B, 400 days old), Drawings/ (folder), .cache/hit.txt (hidden)
    fn setup(tag: &str) -> PathBuf {
        let r = tmp(tag);
        write(&r.join("Jaw Plate.SLDPRT"), &"x".repeat(100), 86_400);
        write(&r.join("Jaw Plate.SLDDRW"), &"x".repeat(2048), 40 * 86_400);
        write(&r.join("Notes.txt"), "Check: torque the M8 screws to 25 Nm.", 60);
        write(&r.join("Parts/Screw M8.SLDPRT"), "0123456789", 60);
        write(&r.join("Parts/Old/Screw M6.sldprt"), "0123456789", 400 * 86_400);
        fs::create_dir_all(r.join("Drawings")).unwrap();
        write(&r.join(".cache/hit.txt"), "screw", 60);
        r
    }
    fn go(r: &Path, q: Query) -> Vec<String> {
        let rep = run(None, Arc::new(Control::default()), 1, &r.to_string_lossy(), &q).unwrap();
        let mut v: Vec<String> = rep.hits.into_iter().map(|h| h.rel.replace(MAIN_SEPARATOR_STR, "/")).collect();
        v.sort();
        v
    }
    fn now_ms() -> f64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis() as f64
    }

    #[test]
    fn name_words_and_wildcards() {
        let r = setup("name");
        assert_eq!(go(&r, Query { name: "screw".into(), ..Default::default() }), ["Parts/Old/Screw M6.sldprt", "Parts/Screw M8.SLDPRT"]);
        assert_eq!(go(&r, Query { name: "m8 SCREW".into(), ..Default::default() }), ["Parts/Screw M8.SLDPRT"]);
        assert_eq!(go(&r, Query { name: "jaw*.slddrw".into(), ..Default::default() }), ["Jaw Plate.SLDDRW"]);
        assert_eq!(go(&r, Query { name: "screw m?.*".into(), ..Default::default() }), ["Parts/Old/Screw M6.sldprt", "Parts/Screw M8.SLDPRT"]);
        // A pattern matches the whole name, so "jaw*" finds nothing ending elsewhere.
        assert!(go(&r, Query { name: "plate*".into(), ..Default::default() }).is_empty());
        fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn type_and_extensions() {
        let r = setup("type");
        assert_eq!(go(&r, Query { kind: "folders".into(), ..Default::default() }), ["Drawings", "Parts", "Parts/Old"]);
        assert_eq!(go(&r, Query { exts: vec![".SLDPRT".into()], ..Default::default() }), ["Jaw Plate.SLDPRT", "Parts/Old/Screw M6.sldprt", "Parts/Screw M8.SLDPRT"]);
        assert_eq!(go(&r, Query { name: "jaw".into(), exts: vec!["slddrw".into(), "pdf".into()], ..Default::default() }), ["Jaw Plate.SLDDRW"]);
        fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn size_and_date_together() {
        let r = setup("size");
        assert_eq!(go(&r, Query { min_size: Some(50), ..Default::default() }), ["Jaw Plate.SLDDRW", "Jaw Plate.SLDPRT"]);
        assert_eq!(go(&r, Query { min_size: Some(50), max_size: Some(1024), ..Default::default() }), ["Jaw Plate.SLDPRT"]);
        let week = now_ms() - 7.0 * 86_400_000.0;
        assert_eq!(go(&r, Query { kind: "files".into(), after: Some(week), ..Default::default() }), ["Jaw Plate.SLDPRT", "Notes.txt", "Parts/Screw M8.SLDPRT"]);
        // Every filter must match: SLDPRT, in the last week, and over 50 bytes.
        assert_eq!(go(&r, Query { exts: vec!["sldprt".into()], after: Some(week), min_size: Some(50), ..Default::default() }), ["Jaw Plate.SLDPRT"]);
        let year = now_ms() - 365.0 * 86_400_000.0;
        assert_eq!(go(&r, Query { kind: "files".into(), before: Some(year), ..Default::default() }), ["Parts/Old/Screw M6.sldprt"]);
        fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn text_inside_files() {
        let r = setup("text");
        assert_eq!(go(&r, Query { text: "TORQUE the m8".into(), ..Default::default() }), ["Notes.txt"]);
        assert!(go(&r, Query { text: "nothing like this".into(), ..Default::default() }).is_empty());
        fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn text_across_a_chunk_boundary() {
        let r = tmp("chunk");
        let mut s = "a".repeat(256 * 1024 - 3);
        s.push_str("NEEDLE");
        write(&r.join("big.bin"), &s, 60);
        assert!(contains_text(&r.join("big.bin"), b"needle", &Control::default()).unwrap());
        fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn subfolders_and_hidden() {
        let r = setup("sub");
        assert_eq!(go(&r, Query { name: "screw".into(), subfolders: Some(false), ..Default::default() }), Vec::<String>::new());
        assert_eq!(go(&r, Query { kind: "files".into(), subfolders: Some(false), ..Default::default() }), ["Jaw Plate.SLDDRW", "Jaw Plate.SLDPRT", "Notes.txt"]);
        #[cfg(not(windows))]
        assert_eq!(go(&r, Query { name: "hit".into(), hidden: true, ..Default::default() }), [".cache/hit.txt"]);
        assert!(go(&r, Query { name: "hit".into(), ..Default::default() }).is_empty());
        fs::remove_dir_all(&r).unwrap();
    }

    #[test]
    fn stop_keeps_what_was_found() {
        let r = setup("stop");
        let ctl = Arc::new(Control::default());
        ctl.set("cancel").unwrap();
        let rep = run(None, ctl, 1, &r.to_string_lossy(), &Query::default()).unwrap();
        assert!(rep.cancelled);
        assert!(run(None, Arc::new(Control::default()), 1, &r.join("nope").to_string_lossy(), &Query::default()).is_err());
        fs::remove_dir_all(&r).unwrap();
    }
}
