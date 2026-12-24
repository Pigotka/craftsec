//! Encrypted UDP: Noise handshake keyed by a shared secret, then one AEAD
//! message per datagram. On top of it, an ordered reliable message stream
//! (host to client) with selective retransmission.

use crate::proto::*;
use anyhow::{anyhow, bail, Context, Result};
use snow::{Builder, HandshakeState, StatelessTransportState};
use std::collections::{BTreeMap, VecDeque};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const NOISE: &str = "Noise_NNpsk0_25519_AESGCM_BLAKE2s";

pub type Key = [u8; 32];

pub fn default_key_path() -> Result<PathBuf> {
    Ok(std::env::current_exe()?.with_file_name("craftsec.key"))
}

pub fn generate_key(path: &PathBuf) -> Result<()> {
    if path.exists() {
        bail!("{} already exists; delete it first if you want a new key", path.display());
    }
    let mut k: Key = [0; 32];
    getrandom::fill(&mut k).map_err(|e| anyhow!("random: {e}"))?;
    let hex: String = k.iter().map(|b| format!("{b:02x}")).collect();
    std::fs::write(path, hex).with_context(|| format!("writing {}", path.display()))
}

pub fn load_key(path: &PathBuf) -> Result<Key> {
    let s = std::fs::read_to_string(path).with_context(|| {
        format!("no key at {} (run `craftsec keygen` once, then copy the file to the other PC)", path.display())
    })?;
    let s = s.trim();
    if s.len() != 64 || !s.is_ascii() {
        bail!("{} is not a craftsec key", path.display());
    }
    let mut k = [0u8; 32];
    for (i, b) in k.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).context("bad key file")?;
    }
    Ok(k)
}

pub fn open_socket(addr: SocketAddr) -> Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    s.set_recv_buffer_size(8 << 20)?;
    s.set_send_buffer_size(4 << 20)?;
    s.bind(&addr.into()).with_context(|| format!("binding UDP {addr}"))?;
    Ok(s.into())
}

/// Whether packets must arrive whole or may be cut up on the way. In pieces
/// they are slower, get lost more easily, and some routers drop them.
fn keep_whole(sock: &UdpSocket, on: bool) {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::*;
    let v6 = sock.local_addr().is_ok_and(|a| a.is_ipv6());
    let (level, name) = if v6 { (IPPROTO_IPV6.0, IPV6_DONTFRAG) } else { (IPPROTO_IP.0, IP_DONTFRAGMENT) };
    unsafe { setsockopt(SOCKET(sock.as_raw_socket() as usize), level, name, Some(&(on as u32).to_ne_bytes())) };
}

/// The packet does not fit whole through the network, as far as Windows knows.
fn too_big(r: &std::io::Result<usize>) -> bool {
    r.as_ref().is_err_and(|e| e.raw_os_error() == Some(windows::Win32::Networking::WinSock::WSAEMSGSIZE.0))
}

/// An address at home or in a VPN, as opposed to one on the internet.
pub fn nearby(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => a.is_private() || a.is_loopback() || a.is_link_local() || (a.octets()[0] == 100 && a.octets()[1] >> 6 == 1),
        IpAddr::V6(a) => a.is_loopback() || a.segments()[0] >> 9 == 0xfc >> 1 || a.segments()[0] >> 6 == 0xfe80 >> 6,
    }
}

pub struct Session {
    pub sid: u32,
    pub peer: SocketAddr,
    /// Size of the largest packets.
    pub size: usize,
    noise: StatelessTransportState,
    nonce: AtomicU64,
    sock: Arc<UdpSocket>,
    /// Test aid: lose this many of every 1000 outgoing packets.
    pub drop_permille: AtomicU32,
}

impl Session {
    fn new(sid: u32, peer: SocketAddr, size: usize, noise: StatelessTransportState, sock: Arc<UdpSocket>) -> Session {
        Session { sid, peer, size, noise, nonce: AtomicU64::new(0), sock, drop_permille: AtomicU32::new(0) }
    }

    /// How much fits into one packet.
    pub fn room(&self) -> usize {
        self.size - OUTER - TAG
    }

    pub fn send(&self, plain: &[u8]) {
        debug_assert!(plain.len() <= self.room());
        let n = self.nonce.fetch_add(1, Ordering::Relaxed);
        let drop = self.drop_permille.load(Ordering::Relaxed);
        if drop > 0 {
            let mut r = [0u8; 4];
            let _ = getrandom::fill(&mut r);
            if u32::from_le_bytes(r) % 1000 < drop {
                return;
            }
        }
        let mut d = [0u8; MAX_DGRAM];
        d[0] = P_DATA;
        d[1..5].copy_from_slice(&self.sid.to_le_bytes());
        d[5..13].copy_from_slice(&n.to_le_bytes());
        if let Ok(len) = self.noise.write_message(n, plain, &mut d[OUTER..]) {
            let d = &d[..OUTER + len];
            if too_big(&self.sock.send_to(d, self.peer)) {
                // The way there changed. Better in pieces than not at all.
                keep_whole(&self.sock, false);
                let _ = self.sock.send_to(d, self.peer);
            }
        }
    }

    /// Decrypts a data packet and rejects replays.
    pub fn open(&self, dgram: &[u8], out: &mut [u8], win: &mut ReplayWindow) -> Option<usize> {
        let n = u64_at(dgram, 5)?;
        if win.seen(n) {
            return None;
        }
        let len = self.noise.read_message(n, dgram.get(OUTER..)?, out).ok()?;
        win.mark(n);
        Some(len)
    }
}

const WIN: u64 = 4096;

pub struct ReplayWindow {
    next: u64,
    bits: Vec<u64>,
}

impl ReplayWindow {
    pub fn new() -> Self {
        ReplayWindow { next: 0, bits: vec![0; (WIN / 64) as usize] }
    }
    /// How many packets the other side has sent, as far as we know.
    pub fn sent(&self) -> u64 {
        self.next
    }
    fn seen(&self, n: u64) -> bool {
        n + WIN < self.next
            || (n < self.next && self.bits[(n % WIN / 64) as usize] >> (n % 64) & 1 != 0)
    }
    fn mark(&mut self, n: u64) {
        if n >= self.next {
            // Clear the slots the window just moved over.
            let from = self.next.max((n + 1).saturating_sub(WIN));
            for k in from..n {
                self.bits[(k % WIN / 64) as usize] &= !(1 << (k % 64));
            }
            self.next = n + 1;
        }
        self.bits[(n % WIN / 64) as usize] |= 1 << (n % 64);
    }
}

/// Client side of the handshake: a hello waiting for its answer.
pub struct Dialing {
    sid: u32,
    peer: SocketAddr,
    hs: HandshakeState,
    msg: Vec<u8>,
    key: Key,
    hello: Hello,
    rings: u32,
}

/// Unanswered large hellos before trying a small one.
const LARGE_TRIES: u32 = 4;

impl Dialing {
    pub fn new(peer: SocketAddr, key: &Key, hello: Hello) -> Result<Dialing> {
        let mut r = [0u8; 4];
        getrandom::fill(&mut r).map_err(|e| anyhow!("random: {e}"))?;
        let mut hs = Builder::new(NOISE.parse()?).psk(0, key)?.build_initiator()?;
        let mut msg = vec![0u8; MAX_DGRAM];
        msg[0] = P_HELLO;
        msg[1..5].copy_from_slice(&r);
        let n = 5 + hs.write_message(&hello.encode(), &mut msg[5..])?;
        msg.truncate(n);
        Ok(Dialing { sid: u32::from_le_bytes(r), peer, hs, msg, key: *key, hello, rings: 0 })
    }
    /// Sends the hello; repeat until answered. It is as large as the packets
    /// will be, and so is the answer, which proves that they get through.
    pub fn ring(&mut self, sock: &UdpSocket) {
        keep_whole(sock, self.hello.size > 0);
        if self.rings == LARGE_TRIES {
            self.shrink();
        }
        self.rings = self.rings.saturating_add(1);
        if too_big(&sock.send_to(&self.msg, self.peer)) && self.shrink() {
            let _ = sock.send_to(&self.msg, self.peer);
        }
    }
    fn shrink(&mut self) -> bool {
        let hello = Hello { size: MIN_DGRAM as u16, ..self.hello };
        let smaller = self.hello.size > hello.size;
        if smaller {
            if let Ok(d) = Dialing::new(self.peer, &self.key, hello) {
                *self = d;
            }
        }
        smaller
    }
    pub fn is_answer(&self, d: &[u8], from: SocketAddr) -> bool {
        from == self.peer && d.first() == Some(&P_WELCOME) && u32_at(d, 1) == Some(self.sid)
    }
    pub fn finish(mut self, d: &[u8], sock: Arc<UdpSocket>) -> Result<Session> {
        let mut out = [0u8; 2048];
        let n = self
            .hs
            .read_message(&d[5..], &mut out)
            .context("the host answered but its key does not match craftsec.key on this PC")?;
        // An older host did not try the size out, and always sends the usual one.
        let size = size_at(&out[..n], 2);
        keep_whole(&sock, size.is_some());
        let size = size.map_or(MAX_DGRAM, usize::from);
        Ok(Session::new(self.sid, self.peer, size, self.hs.into_stateless_transport_mode()?, sock))
    }
}

pub fn connect(sock: Arc<UdpSocket>, peer: SocketAddr, key: &Key, hello: Hello) -> Result<Session> {
    let mut dial = Dialing::new(peer, key, hello)?;

    sock.set_read_timeout(Some(std::time::Duration::from_millis(250)))?;
    let mut buf = [0u8; 2048];
    for _ in 0..20 {
        dial.ring(&sock);
        let until = std::time::Instant::now() + std::time::Duration::from_millis(250);
        while std::time::Instant::now() < until {
            let Ok((len, from)) = sock.recv_from(&mut buf) else { continue };
            if dial.is_answer(&buf[..len], from) {
                sock.set_read_timeout(None)?;
                return dial.finish(&buf[..len], sock);
            }
        }
    }
    bail!(
        "no answer from {peer}: check that the host is running, its firewall allows it, and both PCs have the same craftsec.key. If you are not on its local network, it must be installed with --allow"
    )
}

/// What a host says about itself without being connected to.
#[derive(Clone, Debug, PartialEq)]
pub enum Answer {
    Ready { name: String, busy: bool },
    WrongKey,
    /// Answers only real connections: a version from before probes.
    Older,
    Silence,
}

fn exchange(sock: &UdpSocket, peer: SocketAddr, msg: &[u8], kind: u8, buf: &mut [u8]) -> Option<usize> {
    for _ in 0..3 {
        let _ = sock.send_to(msg, peer);
        let until = std::time::Instant::now() + std::time::Duration::from_millis(300);
        while std::time::Instant::now() < until {
            let Ok((n, from)) = sock.recv_from(buf) else { continue };
            if from == peer && buf[0] == kind && buf[1..5] == msg[1..5] {
                return Some(n);
            }
        }
    }
    None
}

/// Asks a host whether it is there. `older` also looks for old versions, which
/// can only be done by starting to connect; do it rarely.
pub fn probe(peer: SocketAddr, key: &Key, older: bool) -> Result<Answer> {
    let any = if peer.is_ipv6() { "[::]:0" } else { "0.0.0.0:0" };
    let sock = UdpSocket::bind(any)?;
    sock.set_read_timeout(Some(std::time::Duration::from_millis(100)))?;
    let mut d = Dialing::new(peer, key, Hello { fps: 60, kbps: 1000, detail: false, size: 0 })?;
    let mut buf = [0u8; 2048];
    let hello = d.msg.clone();
    d.msg[0] = P_PROBE;
    if let Some(n) = exchange(&sock, peer, &d.msg, P_STATUS, &mut buf) {
        let mut out = [0u8; 2048];
        return Ok(match d.hs.read_message(&buf[5..n], &mut out) {
            Ok(n) if n > 0 => {
                Answer::Ready { name: String::from_utf8_lossy(&out[1..n]).into_owned(), busy: out[0] == 2 }
            }
            _ => Answer::WrongKey,
        });
    }
    Ok(if older && exchange(&sock, peer, &hello, P_WELCOME, &mut buf).is_some() { Answer::Older } else { Answer::Silence })
}

/// Host side of a probe. With another key all it says is that it is here.
pub fn answer_probe(key: &Key, d: &[u8], busy: bool, name: &str) -> Option<Vec<u8>> {
    // Never answer with more than was sent to somebody unknown.
    if d.len() < 5 + 32 + 16 {
        return None;
    }
    let mut r = vec![0u8; 512];
    r[0] = P_STATUS;
    r[1..5].copy_from_slice(&d[1..5]);
    let mut hs = Builder::new(NOISE.parse().ok()?).psk(0, key).ok()?.build_responder().ok()?;
    let mut n = 0;
    if hs.read_message(&d[5..], &mut [0u8; 2048]).is_ok() {
        let mut say = vec![1 + busy as u8];
        say.extend(name.bytes().take(200));
        n = hs.write_message(&say, &mut r[5..]).ok()?;
    }
    r.truncate(5 + n);
    Some(r)
}

/// Finds a PC by name or address, with or without a port.
pub fn resolve(host: &str) -> Result<SocketAddr> {
    use std::net::ToSocketAddrs;
    let full = if host.contains(':') { host.to_string() } else { format!("{host}:{DEFAULT_PORT}") };
    full.to_socket_addrs().with_context(|| format!("looking up {host}"))?.min_by_key(|x| x.is_ipv6()).context("host not found")
}

/// Host side: answers a hello. Returns the session, its request and the reply bytes.
pub fn accept(
    sock: &Arc<UdpSocket>,
    peer: SocketAddr,
    key: &Key,
    dgram: &[u8],
) -> Result<(Session, Hello, Vec<u8>)> {
    let sid = u32_at(dgram, 1).context("short hello")?;
    let mut hs = Builder::new(NOISE.parse()?).psk(0, key)?.build_responder()?;
    let mut out = [0u8; 2048];
    let n = hs.read_message(&dgram[5..], &mut out)?;
    let hello = Hello::decode(&out[..n]).context("client version mismatch")?;
    let mut say = VERSION.to_le_bytes().to_vec();
    if hello.size > 0 {
        say.extend(hello.size.to_le_bytes());
        say.resize(hello.size as usize - HELLO_OVER, 0);
    }
    keep_whole(sock, hello.size > 0);
    let size = if hello.size > 0 { hello.size as usize } else { MAX_DGRAM };
    let mut reply = vec![0u8; MAX_DGRAM];
    reply[0] = P_WELCOME;
    reply[1..5].copy_from_slice(&sid.to_le_bytes());
    let n = hs.write_message(&say, &mut reply[5..])?;
    reply.truncate(5 + n);
    Ok((Session::new(sid, peer, size, hs.into_stateless_transport_mode()?, sock.clone()), hello, reply))
}

// ---------------------------------------------------------------- host stream

struct Sent {
    id: u32,
    kind: u8,
    ts: u64,
    data: Vec<u8>,
}

struct TxState {
    next_id: u32,
    history: VecDeque<Arc<Sent>>,
}

/// Sends messages in fragments and keeps recent ones for retransmission.
pub struct StreamTx {
    pub session: Arc<Session>,
    st: Mutex<TxState>,
    pub resent: AtomicU64,
}

const HISTORY: usize = 128;

fn frag_count(len: usize, pay: usize) -> usize {
    len.div_ceil(pay).max(1)
}

impl StreamTx {
    pub fn new(session: Arc<Session>) -> Self {
        StreamTx {
            session,
            st: Mutex::new(TxState { next_id: 0, history: VecDeque::new() }),
            resent: AtomicU64::new(0),
        }
    }

    /// Contents of one fragment.
    fn pay(&self) -> usize {
        self.session.room() - FRAG_HDR
    }

    pub fn last_id(&self) -> Option<u32> {
        self.st.lock().unwrap().next_id.checked_sub(1)
    }

    pub fn send(&self, kind: u8, ts: u64, data: Vec<u8>) {
        let m = {
            let mut st = self.st.lock().unwrap();
            let m = Arc::new(Sent { id: st.next_id, kind, ts, data });
            st.next_id += 1;
            st.history.push_back(m.clone());
            if st.history.len() > HISTORY {
                st.history.pop_front();
            }
            m
        };
        for i in 0..frag_count(m.data.len(), self.pay()) {
            self.send_frag(&m, i);
        }
    }

    fn send_frag(&self, m: &Sent, i: usize) {
        let pay = self.pay();
        let part = &m.data[i * pay..m.data.len().min((i + 1) * pay)];
        let mut p = [0u8; MAX_PLAIN];
        p[0] = T_FRAG;
        p[1..5].copy_from_slice(&m.id.to_le_bytes());
        p[5..7].copy_from_slice(&(i as u16).to_le_bytes());
        p[7..9].copy_from_slice(&(frag_count(m.data.len(), pay) as u16).to_le_bytes());
        p[9] = m.kind;
        p[10..18].copy_from_slice(&m.ts.to_le_bytes());
        p[FRAG_HDR..FRAG_HDR + part.len()].copy_from_slice(part);
        self.session.send(&p[..FRAG_HDR + part.len()]);
    }

    /// Handles a NACK body. Returns false if the message is no longer kept.
    pub fn retransmit(&self, body: &[u8]) -> bool {
        let (Some(id), Some(n)) = (u32_at(body, 1), u16_at(body, 5)) else { return true };
        let m = {
            let st = self.st.lock().unwrap();
            if id >= st.next_id {
                return true;
            }
            st.history.iter().find(|m| m.id == id).cloned()
        };
        let Some(m) = m else { return false };
        let total = frag_count(m.data.len(), self.pay());
        if n == 0 {
            (0..total).for_each(|i| self.send_frag(&m, i));
            self.resent.fetch_add(total as u64, Ordering::Relaxed);
        } else {
            for k in 0..n as usize {
                match u16_at(body, 7 + k * 2) {
                    Some(i) if (i as usize) < total => self.send_frag(&m, i as usize),
                    _ => break,
                }
                self.resent.fetch_add(1, Ordering::Relaxed);
            }
        }
        true
    }
}

// -------------------------------------------------------------- client stream

pub struct Message {
    pub kind: u8,
    pub ts: u64,
    pub data: Vec<u8>,
}

struct Partial {
    kind: u8,
    ts: u64,
    count: usize,
    got: Vec<bool>,
    have: usize,
    top: usize,
    data: Vec<u8>,
    len: usize,
    last_rx: u64,
    last_nack: u64,
}

/// Puts fragments back together and hands messages out in order.
pub struct StreamRx {
    /// Contents of one fragment.
    pay: usize,
    next: u32,
    /// Messages up to here (exclusive) are known to exist.
    end: u32,
    parts: BTreeMap<u32, Partial>,
    absent_nack: BTreeMap<u32, u64>,
    /// Waiting for a key frame; everything before it is thrown away.
    need_key: bool,
    stalled_since: Option<u64>,
    last_resync: u64,
}

const STALL_US: u64 = 150_000;

impl StreamRx {
    pub fn new(session: &Session) -> Self {
        StreamRx {
            pay: session.room() - FRAG_HDR,
            next: 0,
            end: 0,
            parts: BTreeMap::new(),
            absent_nack: BTreeMap::new(),
            need_key: true,
            stalled_since: None,
            last_resync: 0,
        }
    }

    /// The host said its newest message is `id`.
    pub fn note_last(&mut self, id: u32) {
        self.end = self.end.max(id.saturating_add(1));
    }

    pub fn push(&mut self, b: &[u8], now: u64) -> Vec<Message> {
        self.insert(b, now);
        self.drain()
    }

    fn insert(&mut self, b: &[u8], now: u64) -> Option<()> {
        let (id, i, count) = (u32_at(b, 1)?, u16_at(b, 5)? as usize, u16_at(b, 7)? as usize);
        let (kind, ts, pay, full) = (*b.get(9)?, u64_at(b, 10)?, &b[FRAG_HDR..], self.pay);
        if id < self.next || i >= count || id > self.next.saturating_add(100_000) {
            return None;
        }
        self.note_last(id);
        self.absent_nack.remove(&id);
        let p = self.parts.entry(id).or_insert_with(|| Partial {
            kind,
            ts,
            count,
            got: vec![false; count],
            have: 0,
            top: 0,
            data: vec![0; count * full],
            len: 0,
            last_rx: now,
            last_nack: 0,
        });
        if p.count != count || p.got[i] || pay.len() > full || (i + 1 < count && pay.len() != full) {
            return None;
        }
        p.got[i] = true;
        p.have += 1;
        p.top = p.top.max(i);
        p.last_rx = now;
        p.data[i * full..i * full + pay.len()].copy_from_slice(pay);
        if i + 1 == count {
            p.len = i * full + pay.len();
        }
        Some(())
    }

    fn drain(&mut self) -> Vec<Message> {
        if self.need_key {
            let key = self
                .parts
                .iter()
                .find(|(_, p)| p.kind == K_VIDEO_KEY && p.have == p.count)
                .map(|(id, _)| *id);
            let Some(id) = key else { return vec![] };
            self.need_key = false;
            self.next = id;
            self.parts = self.parts.split_off(&id);
            self.absent_nack = self.absent_nack.split_off(&id);
        }
        let mut out = vec![];
        while self.parts.get(&self.next).is_some_and(|p| p.have == p.count) {
            let mut p = self.parts.remove(&self.next).unwrap();
            p.data.truncate(p.len);
            out.push(Message { kind: p.kind, ts: p.ts, data: p.data });
            self.next += 1;
            self.stalled_since = None;
        }
        out
    }

    /// Asks for a fresh key frame, for example after a decoder error.
    pub fn restart(&mut self) {
        self.need_key = true;
        self.next = self.end;
        self.parts.clear();
        self.absent_nack.clear();
        self.stalled_since = None;
        self.last_resync = 0;
    }

    /// Called every couple of milliseconds; returns control packets to send.
    pub fn tick(&mut self, now: u64, rtt: u64) -> Vec<Vec<u8>> {
        let mut out = vec![];
        let again = (rtt * 3 / 2).max(4_000);
        if self.next < self.end {
            let since = *self.stalled_since.get_or_insert(now);
            if now - since > STALL_US.max(rtt * 4) && !self.need_key {
                self.restart();
            }
        }
        if self.need_key && now.saturating_sub(self.last_resync) > 250_000 {
            self.last_resync = now;
            out.push(vec![T_RESYNC]);
        }
        let end = self.end;
        for id in self.next..end.min(self.next.saturating_add(64)) {
            let mut missing: Vec<u16> = vec![];
            if let Some(p) = self.parts.get_mut(&id) {
                if p.have == p.count || now.saturating_sub(p.last_nack) < again {
                    continue;
                }
                // The tail may simply still be on its way.
                let tail_late = id + 1 < end || now.saturating_sub(p.last_rx) > rtt.max(3_000);
                let upto = if tail_late { p.count } else { p.top };
                missing.extend((0..upto).filter(|&i| !p.got[i]).map(|i| i as u16));
                if missing.is_empty() {
                    continue;
                }
                p.last_nack = now;
            } else {
                // First sighting only starts the clock.
                match self.absent_nack.get(&id) {
                    None => {
                        self.absent_nack.insert(id, now.saturating_sub(again - 2_000.min(again)));
                        continue;
                    }
                    Some(t) if now.saturating_sub(*t) < again => continue,
                    Some(_) => {
                        self.absent_nack.insert(id, now);
                    }
                }
            }
            for c in chunks_or_empty(&missing, 500) {
                let mut v = vec![T_NACK];
                v.extend(id.to_le_bytes());
                v.extend((c.len() as u16).to_le_bytes());
                c.iter().for_each(|i| v.extend(i.to_le_bytes()));
                out.push(v);
            }
        }
        out
    }
}

fn chunks_or_empty(v: &[u16], n: usize) -> Vec<&[u16]> {
    if v.is_empty() { vec![v] } else { v.chunks(n).collect() }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn probes_tell_who_is_there() {
        let host = UdpSocket::bind("127.0.0.1:0").unwrap();
        host.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
        let peer = host.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let mut b = [0u8; 2048];
            for busy in [false, true, true] {
                let (n, from) = host.recv_from(&mut b).unwrap();
                host.send_to(&answer_probe(&[7; 32], &b[..n], busy, "P\u{159}\u{ed}zem\u{ed}").unwrap(), from).unwrap();
            }
            host
        });
        let name = "P\u{159}\u{ed}zem\u{ed}".to_string();
        assert_eq!(probe(peer, &[7; 32], true).unwrap(), Answer::Ready { name: name.clone(), busy: false });
        assert_eq!(probe(peer, &[7; 32], true).unwrap(), Answer::Ready { name, busy: true });
        assert_eq!(probe(peer, &[8; 32], true).unwrap(), Answer::WrongKey);
        let host = Arc::new(t.join().unwrap());
        assert_eq!(probe(peer, &[7; 32], false).unwrap(), Answer::Silence);
        while host.set_nonblocking(true).is_ok() && host.recv_from(&mut [0; 2048]).is_ok() {}
        host.set_nonblocking(false).unwrap();
        // An old version ignores probes but answers a hello.
        let t = std::thread::spawn(move || {
            let mut b = [0u8; 2048];
            loop {
                let (n, from) = host.recv_from(&mut b).unwrap();
                if b[0] == P_HELLO {
                    let (_, _, reply) = accept(&host, from, &[7; 32], &b[..n]).unwrap();
                    host.send_to(&reply, from).unwrap();
                    break;
                }
            }
        });
        assert_eq!(probe(peer, &[7; 32], true).unwrap(), Answer::Older);
        t.join().unwrap();
        for bad in [&[P_PROBE][..], &[P_PROBE; 52]] {
            assert_eq!(answer_probe(&[7; 32], bad, false, "x"), None);
        }
    }

    pub fn pair() -> (Arc<Session>, Arc<Session>, Arc<UdpSocket>, Arc<UdpSocket>) {
        pair_with(MAX_DGRAM)
    }

    /// Packets larger than `limit` do not get through before both agree.
    pub fn pair_with(limit: usize) -> (Arc<Session>, Arc<Session>, Arc<UdpSocket>, Arc<UdpSocket>) {
        let a = Arc::new(open_socket("127.0.0.1:0".parse().unwrap()).unwrap());
        let b = Arc::new(open_socket("127.0.0.1:0".parse().unwrap()).unwrap());
        let (key, addr) = ([7u8; 32], b.local_addr().unwrap());
        let b2 = b.clone();
        let t = std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            let (n, from) = std::iter::repeat_with(|| b2.recv_from(&mut buf).unwrap()).find(|(n, _)| *n <= limit).unwrap();
            let (s, h, reply) = accept(&b2, from, &key, &buf[..n]).unwrap();
            assert_eq!(h.fps, 144);
            b2.send_to(&reply, from).unwrap();
            s
        });
        let c = connect(a.clone(), addr, &key, Hello { fps: 144, kbps: 50_000, detail: true, size: MAX_DGRAM as u16 }).unwrap();
        (Arc::new(c), Arc::new(t.join().unwrap()), a, b)
    }

    #[test]
    fn handshake_encrypts_and_rejects_replay() {
        let (c, h, _a, b) = pair();
        c.send(b"hello");
        let mut buf = [0u8; 2048];
        let (n, _) = b.recv_from(&mut buf).unwrap();
        assert!(!buf[..n].windows(5).any(|w| w == b"hello"));
        let (mut out, mut win) = ([0u8; 2048], ReplayWindow::new());
        assert_eq!(h.open(&buf[..n], &mut out, &mut win), Some(5));
        assert_eq!(&out[..5], b"hello");
        assert_eq!(h.open(&buf[..n], &mut out, &mut win), None, "replay accepted");
        c.send(b"again");
        let (n, _) = b.recv_from(&mut buf).unwrap();
        buf[n - 1] ^= 1;
        assert_eq!(h.open(&buf[..n], &mut out, &mut win), None, "tampering accepted");
    }

    #[test]
    fn wrong_key_is_refused() {
        let a = Arc::new(open_socket("127.0.0.1:0".parse().unwrap()).unwrap());
        let mut hs = Builder::new(NOISE.parse().unwrap()).psk(0, &[1; 32]).unwrap().build_initiator().unwrap();
        let mut m = vec![P_HELLO, 0, 0, 0, 0];
        let mut o = [0u8; 256];
        let n = hs.write_message(&Hello { fps: 60, kbps: 9000, detail: false, size: 0 }.encode(), &mut o).unwrap();
        m.extend(&o[..n]);
        assert!(accept(&a, "127.0.0.1:9".parse().unwrap(), &[2; 32], &m).is_err());
    }

    /// A host or client from before the packet size was tried out.
    #[test]
    fn older_versions_use_the_usual_size() {
        let a = Arc::new(open_socket("127.0.0.1:0".parse().unwrap()).unwrap());
        let (key, here) = ([7u8; 32], a.local_addr().unwrap());
        let d = Dialing::new(here, &key, Hello { fps: 60, kbps: 9000, detail: true, size: 0 }).unwrap();
        assert!(d.msg.len() < 100);
        let (h, _, reply) = accept(&a, here, &key, &d.msg).unwrap();
        assert!(reply.len() < 100);
        assert_eq!((h.size, d.finish(&reply, a.clone()).unwrap().size), (MAX_DGRAM, MAX_DGRAM));
    }

    #[test]
    fn tells_home_from_the_internet() {
        for (ip, near) in [
            ("192.168.1.5", true), ("10.8.0.2", true), ("100.101.1.1", true), ("127.0.0.1", true), ("fe80::1", true), ("fd00::1", true),
            ("100.128.0.1", false), ("8.8.8.8", false), ("172.32.0.1", false), ("2001:db8::1", false),
        ] {
            assert_eq!(nearby(ip.parse().unwrap()), near, "{ip}");
        }
    }

    /// Needs a network card whose packets hold the usual 1500 bytes.
    #[test]
    #[ignore]
    fn windows_refuses_packets_that_do_not_fit() {
        let s = UdpSocket::bind("0.0.0.0:0").unwrap();
        for (whole, n, refused) in [(true, 1400, false), (true, 1600, true), (false, 1600, false)] {
            keep_whole(&s, whole);
            assert_eq!(too_big(&s.send_to(&vec![0; n], "192.0.2.1:9")), refused, "{whole} {n}");
        }
    }

    #[test]
    fn replay_window_tolerates_reordering() {
        let mut w = ReplayWindow::new();
        for n in [0u64, 5, 3, 4, 9000, 8999] {
            assert!(!w.seen(n), "{n}");
            w.mark(n);
            assert!(w.seen(n));
        }
        assert!(w.seen(5) && w.seen(1) && !w.seen(8998));
    }

    /// 30% loss in both directions: every message must still arrive, in order.
    #[test]
    fn stream_survives_heavy_loss() {
        for limit in [MAX_DGRAM, MAX_DGRAM - 1] {
            lossy_stream(limit);
        }
    }

    fn lossy_stream(limit: usize) {
        let (c, h, a, b) = pair_with(limit);
        let size = if limit < MAX_DGRAM { MIN_DGRAM } else { MAX_DGRAM };
        assert_eq!((c.size, h.size), (size, size));
        h.drop_permille.store(300, Ordering::Relaxed);
        c.drop_permille.store(300, Ordering::Relaxed);
        let tx = StreamTx::new(h.clone());
        let mut rx = StreamRx::new(&c);
        let (mut cw, mut hw) = (ReplayWindow::new(), ReplayWindow::new());
        let msgs: Vec<Vec<u8>> =
            (0..40usize).map(|i| (0..i * 700 + 1).map(|k| (k * 31 + i) as u8).collect()).collect();
        for (i, m) in msgs.iter().enumerate() {
            tx.send(if i == 0 { K_VIDEO_KEY } else { K_VIDEO }, i as u64, m.clone());
        }
        a.set_nonblocking(true).unwrap();
        b.set_nonblocking(true).unwrap();
        let (mut got, mut buf, mut out) = (vec![], [0u8; 2048], [0u8; 2048]);
        for step in 0..2000u64 {
            let now = 1_000_000 + step * 2_000;
            rx.note_last(tx.last_id().unwrap());
            while let Ok((n, _)) = a.recv_from(&mut buf) {
                assert!(n <= size);
                if let Some(l) = c.open(&buf[..n], &mut out, &mut cw) {
                    got.extend(rx.push(&out[..l], now));
                }
            }
            for p in rx.tick(now, 500) {
                c.send(&p);
            }
            while let Ok((n, _)) = b.recv_from(&mut buf) {
                if let Some(l) = h.open(&buf[..n], &mut out, &mut hw) {
                    if out[0] == T_NACK {
                        assert!(tx.retransmit(&out[..l]));
                    }
                }
            }
            if got.len() == msgs.len() {
                break;
            }
        }
        assert_eq!(got.len(), msgs.len());
        assert!(got.iter().zip(&msgs).all(|(g, m)| &g.data == m));
        assert!(tx.resent.load(Ordering::Relaxed) > 0);
    }
}
