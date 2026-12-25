//! Wire format. Every datagram is `[kind u8][session u32]...`; data packets add
//! a u64 nonce and an encrypted body whose first byte is one of the `T_*` types.

pub const VERSION: u16 = 1;
pub const DEFAULT_PORT: u16 = 47800;

/// Packet sizes: the usual one, and one that fits through every VPN. The
/// handshake tries out which of them arrives whole.
pub const MAX_DGRAM: usize = 1400;
pub const MIN_DGRAM: usize = 1200;
/// What the handshake adds to its contents.
pub const HELLO_OVER: usize = 5 + 32 + TAG;
pub const OUTER: usize = 13;
pub const TAG: usize = 16;
pub const MAX_PLAIN: usize = MAX_DGRAM - OUTER - TAG;

pub const P_HELLO: u8 = 1;
pub const P_WELCOME: u8 = 2;
pub const P_DATA: u8 = 3;
/// "Could I connect?" and the answer. Neither disturbs a running session.
pub const P_PROBE: u8 = 4;
pub const P_STATUS: u8 = 5;

pub const T_FRAG: u8 = 1;
pub const T_PING: u8 = 2;
pub const T_PONG: u8 = 3;
pub const T_NACK: u8 = 4;
pub const T_RESYNC: u8 = 5;
pub const T_INPUT: u8 = 6;
pub const T_INPUT_ACK: u8 = 7;
pub const T_BYE: u8 = 8;
/// Clipboard: chunk (id, index, count, data), confirmation (id, next, bits), and
/// the host's answer to a ping that ends with a 1: it can share the clipboard.
pub const T_CLIP: u8 = 9;
pub const T_CLIP_ACK: u8 = 10;
pub const T_CLIP_ON: u8 = 11;
/// Sound (number, 1 if it is the last before silence, samples), or the reason
/// for having none. Sent if the byte after that in a ping is a 1, or a 2 for
/// compressed samples; the packet then has 2 added to its second field.
pub const T_SOUND: u8 = 12;
pub const T_NO_SOUND: u8 = 13;
/// Totals for the diagnostics, sent if one more byte in a ping is a 1. After it
/// come the kbit/s the network can take, and the usual round trip in us.
pub const T_STATS: u8 = 14;

/// A pong ends with up to this many bytes of text if the host has no picture.
pub const PROBLEM_MAX: usize = 500;

/// Fragment header: type, message id, index, count, message kind, timestamp.
/// The count is 0 while the end of the message is not known yet.
pub const FRAG_HDR: usize = 1 + 4 + 2 + 2 + 1 + 8;

/// Message kinds carried by the ordered, reliable host-to-client stream.
pub const K_VIDEO_KEY: u8 = 1;
pub const K_VIDEO: u8 = 2;
pub const K_CURSOR: u8 = 3;
/// Colour details of the video frame before it (see `colour`).
pub const K_DETAIL_KEY: u8 = 4;
pub const K_DETAIL: u8 = 5;

pub fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}
pub fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
pub fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

/// Below this the network counts as slow, and sound and clipboard hold back.
pub const SLOW_KBPS: u32 = 25_000;

/// What the client asks for when it connects.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hello {
    pub fps: u16,
    pub kbps: u32,
    /// It can put colour details to use.
    pub detail: bool,
    /// Size of the largest packets, and of the hello itself. 0 in older
    /// versions, which always use MAX_DGRAM.
    pub size: u16,
    /// It takes messages whose length is not known yet when they begin.
    pub parts: bool,
}

/// A packet size sent by the other side, if there is a usable one.
pub fn size_at(b: &[u8], o: usize) -> Option<u16> {
    u16_at(b, o).filter(|s| (MIN_DGRAM..=MAX_DGRAM).contains(&(*s as usize)))
}

impl Hello {
    pub fn encode(&self) -> Vec<u8> {
        let mut v = VERSION.to_le_bytes().to_vec();
        v.extend(self.fps.to_le_bytes());
        v.extend(self.kbps.to_le_bytes());
        v.push(self.detail as u8);
        if self.size > 0 {
            v.extend(self.size.to_le_bytes());
            v.push(self.parts as u8);
            v.resize(self.size as usize - HELLO_OVER, 0);
        }
        v
    }
    pub fn decode(b: &[u8]) -> Option<Hello> {
        if u16_at(b, 0)? != VERSION {
            return None;
        }
        Some(Hello {
            fps: u16_at(b, 2)?.clamp(10, 500),
            kbps: u32_at(b, 4)?.clamp(1_000, 800_000),
            detail: b.get(8) == Some(&1),
            size: size_at(b, 9).unwrap_or(0),
            parts: b.get(11) == Some(&1),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Ev {
    Key { vk: u16, scan: u16, ext: bool, down: bool },
    /// Position in video pixels.
    Abs { x: i32, y: i32 },
    Rel { dx: i32, dy: i32 },
    /// 0 left, 1 right, 2 middle, 3 X1, 4 X2.
    Button { button: u8, down: bool },
    Wheel { delta: i32, horizontal: bool },
    ReleaseAll,
}

pub const EV_LEN: usize = 9;

impl Ev {
    pub fn encode(&self) -> [u8; EV_LEN] {
        let (k, a, b) = match *self {
            Ev::Key { vk, scan, ext, down } => {
                (1u8, scan as i32 | (ext as i32) << 16 | (down as i32) << 17, vk as i32)
            }
            Ev::Abs { x, y } => (2, x, y),
            Ev::Rel { dx, dy } => (3, dx, dy),
            Ev::Button { button, down } => (4, button as i32, down as i32),
            Ev::Wheel { delta, horizontal } => (5, delta, horizontal as i32),
            Ev::ReleaseAll => (6, 0, 0),
        };
        let mut o = [0u8; EV_LEN];
        o[0] = k;
        o[1..5].copy_from_slice(&a.to_le_bytes());
        o[5..9].copy_from_slice(&b.to_le_bytes());
        o
    }
    pub fn decode(b: &[u8]) -> Option<Ev> {
        let a = u32_at(b, 1)? as i32;
        let c = u32_at(b, 5)? as i32;
        Some(match b[0] {
            1 => Ev::Key {
                scan: a as u16,
                ext: a >> 16 & 1 != 0,
                down: a >> 17 & 1 != 0,
                vk: c as u16,
            },
            2 => Ev::Abs { x: a, y: c },
            3 => Ev::Rel { dx: a, dy: c },
            4 => Ev::Button { button: a as u8, down: c != 0 },
            5 => Ev::Wheel { delta: a, horizontal: c != 0 },
            6 => Ev::ReleaseAll,
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn events_round_trip() {
        for e in [
            Ev::Key { vk: 0x5B, scan: 0x5B, ext: true, down: true },
            Ev::Key { vk: 0x09, scan: 0x0F, ext: false, down: false },
            Ev::Abs { x: 5119, y: 1439 },
            Ev::Rel { dx: -7, dy: 300 },
            Ev::Button { button: 4, down: true },
            Ev::Wheel { delta: -120, horizontal: true },
            Ev::ReleaseAll,
        ] {
            assert_eq!(Ev::decode(&e.encode()), Some(e));
        }
    }
    #[test]
    fn hello_round_trip() {
        let h = Hello { fps: 120, kbps: 80_000, detail: true, size: 1200, parts: true };
        // Older clients say nothing about details, or about the packet size.
        assert_eq!(Hello::decode(&h.encode()[..8]), Some(Hello { detail: false, size: 0, parts: false, ..h }));
        assert_eq!(Hello::decode(&h.encode()[..9]), Some(Hello { size: 0, parts: false, ..h }));
        assert_eq!(Hello::decode(&h.encode()[..11]), Some(Hello { parts: false, ..h }));
        assert_eq!(Hello::decode(&h.encode()), Some(h));
        assert_eq!(h.encode().len() + HELLO_OVER, 1200);
        let mut odd = h.encode();
        odd[9..11].copy_from_slice(&9u16.to_le_bytes());
        assert_eq!(Hello::decode(&odd), Some(Hello { size: 0, ..h }));
        assert_eq!(Hello::decode(&[9, 9]), None);
    }
}
