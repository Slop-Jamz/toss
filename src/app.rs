//! The window.
use crate::files::{downloads_dir, fmt_size};
use crate::net::{clean_code, new_code, Link, Meter, Receiver, Repaint, Sender, Step};
use eframe::egui::{self, Align, Color32, FontFamily, FontId, Layout, RichText, Stroke, Ui};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::task::JoinHandle;

const BG: Color32 = Color32::from_rgb(0x12, 0x19, 0x17);
const CARD: Color32 = Color32::from_rgb(0x1b, 0x25, 0x22);
const LINE: Color32 = Color32::from_rgb(0x33, 0x42, 0x3c);
const INK: Color32 = Color32::from_rgb(0xe6, 0xee, 0xea);
const DIM: Color32 = Color32::from_rgb(0x9a, 0xac, 0xa4);
const GO: Color32 = Color32::from_rgb(0x7f, 0xd6, 0xb1);
const GO_INK: Color32 = Color32::from_rgb(0x0c, 0x1f, 0x18);
const LABEL: Color32 = Color32::from_rgb(0xff, 0xc5, 0x3a);
const LABEL_INK: Color32 = Color32::from_rgb(0x1d, 0x16, 0x00);
const BAD: Color32 = Color32::from_rgb(0xff, 0x9a, 0x85);

enum Screen { Home, Send(Sender), Get(Receiver) }
#[derive(Clone, Copy, PartialEq)]
enum Ask { Leave, Close }

pub struct App {
    rt: tokio::runtime::Runtime,
    repaint: Repaint,
    screen: Screen,
    code_in: String,
    /// Shown until the next action.
    problems: Vec<String>,
    save_to: PathBuf,
    ask: Option<Ask>,
    may_close: bool,
    copied: Option<std::time::Instant>,
    awake: bool,
    closing: Vec<JoinHandle<()>>,
}

/// Where the choice of save folder is kept. TOSS_DATA replaces it for tests.
fn setting() -> Option<PathBuf> {
    let dir = std::env::var_os("TOSS_DATA").map(PathBuf::from).or_else(|| std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("Toss")))?;
    Some(dir.join("save-folder.txt"))
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> App {
        style(&cc.egui_ctx);
        let ctx = cc.egui_ctx.clone();
        let saved = setting().and_then(|p| std::fs::read_to_string(p).ok()).map(PathBuf::from).filter(|p| p.is_dir());
        let mut app = App {
            rt: tokio::runtime::Builder::new_multi_thread().enable_all().worker_threads(4).build().expect("tokio"),
            repaint: Arc::new(move || ctx.request_repaint()),
            screen: Screen::Home, code_in: String::new(), problems: vec![], save_to: saved.unwrap_or_else(downloads_dir),
            ask: None, may_close: false, copied: None, awake: false, closing: vec![],
        };
        let dirs = [app.save_to.clone(), downloads_dir()];
        std::thread::spawn(move || for d in dirs { crate::folder::clean_up(&d); });
        // Development aid: TOSS_DEMO=send:CODE|file|file or get:CODE (getall: also downloads) opens straight into a transfer.
        if let Ok(d) = std::env::var("TOSS_DEMO") {
            if let Some(d) = d.strip_prefix("send:") {
                let mut p = d.split('|');
                let s = Sender::start(app.rt.handle(), p.next().unwrap().into(), app.repaint.clone());
                app.problems = s.add(p.map(PathBuf::from).collect());
                app.screen = Screen::Send(s);
            } else if let Some(c) = d.strip_prefix("get:") { app.join(c); }
            else if let Some(c) = d.strip_prefix("getall:") {
                app.join(c);
                if let Screen::Get(r) = &app.screen { r.st.lock().unwrap().auto = true; }
            }
        }
        app
    }

    fn busy(&self) -> bool { match &self.screen { Screen::Home => false, Screen::Send(s) => s.busy(), Screen::Get(r) => r.busy() } }

    fn add(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() || matches!(self.screen, Screen::Get(_)) { return; }
        if let Screen::Send(s) = &self.screen { self.problems = s.add(paths); return; }
        let s = Sender::start(self.rt.handle(), new_code(), self.repaint.clone());
        self.problems = s.add(paths);
        if { let st = s.st.lock().unwrap(); st.files.is_empty() && st.reading.is_empty() } { self.closing.push(s.close()); } else { self.screen = Screen::Send(s); }
    }
    fn pick(&mut self) { if let Some(p) = rfd::FileDialog::new().set_title("Choose files to send").pick_files() { self.add(p); } }

    fn pick_folder(&mut self) { if let Some(p) = rfd::FileDialog::new().set_title("Choose a folder to send").pick_folder() { self.add(vec![p]); } }

    fn join(&mut self, code: &str) {
        self.problems.clear();
        match clean_code(code) {
            Some(c) => self.screen = Screen::Get(Receiver::start(self.rt.handle(), c, self.save_to.clone(), self.repaint.clone())),
            None => self.problems = vec!["Codes have 10 letters and numbers, like K7MPR-2XWQD.".into()],
        }
    }

    fn leave(&mut self) {
        match std::mem::replace(&mut self.screen, Screen::Home) { Screen::Home => {} Screen::Send(s) => self.closing.push(s.close()), Screen::Get(r) => self.closing.push(r.close()) }
        self.problems.clear();
        self.code_in.clear();
    }

    fn home(&mut self, ui: &mut Ui) {
        let hover = ui.input(|i| !i.raw.hovered_files.is_empty());
        if drop_area(ui, 150.0, "Drop files or folders here to send", "or click to choose files", hover) { self.pick(); }
        ui.add_space(6.0);
        if folder_link(ui) { self.pick_folder(); }
        ui.add_space(24.0);
        ui.label(title("Got a code from a friend?"));
        ui.add_space(6.0);
        let mut go = false;
        ui.allocate_ui_with_layout([ui.available_width(), 44.0].into(), Layout::right_to_left(Align::Center), |ui| {
            go = ui.add(go_button("Connect").min_size([100.0, 42.0].into())).clicked();
            let r = ui.add(egui::TextEdit::singleline(&mut self.code_in).hint_text("XXXXX-XXXXX").font(FontId::new(22.0, big())).margin(egui::Margin::symmetric(12, 8)).desired_width(f32::INFINITY));
            if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) { go = true; }
        });
        if go { let c = self.code_in.clone(); self.join(&c); }
        self.show_problems(ui);
        ui.add_space(20.0);
        ui.label(dim("Files are encrypted and go to your friend's computer without being stored online. Both of you need Toss open during the transfer."));
    }

    fn show_problems(&self, ui: &mut Ui) { for p in &self.problems { ui.add_space(6.0); ui.label(RichText::new(p).color(BAD)); } }

    fn send(&mut self, ui: &mut Ui) {
        let Screen::Send(s) = &self.screen else { return };
        let mut remove = None;
        let mut pick = false;
        let pick_folder;
        {
            let st = s.st.lock().unwrap();
            egui::Frame::new().fill(LABEL).corner_radius(12.0).inner_margin(egui::Margin::symmetric(20, 16)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(RichText::new("Send this code to your friends").color(LABEL_INK).size(14.0));
                        ui.label(RichText::new(&s.code).color(LABEL_INK).font(FontId::new(40.0, big())));
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let done = self.copied.is_some_and(|t| t.elapsed().as_secs_f32() < 1.5);
                        if done { ui.ctx().request_repaint_after(std::time::Duration::from_millis(300)); }
                        let b = egui::Button::new(RichText::new(if done { "Copied" } else { "Copy code" }).color(LABEL)).fill(LABEL_INK).min_size([96.0, 38.0].into());
                        if ui.add(b).clicked() { ui.ctx().copy_text(s.code.clone()); self.copied = Some(std::time::Instant::now()); }
                    });
                });
            });
            ui.add_space(8.0);
            match &st.error {
                Some(e) => ui.label(RichText::new(e).color(BAD)),
                None => ui.label(dim(if st.live { "Your code is live. Friends can connect now." } else { "Getting your code ready…" })),
            };
            ui.add_space(14.0);
            for f in &st.files {
                row(ui, &f.name, |ui| { if ui.button("Remove").clicked() { remove = Some(f.id); } }, |ui| { ui.label(dim(what(f.folder.as_ref().map(|f| f.sources.len()), f.size))); });
            }
            for p in &st.reading { row(ui, &p.file_name().unwrap_or(p.as_os_str()).to_string_lossy(), |_| {}, |ui| { ui.label(dim("Looking through this folder…")); }); }
            let hover = ui.input(|i| !i.raw.hovered_files.is_empty());
            if drop_area(ui, 50.0, "Add more files or folders", "", hover) { pick = true; }
            ui.add_space(6.0);
            pick_folder = folder_link(ui);
            for p in &st.problems { ui.add_space(6.0); ui.label(RichText::new(p).color(BAD)); }
            self.show_problems(ui);
            ui.add_space(18.0);
            ui.label(title("Friends"));
            ui.add_space(4.0);
            if st.friends.is_empty() { ui.label(dim("Nobody has connected yet. Keep Toss open until everyone has their files.")); }
            for f in &st.friends {
                row(ui, &format!("Friend {}", f.num), |_| {}, |ui| {
                    let file = f.now.and_then(|(id, got)| st.files.iter().find(|x| x.id == id).map(|x| (x, got)));
                    if let Some((x, got)) = file {
                        ui.label(dim(format!("{}: {}{}", x.name, progress(got, x.size, &f.meter), route(f.direct))));
                        bar(ui, got, x.size);
                    } else {
                        let n = st.files.iter().filter(|x| f.saved.contains(&x.id)).count();
                        let has = if n > 0 { if st.files.iter().any(|f| f.folder.is_some()) { format!(", has {n} of {}", st.files.len()) } else { format!(", has {n} of {} files", st.files.len()) } } else { String::new() };
                        ui.label(dim(format!("{}{has}", if f.online { "Connected" } else { "Disconnected" })));
                    }
                });
            }
        }
        if let Some(id) = remove { s.remove(id); }
        if pick { self.pick(); }
        if pick_folder { self.pick_folder(); }
    }

    fn get(&mut self, ui: &mut Ui) {
        let Screen::Get(r) = &self.screen else { return };
        // `Some(None)` stands for all files.
        let (mut get, mut cancel, mut open, mut folder) = (None, None, None, false);
        {
            let st = r.st.lock().unwrap();
            let busy = st.items.iter().any(|i| i.step == Step::Active);
            let (head, hint) = match st.link {
                Link::Looking => ("Looking for your friend…", ""),
                Link::NotFound => ("Can't find your friend yet", "Check the code, and that your friend still has Toss open. Still trying."),
                Link::Connected => ("Connected to your friend", if st.direct == Some(false) { "Connected through a relay, because one of your networks blocks direct connections. This can be slower." } else if st.items.is_empty() { "They haven't added any files." } else { "Keep Toss open until your downloads finish." }),
                Link::Lost => ("Connection lost, reconnecting…", if busy { "Your download will continue where it stopped." } else { "" }),
                Link::Offline => ("Your friend is offline", if busy { "Your download will continue when they're back, as long as they kept Toss open." } else { "Still trying to reach them." }),
                Link::NoInternet => ("Can't reach the internet", "Check your connection. Still trying."),
            };
            ui.label(title(head).size(22.0));
            if !hint.is_empty() { ui.label(dim(hint)); }
            ui.add_space(14.0);
            let idle = st.items.iter().filter(|i| i.step == Step::Idle).count();
            if idle > 1 { if ui.add(go_button("Download all")).clicked() { get = Some(None); } ui.add_space(10.0); }
            for i in &st.items {
                row(ui, &i.name, |ui| match &i.step {
                    Step::Idle => if ui.add(go_button("Download")).clicked() { get = Some(Some(i.id)); },
                    Step::Saved(p) => if ui.button("Show in folder").clicked() { open = Some(p.clone()); },
                    _ => if ui.button("Cancel").clicked() { cancel = Some(i.id); },
                }, |ui| match &i.step {
                    Step::Idle => { ui.label(match &i.note { Some(n) => RichText::new(n).color(BAD), None => dim(what(i.folder, i.size)) }); }
                    Step::Queued => { ui.label(dim(format!("{}, waiting its turn", what(i.folder, i.size)))); }
                    Step::Saved(p) => {
                        ui.label(dim(format!("{}, saved as {}", what(i.folder, i.size), p.file_name().unwrap_or_default().to_string_lossy())));
                        if let n @ 1.. = i.skipped.len() {
                            let mut names = i.skipped.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
                            if n > 3 { names += &format!(" and {} more", n - 3); }
                            let r = ui.label(RichText::new(format!("{} left out, changed or unreadable on your friend's computer: {names}", files(n))).size(14.0).color(BAD));
                            if n > 3 { r.on_hover_ui(|ui| { egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| ui.label(i.skipped.join("\n"))); }); }
                        }
                    }
                    Step::Active => {
                        let live = st.link == Link::Connected;
                        let left = if live && i.meter.rate > 1.0 { time_left((i.size - i.got.min(i.size)) as f64 / i.meter.rate) } else { String::new() };
                        ui.label(dim(if live { format!("{}{left}", progress(i.got, i.size, &i.meter)) } else { format!("{} of {}, paused", fmt_size(i.got), fmt_size(i.size)) }));
                        bar(ui, i.got, i.size);
                    }
                });
            }
            if !st.items.is_empty() {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label(dim(format!("Saving to {}", st.dir.display())));
                    folder = ui.link(RichText::new("Change").size(14.0)).clicked();
                });
            }
        }
        match get { Some(Some(id)) => r.get(id), Some(None) => r.get_all(), None => {} }
        if let Some(id) = cancel { r.cancel(id); }
        if let Some(p) = open { show_in_folder(&p); }
        if folder && let Some(d) = rfd::FileDialog::new().set_title("Save downloads to").set_directory(&self.save_to).pick_folder() {
            r.st.lock().unwrap().dir = d.clone();
            if let Some(f) = setting() { let _ = std::fs::create_dir_all(f.parent().unwrap()); let _ = std::fs::write(f, d.to_string_lossy().as_bytes()); }
            self.save_to = d;
        }
    }

    fn question(&mut self, ctx: &egui::Context) {
        let Some(a) = self.ask else { return };
        let (mut go, mut stay) = (!self.busy(), false); // the transfer may finish while the question is open
        let r = egui::Modal::new(egui::Id::unique("ask")).show(ctx, |ui| {
            ui.set_max_width(340.0);
            ui.label(title("Files are still transferring"));
            ui.add_space(4.0);
            ui.label(if matches!(self.screen, Screen::Send(_)) { "Leaving now stops them, and your code stops working." } else { "Leaving now stops them. Unfinished files are deleted." });
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                stay = ui.add(go_button("Keep going")).clicked();
                go |= ui.button(if a == Ask::Close { "Close anyway" } else { "Leave anyway" }).clicked();
            });
        });
        if go { if a == Ask::Close { self.may_close = true; ctx.send_viewport_cmd(egui::ViewportCommand::Close); } else { self.leave(); } }
        if go || stay || r.should_close() { self.ask = None; }
    }

    /// Keeps the computer from going to sleep during a transfer.
    fn stay_awake(&mut self) {
        use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_SYSTEM_REQUIRED};
        let busy = self.busy();
        if busy != self.awake {
            self.awake = busy;
            unsafe { SetThreadExecutionState(if busy { ES_CONTINUOUS | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS }); }
        }
    }
}


impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        if ui.input(|i| i.viewport().close_requested()) && !self.may_close && self.busy() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.ask = Some(Ask::Close);
            if ui.input(|i| i.viewport().minimized == Some(true)) { ui.ctx().send_viewport_cmd(egui::ViewportCommand::Minimized(false)); }
        }
        let dropped: Vec<PathBuf> = ui.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).filter(|p| !p.as_os_str().is_empty()).collect());
        self.add(dropped);
        self.stay_awake();
        egui::CentralPanel::default().frame(egui::Frame::new().fill(BG).inner_margin(egui::Margin { left: 24, right: 12, top: 20, bottom: 0 })).show(ui, |ui| {
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                egui::Frame::new().inner_margin(egui::Margin { right: 12, bottom: 24, ..Default::default() }).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Toss").font(FontId::new(30.0, big())).color(INK));
                        if !matches!(self.screen, Screen::Home) {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| if ui.link(RichText::new("Start over").size(14.0)).clicked() { if self.busy() { self.ask = Some(Ask::Leave) } else { self.leave() } });
                        }
                    });
                    ui.add_space(14.0);
                    match self.screen { Screen::Home => self.home(ui), Screen::Send(_) => self.send(ui), Screen::Get(_) => self.get(ui) }
                });
            });
        });
        self.question(&ui.ctx().clone());
    }

    /// Tells the other side, and deletes unfinished downloads.
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.leave();
        let all = std::mem::take(&mut self.closing);
        self.rt.block_on(async { let _ = tokio::time::timeout(std::time::Duration::from_secs(8), async { for t in all { let _ = t.await; } }).await; });
    }
}

// ----------------------------------------------------------------------- pieces

fn big() -> FontFamily { FontFamily::Name("big".into()) }
fn title(s: &str) -> RichText { RichText::new(s).font(FontId::new(19.0, big())).color(INK) }
fn dim(s: impl Into<String>) -> RichText { RichText::new(s).size(14.0).color(DIM) }
fn go_button(s: &str) -> egui::Button<'static> { egui::Button::new(RichText::new(s).color(GO_INK)).fill(GO) }

fn files(n: usize) -> String { if n == 1 { "1 file".into() } else { format!("{n} files") } }
fn what(folder: Option<usize>, size: u64) -> String { match folder { Some(n) => format!("{}, {}", files(n), fmt_size(size)), None => fmt_size(size) } }
fn folder_link(ui: &mut Ui) -> bool { ui.link(RichText::new("Choose a folder").size(14.0)).clicked() }

fn row(ui: &mut Ui, name: &str, action: impl FnOnce(&mut Ui), body: impl FnOnce(&mut Ui)) {
    egui::Frame::new().fill(CARD).stroke(Stroke::new(1.0, LINE)).corner_radius(10.0).inner_margin(egui::Margin::symmetric(16, 12)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
            action(ui);
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                ui.add(egui::Label::new(RichText::new(name).color(INK)).truncate());
                body(ui);
            });
        });
    });
    ui.add_space(8.0);
}

fn drop_area(ui: &mut Ui, height: f32, head: &str, sub: &str, hover: bool) -> bool {
    let (rect, r) = ui.allocate_exact_size([ui.available_width(), height].into(), egui::Sense::click());
    r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, head));
    let hot = hover || r.hovered() || r.has_focus();
    let p = ui.painter();
    p.rect_filled(rect, 12.0, CARD);
    let e = rect.shrink(1.0);
    let edge = [e.left_top(), e.right_top(), e.right_bottom(), e.left_bottom(), e.left_top()];
    p.extend(egui::Shape::dashed_line(&edge, Stroke::new(2.0, if hot { GO } else { DIM }), 7.0, 5.0));
    let up = if sub.is_empty() { 0.0 } else { 12.0 };
    p.text(rect.center() - egui::vec2(0.0, up), egui::Align2::CENTER_CENTER, head, FontId::new(if sub.is_empty() { 16.0 } else { 20.0 }, big()), INK);
    if !sub.is_empty() { p.text(rect.center() + egui::vec2(0.0, 14.0), egui::Align2::CENTER_CENTER, sub, FontId::proportional(14.0), DIM); }
    r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn bar(ui: &mut Ui, got: u64, size: u64) {
    ui.add_space(4.0);
    ui.add(egui::ProgressBar::new(if size == 0 { 1.0 } else { got as f32 / size as f32 }).desired_height(8.0).fill(GO).corner_radius(4.0));
}
fn progress(got: u64, size: u64, m: &Meter) -> String {
    format!("{} of {}", fmt_size(got), fmt_size(size)) + &if m.rate > 1.0 { format!(", {}/s", fmt_size(m.rate as u64)) } else { String::new() }
}
fn route(direct: Option<bool>) -> &'static str { if direct == Some(false) { ", through a relay" } else { "" } }
fn time_left(s: f64) -> String {
    let s = s.ceil() as u64;
    if s < 60 { format!(", {s} s left") } else if s < 3600 { format!(", {} min left", s.div_ceil(60)) } else { format!(", {:.1} h left", s as f64 / 3600.0) }
}
fn show_in_folder(p: &Path) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("explorer").raw_arg(format!("/select,\"{}\"", p.display())).spawn();
}

fn style(ctx: &egui::Context) {
    // Windows' own fonts: nothing to ship, and names in any alphabet can be shown.
    let dir = PathBuf::from(std::env::var_os("WINDIR").unwrap_or("C:\\Windows".into())).join("Fonts");
    let mut fonts = egui::FontDefinitions::default();
    let mut found = |f: &str| std::fs::read(dir.join(f)).ok().map(|b| { fonts.font_data.insert(f.into(), Arc::new(egui::FontData::from_owned(b))); f.to_string() });
    let head = found("bahnschrift.ttf");
    let main = found("segoeui.ttf");
    let rest: Vec<String> = ["seguisym.ttf", "msgothic.ttc", "malgun.ttf", "msyh.ttc"].iter().filter_map(|f| found(f)).collect();
    let list = fonts.families.get_mut(&FontFamily::Proportional).unwrap();
    if let Some(m) = main { list.insert(0, m); }
    list.extend(rest);
    let mut heading = list.clone();
    if let Some(h) = head { heading.insert(0, h); }
    fonts.families.insert(big(), heading);
    ctx.set_fonts(fonts);

    let mut v = egui::Visuals::dark();
    (v.panel_fill, v.window_fill, v.extreme_bg_color, v.hyperlink_color) = (BG, CARD, Color32::from_rgb(0x0b, 0x10, 0x0e), DIM);
    v.window_stroke = Stroke::new(1.0, LINE);
    v.selection.bg_fill = Color32::from_rgb(0x2c, 0x5c, 0x4a);
    for (w, fill, edge) in [(&mut v.widgets.inactive, Color32::from_rgb(0x26, 0x33, 0x2e), LINE), (&mut v.widgets.hovered, Color32::from_rgb(0x30, 0x40, 0x3a), DIM), (&mut v.widgets.active, Color32::from_rgb(0x3a, 0x4d, 0x46), DIM)] {
        (w.bg_fill, w.weak_bg_fill, w.bg_stroke) = (fill, fill, Stroke::new(1.0, edge));
        w.corner_radius = 7.0.into();
        w.fg_stroke.color = INK;
    }
    v.widgets.noninteractive.fg_stroke.color = INK;
    ctx.set_visuals(v);
    ctx.all_styles_mut(|s| {
        s.spacing.button_padding = [14.0, 7.0].into();
        for (k, f) in s.text_styles.iter_mut() { if *k != egui::TextStyle::Small { f.size = 16.0; } }
    });
}
