//! Shared clipboard: text, rich text and pictures, in both directions.
//!
//! Contents travel in small acknowledged chunks beside the video, slowly enough
//! not to disturb it. Files are not supported.

use crate::proto::*;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::Mutex;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND};
use windows::Win32::System::DataExchange::*;
use windows::Win32::System::Memory::*;
use windows::Win32::UI::WindowsAndMessaging::*;

/// Largest contents we carry; an uncompressed 5120x1440 screenshot is 29 MB.
pub const MAX: usize = 64 << 20;
const HDR: usize = 1 + 4 + 4 + 4;
/// Chunks sent but not confirmed. Also what keeps a slow network from flooding.
const WINDOW: usize = 128;
/// On a fast network, in kbit/s; on a slow one it gets half as much as the video.
const RATE: u32 = 200_000;

// ------------------------------------------------------------------- contents

/// What one copy put on the clipboard: format code and data.
pub type Content = Vec<(u8, Vec<u8>)>;

const TEXT: u8 = 1;
const DIB: u8 = 2;
const HTML: u8 = 3;
const RTF: u8 = 4;
const PNG: u8 = 5;
/// Marks that password managers set to stay out of the clipboard history. They
/// are passed on, so the other PC respects them as well.
const MARKS: std::ops::RangeInclusive<u8> = 6..=8;

fn encode(c: &Content) -> Vec<u8> {
    let mut v = vec![];
    for (code, d) in c {
        v.push(*code);
        v.extend((d.len() as u32).to_le_bytes());
        v.extend(d);
    }
    v
}

fn decode(mut b: &[u8]) -> Option<Content> {
    let mut c = Content::new();
    while !b.is_empty() {
        let (code, len) = (b[0], u32_at(b, 1)? as usize);
        let d = b.get(5..5usize.checked_add(len)?)?;
        // Unknown formats, perhaps from a newer version, are skipped.
        if let Some(d) = tidy(code, d) {
            c.push((code, d));
        }
        b = &b[5 + len..];
    }
    Some(c)
}

/// Cuts padding that Windows adds, ends strings properly, refuses nonsense.
fn tidy(code: u8, d: &[u8]) -> Option<Vec<u8>> {
    match code {
        TEXT => {
            let mut v: Vec<u8> = d.chunks_exact(2).take_while(|c| *c != [0, 0]).flatten().copied().collect();
            v.extend([0, 0]);
            Some(v)
        }
        HTML | RTF => {
            let mut v: Vec<u8> = d.iter().take_while(|c| **c != 0).copied().collect();
            v.push(0);
            Some(v)
        }
        DIB => d.get(..dib_len(d)?).map(<[u8]>::to_vec),
        PNG => d.starts_with(b"\x89PNG").then(|| d.to_vec()),
        c if MARKS.contains(&c) => {
            let mut v = d[..d.len().min(4)].to_vec();
            v.resize(4, 0);
            Some(v)
        }
        _ => None,
    }
}

/// Size of a packed bitmap according to its own header.
fn dib_len(d: &[u8]) -> Option<usize> {
    let (hdr, w, h) = (u32_at(d, 0)? as u64, u32_at(d, 4)? as i32, u32_at(d, 8)? as i32);
    let (bpp, comp, size, used) = (u16_at(d, 14)? as u64, u32_at(d, 16)?, u32_at(d, 20)? as u64, u32_at(d, 32)? as u64);
    if !(40..=1024).contains(&hdr) || w <= 0 || h == 0 || bpp > 32 || used > 256 {
        return None;
    }
    let masks = match (comp, hdr) {
        (3, 40) => 12,
        (6, 40) => 16,
        _ => 0,
    };
    let colours = if used == 0 && bpp <= 8 { 1 << bpp } else { used };
    let bits = match comp {
        0 | 3 | 6 => (w as u64 * bpp).div_ceil(32) * 4 * h.unsigned_abs() as u64,
        _ => size,
    };
    usize::try_from(hdr + masks + colours * 4 + bits).ok().filter(|n| *n <= d.len())
}

fn hash(b: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    b.hash(&mut h);
    h.finish()
}

// ------------------------------------------------------------------- transfer

struct Outgoing {
    /// Contents of one packet.
    chunk: usize,
    id: u32,
    data: Vec<u8>,
    /// First chunk not confirmed yet, and first never sent.
    base: usize,
    next: usize,
    count: usize,
    got: Vec<bool>,
    sent_at: Vec<u64>,
    last_tick: u64,
    /// Bytes per millisecond, and thousandths of a byte we may send now.
    rate: u64,
    credit: u64,
}

impl Outgoing {
    fn new(rate: u64, chunk: usize) -> Self {
        Outgoing { chunk, id: 0, data: vec![], base: 0, next: 0, count: 0, got: vec![], sent_at: vec![], last_tick: 0, rate, credit: 0 }
    }

    /// Replaces whatever is still on its way: only the newest copy matters.
    fn start(&mut self, data: Vec<u8>) {
        let n = data.len().div_ceil(self.chunk).max(1);
        *self = Outgoing {
            chunk: self.chunk, id: self.id + 1, data, base: 0, next: 0, count: n, got: vec![false; n], sent_at: vec![0; n],
            last_tick: self.last_tick, rate: self.rate, credit: self.credit,
        };
    }

    fn packet(&self, i: usize) -> Vec<u8> {
        let mut p = vec![T_CLIP];
        for v in [self.id, i as u32, self.count as u32] {
            p.extend(v.to_le_bytes());
        }
        p.extend(self.data.chunks(self.chunk).nth(i).unwrap_or_default());
        p
    }

    fn tick(&mut self, now: u64, rtt: u64, send: &dyn Fn(&[u8])) {
        let passed = now.saturating_sub(self.last_tick).min(10_000);
        self.last_tick = now;
        if self.base == self.count {
            return;
        }
        let cost = self.chunk as u64 * 1000;
        self.credit = (self.credit + passed * self.rate).min(cost.max(10_000 * self.rate));
        let again = 30_000 + rtt * 2;
        for i in self.base..(self.base + WINDOW).min(self.count) {
            if self.credit < cost {
                break;
            }
            let fresh = i >= self.next;
            if !fresh && (self.got[i] || now.saturating_sub(self.sent_at[i]) < again) {
                continue;
            }
            send(&self.packet(i));
            self.sent_at[i] = now;
            self.next = self.next.max(i + 1);
            self.credit -= cost;
        }
    }

    fn on_ack(&mut self, p: &[u8]) -> Option<()> {
        let (id, next, bits) = (u32_at(p, 1)?, u32_at(p, 5)? as usize, u64_at(p, 9)?);
        if id != self.id || next > self.count {
            return None;
        }
        self.got[..next].fill(true);
        for k in (0..64).filter(|k| bits >> k & 1 != 0) {
            if let Some(g) = self.got.get_mut(next + 1 + k) {
                *g = true;
            }
        }
        while self.got.get(self.base) == Some(&true) {
            self.base += 1;
        }
        if self.base == self.count {
            self.data = vec![];
        }
        Some(())
    }
}

struct Incoming {
    chunk: usize,
    id: u32,
    count: usize,
    next: usize,
    have: usize,
    len: usize,
    got: Vec<bool>,
    data: Vec<u8>,
}

impl Incoming {
    fn new(chunk: usize) -> Self {
        Incoming { chunk, id: 0, count: 0, next: 0, have: 0, len: 0, got: vec![], data: vec![] }
    }

    /// Returns the contents once the last missing chunk is here.
    fn push(&mut self, p: &[u8], send: &dyn Fn(&[u8])) -> Option<Vec<u8>> {
        let (id, i, count) = (u32_at(p, 1)?, u32_at(p, 5)? as usize, u32_at(p, 9)? as usize);
        let (pay, full) = (&p[HDR..], self.chunk);
        if id < self.id || count == 0 || count > MAX.div_ceil(full) || i >= count {
            return None;
        }
        if id > self.id {
            *self = Incoming { chunk: full, id, count, next: 0, have: 0, len: 0, got: vec![false; count], data: vec![0; count * full] };
        }
        let last = i + 1 == self.count;
        if count != self.count || pay.len() > full || (!last && pay.len() != full) {
            return None;
        }
        let fresh = !self.got[i];
        let mut whole = None;
        if fresh {
            self.got[i] = true;
            self.have += 1;
            self.data[i * full..i * full + pay.len()].copy_from_slice(pay);
            if last {
                self.len = i * full + pay.len();
            }
            while self.got.get(self.next) == Some(&true) {
                self.next += 1;
            }
            if self.have == self.count {
                self.data.truncate(self.len);
                whole = Some(std::mem::take(&mut self.data));
            }
        }
        // Confirm in batches, but at once if anything is out of the ordinary.
        if !fresh || last || self.have % 8 == 0 || self.have != self.next || whole.is_some() {
            let mut a = vec![T_CLIP_ACK];
            a.extend(self.id.to_le_bytes());
            a.extend((self.next as u32).to_le_bytes());
            let bits = (0..64).filter(|k| self.got.get(self.next + 1 + k) == Some(&true)).fold(0u64, |b, k| b | 1 << k);
            a.extend(bits.to_le_bytes());
            send(&a);
        }
        whole
    }
}

/// One PC's end of the shared clipboard, used by the network threads and by the
/// thread that watches the clipboard.
pub struct Link {
    /// The other side takes part too (older versions do not).
    pub on: AtomicBool,
    fresh_start: AtomicBool,
    out: Mutex<Outgoing>,
    inc: Mutex<Incoming>,
    inbox: Mutex<Option<Vec<u8>>>,
}

impl Link {
    /// `kbps` is what the video may use, `room` what fits into a packet.
    pub fn new(kbps: u32, room: usize) -> Link {
        let kbps = if kbps < SLOW_KBPS { kbps / 2 } else { RATE };
        Link {
            on: AtomicBool::new(false),
            fresh_start: AtomicBool::new(false),
            out: Mutex::new(Outgoing::new(kbps as u64 / 8, room - HDR)),
            inc: Mutex::new(Incoming::new(room - HDR)),
            inbox: Mutex::new(None),
        }
    }

    /// The other side was replaced: forget half-done work and offer ours again.
    pub fn reset(&self, room: usize) {
        self.on.store(false, Relaxed);
        let mut out = self.out.lock().unwrap();
        *out = Outgoing::new(out.rate, room - HDR);
        drop(out);
        *self.inc.lock().unwrap() = Incoming::new(room - HDR);
        self.fresh_start.store(true, Relaxed);
    }

    /// Handles a T_CLIP or T_CLIP_ACK packet.
    pub fn handle(&self, p: &[u8], send: &dyn Fn(&[u8])) {
        match p.first() {
            Some(&T_CLIP) if p.len() >= HDR => {
                let whole = self.inc.lock().unwrap().push(p, send);
                if whole.is_some() {
                    *self.inbox.lock().unwrap() = whole;
                }
            }
            Some(&T_CLIP_ACK) => {
                self.out.lock().unwrap().on_ack(p);
            }
            _ => {}
        }
    }

    /// Sends what is due. Call it every few milliseconds.
    pub fn tick(&self, now: u64, rtt: u64, send: &dyn Fn(&[u8])) {
        self.out.lock().unwrap().tick(now, rtt, send);
    }
}

// ------------------------------------------------------------------ clipboard

/// Somebody else has the clipboard open right now.
#[derive(Debug)]
pub struct Busy;

pub trait Board {
    /// Changes with every change of the clipboard.
    fn seq(&self) -> u32;
    /// None if it holds nothing we can carry.
    fn read(&self) -> Result<Option<Content>, Busy>;
    fn write(&self, c: &Content) -> Result<(), Busy>;
}

struct Worker<B> {
    board: B,
    last_seq: Option<u32>,
    /// Contents both PCs have, so nothing goes back and forth.
    last: Option<u64>,
}

impl<B: Board> Worker<B> {
    fn step(&mut self, link: &Link, may_send: bool) {
        if link.fresh_start.swap(false, Relaxed) {
            (self.last_seq, self.last) = (None, None);
        }
        let got = link.inbox.lock().unwrap().take();
        if let Some(b) = got {
            if let Some(c) = decode(&b) {
                if self.board.write(&c).is_err() {
                    // Try again next time, unless something newer came.
                    link.inbox.lock().unwrap().get_or_insert(b);
                    return;
                }
                self.last = Some(hash(&encode(&c)));
                self.last_seq = Some(self.board.seq());
            }
        }
        if !may_send || !link.on.load(Relaxed) {
            return;
        }
        let seq = self.board.seq();
        if self.last_seq == Some(seq) {
            return;
        }
        let Ok(c) = self.board.read() else { return };
        self.last_seq = Some(seq);
        let Some(c) = c else { return };
        // Clearing matters only if the other PC has something of ours.
        if c.is_empty() && self.last.is_none() {
            return;
        }
        let b = encode(&c);
        if b.len() > MAX {
            println!("Clipboard not shared: {} MB is more than the limit of {} MB.", b.len() >> 20, MAX >> 20);
            return;
        }
        if self.last.replace(hash(&b)) != Some(hash(&b)) {
            link.out.lock().unwrap().start(b);
        }
    }
}

/// Watches this PC's clipboard until `stop`. With `quiet_start`, what is on it
/// already stays here.
pub fn run(link: &Link, quiet_start: bool, stop: impl Fn() -> bool, may_send: impl Fn() -> bool) {
    let Some(board) = Win::new() else { return };
    let last_seq = quiet_start.then(|| board.seq());
    let mut w = Worker { board, last_seq, last: None };
    while !stop() {
        w.step(link, may_send());
        w.board.pump();
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

/// The real clipboard. Whoever puts data on it has to own a window.
struct Win {
    hwnd: HWND,
    formats: Vec<(u8, u32)>,
}

struct Open;
impl Open {
    fn new(h: HWND) -> Result<Open, Busy> {
        for _ in 0..10 {
            if unsafe { OpenClipboard(Some(h)) }.is_ok() {
                return Ok(Open);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        Err(Busy)
    }
}
impl Drop for Open {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

impl Win {
    fn new() -> Option<Win> {
        let named: [(u8, PCWSTR); 6] = [
            (HTML, w!("HTML Format")), (RTF, w!("Rich Text Format")), (PNG, w!("PNG")),
            (6, w!("ExcludeClipboardContentFromMonitorProcessing")), (7, w!("CanIncludeInClipboardHistory")),
            (8, w!("CanUploadToCloudClipboard")),
        ];
        unsafe {
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0), w!("STATIC"), None, WINDOW_STYLE(0), 0, 0, 0, 0, Some(HWND_MESSAGE), None, None, None,
            )
            .ok()?;
            // 13 is CF_UNICODETEXT, 8 is CF_DIB; Windows converts to and from them.
            let mut formats = vec![(TEXT, 13), (DIB, 8)];
            formats.extend(named.iter().map(|(c, n)| (*c, RegisterClipboardFormatW(*n))));
            formats.retain(|f| f.1 != 0);
            Some(Win { hwnd, formats })
        }
    }

    /// Other programs wait for our window's answer when they take the clipboard.
    fn pump(&self) {
        unsafe {
            let mut m = MSG::default();
            while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&m);
            }
        }
    }
}

impl Drop for Win {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

impl Board for Win {
    fn seq(&self) -> u32 {
        unsafe { GetClipboardSequenceNumber() }
    }

    fn read(&self) -> Result<Option<Content>, Busy> {
        let _open = Open::new(self.hwnd)?;
        let has = |f: u32| unsafe { IsClipboardFormatAvailable(f) }.is_ok();
        // Office offers a picture of copied text as well; nobody needs both.
        let text = has(13);
        let mut c = Content::new();
        for &(code, f) in &self.formats {
            if !has(f) || (text && matches!(code, DIB | PNG)) {
                continue;
            }
            let mut d = vec![];
            unsafe {
                if let Ok(h) = GetClipboardData(f) {
                    let g = HGLOBAL(h.0);
                    let (p, n) = (GlobalLock(g) as *const u8, GlobalSize(g));
                    if !p.is_null() {
                        if n <= MAX {
                            d = std::slice::from_raw_parts(p, n).to_vec();
                        } else {
                            println!("Clipboard: left out {} MB, the limit is {} MB.", n >> 20, MAX >> 20);
                        }
                        let _ = GlobalUnlock(g);
                    }
                }
            }
            if let Some(d) = tidy(code, &d).filter(|_| !d.is_empty() || MARKS.contains(&code)) {
                c.push((code, d));
            }
        }
        let anything = c.iter().any(|(code, _)| !MARKS.contains(code));
        // Files, for example: leave the other PC's clipboard alone.
        let foreign = !anything && unsafe { CountClipboardFormats() } > 0;
        Ok((!foreign).then_some(c))
    }

    fn write(&self, c: &Content) -> Result<(), Busy> {
        let _open = Open::new(self.hwnd)?;
        unsafe {
            EmptyClipboard().map_err(|_| Busy)?;
            for (code, d) in c {
                let Some((_, f)) = self.formats.iter().find(|x| x.0 == *code) else { continue };
                let Ok(g) = GlobalAlloc(GMEM_MOVEABLE, d.len()) else { continue };
                let p = GlobalLock(g) as *mut u8;
                if !p.is_null() {
                    p.copy_from_nonoverlapping(d.as_ptr(), d.len());
                    let _ = GlobalUnlock(g);
                    // From here on the memory belongs to Windows.
                    if SetClipboardData(*f, Some(HANDLE(g.0))).is_ok() {
                        continue;
                    }
                }
                let _ = GlobalFree(Some(g));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gfx::now_us;
    use crate::net::*;
    use std::sync::Arc;
    use std::time::Duration;

    fn text(s: &str) -> (u8, Vec<u8>) {
        (TEXT, s.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect())
    }

    /// 32-bit bitmap with noisy pixels.
    fn picture(w: u32, h: u32) -> (u8, Vec<u8>) {
        let mut d = vec![];
        for v in [40, w, h, 1 | 32 << 16, 0, 0, 0, 0, 0, 0] {
            d.extend(v.to_le_bytes());
        }
        let mut s = 1u32;
        for _ in 0..w * h {
            s = s.wrapping_mul(1664525).wrapping_add(1013904223);
            d.extend(s.to_le_bytes());
        }
        (DIB, d)
    }

    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<(u32, Content, bool, u32)>>);
    impl Fake {
        fn copy(&self, c: Content) {
            let mut f = self.0.lock().unwrap();
            f.0 += 1;
            f.1 = c;
        }
        fn has(&self) -> Content {
            self.0.lock().unwrap().1.clone()
        }
        fn writes(&self) -> u32 {
            self.0.lock().unwrap().3
        }
    }
    impl Board for Fake {
        fn seq(&self) -> u32 {
            self.0.lock().unwrap().0
        }
        fn read(&self) -> Result<Option<Content>, Busy> {
            let f = self.0.lock().unwrap();
            if f.2 { Err(Busy) } else { Ok(Some(f.1.clone())) }
        }
        fn write(&self, c: &Content) -> Result<(), Busy> {
            if self.0.lock().unwrap().2 {
                return Err(Busy);
            }
            self.copy(c.clone());
            self.0.lock().unwrap().3 += 1;
            Ok(())
        }
    }

    /// Two PCs joined by real encrypted sockets.
    struct Pcs {
        a: Fake,
        b: Fake,
        links: [Arc<Link>; 2],
        stop: Arc<AtomicBool>,
        a_may: Arc<AtomicBool>,
    }
    impl Pcs {
        fn new(drop_permille: u32) -> Pcs {
            let (sa, sb, ka, kb) = crate::net::tests::pair();
            let p = Pcs {
                a: Fake::default(), b: Fake::default(), links: [Arc::new(Link::new(80_000, sa.room())), Arc::new(Link::new(80_000, sb.room()))],
                stop: Default::default(), a_may: Arc::new(AtomicBool::new(true)),
            };
            for (i, (s, k, f)) in [(sa, ka, p.a.clone()), (sb, kb, p.b.clone())].into_iter().enumerate() {
                s.drop_permille.store(drop_permille, Relaxed);
                let l = p.links[i].clone();
                l.on.store(true, Relaxed);
                k.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
                let (l1, s1, stop1) = (l.clone(), s.clone(), p.stop.clone());
                std::thread::spawn(move || {
                    let (mut b, mut o, mut w) = ([0u8; 2048], [0u8; 2048], ReplayWindow::new());
                    while !stop1.load(Relaxed) {
                        let Ok((n, _)) = k.recv_from(&mut b) else { continue };
                        if let Some(n) = s1.open(&b[..n], &mut o, &mut w) {
                            l1.handle(&o[..n], &|p| s1.send(p));
                        }
                    }
                });
                let (stop, may) = (p.stop.clone(), if i == 0 { p.a_may.clone() } else { Arc::new(AtomicBool::new(true)) });
                // Before the thread starts, or the first copy could count as old.
                let mut w = Worker { last_seq: Some(f.seq()), board: f, last: None };
                std::thread::spawn(move || {
                    while !stop.load(Relaxed) {
                        w.step(&l, may.load(Relaxed));
                        l.tick(now_us(), 0, &|p| s.send(p));
                        std::thread::sleep(Duration::from_millis(1));
                    }
                });
            }
            p
        }
    }
    impl Drop for Pcs {
        fn drop(&mut self) {
            self.stop.store(true, Relaxed);
        }
    }
    fn eventually(what: &str, f: impl Fn() -> bool) {
        let t = std::time::Instant::now();
        while !f() {
            assert!(t.elapsed() < Duration::from_secs(20), "timed out: {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn copies_travel_both_ways_and_never_echo() {
        let p = Pcs::new(0);
        let c = vec![text("Příliš žluťoučký kůň 🐎\r\n"), (HTML, b"<b>x</b>\0".to_vec())];
        p.a.copy(c.clone());
        eventually("a to b", || p.b.has() == c);
        let d = vec![text("back")];
        p.b.copy(d.clone());
        eventually("b to a", || p.a.has() == d);
        // Copying the same thing again, and time passing, must send nothing.
        p.a.copy(d.clone());
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!((p.a.writes(), p.b.writes()), (1, 1));
        // Clearing it (password managers do) clears the other one too.
        p.a.copy(vec![]);
        eventually("clear", || p.b.has().is_empty());
    }

    #[test]
    fn big_picture_survives_heavy_loss() {
        let p = Pcs::new(200);
        let c = vec![picture(1000, 700)];
        p.a.copy(c.clone());
        eventually("picture", || p.b.has() == c);
    }

    #[test]
    fn newest_copy_wins() {
        let p = Pcs::new(50);
        p.a.copy(vec![picture(2000, 1000)]);
        std::thread::sleep(Duration::from_millis(60));
        let c = vec![text("newer")];
        p.a.copy(c.clone());
        eventually("newer", || p.b.has() == c);
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!((p.b.has(), p.b.writes()), (c, 1));
    }

    #[test]
    fn waits_for_focus_and_for_a_busy_clipboard() {
        let p = Pcs::new(0);
        p.a_may.store(false, Relaxed);
        let c = vec![text("secret")];
        p.a.copy(c.clone());
        std::thread::sleep(Duration::from_millis(150));
        assert!(p.b.has().is_empty(), "sent without focus");
        p.b.0.lock().unwrap().2 = true;
        p.a_may.store(true, Relaxed);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(p.b.writes(), 0);
        p.b.0.lock().unwrap().2 = false;
        eventually("after busy", || p.b.has() == c);
        // A new session offers the clipboard again.
        p.b.copy(vec![]);
        p.links.iter().for_each(|l| l.reset(MAX_PLAIN - 200));
        eventually("quiet", || p.a.0.lock().unwrap().0 > 0);
    }

    #[test]
    fn a_slow_network_is_not_flooded() {
        for (kbps, want) in [(4_000, 2_000), (80_000, RATE)] {
            let l = Link::new(kbps, MAX_PLAIN);
            l.out.lock().unwrap().start(vec![1; 40 << 20]);
            let sent = std::cell::Cell::new(0u64);
            for ms in 0..1000u64 {
                l.tick(1_000_000 + ms * 1000, 0, &|p| {
                    sent.set(sent.get() + p.len() as u64);
                    // Everything arrives at once.
                    let mut a = vec![T_CLIP_ACK];
                    a.extend(&p[1..5]);
                    a.extend((u32_at(p, 5).unwrap() + 1).to_le_bytes());
                    a.extend([0; 8]);
                    ACKS.with(|q| q.borrow_mut().push(a));
                });
                ACKS.with(|q| q.borrow_mut().drain(..).for_each(|a| l.handle(&a, &|_| {})));
            }
            let got = sent.get() as f64 * 8.0 / 1000.0;
            assert!((got / want as f64 - 1.0).abs() < 0.1, "{got} kbit/s instead of {want}");
        }
        thread_local!(static ACKS: std::cell::RefCell<Vec<Vec<u8>>> = const { std::cell::RefCell::new(vec![]) });
    }

    #[test]
    fn malformed_contents_are_refused() {
        assert_eq!(decode(&[TEXT, 200, 0, 0, 0, 1]), None);
        assert_eq!(decode(&[TEXT, 255, 255, 255, 255]), None);
        assert_eq!(decode(&encode(&vec![(99, vec![1, 2])])), Some(vec![]));
        // Text always ends, also with an odd length.
        assert_eq!(tidy(TEXT, &[65, 0, 66]), Some(vec![65, 0, 0, 0]));
        let (_, d) = picture(5, 4);
        assert_eq!(dib_len(&d), Some(d.len()));
        assert_eq!(dib_len(&d[..d.len() - 1]), None);
        assert_eq!(dib_len(&[255; 60]), None);
        let mut padded = d.clone();
        padded.extend([0; 9]);
        assert_eq!(tidy(DIB, &padded), Some(d));
        let l = Link::new(80_000, MAX_PLAIN);
        for p in [&[T_CLIP][..], &[T_CLIP; 13], &[T_CLIP; 40], &[T_CLIP_ACK], &[T_CLIP_ACK; 17], &[T_CLIP_ACK; 40]] {
            l.handle(p, &|_| {});
        }
    }

    /// Uses the real Windows calls, on a window station of its own so that the
    /// clipboard of whoever runs this stays as it is.
    #[test]
    #[ignore = "moves the whole process to another window station; run it alone"]
    fn windows_clipboard_round_trip() {
        use windows::Win32::System::StationsAndDesktops::*;
        unsafe {
            let (all, none) = (0x37F, DESKTOP_CONTROL_FLAGS(0));
            let ws = CreateWindowStationW(None, 0, all, None).expect("window station");
            SetProcessWindowStation(ws).unwrap();
            let d = CreateDesktopW(w!("d"), None, None, none, 0x1000_0000, None).unwrap();
            SetThreadDesktop(d).unwrap();
        }
        let b = Win::new().expect("window");
        let rich = vec![text("žluťoučký"), (HTML, b"<i>y</i>\0".to_vec()), (RTF, b"{\\rtf1 z}\0".to_vec()), (6, vec![0; 4])];
        for c in [rich, vec![picture(321, 123)], vec![picture(5120, 1440)], vec![]] {
            let before = b.seq();
            b.write(&c).unwrap();
            assert_ne!(b.seq(), before);
            let mut got = b.read().unwrap().unwrap();
            got.sort_by_key(|x| x.0);
            let mut want = c;
            want.sort_by_key(|x| x.0);
            assert!(got == want, "{:?}", got.iter().map(|x| (x.0, x.1.len())).collect::<Vec<_>>());
        }
    }
}
