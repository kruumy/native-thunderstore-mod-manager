#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod core;

use crate::core::{Res, State};
use fltk::{
    app,
    browser::{Browser, BrowserScrollbar, HoldBrowser},
    button::Button,
    enums::{Align, CallbackTrigger, Color, Event},
    frame::Frame,
    group::Flex,
    input::Input,
    prelude::*,
    text::{TextBuffer, TextDisplay, WrapMode},
    tree::Tree,
    window::Window,
};
use fltk_theme::colors::aqua::dark::*;
use fltk_theme::widget_schemes::aqua::frames::OS_DEFAULT_BUTTON_UP_BOX;
use fltk_theme::{SchemeType, WidgetScheme};
use std::collections::{BTreeSet, HashMap};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};

const MAX_LOG: i32 = 500;
/// height of button/input rows
const ROW: i32 = 24;
const COLUMNS: [i32; 6] = [60, 270, 70, 70, 85, 80];
/// browser format char; log text can't start with it, unlike '@'
const NO_FORMAT: char = '\x01';

#[derive(Clone)]
enum Msg {
    Download,
    CheckUpdates,
    UpdateAll,
    Verify,
    Repair,
    UpdateSelected,
    RemoveSelected,
    Select,
    /// window close requested
    Close,
    Log(String),
    Done(State, HashMap<String, String>, core::Report),
    /// worker panicked before sending Done
    Crashed,
}

/// job that marks every mod touched, i.e. a full verify
fn verify_all(cx: &core::Ctx, st: &mut State, _: &mut HashMap<String, String>) -> Res<()> {
    st.mods.keys().for_each(|k| cx.touch(k));
    Ok(())
}

/// runs `f` for every key, logging failures instead of stopping at the first one
fn each_logged(cx: &core::Ctx, keys: &[String], mut f: impl FnMut(&str) -> Res<()>) -> Res<()> {
    let failed = keys.iter().filter(|k| f(k).map_err(|e| (cx.log)(format!("error: {e}"))).is_err()).count();
    if failed > 0 { Err(format!("{failed} of {} failed", keys.len())) } else { Ok(()) }
}

/// left-aligned, clipped single-line label
fn text_line() -> Frame {
    let mut f = Frame::default();
    f.set_align(Align::Left | Align::Inside | Align::Clip);
    f
}

/// aqua dark colours + widget scheme, compact font
fn apply_theme() {
    app::set_font_size(12);
    let set = |f: fn(u8, u8, u8), c: Color| {
        let (r, g, b) = c.to_rgb();
        f(r, g, b);
    };
    set(app::background, *windowBackgroundColor);
    set(app::background2, *textBackgroundColor);
    set(app::foreground, *labelColor);
    let (r, g, b) = selectedContentBackgroundColor.to_rgb();
    app::set_color(Color::Selection, r, g, b);
    WidgetScheme::new(SchemeType::Aqua).apply();
}

fn button(label: &str, tx: app::Sender<Msg>, msg: Msg) -> Button {
    let mut b = Button::default().with_label(label);
    b.set_color(*controlColor);
    b.set_selection_color(*controlAccentColor);
    b.set_frame(OS_DEFAULT_BUTTON_UP_BOX);
    b.emit(tx, msg);
    // fltk buttons have no hover state, so fake one
    b.handle(|b, ev| {
        let c = match ev {
            // controlColor is translucent white; lighter() would drop the alpha
            Event::Enter if b.active() => Color::from_rgba_tuple((255, 254, 254, 100)),
            // a disabled button gets no Leave event, so drop the hover colour here
            Event::Leave | Event::Deactivate => *controlColor,
            _ => return false,
        };
        b.set_color(c);
        b.redraw();
        true // claiming Enter is what makes fltk send Leave
    });
    b
}

/// sets an optional label line, hiding it when empty so it takes no space
fn set_line(f: &mut Frame, text: &str) {
    f.set_label(text);
    if text.is_empty() { f.hide() } else { f.show() }
}

fn set_active(w: &mut impl WidgetExt, on: bool) {
    if on { w.activate() } else { w.deactivate() }
}

struct Ui {
    fatal: Frame,
    input: Input,
    download: Button,
    check: Button,
    update_all: Button,
    verify: Button,
    repair: Button,
    update_sel: Button,
    remove_sel: Button,
    status: Frame,
    untracked: Frame,
    mods: HoldBrowser,
    details: TextBuffer,
    tree: Tree,
    log: Browser,
    /// main column; re-laid out when optional lines show or hide
    col: Flex,
    win: Window,
}

struct App {
    game: PathBuf,
    st: State,
    /// cached `st.required_by()`; rebuilt only when `st` changes
    required_by: HashMap<String, Vec<String>>,
    /// latest versions from the last update check
    latest: HashMap<String, String>,
    /// result of the file check that runs after every job
    report: core::Report,
    busy: bool,
    /// set when BepInEx is missing or the state file is unreadable; blocks all actions
    fatal: Option<String>,
    /// mod key per browser line
    rows: Vec<String>,
    tx: app::Sender<Msg>,
    ui: Ui,
}

fn build_ui(tx: app::Sender<Msg>, game: &Path) -> Ui {
    let mut win = Window::default().with_size(1000, 600).with_label("Thunderstore Mod Manager");
    let mut col = Flex::default_fill().column();
    col.set_margin(4);
    col.set_pad(3);

    let path = text_line().with_label(&format!("Game folder: {}", game.display()));
    col.fixed(&path, 18);
    let mut fatal = text_line();
    fatal.set_label_color(Color::Red);
    col.fixed(&fatal, 18);

    let mut row = Flex::default().row();
    let mut input = Input::default();
    input.set_tooltip("thunderstore.io mod link or Owner-Name");
    input.set_trigger(CallbackTrigger::EnterKeyAlways);
    input.set_color(*controlColor);
    input.emit(tx, Msg::Download);
    let download = button("Download", tx, Msg::Download);
    row.fixed(&download, 100);
    row.end();
    col.fixed(&row, ROW);

    let mut row = Flex::default().row();
    let btn = |label: &str, msg: Msg, row: &mut Flex| {
        let b = button(label, tx, msg);
        row.fixed(&b, 120);
        b
    };
    let check = btn("Check for updates", Msg::CheckUpdates, &mut row);
    let update_all = btn("Update all", Msg::UpdateAll, &mut row);
    let verify = btn("Verify files", Msg::Verify, &mut row);
    let repair = btn("Repair", Msg::Repair, &mut row);
    let status = Frame::default();
    row.end();
    col.fixed(&row, ROW);

    let untracked = text_line();
    col.fixed(&untracked, 18);

    let mut mid = Flex::default().row();
    let mut left = Flex::default().column();
    // header lives outside the list so it can't be selected
    let mut header = Browser::default();
    header.set_column_widths(&COLUMNS);
    header.set_has_scrollbar(BrowserScrollbar::None);
    header.add("@bFiles\t@bMod\t@bVersion\t@bLatest\t@bType\t@bRequired by");
    left.fixed(&header, 20);
    let mut mods = HoldBrowser::default();
    mods.set_column_widths(&COLUMNS);
    mods.emit(tx, Msg::Select);
    let mut row = Flex::default().row();
    let update_sel = button("Update selected", tx, Msg::UpdateSelected);
    let remove_sel = button("Remove selected", tx, Msg::RemoveSelected);
    row.fixed(&update_sel, 120);
    row.fixed(&remove_sel, 120);
    Frame::default();
    row.end();
    left.fixed(&row, ROW);
    let details = TextBuffer::default();
    let mut details_view = TextDisplay::default();
    details_view.set_buffer(details.clone());
    details_view.wrap_mode(WrapMode::AtBounds, 0);
    left.fixed(&details_view, 110);
    left.end();
    let mut tree = Tree::default();
    tree.set_show_root(false);
    mid.fixed(&tree, 320);
    mid.end();

    let mut log = Browser::default();
    log.set_format_char(NO_FORMAT);
    col.fixed(&log, 140);
    col.end();

    win.end();
    win.make_resizable(true);
    win.size_range(800, 520, 0, 0);
    win.emit(tx, Msg::Close);
    win.show();
    let ui = Ui {
        fatal, input, download, check, update_all, verify, repair, update_sel, remove_sel,
        status, untracked, mods, details, tree, log, col, win,
    };
    ui
}

impl App {
    fn new(tx: app::Sender<Msg>) -> Self {
        // game dir = folder of this exe, or first CLI arg
        let game = std::env::args_os().nth(1).map(PathBuf::from).unwrap_or_else(|| {
            std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from)).unwrap_or_default()
        });
        let (st, mut fatal) = match State::load(&game) {
            Ok(s) => (s, None),
            Err(e) => (State::default(), Some(format!("cannot read state file: {e}"))),
        };
        if !core::bepinex(&game).is_dir() {
            fatal = Some(format!("No BepInEx folder in {} - install BepInEx first.", game.display()));
        }
        let ui = build_ui(tx, &game);
        let mut app = App {
            game,
            required_by: st.required_by(),
            st,
            latest: HashMap::new(),
            report: core::Report::default(),
            busy: false,
            fatal,
            rows: Vec::new(),
            tx,
            ui,
        };
        app.refresh();
        app
    }

    /// starts `job` in the background; false if refused because busy or blocked
    fn spawn(
        &mut self,
        job: impl FnOnce(&core::Ctx, &mut State, &mut HashMap<String, String>) -> Res<()> + Send + 'static,
    ) -> bool {
        if self.fatal.is_some() {
            return false;
        }
        if self.busy {
            self.log("still working on the previous task".into());
            return false;
        }
        self.busy = true;
        self.sync_buttons();
        let (game, mut st, mut latest, prev, tx) =
            (self.game.clone(), self.st.clone(), self.latest.clone(), self.report.clone(), self.tx);
        std::thread::spawn(move || {
            let run = AssertUnwindSafe(move || {
                let log = |s: String| tx.send(Msg::Log(s));
                let cx = core::Ctx { game: &game, log: &log, touched: Default::default() };
                let result = job(&cx, &mut st, &mut latest);
                // re-verify whatever the job wrote or deleted so the list always reflects what's on disk
                let touched = cx.touched.take();
                let report = core::verify(&game, &st, Some(&touched), &prev);
                let checked = touched.iter().filter(|k| st.mods.contains_key(*k)).count();
                let bad: Vec<_> = report.broken.iter().filter(|(k, _)| touched.contains(*k)).collect();
                if checked > 0 && bad.is_empty() {
                    log(format!("verified: {checked} mod(s) OK"));
                }
                for (k, issues) in bad {
                    log(format!("verify {k}: {}", issues.join("; ")));
                }
                if !report.untracked.is_empty() && report.untracked != prev.untracked {
                    log(format!("not managed by this app: {}", report.untracked.join(", ")));
                }
                if let Err(e) = result {
                    log(format!("error: {e}"));
                }
                (st, latest, report)
            });
            match std::panic::catch_unwind(run) {
                Ok((st, latest, report)) => tx.send(Msg::Done(st, latest, report)),
                Err(_) => tx.send(Msg::Crashed),
            }
        });
        true
    }

    fn handle(&mut self, m: Msg) {
        match m {
            Msg::Download => match core::parse_link(&self.ui.input.value()) {
                Ok(key) => {
                    if self.spawn(move |cx, st, _| core::install(cx, st, &key, true, None)) {
                        self.ui.input.set_value("");
                    }
                }
                Err(e) => self.log(format!("error: {e}")),
            },
            Msg::CheckUpdates => _ = self.spawn(|cx, st, latest| {
                (cx.log)("checking for updates...".into());
                *latest = core::check_updates(cx, st);
                let n = latest
                    .iter()
                    .filter(|(k, v)| st.mods.get(*k).is_some_and(|m| core::version_cmp(v, &m.version).is_gt()))
                    .count();
                (cx.log)(format!("{n} update(s) available"));
                Ok(())
            }),
            Msg::UpdateAll => {
                let outdated = self.outdated();
                _ = self.spawn(move |cx, st, latest| {
                    let r = each_logged(cx, &outdated, |k| {
                        latest.insert(k.to_string(), core::update(cx, st, k)?);
                        Ok(())
                    });
                    // report both, so a prune failure doesn't hide that some updates failed
                    match (r, core::prune(cx, st)) {
                        (Err(a), Err(b)) => Err(format!("{a}; {b}")),
                        (r, p) => r.and(p),
                    }
                });
            }
            Msg::Verify => _ = self.spawn(verify_all),
            Msg::Repair => {
                let broken: Vec<String> = self.report.broken.keys().cloned().collect();
                _ = self.spawn(move |cx, st, _| each_logged(cx, &broken, |k| core::repair(cx, st, k)));
            }
            Msg::UpdateSelected => {
                if let Some(k) = self.selected() {
                    _ = self.spawn(move |cx, st, latest| {
                        latest.insert(k.clone(), core::update(cx, st, &k)?);
                        core::prune(cx, st)
                    });
                }
            }
            Msg::RemoveSelected => {
                if let Some(k) = self.selected() {
                    _ = self.spawn(move |cx, st, _| core::remove(cx, st, &k));
                }
            }
            Msg::Select => {
                self.show_details();
                self.sync_buttons();
            }
            // quitting mid-job would kill the worker halfway through writing mod files
            Msg::Close if self.busy => self.log("still working - close again once the current task finishes".into()),
            Msg::Close => self.ui.win.hide(),
            Msg::Log(s) => self.log(s),
            Msg::Done(st, latest, report) => {
                self.busy = false;
                self.set_state(st);
                self.latest = latest;
                self.report = report;
                self.refresh();
            }
            // state on disk is saved per step, so reload it
            Msg::Crashed => {
                self.busy = false;
                self.log("error: background task crashed".into());
                match State::load(&self.game) {
                    Ok(st) => self.set_state(st),
                    Err(e) => self.fatal = Some(format!("cannot read state file: {e}")),
                }
                self.refresh();
            }
        }
    }

    fn set_state(&mut self, st: State) {
        self.required_by = st.required_by();
        self.st = st;
    }

    fn log(&mut self, s: String) {
        let log = &mut self.ui.log;
        if log.size() >= MAX_LOG {
            log.remove(1);
        }
        log.add(&s);
        log.bottom_line(log.size());
    }

    fn has_update(&self, key: &str) -> bool {
        match (self.st.mods.get(key), self.latest.get(key)) {
            (Some(m), Some(l)) => core::version_cmp(l, &m.version).is_gt(),
            _ => false,
        }
    }

    fn outdated(&self) -> Vec<String> {
        self.st.mods.keys().filter(|k| self.has_update(k)).cloned().collect()
    }

    fn selected(&self) -> Option<String> {
        let i = self.ui.mods.value() - 1;
        usize::try_from(i).ok().and_then(|i| self.rows.get(i).cloned())
    }

    /// rebuilds the mod list, tree and labels from the current state
    fn refresh(&mut self) {
        let keep = self.selected();
        let outdated = self.outdated();
        let mods = &mut self.ui.mods;
        let scroll = mods.position();
        mods.clear();
        self.rows = self.st.mods.keys().cloned().collect();
        for (key, m) in &self.st.mods {
            let files = if self.report.broken.contains_key(key) { "@C1BROKEN" } else { "OK" };
            let users = self.required_by.get(key).map_or(0, Vec::len);
            let latest_fmt = if outdated.contains(key) { "@b@C3@." } else { "" };
            mods.add(&format!(
                "{files}\t{key}\t{}\t{latest_fmt}{}\t{}\t{}",
                m.version,
                self.latest.get(key).map_or("?", String::as_str),
                // the recorded pack version only picks its dependencies, it isn't the BepInEx on disk
                if core::is_bepinex_pack(key) { "BepInEx (yours)" } else if m.explicit { "installed" } else { "dependency" },
                if users > 0 { format!("{users} mod(s)") } else { String::new() },
            ));
        }
        if let Some(i) = keep.and_then(|k| self.rows.iter().position(|r| *r == k)) {
            mods.select(i as i32 + 1);
        }
        mods.set_position(scroll);

        let tree = &mut self.ui.tree;
        if let Some(root) = tree.root() {
            tree.clear_children(&root);
        }
        for key in self.st.mods.iter().filter(|(_, m)| m.explicit).map(|(k, _)| k) {
            add_node(&self.st, tree, "", key, &mut Vec::new());
        }
        tree.redraw();

        let untracked = if self.report.untracked.is_empty() {
            String::new()
        } else {
            format!("Not managed by this app: {}", self.report.untracked.join(", "))
        };
        set_line(&mut self.ui.untracked, &untracked);
        set_line(&mut self.ui.fatal, self.fatal.as_deref().unwrap_or(""));
        self.ui.col.layout();
        self.show_details();
        self.sync_buttons();
    }

    fn show_details(&mut self) {
        let text = match self.selected().and_then(|k| self.st.mods.get(&k).map(|m| (k, m))) {
            None => String::new(),
            Some((k, m)) => {
                let mut t = format!("{k} {}\n{}\n", m.version, m.description);
                if let Some(users) = self.required_by.get(&k) {
                    t += &format!("Required by: {}\n", users.join(", "));
                }
                for issue in self.report.broken.get(&k).into_iter().flatten() {
                    t += &format!("problem: {issue}\n");
                }
                t
            }
        };
        self.ui.details.set_text(&text);
    }

    fn sync_buttons(&mut self) {
        let on = !self.busy && self.fatal.is_none();
        let sel = self.selected();
        let any_update = !self.outdated().is_empty();
        let sel_update = sel.as_deref().is_some_and(|k| self.has_update(k));
        let sel_removable = sel.is_some_and(|k| !self.required_by.contains_key(&k));
        let ui = &mut self.ui;
        set_active(&mut ui.input, on);
        set_active(&mut ui.download, on);
        set_active(&mut ui.check, on);
        set_active(&mut ui.verify, on);
        set_active(&mut ui.repair, on && !self.report.broken.is_empty());
        set_active(&mut ui.update_all, on && any_update);
        set_active(&mut ui.update_sel, on && sel_update);
        set_active(&mut ui.remove_sel, on && sel_removable);
        ui.status.set_label(if self.busy { "working..." } else { "" });
    }
}

/// adds `dep` and its dependencies under `parent` in the tree
fn add_node(st: &State, tree: &mut Tree, parent: &str, dep: &str, chain: &mut Vec<String>) {
    let (key, req) = core::parse_dep(dep).unwrap_or((dep.to_string(), String::new()));
    let m = st.mods.get(&key);
    let label = match m {
        _ if core::is_bepinex_pack(&key) => format!("{key} (BepInEx, managed by you)"),
        Some(m) if req.is_empty() => format!("{key} {}", m.version),
        Some(m) => format!("{key} {} (needs {req})", m.version),
        None => format!("{key} {req} - MISSING"),
    };
    let path = if parent.is_empty() { label } else { format!("{parent}/{label}") };
    let item = tree.add(&path);
    if chain.contains(&key) {
        return;
    }
    let deps: BTreeSet<&String> = m.map(|m| m.deps.iter().collect()).unwrap_or_default();
    if deps.is_empty() {
        return;
    }
    chain.push(key);
    for d in deps {
        add_node(st, tree, &path, d, chain);
    }
    chain.pop();
    if let Some(mut i) = item {
        i.close();
    }
}

fn main() {
    // stops fltk creating C:\ProgramData\fltk.org\fltk.prefs; must run before anything else touches fltk
    app::prefs::Preferences::set_file_access(app::prefs::FileAccess::NONE);
    let a = app::App::default();
    apply_theme();
    let (tx, rx) = app::channel::<Msg>();
    let mut app = App::new(tx);
    _ = app.spawn(verify_all);
    while a.wait() {
        while let Some(m) = rx.recv() {
            app.handle(m);
        }
    }
}
