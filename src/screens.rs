//! Keeps a virtual display out of the way. It is there for hosts without a
//! monitor; next to a real one it only hides windows from whoever sits there.
//!
//! The driver stays on: the virtual display is taken off the desktop while a
//! monitor is connected, and Windows itself brings it back when none is left.
//! Windows are put back to where they were when the same monitors return.

use crate::gfx::wide_str;
use crate::input::attach_input_desktop;
use anyhow::{ensure, Context, Result};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::time::{Duration, Instant};
use windows::core::BOOL;
use windows::Win32::Devices::Display::*;
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, HWND, LPARAM, LUID, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::DISPLAYCONFIG_PATH_ACTIVE;
use windows::Win32::System::StationsAndDesktops::*;
use windows::Win32::UI::WindowsAndMessaging::*;

type Paths = Vec<DISPLAYCONFIG_PATH_INFO>;
type Modes = Vec<DISPLAYCONFIG_MODE_INFO>;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Real,
    Virtual,
    /// Remote Desktop, or the placeholder Windows shows without any monitor.
    Other,
}

/// Drivers for virtual displays are installed by hand and hang off the root of
/// the device tree; graphics cards and USB adapters sit on a bus.
fn kind(adapter: &str, monitor: &str) -> Kind {
    let (a, m) = (adapter.to_lowercase(), monitor.to_lowercase());
    if m.is_empty() || m.contains("default_monitor") || a.contains("swd#") {
        Kind::Other
    } else if a.contains("root#") {
        Kind::Virtual
    } else {
        Kind::Real
    }
}

#[derive(Clone, PartialEq, Debug)]
struct Screen {
    path: String,
    kind: Kind,
    active: bool,
}

fn header(r#type: DISPLAYCONFIG_DEVICE_INFO_TYPE, size: usize, adapter: LUID, id: u32) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER { r#type, size: size as u32, adapterId: adapter, id }
}

/// Device paths of the graphics card and of the monitor.
fn names(t: &DISPLAYCONFIG_PATH_TARGET_INFO) -> (String, String) {
    let mut a = DISPLAYCONFIG_ADAPTER_NAME::default();
    let mut m = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
    a.header = header(DISPLAYCONFIG_DEVICE_INFO_GET_ADAPTER_NAME, std::mem::size_of_val(&a), t.adapterId, t.id);
    m.header = header(DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME, std::mem::size_of_val(&m), t.adapterId, t.id);
    unsafe {
        DisplayConfigGetDeviceInfo(&mut a.header);
        DisplayConfigGetDeviceInfo(&mut m.header);
    }
    (wide_str(&a.adapterDevicePath), wide_str(&m.monitorDevicePath))
}

fn target_kind(t: &DISPLAYCONFIG_PATH_TARGET_INFO) -> Kind {
    let (a, m) = names(t);
    kind(&a, &m)
}

fn query(flags: QUERY_DISPLAY_CONFIG_FLAGS) -> Result<(Paths, Modes)> {
    // The displays may change between the two calls.
    for _ in 0..5 {
        let (mut np, mut nm) = (0, 0);
        unsafe {
            GetDisplayConfigBufferSizes(flags, &mut np, &mut nm).ok()?;
            let mut p = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
            let mut m = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
            let r = QueryDisplayConfig(flags, &mut np, p.as_mut_ptr(), &mut nm, m.as_mut_ptr(), None);
            if r == ERROR_INSUFFICIENT_BUFFER {
                continue;
            }
            r.ok()?;
            p.truncate(np as usize);
            m.truncate(nm as usize);
            return Ok((p, m));
        }
    }
    anyhow::bail!("the displays keep changing")
}

/// Every connected display, on the desktop or not.
fn screens() -> Result<Vec<Screen>> {
    let mut v: Vec<Screen> = vec![];
    for p in query(QDC_ALL_PATHS)?.0 {
        let active = p.flags & DISPLAYCONFIG_PATH_ACTIVE != 0;
        if !active && !p.targetInfo.targetAvailable.as_bool() {
            continue;
        }
        let (adapter, path) = names(&p.targetInfo);
        match v.iter_mut().find(|s| s.path == path) {
            Some(s) => s.active |= active,
            None => v.push(Screen { kind: kind(&adapter, &path), path, active }),
        }
    }
    Ok(v)
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Fix {
    /// A monitor and the virtual display share the desktop: drop the latter.
    VirtualOff,
    /// A connected monitor is dark, or nothing is on at all.
    AllOn,
}

fn needed(s: &[Screen]) -> Option<Fix> {
    let on = |k| s.iter().any(|s| s.kind == k && s.active);
    let there = |k| s.iter().any(|s| s.kind == k);
    match (there(Kind::Real), on(Kind::Real), there(Kind::Virtual), on(Kind::Virtual)) {
        (_, true, _, true) => Some(Fix::VirtualOff),
        (true, false, _, true) | (false, _, true, false) => Some(Fix::AllOn),
        _ => None,
    }
}

/// The desktop in use without the paths that `keep` refuses. One of the others
/// has to be at 0,0, which makes it the main display.
fn without(paths: &Paths, modes: &Modes, keep: impl Fn(&DISPLAYCONFIG_PATH_INFO) -> bool) -> Result<(Paths, Modes)> {
    let (mut ps, mut ms): (Paths, Modes) = (vec![], vec![]);
    // Mirrored displays share a source, so the same mode may come up twice.
    let mut moved: HashMap<u32, u32> = HashMap::new();
    let mut take = |i: u32| -> Result<u32> {
        if let Some(n) = moved.get(&i) {
            return Ok(*n);
        }
        ms.push(*modes.get(i as usize).context("a display without a mode")?);
        moved.insert(i, ms.len() as u32 - 1);
        Ok(ms.len() as u32 - 1)
    };
    for p in paths.iter().filter(|p| keep(p)) {
        let mut p = *p;
        unsafe {
            p.sourceInfo.Anonymous.modeInfoIdx = take(p.sourceInfo.Anonymous.modeInfoIdx)?;
            p.targetInfo.Anonymous.modeInfoIdx = take(p.targetInfo.Anonymous.modeInfoIdx)?;
        }
        ps.push(p);
    }
    ensure!(!ps.is_empty(), "no display would be left");
    let sources = || ms.iter().filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE);
    let at = |m: &DISPLAYCONFIG_MODE_INFO| unsafe { m.Anonymous.sourceMode.position };
    // The nearest one to the old main display takes its place.
    let o = sources().map(at).min_by_key(|p| p.x.abs() as i64 + p.y.abs() as i64).context("no display has a place")?;
    for m in ms.iter_mut().filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE) {
        unsafe {
            m.Anonymous.sourceMode.position.x -= o.x;
            m.Anonymous.sourceMode.position.y -= o.y;
        }
    }
    Ok((ps, ms))
}

/// `how` is SDC_APPLY, or SDC_VALIDATE to only ask whether it would work.
fn apply(fix: Fix, how: SET_DISPLAY_CONFIG_FLAGS) -> Result<()> {
    let r = match fix {
        Fix::VirtualOff => {
            let (p, m) = query(QDC_ONLY_ACTIVE_PATHS)?;
            let (p, m) = without(&p, &m, |p| target_kind(&p.targetInfo) != Kind::Virtual)?;
            // Saved, so that Windows does the same by itself the next time these
            // displays are connected together.
            let save = if how == SDC_APPLY { SDC_SAVE_TO_DATABASE } else { SET_DISPLAY_CONFIG_FLAGS(0) };
            unsafe { SetDisplayConfig(Some(&p), Some(&m), how | save | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES) }
        }
        Fix::AllOn => unsafe { SetDisplayConfig(None, None, how | SDC_TOPOLOGY_EXTEND) },
    };
    ensure!(r == 0, "{}", std::io::Error::from_raw_os_error(r));
    Ok(())
}

/// Where a window is.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Place {
    hwnd: isize,
    /// Handles get used again; this tells whether it is still the same window.
    owner: (u32, u32),
    show: u32,
    normal: RECT,
    /// Differs from `normal` for windows snapped to a side.
    actual: RECT,
}

fn owner(h: HWND) -> (u32, u32) {
    let mut pid = 0;
    let tid = unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    (tid, pid)
}

fn place(h: HWND) -> Option<Place> {
    let mut w = WINDOWPLACEMENT { length: std::mem::size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
    let mut r = RECT::default();
    unsafe {
        GetWindowPlacement(h, &mut w).ok()?;
        GetWindowRect(h, &mut r).ok()?;
    }
    Some(Place { hwnd: h.0 as isize, owner: owner(h), show: w.showCmd, normal: w.rcNormalPosition, actual: r })
}

/// Program windows, topmost first.
fn windows_now() -> Vec<Place> {
    unsafe extern "system" fn each(h: HWND, v: LPARAM) -> BOOL {
        let v = &mut *(v.0 as *mut Vec<Place>);
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut _ as *mut _, 4);
        let mut class = [0u16; 64];
        GetClassNameW(h, &mut class);
        let shell = ["Progman", "WorkerW", "Shell_TrayWnd", "Shell_SecondaryTrayWnd"].contains(&wide_str(&class).as_str());
        if IsWindowVisible(h).as_bool() && cloaked == 0 && !shell {
            v.extend(place(h));
        }
        true.into()
    }
    let mut v: Vec<Place> = vec![];
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut v as *mut _ as isize));
    }
    v
}

/// Puts windows back. Returns how many were elsewhere.
fn put_back(all: &[Place]) -> usize {
    let mut n = 0;
    // From the bottom, because showing a window may raise it.
    for want in all.iter().rev() {
        let h = HWND(want.hwnd as *mut _);
        let Some(now) = place(h).filter(|p| p != want && p.owner == want.owner) else { continue };
        n += 1;
        let max = want.show == SW_SHOWMAXIMIZED.0 as u32;
        let min = want.show == SW_SHOWMINIMIZED.0 as u32;
        let mut w = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            // A hung program must not hold us up.
            flags: WPF_ASYNCWINDOWPLACEMENT,
            rcNormalPosition: want.normal,
            ptMinPosition: windows::Win32::Foundation::POINT { x: -1, y: -1 },
            ptMaxPosition: windows::Win32::Foundation::POINT { x: -1, y: -1 },
            ..Default::default()
        };
        unsafe {
            if min {
                w.showCmd = SW_SHOWMINNOACTIVE.0 as u32;
                let _ = SetWindowPlacement(h, &w);
                continue;
            }
            // A maximised window changes the monitor only by way of its normal size.
            if !max || now.actual != want.actual {
                w.showCmd = SW_SHOWNOACTIVATE.0 as u32;
                let _ = SetWindowPlacement(h, &w);
            }
            if max {
                w.showCmd = SW_SHOWMAXIMIZED.0 as u32;
                let _ = SetWindowPlacement(h, &w);
            } else {
                let r = want.actual;
                let f = SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS;
                let _ = SetWindowPos(h, None, r.left, r.top, r.right - r.left, r.bottom - r.top, f);
            }
        }
    }
    n
}

type Monitors = BTreeSet<String>;

/// Remembers the windows for each combination of monitors.
#[derive(Default)]
struct Layouts {
    now: Monitors,
    since: Option<Instant>,
    /// The latest looks, newest last.
    recent: VecDeque<(Instant, Vec<Place>)>,
    saved: HashMap<Monitors, Vec<Place>>,
    /// Times left to put windows back: some move again when the scale changes.
    restore: u32,
}

impl Layouts {
    /// Windows needs a moment to move everything after a change.
    const SETTLE: Duration = Duration::from_millis(1500);

    /// Returns windows to put back, if any.
    fn step(&mut self, t: Instant, on: Monitors, look: impl FnOnce() -> Vec<Place>) -> Option<&[Place]> {
        if on.is_empty() {
            return None;
        }
        if on != self.now {
            // The last look may already have seen windows on the move.
            let old = self.recent.iter().rev().find(|(at, _)| t - *at >= Self::SETTLE).or(self.recent.front());
            if let Some((_, l)) = old {
                self.saved.insert(std::mem::take(&mut self.now), l.clone());
            }
            self.recent.clear();
            self.restore = if self.saved.contains_key(&on) { 2 } else { 0 };
            (self.now, self.since) = (on, Some(t));
            return None;
        }
        if self.since.is_some_and(|s| t - s < Self::SETTLE) {
            return None;
        }
        if self.restore > 0 {
            self.restore -= 1;
            return self.saved.get(&self.now).map(|v| v.as_slice());
        }
        self.recent.push_back((t, look()));
        if self.recent.len() > 4 {
            self.recent.pop_front();
        }
        None
    }
}

/// Runs for as long as this PC is shared.
pub fn watch() {
    // Windows of programs live here, also while the lock screen shows another
    // desktop.
    unsafe {
        if let Ok(d) = OpenDesktopW(windows::core::w!("Default"), DESKTOP_CONTROL_FLAGS(0), false, 0x1000_0000) {
            let _ = SetThreadDesktop(d);
        }
    }
    let mut layouts = Layouts::default();
    let mut wrong: Option<(Fix, u32)> = None;
    let mut said = String::new();
    loop {
        std::thread::sleep(Duration::from_secs(1));
        // Fails while Remote Desktop has this PC.
        let Ok(s) = screens() else { continue };
        let fix = needed(&s);
        wrong = fix.map(|f| (f, wrong.filter(|w| w.0 == f).map_or(1, |w| w.1 + 1)));
        // Windows may be about to do it by itself. After three attempts, leave
        // it until something changes.
        if let Some((f, n)) = wrong.filter(|w| w.1 % 10 == 3 && w.1 < 30) {
            // Only allowed from the desktop that is showing.
            let r = std::thread::spawn(move || {
                attach_input_desktop();
                apply(f, SDC_APPLY)
            });
            let text = match (r.join().unwrap(), f) {
                (Ok(()), Fix::VirtualOff) => "A monitor is connected, so the virtual display is off.".into(),
                (Ok(()), Fix::AllOn) => "Turned on a display that was connected but dark.".into(),
                (Err(e), _) => format!("The displays cannot be changed: {e:#}"),
            };
            if n == 3 || text != said {
                println!("{text}");
                said = text;
            }
            continue;
        }
        let on = s.iter().filter(|s| s.active && s.kind != Kind::Other).map(|s| s.path.clone()).collect();
        if let Some(all) = layouts.step(Instant::now(), on, windows_now) {
            let n = put_back(all);
            if n > 0 {
                println!("Put {n} windows back to where they were with these monitors.");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_virtual_displays_from_monitors() {
        let nv = r"\\?\PCI#VEN_10DE&DEV_1B82&SUBSYS_C3071462&REV_A1#4&b77c4c1&0&0008#{5b45201d-f2f2-4f3b-85bb-30ff1f953599}";
        let vdd = r"\\?\ROOT#DISPLAY#0000#{5b45201d-f2f2-4f3b-85bb-30ff1f953599}";
        let rdp = r"\\?\SWD#RemoteDisplayEnum#RdpIdd_IndirectDisplay&SessionId_0002#{5b45201d}";
        let usb = r"\\?\USB#VID_17E9&PID_4301#1#{5b45201d}";
        assert_eq!(kind(nv, r"\\?\DISPLAY#SAM71AA#5&33d50298&0&UID4353#{e6f07b5f}"), Kind::Real);
        assert_eq!(kind(usb, r"\\?\DISPLAY#DEL1234#5&1&0&UID1#{e6f07b5f}"), Kind::Real);
        assert_eq!(kind(vdd, r"\\?\DISPLAY#MTT1337#1&28a6823a&0&UID256#{e6f07b5f}"), Kind::Virtual);
        assert_eq!(kind(nv, r"\\?\DISPLAY#Default_Monitor#1&1f0c3c2f&0&UID256#{e6f07b5f}"), Kind::Other);
        assert_eq!(kind(nv, ""), Kind::Other);
        assert_eq!(kind(rdp, r"\\?\DISPLAY#MS_0001#1#{e6f07b5f}"), Kind::Other);
    }

    #[test]
    fn a_virtual_display_only_without_a_monitor() {
        let s = |kind, active| Screen { path: String::new(), kind, active };
        use Kind::*;
        for (have, want) in [
            (vec![s(Real, true)], None),
            (vec![s(Real, true), s(Virtual, false)], None),
            (vec![s(Real, true), s(Real, false), s(Virtual, false)], None),
            (vec![s(Real, true), s(Virtual, true)], Some(Fix::VirtualOff)),
            (vec![s(Real, false), s(Virtual, true)], Some(Fix::AllOn)),
            (vec![s(Virtual, true)], None),
            (vec![s(Virtual, false)], Some(Fix::AllOn)),
            (vec![s(Other, true), s(Virtual, false)], Some(Fix::AllOn)),
            (vec![s(Other, true)], None),
            (vec![], None),
        ] {
            assert_eq!(needed(&have), want, "{have:?}");
        }
    }

    /// Paths with a source and a target mode each, at the given places.
    fn desk(at: &[(i32, i32)]) -> (Paths, Modes) {
        let (mut p, mut m): (Paths, Modes) = (vec![], vec![]);
        for (i, (x, y)) in at.iter().enumerate() {
            let mut path = DISPLAYCONFIG_PATH_INFO::default();
            path.targetInfo.id = i as u32;
            path.targetInfo.Anonymous.modeInfoIdx = m.len() as u32;
            path.sourceInfo.Anonymous.modeInfoIdx = m.len() as u32 + 1;
            p.push(path);
            m.push(DISPLAYCONFIG_MODE_INFO { infoType: DISPLAYCONFIG_MODE_INFO_TYPE_TARGET, id: i as u32, ..Default::default() });
            let mut s = DISPLAYCONFIG_MODE_INFO { infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, id: i as u32, ..Default::default() };
            s.Anonymous.sourceMode.position = windows::Win32::Foundation::POINTL { x: *x, y: *y };
            m.push(s);
        }
        (p, m)
    }

    #[test]
    fn the_monitor_becomes_the_main_display() {
        // The virtual display, first, was the main one between two monitors.
        let (p, m) = desk(&[(0, 0), (-1920, 100), (5120, 0)]);
        let (p, m) = without(&p, &m, |p| p.targetInfo.id != 0).unwrap();
        assert_eq!((p.len(), m.len()), (2, 4));
        let at: Vec<_> = p
            .iter()
            .map(|p| unsafe {
                let (s, t) = (m[p.sourceInfo.Anonymous.modeInfoIdx as usize], m[p.targetInfo.Anonymous.modeInfoIdx as usize]);
                assert_eq!((s.id, t.id), (p.targetInfo.id, p.targetInfo.id));
                (s.Anonymous.sourceMode.position.x, s.Anonymous.sourceMode.position.y)
            })
            .collect();
        assert_eq!(at, [(0, 0), (7040, -100)]);
        let (p, m) = desk(&[(0, 0)]);
        assert!(without(&p, &m, |_| false).is_err());
    }

    #[test]
    fn windows_return_with_their_monitors() {
        let set = |s: &str| Monitors::from([s.to_string()]);
        let look = |x| {
            let r = RECT { left: x, ..Default::default() };
            vec![Place { hwnd: 1, owner: (1, 1), show: 1, normal: r, actual: r }]
        };
        let (t0, mut l) = (Instant::now(), Layouts::default());
        let mut t = 0;
        let mut go = |l: &mut Layouts, on: &str, x: i32| {
            t += 1;
            l.step(t0 + Duration::from_secs(t), set(on), || look(x)).map(|p| p[0].normal.left)
        };
        for _ in 0..6 {
            assert_eq!(go(&mut l, "real", 10), None);
        }
        // Seen a moment before the change was: not to be remembered.
        assert_eq!(go(&mut l, "real", 99), None);
        for _ in 0..8 {
            assert_eq!(go(&mut l, "virtual", 20), None);
        }
        let back: Vec<_> = (0..6).filter_map(|_| go(&mut l, "real", 30)).collect();
        assert_eq!(back, [10, 10]);
        let again: Vec<_> = (0..6).filter_map(|_| go(&mut l, "virtual", 40)).collect();
        assert_eq!(again, [20, 20]);
    }

    /// Asks Windows, changes nothing.
    #[test]
    #[ignore = "needs a desktop; run with --ignored --nocapture"]
    fn what_this_pc_would_do() {
        let s = screens().unwrap();
        s.iter().for_each(|s| println!("{s:?}"));
        println!("needed: {:?}; {} windows", needed(&s), windows_now().len());
        if let Some(f) = needed(&s) {
            apply(f, SDC_VALIDATE).unwrap();
        }
    }

    /// Moves windows of its own only.
    #[test]
    #[ignore = "needs a desktop; run with --ignored"]
    fn real_windows_go_back() {
        use windows::core::w;
        let make = |style, x| unsafe {
            CreateWindowExW(WS_EX_NOACTIVATE, w!("STATIC"), w!("craftsec test"), WS_OVERLAPPEDWINDOW | style, x, 80, 400, 300, None, None, None, None)
                .unwrap()
        };
        let pump = || unsafe {
            let end = Instant::now() + Duration::from_millis(400);
            let mut m = MSG::default();
            while Instant::now() < end {
                while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&m);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let all = [make(WS_VISIBLE, 60), make(WS_VISIBLE | WS_MAXIMIZE, 100), make(WS_VISIBLE | WS_MINIMIZE, 140)];
        pump();
        let before: Vec<Place> = all.iter().map(|h| place(*h).unwrap()).collect();
        let seen = windows_now();
        assert!(before.iter().all(|b| seen.contains(b)), "not all windows are found");
        for h in all {
            unsafe {
                let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(h, None, 300, 200, 350, 250, SWP_NOZORDER | SWP_NOACTIVATE);
            }
        }
        pump();
        assert_eq!(put_back(&before), 3);
        pump();
        let after: Vec<Place> = all.iter().map(|h| place(*h).unwrap()).collect();
        all.iter().for_each(|h| unsafe { DestroyWindow(*h).unwrap() });
        assert_eq!(after, before);
    }
}
