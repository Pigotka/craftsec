//! The diagnostics panel: what was measured in the last second, what is slow,
//! and a chart of the delay of recent frames.

use crate::proto::*;
use anyhow::{Context, Result};
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, FILETIME, SIZE};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Threading::GetSystemTimes;

/// Running totals of the host. The client works with differences, so it does
/// not matter when or how often they arrive.
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct HostTotals {
    pub clock: u64,
    /// New images of the screen, and frames sent (repeats sharpen a still one).
    pub pictures: u64,
    pub frames: u64,
    pub encode_us: u64,
    pub send_us: u64,
    pub resent: u64,
    pub idle: u64,
    pub cpu: u64,
}

impl HostTotals {
    pub fn encode(&self) -> Vec<u8> {
        let mut p = vec![T_STATS];
        for v in [self.clock, self.pictures, self.frames, self.encode_us, self.send_us, self.resent, self.idle, self.cpu] {
            p.extend(v.to_le_bytes());
        }
        p
    }

    pub fn decode(p: &[u8]) -> Option<HostTotals> {
        let v = |i: usize| u64_at(p, 1 + i * 8);
        Some(HostTotals {
            clock: v(0)?, pictures: v(1)?, frames: v(2)?, encode_us: v(3)?, send_us: v(4)?, resent: v(5)?, idle: v(6)?, cpu: v(7)?,
        })
    }

    /// None if nothing new came, or if the host started over.
    pub fn since(&self, old: &HostTotals) -> Option<HostTotals> {
        let d = HostTotals {
            clock: self.clock.checked_sub(old.clock)?,
            pictures: self.pictures.checked_sub(old.pictures)?,
            frames: self.frames.checked_sub(old.frames)?,
            encode_us: self.encode_us.checked_sub(old.encode_us)?,
            send_us: self.send_us.checked_sub(old.send_us)?,
            resent: self.resent.checked_sub(old.resent)?,
            idle: self.idle.checked_sub(old.idle)?,
            cpu: self.cpu.checked_sub(old.cpu)?,
        };
        (d.clock > 0).then_some(d)
    }

    fn cpu_load(&self) -> f64 {
        load((0, 0), (self.idle, self.cpu))
    }
}

/// Idle and total processor time since Windows started.
pub fn cpu_times() -> (u64, u64) {
    let (mut idle, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
    let n = |t: FILETIME| (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64;
    unsafe {
        let _ = GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user));
    }
    // Kernel time includes idle time.
    (n(idle), n(kernel) + n(user))
}

/// Processor load in percent between two readings.
pub fn load(old: (u64, u64), new: (u64, u64)) -> f64 {
    let (idle, all) = (new.0.saturating_sub(old.0) as f64, new.1.saturating_sub(old.1) as f64);
    if all > 0.0 { (100.0 * (1.0 - idle / all)).clamp(0.0, 100.0) } else { 0.0 }
}

/// Collects times in milliseconds.
#[derive(Default)]
pub struct Lat(Vec<f64>);

impl Lat {
    pub fn push(&mut self, ms: f64) {
        if self.0.len() < 5000 {
            self.0.push(ms);
        }
    }

    /// The usual value (median) and the worst of a hundred; starts over.
    pub fn take(&mut self) -> Option<(f64, f64)> {
        let mut v = std::mem::take(&mut self.0);
        v.sort_by(f64::total_cmp);
        let q = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
        (!v.is_empty()).then(|| (q(0.5), q(0.99)))
    }
}

/// Everything measured during about one second.
#[derive(Default)]
pub struct Second {
    pub secs: f64,
    pub shown: u64,
    pub skipped: u64,
    /// How often full colours came.
    pub detailed: u64,
    pub wire_bytes: u64,
    pub packets: u64,
    pub lost: u64,
    /// Capture to screen, and the part of it spent on this PC.
    pub delay: Option<(f64, f64)>,
    pub here: Option<(f64, f64)>,
    pub ping: Option<(f64, f64)>,
    pub input: Option<(f64, f64)>,
    pub host: Option<HostTotals>,
    /// The host reports its totals; older versions do not.
    pub host_talks: bool,
    pub cpu: f64,
    /// Milliseconds waiting, dropouts so far, dropouts in this second.
    pub sound: Option<(f64, u32, u32)>,
    pub video: (i32, i32),
    pub window: (i32, i32),
    pub max_fps: u32,
    pub max_mbps: u32,
    /// What the network was found to take.
    pub now_mbps: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Grade {
    Plain,
    Good,
    Warn,
    Bad,
}
use Grade::*;

fn grade(v: f64, warn: f64, bad: f64) -> Grade {
    if v >= bad {
        Bad
    } else if v >= warn {
        Warn
    } else {
        Good
    }
}

fn delay_grade(ms: f64) -> Grade {
    grade(ms, 30.0, 60.0)
}

pub struct Line(pub &'static str, pub String, pub Grade);

impl Second {
    /// The network does not take what the user allows, and the picture needs it.
    fn slowed(&self) -> bool {
        let used = self.wire_bytes as f64 * 8e-6 / self.secs.max(0.001);
        self.now_mbps < self.max_mbps as f64 * 0.9 && used > self.now_mbps * 0.6
    }

    fn loss(&self) -> f64 {
        100.0 * self.lost as f64 / (self.packets + self.lost).max(1) as f64
    }

    /// Time the host's encoder takes for one frame.
    fn encoding(&self) -> Option<f64> {
        self.host.filter(|h| h.frames > 0).map(|h| h.encode_us as f64 / h.frames as f64 / 1000.0)
    }

    pub fn lines(&self) -> Vec<Line> {
        let mut v = vec![];
        let secs = self.secs.max(0.001);
        let ((vw, vh), (ww, wh)) = (self.video, self.window);
        let same = (vw, vh) == (ww, wh);
        v.push(Line("Picture", format!("{vw}x{vh}{}", if same { String::new() } else { format!(" in a {ww}x{wh} window") }), Plain));

        let mut s = format!("{:.0} per second, at most {}", self.shown as f64 / secs, self.max_fps);
        if self.detailed > 0 {
            s += &format!(", full colour sent {:.0} times", self.detailed as f64 / secs);
        }
        if self.shown == 0 {
            s = "0, the picture is not changing".into();
        } else if self.skipped > 0 {
            s += &format!(", {} skipped to catch up", self.skipped);
        }
        v.push(Line("Frames", s, if self.skipped as f64 > self.shown as f64 * 0.1 { Warn } else { Plain }));

        match self.delay {
            Some((m, w)) => v.push(Line("Delay", format!("{m:.1} ms from capture to screen, worst {w:.1}"), delay_grade(m))),
            None => v.push(Line("Delay", "-".into(), Plain)),
        }
        match self.host {
            Some(h) => {
                let cpu = h.cpu_load();
                let mut s = format!("processor {cpu:.0} %");
                let mut g = grade(cpu, 85.0, 97.0);
                if let Some(e) = self.encoding() {
                    s = format!("{e:.1} ms encoding, {:.1} ms sending, {s}", h.send_us as f64 / h.frames as f64 / 1000.0);
                    g = worse(g, grade(e, 15.0, 30.0));
                }
                v.push(Line("  Host", s, g));
            }
            None if self.host_talks => v.push(Line("  Host", "measuring...".into(), Plain)),
            None => v.push(Line("  Host", "no details; it may run an older craftsec".into(), Plain)),
        }
        match self.ping {
            Some((m, w)) => v.push(Line("  Network", format!("{m:.1} ms there and back, worst {w:.1}"), grade(m, 5.0, 15.0))),
            None => v.push(Line("  Network", "no answer".into(), Bad)),
        }
        let cpu = grade(self.cpu, 85.0, 97.0);
        match self.here {
            Some((m, _)) => v.push(Line(
                "  This PC",
                format!("{m:.1} ms decoding and drawing, processor {:.0} %", self.cpu),
                worse(cpu, grade(m, 12.0, 25.0)),
            )),
            None => v.push(Line("  This PC", format!("processor {:.0} %", self.cpu), cpu)),
        }

        let loss = self.loss();
        let slowed = self.slowed();
        let most = if slowed { format!("picture held at {:.1} of {}", self.now_mbps, self.max_mbps) } else { format!("picture at most {}", self.max_mbps) };
        let resent = self.host.map_or(String::new(), |h| format!(", {} sent again", h.resent));
        v.push(Line(
            "Data",
            format!("{:.1} Mbit/s, {most}; {loss:.2} % lost{resent}", self.wire_bytes as f64 * 8e-6 / secs),
            worse(grade(loss, 0.1, 1.0), if slowed { Warn } else { Good }),
        ));
        v.push(match self.input {
            Some((m, w)) => Line("Input", format!("reaches the host and is confirmed in {m:.1} ms, worst {w:.1}"), grade(m, 15.0, 40.0)),
            None => Line("Input", "nothing pressed or moved".into(), Plain),
        });
        v.push(match self.sound {
            Some((ms, all, new)) => {
                Line("Sound", format!("{ms:.0} ms waiting, {all} dropouts so far"), if new > 0 { Warn } else { Good })
            }
            None => Line("Sound", "nothing is playing".into(), Plain),
        });
        let (s, g) = self.verdict();
        v.push(Line("Summary", s.into(), g));
        v
    }

    /// The most likely cause of trouble, in plain words.
    fn verdict(&self) -> (&'static str, Grade) {
        let ping = self.ping.map_or(0.0, |p| p.0);
        let here = self.here.map_or(0.0, |p| p.0);
        let enc = self.encoding().unwrap_or(0.0);
        if self.ping.is_none() {
            ("The other PC does not answer.", Bad)
        } else if self.loss() >= 1.0 {
            ("The network loses data. A cable helps most.", Bad)
        } else if self.slowed() {
            ("The network is full, so the picture gets less data.", Warn)
        } else if ping >= 5.0 {
            ("The network is slow. A cable helps most.", grade(ping, 5.0, 15.0))
        } else if enc >= 15.0 {
            ("The host's graphics card is overloaded.", grade(enc, 15.0, 30.0))
        } else if self.host.is_some_and(|h| h.cpu_load() >= 97.0) {
            ("The host's processor is overloaded.", Bad)
        } else if here >= 12.0 {
            ("This PC is slow at showing the picture.", grade(here, 12.0, 25.0))
        } else if self.cpu >= 97.0 {
            ("This PC's processor is overloaded.", Bad)
        } else if self.delay.is_some_and(|d| d.0 >= 30.0) {
            ("The delay is high, but no part stands out.", Warn)
        } else {
            ("Everything runs well.", Good)
        }
    }
}

fn worse(a: Grade, b: Grade) -> Grade {
    if a as u8 > b as u8 { a } else { b }
}

/// Pixels in BGRA order, as the screen wants them.
pub struct Image {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u8>,
}

const BACK: u32 = 0x181818;

fn colour(g: Grade) -> u32 {
    match g {
        Plain => 0xF0F0F0,
        Good => 0x7BDC8C,
        Warn => 0xFFC74D,
        Bad => 0xFF7468,
    }
}

/// Draws the panel. `chart` holds the delay of recent frames in milliseconds.
pub fn draw(lines: &[Line], chart: &[f32], dpi: i32) -> Result<Image> {
    let (font_h, pad) = (dpi / 6, dpi / 8);
    let (row, bars, label_w) = (font_h * 4 / 3, dpi / 2, dpi * 7 / 8);
    let rgb = |c: u32| COLORREF(c >> 16 & 0xFF | c & 0xFF00 | (c & 0xFF) << 16);
    let wide = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
    let top = chart.iter().fold(20f32, |a, b| a.max(*b));
    let foot = wide(&format!("Delay of the last {} frames; full height is {top:.0} ms", chart.len()));
    unsafe {
        let dc = CreateCompatibleDC(None);
        let font = CreateFontW(
            -font_h, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, CLEARTYPE_QUALITY, 0,
            w!("Segoe UI"),
        );
        let old_font = SelectObject(dc, font.into());
        let width = |s: &[u16]| {
            let mut z = SIZE::default();
            let _ = GetTextExtentPoint32W(dc, s, &mut z);
            z.cx
        };
        // A steady width, so that the panel does not jump with every number.
        let need = lines.iter().map(|l| label_w + width(&wide(&l.1))).max().unwrap_or(0).max(width(&foot));
        let step = dpi / 2;
        let w = ((need + 2 * pad).max(dpi * 5) + step - 1) / step * step;
        let h = 2 * pad + lines.len() as i32 * row + pad / 2 + bars + row;
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let made = CreateDIBSection(Some(dc), &bi, DIB_RGB_COLORS, &mut bits, None, 0);
        let image = made.context("drawing the diagnostics").map(|bmp| {
            let old = SelectObject(dc, bmp.into());
            let px = std::slice::from_raw_parts_mut(bits as *mut u32, (w * h) as usize);
            px.fill(BACK);
            SetBkMode(dc, TRANSPARENT);
            let text = |x, y, s: &[u16], c| {
                SetTextColor(dc, rgb(c));
                let _ = TextOutW(dc, x, y, s);
            };
            for (i, Line(label, value, g)) in lines.iter().enumerate() {
                let y = pad + i as i32 * row;
                text(pad, y, &wide(label), 0xA8A8A8);
                text(pad + label_w, y, &wide(value), colour(*g));
            }
            let base = h - pad - row;
            text(pad, base, &foot, 0xA8A8A8);
            let _ = GdiFlush();
            // One bar per frame, the newest at the right edge.
            let bar = (dpi / 48).max(1);
            for (i, v) in chart.iter().rev().take(((w - 2 * pad) / bar) as usize).enumerate() {
                let x = w - pad - (i as i32 + 1) * bar;
                let tall = ((v / top * bars as f32) as i32).clamp(1, bars);
                for y in base - tall..base {
                    let at = (y * w + x) as usize;
                    px[at..at + (bar - (bar > 1) as i32) as usize].fill(colour(delay_grade(*v as f64)));
                }
            }
            let px = px.iter().flat_map(|p| p.to_le_bytes()).collect();
            SelectObject(dc, old);
            let _ = DeleteObject(bmp.into());
            Image { w: w as u32, h: h as u32, px }
        });
        SelectObject(dc, old_font);
        let _ = DeleteObject(font.into());
        let _ = DeleteDC(dc);
        image
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn healthy() -> Second {
        let host = HostTotals { clock: 1_000_000, pictures: 120, frames: 120, encode_us: 624_000, send_us: 96_000, resent: 0, idle: 80, cpu: 100 };
        Second {
            secs: 1.0, shown: 120, wire_bytes: 7_500_000, packets: 5600, delay: Some((13.0, 14.5)), here: Some((5.1, 6.0)),
            ping: Some((0.3, 0.9)), input: Some((1.1, 2.0)), host: Some(host), cpu: 12.0, sound: Some((20.0, 0, 0)),
            video: (5120, 1440), window: (5120, 1440), max_fps: 144, max_mbps: 80, now_mbps: 80.0, ..Default::default()
        }
    }
    fn find(s: &Second, l: &str) -> (String, Grade) {
        let x = s.lines().into_iter().find(|x| x.0.trim() == l).unwrap();
        (x.1, x.2)
    }

    #[test]
    fn numbers_are_right() {
        let s = healthy();
        assert_eq!(find(&s, "Picture").0, "5120x1440");
        assert_eq!(find(&s, "Frames").0, "120 per second, at most 144");
        assert_eq!(find(&s, "Host"), ("5.2 ms encoding, 0.8 ms sending, processor 20 %".into(), Good));
        assert_eq!(find(&s, "Data"), ("60.0 Mbit/s, picture at most 80; 0.00 % lost, 0 sent again".into(), Good));
        assert_eq!(find(&s, "Summary"), ("Everything runs well.".into(), Good));
        // Longer or shorter than a second makes no difference.
        assert_eq!(find(&Second { secs: 2.0, ..healthy() }, "Frames").0, "60 per second, at most 144");
        assert_eq!(find(&Second { shown: 0, ..healthy() }, "Frames").0, "0, the picture is not changing");
    }

    #[test]
    fn summary_names_the_culprit() {
        let says = |s: Second, word: &str| {
            let (t, g) = find(&s, "Summary");
            assert!(t.contains(word) && g != Good, "{t}");
        };
        says(Second { packets: 980, lost: 20, ..healthy() }, "loses data");
        says(Second { ping: Some((22.0, 60.0)), ..healthy() }, "network is slow");
        says(Second { now_mbps: 9.5, ..healthy() }, "network is full");
        assert_eq!(find(&Second { now_mbps: 40.0, wire_bytes: 1000, ..healthy() }, "Summary").1, Good);
        assert!(find(&Second { now_mbps: 9.5, ..healthy() }, "Data").0.contains("held at 9.5 of 80"));
        says(Second { here: Some((30.0, 40.0)), ..healthy() }, "This PC is slow");
        says(Second { cpu: 99.0, ..healthy() }, "This PC's processor");
        says(Second { ping: None, ..healthy() }, "does not answer");
        says(Second { delay: Some((45.0, 50.0)), ..healthy() }, "no part stands out");
        let mut s = healthy();
        s.host.as_mut().unwrap().encode_us = 120 * 28_000;
        says(s, "graphics card");
        // An older host, and a moment without any data, are no reason to panic.
        assert_eq!(find(&Second { host: None, ..healthy() }, "Summary").1, Good);
        assert_eq!(Second::default().lines().len(), healthy().lines().len());
    }

    #[test]
    fn totals_survive_the_trip_and_a_restart() {
        let a = HostTotals { clock: 5, pictures: 6, frames: 7, encode_us: 8, send_us: 9, resent: 10, idle: 11, cpu: 12 };
        assert_eq!(HostTotals::decode(&a.encode()), Some(a));
        assert_eq!(HostTotals::decode(&a.encode()[..40]), None);
        assert_eq!(a.since(&a), None);
        assert_eq!(HostTotals { clock: 3, ..a }.since(&a), None);
        assert_eq!(a.since(&HostTotals::default()), Some(a));
    }

    #[test]
    fn median_and_worst() {
        let mut l = Lat::default();
        (1..=101).rev().for_each(|i| l.push(i as f64));
        assert_eq!(l.take(), Some((51.0, 100.0)));
        assert_eq!(l.take(), None);
        assert_eq!(load((10, 100), (85, 200)), 25.0);
    }

    #[test]
    fn panel_has_text_and_chart() {
        for dpi in [96, 144, 192] {
            let i = draw(&healthy().lines(), &[10.0, 45.0, 80.0], dpi).unwrap();
            assert_eq!(i.px.len(), (i.w * i.h * 4) as usize);
            let has = |c: u32| i.px.chunks_exact(4).filter(|p| u32::from_le_bytes([p[0], p[1], p[2], 0]) == c).count();
            assert!(has(BACK) > i.px.len() / 8);
            assert!(has(colour(Good)) > 50 && has(colour(Warn)) > 20 && has(colour(Bad)) > 20);
        }
        assert!(draw(&[], &[], 96).is_ok());
    }
}
