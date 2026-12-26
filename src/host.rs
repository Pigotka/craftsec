//! Host: answers clients, streams the screen, replays input.

use crate::capture::*;
use crate::clip;
use crate::codec::{Encoder, Held};
use crate::colour::{self, Split};
use crate::diag::{cpu_times, HostTotals};
use crate::encoder::{INPUTS, OUTPUTS};
use crate::gfx::*;
use crate::input::*;
use crate::net::*;
use crate::proto::*;
use crate::sound;
use anyhow::{Context, Result};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering::*};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED};

#[derive(Clone)]
pub struct Opts {
    pub bind: SocketAddr,
    pub key: Key,
    pub display: usize,
    /// Synthetic source: width, height, fps.
    pub test: Option<(u32, u32, u32)>,
    pub text: bool,
    pub dry_input: bool,
    pub drop_permille: u32,
    pub stats: bool,
    /// Test aid: capture fails from this second on, for four seconds.
    pub fault: Option<u64>,
}

const TIMEOUT_US: u64 = 3_000_000;
/// Extra passes over a still image so that text gets sharp after motion.
const REFINE: u32 = 10;

struct Shared {
    tx: StreamTx,
    hello: Hello,
    stop: AtomicBool,
    want_key: AtomicBool,
    want_cursor: AtomicBool,
    rect: Mutex<RECT>,
    /// Why there is no picture right now; empty when all is well.
    problem: Mutex<String>,
    born: std::time::Instant,
    /// New images of the screen, not counting repeats of a still one.
    pictures: AtomicU64,
    clip: clip::Link,
    want_sound: AtomicU8,
    /// Totals for the client's diagnostics.
    frames: AtomicU64,
    encode_us: AtomicU64,
    send_us: AtomicU64,
    /// From the client: what the network can take, and its round trip.
    kbps: AtomicU32,
    trip: AtomicU64,
}

impl Shared {
    fn totals(&self) -> HostTotals {
        let (idle, cpu) = cpu_times();
        HostTotals {
            clock: now_us(),
            pictures: self.pictures.load(Relaxed),
            frames: self.frames.load(Relaxed),
            encode_us: self.encode_us.load(Relaxed),
            send_us: self.send_us.load(Relaxed),
            resent: self.tx.resent.load(Relaxed),
            idle,
            cpu,
        }
    }
}

struct Active {
    sh: Arc<Shared>,
    win: ReplayWindow,
    next_input: u32,
    threads: Vec<JoinHandle<()>>,
}

impl Active {
    fn stop(self, inj: &mut Injector) {
        self.sh.stop.store(true, Relaxed);
        inj.release_all();
        for t in self.threads {
            let _ = t.join();
        }
        let ((ok, refused), n) = (inj.take_counts(), self.sh.pictures.load(Relaxed));
        println!(
            "{} disconnected. Pictures sent: {n}. Input events: {ok} delivered, {refused} refused.",
            self.sh.tx.session.peer.ip()
        );
    }
}

struct Pending {
    session: Session,
    hello: Hello,
    request: Vec<u8>,
    reply: Vec<u8>,
}

pub fn run(o: Opts) -> Result<()> {
    let sock = Arc::new(open_socket(o.bind)?);
    println!("Sharing this PC. On your main PC run:\n    craftsec connect {}", pc_name());
    if !o.dry_input && !is_elevated() {
        println!("Note: started without administrator rights, so programs running as administrator will ignore your input.");
    }
    boost_thread();
    // Lets the loop below notice silent clients while recv blocks.
    let last_rx = Arc::new(AtomicU64::new(0));
    spawn_watchdog(sock.local_addr()?, last_rx.clone());
    // Whoever picked a display of their own also arranges them.
    if o.test.is_none() && !o.dry_input && o.display == 0 {
        std::thread::spawn(crate::screens::watch);
    }

    let mut active: Option<Active> = None;
    let mut pending: Option<Pending> = None;
    let mut refused: Option<u64> = None;
    let mut inj = Injector::new(o.dry_input);
    let (mut buf, mut plain) = ([0u8; 2048], [0u8; 2048]);
    loop {
        // Windows reports ICMP errors of earlier sends here; ignore them.
        let Ok((n, from)) = sock.recv_from(&mut buf) else { continue };
        let d = &buf[..n];
        if active.is_some() && now_us().saturating_sub(last_rx.load(Relaxed)) > TIMEOUT_US {
            active.take().unwrap().stop(&mut inj);
        }
        let Some(sid) = u32_at(d, 1) else { continue };
        match d[0] {
            P_HELLO => {
                if let Some(p) = pending.as_ref().filter(|p| p.request == d) {
                    let _ = sock.send_to(&p.reply, from);
                    continue;
                }
                if active.as_ref().is_some_and(|a| a.sh.tx.session.sid == sid) {
                    continue;
                }
                match accept(&sock, from, &o.key, d) {
                    Ok((session, hello, reply)) => {
                        let _ = sock.send_to(&reply, from);
                        pending = Some(Pending { session, hello, request: d.to_vec(), reply });
                    }
                    // Anybody can try, so the log must not grow with every attempt.
                    Err(e) if refused.is_none_or(|t| now_us() - t > 60_000_000) => {
                        refused = Some(now_us());
                        println!("Refused {}: {e} (does it have the same craftsec.key?)", from.ip());
                    }
                    Err(_) => {}
                }
            }
            P_PROBE => {
                // Strangers on the internet do not learn that there is a host.
                let stranger = |r: &Vec<u8>| r.len() == 5 && !nearby(from.ip());
                if let Some(r) = answer_probe(&o.key, d, active.is_some(), &pc_name()).filter(|r| !stranger(r)) {
                    let _ = sock.send_to(&r, from);
                }
            }
            P_DATA => {
                // A handshake only counts once its owner proves it has the keys,
                // so a replayed hello cannot throw out the current client.
                if pending.as_ref().is_some_and(|p| p.session.sid == sid && p.session.peer == from) {
                    let mut win = ReplayWindow::new();
                    let p = pending.as_ref().unwrap();
                    let Some(len) = p.session.open(d, &mut plain, &mut win) else { continue };
                    if let Some(a) = active.take() {
                        a.stop(&mut inj);
                    }
                    let p = pending.take().unwrap();
                    last_rx.store(now_us(), Relaxed);
                    let mut a = start(&o, p.session, p.hello);
                    a.win = win;
                    active = Some(a);
                    if handle(active.as_mut().unwrap(), &plain[..len], &mut inj) {
                        active.take().unwrap().stop(&mut inj);
                    }
                    continue;
                }
                let Some(a) = active.as_mut() else { continue };
                let s = &a.sh.tx.session;
                if s.sid != sid || s.peer != from {
                    continue;
                }
                if let Some(len) = s.clone().open(d, &mut plain, &mut a.win) {
                    last_rx.store(now_us(), Relaxed);
                    if handle(a, &plain[..len], &mut inj) {
                        active.take().unwrap().stop(&mut inj);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Pokes the receive loop once a second so timeouts fire without traffic.
fn spawn_watchdog(addr: SocketAddr, last_rx: Arc<AtomicU64>) {
    std::thread::spawn(move || {
        let ip = if addr.ip().is_unspecified() { "127.0.0.1".parse().unwrap() } else { addr.ip() };
        let Ok(s) = std::net::UdpSocket::bind((ip, 0)) else { return };
        loop {
            std::thread::sleep(Duration::from_secs(1));
            if now_us().saturating_sub(last_rx.load(Relaxed)) > TIMEOUT_US {
                let _ = s.send_to(&[0; 5], (ip, addr.port()));
            }
        }
    });
}

/// Processes one decrypted packet. Returns true when the client says goodbye.
fn handle(a: &mut Active, p: &[u8], inj: &mut Injector) -> bool {
    let sh = &a.sh;
    match p.first() {
        Some(&T_PING) => {
            let mut r = vec![T_PONG];
            r.extend(p.get(1..9).unwrap_or(&[0; 8]));
            r.extend(now_us().to_le_bytes());
            r.extend(sh.tx.last_id().map_or(0, |i| i + 1).to_le_bytes());
            r.extend(sh.problem.lock().unwrap().bytes().take(PROBLEM_MAX));
            sh.tx.session.send(&r);
            if p.get(9) == Some(&1) {
                sh.clip.on.store(true, Relaxed);
                sh.tx.session.send(&[T_CLIP_ON]);
            }
            sh.want_sound.store(p.get(10).copied().unwrap_or(0), Relaxed);
            if let (Some(k), Some(t)) = (u32_at(p, 12), u32_at(p, 16)) {
                sh.kbps.store(k.clamp(500, sh.hello.kbps.max(500)), Relaxed);
                sh.trip.store(t as u64, Relaxed);
            }
            if p.get(11) == Some(&1) {
                sh.tx.session.send(&sh.totals().encode());
            }
        }
        Some(&T_NACK) => {
            if !sh.tx.retransmit(p) {
                sh.want_key.store(true, Relaxed);
            }
        }
        Some(&T_RESYNC) => sh.want_key.store(true, Relaxed),
        Some(&T_INPUT) => {
            let Some(first) = u32_at(p, 1) else { return false };
            inj.rect = *sh.rect.lock().unwrap();
            for (i, e) in p[5..].chunks_exact(EV_LEN).enumerate() {
                // Packets repeat unacknowledged events; replay each one once.
                if first.wrapping_add(i as u32) == a.next_input {
                    a.next_input = a.next_input.wrapping_add(1);
                    if let Some(e) = Ev::decode(e) {
                        inj.apply(e);
                    }
                }
            }
            let mut r = vec![T_INPUT_ACK];
            r.extend(a.next_input.to_le_bytes());
            sh.tx.session.send(&r);
        }
        Some(&(T_CLIP | T_CLIP_ACK)) => sh.clip.handle(p, &|r| sh.tx.session.send(r)),
        Some(&T_BYE) => return true,
        _ => {}
    }
    false
}

fn start(o: &Opts, session: Session, hello: Hello) -> Active {
    session.drop_permille.store(o.drop_permille, Relaxed);
    println!("{} connected (up to {} fps, {} Mbit/s).", session.peer.ip(), hello.fps, hello.kbps / 1000);
    let room = session.room();
    let sh = Arc::new(Shared {
        tx: StreamTx::new(Arc::new(session)),
        hello,
        stop: AtomicBool::new(false),
        want_key: AtomicBool::new(false),
        want_cursor: AtomicBool::new(false),
        rect: Mutex::new(RECT::default()),
        problem: Mutex::new(String::new()),
        born: std::time::Instant::now(),
        pictures: AtomicU64::new(0),
        clip: clip::Link::new(hello.kbps, room),
        want_sound: AtomicU8::new(0),
        frames: AtomicU64::new(0),
        encode_us: AtomicU64::new(0),
        send_us: AtomicU64::new(0),
        kbps: AtomicU32::new(hello.kbps),
        trip: AtomicU64::new(0),
    });
    let (s1, s2, o1) = (sh.clone(), sh.clone(), o.clone());
    let video = std::thread::spawn(move || {
        boost_thread();
        let mut said = String::new();
        while !s1.stop.load(Relaxed) {
            if let Err(e) = stream(&o1, &s1) {
                let e = format!("{e:#}");
                *s1.problem.lock().unwrap() = e.clone();
                if e != said {
                    println!("No picture to send. {e}");
                    said = e;
                }
                // Mode switches and the lock screen take a moment to settle.
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    });
    // Not joined later: a hung program may keep the clipboard waiting. What was
    // copied here before the client came stays here.
    let s3 = sh.clone();
    std::thread::spawn(move || clip::run(&s3.clip, true, || s3.stop.load(Relaxed), || true));
    let s4 = sh.clone();
    std::thread::spawn(move || sound::capture(&s4.want_sound, || s4.stop.load(Relaxed), |p| s4.tx.session.send(p)));
    let real = !o.dry_input;
    let cursor = std::thread::spawn(move || {
        let (mut w, mut mouse, mut checked) = (CursorWatch::default(), MouseStandIn::default(), 0);
        while !s2.stop.load(Relaxed) {
            if real && now_us() - checked > 1_000_000 {
                checked = now_us();
                mouse.check();
            }
            if let Some(m) = w.poll(s2.want_cursor.swap(false, Relaxed)) {
                s2.tx.send(K_CURSOR, now_us(), m);
            }
            s2.clip.tick(now_us(), s2.trip.load(Relaxed), &|p| s2.tx.session.send(p));
            std::thread::sleep(Duration::from_millis(4));
        }
    });
    Active { sh, win: ReplayWindow::new(), next_input: 0, threads: vec![video, cursor] }
}

struct Job {
    out: usize,
    input: usize,
    mapped: Held,
    key: bool,
    ts: u64,
    submitted: u64,
    /// Colour details instead of a video frame.
    detail: bool,
}

fn stream(o: &Opts, sh: &Arc<Shared>) -> Result<()> {
    let faulty = |o: &Opts| o.fault.is_some_and(|s| (s..s + 4).contains(&(sh.born.elapsed().as_secs())));
    anyhow::ensure!(!faulty(o), "simulated capture failure");
    // The lock screen is a different desktop; follow the user there if we may.
    attach_input_desktop();
    let mut src: Box<dyn Source> = match o.test {
        Some((w, h, fps)) => Box::new(TestPattern::new(w, h, fps, o.text)?),
        None => Box::new(Desktop::open(o.display)?),
    };
    let (w, h) = src.size();
    *sh.rect.lock().unwrap() = src.rect();
    let fps = sh.hello.fps as u32;
    let enc = Encoder::new(src.gpu(), w, h, fps, video_share(&sh.hello, sh.hello.kbps), INPUTS, OUTPUTS, sh.hello.parts)?;
    // Without it the picture is as good as ordinary video.
    let detail = sh.hello.detail.then(|| Encoder::new(src.gpu(), w, h, DETAIL_FPS, sh.hello.kbps / DETAIL_SHARE, DETAILS, DETAILS, false));
    let detail = detail.and_then(|d| d.map_err(|e| println!("No full colour: {e:#}")).ok());
    println!("Capturing the screen at {w}x{h}.");

    let (free_tx, free_rx) = channel();
    (0..OUTPUTS).for_each(|i| free_tx.send(i).unwrap());
    let (spare_tx, spare_rx) = channel();
    (0..DETAILS).for_each(|i| spare_tx.send(i).unwrap());
    let (job_tx, job_rx) = channel::<Job>();
    let busy: [AtomicBool; INPUTS] = Default::default();
    let failed = AtomicBool::new(false);

    std::thread::scope(|sc| {
        let out = sc.spawn(|| {
            boost_thread();
            let r = collect(o, sh, &enc, detail.as_ref(), &busy, job_rx, free_tx, spare_tx);
            failed.store(true, Relaxed);
            r
        });
        // `job_tx` moves in, so the collector ends when capture does.
        let r = capture_loop(o, sh, src.as_mut(), &enc, detail.as_ref(), &busy, &failed, job_tx, free_rx, spare_rx, fps, &|| faulty(o));
        out.join().unwrap().and(r)
    })
}

/// Part of the data rate for colour details, how many a second it is meant for,
/// and how many can be under way.
const DETAIL_SHARE: u32 = 5;
const DETAIL_FPS: u32 = 10;
const DETAILS: usize = 2;

fn video_share(h: &Hello, kbps: u32) -> u32 {
    if h.detail { kbps - kbps / DETAIL_SHARE } else { kbps }
}

/// Decides when colour details are worth sending: soon after the image comes to
/// rest, a few times more as the video gets sharper, and now and then in
/// between, for the parts that rest while others move.
struct DetailPlan {
    /// Without a new image for this long, the screen rests.
    rest: u64,
    key: bool,
    /// The image is not the one the last details were for.
    stale: bool,
    changed_at: u64,
    sent_at: u64,
    left: u32,
}

impl DetailPlan {
    fn new(fps: u32) -> DetailPlan {
        let rest = (2_500_000 / fps as u64).max(25_000);
        DetailPlan { rest, key: true, stale: false, changed_at: 0, sent_at: 0, left: 0 }
    }
    fn changed(&mut self, now: u64) {
        (self.stale, self.changed_at, self.left) = (true, now, 4);
    }
    /// `sharp`: the video has no repeats left to send for this image.
    fn due(&self, now: u64, sharp: bool) -> bool {
        let since = now.saturating_sub(self.sent_at);
        let rests = now.saturating_sub(self.changed_at) > self.rest;
        match (self.left, rests) {
            (0, _) => false,
            (_, false) => self.stale && since > 200_000,
            // The last one waits for the final video frame.
            (1, true) => sharp && since > 70_000,
            _ => self.stale || since > 70_000,
        }
    }
    fn sent(&mut self, now: u64) {
        (self.key, self.stale, self.sent_at) = (false, false, now);
        self.left -= 1;
    }
}

/// Keeps to the client's frame rate limit. A display that runs at the same rate
/// is never held back: that would only add delay.
struct Pace {
    step: u64,
    /// When the last frame was sent, and when it should have been.
    sent: u64,
    slot: u64,
}

impl Pace {
    fn new(fps: u32) -> Pace {
        Pace { step: 1_000_000 / fps as u64, sent: 0, slot: 0 }
    }
    /// When the next frame may go: a new image, or a repeat of a still one.
    fn due(&self, fresh: bool) -> u64 {
        if fresh { self.slot + self.step * 3 / 4 } else { self.sent + self.step * 3 / 2 }
    }
    fn sent(&mut self, now: u64) {
        self.slot = (self.slot + self.step * 19 / 20).max(now.saturating_sub(self.step / 4));
        self.sent = now;
    }
}

#[allow(clippy::too_many_arguments)]
fn capture_loop(
    o: &Opts, sh: &Shared, src: &mut dyn Source, enc: &Encoder, detail: Option<&Encoder>, busy: &[AtomicBool; INPUTS],
    failed: &AtomicBool, jobs: Sender<Job>, free: Receiver<usize>, spare: Receiver<usize>, fps: u32, faulty: &dyn Fn() -> bool,
) -> Result<()> {
    // Images of the screen, and the same ones turned into video by us, because
    // the details have to match exactly how the colours were averaged.
    let ((w, h), gpu) = (src.size(), src.gpu().clone());
    let split = Split::new(&gpu, w, h)?;
    let (mut shots, mut views) = (vec![], vec![]);
    for _ in 0..INPUTS {
        let t = gpu.texture(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, 1, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE, false)?;
        let mut v = None;
        unsafe { gpu.dev.CreateShaderResourceView(&t, None, Some(&mut v))? };
        shots.push(t);
        views.push(v.context("view of the screen")?);
    }
    let video = enc.inputs().iter().map(|t| colour::targets(&gpu, t)).collect::<Result<Vec<_>>>()?;
    let planes = detail.map(|d| d.inputs().iter().map(|t| colour::targets(&gpu, t)).collect::<Result<Vec<_>>>()).transpose()?;
    let mut plan = DetailPlan::new(fps);
    let add_detail = |plan: &mut DetailPlan, last: Option<usize>, sharp: bool| -> Result<()> {
        let (Some(d), Some(planes), Some(l), now) = (detail, &planes, last, now_us()) else { return Ok(()) };
        if plan.due(now, sharp) {
            if let Ok(out) = spare.try_recv() {
                split.detail(&views[l], &planes[out]);
                let mapped = d.submit(out, out, plan.key, now)?;
                let _ = jobs.send(Job { out, input: l, mapped, key: plan.key, ts: now, submitted: now, detail: true });
                plan.sent(now);
            }
        }
        Ok(())
    };
    let mut pace = Pace::new(fps);
    let mut clock = FullClock::new(&gpu);
    let (mut cur, mut last) = (0usize, None::<usize>);
    let (mut fresh, mut ts, mut refine) = (false, 0u64, 0u32);
    let (mut key_at, mut kbps) = (0u64, sh.hello.kbps);
    let mut key = true;
    let (opened, mut nudged, mut drawn) = (now_us(), 0u64, false);
    // Lasts as long as this thread: keep the screen on while somebody watches.
    unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
    while !sh.stop.load(Relaxed) && !failed.load(Relaxed) && !faulty() {
        if sh.want_key.swap(false, Relaxed) && now_us() - key_at > 200_000 {
            key = true;
        }
        let due = pace.due(fresh);
        let idle = !(fresh || refine > 0 || (key && last.is_some()));
        let wait = if idle { if plan.left > 0 { 5 } else { 20 } } else { (due.saturating_sub(now_us()) / 1000).min(20) as u32 };
        match src.grab(wait, &shots[cur])? {
            Grab::New(t) => {
                (fresh, ts) = (true, t);
                sh.pictures.fetch_add(1, Relaxed);
                if !drawn {
                    drawn = true;
                    sh.problem.lock().unwrap().clear();
                }
            }
            Grab::Nothing => {}
            Grab::Lost => return Ok(()),
        }
        let now = now_us();
        clock.update(now, false);
        if let (false, Some(why)) = (drawn, src.why_silent()) {
            if now - nudged > 500_000 {
                nudged = now;
                if !o.dry_input {
                    wake_screen();
                }
            }
            let mut p = sh.problem.lock().unwrap();
            if now - opened > 3_000_000 && *p != why {
                println!("No picture to send. {why}");
                *p = why.into();
            }
        }
        // A new image goes first; its details may follow right behind it.
        if !key && !(fresh && now >= pace.due(true)) {
            add_detail(&mut plan, last, refine == 0)?;
        }
        let input = if fresh && now >= pace.due(true) {
            cur
        } else if !fresh && (key || refine > 0) && now >= pace.due(false) {
            let Some(l) = last.filter(|l| !busy[*l].load(Acquire)) else { continue };
            ts = now;
            l
        } else {
            continue;
        };
        let Ok(out) = free.recv() else { break };
        let want = sh.kbps.load(Relaxed);
        if want.abs_diff(kbps) > kbps / 40 || (want != kbps && want == sh.hello.kbps) {
            // Without it the picture is late on a slow network, but still there.
            let more = detail.map_or(Ok(()), |d| d.set_rate(want / DETAIL_SHARE));
            if let Err(e) = enc.set_rate(video_share(&sh.hello, want)).and(more) {
                println!("The data rate cannot be changed: {e:#}");
            }
            kbps = want;
        }
        busy[input].store(true, Release);
        let submitted = now_us();
        if input == cur {
            split.video(&views[input], &video[input]);
        }
        let mapped = enc.submit(input, out, key, ts)?;
        if jobs.send(Job { out, input, mapped, key, ts, submitted, detail: false }).is_err() {
            break;
        }
        if key {
            key_at = submitted;
            key = false;
            plan.key = true;
            plan.changed(submitted);
            refine = REFINE;
        }
        pace.sent(submitted);
        if fresh {
            fresh = false;
            refine = REFINE;
            plan.changed(submitted);
            last = Some(input);
            // One more input than outputs, plus `last`: there is always a free one.
            cur = (0..INPUTS).find(|i| Some(*i) != last && !busy[*i].load(Acquire)).unwrap_or(cur);
            add_detail(&mut plan, last, false)?;
            clock.update(submitted, true);
        } else {
            refine = refine.saturating_sub(1);
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn collect(
    o: &Opts, sh: &Shared, enc: &Encoder, detail: Option<&Encoder>, busy: &[AtomicBool; INPUTS], jobs: Receiver<Job>,
    free: Sender<usize>, spare: Sender<usize>,
) -> Result<()> {
    let (mut n, mut bytes, mut t_enc, mut t_send, mut since) = (0u64, 0u64, 0u64, 0u64, now_us());
    for j in jobs {
        if let (true, Some(d)) = (j.detail, detail) {
            let mut data = vec![];
            d.finish(j.out, j.mapped, |p, _| data.extend_from_slice(p)).context("encoding colours")?;
            let _ = spare.send(j.out);
            bytes += data.len() as u64;
            sh.tx.send(if j.key { K_DETAIL_KEY } else { K_DETAIL }, j.ts, data);
            continue;
        }
        // What is ready goes out while the rest is still being encoded.
        let mut m = sh.tx.begin(if j.key { K_VIDEO_KEY } else { K_VIDEO }, j.ts);
        let mut done = 0;
        enc.finish(j.out, j.mapped, |p, last| {
            if last {
                done = now_us();
            }
            bytes += p.len() as u64;
            sh.tx.grow(&mut m, p, last);
        })
        .context("encoding")?;
        busy[j.input].store(false, Release);
        let _ = free.send(j.out);
        if j.key {
            // The client discards everything before a key frame.
            sh.want_cursor.store(true, Relaxed);
        }
        let now = now_us();
        n += 1;
        t_enc += done - j.submitted;
        t_send += now - done;
        sh.encode_us.fetch_add(done - j.submitted, Relaxed);
        sh.send_us.fetch_add(now - done, Relaxed);
        sh.frames.fetch_add(1, Relaxed);
        if now - since > 1_000_000 {
            if o.stats {
                println!(
                    "host: {:5.1} fps  {:6.1} Mbit/s  encode {:.2} ms  send {:.2} ms  resent {}",
                    n as f64 * 1e6 / (now - since) as f64,
                    bytes as f64 * 8.0 / (now - since) as f64,
                    t_enc as f64 / n as f64 / 1000.0,
                    t_send as f64 / n as f64 / 1000.0,
                    sh.tx.resent.load(Relaxed),
                );
            }
            (n, bytes, t_enc, t_send, since) = (0, 0, 0, 0, now);
        }
    }
    Ok(())
}

pub fn pc_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or("PC-NAME".into())
}

pub fn boost_thread() {
    use windows::Win32::System::Threading::*;
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends the newest image whenever allowed. Returns frames per second and
    /// the longest time an image had to wait.
    fn play(display_hz: f64, limit: u32) -> (f64, u64) {
        let (mut p, mut image, mut waiting, mut n, mut worst) = (Pace::new(limit), 0u64, None, 0, 0);
        const START: u64 = 1_000_000_000;
        for t in (START..START + 20_000_000).step_by(100) {
            if (t - START) as f64 >= image as f64 * 1e6 / display_hz {
                image += 1;
                waiting = Some(t);
            }
            if let Some(since) = waiting.filter(|_| t >= p.due(true)) {
                p.sent(t);
                waiting = None;
                n += 1;
                worst = worst.max(t - since);
            }
        }
        (n as f64 / 20.0, worst)
    }

    #[test]
    fn details_follow_rest_and_stay_rare_in_motion() {
        let run = |moving: &dyn Fn(u64) -> bool, ms: u64| {
            let (mut p, mut at) = (DetailPlan::new(144), vec![]);
            for t in 1000..1000 + ms {
                let now = t * 1000;
                if moving(t - 1000) {
                    p.changed(now);
                }
                if p.due(now, now - p.changed_at > 150_000) {
                    p.sent(now);
                    at.push(t - 1000);
                }
            }
            at
        };
        let once = run(&|t| t == 0, 5000);
        assert!(once.len() == 4 && once[0] <= 26 && once[3] >= 150 && once[3] < 400, "{once:?}");
        let always = run(&|t| t % 7 == 0, 5000);
        assert!((20..=26).contains(&always.len()), "{}", always.len());
        assert_eq!(run(&|_| false, 1000).len(), 0);
    }

    #[test]
    fn frame_rate_limit_holds_without_adding_delay() {
        for (hz, limit) in [(60.0, 30), (144.0, 30), (144.0, 60), (165.0, 144), (60.0, 20)] {
            let (fps, _) = play(hz, limit);
            assert!(fps < limit as f64 * 1.07 && fps > limit as f64 * 0.9, "{hz} Hz limited to {limit}: {fps}");
        }
        // Same rate, give or take, or a slower display: every image goes at once.
        for (hz, limit) in [(144.0, 144), (144.3, 144), (143.8, 144), (60.0, 59), (60.0, 144)] {
            let (fps, wait) = play(hz, limit);
            assert!((fps - hz).abs() < 0.3 && wait <= 100, "{hz} Hz with limit {limit}: {fps} fps, waits {wait} us");
        }
    }
}
