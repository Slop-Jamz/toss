//! Connections and transfers. Both sides turn the code into the same key: it is how the
//! friend's app finds the sender, and how it proves that it was given the code.
//!
//! The receiver opens one control stream (JSON lines) and one stream per file.
use crate::files::{safe_name, Part};
use crate::folder::{self, Folder, FolderPart, List};
use anyhow::{anyhow, bail, Result};
use iroh::endpoint::{presets, Connection, QuicTransportConfig, RecvStream, SendStream, VarInt};
use iroh::{Endpoint, SecretKey};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{watch, Notify};
use tokio::task::block_in_place;
use tokio::time::{sleep, timeout};

const ALPN: &[u8] = b"toss/1";
const BLOCK: usize = 1 << 20;
const BYE: VarInt = VarInt::from_u32(0);
/// Ends a file inside a folder: complete, or left out.
const END: u32 = 0;
const SKIP: u32 = u32::MAX;
const REFUSED: VarInt = VarInt::from_u32(1);
const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789"; // no I, L, O, 0, 1

pub type Repaint = Arc<dyn Fn() + Send + Sync>;

// ---------------------------------------------------------------- code and keys

pub fn new_code() -> String {
    let mut s = String::new();
    while s.len() < 11 {
        let mut b = [0u8; 1];
        getrandom::fill(&mut b).expect("random numbers");
        if b[0] < 248 { s.push(ALPHABET[b[0] as usize % ALPHABET.len()] as char); }
        if s.len() == 5 { s.push('-'); }
    }
    s
}

/// The code without dashes and spaces, or None if it can't be one.
pub fn clean_code(s: &str) -> Option<String> {
    let s: String = s.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_uppercase();
    (s.len() == 10 && s.bytes().all(|b| ALPHABET.contains(&b))).then_some(s)
}

/// The sender's key, and the proof that a receiver knows the code. Slow on purpose:
/// it makes trying codes one after another hopeless.
fn keys(code: &str) -> (SecretKey, [u8; 32]) {
    use argon2::{Algorithm, Argon2, Params, Version};
    let mut out = [0u8; 64];
    let code = clean_code(code).unwrap_or_default();
    Argon2::new(Algorithm::Argon2id, Version::V0x13, Params::new(64 << 10, 3, 1, Some(64)).unwrap())
        .hash_password_into(code.as_bytes(), b"toss native v1", &mut out).expect("key from code");
    (SecretKey::from_bytes(out[..32].try_into().unwrap()), out[32..].try_into().unwrap())
}

fn transport() -> QuicTransportConfig {
    let v = |n: u32| VarInt::from_u32(n);
    QuicTransportConfig::builder()
        // Enough data on its way for fast connections over long distances.
        .stream_receive_window(v(32 << 20)).receive_window(v(64 << 20)).send_window(32 << 20)
        .max_idle_timeout(Some(Duration::from_secs(15).try_into().unwrap()))
        .build()
}

// --------------------------------------------------------------------- messages

#[derive(Serialize, Deserialize)]
struct Hello { proof: [u8; 32], who: u64 }
#[derive(Serialize, Deserialize, Clone)]
struct Entry { id: u64, name: String, size: u64, /// Number of files, if it is a folder. Since 0.2.0.
    #[serde(default, skip_serializing_if = "Option::is_none")] folder: Option<usize> }
/// What the receiver reports: progress, or a file that is saved.
#[derive(Serialize, Deserialize)]
enum Note { At { id: u64, got: u64 }, Saved { id: u64 }, Stopped }
#[derive(Serialize, Deserialize)]
struct Get { id: u64, from: u64, #[serde(default)] want: Want }
/// Since 0.2.0; older versions only ask for files.
#[derive(Serialize, Deserialize, Default, PartialEq)]
enum Want { #[default] File, List, Folder { at: usize } }

async fn put(s: &mut SendStream, m: &impl Serialize) -> Result<()> {
    let data = serde_json::to_vec(m)?;
    s.write_all(&(data.len() as u32).to_le_bytes()).await?;
    s.write_all(&data).await?;
    Ok(())
}
async fn take<T: DeserializeOwned>(r: &mut RecvStream, max: usize) -> Result<T> {
    let mut len = [0u8; 4];
    r.read_exact(&mut len).await?;
    let len = u32::from_le_bytes(len) as usize;
    if len > max { bail!("message too long"); }
    let mut data = vec![0; len];
    r.read_exact(&mut data).await?;
    Ok(serde_json::from_slice(&data)?)
}

/// Smoothed speed in bytes per second.
#[derive(Clone)]
pub struct Meter { at: Instant, n: u64, pub rate: f64 }
impl Meter {
    fn new(n: u64) -> Meter { Meter { at: Instant::now(), n, rate: 0.0 } }
    fn add(&mut self, n: u64) {
        let t = self.at.elapsed().as_secs_f64();
        if t < 0.5 { return; }
        let r = n.saturating_sub(self.n) as f64 / t;
        self.rate = if self.rate == 0.0 { r } else { self.rate * 0.6 + r * 0.4 };
        (self.at, self.n) = (Instant::now(), n);
    }
}

/// Some(true) = straight to the other computer, Some(false) = through a relay.
fn is_direct(c: &Connection) -> Option<bool> { c.paths().iter().find(|p| p.is_selected()).map(|p| p.is_ip()) }

// ---------------------------------------------------------------------- sending

#[derive(Clone)]
pub struct Offer { pub id: u64, pub name: String, pub size: u64, path: PathBuf, time: Option<SystemTime>, pub folder: Option<Arc<Folder>> }

pub struct Friend {
    who: u64, visit: u64,
    pub num: usize, pub online: bool, pub direct: Option<bool>,
    /// The file on its way: id and bytes that have arrived.
    pub now: Option<(u64, u64)>,
    pub meter: Meter, pub saved: HashSet<u64>,
}

#[derive(Default)]
pub struct SendState { pub live: bool, pub error: Option<String>, pub files: Vec<Offer>, pub friends: Vec<Friend>, next: u64,
    /// Folders whose contents are being listed.
    pub reading: Vec<PathBuf>, pub problems: Vec<String> }

pub struct Sender {
    pub code: String, pub st: Arc<Mutex<SendState>>,
    changed: watch::Sender<()>, quit: Arc<Notify>, task: tokio::task::JoinHandle<()>, repaint: Repaint,
}

impl Sender {
    pub fn start(rt: &tokio::runtime::Handle, code: String, repaint: Repaint) -> Sender {
        let st = Arc::new(Mutex::new(SendState::default()));
        let (changed, _) = watch::channel(());
        let quit = Arc::new(Notify::new());
        let task = rt.spawn(host(code.clone(), st.clone(), changed.clone(), quit.clone(), repaint.clone()));
        Sender { code, st, changed, quit, task, repaint }
    }

    /// Returns why files couldn't be added.
    pub fn add(&self, paths: Vec<PathBuf>) -> Vec<String> {
        let mut bad = Vec::new();
        let mut st = self.st.lock().unwrap();
        for path in paths {
            let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| format!("Drive {}", path.display().to_string().trim_end_matches([':', '\\'])));
            match std::fs::metadata(&path) {
                Ok(_) if st.files.iter().any(|f| f.path == path) || st.reading.contains(&path) => {}
                Ok(m) if m.is_dir() => { st.reading.push(path.clone()); self.add_folder(path, name); }
                Ok(m) => { st.next += 1; let id = st.next; st.files.push(Offer { id, name, size: m.len(), time: m.modified().ok(), path, folder: None }); }
                Err(e) => bad.push(format!("“{name}” can't be read ({e}).")),
            }
        }
        drop(st);
        self.changed.send_replace(());
        bad
    }
    /// Lists what is in the folder in the background, which can take a while.
    fn add_folder(&self, path: PathBuf, name: String) {
        let (st, changed, repaint) = (self.st.clone(), self.changed.clone(), self.repaint.clone());
        std::thread::spawn(move || {
            let found = folder::scan(&path);
            {
                let mut st = st.lock().unwrap();
                st.reading.retain(|p| *p != path);
                match found {
                    Ok(f) => {
                        if f.unreadable > 0 { st.problems.push(format!("{} items in “{name}” can't be read and won't be sent.", f.unreadable)); }
                        st.next += 1;
                        let id = st.next;
                        st.files.push(Offer { id, name, size: f.size, path, time: None, folder: Some(Arc::new(f)) });
                    }
                    Err(e) => st.problems.push(format!("“{name}” can't be read ({e}).")),
                }
            }
            changed.send_replace(());
            repaint();
        });
    }
    pub fn remove(&self, id: u64) {
        self.st.lock().unwrap().files.retain(|f| f.id != id);
        self.changed.send_replace(());
    }
    pub fn busy(&self) -> bool { self.st.lock().unwrap().friends.iter().any(|f| f.online && f.now.is_some()) }
    /// Tells friends that this side is gone.
    pub fn close(self) -> tokio::task::JoinHandle<()> { self.quit.notify_one(); self.task }
}

async fn host(code: String, st: Arc<Mutex<SendState>>, changed: watch::Sender<()>, quit: Arc<Notify>, repaint: Repaint) {
    let (key, proof) = block_in_place(|| keys(&code));
    let ep = loop {
        match Endpoint::builder(presets::N0).secret_key(key.clone()).alpns(vec![ALPN.to_vec()]).transport_config(transport()).bind().await {
            Ok(e) => break e,
            Err(e) => { st.lock().unwrap().error = Some(format!("Can't use the network ({e}). Trying again.")); repaint(); }
        }
        tokio::select! { _ = sleep(Duration::from_secs(3)) => {} _ = quit.notified() => return }
    };
    let watch_online = async {
        if timeout(Duration::from_secs(12), ep.online()).await.is_err() {
            st.lock().unwrap().error = Some("Can't reach the internet yet. Still trying.".into());
            repaint();
            ep.online().await;
        }
        { let mut s = st.lock().unwrap(); s.live = true; s.error = None; }
        repaint();
        std::future::pending::<()>().await
    };
    let accept = async {
        while let Some(incoming) = ep.accept().await {
            let (st, changed, repaint) = (st.clone(), changed.subscribe(), repaint.clone());
            tokio::spawn(async move {
                let Ok(Ok(conn)) = timeout(Duration::from_secs(20), incoming).await else { return };
                let _ = friend(&conn, &proof, &st, changed, &repaint).await;
                conn.close(BYE, b"");
            });
        }
    };
    tokio::select! { _ = watch_online => {} _ = accept => {} _ = quit.notified() => {} }
    let _ = timeout(Duration::from_secs(3), ep.close()).await;
}

/// One friend's connection, from start to end.
async fn friend(conn: &Connection, proof: &[u8; 32], st: &Arc<Mutex<SendState>>, mut changed: watch::Receiver<()>, repaint: &Repaint) -> Result<()> {
    let ((mut tx, mut rx), hello) = timeout(Duration::from_secs(10), async {
        let mut s = conn.accept_bi().await?;
        let h: Hello = take(&mut s.1, 4096).await?;
        anyhow::Ok((s, h))
    }).await??;
    if hello.proof.iter().zip(proof).fold(0, |d, (a, b)| d | (a ^ b)) != 0 { conn.close(REFUSED, b"wrong code"); bail!("wrong code"); }

    let (who, visit) = (hello.who, conn.stable_id() as u64);
    {
        let mut s = st.lock().unwrap();
        if let Some(f) = s.friends.iter_mut().find(|f| f.who == who) { f.visit = visit; f.online = true; f.now = None; }
        else { let num = s.friends.len() + 1; s.friends.push(Friend { who, visit, num, online: true, direct: None, now: None, meter: Meter::new(0), saved: HashSet::new() }); }
    }
    repaint();
    // A friend who reconnects may briefly have two connections; only the newest counts.
    let me = |f: &mut dyn FnMut(&mut Friend)| { if let Some(x) = st.lock().unwrap().friends.iter_mut().find(|x| x.who == who && x.visit == visit) { f(x) } repaint(); };

    let lists = async {
        loop {
            changed.borrow_and_update();
            let list: Vec<Entry> = st.lock().unwrap().files.iter().map(|f| Entry { id: f.id, name: f.name.clone(), size: f.size, folder: f.folder.as_ref().map(|f| f.sources.len()) }).collect();
            put(&mut tx, &list).await?;
            changed.changed().await?;
        }
        #[allow(unreachable_code)] anyhow::Ok(())
    };
    let notes = async {
        loop {
            match take::<Note>(&mut rx, 4096).await? {
                Note::At { id, got } => me(&mut |f| { if f.now.map(|n| n.0) != Some(id) { f.meter = Meter::new(got); } f.now = Some((id, got)); f.meter.add(got); }),
                Note::Saved { id } => me(&mut |f| { f.saved.insert(id); f.now = None; }),
                Note::Stopped => me(&mut |f| f.now = None),
            }
        }
        #[allow(unreachable_code)] anyhow::Ok(())
    };
    let serve = async {
        loop {
            let (tx, rx) = conn.accept_bi().await?;
            let st = st.clone();
            tokio::spawn(async move { let _ = send_file(tx, rx, &st).await; });
        }
        #[allow(unreachable_code)] anyhow::Ok(())
    };
    let path = async { loop { let d = is_direct(conn); me(&mut |f| f.direct = d); sleep(Duration::from_secs(1)).await; } };
    let r = tokio::select! { r = lists => r, r = notes => r, r = serve => r, _ = conn.closed() => Ok(()), _ = path => Ok(()) };
    me(&mut |f| { f.online = false; f.now = None; });
    r
}

/// Answers with Ok(()) and the bytes, or with the reason why not.
async fn send_file(mut tx: SendStream, mut rx: RecvStream, st: &Mutex<SendState>) -> Result<()> {
    let get: Get = take(&mut rx, 4096).await?;
    let offer = st.lock().unwrap().files.iter().find(|f| f.id == get.id).cloned();
    if let Some(Offer { folder: Some(f), .. }) = &offer {
        return match get.want {
            Want::List => { put(&mut tx, &Ok::<_, String>(&f.list)).await?; tx.finish()?; let _ = tx.stopped().await; Ok(()) }
            Want::Folder { at } => send_folder(tx, f, at, get.from, || st.lock().unwrap().files.iter().any(|f| f.id == get.id)).await,
            Want::File => { put(&mut tx, &Err::<(), _>("This is a folder. Get the newest version of Toss to download it.")).await?; tx.finish()?; Ok(()) }
        };
    }
    let opened = offer.ok_or("Your friend removed this file.".to_string()).and_then(|o| block_in_place(|| {
        let e = |_| "Your friend's computer can't read this file. It may have been moved or deleted.".to_string();
        let mut f = std::fs::File::open(&o.path).map_err(e)?;
        let m = f.metadata().map_err(e)?;
        if m.len() != o.size || m.modified().ok() != o.time { return Err("This file was changed after your friend added it. Ask them to add it again.".into()); }
        f.seek(std::io::SeekFrom::Start(get.from)).map_err(e)?;
        Ok((f, o.size))
    }));
    let (mut file, size) = match opened {
        Ok(f) => { put(&mut tx, &Ok::<(), String>(())).await?; f }
        Err(e) => { put(&mut tx, &Err::<(), String>(e)).await?; tx.finish()?; return Ok(()); }
    };
    let mut left = size.saturating_sub(get.from);
    let mut buf = vec![0u8; BLOCK];
    while left > 0 {
        let want = left.min(BLOCK as u64) as usize;
        block_in_place(|| file.read_exact(&mut buf[..want]))?; // on failure the stream is cut off, and the friend asks again
        if !st.lock().unwrap().files.iter().any(|f| f.id == get.id) { bail!("removed"); }
        tx.write_all(&buf[..want]).await?;
        left -= want as u64;
    }
    tx.finish()?;
    let _ = tx.stopped().await;
    Ok(())
}

/// All files from number `at` on, the first one from byte `from`. Each is a row of blocks with their
/// length in front, then END, or SKIP if it can't be read or isn't what it was when it was added.
async fn send_folder(mut tx: SendStream, f: &Folder, at: usize, mut from: u64, still: impl Fn() -> bool) -> Result<()> {
    let mut buf = vec![0u8; BLOCK];
    for s in f.sources.iter().skip(at) {
        let same = |file: &std::fs::File| file.metadata().is_ok_and(|m| m.len() == s.size && m.modified().ok() == s.time);
        let mut file = block_in_place(|| {
            let mut file = std::fs::File::open(&s.path).ok().filter(&same)?;
            file.seek(std::io::SeekFrom::Start(from)).ok()?;
            Some(file)
        });
        let mut left = s.size.saturating_sub(from);
        from = 0;
        while left > 0 && let Some(r) = &mut file {
            if !still() { bail!("removed"); }
            let n = left.min(BLOCK as u64) as usize;
            if block_in_place(|| r.read_exact(&mut buf[..n])).is_err() { file = None; break; }
            tx.write_all(&(n as u32).to_le_bytes()).await?;
            tx.write_all(&buf[..n]).await?;
            left -= n as u64;
        }
        if !still() { bail!("removed"); }
        let end = if file.as_ref().is_some_and(&same) { END } else { SKIP };
        tx.write_all(&end.to_le_bytes()).await?;
    }
    tx.finish()?;
    let _ = tx.stopped().await;
    Ok(())
}

// -------------------------------------------------------------------- receiving

#[derive(Clone, PartialEq, Debug)]
pub enum Step { Idle, Queued, Active, Saved(PathBuf) }

#[derive(Clone)]
pub struct Item { pub id: u64, pub name: String, pub size: u64, pub folder: Option<usize>, /// Files of a saved folder that are missing.
    pub skipped: Vec<String>, pub step: Step, pub got: u64, pub note: Option<String>, pub meter: Meter }

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Link { Looking, NotFound, Connected, Lost, Offline, NoInternet }

pub struct RecvState { pub link: Link, pub direct: Option<bool>, pub items: Vec<Item>, pub dir: PathBuf, /// Download everything at once (demo only).
    pub auto: bool }

pub struct Receiver { pub st: Arc<Mutex<RecvState>>, wake: Arc<Notify>, quit: Arc<Notify>, task: tokio::task::JoinHandle<()> }

impl Receiver {
    pub fn start(rt: &tokio::runtime::Handle, code: String, dir: PathBuf, repaint: Repaint) -> Receiver {
        let st = Arc::new(Mutex::new(RecvState { link: Link::Looking, direct: None, items: vec![], dir, auto: false }));
        let (wake, quit) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let task = rt.spawn(guest(code, st.clone(), wake.clone(), quit.clone(), repaint));
        Receiver { st, wake, quit, task }
    }
    pub fn get(&self, id: u64) { self.set(id, |i| if i.step == Step::Idle { i.step = Step::Queued; i.note = None; i.got = 0; }); }
    pub fn get_all(&self) {
        for i in &mut self.st.lock().unwrap().items { if i.step == Step::Idle { i.step = Step::Queued; i.note = None; i.got = 0; } }
        self.wake.notify_one();
    }
    pub fn cancel(&self, id: u64) { self.set(id, |i| if matches!(i.step, Step::Queued | Step::Active) { i.step = Step::Idle; i.got = 0; }); }
    fn set(&self, id: u64, f: impl Fn(&mut Item)) {
        if let Some(i) = self.st.lock().unwrap().items.iter_mut().find(|i| i.id == id) { f(i); }
        self.wake.notify_one();
    }
    pub fn busy(&self) -> bool { self.st.lock().unwrap().items.iter().any(|i| matches!(i.step, Step::Queued | Step::Active)) }
    pub fn close(self) -> tokio::task::JoinHandle<()> { self.quit.notify_one(); self.task }
}

async fn guest(code: String, st: Arc<Mutex<RecvState>>, wake: Arc<Notify>, quit: Arc<Notify>, repaint: Repaint) {
    let (key, proof) = block_in_place(|| keys(&code));
    let host = key.public();
    let mut who = [0u8; 8];
    getrandom::fill(&mut who).expect("random numbers");
    let show = |l: Link| { st.lock().unwrap().link = l; repaint(); };
    let ep = loop {
        match Endpoint::builder(presets::N0).transport_config(transport()).bind().await { Ok(e) => break e, Err(_) => show(Link::NoInternet) }
        tokio::select! { _ = sleep(Duration::from_secs(3)) => {} _ = quit.notified() => return }
    };
    let run = async {
        let mut parts: Parts = HashMap::new(); // kept while reconnecting
        let (mut met, mut tries) = (false, 0);
        loop {
            if let Ok(Ok(conn)) = timeout(Duration::from_secs(20), ep.connect(host, ALPN)).await {
                let hello = Hello { proof, who: u64::from_le_bytes(who) };
                let _ = visit(&conn, hello, &st, &wake, &mut parts, &repaint, &mut met).await;
                conn.close(BYE, b"");
                st.lock().unwrap().direct = None;
                if met { tries = 0; show(Link::Lost); }
            }
            tries += 1;
            if tries > 1 || !met {
                let online = timeout(Duration::from_secs(5), ep.online()).await.is_ok();
                show(if !online { Link::NoInternet } else if met { Link::Offline } else { Link::NotFound });
            }
            sleep(Duration::from_secs(tries.min(5))).await;
        }
    };
    tokio::select! { _ = run => {} _ = quit.notified() => {} } // dropping `run` deletes unfinished files
    let _ = timeout(Duration::from_secs(3), ep.close()).await;
}

async fn visit(conn: &Connection, hello: Hello, st: &Arc<Mutex<RecvState>>, wake: &Notify, parts: &mut Parts, repaint: &Repaint, met: &mut bool) -> Result<()> {
    let (mut tx, mut rx) = conn.open_bi().await?;
    put(&mut tx, &hello).await?;
    let first: Vec<Entry> = timeout(Duration::from_secs(15), take(&mut rx, 16 << 20)).await??;
    *met = true;
    { let mut s = st.lock().unwrap(); s.link = Link::Connected; merge(&mut s.items, first); if s.auto { for i in &mut s.items { if i.step == Step::Idle { i.step = Step::Queued; } } } }
    repaint();
    let lists = async {
        loop {
            let l: Vec<Entry> = take(&mut rx, 16 << 20).await?;
            merge(&mut st.lock().unwrap().items, l);
            wake.notify_one();
            repaint();
        }
        #[allow(unreachable_code)] anyhow::Ok(())
    };
    let work = async {
        loop {
            let cancelled: Vec<u64> = { let s = st.lock().unwrap(); parts.keys().copied().filter(|id| !s.items.iter().any(|i| i.id == *id && i.step == Step::Active)).collect() };
            for id in cancelled { let part = parts.remove(&id); block_in_place(|| drop(part)); } // deletes what there was
            let job = {
                let mut s = st.lock().unwrap();
                let dir = s.dir.clone();
                let i = s.items.iter().position(|i| i.step == Step::Active).or_else(|| s.items.iter().position(|i| i.step == Step::Queued));
                i.map(|i| { let i = &mut s.items[i]; i.step = Step::Active; (i.id, safe_name(&i.name, 150), i.size, i.folder.is_some(), dir) })
            };
            repaint();
            let Some((id, name, size, folder, dir)) = job else { wake.notified().await; continue };
            let set = |step: Step, note: Option<String>| if let Some(i) = st.lock().unwrap().items.iter_mut().find(|i| i.id == id && i.step == Step::Active) { i.step = step; i.note = note; };
            if !parts.contains_key(&id) {
                let made = if folder {
                    match fetch_list(conn, id).await? { Ok(l) => block_in_place(|| FolderPart::create(&dir, &name, size, l)).map(Kept::Folder), Err(e) => Err(e) }
                } else { block_in_place(|| Part::create(&dir, &name, size)).map(Kept::File) };
                match made { Ok(p) => { parts.insert(id, (p, dir)); } Err(e) => { set(Step::Idle, Some(e)); continue; } }
            }
            let part = &mut parts.get_mut(&id).unwrap().0;
            let got = match part {
                Kept::File(p) => fetch(conn, &mut tx, id, p, st, wake, repaint).await?,
                Kept::Folder(p) => fetch_folder(conn, &mut tx, id, p, st, wake, repaint).await?,
            };
            // It may have been cancelled during the last block.
            let active = st.lock().unwrap().items.iter().any(|i| i.id == id && i.step == Step::Active);
            match got {
                Got::All if active => {
                    let (p, dir) = parts.remove(&id).unwrap();
                    let end = block_in_place(|| match p { Kept::File(p) => p.finish(&dir, &name).map(|p| (p, vec![])), Kept::Folder(p) => p.finish(&dir, &name) });
                    match end {
                        Ok((path, skipped)) => { if let Some(i) = st.lock().unwrap().items.iter_mut().find(|i| i.id == id) { i.skipped = skipped; } set(Step::Saved(path), None); put(&mut tx, &Note::Saved { id }).await?; }
                        Err(e) => { set(Step::Idle, Some(e)); put(&mut tx, &Note::Stopped).await?; }
                    }
                }
                Got::All | Got::Cancelled => put(&mut tx, &Note::Stopped).await?,
                Got::Failed(e) => { set(Step::Idle, Some(e)); put(&mut tx, &Note::Stopped).await?; }
            }
        }
        #[allow(unreachable_code)] anyhow::Ok(())
    };
    let path = async { loop { let d = is_direct(conn); st.lock().unwrap().direct = d; repaint(); sleep(Duration::from_secs(1)).await; } };
    tokio::select! { r = lists => r, r = work => r, _ = path => Ok(()), e = conn.closed() => Err(anyhow!(e)) }
}

/// Unfinished downloads and the folder each is being saved in, which stays the same until it is done.
type Parts = HashMap<u64, (Kept, PathBuf)>;
enum Kept { File(Part), Folder(FolderPart) }

async fn fetch_list(conn: &Connection, id: u64) -> Result<std::result::Result<List, String>> {
    let (mut tx, mut rx) = conn.open_bi().await?;
    put(&mut tx, &Get { id, from: 0, want: Want::List }).await?;
    tx.finish()?;
    take(&mut rx, 256 << 20).await
}

async fn fetch_folder(conn: &Connection, notes: &mut SendStream, id: u64, part: &mut FolderPart, st: &Mutex<RecvState>, wake: &Notify, repaint: &Repaint) -> Result<Got> {
    let (mut tx, mut rx) = conn.open_bi().await?;
    put(&mut tx, &Get { id, from: part.from, want: Want::Folder { at: part.at } }).await?;
    tx.finish()?;
    let wanted = || st.lock().unwrap().items.iter().any(|i| i.id == id && i.step == Step::Active);
    let show = |got: u64, first: bool| if let Some(i) = st.lock().unwrap().items.iter_mut().find(|i| i.id == id) { i.got = got; if first { i.meter = Meter::new(got); } else { i.meter.add(got); } };
    show(part.got(), true);
    put(notes, &Note::At { id, got: part.got() }).await?;
    let end = {
        let receive = async {
            let mut buf = vec![0u8; BLOCK];
            let mut told = Instant::now();
            while !part.complete() {
                // Data that keeps coming would keep `cancelled` below from getting its turn.
                if !wanted() { return Ok(Got::Cancelled); }
                let mut len = [0u8; 4];
                rx.read_exact(&mut len).await?;
                let r = match u32::from_le_bytes(len) {
                    END => block_in_place(|| part.next(true)),
                    SKIP => block_in_place(|| part.next(false)),
                    n if n as usize <= BLOCK => { let b = &mut buf[..n as usize]; rx.read_exact(b).await?; block_in_place(|| part.write(b)) }
                    _ => Err("Something else arrived than expected.".into()),
                };
                if let Err(e) = r { return Ok(Got::Failed(e)); }
                if told.elapsed() > Duration::from_millis(200) {
                    told = Instant::now();
                    show(part.got(), false);
                    repaint();
                    put(notes, &Note::At { id, got: part.got() }).await?;
                }
            }
            anyhow::Ok(Got::All)
        };
        let cancelled = async { while wanted() { wake.notified().await; } };
        tokio::select! { r = receive => r, _ = cancelled => Ok(Got::Cancelled) }
    };
    match end {
        Err(e) if conn.close_reason().is_some() => Err(e),
        Err(_) => {
            // Only this folder was cut off. Give a new file list time to say that it was removed.
            sleep(Duration::from_millis(300)).await;
            Ok(if wanted() { Got::Failed("Your friend's computer stopped sending this folder. Try again.".into()) } else { Got::Cancelled })
        }
        Ok(g) => { let _ = rx.stop(BYE); show(part.got(), false); Ok(g) }
    }
}

enum Got { All, Cancelled, Failed(String) }

/// Err means that the connection is gone; the part is kept to continue later.
async fn fetch(conn: &Connection, notes: &mut SendStream, id: u64, part: &mut Part, st: &Mutex<RecvState>, wake: &Notify, repaint: &Repaint) -> Result<Got> {
    let (mut tx, mut rx) = conn.open_bi().await?;
    put(&mut tx, &Get { id, from: part.got, want: Want::File }).await?;
    tx.finish()?;
    let size = {
        let mut s = st.lock().unwrap();
        let Some(i) = s.items.iter_mut().find(|i| i.id == id) else { return Ok(Got::Cancelled) };
        i.got = part.got; i.meter = Meter::new(part.got);
        i.size
    };
    if let Err(e) = take::<std::result::Result<(), String>>(&mut rx, 4096).await? { return Ok(Got::Failed(e)); }
    put(notes, &Note::At { id, got: part.got }).await?;
    let wanted = || st.lock().unwrap().items.iter().any(|i| i.id == id && i.step == Step::Active);
    let mut buf = vec![0u8; BLOCK];
    let (mut n, mut told) = (0, Instant::now());
    loop {
        if !wanted() { let _ = rx.stop(BYE); return Ok(Got::Cancelled); }
        let end = tokio::select! {
            r = rx.read(&mut buf[n..]) => match r {
                Ok(Some(k)) => { n += k; false }
                Ok(None) => true,
                Err(e) => {
                    if conn.close_reason().is_some() { return Err(e.into()); }
                    // Only this file was cut off. Give a new file list time to say that it was removed.
                    sleep(Duration::from_millis(300)).await;
                    return Ok(if wanted() { Got::Failed("Your friend's computer stopped sending this file. Try again.".into()) } else { Got::Cancelled });
                }
            },
            _ = wake.notified() => continue,
        };
        if n == buf.len() || end || part.got + n as u64 >= size {
            if let Err(e) = block_in_place(|| part.write(&buf[..n])) { let _ = rx.stop(BYE); return Ok(Got::Failed(e)); }
            n = 0;
            if let Some(i) = st.lock().unwrap().items.iter_mut().find(|i| i.id == id) { i.got = part.got; i.meter.add(part.got); }
            if told.elapsed() > Duration::from_millis(200) { told = Instant::now(); repaint(); put(notes, &Note::At { id, got: part.got }).await?; }
        }
        if part.got == size { return Ok(Got::All); }
        if end { return Ok(Got::Failed("The file arrived incomplete. Try again.".into())); }
    }
}

fn merge(items: &mut Vec<Item>, list: Vec<Entry>) {
    items.retain(|i| matches!(i.step, Step::Saved(_)) || list.iter().any(|e| e.id == i.id));
    for e in list {
        if !items.iter().any(|i| i.id == e.id) { items.push(Item { id: e.id, name: e.name, size: e.size, folder: e.folder, skipped: vec![], step: Step::Idle, got: 0, note: None, meter: Meter::new(0) }); }
    }
}
