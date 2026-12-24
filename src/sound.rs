//! Sound of the host, played on the client.
//!
//! Uncompressed 48 kHz stereo in packets of 5 ms, each sent twice, so a lost
//! packet is not heard. It needs about 3 Mbit/s and no time for a codec. For
//! slow networks each sample shrinks to 4 bits (IMA ADPCM), about 1 Mbit/s.

use crate::gfx::now_us;
use crate::proto::*;
use anyhow::{ensure, Context, Result};
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU8, Ordering::*};
use std::sync::Mutex;
use std::time::Duration;
use windows::core::{w, Owned};
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::{AvSetMmThreadCharacteristicsW, CreateEventW, WaitForSingleObject};

const RATE: usize = 48_000;
/// Frames per packet. A frame is one 16-bit sample for each ear.
const CHUNK: usize = RATE / 200;
const CHUNK_BYTES: usize = CHUNK * 4;
const HDR: usize = 1 + 4 + 1;
/// How much waits on the client to bridge uneven arrival: at first, at most.
const TARGET_MIN: f32 = RATE as f32 * 0.020;
const TARGET_MAX: f32 = RATE as f32 * 0.100;
/// With this much more waiting than wanted, skip ahead instead of catching up.
const EXCESS: f32 = RATE as f32 * 0.060;

const LAST: u8 = 1;
const SMALL: u8 = 2;
/// For each ear the decoder's state, then 4 bits per sample.
const SMALL_BYTES: usize = 6 + CHUNK;

// --------------------------------------------------------------- compression

#[rustfmt::skip]
const STEPS: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107, 118, 130,
    143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282,
    1411, 1552, 1707, 1878, 2066, 2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];

/// Predicts the next sample; only the rounded difference is sent.
#[derive(Clone, Copy, Default)]
struct Adpcm {
    last: i32,
    step: i32,
}

impl Adpcm {
    fn next(&mut self, code: u8) -> i16 {
        let s = STEPS[self.step as usize];
        let c = code as i32;
        let d = s / 8 + (c >> 2 & 1) * s + (c >> 1 & 1) * s / 2 + (c & 1) * s / 4;
        self.last = (self.last + if c & 8 != 0 { -d } else { d }).clamp(-32768, 32767);
        self.step = (self.step + [-1, -1, -1, -1, 2, 4, 6, 8][code as usize & 7]).clamp(0, 88);
        self.last as i16
    }

    fn encode(&mut self, v: i16) -> u8 {
        let d = v as i32 - self.last;
        let s = STEPS[self.step as usize];
        let code = (d.abs() * 4 / s).min(7) as u8 | if d < 0 { 8 } else { 0 };
        self.next(code);
        code
    }
}

fn shrink(pcm: &[u8], st: &mut [Adpcm; 2]) -> Vec<u8> {
    let mut v = vec![];
    for s in st.iter() {
        v.extend((s.last as i16).to_le_bytes());
        v.push(s.step as u8);
    }
    for f in pcm.chunks_exact(4) {
        v.push(st[0].encode(i16::from_le_bytes([f[0], f[1]])) | st[1].encode(i16::from_le_bytes([f[2], f[3]])) << 4);
    }
    v
}

fn grow(b: &[u8]) -> Vec<Frame> {
    let mut st = [0, 3].map(|i| Adpcm { last: i16::from_le_bytes([b[i], b[i + 1]]) as i32, step: b[i + 2].min(88) as i32 });
    b[6..].iter().map(|c| [st[0].next(c & 15) as f32, st[1].next(c >> 4) as f32]).collect()
}

// ----------------------------------------------------------------------- host

/// Cuts sound into numbered packets.
#[derive(Default)]
struct Packer {
    seq: u32,
    part: Vec<u8>,
    old: VecDeque<Vec<u8>>,
    running: bool,
    small: Option<[Adpcm; 2]>,
}

impl Packer {
    fn push(&mut self, mut pcm: &[u8], send: &dyn Fn(&[u8])) {
        self.running = true;
        while !pcm.is_empty() {
            let n = pcm.len().min(CHUNK_BYTES - self.part.len());
            self.part.extend(&pcm[..n]);
            pcm = &pcm[n..];
            if self.part.len() == CHUNK_BYTES {
                self.emit(false, send);
            }
        }
    }

    /// Nothing plays any more. Tells the client that this is no gap.
    fn end(&mut self, send: &dyn Fn(&[u8])) {
        if std::mem::take(&mut self.running) {
            self.part.resize(CHUNK_BYTES, 0);
            self.emit(true, send);
            self.old.drain(..).for_each(|p| send(&p));
        }
    }

    fn emit(&mut self, last: bool, send: &dyn Fn(&[u8])) {
        let mut p = vec![T_SOUND];
        p.extend(self.seq.to_le_bytes());
        p.push(if last { LAST } else { 0 } | if self.small.is_some() { SMALL } else { 0 });
        match &mut self.small {
            Some(st) => p.extend(shrink(&self.part, st)),
            None => p.extend(&self.part),
        }
        self.part.clear();
        self.seq += 1;
        send(&p);
        self.old.push_back(p);
        // The copy goes with the next batch: losses often come in a row.
        if self.old.len() > 2 {
            send(&self.old.pop_front().unwrap());
        }
    }
}

/// Sends what this PC plays, until `stop`. `want` is 0 for nothing, 1 for full
/// quality, 2 for compressed.
pub fn capture(want: &AtomicU8, stop: impl Fn() -> bool, send: impl Fn(&[u8])) {
    let _com = Com::new();
    let mut said = String::new();
    let mut pk = Packer::default();
    while !stop() {
        let w = want.load(Relaxed);
        if w != 0 {
            pk.small = (w == 2).then(Default::default);
            if let Err(e) = capture_device(&mut pk, &stop, &send) {
                let e = format!("{e:#}");
                let mut p = vec![T_NO_SOUND];
                p.extend(e.bytes().take(PROBLEM_MAX));
                send(&p);
                if e != said {
                    println!("No sound to send: {e}.");
                    said = e;
                }
                pause(1000, &stop);
            }
            pk.end(&send);
        }
        pause(50, &stop);
    }
}

/// Returns when the default device changes.
fn capture_device(pk: &mut Packer, stop: &dyn Fn() -> bool, send: &dyn Fn(&[u8])) -> Result<()> {
    unsafe {
        let d = Device::open(AUDCLNT_STREAMFLAGS_LOOPBACK, 100)?;
        let cap: IAudioCaptureClient = d.client.GetService()?;
        d.client.Start()?;
        let (mut heard, mut checked) = (now_us(), now_us());
        while !stop() {
            // Some drivers do not signal while they only listen, so look anyway.
            WaitForSingleObject(*d.event, 5);
            let now = now_us();
            while cap.GetNextPacketSize()? > 0 {
                let (mut p, mut n, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                cap.GetBuffer(&mut p, &mut n, &mut flags, None, None)?;
                let len = n as usize * 4;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || p.is_null() {
                    pk.push(&vec![0; len], send);
                } else {
                    pk.push(std::slice::from_raw_parts(p, len), send);
                }
                cap.ReleaseBuffer(n)?;
                heard = now;
            }
            if now - heard > 40_000 {
                pk.end(send);
            }
            if now - checked > 1_000_000 {
                checked = now;
                if default_device()?.1 != d.id {
                    break;
                }
            }
        }
        let _ = d.client.Stop();
        Ok(())
    }
}

// --------------------------------------------------------------------- client

type Frame = [f32; 2];

/// Puts packets in order and turns them into an even flow of sound.
struct Queue {
    chunks: BTreeMap<u32, (bool, Vec<Frame>)>,
    next: u32,
    fifo: VecDeque<Frame>,
    /// Position between the second and third frame of `fifo`.
    pos: f32,
    playing: bool,
    /// The sound ended here, as opposed to being late.
    ended: bool,
    /// The next chunk does not continue the previous one.
    gap: bool,
    /// Frames that should wait here, and an average of how many do.
    target: f32,
    level: f32,
    /// Last output, and what is added to hide a jump. Jumps click.
    out: Frame,
    tail: Frame,
    jump: bool,
    calm: usize,
    lost: u32,
    starved: u32,
}

impl Queue {
    fn new() -> Queue {
        Queue {
            chunks: BTreeMap::new(), next: 0, fifo: VecDeque::new(), pos: 0.0, playing: false, ended: false, gap: false,
            target: TARGET_MIN, level: 0.0, out: [0.0; 2], tail: [0.0; 2], jump: false, calm: 0, lost: 0, starved: 0,
        }
    }

    fn reset(&mut self) {
        *self = Queue { target: self.target, out: self.out, jump: true, ..Queue::new() };
    }

    fn push(&mut self, p: &[u8]) -> Option<()> {
        let (seq, flags) = (u32_at(p, 1)?, *p.get(5)?);
        let (last, small) = (flags & LAST != 0, flags & SMALL != 0);
        if p.len() != HDR + if small { SMALL_BYTES } else { CHUNK_BYTES } || seq < self.next {
            return None;
        }
        // Far ahead: we missed a lot, so do not play the hole.
        if seq - self.next > 40 && self.chunks.is_empty() {
            (self.next, self.gap) = (seq, true);
        }
        let s = |b: &[u8]| i16::from_le_bytes([b[0], b[1]]) as f32;
        let f = if small { grow(&p[HDR..]) } else { p[HDR..].chunks_exact(4).map(|f| [s(f), s(&f[2..])]).collect() };
        self.chunks.insert(seq, (last, f));
        // Nobody is playing, for example because there are no speakers.
        while self.chunks.len() > 200 {
            self.chunks.pop_first();
            (self.next, self.gap) = (*self.chunks.first_key_value()?.0, true);
        }
        Some(())
    }

    fn waiting(&self) -> f32 {
        (self.fifo.len() + self.chunks.len() * CHUNK) as f32
    }

    fn idle(&self) -> bool {
        !self.playing && self.chunks.is_empty()
    }

    /// Moves one chunk to `fifo`; a lost one becomes silence.
    fn refill(&mut self) -> bool {
        if self.ended || self.chunks.is_empty() {
            return false;
        }
        let found = self.chunks.remove(&self.next);
        self.next += 1;
        let missing = found.is_none();
        let (last, f) = found.unwrap_or((false, vec![[0.0; 2]; CHUNK]));
        self.lost += missing as u32;
        self.ended = last;
        let mut d = [0.0; 2];
        if self.gap || missing {
            if let Some(b) = self.fifo.back() {
                d = [b[0] - f[0][0], b[1] - f[0][1]];
            }
        }
        self.gap = missing;
        for x in f {
            self.fifo.push_back([x[0] + d[0], x[1] + d[1]]);
            d = d.map(|v| v * 0.98);
        }
        true
    }

    fn pull(&mut self, out: &mut [[i16; 2]]) {
        if !self.playing && !self.chunks.is_empty() {
            // Short sounds may never fill the buffer.
            if self.waiting() >= self.target || self.chunks.values().any(|c| c.0) {
                self.next = *self.chunks.first_key_value().unwrap().0;
                (self.playing, self.jump, self.level) = (true, true, self.waiting());
            }
        }
        if self.playing {
            if self.waiting() > self.target + EXCESS {
                while self.waiting() > self.target && self.chunks.len() > 1 {
                    self.chunks.pop_first();
                    (self.next, self.gap) = (*self.chunks.first_key_value().unwrap().0, true);
                }
                self.level = self.waiting();
            }
            self.level += (self.waiting() - self.level) * 0.02;
            self.calm += out.len();
            if self.calm > RATE * 10 {
                self.calm = 0;
                self.target = (self.target - 48.0).max(TARGET_MIN);
            }
        }
        // The two sound cards never run at exactly the same speed. Playing up to
        // half a percent faster or slower keeps up, and nobody can hear it.
        let step = 1.0 + ((self.level - self.target) / 480.0 * 0.005).clamp(-0.005, 0.005);
        for o in out {
            let mut s = [0.0; 2];
            if self.playing {
                while self.fifo.len() < 4 && self.refill() {}
                if self.fifo.len() < 4 {
                    if !self.ended {
                        self.starved += 1;
                        self.calm = 0;
                        self.target = (self.target + CHUNK as f32).min(TARGET_MAX);
                    }
                    (self.playing, self.ended, self.jump, self.pos) = (false, false, true, 0.0);
                    self.fifo.clear();
                } else {
                    let f = &self.fifo;
                    s = [0, 1].map(|c| cubic([f[0][c], f[1][c], f[2][c], f[3][c]], self.pos));
                    self.pos += step;
                    while self.pos >= 1.0 {
                        self.pos -= 1.0;
                        self.fifo.pop_front();
                    }
                }
            }
            if std::mem::take(&mut self.jump) {
                self.tail = [self.out[0] - s[0], self.out[1] - s[1]];
            }
            for c in 0..2 {
                self.out[c] = s[c] + self.tail[c];
                self.tail[c] *= 0.98;
                o[c] = self.out[c].round() as i16;
            }
        }
    }
}

/// Smooth curve through y[1] and y[2], at `t` between them.
fn cubic(y: [f32; 4], t: f32) -> f32 {
    let a = (3.0 * (y[1] - y[2]) + y[3] - y[0]) / 2.0;
    let b = y[0] - 2.5 * y[1] + 2.0 * y[2] - y[3] / 2.0;
    ((a * t + b) * t + (y[2] - y[0]) / 2.0) * t + y[1]
}

pub struct Player {
    q: Mutex<Queue>,
    problem: Mutex<String>,
    /// Both ends are one PC: playing would feed the sound back into itself.
    mute: bool,
}

impl Player {
    pub fn new(mute: bool) -> Player {
        Player { q: Mutex::new(Queue::new()), problem: Mutex::new(String::new()), mute }
    }

    /// The other side was replaced and counts from zero again.
    pub fn reset(&self) {
        self.q.lock().unwrap().reset();
    }

    /// Handles a T_SOUND or T_NO_SOUND packet.
    pub fn handle(&self, p: &[u8]) {
        let mut now = String::new();
        if p.first() == Some(&T_NO_SOUND) {
            now = String::from_utf8_lossy(&p[1..]).into_owned();
        } else if self.q.lock().unwrap().push(p).is_none() {
            return;
        }
        let mut old = self.problem.lock().unwrap();
        if *old != now {
            if !now.is_empty() {
                println!("The other PC has no sound to send: {now}.");
            }
            *old = now;
        }
    }

    /// Milliseconds waiting and dropouts so far, while something plays.
    pub fn info(&self) -> Option<(f64, u32)> {
        let q = self.q.lock().unwrap();
        q.playing.then(|| ((q.level / RATE as f32 * 1000.0) as f64, q.lost + q.starved))
    }

    pub fn stats(&self) -> String {
        let q = self.q.lock().unwrap();
        format!("sound {:.0} ms waiting, {} lost, {} late", q.level / RATE as f32 * 1000.0, q.lost, q.starved)
    }

    /// Plays on the default device until `stop`.
    pub fn play(&self, stop: impl Fn() -> bool) {
        let _com = Com::new();
        let mut said = String::new();
        while !stop() {
            if let Err(e) = self.play_device(&stop) {
                let e = format!("{e:#}");
                if e != said {
                    println!("Cannot play sound here: {e}.");
                    said = e;
                }
                pause(1000, &stop);
            }
        }
    }

    fn play_device(&self, stop: &dyn Fn() -> bool) -> Result<()> {
        unsafe {
            let d = Device::open(0, 20)?;
            let out: IAudioRenderClient = d.client.GetService()?;
            let size = d.client.GetBufferSize()?.min(RATE as u32 / 50);
            let (mut used, mut checked, mut alive) = (now_us(), now_us(), now_us());
            let mut buf = vec![[0i16; 2]; size as usize];
            let mut running = false;
            while !stop() {
                let now = now_us();
                if now - checked > 1_000_000 {
                    checked = now;
                    if default_device()?.1 != d.id {
                        break;
                    }
                }
                if !self.q.lock().unwrap().idle() {
                    used = now;
                }
                // An open but silent stream would keep this PC from sleeping.
                if now - used > 3_000_000 {
                    if std::mem::take(&mut running) {
                        d.client.Stop()?;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                if !running {
                    d.client.Start()?;
                    (running, alive) = (true, now);
                }
                if WaitForSingleObject(*d.event, 100) == WAIT_OBJECT_0 {
                    alive = now;
                }
                ensure!(now - alive < 2_000_000, "the sound device stopped responding");
                let n = size.saturating_sub(d.client.GetCurrentPadding()?);
                if n == 0 {
                    continue;
                }
                let b = &mut buf[..n as usize];
                self.q.lock().unwrap().pull(b);
                if self.mute {
                    b.fill([0; 2]);
                }
                let p = out.GetBuffer(n)?;
                std::ptr::copy_nonoverlapping(b.as_ptr() as *const u8, p, b.len() * 4);
                out.ReleaseBuffer(n, 0)?;
            }
            Ok(())
        }
    }
}

// -------------------------------------------------------------------- devices

struct Com(bool);
impl Com {
    /// Also puts this thread in the class Windows reserves for sound.
    fn new() -> Com {
        unsafe {
            let _ = AvSetMmThreadCharacteristicsW(w!("Pro Audio"), &mut 0);
            Com(CoInitializeEx(None, COINIT_MULTITHREADED).is_ok())
        }
    }
}
impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

struct Device {
    client: IAudioClient,
    event: Owned<HANDLE>,
    id: String,
}

impl Device {
    /// Opens the default output with our format; Windows converts if needed.
    unsafe fn open(flags: u32, buffer_ms: i64) -> Result<Device> {
        let (dev, id) = default_device()?;
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).context("opening the sound device")?;
        let fmt = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 2,
            nSamplesPerSec: RATE as u32,
            nAvgBytesPerSec: RATE as u32 * 4,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let flags = flags | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, buffer_ms * 10_000, 0, &fmt, None).context("starting the sound device")?;
        let event = Owned::new(CreateEventW(None, false, false, None)?);
        client.SetEventHandle(*event)?;
        Ok(Device { client, event, id })
    }
}

fn default_device() -> Result<(IMMDevice, String)> {
    unsafe {
        let all: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let dev = all.GetDefaultAudioEndpoint(eRender, eConsole).ok().context("Windows has no sound output there")?;
        let id = dev.GetId()?;
        let s = id.to_string();
        CoTaskMemFree(Some(id.0 as *const _));
        Ok((dev, s?))
    }
}

fn pause(ms: u64, stop: &dyn Fn() -> bool) {
    for _ in 0..ms.div_ceil(50) {
        if !stop() {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::atomic::AtomicBool;

    const AMP: f32 = 8000.0;
    fn sine(i: f32) -> i16 {
        ((i * 440.0 * std::f32::consts::TAU / RATE as f32).sin() * AMP) as i16
    }
    /// The steepest a 440 Hz tone gets between two samples; a click is steeper.
    const STEEP: f32 = AMP * 440.0 * std::f32::consts::TAU / RATE as f32;

    /// Host, network and client on simulated clocks.
    struct Sim {
        pk: Packer,
        q: Queue,
        wire: VecDeque<(usize, Vec<u8>)>,
        made: f64,
        ms: usize,
        rng: u32,
        heard: Vec<i16>,
    }
    impl Sim {
        fn new() -> Sim {
            Sim { pk: Packer::default(), q: Queue::new(), wire: VecDeque::new(), made: 0.0, ms: 0, rng: 1, heard: vec![] }
        }
        /// `speed` is the host's clock; `net` gives each packet's delay, None if lost.
        fn run(&mut self, ms: usize, speed: f64, tone: bool, mut net: impl FnMut(usize, u32) -> Option<usize>) {
            for _ in 0..ms {
                self.ms += 1;
                if tone && self.ms % 10 == 0 {
                    let from = self.made as usize;
                    self.made += 480.0 * speed;
                    let pcm: Vec<u8> =
                        (from..self.made as usize).flat_map(|i| [sine((i % 4800) as f32); 2]).flat_map(i16::to_le_bytes).collect();
                    let sent = RefCell::new(vec![]);
                    self.pk.push(&pcm, &|p| sent.borrow_mut().push(p.to_vec()));
                    self.post(sent.into_inner(), &mut net);
                }
                while self.wire.front().is_some_and(|w| w.0 <= self.ms) {
                    let p = self.wire.pop_front().unwrap().1;
                    self.q.push(&p);
                }
                if self.ms % 10 == 5 {
                    let mut o = [[0; 2]; 480];
                    self.q.pull(&mut o);
                    self.heard.extend(o.map(|f| f[0]));
                }
            }
        }
        fn post(&mut self, ps: Vec<Vec<u8>>, net: &mut impl FnMut(usize, u32) -> Option<usize>) {
            for p in ps {
                self.rng = self.rng.wrapping_mul(1664525).wrapping_add(1013904223);
                if let Some(d) = net(self.ms, self.rng >> 16) {
                    let at = (self.ms + d).max(self.wire.back().map_or(0, |w| w.0));
                    self.wire.push_back((at, p));
                }
            }
        }
        fn end(&mut self) {
            let sent = RefCell::new(vec![]);
            self.pk.end(&|p| sent.borrow_mut().push(p.to_vec()));
            self.post(sent.into_inner(), &mut |_, _| Some(0));
        }
        fn steepest(&self) -> f32 {
            self.heard.windows(2).map(|w| (w[1] as f32 - w[0] as f32).abs()).fold(0.0, f32::max)
        }
    }

    #[test]
    fn steady_sound_is_clean_and_prompt() {
        let mut s = Sim::new();
        s.run(5000, 1.0, true, |_, _| Some(0));
        assert_eq!((s.q.lost, s.q.starved), (0, 0));
        assert!(s.steepest() < STEEP * 1.2, "{} against {STEEP}", s.steepest());
        let first = s.heard.iter().position(|v| *v != 0).unwrap();
        assert!(first < RATE * 40 / 1000, "starts after {first} frames");
        assert!(s.q.waiting() < RATE as f32 * 0.03);
        // The tone comes out as it went in.
        let loud = s.heard[RATE..].iter().map(|v| (*v as f32).powi(2)).sum::<f32>() / (s.heard.len() - RATE) as f32;
        assert!((loud.sqrt() / (AMP / 2f32.sqrt()) - 1.0).abs() < 0.02);
    }

    #[test]
    fn compressed_sound_is_small_and_close() {
        let mut s = Sim::new();
        s.pk.small = Some(Default::default());
        let bytes = RefCell::new(0);
        s.run(3000, 1.0, true, |_, r| (r % 20 != 0).then_some(0));
        s.pk.push(&[0; CHUNK_BYTES], &|p| *bytes.borrow_mut() = p.len());
        assert_eq!(bytes.into_inner(), HDR + SMALL_BYTES);
        assert_eq!(s.q.starved, 0);
        let loud = s.heard[RATE..].iter().map(|v| (*v as f32).powi(2)).sum::<f32>() / (s.heard.len() - RATE) as f32;
        assert!((loud.sqrt() / (AMP / 2f32.sqrt()) - 1.0).abs() < 0.03);
        // Noise of the codec alone, on two different tones: at least 25 dB below.
        let pcm: Vec<i16> = (0..RATE).flat_map(|i| [sine(i as f32), sine(i as f32 * 3.0) / 2]).collect();
        let raw: Vec<u8> = pcm.iter().flat_map(|v| v.to_le_bytes()).collect();
        let mut st = [Adpcm::default(); 2];
        let out: Vec<f32> = raw.chunks(CHUNK_BYTES).flat_map(|c| grow(&shrink(c, &mut st))).flatten().collect();
        for ear in 0..2 {
            let it = pcm.iter().zip(&out).skip(2000 + ear).step_by(2);
            let (sig, err) = it.fold((0.0, 0.0), |a, (x, y)| (a.0 + (*x as f64).powi(2), a.1 + (*x as f64 - *y as f64).powi(2)));
            let db = 10.0 * (sig / err).log10();
            assert!(db > 25.0, "ear {ear}: {db:.1} dB");
        }
        // Any bytes at all decode without a panic.
        assert_eq!(grow(&[255; SMALL_BYTES]).len(), CHUNK);
    }

    #[test]
    fn different_clocks_stay_together() {
        for speed in [0.999, 1.001] {
            let mut s = Sim::new();
            s.run(120_000, speed, true, |_, _| Some(0));
            assert_eq!((s.q.lost, s.q.starved), (0, 0), "speed {speed}");
            assert!(s.steepest() < STEEP * 1.2);
            assert!(s.q.waiting() < RATE as f32 * 0.04, "{} frames wait", s.q.waiting());
        }
    }

    #[test]
    fn lost_packets_are_replaced_by_their_copies() {
        let mut s = Sim::new();
        // Every third moment loses a whole batch, never two in a row.
        s.run(5000, 1.0, true, |ms, _| (ms / 10 % 3 != 0).then_some(0));
        // The first time finds too little waiting; from then on enough is.
        assert_eq!(s.q.lost, 0);
        assert!(s.q.starved <= 1, "{} times late", s.q.starved);
        // At random, 10 percent: about one in a hundred loses both, without a click.
        let mut s = Sim::new();
        s.run(20_000, 1.0, true, |_, r| (r % 10 != 0).then_some(0));
        assert!((1..120).contains(&s.q.lost), "{} lost", s.q.lost);
        assert!(s.steepest() < STEEP * 4.0, "{} against {STEEP}", s.steepest());
    }

    #[test]
    fn delay_returns_to_normal_after_a_hiccup() {
        let mut s = Sim::new();
        // Everything sent in a 150 ms window arrives at its end.
        s.run(10_000, 1.0, true, |ms, _| Some(if (2000..2150).contains(&ms) { 2150 - ms } else { 0 }));
        assert_eq!(s.q.starved, 1);
        assert!(s.q.waiting() < s.q.target + 1000.0, "{} frames wait", s.q.waiting());
        // Arrival that is uneven all the time needs a longer buffer, and gets it.
        let mut s = Sim::new();
        s.run(10_000, 1.0, true, |ms, _| Some(40 - ms % 50 / 10 * 10));
        let early = s.q.starved;
        s.run(20_000, 1.0, true, |ms, _| Some(40 - ms % 50 / 10 * 10));
        assert!(early > 0 && s.q.starved - early <= 2, "{early}, then {}", s.q.starved);
    }

    #[test]
    fn short_sounds_play_and_silence_is_no_error() {
        let mut s = Sim::new();
        for _ in 0..5 {
            s.heard.clear();
            s.run(10, 1.0, true, |_, _| Some(0));
            s.end();
            s.run(300, 1.0, false, |_, _| Some(0));
            let n = s.heard.iter().filter(|v| v.abs() > 100).count();
            assert!(n > 400, "only {n} frames of the sound were played");
            assert!(s.q.idle());
        }
        assert_eq!((s.q.lost, s.q.starved, s.q.target), (0, 0, TARGET_MIN));
        // A new host counts from zero.
        s.q.reset();
        s.pk = Packer::default();
        s.heard.clear();
        s.run(500, 1.0, true, |_, _| Some(0));
        assert!(s.heard.iter().any(|v| *v > 7000));
    }

    #[test]
    fn nothing_piles_up_and_malformed_packets_are_ignored() {
        let p = Player::new(false);
        for b in [&[][..], &[T_SOUND], &[T_SOUND; 6], &[255; 2000], &[T_NO_SOUND], &[T_NO_SOUND, 0xFF, 0xFE]] {
            p.handle(b);
        }
        assert!(p.q.lock().unwrap().idle());
        // Without speakers nobody pulls.
        let mut s = Sim::new();
        let q = RefCell::new(Queue::new());
        for _ in 0..100 {
            s.pk.push(&[1; CHUNK_BYTES * 10], &|b| {
                q.borrow_mut().push(b);
            });
        }
        assert!(q.borrow().chunks.len() <= 200);
        assert!(q.borrow().next > 700);
    }

    /// Plays a tone nobody can hear on the real device and listens for it.
    #[test]
    #[ignore = "needs a sound device"]
    fn real_device_round_trip() {
        const QUIET: f32 = 12.0;
        let tone = |i: usize| ((i as f32 * 1000.0 * std::f32::consts::TAU / RATE as f32).sin() * QUIET) as i16;
        let (stop, on) = (AtomicBool::new(false), AtomicU8::new(1));
        let got = Mutex::new((Queue::new(), vec![], None));
        let out = Player::new(false);
        std::thread::scope(|sc| {
            sc.spawn(|| {
                capture(&on, || stop.load(Relaxed), |p| {
                    assert_ne!(p[0], T_NO_SOUND, "{}", String::from_utf8_lossy(&p[1..]));
                    let mut g = got.lock().unwrap();
                    if p[HDR..].iter().any(|b| *b != 0) {
                        g.2.get_or_insert(now_us());
                    }
                    g.1.push(p.to_vec());
                })
            });
            sc.spawn(|| out.play(|| stop.load(Relaxed)));
            std::thread::sleep(Duration::from_millis(500));
            let (begun, mut pk) = (now_us(), Packer::default());
            for i in 0..200 {
                let pcm: Vec<u8> = (i * 480..(i + 1) * 480).flat_map(|i| [tone(i); 2]).flat_map(i16::to_le_bytes).collect();
                pk.push(&pcm, &|p| out.handle(p));
                while now_us() < begun + (i as u64 + 1) * 10_000 {
                    std::thread::sleep(Duration::from_millis(1));
                }
            }
            println!("{}", out.stats());
            stop.store(true, Relaxed);
            let g = got.lock().unwrap();
            // Strength of 1 kHz in what was captured, by correlation.
            let mut all: Vec<_> = g.1.iter().map(|p| (u32_at(p, 1).unwrap(), &p[HDR..])).collect();
            all.sort();
            all.dedup_by_key(|x| x.0);
            let pcm: Vec<f32> = all.iter().flat_map(|x| x.1.chunks_exact(4)).map(|f| i16::from_le_bytes([f[0], f[1]]) as f32).collect();
            let (mut a, mut b) = (0.0, 0.0);
            for (i, v) in pcm.iter().enumerate() {
                let w = i as f32 * 1000.0 * std::f32::consts::TAU / RATE as f32;
                (a, b) = (a + v * w.sin(), b + v * w.cos());
            }
            let level = (a * a + b * b).sqrt() * 2.0 / (RATE as f32 * 2.0);
            println!("{} frames, 1 kHz level {level:.2}, first after {:?} us", pcm.len(), g.2.map(|t| t as i64 - begun as i64));
            assert!(pcm.len() > RATE, "captured only {} frames", pcm.len());
        });
    }
}
