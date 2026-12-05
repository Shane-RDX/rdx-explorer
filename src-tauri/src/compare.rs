// Compare two folders: what's only on one side, what's newer, what differs.
// No Tauri or Windows calls in here, so it is unit-tested on its own (like transfers.rs).

use crate::transfers::Control;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, MAIN_SEPARATOR_STR};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

/// Times closer than this count as the same: FAT/exFAT drives and many NAS boxes round to 2 s.
const SAME_TIME_MS: f64 = 2000.0;

/// One side of a difference.
#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Side {
    pub dir: bool,
    /// Bytes; for a folder, everything inside it.
    pub size: u64,
    /// Milliseconds since 1970 (0 if unknown).
    pub mtime: f64,
    /// Files inside, for a folder.
    pub files: u64,
}

/// Where the two sides disagree.
/// `state`: "left" / "right" (only on that side; a folder is reported once, not per file),
/// "leftNewer" / "rightNewer", "differ" (same time, different size or contents),
/// "kind" (a file on one side, a folder on the other).
#[derive(Serialize, Debug)]
pub struct Diff {
    /// Path below the compared folders, e.g. "Drawings\\Rev C\\part.SLDPRT".
    pub rel: String,
    pub state: &'static str,
    pub left: Option<Side>,
    pub right: Option<Side>,
}

#[derive(Serialize, Debug, Default)]
pub struct Report {
    pub diffs: Vec<Diff>,
    /// Files that match on both sides.
    pub same: u64,
    pub same_bytes: u64,
    pub cancelled: bool,
    /// Folders that couldn't be read. They are left out of the result entirely, so they never
    /// look "only on the other side" (which would make Mirror delete them).
    pub errors: Vec<String>,
}

/// Sent as "compare-progress" while scanning.
#[derive(Serialize, Clone, Debug)]
pub struct Progress {
    pub id: u32,
    pub scanned: u64,
    pub at: String,
}

pub type Emit = Box<dyn Fn(Progress) + Send>;

struct Walk {
    emit: Option<Emit>,
    ctl: Arc<Control>,
    id: u32,
    content: bool,
    scanned: u64,
    last: Instant,
    report: Report,
}

struct Item {
    name: String,
    dir: bool,
    size: u64,
    mtime: f64,
}

fn mtime_of(md: &fs::Metadata) -> f64 {
    md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_millis() as f64).unwrap_or(0.0)
}

/// A folder's entries keyed by lower-case name (Windows names aren't case-sensitive).
/// Links and junctions are skipped, so a compare never loops or wanders off the folder.
fn list(dir: &Path) -> io::Result<BTreeMap<String, Item>> {
    let mut out = BTreeMap::new();
    for e in fs::read_dir(dir)? {
        let e = e?;
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let Ok(md) = e.metadata() else { continue };
        let name = e.file_name().to_string_lossy().into_owned();
        out.insert(name.to_lowercase(), Item { name, dir: ft.is_dir(), size: if ft.is_dir() { 0 } else { md.len() }, mtime: mtime_of(&md) });
    }
    Ok(out)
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
        self.scanned += 1;
        if self.last.elapsed() >= Duration::from_millis(150) {
            self.last = Instant::now();
            if let Some(emit) = &self.emit {
                emit(Progress { id: self.id, scanned: self.scanned, at: at.to_string() });
            }
        }
        self.ctl.check()
    }

    /// A side that exists only there: a file, or a folder with its total size and file count.
    fn side(&mut self, path: &Path, it: &Item, rel: &str) -> io::Result<Side> {
        if !it.dir {
            return Ok(Side { dir: false, size: it.size, mtime: it.mtime, files: 0 });
        }
        let (mut size, mut files) = (0, 0);
        self.tally(path, rel, &mut size, &mut files)?;
        Ok(Side { dir: true, size, mtime: it.mtime, files })
    }

    fn tally(&mut self, dir: &Path, rel: &str, size: &mut u64, files: &mut u64) -> io::Result<()> {
        let Ok(items) = list(dir) else { return Ok(()) };
        for it in items.values() {
            self.tick(rel)?;
            if it.dir {
                self.tally(&dir.join(&it.name), rel, size, files)?;
            } else {
                *size += it.size;
                *files += 1;
            }
        }
        Ok(())
    }

    fn walk(&mut self, l: &Path, r: &Path, rel: &str) -> io::Result<()> {
        let (ls, rs) = match (list(l), list(r)) {
            (Ok(a), Ok(b)) => (a, b),
            (a, b) => {
                for (e, p) in [(a.err(), l), (b.err(), r)] {
                    if let Some(e) = e {
                        self.report.errors.push(format!("{}: {e}", p.display()));
                    }
                }
                return Ok(());
            }
        };
        let keys: std::collections::BTreeSet<&String> = ls.keys().chain(rs.keys()).collect();
        for k in keys {
            let (li, ri) = (ls.get(k), rs.get(k));
            let name = li.or(ri).map(|i| i.name.as_str()).unwrap_or_default();
            let here = join(rel, name);
            self.tick(&here)?;
            match (li, ri) {
                (Some(a), None) => {
                    let s = self.side(&l.join(&a.name), a, &here)?;
                    self.report.diffs.push(Diff { rel: here, state: "left", left: Some(s), right: None });
                }
                (None, Some(b)) => {
                    let s = self.side(&r.join(&b.name), b, &here)?;
                    self.report.diffs.push(Diff { rel: here, state: "right", left: None, right: Some(s) });
                }
                (Some(a), Some(b)) if a.dir && b.dir => self.walk(&l.join(&a.name), &r.join(&b.name), &here)?,
                (Some(a), Some(b)) if a.dir != b.dir => {
                    let sl = self.side(&l.join(&a.name), a, &here)?;
                    let sr = self.side(&r.join(&b.name), b, &here)?;
                    self.report.diffs.push(Diff { rel: here, state: "kind", left: Some(sl), right: Some(sr) });
                }
                (Some(a), Some(b)) => {
                    let close = (a.mtime - b.mtime).abs() <= SAME_TIME_MS;
                    let same = a.size == b.size
                        && if self.content { self.same_bytes(&l.join(&a.name), &r.join(&b.name))? } else { close };
                    if same {
                        self.report.same += 1;
                        self.report.same_bytes += a.size;
                        continue;
                    }
                    let state = if close { "differ" } else if a.mtime > b.mtime { "leftNewer" } else { "rightNewer" };
                    let s = |i: &Item| Some(Side { dir: false, size: i.size, mtime: i.mtime, files: 0 });
                    self.report.diffs.push(Diff { rel: here, state, left: s(a), right: s(b) });
                }
                (None, None) => {}
            }
        }
        Ok(())
    }

    /// Byte-for-byte check, for "Check contents". A file that can't be read counts as different.
    fn same_bytes(&mut self, a: &Path, b: &Path) -> io::Result<bool> {
        let (Ok(mut fa), Ok(mut fb)) = (fs::File::open(a), fs::File::open(b)) else { return Ok(false) };
        let (mut ba, mut bb) = (vec![0u8; 1 << 20], vec![0u8; 1 << 20]);
        loop {
            self.ctl.check()?;
            let Ok(n) = read_full(&mut fa, &mut ba) else { return Ok(false) };
            let Ok(m) = read_full(&mut fb, &mut bb) else { return Ok(false) };
            if n != m || ba[..n] != bb[..m] {
                return Ok(false);
            }
            if n == 0 {
                return Ok(true);
            }
        }
    }
}

/// Fills `buf` unless the file ends first (a plain read may return less on network drives).
fn read_full(f: &mut fs::File, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        let k = f.read(&mut buf[n..])?;
        if k == 0 {
            break;
        }
        n += k;
    }
    Ok(n)
}

/// Compares `left` with `right`, including subfolders. `content` also reads files of equal size
/// byte for byte (slow, but catches changes that kept the date, and ignores date-only changes).
pub fn run(emit: Option<Emit>, ctl: Arc<Control>, id: u32, left: &str, right: &str, content: bool) -> Result<Report, String> {
    let (l, r) = (Path::new(left), Path::new(right));
    for p in [l, r] {
        if !p.is_dir() {
            return Err(format!("“{}” isn't a folder that can be opened.", p.display()));
        }
    }
    let norm = |p: &str| p.replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let (ln, rn) = (norm(left), norm(right));
    if ln == rn {
        return Err("Both sides are the same folder.".into());
    }
    if ln.starts_with(&format!("{rn}\\")) || rn.starts_with(&format!("{ln}\\")) {
        return Err("One folder is inside the other; pick two separate folders.".into());
    }
    let mut w = Walk { emit, ctl, id, content, scanned: 0, last: Instant::now(), report: Report::default() };
    if let Err(e) = w.walk(l, r, "") {
        if crate::transfers::is_cancelled(&e) {
            w.report.cancelled = true;
        } else {
            return Err(e.to_string());
        }
    }
    Ok(w.report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::SystemTime;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rdx-compare-{tag}-{}", std::process::id()));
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
    fn go(l: &Path, r: &Path, content: bool) -> Report {
        run(None, Arc::new(Control::default()), 1, &l.to_string_lossy(), &r.to_string_lossy(), content).unwrap()
    }
    fn state(rep: &Report, rel: &str) -> &'static str {
        let rel = rel.replace('/', MAIN_SEPARATOR_STR);
        rep.diffs.iter().find(|d| d.rel == rel).map(|d| d.state).unwrap_or("same")
    }

    /// L and R share: same.txt (identical), newer.txt (newer on L), older.txt (newer on R),
    /// size.txt (same time, different size), touched.txt (same bytes, R's date 1 h older),
    /// Sub/deep.txt (identical), Sub/onlyL.txt. Only in L: L.txt, LFolder/{a,b}.
    /// Only in R: RFolder/c. Clash: K is a file on L, a folder on R.
    fn setup(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = tmp(tag);
        let (l, r) = (root.join("L"), root.join("R"));
        for d in [&l, &r] {
            write(&d.join("same.txt"), "same", 7200);
            write(&d.join("Sub/deep.txt"), "deep", 7200);
        }
        write(&l.join("newer.txt"), "v2", 60);
        write(&r.join("newer.txt"), "v1", 7200);
        write(&l.join("older.txt"), "v1", 7200);
        write(&r.join("older.txt"), "v2", 60);
        write(&l.join("size.txt"), "long one", 7200);
        write(&r.join("size.txt"), "short", 7200);
        write(&l.join("touched.txt"), "abc", 60);
        write(&r.join("touched.txt"), "abc", 3660);
        write(&l.join("Sub/onlyL.txt"), "x", 60);
        write(&l.join("L.txt"), "x", 60);
        write(&l.join("LFolder/a.txt"), "aa", 60);
        write(&l.join("LFolder/in/b.txt"), "bbb", 60);
        write(&r.join("RFolder/c.txt"), "c", 60);
        write(&l.join("K"), "file", 60);
        write(&r.join("K/x.txt"), "x", 60);
        (root, l, r)
    }

    #[test]
    fn finds_every_kind_of_difference() {
        let (root, l, r) = setup("kinds");
        let rep = go(&l, &r, false);
        assert_eq!(state(&rep, "same.txt"), "same");
        assert_eq!(state(&rep, "Sub/deep.txt"), "same");
        assert_eq!(state(&rep, "newer.txt"), "leftNewer");
        assert_eq!(state(&rep, "older.txt"), "rightNewer");
        assert_eq!(state(&rep, "size.txt"), "differ");
        assert_eq!(state(&rep, "touched.txt"), "leftNewer"); // dates differ, contents not checked
        assert_eq!(state(&rep, "Sub/onlyL.txt"), "left");
        assert_eq!(state(&rep, "L.txt"), "left");
        assert_eq!(state(&rep, "RFolder"), "right");
        assert_eq!(state(&rep, "K"), "kind");
        assert_eq!(rep.same, 2);
        // A folder on one side only is one entry with its totals, not one per file.
        let lf = rep.diffs.iter().find(|d| d.rel == "LFolder").unwrap();
        assert_eq!((lf.state, lf.left.as_ref().unwrap().files, lf.left.as_ref().unwrap().size), ("left", 2, 5));
        assert!(!rep.diffs.iter().any(|d| d.rel.starts_with(&format!("LFolder{MAIN_SEPARATOR_STR}"))));
        assert!(rep.errors.is_empty() && !rep.cancelled);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn content_check_ignores_date_only_changes_and_catches_same_size_edits() {
        let (root, l, r) = setup("content");
        write(&l.join("edit.txt"), "aaaa", 7200);
        write(&r.join("edit.txt"), "abaa", 7200); // same size and date, different bytes
        let quick = go(&l, &r, false);
        assert_eq!(state(&quick, "edit.txt"), "same");
        let deep = go(&l, &r, true);
        assert_eq!(state(&deep, "touched.txt"), "same");
        assert_eq!(state(&deep, "edit.txt"), "differ");
        assert_eq!(state(&deep, "newer.txt"), "leftNewer");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn refuses_same_or_nested_folders() {
        let root = tmp("nested");
        fs::create_dir_all(root.join("A/B")).unwrap();
        let ctl = Arc::new(Control::default());
        let a = root.join("A").to_string_lossy().into_owned();
        let b = root.join("A/B").to_string_lossy().into_owned();
        assert!(run(None, ctl.clone(), 1, &a, &a, false).is_err());
        assert!(run(None, ctl.clone(), 1, &a, &b, false).is_err());
        assert!(run(None, ctl, 1, &a, &root.join("missing").to_string_lossy(), false).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancel_stops_the_scan() {
        let (root, l, r) = setup("cancel");
        let ctl = Arc::new(Control::default());
        ctl.set("cancel").unwrap();
        let rep = run(None, ctl, 1, &l.to_string_lossy(), &r.to_string_lossy(), false).unwrap();
        assert!(rep.cancelled);
        fs::remove_dir_all(root).unwrap();
    }
}
