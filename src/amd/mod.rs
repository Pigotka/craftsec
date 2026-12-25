//! HEVC encoder for AMD cards, set up like the one for NVIDIA: no B-frames, an
//! endless GOP and a one-frame rate-control buffer. Frames come out whole.
//!
//! It was written without an AMD card at hand and has only run against the
//! imitation of AMD's library in `fake.rs`.

mod amf;
#[cfg(test)]
mod fake;

use crate::gfx::Gpu;
use amf::{check, Value};
use anyhow::{bail, Context, Result};
use std::time::{Duration, Instant};
use windows::core::{w, Interface, PCWSTR};
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_BIND_RENDER_TARGET};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;

/// Pause between questions for the finished frame.
const WAIT: Duration = Duration::from_micros(300);
/// A frame takes milliseconds. After this long the encoder is started anew.
const PATIENCE: Duration = Duration::from_secs(2);

const TARGET: PCWSTR = w!("HevcTargetBitrate");
const PEAK: PCWSTR = w!("HevcPeakBitrate");
const BUFFER: PCWSTR = w!("HevcVBVBufferSize");

pub struct Encoder {
    // Dropped in this order: the encoder ends before what it works with.
    enc: amf::Component,
    ctx: amf::Context,
    gpu: Gpu,
    pub inputs: Vec<ID3D11Texture2D>,
    fps: u32,
    /// The most this card can do; 0 if it does not say.
    max_kbps: u32,
}

impl Encoder {
    pub fn new(gpu: &Gpu, w: u32, h: u32, fps: u32, kbps: u32, inputs: usize) -> Result<Encoder> {
        Encoder::with(amf::Factory::load()?, gpu, w, h, fps, kbps, inputs)
    }

    fn with(f: amf::Factory, gpu: &Gpu, w: u32, h: u32, fps: u32, kbps: u32, inputs: usize) -> Result<Encoder> {
        let ctx = f.context(gpu.dev.as_raw())?;
        let enc = f.component(&ctx, w!("AMFVideoEncoderHW_HEVC")).context("this AMD card has no HEVC encoder")?;
        let most = enc.abilities().and_then(|a| a.get(w!("HevcMaxBitrate"))?.as_int()).unwrap_or(0);
        let max_kbps = (most / 1000).clamp(0, u32::MAX as i64) as u32;

        // The kind of use comes first, because it resets all the others.
        check(enc.0.set(w!("HevcUsage"), Value::int(1)), "ultra low latency")?;
        // Without these it would work, but not like the rest expects it to.
        for (name, v) in [
            (w!("HevcGOPSize"), Value::int(0)), // no key frames but the first and those we ask for
            (w!("HevcRateControlMethod"), Value::int(3)), // constant bit rate
            (w!("HevcFrameRate"), Value::rate(fps)),
        ] {
            check(enc.0.set(name, v), &unsafe { name.to_string() }?)?;
        }
        // Older drivers and cards do not know all of these.
        for (name, v) in [
            (w!("LowLatencyInternal"), Value::flag(true)),
            (w!("HevcQualityPreset"), Value::int(10)), // speed
            (w!("HevcMaxNumRefFrames"), Value::int(1)),
            (w!("HevcEnforceHRD"), Value::flag(true)),
            (w!("HevcFillerDataEnable"), Value::flag(false)),
            (w!("HevcInitialVBVBufferFullness"), Value::int(64)), // full
            // Every picture has to come out again, or we would wait for it.
            (w!("HevcRateControlSkipFrameEnable"), Value::flag(false)),
            (w!("HevcRateControlPreAnalysisEnable"), Value::flag(false)),
            // BT.709, 16-235, as the shader makes it.
            (w!("HevcNominalRange"), Value::flag(false)),
            (w!("HevcOutColorProfile"), Value::int(1)),
            (w!("HevcOutColorTransferChar"), Value::int(1)),
            (w!("HevcOutColorPrimaries"), Value::int(1)),
        ] {
            enc.0.set(name, v);
        }
        let mut e = Encoder { enc, ctx, gpu: gpu.clone(), inputs: vec![], fps, max_kbps };
        e.set_rate(kbps)?;
        check(e.enc.init(w, h), "starting the encoder").with_context(|| format!("HEVC {w}x{h} at {fps} fps"))?;
        for _ in 0..inputs {
            e.inputs.push(gpu.texture(w, h, DXGI_FORMAT_NV12, 1, D3D11_BIND_RENDER_TARGET, false)?);
        }
        Ok(e)
    }

    /// Changes the data rate from the next frame on, without a key frame.
    pub fn set_rate(&self, kbps: u32) -> Result<()> {
        let kbps = if self.max_kbps > 0 { kbps.min(self.max_kbps) } else { kbps };
        let bits = Value::int(kbps as i64 * 1000);
        // Never a target above the peak, not even in between.
        let up = self.enc.0.get(PEAK).and_then(|v| v.as_int()).is_none_or(|v| v < kbps as i64 * 1000);
        for name in if up { [PEAK, TARGET] } else { [TARGET, PEAK] } {
            check(self.enc.0.set(name, bits), "data rate")?;
        }
        // Some drivers only take it before the start.
        self.enc.0.set(BUFFER, Value::int(kbps as i64 * 1000 / self.fps.max(1) as i64));
        Ok(())
    }

    /// Starts encoding `inputs[input]`; returns at once.
    pub fn submit(&self, input: usize, key: bool, ts: u64) -> Result<()> {
        let s = self.ctx.surface(self.inputs[input].as_raw())?;
        s.set_time(ts as i64 * 10);
        if key {
            check(s.0.set(w!("HevcForcePictureType"), Value::int(2)), "key frame")?;
            check(s.0.set(w!("HevcInsertHeader"), Value::flag(true)), "key frame headers")?;
        }
        // The picture was only just drawn; the card should start on it now.
        unsafe { self.gpu.ctx.Flush() };
        let started = Instant::now();
        loop {
            match self.enc.submit(&s) {
                amf::INPUT_FULL if started.elapsed() < PATIENCE => std::thread::sleep(WAIT),
                r => return check(r, "SubmitInput"),
            }
        }
    }

    /// Waits for the oldest frame that is under way and hands it to `take`.
    pub fn finish(&self, mut take: impl FnMut(&[u8], bool)) -> Result<()> {
        let started = Instant::now();
        loop {
            if let Some(b) = self.enc.finished()? {
                let data = b.bytes();
                anyhow::ensure!(!data.is_empty(), "the AMD encoder returned an empty frame");
                take(data, true);
                return Ok(());
            }
            if started.elapsed() > PATIENCE {
                bail!("the AMD encoder does not finish its frames");
            }
            std::thread::sleep(WAIT);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::World;
    use super::*;
    use std::sync::atomic::Ordering::*;
    use std::sync::Arc;

    /// Frames that say which picture they are of.
    fn world(gpu: &Gpu) -> Arc<World> {
        let device = gpu.dev.as_raw() as usize;
        World::new(Box::new(move |d, _, _| {
            assert_eq!(d as usize, device);
            Box::new(|picture, key, _| [&[key as u8][..], &(picture as usize).to_le_bytes()].concat())
        }))
    }

    fn open(w: &Arc<World>, gpu: &Gpu, size: (u32, u32), kbps: u32) -> Result<Encoder> {
        Encoder::with(amf::Factory::from_raw(w.factory())?, gpu, size.0, size.1, 60, kbps, 4)
    }

    fn take(e: &Encoder) -> Vec<u8> {
        let mut all = vec![];
        e.finish(|p, last| {
            assert!(last && all.is_empty());
            all.extend_from_slice(p);
        })
        .unwrap();
        all
    }

    #[test]
    fn frames_come_back_in_order() {
        let gpu = Gpu::software().unwrap();
        let w = world(&gpu);
        w.full.store(3, SeqCst);
        let e = open(&w, &gpu, (640, 360), 48_000).unwrap();
        assert_eq!(e.inputs.len(), 4);
        for (i, key) in [(0, true), (1, false), (2, false)] {
            e.submit(i, key, 100 + i as u64).unwrap();
        }
        for (i, key) in [(0, true), (1, false), (2, false)] {
            assert_eq!(take(&e), [&[key as u8][..], &(e.inputs[i].as_raw() as usize).to_le_bytes()].concat());
        }
        let log = w.log.lock().unwrap().clone();
        // The kind of use resets the rest, so it has to be the first.
        assert_eq!(log[0], "set HevcUsage");
        let start = log.iter().position(|l| l == "start 640x360").unwrap();
        assert_eq!(log[start + 1..], ["key 1000", "frame 1010", "frame 1020"]);
        drop(e);
        assert_eq!(w.log.lock().unwrap()[start + 4..], ["encoder ends", "context ends"]);
        // All given back but the library itself.
        assert_eq!(w.alive.load(SeqCst), 1);
    }

    #[test]
    fn settings_and_data_rate() {
        let gpu = Gpu::software().unwrap();
        let w = world(&gpu);
        *w.max_bits.lock().unwrap() = Some(100_000_000);
        let e = open(&w, &gpu, (640, 360), 48_000).unwrap();
        let is = |n: &str, v: Value| assert_eq!(w.props.lock().unwrap().get(n), Some(&v), "{n}");
        for (n, v) in [("HevcUsage", 1), ("HevcGOPSize", 0), ("HevcRateControlMethod", 3), ("HevcMaxNumRefFrames", 1)] {
            is(n, Value::int(v));
        }
        is("HevcFrameRate", Value::rate(60));
        let rate = |peak: i64| {
            is("HevcTargetBitrate", Value::int(peak));
            is("HevcPeakBitrate", Value::int(peak));
            is("HevcVBVBufferSize", Value::int(peak / 60));
        };
        rate(48_000_000);
        let order = |kbps| {
            w.log.lock().unwrap().clear();
            e.set_rate(kbps).unwrap();
            w.log.lock().unwrap()[0].clone()
        };
        assert_eq!(order(6_000), "set HevcTargetBitrate");
        rate(6_000_000);
        // More than the card can do.
        assert_eq!(order(300_000), "set HevcPeakBitrate");
        rate(100_000_000);
    }

    #[test]
    fn old_drivers_and_failures() {
        let gpu = Gpu::software().unwrap();
        let w = world(&gpu);
        *w.unknown.lock().unwrap() = vec!["LowLatencyInternal", "HevcOutColorProfile", "HevcVBVBufferSize"];
        let e = open(&w, &gpu, (640, 360), 48_000).unwrap();
        // A card that gives nothing back is noticed.
        let t = Instant::now();
        let said = e.finish(|_, _| panic!("no frame is under way")).unwrap_err().to_string();
        assert!(said.contains("does not finish") && t.elapsed() < PATIENCE * 2);
        drop(e);
        let fails = |size, unknown: &[&'static str]| {
            *w.unknown.lock().unwrap() = unknown.to_vec();
            format!("{:#}", open(&w, &gpu, size, 48_000).err().unwrap())
        };
        assert!(fails((5120, 1440), &[]).contains("HEVC 5120x1440 at 60 fps: starting the encoder: AMF resolution not"));
        assert!(fails((640, 360), &["HevcGOPSize"]).contains("HevcGOPSize: AMF not found"));
        // Failed starts leave nothing behind but the libraries.
        assert_eq!(w.alive.load(SeqCst), 3);
    }
}
