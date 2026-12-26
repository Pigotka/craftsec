//! Host side of input: replays client events with SendInput, and reports the
//! mouse cursor's shape so the client can draw it with no added delay.

use crate::proto::Ev;
use std::collections::HashSet;
use windows::Win32::Foundation::{HANDLE, RECT};
use windows::Win32::Graphics::Gdi::{DeleteObject, GetBitmapBits, GetObjectW, BITMAP, HBITMAP};
use windows::Win32::System::StationsAndDesktops::*;
use windows::Win32::UI::Accessibility::MOUSEKEYS;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Marks our own synthetic events.
pub const INJECT_TAG: usize = 0xC7AF;

/// Follows the user onto the lock screen or a UAC prompt. Only succeeds there
/// when running as SYSTEM.
pub fn attach_input_desktop() -> bool {
    thread_local!(static OURS: std::cell::Cell<HDESK> = const { std::cell::Cell::new(HDESK(std::ptr::null_mut())) });
    unsafe {
        match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(0x1000_0000)) {
            Ok(d) => {
                let ok = SetThreadDesktop(d).is_ok();
                // Close whichever handle this thread no longer uses.
                let old = if ok { OURS.replace(d) } else { d };
                if !old.is_invalid() {
                    let _ = CloseDesktop(old);
                }
                ok
            }
            Err(_) => false,
        }
    }
}

pub fn key_input(vk: u16, scan: u16, ext: bool, down: bool) -> INPUT {
    // Pause and Num Lock share a scan code, and media keys may have none.
    let by_vk = scan == 0 || vk == VK_PAUSE.0 || vk == VK_NUMLOCK.0;
    let mut f = KEYBD_EVENT_FLAGS(0);
    if !by_vk {
        f |= KEYEVENTF_SCANCODE;
    }
    // Windows reports right Shift as extended, but it is not on the wire.
    if ext && vk != VK_RSHIFT.0 {
        f |= KEYEVENTF_EXTENDEDKEY;
    }
    if !down {
        f |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: VIRTUAL_KEY(vk), wScan: scan, dwFlags: f, time: 0, dwExtraInfo: INJECT_TAG },
        },
    }
}

fn mouse_input(dx: i32, dy: i32, data: i32, f: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT { dx, dy, mouseData: data as u32, dwFlags: f, time: 0, dwExtraInfo: INJECT_TAG },
        },
    }
}

/// Wakes a sleeping screen and has Windows draw it once, for a first picture.
pub fn wake_screen() {
    use windows::Win32::Graphics::Gdi::{RedrawWindow, RDW_ALLCHILDREN, RDW_INVALIDATE};
    unsafe {
        // One pixel there and back.
        let m = |dx| mouse_input(dx, 0, 0, MOUSEEVENTF_MOVE);
        SendInput(&[m(1), m(-1)], std::mem::size_of::<INPUT>() as i32);
        let _ = RedrawWindow(None, None, None, RDW_INVALIDATE | RDW_ALLCHILDREN);
    }
}

/// Pixel to the 0..65536 range SendInput uses, so that Windows rounds back to
/// exactly the same pixel.
pub fn normalize(p: i32, origin: i32, size: i32) -> i32 {
    let s = size.max(1) as i64;
    (((p - origin) as i64 * 65536 + s - 1) / s) as i32
}

pub struct Injector {
    pub rect: RECT,
    keys: HashSet<(u16, u16, bool)>,
    buttons: HashSet<u8>,
    /// Print events instead of replaying them (tests).
    dry: bool,
    /// Events Windows accepted and refused during this connection.
    done: u64,
    refused: u64,
}

impl Injector {
    pub fn new(dry: bool) -> Self {
        Injector { rect: RECT::default(), keys: HashSet::new(), buttons: HashSet::new(), dry, done: 0, refused: 0 }
    }

    pub fn apply(&mut self, e: Ev) {
        if self.dry {
            println!("input {e:?}");
            return;
        }
        let i = match e {
            Ev::Key { vk, scan, ext, down } => {
                if down {
                    self.keys.insert((vk, scan, ext));
                } else {
                    self.keys.remove(&(vk, scan, ext));
                }
                key_input(vk, scan, ext, down)
            }
            Ev::Abs { x, y } => {
                let m = |i| unsafe { GetSystemMetrics(i) };
                let r = self.rect;
                let px = (r.left + x).clamp(r.left, (r.right - 1).max(r.left));
                let py = (r.top + y).clamp(r.top, (r.bottom - 1).max(r.top));
                mouse_input(
                    normalize(px, m(SM_XVIRTUALSCREEN), m(SM_CXVIRTUALSCREEN)),
                    normalize(py, m(SM_YVIRTUALSCREEN), m(SM_CYVIRTUALSCREEN)),
                    0,
                    MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                )
            }
            Ev::Rel { dx, dy } => mouse_input(dx, dy, 0, MOUSEEVENTF_MOVE),
            Ev::Button { button, down } => {
                if down {
                    self.buttons.insert(button);
                } else {
                    self.buttons.remove(&button);
                }
                let (d, u, data) = match button {
                    0 => (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
                    1 => (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
                    2 => (MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
                    3 | 4 => (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, button as i32 - 2),
                    _ => return,
                };
                mouse_input(0, 0, data, if down { d } else { u })
            }
            Ev::Wheel { delta, horizontal } => {
                mouse_input(0, 0, delta, if horizontal { MOUSEEVENTF_HWHEEL } else { MOUSEEVENTF_WHEEL })
            }
            Ev::ReleaseAll => return self.release_all(),
        };
        let size = std::mem::size_of::<INPUT>() as i32;
        unsafe {
            // It refuses input from a thread that is not on the visible desktop:
            // the sign-in screen and administrator prompts have their own.
            let mut ok = SendInput(&[i], size) == 1;
            if !ok {
                let moved = attach_input_desktop();
                ok = SendInput(&[i], size) == 1;
                if !ok && self.refused == 0 {
                    let e = windows::core::Error::from_thread();
                    println!("Windows refuses keyboard and mouse input (reached its desktop: {moved}): {e}");
                }
            }
            if ok { self.done += 1 } else { self.refused += 1 }
        }
    }

    /// Events accepted and refused since the last call.
    pub fn take_counts(&mut self) -> (u64, u64) {
        (std::mem::take(&mut self.done), std::mem::take(&mut self.refused))
    }

    /// Nothing may stay pressed when the client loses focus or disconnects.
    pub fn release_all(&mut self) {
        for (vk, scan, ext) in std::mem::take(&mut self.keys) {
            self.apply(Ev::Key { vk, scan, ext, down: false });
        }
        for button in std::mem::take(&mut self.buttons) {
            self.apply(Ev::Button { button, down: false });
        }
    }
}

/// Without a mouse Windows hides the cursor and gives it no shape, so the client
/// would have none to draw. Mouse Keys, which move the cursor with the numeric
/// keypad, count as a mouse. On only while needed, and never saved.
#[derive(Default)]
pub struct MouseStandIn {
    on: bool,
}

impl MouseStandIn {
    /// Call now and then: the mouse may be unplugged at any time.
    pub fn check(&mut self) {
        if unsafe { GetSystemMetrics(SM_MOUSEPRESENT) } == 0 && mouse_keys(true) && !self.on {
            self.on = true;
            println!("No mouse is plugged in. Mouse Keys are on for now, so that Windows shows its cursor.");
        }
    }
}

impl Drop for MouseStandIn {
    fn drop(&mut self) {
        if self.on {
            mouse_keys(false);
        }
    }
}

fn mouse_keys(on: bool) -> bool {
    let size = std::mem::size_of::<MOUSEKEYS>() as u32;
    let mut k = MOUSEKEYS { cbSize: size, ..Default::default() };
    let p = Some(&mut k as *mut _ as *mut _);
    let keep = SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0);
    unsafe {
        if SystemParametersInfoW(SPI_GETMOUSEKEYS, size, p, keep).is_err() {
            return false;
        }
        k.dwFlags = if on { k.dwFlags | MKF_MOUSEKEYSON } else { k.dwFlags & !MKF_MOUSEKEYSON };
        SystemParametersInfoW(SPI_SETMOUSEKEYS, size, Some(&mut k as *mut _ as *mut _), keep).is_ok()
    }
}

/// Cursor message: visible, has-shape, hot x, hot y, width, height, colour
/// flag, then the 1-bit mask and (for colour cursors) BGRA pixels.
#[derive(Default)]
pub struct CursorWatch {
    last: Option<(isize, bool)>,
}

impl CursorWatch {
    /// Returns a message if the cursor changed since the last call.
    pub fn poll(&mut self, force: bool) -> Option<Vec<u8>> {
        let mut ci = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
        if unsafe { GetCursorInfo(&mut ci) }.is_err() {
            attach_input_desktop();
            return None;
        }
        // "Suppressed" only means that no mouse is plugged in.
        let now = (ci.hCursor.0 as isize, ci.flags.0 != 0);
        if self.last == Some(now) && !force {
            return None;
        }
        self.last = Some(now);
        let mut m = vec![now.1 as u8, 0];
        if let Some(s) = shape(ci.hCursor) {
            m[1] = 1;
            m.extend(s);
        }
        Some(m)
    }
}

fn bits(b: HBITMAP) -> Option<(BITMAP, Vec<u8>)> {
    let mut d = BITMAP::default();
    unsafe {
        let n = GetObjectW(b.into(), std::mem::size_of::<BITMAP>() as i32, Some(&mut d as *mut _ as *mut _));
        if n == 0 || d.bmWidth <= 0 || d.bmWidth > 256 || d.bmHeight <= 0 || d.bmHeight > 512 {
            return None;
        }
        let mut v = vec![0u8; (d.bmWidthBytes * d.bmHeight) as usize];
        (GetBitmapBits(b, v.len() as i32, v.as_mut_ptr() as *mut _) as usize == v.len()).then_some((d, v))
    }
}

pub fn shape(c: HCURSOR) -> Option<Vec<u8>> {
    let mut ii = ICONINFO::default();
    unsafe { GetIconInfo(c.into(), &mut ii) }.ok()?;
    let mask = bits(ii.hbmMask);
    let color = if ii.hbmColor.is_invalid() { None } else { bits(ii.hbmColor) };
    let has_color = !ii.hbmColor.is_invalid();
    unsafe {
        let _ = DeleteObject(ii.hbmMask.into());
        if has_color {
            let _ = DeleteObject(ii.hbmColor.into());
        }
    }
    let (md, mask) = mask?;
    let mut o = vec![];
    for v in [ii.xHotspot, ii.yHotspot, md.bmWidth as u32, md.bmHeight as u32] {
        o.extend((v as u16).to_le_bytes());
    }
    o.push(has_color as u8);
    o.extend(mask);
    if has_color {
        let (cd, px) = color?;
        if cd.bmBitsPixel != 32 {
            return None;
        }
        o.extend(px);
    }
    Some(o)
}

pub fn is_elevated() -> bool {
    use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let (mut t, mut e, mut n) = (HANDLE::default(), TOKEN_ELEVATION::default(), 0);
    unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut t).is_ok()
            && GetTokenInformation(t, TokenElevation, Some(&mut e as *mut _ as *mut _), 4, &mut n).is_ok()
            && e.TokenIsElevated != 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The service starts on the ordinary desktop while the sign-in screen, on
    /// another one, is showing. Same thing here, the other way round.
    #[test]
    #[ignore = "needs an interactive desktop; run with --ignored"]
    fn input_finds_the_visible_desktop() {
        std::thread::spawn(|| unsafe {
            let hidden = CreateDesktopW(
                windows::core::w!("craftsec_test"), None, None, DESKTOP_CONTROL_FLAGS(0), 0x1000_0000, None,
            )
            .unwrap();
            SetThreadDesktop(hidden).unwrap();
            let still = [mouse_input(0, 0, 0, MOUSEEVENTF_MOVE)];
            assert_eq!(SendInput(&still, std::mem::size_of::<INPUT>() as i32), 0, "Windows should refuse this");
            let mut i = Injector::new(false);
            i.apply(Ev::Rel { dx: 0, dy: 0 });
            assert_eq!(i.take_counts(), (1, 0));
            let _ = CloseDesktop(hidden);
        })
        .join()
        .unwrap();
    }

    /// Only tells something on a PC without a mouse and with Mouse Keys off.
    #[test]
    #[ignore = "needs an interactive desktop without a mouse; run with --ignored"]
    fn cursor_shows_without_a_mouse() {
        let present = || unsafe { GetSystemMetrics(SM_MOUSEPRESENT) } != 0;
        let wait = || std::thread::sleep(std::time::Duration::from_millis(1000));
        assert!(!present(), "a mouse is plugged in, or Mouse Keys are on");
        let mut s = MouseStandIn::default();
        s.check();
        wait();
        let m = CursorWatch::default().poll(true).unwrap();
        assert!(present());
        assert_eq!(m[..2], [1, 1], "visible, with a shape");
        drop(s);
        wait();
        assert!(!present(), "Mouse Keys should be off again");
    }

    #[test]
    fn absolute_coordinates_hit_the_exact_pixel() {
        for (o, s) in [(0, 5120), (-1920, 7040), (0, 1440), (0, 1366)] {
            for p in o..o + s {
                let n = normalize(p, o, s) as i64;
                assert_eq!((n * s as i64 / 65536) as i32 + o, p);
                assert!(n < 65536);
            }
        }
    }
}
