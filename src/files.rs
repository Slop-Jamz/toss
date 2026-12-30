//! Names, disk space and unfinished downloads.
use std::fs::File;
use std::io::Write;
use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
use std::path::{Path, PathBuf};
use windows::core::HSTRING;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::*;

/// A download that isn't complete yet. Windows deletes the file as soon as its handle closes,
/// so nothing is left behind when a download is cancelled, or the app is closed or crashes.
pub struct Part { file: Option<File>, path: PathBuf, size: u64, pub got: u64 }

impl Part {
    pub fn create(dir: &Path, name: &str, size: u64) -> Result<Part, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("Can't use the save folder ({e})"))?;
        if free_space(dir).is_some_and(|f| f < size) { return Err(format!("Not enough disk space: this needs {}.", fmt_size(size))); }
        for n in 1..1000 {
            let path = dir.join(format!("{name}.{n}.toss-part"));
            let opened = File::options().write(true).create_new(true).access_mode(FILE_GENERIC_WRITE.0 | DELETE.0).share_mode(0).open(&path);
            match opened {
                Ok(file) => {
                    delete_on_close(&file, true).map_err(|e| format!("Can't save there ({e})"))?;
                    // Reserve the space now, so the disk can't fill up halfway.
                    file.set_len(size).map_err(|e| format!("Can't make room for this file ({e})"))?;
                    return Ok(Part { file: Some(file), path, size, got: 0 });
                }
                Err(_) if path.exists() => continue,
                // A file waiting to be deleted reports "access denied" for a moment.
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && n < 5 => continue,
                Err(e) => return Err(format!("Can't save there ({e})")),
            }
        }
        Err("Can't save there".into())
    }

    pub fn write(&mut self, data: &[u8]) -> Result<(), String> {
        if self.got + data.len() as u64 > self.size { return Err("More data arrived than expected.".into()); }
        self.file.as_mut().unwrap().write_all(data).map_err(|e| format!("Couldn't write to disk ({e})"))?;
        self.got += data.len() as u64;
        Ok(())
    }

    /// Keeps the complete file and gives it its real name. Returns where it is.
    pub fn finish(mut self, dir: &Path, name: &str) -> Result<PathBuf, String> {
        if self.got != self.size { return Err("The file arrived incomplete.".into()); }
        let file = self.file.take().unwrap();
        delete_on_close(&file, false).map_err(|e| format!("Couldn't save the file ({e})"))?;
        drop(file);
        let moved = move_new(&self.path, || free_name(dir, name));
        match &moved { Ok(dest) => mark(dest), Err(_) => { let _ = std::fs::remove_file(&self.path); } }
        moved
    }
}

/// Renames without ever replacing something that exists.
pub fn move_new(from: &Path, to: impl Fn() -> PathBuf) -> Result<PathBuf, String> {
    let mut tries = 0;
    loop {
        let dest = to();
        // Without flags this fails if the name was taken in the meantime.
        let moved = unsafe { MoveFileExW(&HSTRING::from(from.as_os_str()), &HSTRING::from(dest.as_os_str()), MOVE_FILE_FLAGS(0)) };
        let Err(e) = moved else { return Ok(dest) };
        tries += 1;
        // Virus scanners like to hold a new file for a moment.
        if tries >= 60 { return Err(format!("Couldn't save it ({})", e.message())); }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Same mark that browsers leave, so Windows checks programs before they run.
pub fn mark(file: &Path) {
    let mut m = file.as_os_str().to_owned();
    m.push(":Zone.Identifier");
    let _ = std::fs::write(PathBuf::from(m), "[ZoneTransfer]\r\nZoneId=3\r\n");
}

fn delete_on_close(f: &File, yes: bool) -> windows::core::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: yes };
    unsafe { SetFileInformationByHandle(HANDLE(f.as_raw_handle()), FileDispositionInfo, &info as *const _ as *const _, size_of_val(&info) as u32) }
}

pub fn fmt_size(n: u64) -> String {
    let u = ["B", "KB", "MB", "GB", "TB"];
    let (mut f, mut i) = (n as f64, 0);
    while f >= 1000.0 && i < 4 { f /= 1024.0; i += 1; }
    if i == 0 { format!("{n} B") } else if f < 10.0 { format!("{f:.2} {}", u[i]) } else { format!("{f:.1} {}", u[i]) }
}

/// A name from another computer, made safe to use inside a folder on this one.
pub fn safe_name(name: &str, max: usize) -> String {
    let n: String = name.chars().map(|c| if r#"<>:"/\|?*"#.contains(c) || c.is_control() { '_' } else { c }).collect();
    let n = n.trim_start();
    // Shorten long names in the middle, so they keep their extension.
    let n = if n.chars().count() > max {
        let ext: String = Path::new(n).extension().map(|e| format!(".{}", e.to_string_lossy())).filter(|e| e.chars().count() < 20).unwrap_or_default();
        n.chars().take(max - ext.chars().count()).collect::<String>() + &ext
    } else { n.to_string() };
    let n = n.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    // Windows treats these as devices, with any extension.
    let stem = n.split('.').next().unwrap_or("").trim_end().to_uppercase();
    let device = ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"].contains(&stem.as_str())
        || (stem.chars().count() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.ends_with(|c: char| c.is_numeric()));
    if n.is_empty() { "file".into() } else if device { format!("_{n}") } else { n.into() }
}

pub fn free_name(dir: &Path, name: &str) -> PathBuf {
    let p = Path::new(name);
    let stem = p.file_stem().unwrap_or_default().to_string_lossy();
    let ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    (0..).map(|i| dir.join(if i == 0 { name.to_string() } else { format!("{stem} ({i}){ext}") })).find(|p| !p.exists()).unwrap()
}

pub fn free_space(dir: &Path) -> Option<u64> {
    let mut free = 0u64;
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(dir.as_os_str()), Some(&mut free), None, None) }.ok()?;
    Some(free)
}

/// The user's Downloads folder, wherever they moved it.
pub fn downloads_dir() -> PathBuf {
    use windows::Win32::{System::Com::CoTaskMemFree, UI::Shell::{FOLDERID_Downloads, KF_FLAG_DEFAULT, SHGetKnownFolderPath}};
    unsafe {
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None) {
            let s = p.to_string();
            CoTaskMemFree(Some(p.0 as _));
            if let Ok(s) = s { return s.into(); }
        }
    }
    std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join("Downloads")).unwrap_or_else(std::env::temp_dir)
}
