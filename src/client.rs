//! Client: window, immersive input capture, decode and display.

use crate::clip;
use crate::decoder::Decoder;
use crate::diag::{self, cpu_times, Bar, HostTotals, Lat, Second};
use crate::gfx::*;
use crate::host::boost_thread;
use crate::net::*;
use crate::proto::*;
use crate::render::*;
use crate::sound;
use crate::throttle::{Seen, Throttle};
use anyhow::{anyhow, Context, Result};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicIsize, AtomicU32, AtomicU64, Ordering::*};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;
use windows::core::{w, HSTRING};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Input::*;
use windows::Win32::UI::WindowsAndMessaging::*;

pub struct Opts {
    pub peer: SocketAddr,
    /// The host as the user typed it, for the window title.
    pub name: String,
    pub key: Key,
    pub hello: Hello,
    /// Window size, or None for full screen.
    pub windowed: Option<(i32, i32)>,
    pub vsync: bool,
    pub stats: bool,
    pub no_input: bool,
    pub no_clipboard: bool,
    pub no_sound: bool,
    /// Start with the diagnostics panel open.
    pub diag: bool,
    pub seconds: Option<u64>,
    pub dump: Option<String>,
    /// Test aids: do not take the focus; lose some of our packets.
    pub background: bool,
    pub drop_permille: u32,
}

const LOST_US: u64 = 1_500_000;
/// Pictures this old are not worth waiting for.
const TOO_LATE_US: u64 = 400_000;
const GIVE_UP_US: u64 = 120_000_000;

const WM_CURSOR: u32 = WM_APP + 1;
const WM_QUIT_NOW: u32 = WM_APP + 2;
/// The first picture is ready: show the window.
const WM_PICTURE: u32 = WM_APP + 3;
/// `Shared::note` changed.
const WM_NOTE: u32 = WM_APP + 4;
const HINT_TIMER: usize = 1;

/// Without any picture for this long after connecting, give up.
const FIRST_PICTURE_US: u64 = 10_000_000;
/// The display thread checks in at least every 50 ms when it is healthy.
const STUCK_US: u64 = 2_000_000;

struct InputTx {
    next: u32,
    /// Number, event, and when it was made.
    pending: VecDeque<(u32, [u8; EV_LEN], u64)>,
}

struct Shared {
    session: RwLock<Arc<Session>>,
    /// Set while the host is gone and we are trying to get it back.
    dialing: Mutex<Option<Dialing>>,
    rx: Mutex<StreamRx>,
    input: Mutex<InputTx>,
    input_on: bool,
    stop: AtomicBool,
    hwnd: AtomicIsize,
    /// Client area and video size, each packed as width << 32 | height.
    window: AtomicU64,
    video: AtomicU64,
    rtt: AtomicU64,
    /// Host clock minus ours, in microseconds.
    offset: AtomicI64,
    last_rx: AtomicU64,
    immersive: AtomicBool,
    relative: AtomicBool,
    focused: AtomicBool,
    cursor: AtomicIsize,
    mods: Mutex<Mods>,
    error: Mutex<Option<String>>,
    /// The user sees a current picture. Input belongs to the host only then;
    /// otherwise this PC keeps its keyboard and mouse.
    live: AtomicBool,
    /// This session has put a picture on screen.
    picture: AtomicBool,
    /// Last sign of life from the display thread.
    beat: AtomicU64,
    /// The host's reason for not sending pictures.
    problem: Mutex<String>,
    /// What to tell the user while not live.
    note: Mutex<String>,
    keys: Mutex<KeyOwner>,
    clip: clip::Link,
    sound: sound::Player,
    name: String,
    /// The diagnostics panel is open.
    diag: AtomicBool,
    /// For the panel: the host's totals, times of the last second, and what
    /// came over the network in this session.
    host: Mutex<Option<HostTotals>>,
    pings: Mutex<Lat>,
    acks: Mutex<Lat>,
    packets: AtomicU64,
    packets_sent: AtomicU64,
    wire_bytes: AtomicU64,
    video_bytes: AtomicU64,
    video_frames: AtomicU64,
    /// Usual round trip right now, unlike `rtt`, which is the best one; the
    /// shortest since the network was last judged; and when the last one ended.
    trip: AtomicU64,
    shortest: AtomicU64,
    pong_at: AtomicU64,
    /// What the network can take, in kbit/s.
    kbps: AtomicU32,
}

/// Remembers which key presses went to the host, so that each release goes
/// where its press went and no key gets stuck on either PC.
struct KeyOwner([bool; 256]);

impl KeyOwner {
    /// Returns true if the host gets this event, false if this PC does.
    fn take(&mut self, vk: u32, down: bool, capturing: bool) -> bool {
        let k = &mut self.0[vk as usize & 0xFF];
        if down {
            *k = capturing;
            capturing
        } else {
            std::mem::take(k)
        }
    }
}

/// Why the user is not looking at a current picture, if so.
fn trouble(silent: u64, problem: &str, picture: bool, beat_age: u64) -> Option<String> {
    if silent > LOST_US {
        Some("The other PC is not answering. Reconnecting...".into())
    } else if !problem.is_empty() {
        Some(format!("The other PC has no picture to send. {problem}"))
    } else if !picture {
        Some("Waiting for a picture from the other PC...".into())
    } else if beat_age > STUCK_US {
        Some("This PC cannot show the pictures it receives.".into())
    } else {
        None
    }
}

#[derive(Default, Clone, Copy)]
struct Mods {
    ctrl: u8,
    alt: u8,
    shift: u8,
}

static APP: OnceLock<Arc<Shared>> = OnceLock::new();

fn pack(w: i32, h: i32) -> u64 {
    (w.max(0) as u64) << 32 | h.max(0) as u64
}
fn unpack(v: u64) -> (i32, i32) {
    ((v >> 32) as i32, v as u32 as i32)
}

impl Shared {
    fn session(&self) -> Arc<Session> {
        self.session.read().unwrap().clone()
    }

    /// Starts over with a new session after the host came back.
    fn adopt(&self, s: Session) {
        s.drop_permille.store(self.session().drop_permille.load(Relaxed), Relaxed);
        let (rx, room) = (StreamRx::new(&s), s.room());
        let mut q = self.input.lock().unwrap();
        *self.session.write().unwrap() = Arc::new(s);
        *q = InputTx { next: 0, pending: VecDeque::new() };
        *self.rx.lock().unwrap() = rx;
        self.picture.store(false, Relaxed);
        self.problem.lock().unwrap().clear();
        self.clip.reset(room);
        self.sound.reset();
        // The host may have rebooted, which resets its clock.
        self.rtt.store(1_000_000, Relaxed);
        self.last_rx.store(now_us(), Relaxed);
    }

    /// Names the host, and what is unusual right now.
    fn set_title(&self, lost: bool) {
        let note = match (lost, self.immersive.load(Relaxed)) {
            (true, _) => " (reconnecting...)",
            (_, false) => " (immersive mode off)",
            _ => "",
        };
        unsafe {
            let _ = SetWindowTextW(HWND(self.hwnd.load(Relaxed) as *mut _), &HSTRING::from(format!("{}{note}", self.name)));
        }
    }

    fn send_input(&self, e: Ev) {
        if !self.input_on || !(self.live.load(Relaxed) || e == Ev::ReleaseAll) {
            return;
        }
        // Holding the lock while sending keeps packets in order.
        let mut q = self.input.lock().unwrap();
        let n = q.next;
        q.next = n.wrapping_add(1);
        q.pending.push_back((n, e.encode(), now_us()));
        self.transmit(&q);
    }

    /// Sends every event the host has not confirmed yet, so losing a packet
    /// never loses a key press.
    fn transmit(&self, q: &InputTx) {
        let Some((first, ..)) = q.pending.front() else { return };
        let mut p = vec![T_INPUT];
        p.extend(first.to_le_bytes());
        for (_, e, _) in q.pending.iter().take((self.session().room() - 5) / EV_LEN) {
            p.extend(e);
        }
        self.session().send(&p);
    }

    fn post(&self, msg: u32) {
        let h = HWND(self.hwnd.load(Relaxed) as *mut _);
        unsafe {
            let _ = PostMessageW(Some(h), msg, WPARAM(0), LPARAM(0));
        }
    }

    fn quit(&self) {
        self.stop.store(true, Relaxed);
        self.post(WM_QUIT_NOW);
    }

    /// Decides whether input goes to the host. Runs every few milliseconds.
    fn update_live(&self, now: u64) {
        let age = |t: &AtomicU64| now.saturating_sub(t.load(Relaxed));
        let t = trouble(age(&self.last_rx), &self.problem.lock().unwrap(), self.picture.load(Relaxed), age(&self.beat));
        self.live.store(t.is_none(), Relaxed);
        let t = t.unwrap_or_default();
        let mut n = self.note.lock().unwrap();
        if *n != t {
            let (w, h) = unpack(self.video.load(Relaxed));
            println!("{}", if t.is_empty() { format!("Showing the other PC's screen ({w}x{h}).") } else { t.clone() });
            *n = t;
            self.post(WM_NOTE);
        }
    }

    fn fail(&self, e: String) {
        self.error.lock().unwrap().get_or_insert(e);
        self.quit();
    }
}

pub fn run(o: Opts) -> Result<()> {
    let bind = if o.peer.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let sock = Arc::new(open_socket(bind.parse()?)?);
    let session = Arc::new(connect(sock.clone(), o.peer, &o.key, o.hello)?);
    session.drop_permille.store(o.drop_permille, Relaxed);
    println!("Connected to {}. Ctrl+Alt+Shift+Q disconnects.", o.peer.ip());
    let app = Arc::new(Shared {
        rx: Mutex::new(StreamRx::new(&session)),
        clip: clip::Link::new(o.hello.kbps, session.room()),
        session: RwLock::new(session),
        dialing: Mutex::new(None),
        input: Mutex::new(InputTx { next: 0, pending: VecDeque::new() }),
        input_on: !o.no_input,
        stop: AtomicBool::new(false),
        hwnd: AtomicIsize::new(0),
        window: AtomicU64::new(0),
        video: AtomicU64::new(0),
        rtt: AtomicU64::new(1000),
        offset: AtomicI64::new(0),
        last_rx: AtomicU64::new(now_us()),
        immersive: AtomicBool::new(true),
        relative: AtomicBool::new(false),
        focused: AtomicBool::new(false),
        cursor: AtomicIsize::new(NO_CURSOR_YET),
        mods: Mutex::new(Mods::default()),
        error: Mutex::new(None),
        live: AtomicBool::new(false),
        picture: AtomicBool::new(false),
        beat: AtomicU64::new(now_us()),
        problem: Mutex::new(String::new()),
        note: Mutex::new(String::new()),
        keys: Mutex::new(KeyOwner([false; 256])),
        sound: sound::Player::new(same_pc(o.peer)),
        name: o.name.clone(),
        diag: AtomicBool::new(o.diag),
        host: Mutex::new(None),
        pings: Mutex::new(Lat::default()),
        acks: Mutex::new(Lat::default()),
        packets: AtomicU64::new(0),
        packets_sent: AtomicU64::new(0),
        wire_bytes: AtomicU64::new(0),
        video_bytes: AtomicU64::new(0),
        video_frames: AtomicU64::new(0),
        trip: AtomicU64::new(1000),
        shortest: AtomicU64::new(u64::MAX),
        pong_at: AtomicU64::new(now_us()),
        kbps: AtomicU32::new(o.hello.kbps),
    });
    APP.set(app.clone()).ok().context("client already running")?;

    // The window comes first: the other threads need its handle.
    let hwnd = create_window(&o, &app)?;
    let hook = if app.input_on {
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(key_hook), Some(GetModuleHandleW(None)?.into()), 0).ok() }
    } else {
        None
    };

    let share = !o.no_clipboard && !o.no_input;
    if share {
        let a = app.clone();
        // What you copy here goes out only once you turn to the other PC.
        std::thread::spawn(move || {
            let turned = || a.live.load(Relaxed) && a.focused.load(Relaxed);
            clip::run(&a.clip, false, || a.stop.load(Relaxed), turned)
        });
    }

    let sound = !o.no_sound;
    let want_sound = if !sound { 0 } else if o.hello.kbps < SLOW_KBPS { 2 } else { 1u8 };
    if sound {
        let a = app.clone();
        std::thread::spawn(move || a.sound.play(|| a.stop.load(Relaxed)));
    }

    let (tx, frames) = channel();
    let (a, sk) = (app.clone(), sock.clone());
    std::thread::spawn(move || {
        boost_thread();
        let (mut buf, mut plain, mut win) = ([0u8; 2048], [0u8; 2048], ReplayWindow::new());
        let (mut session, mut skipped_at) = (a.session(), 0u64);
        while !a.stop.load(Relaxed) {
            let Ok((n, from)) = sk.recv_from(&mut buf) else { continue };
            let mut dial = a.dialing.lock().unwrap();
            if dial.as_ref().is_some_and(|d| d.is_answer(&buf[..n], from)) {
                if let Ok(s) = dial.take().unwrap().finish(&buf[..n], sk.clone()) {
                    a.adopt(s);
                    (session, win) = (a.session(), ReplayWindow::new());
                    a.packets.store(0, Relaxed);
                    a.packets_sent.store(0, Relaxed);
                    a.set_title(false);
                }
                continue;
            }
            drop(dial);
            if from != session.peer || buf[0] != P_DATA || u32_at(&buf[..n], 1) != Some(session.sid) {
                continue;
            }
            let Some(len) = session.open(&buf[..n], &mut plain, &mut win) else { continue };
            let p = &plain[..len];
            let now = now_us();
            a.last_rx.store(now, Relaxed);
            a.packets.fetch_add(1, Relaxed);
            a.packets_sent.store(win.sent(), Relaxed);
            a.wire_bytes.fetch_add(n as u64, Relaxed);
            match p.first() {
                Some(&T_STATS) => *a.host.lock().unwrap() = HostTotals::decode(p),
                Some(&T_FRAG) => {
                    a.video_bytes.fetch_add(n as u64, Relaxed);
                    let got = a.rx.lock().unwrap().push(p, now);
                    // Far behind, on a network that was suddenly too slow: skip
                    // what is under way and start from a fresh picture.
                    let made = got.last().map_or(now as i64, |m| m.ts as i64 - a.offset.load(Relaxed));
                    let limit = TOO_LATE_US + 3 * a.rtt.load(Relaxed);
                    if now as i64 - made > limit as i64 && now - skipped_at > 1_000_000 {
                        skipped_at = now;
                        a.rx.lock().unwrap().restart();
                        continue;
                    }
                    for m in got {
                        a.video_frames.fetch_add((m.kind == K_VIDEO || m.kind == K_VIDEO_KEY) as u64, Relaxed);
                        if tx.send((m, now)).is_err() {
                            return;
                        }
                    }
                }
                Some(&T_PONG) => on_pong(&a, p, now),
                Some(&T_CLIP_ON) => a.clip.on.store(share, Relaxed),
                Some(&(T_CLIP | T_CLIP_ACK)) if share => a.clip.handle(p, &|r| session.send(r)),
                Some(&(T_SOUND | T_NO_SOUND)) if sound => a.sound.handle(p),
                Some(&T_INPUT_ACK) => {
                    if let Some(next) = u32_at(p, 1) {
                        let mut q = a.input.lock().unwrap();
                        while q.pending.front().is_some_and(|(s, ..)| (next.wrapping_sub(*s) as i32) > 0) {
                            let (.., made) = q.pending.pop_front().unwrap();
                            a.acks.lock().unwrap().push(now.saturating_sub(made) as f64 / 1000.0);
                        }
                    }
                }
                _ => {}
            }
        }
    });

    let a = app.clone();
    let (peer, key, hello) = (o.peer, o.key, o.hello);
    let ticker = std::thread::spawn(move || {
        let (mut n, begun, mut seen) = (0u64, now_us(), false);
        let mut judge = Judge::new(&hello);
        while !a.stop.load(Relaxed) {
            let (now, trip) = (now_us(), a.trip.load(Relaxed));
            a.update_live(now);
            seen |= a.picture.load(Relaxed);
            if !seen && now - begun > FIRST_PICTURE_US {
                a.fail(format!("no picture after 10 seconds. {}", a.note.lock().unwrap()));
                break;
            }
            let silent = now.saturating_sub(a.last_rx.load(Relaxed));
            if silent > GIVE_UP_US {
                a.fail("the other PC stopped answering".into());
                break;
            }
            if silent > LOST_US {
                // The host switches sessions when somebody signs in or out,
                // so a short silence is normal: keep calling.
                let mut d = a.dialing.lock().unwrap();
                if d.is_none() {
                    a.set_title(true);
                    *d = Dialing::new(peer, &key, Hello { size: a.session().size as u16, ..hello }).ok();
                }
                if let Some(d) = d.as_mut() {
                    d.ring(&sock);
                }
                drop(d);
                std::thread::sleep(Duration::from_millis(200));
                judge = Judge::new(&hello);
                continue;
            }
            judge.look(&a, now);
            // Frequent pings also reveal a lost final frame quickly.
            if n % 10 == 0 {
                let mut p = vec![T_PING];
                p.extend(now.to_le_bytes());
                p.extend([share as u8, want_sound, (n % 100 == 0) as u8]);
                p.extend(a.kbps.load(Relaxed).to_le_bytes());
                p.extend((trip as u32).to_le_bytes());
                a.session().send(&p);
            }
            let ctl = a.rx.lock().unwrap().tick(now, trip);
            let s = a.session();
            ctl.iter().for_each(|p| s.send(p));
            a.clip.tick(now, trip, &|p| s.send(p));
            // Repeating faster than answers can come only fills a slow network.
            if n % (trip / 8000).max(3) == 0 {
                a.transmit(&a.input.lock().unwrap());
            }
            n += 1;
            std::thread::sleep(Duration::from_millis(2));
        }
        a.session().send(&[T_BYE]);
    });

    let a = app.clone();
    let (vsync, stats, dump, secs) = (o.vsync, o.stats, o.dump.clone(), o.seconds);
    let h = hwnd.0 as isize;
    let render = std::thread::spawn(move || {
        boost_thread();
        if let Err(e) = render_loop(&a, HWND(h as *mut _), frames, hello, vsync, stats, dump, secs) {
            a.fail(format!("{e:#}"));
        }
    });

    let mut m = MSG::default();
    unsafe {
        while GetMessageW(&mut m, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
        // Give this PC back first; the rest may take a moment.
        if let Some(h) = hook {
            let _ = UnhookWindowsHookEx(h);
        }
        let _ = ClipCursor(None);
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
    app.send_input(Ev::ReleaseAll);
    app.stop.store(true, Relaxed);
    let _ = render.join();
    let _ = ticker.join();
    let e = app.error.lock().unwrap().take();
    e.map_or(Ok(()), |e| Err(anyhow!(e)))
}

/// Looks at the network every 100 ms and decides on the data rate.
struct Judge {
    throttle: Throttle,
    at: u64,
    bytes: u64,
    frames: u64,
    packets: (u64, u64),
}

impl Judge {
    fn new(h: &Hello) -> Judge {
        Judge { throttle: Throttle::new(h.kbps, h.fps as u32), at: 0, bytes: 0, frames: 0, packets: (0, 0) }
    }

    fn look(&mut self, a: &Shared, now: u64) {
        let us = now - self.at;
        if us < 100_000 {
            return;
        }
        let (bytes, packets) = (a.video_bytes.load(Relaxed), (a.packets.load(Relaxed), a.packets_sent.load(Relaxed)));
        let frames = a.video_frames.load(Relaxed);
        let rtt = a.shortest.swap(u64::MAX, Relaxed);
        let waited = now.saturating_sub(a.pong_at.load(Relaxed));
        let old = std::mem::replace(self, Judge { throttle: Throttle::new(1, 1), at: now, bytes, frames, packets });
        self.throttle = old.throttle;
        // The first look only takes the readings; so does one after a restart.
        if old.at == 0 || packets.1 < old.packets.1 {
            return;
        }
        let got = packets.0.saturating_sub(old.packets.0);
        let s = Seen {
            us,
            rtt: if rtt == u64::MAX { waited } else { rtt },
            packets: got,
            lost: (packets.1 - old.packets.1).saturating_sub(got),
            bytes: bytes - old.bytes,
            frames: frames - old.frames,
        };
        a.kbps.store(self.throttle.update(now, &s), Relaxed);
    }
}

/// Whether that address is one of ours.
fn same_pc(peer: SocketAddr) -> bool {
    let any = if peer.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let ours = std::net::UdpSocket::bind(any).and_then(|s| s.connect(peer).and_then(|_| s.local_addr()));
    ours.is_ok_and(|a| a.ip() == peer.ip())
}

fn on_pong(a: &Shared, p: &[u8], now: u64) {
    let (Some(t0), Some(host), Some(end)) = (u64_at(p, 1), u64_at(p, 9), u32_at(p, 17)) else { return };
    let rtt = now.saturating_sub(t0);
    a.pings.lock().unwrap().push(rtt as f64 / 1000.0);
    let usual = a.trip.load(Relaxed);
    a.trip.store((usual * 3 + rtt) / 4, Relaxed);
    a.shortest.fetch_min(rtt, Relaxed);
    a.pong_at.store(now, Relaxed);
    let best = a.rtt.load(Relaxed);
    // Trust the clock comparison only from the quickest exchanges.
    if rtt <= best + best / 4 {
        a.offset.store(host as i64 - (t0 + rtt / 2) as i64, Relaxed);
    }
    a.rtt.store(if rtt < best { rtt.max(1) } else { best + (rtt - best).div_ceil(64) }, Relaxed);
    if let Some(last) = end.checked_sub(1) {
        a.rx.lock().unwrap().note_last(last);
    }
    let mut problem = a.problem.lock().unwrap();
    if problem.as_bytes() != &p[21..] {
        *problem = String::from_utf8_lossy(&p[21..]).into_owned();
    }
}

fn show_pair(t: Option<(f64, f64)>) -> String {
    t.map_or("-".into(), |(m, w)| format!("{m:.1}/{w:.1}"))
}

/// Turns running totals into what happened since the last look.
struct Meter {
    host: Option<HostTotals>,
    cpu: (u64, u64),
    wire: u64,
    packets: (u64, u64),
    dropouts: u32,
}

impl Meter {
    fn new() -> Meter {
        Meter { host: None, cpu: cpu_times(), wire: 0, packets: (0, 0), dropouts: 0 }
    }

    /// Fills in all that the display loop does not count itself.
    fn read(&mut self, a: &Shared, s: &mut Second) {
        let host = *a.host.lock().unwrap();
        s.host = host.zip(self.host).and_then(|(new, old)| new.since(&old));
        s.host_talks = host.is_some();
        self.host = host;
        let cpu = cpu_times();
        s.cpu = diag::load(std::mem::replace(&mut self.cpu, cpu), cpu);
        let wire = a.wire_bytes.load(Relaxed);
        s.wire_bytes = wire - std::mem::replace(&mut self.wire, wire);
        let now = (a.packets.load(Relaxed), a.packets_sent.load(Relaxed));
        // Both start over with a new session.
        let old = std::mem::replace(&mut self.packets, now);
        let old = if now.1 < old.1 { (0, 0) } else { old };
        s.packets = now.0.saturating_sub(old.0);
        s.lost = (now.1 - old.1).saturating_sub(s.packets);
        s.ping = a.pings.lock().unwrap().take();
        s.input = a.acks.lock().unwrap().take();
        s.sound = a.sound.info().map(|(ms, all)| {
            let old = std::mem::replace(&mut self.dropouts, all);
            (ms, all, if all < old { all } else { all - old })
        });
        s.now_mbps = a.kbps.load(Relaxed) as f64 / 1000.0;
        s.video = unpack(a.video.load(Relaxed));
        s.window = unpack(a.window.load(Relaxed));
    }
}

/// How many frames the chart in the panel covers.
const CHART: usize = 240;

#[allow(clippy::too_many_arguments)]
fn render_loop(
    a: &Shared, hwnd: HWND, frames: Receiver<(Message, u64)>, hello: Hello, vsync: bool, stats: bool, dump: Option<String>,
    secs: Option<u64>,
) -> Result<()> {
    let gpu = Gpu::any_hardware()?;
    let mut dec = Decoder::new(&gpu)?;
    let mut clock = FullClock::new(&gpu);
    let (w, h) = unpack(a.window.load(Relaxed));
    let mut out = Renderer::new(&gpu, hwnd, w as u32, h as u32, vsync)?;
    let started = now_us();
    let mut last: Option<usize> = None;
    let (mut since, mut shown, mut bytes, mut total_shown) = (started, 0u64, 0u64, 0u64);
    let (mut arrive, mut glass, mut worst_gap, mut prev) = (Lat::default(), Lat::default(), 0u64, 0u64);
    let (mut here, mut skipped, mut meter) = (Lat::default(), 0u64, Meter::new());
    let (mut chart, mut panel) = (VecDeque::<Bar>::new(), false);
    // Colour details have a decoder of their own, once there are any.
    let (mut more, mut detailed) = (None::<Decoder>, 0u64);
    let mut lines = vec![diag::Line("", "Measuring...".into(), diag::Grade::Plain)];
    let mut dump = dump;
    let dump_at = started + secs.map_or(1_500_000, |s| (s * 1_000_000).saturating_sub(1_000_000));
    let mut next = None;
    while !a.stop.load(Relaxed) {
        let (w, h) = unpack(a.window.load(Relaxed));
        if out.resize(w as u32, h as u32)? {
            if let Some(s) = last {
                out.show(&dec, s, None, false)?;
            }
        }
        let now = now_us();
        clock.update(now, false);
        if secs.is_some_and(|s| now - started > s * 1_000_000) {
            println!("client: {total_shown} frames shown in total");
            a.quit();
            break;
        }
        let turned = a.diag.load(Relaxed) != panel;
        let due = now - since > 1_000_000;
        if due {
            let mut s = Second {
                secs: (now - since) as f64 / 1e6, shown, skipped, delay: glass.take(), here: here.take(),
                detailed: std::mem::take(&mut detailed), max_fps: hello.fps as u32, max_mbps: hello.kbps / 1000, ..Default::default()
            };
            meter.read(a, &mut s);
            lines = s.lines();
            // A value that turned yellow or red does so for its frames too.
            let g = diag::worst(&lines);
            chart.iter_mut().rev().take(shown as usize).for_each(|b| b.grade = diag::worse(b.grade, g));
            if stats {
                println!(
                    "client: {:5.1} fps  {:6.1} of {:.0} Mbit/s  rtt {:.2} ms  capture-to-arrival {} ms  capture-to-present {} ms (median/p99)  longest gap {:.1} ms  {}",
                    shown as f64 * 1e6 / (now - since) as f64,
                    bytes as f64 * 8.0 / (now - since) as f64,
                    s.now_mbps,
                    a.rtt.load(Relaxed) as f64 / 1000.0,
                    show_pair(arrive.take()),
                    show_pair(s.delay),
                    worst_gap as f64 / 1000.0,
                    a.sound.stats(),
                );
            }
            arrive.take();
            (since, shown, bytes, worst_gap, skipped) = (now, 0, 0, 0, 0);
        }
        if turned || (due && panel) {
            panel = a.diag.load(Relaxed);
            if panel {
                let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(hwnd) }.max(96) as i32;
                // Never worth losing the connection over.
                let image = diag::draw(&lines, chart.make_contiguous(), dpi).ok();
                out.set_panel(image.as_ref())?;
                out.set_chart(chart.iter().rev());
            } else {
                out.set_panel(None)?;
            }
            // With a still picture nothing else would bring it to the screen.
            if let Some(s) = last.filter(|_| now - prev > 30_000) {
                let snap = if now > dump_at { dump.take() } else { None };
                out.show(&dec, s, snap.as_deref(), false)?;
            }
        }
        let (m, at) = match next.take() {
            Some(m) => m,
            None => match frames.recv_timeout(Duration::from_millis(50)) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => {
                    a.beat.store(now_us(), Relaxed);
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            },
        };
        if m.kind == K_CURSOR {
            let p = Box::into_raw(Box::new(m.data)) as usize;
            unsafe {
                if PostMessageW(Some(hwnd), WM_CURSOR, WPARAM(p), LPARAM(0)).is_err() {
                    drop(Box::from_raw(p as *mut Vec<u8>));
                }
            }
            continue;
        }
        bytes += m.data.len() as u64;
        if m.kind == K_DETAIL || m.kind == K_DETAIL_KEY {
            if more.is_none() {
                more = Some(Decoder::new(&gpu)?);
            }
            let d = more.as_mut().unwrap();
            match (d.decode(&m.data), last) {
                (Ok(s), Some(video)) => {
                    out.set_detail(&dec, video, d, s);
                    detailed += 1;
                }
                (Err(e), _) => {
                    println!("decoder: {e:#}; asking for fresh colours");
                    a.rx.lock().unwrap().restart();
                    while frames.try_recv().is_ok() {}
                    continue;
                }
                _ => {}
            }
            // A newer picture shows them anyway.
            next = frames.try_recv().ok();
            if next.is_none() {
                let snap = if now_us() > dump_at { dump.take() } else { None };
                out.show(&dec, last.unwrap_or(0), snap.as_deref(), false)?;
                a.beat.store(now_us(), Relaxed);
            }
            continue;
        }
        if m.kind == K_VIDEO_KEY {
            out.drop_detail();
        }
        match dec.decode(&m.data) {
            Ok(s) => last = Some(s),
            Err(e) => {
                println!("decoder: {e:#}; asking for a fresh picture");
                a.rx.lock().unwrap().restart();
                // Whatever is queued depends on the picture we just lost.
                while frames.try_recv().is_ok() {}
                continue;
            }
        }
        if let Some(r) = dec.picture() {
            a.video.store(pack(r.right, r.bottom), Relaxed);
        }
        // Behind? Decode on and show only the newest picture.
        next = frames.try_recv().ok();
        if next.as_ref().is_some_and(|(m, _)| m.kind == K_VIDEO || m.kind == K_VIDEO_KEY) {
            skipped += 1;
            continue;
        }
        let snap = if now_us() > dump_at { dump.take() } else { None };
        // Up to the previous frame: how long this one takes is not known yet.
        out.set_chart(chart.iter().rev());
        out.show(&dec, last.unwrap(), snap.as_deref(), stats || panel)?;
        let now = now_us();
        clock.update(now, true);
        a.beat.store(now, Relaxed);
        a.picture.store(true, Relaxed);
        if total_shown == 0 {
            a.post(WM_PICTURE);
        }
        let taken = m.ts as i64 - a.offset.load(Relaxed);
        arrive.push((at as i64 - taken) as f64 / 1000.0);
        let delay = (now as i64 - taken) as f64 / 1000.0;
        glass.push(delay);
        here.push((now - at) as f64 / 1000.0);
        if chart.len() == CHART {
            chart.pop_front();
        }
        chart.push_back(Bar::new(delay as f32));
        if prev != 0 {
            worst_gap = worst_gap.max(now - prev);
        }
        prev = now;
        shown += 1;
        total_shown += 1;
    }
    Ok(())
}

// ------------------------------------------------------------------- window

fn create_window(o: &Opts, a: &Shared) -> Result<HWND> {
    unsafe {
        let inst = GetModuleHandleW(None)?;
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst.into(),
            lpszClassName: w!("craftsec"),
            hIcon: crate::launcher::app_icon(),
            hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let (style, r) = match o.windowed {
            Some((w, h)) => {
                let mut r = RECT { left: 0, top: 0, right: w, bottom: h };
                AdjustWindowRect(&mut r, WS_OVERLAPPEDWINDOW, false)?;
                (WS_OVERLAPPEDWINDOW, RECT { left: 60, top: 60, right: 60 + r.right - r.left, bottom: 60 + r.bottom - r.top })
            }
            None => (FULL_SCREEN, monitor_rect(None)),
        };
        // Test runs without input must not steal the focus.
        let quiet = o.no_input || o.background;
        let ex = if quiet { WS_EX_NOACTIVATE } else { WINDOW_EX_STYLE(0) };
        let h = CreateWindowExW(
            ex, w!("craftsec"), &HSTRING::from(&o.name), style, r.left, r.top, r.right - r.left, r.bottom - r.top, None, None,
            Some(inst.into()), None,
        )?;
        a.hwnd.store(h.0 as isize, Relaxed);
        let mut c = RECT::default();
        GetClientRect(h, &mut c)?;
        a.window.store(pack(c.right, c.bottom), Relaxed);
        QUIET.store(quiet, Relaxed);
        // It stays hidden until there is a picture to show (WM_PICTURE).
        Ok(h)
    }
}

/// No frame. The box is not drawn, but lets the taskbar button minimise too.
const FULL_SCREEN: WINDOW_STYLE = WINDOW_STYLE(WS_POPUP.0 | WS_MINIMIZEBOX.0);

static QUIET: AtomicBool = AtomicBool::new(false);
static HINTING: AtomicBool = AtomicBool::new(false);
static NOTE_WINDOW: AtomicIsize = AtomicIsize::new(0);

/// Shows a line of text over the picture, or hides it when empty.
unsafe fn show_note(h: HWND, text: &str) {
    let mut n = HWND(NOTE_WINDOW.load(Relaxed) as *mut _);
    if text.is_empty() || !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
        let _ = ShowWindow(n, SW_HIDE);
        return;
    }
    if n.is_invalid() {
        // Owned by the main window, so it always stays above it.
        let ex = WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
        let style = WS_POPUP | WS_BORDER | WINDOW_STYLE(1); // SS_CENTER
        let Ok(w) = CreateWindowExW(ex, w!("STATIC"), None, style, 0, 0, 0, 0, Some(h), None, None, None) else { return };
        n = w;
        NOTE_WINDOW.store(n.0 as isize, Relaxed);
    }
    let dpi = windows::Win32::UI::HiDpi::GetDpiForWindow(h).max(96) as i32;
    static FONT: AtomicIsize = AtomicIsize::new(0);
    if FONT.load(Relaxed) == 0 {
        let f = CreateFontW(
            -dpi / 5, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0,
            w!("Segoe UI"),
        );
        FONT.store(f.0 as isize, Relaxed);
        SendMessageW(n, WM_SETFONT, Some(WPARAM(f.0 as usize)), None);
    }
    let _ = SetWindowTextW(n, &HSTRING::from(text));
    let mut r = RECT::default();
    let _ = GetWindowRect(h, &mut r);
    let wide = (r.right - r.left).min(dpi * 9);
    let lines = text.lines().map(|l| 1 + l.chars().count() as i32 * dpi / 10 / wide.max(1)).sum::<i32>();
    let (tall, x) = (lines * dpi * 3 / 10 + dpi / 10, (r.left + r.right - wide) / 2);
    let _ = SetWindowPos(n, None, x, r.top + (r.bottom - r.top) / 8, wide, tall, SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW);
}

fn monitor_rect(h: Option<HWND>) -> RECT {
    unsafe {
        let mut p = POINT::default();
        let m = match h {
            Some(h) => MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST),
            None => {
                let _ = GetCursorPos(&mut p);
                MonitorFromPoint(p, MONITOR_DEFAULTTOPRIMARY)
            }
        };
        let mut i = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(m, &mut i);
        i.rcMonitor
    }
}

fn toggle_fullscreen(h: HWND) {
    unsafe {
        let full = GetWindowLongPtrW(h, GWL_STYLE) as u32 & WS_CAPTION.0 != WS_CAPTION.0;
        let m = monitor_rect(Some(h));
        let (style, r) = if full {
            let (w, t) = ((m.right - m.left) * 3 / 4, (m.bottom - m.top) * 3 / 4);
            (WS_OVERLAPPEDWINDOW, RECT { left: m.left + w / 6, top: m.top + t / 6, right: m.left + w / 6 + w, bottom: m.top + t / 6 + t })
        } else {
            (FULL_SCREEN, m)
        };
        SetWindowLongPtrW(h, GWL_STYLE, (style | WS_VISIBLE).0 as isize);
        let _ = SetWindowPos(h, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_FRAMECHANGED | SWP_NOZORDER);
    }
}

/// Window to video pixel. Both edges stay reachable when the picture is scaled.
fn scale(p: i32, shown: i32, video: i32) -> i32 {
    let (p, n) = (p.clamp(0, shown - 1) as i64, (shown - 1).max(1) as i64);
    ((p * (video - 1) as i64 + n / 2) / n) as i32
}

fn set_relative(a: &Shared, h: HWND, on: bool) {
    a.relative.store(on, Relaxed);
    unsafe {
        let d = RAWINPUTDEVICE {
            usUsagePage: 1,
            usUsage: 2,
            dwFlags: if on { RAWINPUTDEVICE_FLAGS(0) } else { RIDEV_REMOVE },
            hwndTarget: if on { h } else { HWND::default() },
        };
        let _ = RegisterRawInputDevices(&[d], std::mem::size_of::<RAWINPUTDEVICE>() as u32);
        if on {
            let mut r = RECT::default();
            let _ = GetWindowRect(h, &mut r);
            let _ = ClipCursor(Some(&r));
            SetCursor(None);
        } else {
            let _ = ClipCursor(None);
        }
    }
}

/// One key event, from the hook or from window messages.
fn on_key(a: &Shared, vk: u16, scan: u16, ext: bool, down: bool) {
    let k = VIRTUAL_KEY(vk);
    let m = {
        let mut m = a.mods.lock().unwrap();
        // One bit per side; plain VK_CONTROL and friends count as left.
        let set = |v: &mut u8, right: bool| {
            let bit = 1 << right as u8;
            *v = if down { *v | bit } else { *v & !bit };
        };
        match k {
            VK_LCONTROL | VK_CONTROL => set(&mut m.ctrl, false),
            VK_RCONTROL => set(&mut m.ctrl, true),
            VK_LMENU | VK_MENU => set(&mut m.alt, false),
            VK_RMENU => set(&mut m.alt, true),
            VK_LSHIFT | VK_SHIFT => set(&mut m.shift, false),
            VK_RSHIFT => set(&mut m.shift, true),
            _ => {}
        }
        *m
    };
    if m.ctrl != 0 && m.alt != 0 && m.shift != 0 && matches!(k, VK_Q | VK_I | VK_M | VK_F | VK_D | VK_H) {
        if down {
            a.send_input(Ev::ReleaseAll);
            let h = HWND(a.hwnd.load(Relaxed) as *mut _);
            // Window changes belong outside the hook, which must return fast.
            unsafe {
                let _ = PostMessageW(Some(h), WM_COMMAND, WPARAM(vk as usize), LPARAM(0));
            }
        }
        return;
    }
    a.send_input(Ev::Key { vk, scan, ext, down });
}

unsafe extern "system" fn key_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if let (HC_ACTION, Some(a)) = (code as u32, APP.get()) {
        let k = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        let capturing = a.live.load(Relaxed) && a.focused.load(Relaxed) && a.immersive.load(Relaxed);
        // A host on this very PC must not feed its own keys back to itself.
        let ours = k.dwExtraInfo == crate::input::INJECT_TAG;
        if !ours && a.keys.lock().unwrap().take(k.vkCode, !k.flags.contains(LLKHF_UP), capturing) {
            // 0x21D is the phantom left Ctrl that Windows adds to AltGr; the
            // host's keyboard layout adds its own.
            if k.scanCode != 0x21D {
                on_key(
                    a, k.vkCode as u16, k.scanCode as u16, k.flags.contains(LLKHF_EXTENDED), !k.flags.contains(LLKHF_UP),
                );
            }
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wp, lp)
}

fn lose_focus(a: &Shared, h: HWND) {
    if a.focused.swap(false, Relaxed) {
        a.send_input(Ev::ReleaseAll);
        *a.mods.lock().unwrap() = Mods::default();
        if a.relative.load(Relaxed) {
            set_relative(a, h, false);
        }
    }
}

fn button(a: &Shared, h: HWND, button: u8, down: bool) {
    static HELD: AtomicU64 = AtomicU64::new(0);
    let bit = 1u64 << button;
    let was = if down { HELD.fetch_or(bit, Relaxed) } else { HELD.fetch_and(!bit, Relaxed) };
    unsafe {
        // Keep getting moves when a drag leaves the window.
        if down && was == 0 {
            SetCapture(h);
        } else if !down && was & !bit == 0 {
            let _ = ReleaseCapture();
        }
    }
    a.send_input(Ev::Button { button, down });
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(a) = APP.get() else { return DefWindowProcW(h, msg, wp, lp) };
    let hi = |v: usize| (v >> 16) as u16;
    match msg {
        WM_MOUSEMOVE => {
            let (vw, vh) = unpack(a.video.load(Relaxed));
            let (ww, wh) = unpack(a.window.load(Relaxed));
            if !a.relative.load(Relaxed) && vw > 0 {
                let r = fit(vw, vh, ww, wh);
                let (x, y) = (lp.0 as u16 as i16 as i32, hi(lp.0 as usize) as i16 as i32);
                a.send_input(Ev::Abs {
                    x: scale(x - r.left, r.right - r.left, vw),
                    y: scale(y - r.top, r.bottom - r.top, vh),
                });
            }
        }
        WM_INPUT => {
            if a.relative.load(Relaxed) && a.focused.load(Relaxed) {
                let mut ri = RAWINPUT::default();
                let mut n = std::mem::size_of::<RAWINPUT>() as u32;
                let got = GetRawInputData(
                    HRAWINPUT(lp.0 as *mut _), RID_INPUT, Some(&mut ri as *mut _ as *mut _), &mut n,
                    std::mem::size_of::<RAWINPUTHEADER>() as u32,
                );
                if got != u32::MAX && ri.header.dwType == RIM_TYPEMOUSE.0 {
                    let m = ri.data.mouse;
                    if m.usFlags.0 & 1 == 0 && (m.lLastX, m.lLastY) != (0, 0) {
                        a.send_input(Ev::Rel { dx: m.lLastX, dy: m.lLastY });
                    }
                }
            }
            return DefWindowProcW(h, msg, wp, lp);
        }
        WM_LBUTTONDOWN => button(a, h, 0, true),
        WM_LBUTTONUP => button(a, h, 0, false),
        WM_RBUTTONDOWN => button(a, h, 1, true),
        WM_RBUTTONUP => button(a, h, 1, false),
        WM_MBUTTONDOWN => button(a, h, 2, true),
        WM_MBUTTONUP => button(a, h, 2, false),
        WM_XBUTTONDOWN | WM_XBUTTONUP => {
            button(a, h, 2 + hi(wp.0).clamp(1, 2) as u8, msg == WM_XBUTTONDOWN);
            return LRESULT(1);
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            a.send_input(Ev::Wheel { delta: hi(wp.0) as i16 as i32, horizontal: msg == WM_MOUSEHWHEEL })
        }
        // Only reached when the hook leaves the keys to this PC.
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            on_key(a, wp.0 as u16, (lp.0 >> 16 & 0xFF) as u16, lp.0 >> 24 & 1 != 0, down);
            if !a.live.load(Relaxed) {
                // Alt+F4 and the like keep their local meaning.
                return DefWindowProcW(h, msg, wp, lp);
            }
        }
        WM_SETCURSOR if lp.0 as u16 as u32 == HTCLIENT => {
            SetCursor(Some(current_cursor(a)));
            return LRESULT(1);
        }
        WM_PICTURE => {
            let quiet = QUIET.load(Relaxed);
            let _ = ShowWindow(h, if quiet { SW_SHOWNOACTIVATE } else { SW_SHOW });
            if !quiet {
                let _ = SetForegroundWindow(h);
            }
            if a.input_on {
                HINTING.store(true, Relaxed);
                show_note(h, "Ctrl+Alt+Shift+Q disconnects, +H minimises, +D shows diagnostics");
                SetTimer(Some(h), HINT_TIMER, 4000, None);
            }
        }
        WM_NOTE | WM_TIMER => {
            let note = a.note.lock().unwrap().clone();
            if msg == WM_NOTE && note.is_empty() && HINTING.load(Relaxed) {
                return LRESULT(0); // Going live must not wipe the hint.
            }
            HINTING.store(false, Relaxed);
            let _ = KillTimer(Some(h), HINT_TIMER);
            if !note.is_empty() {
                a.send_input(Ev::ReleaseAll);
                *a.mods.lock().unwrap() = Mods::default();
                if a.relative.load(Relaxed) {
                    set_relative(a, h, false);
                }
                show_note(h, &format!("{note}\nYour keyboard and mouse work on this PC. Ctrl+Alt+Shift+Q disconnects."));
            } else {
                show_note(h, "");
            }
            let mut p = POINT::default();
            if GetCursorPos(&mut p).is_ok() && WindowFromPoint(p) == h {
                SetCursor(Some(current_cursor(a)));
            }
        }
        WM_CURSOR => {
            let m = Box::from_raw(wp.0 as *mut Vec<u8>);
            let old = a.cursor.load(Relaxed);
            let new = if m.first() == Some(&0) { Some(HCURSOR::default()) } else { make_cursor(&m) };
            if let Some(c) = new {
                a.cursor.store(c.0 as isize, Relaxed);
                let mut p = POINT::default();
                if GetCursorPos(&mut p).is_ok() && WindowFromPoint(p) == h {
                    SetCursor(Some(current_cursor(a)));
                }
                if old > 0 {
                    let _ = DestroyIcon(HICON(old as *mut _));
                }
            }
        }
        WM_COMMAND => match VIRTUAL_KEY(wp.0 as u16) {
            VK_Q => a.quit(),
            VK_I => {
                a.immersive.fetch_xor(true, Relaxed);
                *a.mods.lock().unwrap() = Mods::default();
                a.set_title(now_us().saturating_sub(a.last_rx.load(Relaxed)) > LOST_US);
            }
            VK_M => set_relative(a, h, a.live.load(Relaxed) && !a.relative.load(Relaxed)),
            VK_F => toggle_fullscreen(h),
            // Takes the focus away too, which gives the keyboard back to this PC.
            VK_H => {
                let _ = ShowWindow(h, SW_MINIMIZE);
            }
            VK_D => {
                a.diag.fetch_xor(true, Relaxed);
            }
            _ => {}
        },
        WM_SETFOCUS => a.focused.store(true, Relaxed),
        WM_KILLFOCUS => lose_focus(a, h),
        WM_SIZE => {
            static MINIMISED: AtomicBool = AtomicBool::new(false);
            let mini = wp.0 as u32 == SIZE_MINIMIZED;
            if MINIMISED.swap(mini, Relaxed) && !mini {
                // Something may have happened meanwhile.
                a.post(WM_NOTE);
            }
            if !mini {
                a.window.store(pack(lp.0 as u16 as i32, hi(lp.0 as usize) as i32), Relaxed);
            }
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_CLOSE => a.quit(),
        WM_QUIT_NOW => PostQuitMessage(0),
        _ => return DefWindowProcW(h, msg, wp, lp),
    }
    LRESULT(0)
}

const NO_CURSOR_YET: isize = -1;

/// The host's cursor while its picture is live, else a normal arrow, so the
/// pointer never just vanishes.
fn current_cursor(a: &Shared) -> HCURSOR {
    let c = a.cursor.load(Relaxed);
    if !a.live.load(Relaxed) || c == NO_CURSOR_YET {
        return unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default();
    }
    if a.relative.load(Relaxed) { HCURSOR::default() } else { HCURSOR(c as *mut _) }
}

/// Rebuilds the host's cursor from its message (see `CursorWatch`).
fn make_cursor(m: &[u8]) -> Option<HCURSOR> {
    if m.get(1) != Some(&1) {
        return None;
    }
    let (hx, hy, w, h) = (u16_at(m, 2)?, u16_at(m, 4)?, u16_at(m, 6)? as i32, u16_at(m, 8)? as i32);
    let color = *m.get(10)? != 0;
    if w <= 0 || w > 256 || h <= 0 || h > 512 {
        return None;
    }
    let mask_len = ((w + 15) / 16 * 2 * h) as usize;
    let mask = m.get(11..11 + mask_len)?;
    let px = if color { Some(m.get(11 + mask_len..11 + mask_len + (w * h * 4) as usize)?) } else { None };
    unsafe {
        let hm = CreateBitmap(w, h, 1, 1, Some(mask.as_ptr() as *const _));
        let hc = px.map(|p| CreateBitmap(w, h, 1, 32, Some(p.as_ptr() as *const _))).unwrap_or_default();
        let ii = ICONINFO { fIcon: false.into(), xHotspot: hx as u32, yHotspot: hy as u32, hbmMask: hm, hbmColor: hc };
        let c = CreateIconIndirect(&ii).ok();
        let _ = DeleteObject(hm.into());
        if color {
            let _ = DeleteObject(hc.into());
        }
        c.map(|c| HCURSOR(c.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{key_input, CursorWatch, INJECT_TAG};

    #[test]
    fn mouse_scaling_is_exact_and_reaches_the_edges() {
        assert!((0..5120).all(|x| scale(x, 5120, 5120) == x));
        assert_eq!((scale(0, 960, 1920), scale(959, 960, 1920), scale(2000, 960, 1920)), (0, 1919, 1919));
    }

    #[test]
    fn input_is_only_captured_with_a_live_picture() {
        assert_eq!(trouble(0, "", true, 0), None);
        // Each of these alone gives the keyboard back to this PC.
        assert!(trouble(LOST_US + 1, "", true, 0).is_some());
        assert!(trouble(0, "capture refused", true, 0).unwrap().contains("capture refused"));
        assert!(trouble(0, "", false, 0).is_some());
        assert!(trouble(0, "", true, STUCK_US + 1).is_some());
    }

    #[test]
    fn releases_follow_their_press() {
        let mut k = KeyOwner([false; 256]);
        let win = VK_LWIN.0 as u32;
        // Pressed here before the picture came: its release stays here too.
        assert!(!k.take(win, true, false));
        assert!(!k.take(win, false, true));
        // Pressed on the host, then the picture went away.
        assert!(k.take(win, true, true));
        assert!(k.take(win, false, false));
        // A release is handed out once.
        assert!(!k.take(win, false, true));
    }

    #[test]
    fn cursor_shapes_survive_the_trip() {
        unsafe {
            // A monochrome-style and a colour cursor, straight from Windows.
            for id in [IDC_IBEAM, IDC_ARROW, IDC_HAND] {
                let c = LoadCursorW(None, id).unwrap();
                let s = crate::input::shape(c).unwrap();
                let mut m = vec![1, 1];
                m.extend(&s);
                let copy = make_cursor(&m).unwrap();
                assert_eq!(crate::input::shape(copy).unwrap(), s);
                let _ = DestroyIcon(HICON(copy.0));
            }
        }
    }

    static SEEN: Mutex<Vec<(u16, u16, bool, bool)>> = Mutex::new(Vec::new());

    unsafe extern "system" fn swallow(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        let k = &*(lp.0 as *const KBDLLHOOKSTRUCT);
        if code == HC_ACTION as i32 && k.dwExtraInfo == INJECT_TAG {
            SEEN.lock().unwrap().push((
                k.vkCode as u16, k.scanCode as u16, k.flags.contains(LLKHF_EXTENDED), !k.flags.contains(LLKHF_UP),
            ));
            return LRESULT(1);
        }
        CallNextHookEx(None, code, wp, lp)
    }

    /// Replays Win, Alt+Tab, Ctrl+Esc and awkward keys as the host would and
    /// catches them as the client would. Our hook swallows every one, so the
    /// desktop running the tests never sees them.
    #[test]
    #[ignore = "needs an interactive desktop; run with --ignored"]
    fn system_keys_replay_and_hook_agree() {
        assert!(CursorWatch::default().poll(true).is_some(), "this desktop is locked or not active");
        // F24 goes first: it does nothing if the hook turns out not to work.
        let keys: [(VIRTUAL_KEY, u16, bool); 12] = [
            (VK_F24, 0x76, false),
            (VK_LWIN, 0x5B, true), (VK_LMENU, 0x38, false), (VK_TAB, 0x0F, false), (VK_LCONTROL, 0x1D, false),
            (VK_ESCAPE, 0x01, false), (VK_RSHIFT, 0x36, true), (VK_RCONTROL, 0x1D, true), (VK_HOME, 0x47, true),
            (VK_NUMLOCK, 0x45, true), (VK_PAUSE, 0x45, false), (VK_UP, 0x48, true),
        ];
        unsafe {
            let hk = SetWindowsHookExW(WH_KEYBOARD_LL, Some(swallow), Some(GetModuleHandleW(None).unwrap().into()), 0)
                .unwrap();
            let mut want = vec![];
            for down in [true, false] {
                for (vk, scan, ext) in keys {
                    // Right Shift goes out unflagged on purpose (see key_input).
                    want.push((vk.0, scan, ext && vk != VK_RSHIFT, down));
                    let i = key_input(vk.0, scan, ext, down);
                    assert_eq!(SendInput(&[i], std::mem::size_of::<INPUT>() as i32), 1);
                    let until = now_us() + 300_000;
                    while SEEN.lock().unwrap().len() < want.len() && now_us() < until {
                        let mut m = MSG::default();
                        let _ = PeekMessageW(&mut m, None, 0, 0, PM_REMOVE);
                    }
                    if SEEN.lock().unwrap().len() < want.len() {
                        SendInput(&[key_input(vk.0, scan, ext, false)], std::mem::size_of::<INPUT>() as i32);
                        panic!("the hook did not see {vk:?}");
                    }
                }
            }
            let _ = UnhookWindowsHookEx(hk);
            let got = SEEN.lock().unwrap().clone();
            assert_eq!(got, want);
        }
    }
}
