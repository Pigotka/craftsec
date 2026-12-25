//! Picks the encoder for the card that has the screen. Each brand has its own;
//! this only passes calls on.

use crate::gfx::*;
use crate::{amd, encoder};
use anyhow::Result;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;

pub enum Encoder {
    Nvidia(encoder::Encoder),
    Amd(amd::Encoder),
}

/// Keeps an input busy until `finish`.
pub enum Held {
    Nvidia(encoder::Mapped),
    Amd,
}

impl Encoder {
    /// `parts`: `finish` hands out frames piece by piece, if the card can do that.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        gpu: &Gpu, w: u32, h: u32, fps: u32, kbps: u32, inputs: usize, outputs: usize, parts: bool,
    ) -> Result<Encoder> {
        Ok(match gpu.vendor() {
            Some(VENDOR_AMD) => Encoder::Amd(amd::Encoder::new(gpu, w, h, fps, kbps, inputs)?),
            _ => Encoder::Nvidia(encoder::Encoder::new(gpu, w, h, fps, kbps, inputs, outputs, parts)?),
        })
    }

    pub fn inputs(&self) -> &[ID3D11Texture2D] {
        match self {
            Encoder::Nvidia(e) => &e.inputs,
            Encoder::Amd(e) => &e.inputs,
        }
    }

    pub fn set_rate(&self, kbps: u32) -> Result<()> {
        match self {
            Encoder::Nvidia(e) => e.set_rate(kbps),
            Encoder::Amd(e) => e.set_rate(kbps),
        }
    }

    pub fn submit(&self, input: usize, out: usize, key: bool, ts: u64) -> Result<Held> {
        match self {
            Encoder::Nvidia(e) => e.submit(input, out, key, ts).map(Held::Nvidia),
            Encoder::Amd(e) => e.submit(input, key, ts).map(|_| Held::Amd),
        }
    }

    /// Frames have to be finished in the order they were submitted.
    pub fn finish(&self, out: usize, held: Held, take: impl FnMut(&[u8], bool)) -> Result<()> {
        match (self, held) {
            (Encoder::Nvidia(e), Held::Nvidia(m)) => e.finish(out, m, take),
            (Encoder::Amd(e), Held::Amd) => e.finish(take),
            _ => unreachable!("a frame of another encoder"),
        }
    }
}
