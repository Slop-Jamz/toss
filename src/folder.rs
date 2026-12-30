//! Folders: what is in one, and one that is being received.
use crate::files::{free_name, free_space, fmt_size, mark, move_new, safe_name};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

// ---------------------------------------------------------------------- sending

pub struct Source { pub path: PathBuf, pub size: u64, pub time: Option<SystemTime> }

/// What was in the folder when it was added. `list.files` and `sources` have the same order.
pub struct Folder { pub list: List, pub sources: Vec<Source>, pub size: u64, pub unreadable: usize }

/// Sent to the receiver. Paths are relative, with `/`.
#[derive(Serialize, Deserialize, Default)]
pub struct List { pub dirs: Vec<String>, pub files: Vec<Listed> }
#[derive(Serialize, Deserialize)]
pub struct Listed { pub path: String, pub size: u64, /// Last change, in seconds since 1970.
    pub time: Option<u64> }

pub fn scan(root: &Path) -> std::io::Result<Folder> {
    let mut f = Folder { list: List::default(), sources: vec![], size: 0, unreadable: 0 };
    let mut found = vec![];
    let mut todo = vec![(root.to_path_buf(), String::new(), std::fs::read_dir(root)?)];
    while let Some((dir, rel, entries)) = todo.pop() {
        for e in entries {
            let Ok(e) = e else { f.unreadable += 1; continue };
            let (path, rel) = (dir.join(e.file_name()), format!("{rel}{}", e.file_name().to_string_lossy()));
            // The entry itself, not what it may point to.
            let (Ok(kind), Ok(m)) = (e.file_type(), e.metadata()) else { f.unreadable += 1; continue };
            if kind.is_symlink() || is_folder_shortcut(&path) { continue; }
            if kind.is_dir() {
                f.list.dirs.push(rel.clone());
                match std::fs::read_dir(&path) { Ok(r) => todo.push((path, rel + "/", r)), Err(_) => f.unreadable += 1 }
            } else { found.push((rel, Source { path, size: m.len(), time: m.modified().ok() })); }
        }
    }
    f.list.dirs.sort();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    for (path, s) in found {
        f.size += s.size;
        let time = s.time.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map(|d| d.as_secs());
        f.list.files.push(Listed { path, size: s.size, time });
        f.sources.push(s);
    }
    Ok(f)
}

/// A `.lnk` to a folder: useless to the friend, and it gives away where things are on this PC.
fn is_folder_shortcut(p: &Path) -> bool {
    if !p.extension().is_some_and(|e| e.eq_ignore_ascii_case("lnk")) { return false; }
    let mut head = [0u8; 0x1c];
    // The header starts with its size and has the target's attributes at 0x18.
    File::open(p).and_then(|mut f| f.read_exact(&mut head)).is_ok() && head[0] == 0x4c && head[0x18] & 0x10 != 0
}

// -------------------------------------------------------------------- receiving

const SUFFIX: &str = ".toss-part";
const LOCK: &str = "in-use";

/// A folder on its way. It is built in a temporary folder next to where it will be, whose lock file
/// stays open, so that leftovers of a crash can be told from a download in progress.
pub struct FolderPart {
    temp: PathBuf, lock: Option<File>, pub list: List, paths: Vec<PathBuf>,
    /// The file being received, and how much of it is there.
    pub at: usize, pub from: u64, file: Option<File>,
    before: u64, pub skipped: Vec<String>,
}

impl FolderPart {
    pub fn create(dir: &Path, name: &str, size: u64, list: List) -> Result<FolderPart, String> {
        let e = |e: std::io::Error| format!("Can't save there ({e})");
        if list.files.iter().try_fold(0u64, |n, f| n.checked_add(f.size)) != Some(size) { return Err("The folder's contents don't add up. Try again.".into()); }
        let dirs = list.dirs.iter().map(|d| local(d)).collect::<Option<Vec<_>>>();
        let files = list.files.iter().map(|f| local(&f.path)).collect::<Option<Vec<_>>>();
        let (Some(dirs), Some(mut paths)) = (dirs, files) else { return Err("The folder has file names that aren't allowed.".into()) };
        // Names that only differ in capitals are the same file for Windows.
        let mut seen: HashSet<String> = dirs.iter().map(|d| key(d)).collect();
        for p in &mut paths {
            let (stem, ext) = (p.file_stem().unwrap_or_default().to_string_lossy().to_string(), p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default());
            let mut n = 0;
            while !seen.insert(key(p)) { n += 1; p.set_file_name(format!("{stem} ({n}){ext}")); }
        }
        std::fs::create_dir_all(dir).map_err(|e| format!("Can't use the save folder ({e})"))?;
        if free_space(dir).is_some_and(|f| f < size) { return Err(format!("Not enough disk space: this needs {}.", fmt_size(size))); }
        let mut n = 1;
        let temp = loop {
            let t = dir.join(format!("{name}.{n}{SUFFIX}"));
            match std::fs::create_dir(&t) { Ok(()) => break t, Err(_) if t.exists() && n < 1000 => n += 1, Err(x) => return Err(e(x)) }
        };
        let mut part = FolderPart { temp, lock: None, list, paths, at: 0, from: 0, file: None, before: 0, skipped: vec![] };
        part.lock = Some(File::options().write(true).create_new(true).share_mode(0).open(part.temp.join(LOCK)).map_err(e)?);
        std::fs::create_dir(part.inside()).map_err(e)?;
        for d in dirs { std::fs::create_dir_all(part.inside().join(d)).map_err(e)?; }
        Ok(part)
    }
    fn inside(&self) -> PathBuf { self.temp.join("files") }
    pub fn got(&self) -> u64 { self.before + self.from }
    pub fn complete(&self) -> bool { self.at == self.paths.len() }

    fn open(&mut self) -> Result<&mut File, String> {
        if self.file.is_none() {
            let p = self.inside().join(&self.paths[self.at]);
            let made = std::fs::create_dir_all(p.parent().unwrap()).and_then(|_| File::create_new(&p));
            self.file = Some(made.map_err(|e| format!("Couldn't save “{}” ({e})", self.list.files[self.at].path))?);
        }
        Ok(self.file.as_mut().unwrap())
    }
    pub fn write(&mut self, data: &[u8]) -> Result<(), String> {
        if self.from + data.len() as u64 > self.list.files[self.at].size { return Err("More data arrived than expected.".into()); }
        self.open()?.write_all(data).map_err(|e| format!("Couldn't write to disk ({e})"))?;
        self.from += data.len() as u64;
        Ok(())
    }
    /// The current file is over: `good` if the sender could send all of it.
    pub fn next(&mut self, good: bool) -> Result<(), String> {
        let (size, time) = (self.list.files[self.at].size, self.list.files[self.at].time);
        let path = self.inside().join(&self.paths[self.at]);
        if good && self.from == size {
            self.open()?;
            mark(&path);
            if let Some(t) = time.and_then(|t| SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(t))) { let _ = self.file.as_ref().unwrap().set_modified(t); }
            self.file = None;
        } else {
            if self.file.take().is_some() { std::fs::remove_file(&path).map_err(|e| format!("Couldn't write to disk ({e})"))?; }
            self.skipped.push(self.list.files[self.at].path.clone());
        }
        self.before += size;
        self.from = 0;
        self.at += 1;
        Ok(())
    }
    /// Gives the complete folder its real name. Returns where it is and which files are missing.
    pub fn finish(mut self, dir: &Path, name: &str) -> Result<(PathBuf, Vec<String>), String> {
        if !self.complete() { return Err("The folder arrived incomplete.".into()); }
        if !self.paths.is_empty() && self.skipped.len() == self.paths.len() { return Err("Your friend's computer can't read this folder. It may have been moved or deleted.".into()); }
        let dest = move_new(&self.inside(), || free_name(dir, name))?;
        Ok((dest, std::mem::take(&mut self.skipped)))
    }
}
impl Drop for FolderPart {
    /// Deletes whatever is unfinished.
    fn drop(&mut self) {
        (self.file, self.lock) = (None, None);
        for _ in 0..20 {
            // A virus scanner may still hold a new file.
            if std::fs::remove_dir_all(&self.temp).is_ok() || !self.temp.exists() { return; }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn key(p: &Path) -> String { p.to_string_lossy().to_lowercase() }

/// A path from another computer as one that can only be inside the folder. None if it tries anything else.
fn local(path: &str) -> Option<PathBuf> {
    let mut p = PathBuf::new();
    for c in path.split('/') {
        if c.is_empty() || c == "." || c == ".." { return None; }
        p.push(safe_name(c, 255));
    }
    Some(p)
}

/// Deletes folders in `dir` that a crash or power loss left unfinished.
pub fn clean_up(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for d in entries.flatten() {
        if !d.file_name().to_string_lossy().ends_with(SUFFIX) || !d.file_type().is_ok_and(|t| t.is_dir()) { continue; }
        // Only ours have the lock file, and it can't be opened while the download runs.
        if File::options().write(true).share_mode(0).open(d.path().join(LOCK)).is_ok() { let _ = std::fs::remove_dir_all(d.path()); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paths_stay_inside() {
        for bad in ["../x", "a/../../x", "", "/x", "a//b", "a/.", "a/"] { assert_eq!(local(bad), None, "{bad}"); }
        for (p, want) in [("a/b.txt", r"a\b.txt"), (r"C:\x", "C__x"), (r"a\..\..\x", "a_.._.._x"), ("c:/x", r"c_\x"), ("a/... ", r"a\file"), ("nul.txt", "_nul.txt"), ("f:stream", "f_stream")] {
            assert_eq!(local(p), Some(PathBuf::from(want)), "{p}");
        }
    }
    #[test]
    fn same_names_and_leftovers() {
        let dir = std::env::temp_dir().join(format!("toss-test-{}", std::process::id()));
        let f = |p: &str| Listed { path: p.into(), size: 1, time: None };
        let mut p = FolderPart::create(&dir, "x", 3, List { dirs: vec!["d".into()], files: vec![f("A.txt"), f("a.txt"), f("d/b")] }).unwrap();
        clean_up(&dir); // in use, so it stays
        for _ in 0..3 { p.write(b"1").unwrap(); assert!(p.write(b"2").is_err()); p.next(true).unwrap(); }
        std::fs::create_dir(dir.join("x")).unwrap();
        let (to, skipped) = p.finish(&dir, "x").unwrap();
        assert_eq!((to.clone(), skipped.len()), (dir.join("x (1)"), 0));
        assert!(to.join("A.txt").exists() && to.join("a (1).txt").exists() && to.join("d/b").exists());
        let left = dir.join("y.1.toss-part");
        std::fs::create_dir_all(left.join("files")).unwrap();
        clean_up(&dir);
        assert!(left.exists(), "not ours without a lock file");
        std::fs::write(left.join(LOCK), "").unwrap();
        clean_up(&dir);
        assert!(!left.exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
