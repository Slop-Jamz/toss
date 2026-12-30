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
        "--selftest" => { let ok = selftest(&rt); println!("{}", if ok { "ALL PASSED" } else { "FAILED" }); !ok as i32 }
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
    let bad = s.add(vec![write("big ünï (1).bin", &data), write("empty.txt", b""), write("small.exe", b"hello"), write("changed.bin", b"before"), dir.clone()]);
    check("a folder is refused", bad.len() == 1);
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
