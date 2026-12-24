//! The window that opens when the program is started without a command: the
//! PCs you control, whether they can be reached, and how to connect to each.

use crate::net::{self, Answer};
use crate::proto::SLOW_KBPS;
use anyhow::{Context, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering::*};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use windows::core::{w, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, GetFocus, SetFocus, VK_DELETE};
use windows::Win32::UI::WindowsAndMessaging::*;

// ------------------------------------------------------------ PCs on the list

/// One PC and how to connect to it.
#[derive(Clone, Debug, PartialEq)]
pub struct Pc {
    pub address: String,
    /// 0 follows the monitor.
    pub fps: u32,
    pub mbps: u32,
    pub full: bool,
    pub sound: bool,
    pub clipboard: bool,
    pub diag: bool,
}

struct Mode {
    name: &'static str,
    fps: u32,
    mbps: u32,
    about: &'static str,
}

const MODES: [Mode; 5] = [
    Mode { name: "Best picture, for a fast cable", fps: 0, mbps: 150, about: "Text and video stay sharp even in fast motion." },
    Mode { name: "Standard, for a cable", fps: 0, mbps: 80, about: "Smooth and sharp on an ordinary home network." },
    Mode { name: "Wi-Fi", fps: 60, mbps: 30, about: "Fewer frames and less data. Fast motion may blur for a moment." },
    Mode { name: "Slow network", fps: 30, mbps: 10, about: "Motion is blurry, but what stands still becomes sharp. Sound is compressed." },
    Mode { name: "Very slow network", fps: 20, mbps: 4, about: "Enough for office work. Motion is very blurry. Sound is compressed." },
];
const FPS: [u32; 9] = [0, 240, 144, 120, 90, 60, 30, 20, 10];
const MBPS: [u32; 11] = [300, 200, 150, 100, 80, 50, 30, 20, 10, 4, 2];

impl Pc {
    fn new(address: &str) -> Pc {
        Pc { address: address.into(), fps: 0, mbps: 80, full: true, sound: true, clipboard: true, diag: false }
    }

    /// Index into `MODES`, or past its end for a mix of your own.
    fn mode(&self) -> usize {
        MODES.iter().position(|m| (m.fps, m.mbps) == (self.fps, self.mbps)).unwrap_or(MODES.len())
    }

    fn line(&self) -> String {
        let Pc { address, fps, mbps, full, sound, clipboard, diag } = self;
        let n = |b: &bool| *b as u8;
        format!(
            "{address} fps={fps} mbps={mbps} full={} sound={} clipboard={} diag={}",
            n(full), n(sound), n(clipboard), n(diag)
        )
    }

    /// Reads a line back. What it does not know or cannot read keeps its default.
    fn parse(line: &str) -> Option<Pc> {
        let mut words = line.split_whitespace();
        let mut p = Pc::new(words.next().filter(|a| !a.starts_with('#'))?);
        for w in words {
            let Some((k, v)) = w.split_once('=') else { continue };
            let Ok(v) = v.parse::<u32>() else { continue };
            match k {
                "fps" => p.fps = if v == 0 { 0 } else { v.clamp(10, 500) },
                "mbps" => p.mbps = v.clamp(1, 800),
                "full" => p.full = v != 0,
                "sound" => p.sound = v != 0,
                "clipboard" => p.clipboard = v != 0,
                "diag" => p.diag = v != 0,
                _ => {}
            }
        }
        Some(p)
    }

    /// What to run to connect.
    fn args(&self) -> Vec<String> {
        let mut a = vec!["connect".to_string(), self.address.clone(), "--mbps".into(), self.mbps.to_string()];
        if self.fps != 0 {
            a.extend(["--fps".into(), self.fps.to_string()]);
        }
        for (on, name) in [
            (!self.full, "--windowed"), (!self.sound, "--no-sound"), (!self.clipboard, "--no-clipboard"), (self.diag, "--diag"),
        ] {
            if on {
                a.push(name.into());
            }
        }
        a
    }
}

/// Something to look up on the network, not an option or two words.
fn valid(address: &str) -> bool {
    !address.is_empty() && !address.starts_with(['-', '#']) && !address.contains(|c: char| c.is_whitespace() || c.is_control())
}

// --------------------------------------------------------------------- state

#[derive(Clone, Debug, PartialEq)]
enum State {
    Checking,
    /// Round trip in milliseconds.
    Ready(String, u32),
    Busy,
    Older,
    WrongKey,
    Unknown,
    Silent,
    Connecting,
    Connected,
}

impl State {
    fn text(&self) -> String {
        match self {
            State::Checking => "Checking...".into(),
            State::Ready(_, ms) if *ms <= 1 => "\u{25CF} Ready".into(),
            State::Ready(_, ms) => format!("\u{25CF} Ready, answers in {ms} ms"),
            State::Busy => "\u{25CF} In use by another PC".into(),
            State::Older => "\u{25CF} Ready, older version".into(),
            State::WrongKey => "\u{25CF} Has a different key".into(),
            State::Unknown => "\u{25CB} Name not found".into(),
            State::Silent => "\u{25CB} Not answering".into(),
            State::Connecting => "\u{25CF} Connecting...".into(),
            State::Connected => "\u{25CF} Connected".into(),
        }
    }

    fn colour(&self) -> COLORREF {
        COLORREF(match self {
            State::Ready(..) | State::Older => 0x2E7D1B,
            State::Busy => 0x006BB8,
            State::WrongKey => 0x2020C0,
            State::Connecting | State::Connected => 0xB4500F,
            _ => 0x707070,
        })
    }

    fn advice(&self) -> &'static str {
        match self {
            State::WrongKey => "Copy the same craftsec.key next to craftsec.exe on both PCs, then run \"craftsec install\" there again.",
            State::Unknown => "No PC with this name is on the network. It may be off; or try its IP address.",
            State::Silent => "It may be off or asleep, or not shared yet: run \"craftsec install\" there as administrator.",
            State::Older => "It works, but put the same version on both PCs to have everything.",
            _ => "",
        }
    }
}

struct App {
    file: PathBuf,
    key: PathBuf,
    quiet: bool,
    pcs: Mutex<Vec<Pc>>,
    states: Mutex<HashMap<String, State>>,
    /// Connections started from here, with the file each writes its output to.
    running: Mutex<HashMap<String, (Child, PathBuf)>>,
    watchers: Mutex<HashMap<String, Arc<AtomicBool>>>,
    selected: Mutex<Option<String>>,
    /// The last failure, shown until something else is chosen.
    error: Mutex<String>,
    /// We are changing the controls ourselves.
    filling: AtomicBool,
    window: AtomicIsize,
    controls: OnceLock<HashMap<usize, isize>>,
    fonts: Mutex<Vec<isize>>,
}

static APP: OnceLock<App> = OnceLock::new();

const CONNECT: usize = 1; // IDOK: also what Enter does.
const ADDRESS: usize = 10;
const ADD: usize = 11;
const LIST: usize = 12;
const REMOVE: usize = 13;
const TITLE: usize = 20;
const MODE: usize = 21;
const RATE: usize = 22;
const DATA: usize = 23;
const ABOUT: usize = 24;
const FULL: usize = 25;
const SOUND: usize = 26;
const CLIPBOARD: usize = 27;
const DIAG: usize = 28;
const MESSAGE: usize = 30;
const THIS_PC: usize = 31;
const NEW_KEY: usize = 32;
const LABELS: usize = 40;

const WM_STATE: u32 = WM_APP + 1;
const POLL: usize = 1;

pub fn default_file() -> Result<PathBuf> {
    let base = std::env::var_os("APPDATA").context("Windows did not say where settings go")?;
    Ok(Path::new(&base).join("craftsec").join("pcs.txt"))
}

impl App {
    fn has_key(&self) -> bool {
        net::load_key(&self.key).is_ok()
    }

    fn state(&self, address: &str) -> State {
        if let Some((_, log)) = self.running.lock().unwrap().get(address) {
            let shown = std::fs::read_to_string(log).is_ok_and(|t| t.contains("Showing the other PC"));
            return if shown { State::Connected } else { State::Connecting };
        }
        self.states.lock().unwrap().get(address).cloned().unwrap_or(State::Checking)
    }

    fn save(&self) {
        let text: String = self.pcs.lock().unwrap().iter().map(|p| p.line() + "\r\n").collect();
        let done = self.file.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| {
            // Never leave half a file behind.
            let new = self.file.with_extension("new");
            std::fs::write(&new, text).and_then(|_| std::fs::rename(&new, &self.file))
        });
        if let Err(e) = done {
            *self.error.lock().unwrap() = format!("The list could not be saved: {e}");
        }
    }

    fn chosen(&self) -> Option<Pc> {
        let s = self.selected.lock().unwrap().clone()?;
        self.pcs.lock().unwrap().iter().find(|p| p.address == s).cloned()
    }

    /// Keeps asking one PC how it is, until told to stop.
    fn watch(&'static self, address: String) {
        let stop = Arc::new(AtomicBool::new(false));
        self.watchers.lock().unwrap().insert(address.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut round = 0u32;
            while !stop.load(Relaxed) {
                let hidden = unsafe { IsIconic(self.hwnd()).as_bool() };
                let ours = self.running.lock().unwrap().contains_key(&address);
                if !hidden && !ours {
                    let new = self.ask(&address, round % 5 == 0);
                    round += 1;
                    let mut all = self.states.lock().unwrap();
                    // An old version is only recognised every fifth time.
                    let keep = new == State::Silent && all.get(&address) == Some(&State::Older) && round % 5 != 1;
                    if !stop.load(Relaxed) && !keep && all.insert(address.clone(), new.clone()) != Some(new) {
                        drop(all);
                        unsafe {
                            let _ = PostMessageW(Some(self.hwnd()), WM_STATE, WPARAM(0), LPARAM(0));
                        }
                    }
                }
                for _ in 0..30 {
                    if !stop.load(Relaxed) {
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        });
    }

    fn ask(&self, address: &str, older: bool) -> State {
        let Ok(key) = net::load_key(&self.key) else { return State::Checking };
        let Ok(peer) = net::resolve(address) else { return State::Unknown };
        let t = std::time::Instant::now();
        match net::probe(peer, &key, older) {
            Ok(Answer::Ready { busy: true, .. }) => State::Busy,
            Ok(Answer::Ready { name, .. }) => State::Ready(name, t.elapsed().as_millis() as u32),
            Ok(Answer::WrongKey) => State::WrongKey,
            Ok(Answer::Older) => State::Older,
            _ => State::Silent,
        }
    }

    fn hwnd(&self) -> HWND {
        HWND(self.window.load(Relaxed) as *mut _)
    }
    fn at(&self, id: usize) -> HWND {
        HWND(self.controls.get().and_then(|c| c.get(&id)).copied().unwrap_or(0) as *mut _)
    }

    fn send(&self, id: usize, msg: u32, w: usize, l: isize) -> isize {
        unsafe { SendMessageW(self.at(id), msg, Some(WPARAM(w)), Some(LPARAM(l))).0 }
    }

    /// Changes a text only if it differs, because every change flickers.
    fn say(&self, id: usize, s: &str) {
        if text_of(self.at(id)) != s {
            unsafe {
                let _ = SetWindowTextW(self.at(id), &HSTRING::from(s));
            }
        }
    }

    fn enable(&self, id: usize, on: bool) {
        unsafe {
            let _ = EnableWindow(self.at(id), on);
        }
    }

    /// Asks before doing it; tests always mean it.
    fn sure(&self, question: String) -> bool {
        let q = HSTRING::from(question);
        self.quiet || unsafe { MessageBoxW(Some(self.hwnd()), &q, w!("craftsec"), MB_YESNO | MB_ICONQUESTION) } == IDYES
    }

    // ---- actions

    fn add(&'static self) {
        let a = text_of(self.at(ADDRESS)).trim().to_string();
        if !valid(&a) {
            if !a.is_empty() {
                *self.error.lock().unwrap() = format!("\"{a}\" is not a PC name or an IP address.");
                self.refresh();
            }
            return;
        }
        let known = self.pcs.lock().unwrap().iter().find(|p| p.address.eq_ignore_ascii_case(&a)).map(|p| p.address.clone());
        let a = known.unwrap_or_else(|| {
            self.pcs.lock().unwrap().push(Pc::new(&a));
            self.save();
            self.watch(a.clone());
            a
        });
        *self.selected.lock().unwrap() = Some(a);
        self.error.lock().unwrap().clear();
        self.say(ADDRESS, "");
        self.fill_list();
        self.fill_settings();
    }

    fn remove(&self) {
        let Some(p) = self.chosen() else { return };
        if !self.sure(format!("Remove {} from the list?", p.address)) {
            return;
        }
        let mut all = self.pcs.lock().unwrap();
        let i = all.iter().position(|x| x.address == p.address).unwrap_or(0);
        all.retain(|x| x.address != p.address);
        let next = all.get(i.min(all.len().saturating_sub(1))).map(|x| x.address.clone());
        drop(all);
        *self.selected.lock().unwrap() = next;
        if let Some(s) = self.watchers.lock().unwrap().remove(&p.address) {
            s.store(true, Relaxed);
        }
        self.states.lock().unwrap().remove(&p.address);
        self.save();
        self.fill_list();
        self.fill_settings();
    }

    fn connect(&self) {
        let Some(p) = self.chosen() else { return };
        let state = self.state(&p.address);
        if !self.has_key() || matches!(state, State::Connected | State::Connecting) {
            return;
        }
        if state == State::Busy && !self.sure(format!("Another PC is connected to {}. Disconnect it and connect from here?", p.address)) {
            return;
        }
        *self.error.lock().unwrap() = match self.launch(&p) {
            Ok(()) => String::new(),
            Err(e) => format!("Could not start the connection: {e:#}"),
        };
        self.refresh();
    }

    /// Each connection is a program of its own, so closing this window or
    /// connecting to another PC does not touch it.
    fn launch(&self, p: &Pc) -> Result<()> {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let safe: String = p.address.chars().map(|c| if c.is_alphanumeric() || "-.".contains(c) { c } else { '_' }).collect();
        let log = std::env::temp_dir().join(format!("craftsec-{safe}.log"));
        let out = std::fs::File::create(&log).with_context(|| format!("writing {}", log.display()))?;
        let mut c = Command::new(std::env::current_exe()?);
        c.args(p.args()).arg("--key").arg(&self.key);
        if self.quiet {
            c.args(["--no-input", "--background"]);
        }
        let child = c.stdin(Stdio::null()).stderr(out.try_clone()?).stdout(out).creation_flags(CREATE_NO_WINDOW).spawn()?;
        unsafe {
            let _ = AllowSetForegroundWindow(child.id());
        }
        self.running.lock().unwrap().insert(p.address.clone(), (child, log));
        Ok(())
    }

    /// Notices connections that ended, and why.
    fn reap(&self) {
        let mut ended = vec![];
        self.running.lock().unwrap().retain(|a, (c, log)| match c.try_wait() {
            Ok(None) => true,
            r => {
                let good = matches!(r, Ok(Some(s)) if s.success());
                let text = if good { String::new() } else { failure(&std::fs::read_to_string(log).unwrap_or_default()) };
                ended.push((a.clone(), text));
                false
            }
        });
        for (a, text) in ended {
            self.states.lock().unwrap().insert(a.clone(), State::Checking);
            if !text.is_empty() {
                *self.error.lock().unwrap() = format!("{a}: {text}");
            }
        }
        self.refresh();
    }

    /// Takes the settings over from the controls.
    fn changed(&self, id: usize) {
        let pick = |id: usize| self.send(id, CB_GETCURSEL, 0, 0).max(0) as usize;
        let on = |id: usize| self.send(id, BM_GETCHECK, 0, 0) == 1;
        let Some(sel) = self.selected.lock().unwrap().clone() else { return };
        // The controls are read first: they answer through this window's thread.
        let (mode, rate, data) = (pick(MODE), pick(RATE), pick(DATA));
        let (full, sound, clipboard, diag) = (on(FULL), on(SOUND), on(CLIPBOARD), on(DIAG));
        if let Some(p) = self.pcs.lock().unwrap().iter_mut().find(|p| p.address == sel) {
            match id {
                MODE => {
                    if let Some(m) = MODES.get(mode) {
                        (p.fps, p.mbps) = (m.fps, m.mbps);
                    }
                }
                RATE => p.fps = FPS[rate.min(FPS.len() - 1)],
                DATA => p.mbps = MBPS[data.min(MBPS.len() - 1)],
                _ => (p.full, p.sound, p.clipboard, p.diag) = (full, sound, clipboard, diag),
            }
        }
        self.save();
        self.fill_settings();
    }

    // ---- what is shown

    fn fill_list(&self) {
        self.filling.store(true, Relaxed);
        let (pcs, sel) = (self.pcs.lock().unwrap().clone(), self.selected.lock().unwrap().clone());
        self.send(LIST, LVM_DELETEALLITEMS, 0, 0);
        for (i, p) in pcs.iter().enumerate() {
            let mut t = wide(&p.address);
            let it = LVITEMW { mask: LVIF_TEXT, iItem: i as i32, pszText: PWSTR(t.as_mut_ptr()), ..Default::default() };
            self.send(LIST, LVM_INSERTITEMW, 0, &it as *const _ as isize);
            if sel.as_ref() == Some(&p.address) {
                let both = LIST_VIEW_ITEM_STATE_FLAGS(LVIS_SELECTED.0 | LVIS_FOCUSED.0);
                let it = LVITEMW { state: both, stateMask: both, ..Default::default() };
                self.send(LIST, LVM_SETITEMSTATE, i, &it as *const _ as isize);
                self.send(LIST, LVM_ENSUREVISIBLE, i, 0);
            }
        }
        self.filling.store(false, Relaxed);
        self.refresh();
    }

    fn fill_settings(&self) {
        self.filling.store(true, Relaxed);
        let p = self.chosen();
        let q = p.clone().unwrap_or(Pc::new(""));
        let nearest = |all: &[u32], v: u32| (0..all.len()).min_by_key(|i| all[*i].abs_diff(v)).unwrap_or(0);
        self.send(MODE, CB_SETCURSEL, q.mode(), 0);
        self.send(RATE, CB_SETCURSEL, if q.fps == 0 { 0 } else { 1 + nearest(&FPS[1..], q.fps) }, 0);
        self.send(DATA, CB_SETCURSEL, nearest(&MBPS, q.mbps), 0);
        for (id, on) in [(FULL, q.full), (SOUND, q.sound), (CLIPBOARD, q.clipboard), (DIAG, q.diag)] {
            self.send(id, BM_SETCHECK, on as usize, 0);
        }
        for id in [MODE, RATE, DATA, FULL, SOUND, CLIPBOARD, DIAG, REMOVE] {
            self.enable(id, p.is_some());
        }
        let small = if q.mbps * 1000 < SLOW_KBPS { " Sound is compressed." } else { "" };
        let own = format!("Your own mix.{small}");
        self.say(ABOUT, if p.is_none() { "" } else { MODES.get(q.mode()).map_or(own.as_str(), |m| m.about) });
        self.filling.store(false, Relaxed);
        self.refresh();
    }

    /// Everything that changes by itself.
    fn refresh(&self) {
        let pcs = self.pcs.lock().unwrap().clone();
        for (i, p) in pcs.iter().enumerate() {
            let new = self.state(&p.address).text();
            let mut b = [0u16; 128];
            let mut it = LVITEMW { iSubItem: 1, pszText: PWSTR(b.as_mut_ptr()), cchTextMax: 128, ..Default::default() };
            self.send(LIST, LVM_GETITEMTEXTW, i, &mut it as *mut _ as isize);
            if crate::gfx::wide_str(&b) != new {
                let mut t = wide(&new);
                it.pszText = PWSTR(t.as_mut_ptr());
                self.send(LIST, LVM_SETITEMTEXTW, i, &it as *const _ as isize);
            }
        }
        let (p, key) = (self.chosen(), self.has_key());
        let state = p.as_ref().map(|p| self.state(&p.address));
        let title = match (&p, &state) {
            (Some(p), Some(State::Ready(n, _))) if !n.is_empty() && !n.eq_ignore_ascii_case(&p.address) => {
                format!("{} ({n})", p.address)
            }
            (Some(p), _) => p.address.clone(),
            _ => "No PC chosen".into(),
        };
        self.say(TITLE, &title);
        let busy = matches!(state, Some(State::Connected | State::Connecting));
        self.enable(CONNECT, p.is_some() && key && !busy);
        self.say(CONNECT, match state {
            Some(State::Connected) => "Connected",
            Some(State::Connecting) => "Connecting...",
            _ => "Connect",
        });
        let error = self.error.lock().unwrap().clone();
        self.say(MESSAGE, &if !key {
            "This PC has no craftsec.key. Copy it here from a PC that has one, next to craftsec.exe. \
             If this is your first PC, create a key and copy it to the others."
                .to_string()
        } else if !error.is_empty() {
            error
        } else if pcs.is_empty() {
            "Type the name or IP address of the PC you want to control, and press Add.".into()
        } else {
            state.map_or("", |s| s.advice()).to_string()
        });
        unsafe {
            let _ = ShowWindow(self.at(NEW_KEY), if key { SW_HIDE } else { SW_SHOWNA });
        }
        let me = crate::host::pc_name();
        self.say(THIS_PC, &match crate::service::state() {
            crate::service::State::Running => format!("This PC ({me}) is shared: others with your key can control it."),
            crate::service::State::Stopped => format!("This PC ({me}) is not shared right now. \"craftsec start\" shares it again."),
            crate::service::State::NotInstalled => {
                format!("This PC ({me}) is not shared. To control it from others: \"craftsec install\" as administrator.")
            }
        });
    }
}

/// The reason in a failed connection's output.
fn failure(out: &str) -> String {
    let line = out.lines().rev().find_map(|l| l.strip_prefix("Error: ")).unwrap_or("the connection ended unexpectedly");
    let mut c = line.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().collect::<String>() + c.as_str()) + "."
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn text_of(h: HWND) -> String {
    let mut b = [0u16; 1024];
    let n = unsafe { GetWindowTextW(h, &mut b) };
    String::from_utf16_lossy(&b[..n.max(0) as usize])
}

// -------------------------------------------------------------------- window

/// Client area at 96 dpi.
const SIZE: (i32, i32) = (690, 452);

/// Class, text, style, id, and place at 96 dpi.
type Control = (PCWSTR, &'static str, i32, usize, [i32; 4]);

fn controls() -> Vec<Control> {
    let (edit, button, label, combo) = (w!("EDIT"), w!("BUTTON"), w!("STATIC"), w!("COMBOBOX"));
    let tab = WS_TABSTOP.0 as i32;
    let check = BS_AUTOCHECKBOX | tab;
    let drop = CBS_DROPDOWNLIST | tab | WS_VSCROLL.0 as i32;
    const PLAIN: i32 = 0x80; // SS_NOPREFIX
    vec![
        (edit, "", ES_AUTOHSCROLL | tab, ADDRESS, [16, 16, 246, 25]),
        (button, "Add", tab, ADD, [270, 15, 80, 27]),
        (w!("SysListView32"), "", (LVS_REPORT | LVS_SINGLESEL | LVS_SHOWSELALWAYS) as i32 | tab, LIST, [16, 52, 334, 290]),
        (button, "Remove", tab, REMOVE, [16, 350, 80, 27]),
        (label, "", PLAIN | 0x4000, TITLE, [374, 14, 300, 28]),
        (label, "Quality", PLAIN, LABELS, [374, 52, 300, 18]),
        (combo, "", drop, MODE, [374, 70, 300, 300]),
        (label, "Frame rate limit", PLAIN, LABELS + 1, [374, 104, 145, 18]),
        (combo, "", drop, RATE, [374, 122, 145, 300]),
        (label, "Data limit", PLAIN, LABELS + 2, [529, 104, 145, 18]),
        (combo, "", drop, DATA, [529, 122, 145, 300]),
        (label, "", PLAIN, ABOUT, [374, 154, 300, 36]),
        (button, "Full screen", check, FULL, [374, 198, 300, 22]),
        (button, "Play its sound here", check, SOUND, [374, 222, 300, 22]),
        (button, "Share the clipboard", check, CLIPBOARD, [374, 246, 300, 22]),
        (button, "Show diagnostics (Ctrl+Alt+Shift+D)", check, DIAG, [374, 270, 300, 22]),
        (button, "Connect", BS_DEFPUSHBUTTON | tab, CONNECT, [374, 306, 300, 36]),
        (button, "Create a key", tab, NEW_KEY, [584, 386, 90, 27]),
        (label, "", PLAIN, MESSAGE, [16, 386, 560, 34]),
        (label, "", PLAIN, THIS_PC, [16, 426, 658, 18]),
    ]
}

/// Sizes everything for the monitor the window is on.
unsafe fn arrange(a: &App, dpi: i32) {
    let s = |v: i32| v * dpi / 96;
    let font = |size: i32, weight: i32| {
        CreateFontW(
            -s(size), 0, 0, 0, weight, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0,
            w!("Segoe UI"),
        )
    };
    let (normal, large) = (font(12, 400), font(18, 600));
    for (_, _, _, id, [x, y, w, h]) in controls() {
        let f = if id == TITLE { large } else { normal };
        a.send(id, WM_SETFONT, f.0 as usize, 1);
        let _ = SetWindowPos(a.at(id), None, s(x), s(y), s(w), s(h), SWP_NOZORDER | SWP_NOACTIVATE);
    }
    for (i, w) in [150, 178].into_iter().enumerate() {
        a.send(LIST, LVM_SETCOLUMNWIDTH, i, s(w) as isize);
    }
    let old = std::mem::replace(&mut *a.fonts.lock().unwrap(), vec![normal.0 as isize, large.0 as isize]);
    for f in old {
        let _ = DeleteObject(HFONT(f as *mut _).into());
    }
}

unsafe fn create(a: &'static App) -> Result<HWND> {
    let inst = GetModuleHandleW(None)?;
    let _ = InitCommonControlsEx(&INITCOMMONCONTROLSEX {
        dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
    });
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: inst.into(),
        lpszClassName: CLASS,
        hbrBackground: GetSysColorBrush(COLOR_WINDOW),
        hCursor: LoadCursorW(None, IDC_ARROW)?,
        hIcon: app_icon(),
        ..Default::default()
    };
    RegisterClassW(&wc);
    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
    let ex = if a.quiet { WS_EX_NOACTIVATE } else { WINDOW_EX_STYLE(0) };
    let h = CreateWindowExW(ex, CLASS, w!("craftsec"), style, CW_USEDEFAULT, CW_USEDEFAULT, 100, 100, None, None, Some(inst.into()), None)?;
    a.window.store(h.0 as isize, Relaxed);
    let mut made = HashMap::new();
    for (class, text, style, id, _) in controls() {
        let border = if id == ADDRESS || id == LIST { WS_BORDER } else { WINDOW_STYLE(0) };
        let shown = if id == NEW_KEY { WINDOW_STYLE(0) } else { WS_VISIBLE };
        let c = CreateWindowExW(
            WINDOW_EX_STYLE(0), class, &HSTRING::from(text), WINDOW_STYLE(style as u32) | WS_CHILD | shown | border, 0, 0, 0, 0,
            Some(h), Some(HMENU(id as *mut _)), Some(inst.into()), None,
        )?;
        made.insert(id, c.0 as isize);
    }
    let _ = a.controls.set(made);
    let _ = SetWindowTheme(a.at(LIST), w!("Explorer"), PCWSTR::null());
    let ext = LVS_EX_FULLROWSELECT | LVS_EX_DOUBLEBUFFER;
    a.send(LIST, LVM_SETEXTENDEDLISTVIEWSTYLE, ext as usize, ext as isize);
    for (i, t) in ["PC", "State"].into_iter().enumerate() {
        let mut t = wide(t);
        let c = LVCOLUMNW { mask: LVCF_TEXT, pszText: PWSTR(t.as_mut_ptr()), ..Default::default() };
        a.send(LIST, LVM_INSERTCOLUMNW, i, &c as *const _ as isize);
    }
    let hint = wide("Name or IP address of a PC");
    a.send(ADDRESS, EM_SETCUEBANNER, 1, hint.as_ptr() as isize);
    let item = |id: usize, s: &str| a.send(id, CB_ADDSTRING, 0, wide(s).as_ptr() as isize);
    for name in MODES.iter().map(|m| m.name).chain(["Your own mix"]) {
        item(MODE, name);
    }
    for f in FPS {
        item(RATE, &if f == 0 { "Same as this monitor".into() } else { format!("{f} per second") });
    }
    for m in MBPS {
        item(DATA, &format!("{m} Mbit/s"));
    }

    let dpi = GetDpiForWindow(h).max(96) as i32;
    let mut r = RECT { left: 0, top: 0, right: SIZE.0 * dpi / 96, bottom: SIZE.1 * dpi / 96 };
    windows::Win32::UI::HiDpi::AdjustWindowRectExForDpi(&mut r, style, false, ex, dpi as u32)?;
    SetWindowPos(h, None, 0, 0, r.right - r.left, r.bottom - r.top, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE)?;
    arrange(a, dpi);
    Ok(h)
}

const CLASS: PCWSTR = w!("craftsec-pcs");

pub fn app_icon() -> HICON {
    unsafe {
        let inst = GetModuleHandleW(None).unwrap_or_default();
        LoadIconW(Some(inst.into()), PCWSTR(1 as *const u16)).unwrap_or_default()
    }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(a) = APP.get().filter(|a| a.controls.get().is_some()) else { return DefWindowProcW(h, msg, wp, lp) };
    match msg {
        WM_COMMAND => {
            let (id, code) = (wp.0 & 0xFFFF, (wp.0 >> 16) as u32);
            let filling = a.filling.load(Relaxed);
            match (id, code) {
                (CONNECT, _) if GetFocus() == a.at(ADDRESS) && !text_of(a.at(ADDRESS)).trim().is_empty() => a.add(),
                (CONNECT, _) => a.connect(),
                (ADD, BN_CLICKED) => a.add(),
                (REMOVE, BN_CLICKED) => a.remove(),
                (NEW_KEY, BN_CLICKED) => {
                    if let Err(e) = net::generate_key(&a.key) {
                        *a.error.lock().unwrap() = format!("{e:#}");
                    }
                    a.refresh();
                }
                (MODE | RATE | DATA, CBN_SELCHANGE) if !filling => a.changed(id),
                (FULL | SOUND | CLIPBOARD | DIAG, BN_CLICKED) if !filling => a.changed(id),
                _ => {}
            }
        }
        WM_NOTIFY => {
            let n = &*(lp.0 as *const NMHDR);
            if n.idFrom != LIST {
                return DefWindowProcW(h, msg, wp, lp);
            }
            match n.code {
                NM_DBLCLK if (*(lp.0 as *const NMITEMACTIVATE)).iItem >= 0 => a.connect(),
                LVN_KEYDOWN if (*(lp.0 as *const NMLVKEYDOWN)).wVKey == VK_DELETE.0 => a.remove(),
                LVN_ITEMCHANGED if !a.filling.load(Relaxed) => {
                    let i = a.send(LIST, LVM_GETNEXTITEM, usize::MAX, LVNI_SELECTED as isize);
                    let new = a.pcs.lock().unwrap().get(i as usize).map(|p| p.address.clone());
                    let old = std::mem::replace(&mut *a.selected.lock().unwrap(), new.clone());
                    if old != new {
                        a.error.lock().unwrap().clear();
                        a.fill_settings();
                    }
                }
                NM_CUSTOMDRAW => {
                    let d = &mut *(lp.0 as *mut NMLVCUSTOMDRAW);
                    let stage = d.nmcd.dwDrawStage;
                    if stage == CDDS_PREPAINT {
                        return LRESULT(CDRF_NOTIFYITEMDRAW as isize);
                    } else if stage == CDDS_ITEMPREPAINT {
                        return LRESULT(CDRF_NOTIFYSUBITEMDRAW as isize);
                    } else if stage.0 == CDDS_ITEMPREPAINT.0 | CDDS_SUBITEM.0 {
                        let pc = a.pcs.lock().unwrap().get(d.nmcd.dwItemSpec).map(|p| p.address.clone());
                        d.clrText = match pc {
                            Some(p) if d.iSubItem == 1 => a.state(&p).colour(),
                            _ => COLORREF(0),
                        };
                        return LRESULT(CDRF_NEWFONT as isize);
                    }
                }
                _ => {}
            }
        }
        WM_STATE => a.refresh(),
        WM_TIMER => a.reap(),
        WM_CTLCOLORSTATIC => {
            let c = HWND(lp.0 as *mut _);
            let quiet = c == a.at(ABOUT) || c == a.at(THIS_PC) || (LABELS..LABELS + 3).any(|i| c == a.at(i));
            let dc = HDC(wp.0 as *mut _);
            SetTextColor(dc, COLORREF(if quiet { 0x606060 } else { 0x202020 }));
            SetBkMode(dc, TRANSPARENT);
            return LRESULT(GetSysColorBrush(COLOR_WINDOW).0 as isize);
        }
        WM_DPICHANGED => {
            let r = &*(lp.0 as *const RECT);
            let _ = SetWindowPos(h, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            arrange(a, (wp.0 & 0xFFFF) as i32);
        }
        WM_DESTROY => PostQuitMessage(0),
        _ => return DefWindowProcW(h, msg, wp, lp),
    }
    LRESULT(0)
}

/// Starts the window as a program of its own, so that the terminal it came
/// from is free again, or closes if there was none.
pub fn detach() -> Result<()> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 8;
    let c = Command::new(std::env::current_exe()?)
        .arg("gui")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(DETACHED_PROCESS)
        .spawn()?;
    unsafe {
        let _ = AllowSetForegroundWindow(c.id());
    }
    Ok(())
}

pub fn run(key: PathBuf, file: PathBuf, quiet: bool) -> Result<()> {
    unsafe {
        use windows::Win32::System::Threading::*;
        let _ = SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS);
        if let Ok(h) = FindWindowW(CLASS, None) {
            if !quiet {
                let _ = ShowWindow(h, SW_RESTORE);
                let _ = SetForegroundWindow(h);
                return Ok(());
            }
        }
    }
    let pcs: Vec<Pc> = std::fs::read_to_string(&file).unwrap_or_default().lines().filter_map(Pc::parse).collect();
    let selected = Mutex::new(pcs.first().map(|p| p.address.clone()));
    let app = App {
        file, key, quiet, selected, pcs: Mutex::new(pcs), states: Default::default(), running: Default::default(),
        watchers: Default::default(), error: Default::default(), filling: AtomicBool::new(false), window: AtomicIsize::new(0),
        controls: OnceLock::new(), fonts: Default::default(),
    };
    APP.set(app).ok().context("the window is already open")?;
    let a = APP.get().unwrap();
    unsafe {
        let h = create(a)?;
        a.fill_list();
        a.fill_settings();
        let all = a.pcs.lock().unwrap().clone();
        all.iter().for_each(|p| a.watch(p.address.clone()));
        SetTimer(Some(h), POLL, 500, None);
        let _ = ShowWindow(h, if quiet { SW_SHOWNOACTIVATE } else { SW_SHOW });
        if !quiet {
            let _ = SetForegroundWindow(h);
            let _ = SetFocus(Some(a.at(if all.is_empty() { ADDRESS } else { LIST })));
        }
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).as_bool() {
            if !IsDialogMessageW(h, &m).as_bool() {
                let _ = TranslateMessage(&m);
                DispatchMessageW(&m);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_saving() {
        let p = Pc { address: "PC-1:47811".into(), fps: 30, mbps: 10, full: false, sound: false, clipboard: true, diag: true };
        assert_eq!(Pc::parse(&p.line()), Some(p.clone()));
        assert_eq!(Pc::parse("PC-2"), Some(Pc::new("PC-2")));
        // Edited by hand, or written by another version.
        let odd = Pc::parse("  PC-3 fps=9999 mbps=0 colour=5 sound=x junk full=0").unwrap();
        assert_eq!(odd, Pc { fps: 500, mbps: 1, full: false, ..Pc::new("PC-3") });
        assert_eq!(Pc::parse("# note"), None);
        assert_eq!(Pc::parse("   "), None);
    }

    #[test]
    fn options_match_what_was_chosen() {
        assert_eq!(Pc::new("A").args(), ["connect", "A", "--mbps", "80"]);
        let p = Pc { address: "B".into(), fps: 30, mbps: 10, full: false, sound: false, clipboard: false, diag: true };
        let want = "connect B --mbps 10 --fps 30 --windowed --no-sound --no-clipboard --diag";
        assert_eq!(p.args().join(" "), want);
    }

    #[test]
    fn modes_are_offered_and_recognised() {
        for (i, m) in MODES.iter().enumerate() {
            assert!(FPS.contains(&m.fps) && MBPS.contains(&m.mbps), "{}", m.name);
            assert_eq!(Pc { fps: m.fps, mbps: m.mbps, ..Pc::new("x") }.mode(), i);
            assert_eq!(m.about.contains("compressed"), m.mbps * 1000 < SLOW_KBPS, "{}", m.name);
        }
        assert_eq!(MODES[Pc::new("x").mode()].name, "Standard, for a cable");
        assert_eq!(Pc { fps: 90, ..Pc::new("x") }.mode(), MODES.len());
    }

    #[test]
    fn addresses_and_errors() {
        for good in ["PC-NAME", "192.168.1.20", "10.0.0.2:47811", "kuchy\u{148}"] {
            assert!(valid(good), "{good}");
        }
        for bad in ["", "two words", "--fps", "#x", "a\nb"] {
            assert!(!valid(bad), "{bad}");
        }
        assert_eq!(failure("Connected\nError: no answer from X"), "No answer from X.");
        assert_eq!(failure(""), "The connection ended unexpectedly.");
    }
}
