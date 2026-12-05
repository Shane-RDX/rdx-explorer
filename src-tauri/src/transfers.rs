// Copy and move with progress, pause/resume and cancel.
// No Tauri or Windows calls in here, so the logic can be unit-tested on its own.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Sent to the window as "transfer-progress" while bytes are being copied.
#[derive(Serialize, Clone, Debug)]
pub struct Progress {
    pub id: u32,
    pub done: u64,
    pub total: u64,
    pub name: String,
    pub copy: bool,
}

/// What a transfer did: how many top-level items finished, and whether it was cancelled.
#[derive(Serialize, Debug, PartialEq)]
pub struct Outcome {
    pub count: u32,
    pub cancelled: bool,
}

pub type Emit = Box<dyn Fn(Progress) + Send>;

#[derive(Clone, Copy, PartialEq, Debug, Default)]
enum Run {
    #[default]
    Going,
    Paused,
    Cancelled,
}

/// Pause / resume / cancel switch shared by a running transfer and the window.
#[derive(Default)]
pub struct Control {
    state: Mutex<Run>,
    wake: Condvar,
}

impl Control {
    pub fn set(&self, action: &str) -> Result<(), String> {
        let mut s = self.state.lock().unwrap();
        match action {
            "pause" if *s == Run::Going => *s = Run::Paused,
            "resume" if *s == Run::Paused => *s = Run::Going,
            "cancel" => *s = Run::Cancelled,
            "pause" | "resume" => {}
            _ => return Err(format!("Unknown transfer action “{action}”.")),
        }
        self.wake.notify_all();
        Ok(())
    }

    /// Called between chunks and files: waits while paused, errors once cancelled.
    pub(crate) fn check(&self) -> io::Result<()> {
        let mut s = self.state.lock().unwrap();
        while *s == Run::Paused {
            s = self.wake.wait(s).unwrap();
        }
        if *s == Run::Cancelled {
            Err(io::Error::other(Cancelled))
        } else {
            Ok(())
        }
    }
}

#[derive(Debug)]
struct Cancelled;
impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cancelled")
    }
}
impl std::error::Error for Cancelled {}

pub(crate) fn is_cancelled(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|x| x.is::<Cancelled>())
}

/// Transfers in progress by id, so the window can pause, resume or cancel them.
#[derive(Default)]
pub struct Transfers(Mutex<HashMap<u32, Arc<Control>>>);

impl Transfers {
    pub fn start(&self, id: u32) -> Arc<Control> {
        let c = Arc::new(Control::default());
        self.0.lock().unwrap().insert(id, c.clone());
        c
    }
    pub fn finish(&self, id: u32) {
        self.0.lock().unwrap().remove(&id);
    }
    /// A transfer that has already finished is not an error: there's nothing left to change.
    pub fn control(&self, id: u32, action: &str) -> Result<(), String> {
        let c = self.0.lock().unwrap().get(&id).cloned();
        match c {
            Some(c) => c.set(action),
            None => Ok(()),
        }
    }
}

/// Progress events are throttled so the window isn't flooded (every chunk in tests).
const THROTTLE: Duration = Duration::from_millis(if cfg!(test) { 0 } else { 120 });

/// Tracks bytes copied, emits throttled progress, and honours pause / cancel.
struct Reporter {
    /// None in tests that don't watch progress.
    emit: Option<Emit>,
    ctl: Arc<Control>,
    id: u32,
    done: u64,
    total: u64,
    copy: bool,
    last: Instant,
}

impl Reporter {
    fn tick(&mut self, name: &str, force: bool) {
        if force || self.last.elapsed() >= THROTTLE {
            self.last = Instant::now();
            let Some(emit) = &self.emit else { return };
            emit(Progress { id: self.id, done: self.done, total: self.total, name: name.to_string(), copy: self.copy });
        }
    }
    fn check(&self) -> io::Result<()> {
        self.ctl.check()
    }
}

pub fn unique_target(dest: &Path, name: &str) -> PathBuf {
    let first = dest.join(name);
    if !first.exists() {
        return first;
    }
    let p = Path::new(name);
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut i = 2;
    loop {
        let cand = dest.join(format!("{stem} ({i}){ext}"));
        if !cand.exists() {
            return cand;
        }
        i += 1;
    }
}

/// Sums file sizes under a path (follows no links; unreadable folders are skipped).
pub fn tree_size(p: &Path, files: &mut u64, dirs: &mut u64) -> u64 {
    let Ok(md) = fs::symlink_metadata(p) else { return 0 };
    if !md.is_dir() {
        *files += 1;
        return md.len();
    }
    *dirs += 1;
    let mut total = 0;
    if let Ok(rd) = fs::read_dir(p) {
        for e in rd.flatten() {
            total += tree_size(&e.path(), files, dirs);
        }
    }
    total
}

fn size_of(p: &Path) -> u64 {
    let (mut f, mut d) = (0, 0);
    tree_size(p, &mut f, &mut d)
}

fn remove_any(p: &Path) -> io::Result<()> {
    if fs::symlink_metadata(p)?.is_dir() {
        fs::remove_dir_all(p)
    } else {
        fs::remove_file(p)
    }
}

fn pump(input: &mut fs::File, output: &mut fs::File, name: &str, rep: &mut Reporter) -> io::Result<()> {
    let mut buf = vec![0u8; 1 << 20];
    loop {
        rep.check()?;
        let n = input.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        output.write_all(&buf[..n])?;
        rep.done += n as u64;
        rep.tick(name, false);
    }
}

/// Copies one file in 1 MB chunks. If it stops part-way (cancelled, disk full, read error)
/// the half-written copy is deleted rather than left looking like a good file.
fn copy_file_progress(src: &Path, dst: &Path, rep: &mut Reporter) -> io::Result<()> {
    rep.check()?;
    let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut input = fs::File::open(src)?;
    let mut output = fs::File::create(dst)?;
    if let Err(e) = pump(&mut input, &mut output, &name, rep) {
        drop(output);
        let _ = fs::remove_file(dst);
        return Err(e);
    }
    // Keep the original timestamps and attributes like Explorer does.
    if let Ok(md) = fs::metadata(src) {
        if let Ok(t) = md.modified() {
            let _ = output.set_modified(t);
        }
        let _ = fs::set_permissions(dst, md.permissions());
    }
    Ok(())
}

fn copy_recursive(src: &Path, dst: &Path, rep: &mut Reporter) -> io::Result<()> {
    rep.check()?;
    if fs::symlink_metadata(src)?.is_dir() {
        fs::create_dir_all(dst)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            copy_recursive(&e.path(), &dst.join(e.file_name()), rep)?;
        }
        Ok(())
    } else {
        copy_file_progress(src, dst, rep)
    }
}

/// Make room for `src` at `dst` when one is a folder and the other a file (can't merge those):
/// the item in the way goes to the Recycle Bin.
fn clear_kind_clash(src: &Path, dst: &Path) -> io::Result<()> {
    if let Ok(dm) = fs::symlink_metadata(dst) {
        if dm.is_dir() != fs::symlink_metadata(src)?.is_dir() {
            trash::delete(dst).map_err(|e| io::Error::other(e.to_string()))?;
        }
    }
    Ok(())
}

/// A read-only file can't be overwritten until the flag is cleared (File Explorer does the same).
fn make_writable(p: &Path) {
    if let Ok(md) = fs::metadata(p) {
        let mut perm = md.permissions();
        if perm.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perm.set_readonly(false);
            let _ = fs::set_permissions(p, perm);
        }
    }
}

/// Copy, replacing what's there: folders merge (files with the same name are overwritten,
/// everything else in the destination stays), files overwrite.
fn copy_replace(src: &Path, dst: &Path, rep: &mut Reporter) -> io::Result<()> {
    rep.check()?;
    clear_kind_clash(src, dst)?;
    if fs::symlink_metadata(src)?.is_dir() {
        fs::create_dir_all(dst)?;
        for e in fs::read_dir(src)? {
            let e = e?;
            copy_replace(&e.path(), &dst.join(e.file_name()), rep)?;
        }
        Ok(())
    } else {
        make_writable(dst);
        copy_file_progress(src, dst, rep)
    }
}

/// Move to another drive: copy, then remove the original. `dst` must be a new path. If the copy
/// stops part-way the original is untouched, so the half copy is removed instead of left as a
/// duplicate.
fn move_across(src: &Path, dst: &Path, rep: &mut Reporter, copier: fn(&Path, &Path, &mut Reporter) -> io::Result<()>) -> io::Result<()> {
    rep.total += size_of(src);
    if let Err(e) = copier(src, dst, rep) {
        let _ = remove_any(dst);
        return Err(e);
    }
    remove_any(src)
}

/// Move, replacing what's there (same merge rules as `copy_replace`).
fn move_replace(src: &Path, dst: &Path, rep: &mut Reporter) -> io::Result<()> {
    rep.check()?;
    clear_kind_clash(src, dst)?;
    let src_dir = fs::symlink_metadata(src)?.is_dir();
    if src_dir && dst.is_dir() {
        for e in fs::read_dir(src)? {
            let e = e?;
            move_replace(&e.path(), &dst.join(e.file_name()), rep)?;
        }
        return fs::remove_dir(src);
    }
    if !src_dir {
        make_writable(dst);
    }
    // Same drive: a rename (replaces an existing file). Otherwise copy, then remove the original.
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    if fs::symlink_metadata(dst).is_err() {
        return move_across(src, dst, rep, copy_replace);
    }
    // Overwriting an existing file on another drive: a stopped copy deletes its half-written
    // file (the original is kept).
    rep.total += size_of(src);
    copy_replace(src, dst, rep)?;
    remove_any(src)
}

/// Names in `dest` that the given items would clash with, for asking before a copy or move.
pub fn clashes(srcs: &[String], dest: &str) -> Vec<String> {
    let dest_p = PathBuf::from(dest);
    srcs.iter()
        .filter_map(|s| {
            let src = PathBuf::from(s);
            let name = src.file_name()?.to_string_lossy().into_owned();
            let target = dest_p.join(&name);
            // Same item (copying into its own folder) isn't a clash: that makes a copy.
            let same = src.parent().map(|p| p.to_string_lossy().trim_end_matches('\\').to_lowercase())
                == Some(dest.trim_end_matches('\\').to_lowercase());
            (!same && fs::symlink_metadata(&target).is_ok()).then_some(name)
        })
        .collect()
}

/// Copy or move items into a folder. What happens when a name is already taken depends on
/// `mode`: "rename" (default) gives " (2)" style names, "replace" overwrites (folders merge),
/// "skip" leaves those items where they are.
///
/// Pausing holds the copy between 1 MB chunks. Cancelling stops at the next chunk: items already
/// finished stay done, the file being written is deleted, and a move to another drive that was
/// part-way leaves that item where it was.
pub fn run(emit: Option<Emit>, ctl: Arc<Control>, id: u32, srcs: Vec<String>, dest: String, copy: bool, mode: &str) -> Result<Outcome, String> {
    let mut rep = Reporter { emit, ctl, id, done: 0, total: 0, copy, last: Instant::now() };
    if copy {
        rep.total = srcs.iter().map(|s| size_of(Path::new(s))).sum();
    }
    let dest_p = PathBuf::from(&dest);
    if !dest_p.is_dir() {
        return Err("The destination folder doesn't exist.".into());
    }
    // Compare paths case-insensitively, with either slash, without a trailing one.
    let norm = |p: &str| p.replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let dest_norm = norm(&dest);
    let mut count = 0;
    let cancelled = |count| Ok(Outcome { count, cancelled: true });
    for s in &srcs {
        if rep.check().is_err() {
            return cancelled(count);
        }
        let src = PathBuf::from(s);
        let Some(name) = src.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
        let src_norm = norm(s);
        if dest_norm == src_norm || dest_norm.starts_with(&format!("{src_norm}\\")) {
            return Err(format!("Can't put “{name}” inside itself."));
        }
        let parent_norm = src.parent().map(|p| norm(&p.to_string_lossy())).unwrap_or_default();
        if !copy && parent_norm == dest_norm {
            continue; // already there
        }
        let taken = fs::symlink_metadata(dest_p.join(&name)).is_ok();
        // Copying into the item's own folder always makes "name (2)"; it can't replace itself.
        let own_folder = parent_norm == dest_norm;
        if taken && !own_folder && mode == "skip" {
            continue;
        }
        let r = if taken && !own_folder && mode == "replace" {
            let target = dest_p.join(&name);
            let target_norm = norm(&target.to_string_lossy());
            if src_norm.starts_with(&format!("{target_norm}\\")) {
                return Err(format!("Can't replace “{name}”: it contains what you're {}.", if copy { "copying" } else { "moving" }));
            }
            if copy {
                copy_replace(&src, &target, &mut rep)
            } else {
                move_replace(&src, &target, &mut rep)
            }
        } else {
            let target = unique_target(&dest_p, &name);
            if copy {
                copy_recursive(&src, &target, &mut rep)
            } else if fs::rename(&src, &target).is_ok() {
                Ok(())
            } else {
                move_across(&src, &target, &mut rep, copy_recursive)
            }
        };
        match r {
            Ok(()) => count += 1,
            Err(e) if is_cancelled(&e) => return cancelled(count),
            Err(e) => return Err(format!("{name}: {e}")),
        }
    }
    rep.tick("", true);
    Ok(Outcome { count, cancelled: false })
}

/// One copy for a folder sync: `src` goes into the folder `dest`, keeping its name.
#[derive(Deserialize, Debug, Clone)]
pub struct Job {
    pub src: String,
    pub dest: String,
}

/// Copies a batch of items, each into its own destination folder, replacing what's there, as
/// one transfer (one progress card, one Pause / Cancel). Used by Compare's Update and Mirror.
/// A file being replaced goes to the Recycle Bin first, so an overwrite can be undone (on
/// network drives Windows has no Recycle Bin, so there it is simply replaced).
pub fn run_jobs(emit: Option<Emit>, ctl: Arc<Control>, id: u32, jobs: Vec<Job>) -> Result<Outcome, String> {
    let mut rep = Reporter { emit, ctl, id, done: 0, total: 0, copy: true, last: Instant::now() };
    rep.total = jobs.iter().map(|j| size_of(Path::new(&j.src))).sum();
    let norm = |p: &str| p.replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let mut count = 0;
    for j in &jobs {
        if rep.check().is_err() {
            return Ok(Outcome { count, cancelled: true });
        }
        let src = PathBuf::from(&j.src);
        let Some(name) = src.file_name().map(|n| n.to_string_lossy().into_owned()) else { continue };
        let dest = PathBuf::from(&j.dest);
        let target = dest.join(&name);
        let (sn, tn) = (norm(&j.src), norm(&target.to_string_lossy()));
        if sn == tn || tn.starts_with(&format!("{sn}\\")) || sn.starts_with(&format!("{tn}\\")) {
            return Err(format!("Can't copy “{name}” onto itself or into itself."));
        }
        let r = (|| {
            if !dest.is_dir() {
                return Err(io::Error::other("the folder to copy into isn't there any more"));
            }
            let src_file = !fs::symlink_metadata(&src)?.is_dir();
            if src_file && fs::symlink_metadata(&target).is_ok_and(|m| m.is_file()) {
                make_writable(&target);
                let _ = trash::delete(&target);
            }
            copy_replace(&src, &target, &mut rep)
        })();
        match r {
            Ok(()) => count += 1,
            Err(e) if is_cancelled(&e) => return Ok(Outcome { count, cancelled: true }),
            Err(e) => return Err(format!("{name}: {e}")),
        }
    }
    rep.tick("", true);
    Ok(Outcome { count, cancelled: false })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rdx-transfer-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }
    fn write(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }
    fn read(p: &Path) -> String {
        fs::read_to_string(p).unwrap()
    }
    fn s(p: &Path) -> String {
        p.to_string_lossy().into_owned()
    }
    fn go(srcs: Vec<String>, dest: &Path, copy: bool, mode: &str) -> Result<Outcome, String> {
        run(None, Arc::new(Control::default()), 1, srcs, s(dest), copy, mode)
    }
    fn done(count: u32) -> Outcome {
        Outcome { count, cancelled: false }
    }

    /// src/Folder {a.txt="new", sub/b.txt="new"}, src/file.txt="new"
    /// dst/Folder {a.txt="old" (read-only), keep.txt="old"}, dst/file.txt="old"
    fn setup(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = tmp(tag);
        let (src, dst) = (root.join("src"), root.join("dst"));
        write(&src.join("Folder/a.txt"), "new");
        write(&src.join("Folder/sub/b.txt"), "new");
        write(&src.join("file.txt"), "new");
        write(&dst.join("Folder/a.txt"), "old");
        write(&dst.join("Folder/keep.txt"), "old");
        write(&dst.join("file.txt"), "old");
        let mut perm = fs::metadata(dst.join("Folder/a.txt")).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(dst.join("Folder/a.txt"), perm).unwrap();
        (root, src, dst)
    }
    fn items(src: &Path) -> Vec<String> {
        vec![s(&src.join("Folder")), s(&src.join("file.txt"))]
    }

    #[test]
    fn clashes_are_reported() {
        let (root, src, dst) = setup("clash");
        let mut c = clashes(&items(&src), &s(&dst));
        c.sort();
        assert_eq!(c, vec!["Folder", "file.txt"]);
        // Copying into the item's own folder isn't a clash.
        assert!(clashes(&[s(&src.join("file.txt"))], &s(&src)).is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn copy_replace_merges_and_overwrites() {
        let (root, src, dst) = setup("copyrep");
        assert_eq!(go(items(&src), &dst, true, "replace").unwrap(), done(2));
        assert_eq!(read(&dst.join("file.txt")), "new");
        assert_eq!(read(&dst.join("Folder/a.txt")), "new"); // read-only file overwritten
        assert_eq!(read(&dst.join("Folder/sub/b.txt")), "new");
        assert_eq!(read(&dst.join("Folder/keep.txt")), "old"); // merged, not wiped
        assert!(!dst.join("file (2).txt").exists() && !dst.join("Folder (2)").exists());
        assert_eq!(read(&src.join("file.txt")), "new"); // copy keeps the originals
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn move_replace_merges_and_removes_source() {
        let (root, src, dst) = setup("moverep");
        assert_eq!(go(items(&src), &dst, false, "replace").unwrap(), done(2));
        assert_eq!(read(&dst.join("file.txt")), "new");
        assert_eq!(read(&dst.join("Folder/a.txt")), "new");
        assert_eq!(read(&dst.join("Folder/sub/b.txt")), "new");
        assert_eq!(read(&dst.join("Folder/keep.txt")), "old");
        assert!(!src.join("Folder").exists() && !src.join("file.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn keep_both_and_skip() {
        let (root, src, dst) = setup("keepskip");
        assert_eq!(go(items(&src), &dst, true, "rename").unwrap(), done(2));
        assert_eq!(read(&dst.join("file (2).txt")), "new");
        assert_eq!(read(&dst.join("file.txt")), "old");
        assert!(dst.join("Folder (2)/sub/b.txt").exists());
        write(&src.join("extra.txt"), "x");
        let mut all = items(&src);
        all.push(s(&src.join("extra.txt")));
        assert_eq!(go(all, &dst, false, "skip").unwrap(), done(1));
        assert_eq!(read(&dst.join("file.txt")), "old");
        assert!(src.join("file.txt").exists() && !src.join("extra.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn replace_refuses_a_folder_that_contains_the_source() {
        let root = tmp("ancestor");
        write(&root.join("P/Q/P/x.txt"), "x");
        let r = go(vec![s(&root.join("P/Q/P"))], &root, false, "replace");
        assert!(r.is_err());
        assert!(root.join("P/Q/P/x.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }

    /// src/small.txt (5 bytes), src/big.bin (3 MB = three chunks), empty dst.
    fn setup_big(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = tmp(tag);
        let (src, dst) = (root.join("src"), root.join("dst"));
        write(&src.join("small.txt"), "small");
        fs::write(src.join("big.bin"), vec![7u8; 3 << 20]).unwrap();
        fs::create_dir_all(&dst).unwrap();
        (root, src, dst)
    }

    #[test]
    fn cancel_mid_file_keeps_finished_items_and_removes_the_half_copy() {
        let (root, src, dst) = setup_big("cancel");
        let ctl = Arc::new(Control::default());
        let c2 = ctl.clone();
        // Cancel as soon as the first chunk of big.bin has been written.
        let emit: Emit = Box::new(move |p| if p.name == "big.bin" { c2.set("cancel").unwrap() });
        let srcs = vec![s(&src.join("small.txt")), s(&src.join("big.bin"))];
        let r = run(Some(emit), ctl, 1, srcs, s(&dst), true, "rename").unwrap();
        assert_eq!(r, Outcome { count: 1, cancelled: true });
        assert_eq!(read(&dst.join("small.txt")), "small");
        assert!(!dst.join("big.bin").exists(), "half-written file left behind");
        assert!(src.join("big.bin").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancelled_move_across_drives_leaves_the_original_and_no_half_copy() {
        let (root, src, dst) = setup_big("moveacross");
        write(&src.join("Folder/big.bin"), "");
        fs::write(src.join("Folder/big.bin"), vec![1u8; 3 << 20]).unwrap();
        write(&src.join("Folder/a.txt"), "a");
        let ctl = Arc::new(Control::default());
        let c2 = ctl.clone();
        let emit: Emit = Box::new(move |p| if p.name == "big.bin" { c2.set("cancel").unwrap() });
        let mut rep = Reporter { emit: Some(emit), ctl, id: 1, done: 0, total: 0, copy: false, last: Instant::now() };
        // Same filesystem here, so call the other-drive path directly.
        let e = move_across(&src.join("Folder"), &dst.join("Folder"), &mut rep, copy_recursive).unwrap_err();
        assert!(is_cancelled(&e));
        assert!(!dst.join("Folder").exists(), "half copy left in the destination");
        assert!(src.join("Folder/big.bin").exists() && src.join("Folder/a.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pause_holds_the_copy_and_resume_finishes_it() {
        let (root, src, dst) = setup_big("pause");
        let ctl = Arc::new(Control::default());
        ctl.set("pause").unwrap();
        let (c2, dst2) = (ctl.clone(), dst.clone());
        let srcs = vec![s(&src.join("small.txt")), s(&src.join("big.bin"))];
        let t = std::thread::spawn(move || run(None, c2, 1, srcs, s(&dst2), true, "rename"));
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!t.is_finished(), "paused transfer kept going");
        assert!(fs::read_dir(&dst).unwrap().next().is_none(), "paused transfer wrote files");
        ctl.set("resume").unwrap();
        assert_eq!(t.join().unwrap().unwrap(), done(2));
        assert_eq!(fs::metadata(dst.join("big.bin")).unwrap().len(), 3 << 20);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancel_while_paused_stops_without_copying() {
        let (root, src, dst) = setup_big("pausecancel");
        let ctl = Arc::new(Control::default());
        ctl.set("pause").unwrap();
        let (c2, dst2) = (ctl.clone(), dst.clone());
        let srcs = vec![s(&src.join("small.txt")), s(&src.join("big.bin"))];
        let t = std::thread::spawn(move || run(None, c2, 1, srcs, s(&dst2), true, "rename"));
        std::thread::sleep(std::time::Duration::from_millis(100));
        ctl.set("cancel").unwrap();
        assert_eq!(t.join().unwrap().unwrap(), Outcome { count: 0, cancelled: true });
        assert!(fs::read_dir(&dst).unwrap().next().is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn jobs_copy_into_their_own_folders_and_replace() {
        let (root, src, dst) = setup("jobs");
        let jobs = vec![
            Job { src: s(&src.join("file.txt")), dest: s(&dst) },                // overwrite a file
            Job { src: s(&src.join("Folder/sub")), dest: s(&dst.join("Folder")) }, // new folder, nested
        ];
        let r = run_jobs(None, Arc::new(Control::default()), 1, jobs).unwrap();
        assert_eq!(r, done(2));
        assert_eq!(read(&dst.join("file.txt")), "new");
        assert_eq!(read(&dst.join("Folder/sub/b.txt")), "new");
        assert_eq!(read(&dst.join("Folder/keep.txt")), "old");
        assert_eq!(read(&src.join("file.txt")), "new"); // sources untouched
        // Copying something into itself is refused.
        let bad = vec![Job { src: s(&src.join("Folder")), dest: s(&src.join("Folder/sub")) }];
        assert!(run_jobs(None, Arc::new(Control::default()), 1, bad).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn controls_for_finished_or_unknown_transfers_are_harmless() {
        let t = Transfers::default();
        assert!(t.control(99, "cancel").is_ok());
        t.start(5);
        assert!(t.control(5, "pause").is_ok());
        assert!(t.control(5, "bogus").is_err());
        t.finish(5);
        assert!(t.control(5, "resume").is_ok());
    }
}
