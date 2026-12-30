//! `--selftest` moves files between two copies of the engine over the real network.
//! `--send CODE file…` and `--get CODE folder` run one side without a window, for tests between processes.
use crate::net::{new_code, Link, Receiver, Repaint, Sender, Step};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn wait(secs: u64, mut done: impl FnMut() -> bool) -> bool {
    let t = Instant::now();
    while t.elapsed().as_secs() < secs { if done() { return true; } std::thread::sleep(Duration::from_millis(20)); }
    false
}
fn runtime() -> tokio::runtime::Runtime { tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(4).build().unwrap() }
fn quiet() -> Repaint { Arc::new(|| {}) }

pub fn run(args: &[String]) -> i32 {
    let rt = runtime();
    match args[1].as_str() {
        "--send" => {
            let s = Sender::start(rt.handle(), args[2].clone(), quiet());
            for e in s.add(args[3..].iter().map(PathBuf::from).collect()) { println!("{e}"); }
            loop { std::thread::sleep(Duration::from_secs(1)); }
        }
        "--get" => {
            crate::folder::clean_up(args[3].as_ref());
            let r = Receiver::start(rt.handle(), args[2].clone(), args[3].clone().into(), quiet());
            let t = Instant::now();
            let mut last = Link::Looking;
            loop {
                std::thread::sleep(Duration::from_millis(250));
                r.get_all();
                let st = r.st.lock().unwrap();
                if st.link != last { last = st.link; println!("{:.1}s {:?} direct={:?}", t.elapsed().as_secs_f32(), st.link, st.direct); }
                for i in &st.items { if i.step == Step::Active { println!("{:.1}s {} MB, {:.0} MB/s direct={:?}", t.elapsed().as_secs_f32(), i.got >> 20, i.meter.rate / 1e6, st.direct); } if let Some(n) = &i.note { println!("note: {n}"); } }
                if !st.items.is_empty() && st.items.iter().all(|i| matches!(i.step, Step::Saved(_))) { println!("{:.1}s all saved", t.elapsed().as_secs_f32()); break; }
            }
            let _ = rt.block_on(r.close());
            0
        }
        "--selftest" => { let ok = selftest(&rt) & foldertest(&rt); println!("{}", if ok { "ALL PASSED" } else { "FAILED" }); !ok as i32 }
        a => { println!("unknown option {a}"); 2 }
    }
}

fn selftest(rt: &tokio::runtime::Runtime) -> bool {
    let dir = std::env::temp_dir().join(format!("toss-selftest-{}", std::process::id()));
    let (from, to) = (dir.join("from"), dir.join("to"));
    std::fs::create_dir_all(&from).unwrap();
    let mut data = vec![0u8; 40 << 20];
    getrandom::fill(&mut data).unwrap();
    let write = |n: &str, d: &[u8]| { let p = from.join(n); std::fs::write(&p, d).unwrap(); p };
    let mut ok = true;
    let mut check = |what: &str, good: bool| { println!("{} {what}", if good { "ok  " } else { "FAIL" }); ok &= good; };

    let s = Sender::start(rt.handle(), new_code(), quiet());
    let bad = s.add(vec![write("big ünï (1).bin", &data), write("empty.txt", b""), write("small.exe", b"hello"), write("changed.bin", b"before"), dir.join("nothing here")]);
    check("a missing file is refused", bad.len() == 1);
    check("sender goes live", wait(30, || s.st.lock().unwrap().live));
    let r = Receiver::start(rt.handle(), s.code.clone(), to.clone(), quiet());
    check("friend connects", wait(30, || r.st.lock().unwrap().link == Link::Connected));
    check("file list arrives", r.st.lock().unwrap().items.len() == 4);
    let step = |id: u64| r.st.lock().unwrap().items.iter().find(|i| i.id == id).map(|i| i.step.clone());
    let note = |id: u64| r.st.lock().unwrap().items.iter().find(|i| i.id == id).and_then(|i| i.note.clone());
    let saved = |id: u64| matches!(step(id), Some(Step::Saved(_)));
    let names = || { let mut v: Vec<String> = std::fs::read_dir(&to).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect()).unwrap_or_default(); v.sort(); v };

    r.get(1);
    wait(20, || r.st.lock().unwrap().items[0].got > 0);
    r.cancel(1);
    check("cancel leaves nothing behind", wait(5, || names().is_empty()) && step(1) == Some(Step::Idle));
    write("changed.bin", b"after, longer");
    r.get_all();
    check("three files are saved", wait(60, || saved(1) && saved(2) && saved(3)));
    check("contents are identical", std::fs::read(to.join("big ünï (1).bin")).is_ok_and(|d| d == data) && std::fs::read(to.join("empty.txt")).is_ok_and(|d| d.is_empty()));
    check("a changed file is refused with a reason", wait(5, || note(4).is_some_and(|n| n.contains("changed"))));
    check("sender sees what arrived", wait(5, || s.st.lock().unwrap().friends.first().is_some_and(|f| f.saved.len() == 3)));
    check("programs are marked for Windows' check", std::fs::read_to_string(to.join("small.exe:Zone.Identifier")).is_ok_and(|t| t.contains("ZoneId=3")));
    s.remove(4);
    check("a removed file disappears", wait(5, || step(4).is_none()));
    s.add(vec![{ let d = from.join("again"); std::fs::create_dir_all(&d).unwrap(); let p = d.join("small.exe"); std::fs::write(&p, b"other").unwrap(); p }]);
    check("a file added later appears", wait(5, || step(5).is_some()));
    r.get(5);
    check("same name doesn't overwrite", wait(10, || saved(5)) && names().contains(&"small (1).exe".to_string()) && std::fs::read(to.join("small.exe")).is_ok_and(|d| d == b"hello"));
    check("no temporary files remain", !names().iter().any(|n| n.ends_with(".toss-part")));
    let wrong = Receiver::start(rt.handle(), new_code(), to.clone(), quiet());
    check("a wrong code finds nobody", wait(45, || wrong.st.lock().unwrap().link == Link::NotFound) && wrong.st.lock().unwrap().items.is_empty());
    rt.block_on(async { let _ = tokio::join!(s.close(), wrong.close()); });
    check("friend notices that the sender left", wait(12, || matches!(r.st.lock().unwrap().link, Link::Lost | Link::Offline)));
    let _ = rt.block_on(r.close());
    let _ = std::fs::remove_dir_all(&dir); // this run's own folder
    ok
}

fn foldertest(rt: &tokio::runtime::Runtime) -> bool {
    use std::fs::{create_dir_all, read, write};
    let dir = std::env::temp_dir().join(format!("toss-foldertest-{}", std::process::id()));
    let (from, to) = (dir.join("Holiday photos"), dir.join("to"));
    let mut data = vec![0u8; 60 << 20];
    getrandom::fill(&mut data).unwrap();
    for d in ["leer/noch leer", "a/b/c", "viele"] { create_dir_all(from.join(d)).unwrap(); }
    for (n, d) in [("big.bin", &data[..]), ("a/b/c/ünï 日本.txt", b"deep"), ("a/empty", b""), ("a/run.exe", b"program"), ("a/edited.txt", b"before"), ("a/gone.txt", b"x"), ("a/file.lnk", &[0u8; 80])] { write(from.join(n), d).unwrap(); }
    for i in 0..2000 { write(from.join(format!("viele/{i}.txt")), i.to_string()).unwrap(); }
    // Shortcuts to folders: a link file and a junction.
    let mut lnk = [0u8; 80];
    (lnk[0], lnk[0x18]) = (0x4c, 0x10);
    write(from.join("private.lnk"), lnk).unwrap();
    create_dir_all(dir.join("private")).unwrap();
    write(dir.join("private/secret.txt"), "secret").unwrap();
    let junction = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(from.join("junction")).arg(dir.join("private")).output().is_ok_and(|o| o.status.success());
    let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_500_000_000);
    std::fs::File::options().write(true).open(from.join("a/run.exe")).unwrap().set_modified(old).unwrap();

    let mut ok = true;
    let mut check = |what: &str, good: bool| { println!("{} {what}", if good { "ok  " } else { "FAIL" }); ok &= good; };
    check("a junction was made", junction);
    let s = Sender::start(rt.handle(), new_code(), quiet());
    s.add(vec![from.clone()]);
    check("folder is listed", wait(20, || s.st.lock().unwrap().files.len() == 1));
    let count = s.st.lock().unwrap().files[0].folder.as_ref().map(|f| f.sources.len());
    check("links to folders are left out", count == Some(2007));
    wait(30, || s.st.lock().unwrap().live);
    write(from.join("a/edited.txt"), "after").unwrap();
    std::fs::remove_file(from.join("a/gone.txt")).unwrap();
    write(from.join("new.txt"), "new").unwrap();
    let r = Receiver::start(rt.handle(), s.code.clone(), to.clone(), quiet());
    check("folder arrives in the list", wait(40, || r.st.lock().unwrap().items.first().is_some_and(|i| i.folder == Some(2007))));
    let item = || r.st.lock().unwrap().items[0].clone();
    let names = || std::fs::read_dir(&to).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect::<Vec<_>>()).unwrap_or_default();
    r.get(1);
    wait(20, || item().got > 0);
    r.cancel(1);
    check("cancelled folder leaves nothing behind", wait(10, || names().is_empty()) && item().step == Step::Idle);
    create_dir_all(to.join("Holiday photos")).unwrap();
    let t = Instant::now();
    r.get(1);
    check("folder is saved", wait(60, || matches!(item().step, Step::Saved(_))));
    println!("     2007 files, 60 MB in {:.1} s", t.elapsed().as_secs_f32());
    let got = to.join("Holiday photos (1)");
    check("an existing folder is left alone", item().step == Step::Saved(got.clone()) && names().len() == 2 && std::fs::read_dir(to.join("Holiday photos")).unwrap().count() == 0);
    check("contents are identical", read(got.join("big.bin")).is_ok_and(|d| d == data) && read(got.join("a/b/c/ünï 日本.txt")).is_ok_and(|d| d == b"deep") && read(got.join("a/empty")).is_ok_and(|d| d.is_empty())
        && (0..2000).all(|i| std::fs::read_to_string(got.join(format!("viele/{i}.txt"))).is_ok_and(|t| t == i.to_string())));
    check("empty subfolders are kept", got.join("leer/noch leer").is_dir());
    let mut skipped = item().skipped;
    skipped.sort();
    check("edited and deleted files are named", skipped == ["a/edited.txt", "a/gone.txt"] && !got.join("a/edited.txt").exists() && !got.join("a/gone.txt").exists());
    check("new files and links aren't sent", !got.join("new.txt").exists() && !got.join("junction").exists() && !got.join("private.lnk").exists() && got.join("a/file.lnk").exists());
    check("file dates and the Windows mark are kept", std::fs::metadata(got.join("a/run.exe")).and_then(|m| m.modified()).is_ok_and(|t| t == old) && std::fs::read_to_string(got.join("a/run.exe:Zone.Identifier")).is_ok_and(|t| t.contains("ZoneId=3")));
    check("sender sees that it arrived", wait(5, || s.st.lock().unwrap().friends.first().is_some_and(|f| f.saved.contains(&1))));
    rt.block_on(async { let _ = tokio::join!(s.close(), r.close()); });
    let _ = std::fs::remove_dir(from.join("junction")); // only the link
    let _ = std::fs::remove_dir_all(&dir); // this run's own folder
    ok
}
