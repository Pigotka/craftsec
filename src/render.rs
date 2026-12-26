//! Puts decoded surfaces on screen: to RGB in full colour with a shader (see
//! `colour`), scaling through the GPU's video processor if the window has
//! another size, then an immediate present.

use crate::colour::{self, Join};
use crate::decoder::Decoder;
use crate::diag::{Bar, Chart, Image};
use crate::gfx::*;
use anyhow::{Context, Result};
use std::mem::ManuallyDrop;
use windows::core::Interface;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

/// Largest centred rectangle with the video's shape inside the window.
pub fn fit(vw: i32, vh: i32, ww: i32, wh: i32) -> RECT {
    if vw <= 0 || vh <= 0 || ww <= 0 || wh <= 0 {
        return RECT { left: 0, top: 0, right: ww.max(1), bottom: wh.max(1) };
    }
    let (w, h) = if ww as i64 * vh as i64 <= wh as i64 * vw as i64 {
        (ww, ((ww as i64 * vh as i64 + vw as i64 / 2) / vw as i64).max(1) as i32)
    } else {
        (((wh as i64 * vw as i64 + vh as i64 / 2) / vh as i64).max(1) as i32, wh)
    };
    let (x, y) = ((ww - w) / 2, (wh - h) / 2);
    RECT { left: x, top: y, right: x + w, bottom: y + h }
}

/// A video picture that shaders can read.
struct Frame {
    tex: ID3D11Texture2D,
    planes: colour::Inputs,
}

/// What it takes to show full colour.
struct Fine {
    join: Join,
    size: (u32, u32),
    /// The current video, the video the details belong to, and the details.
    now: Frame,
    then: Frame,
    more: Frame,
    known: bool,
    /// The result, if it still has to be scaled.
    whole: ID3D11Texture2D,
    whole_view: ID3D11RenderTargetView,
}

impl Fine {
    fn new(gpu: &Gpu, w: u32, h: u32) -> Result<Fine> {
        let frame = || -> Result<Frame> {
            let tex = gpu.texture(w, h, DXGI_FORMAT_NV12, 1, D3D11_BIND_SHADER_RESOURCE, false)?;
            Ok(Frame { planes: colour::inputs(gpu, &tex)?, tex })
        };
        let whole = gpu.texture(w, h, DXGI_FORMAT_B8G8R8A8_UNORM, 1, D3D11_BIND_RENDER_TARGET, false)?;
        let whole_view = view(gpu, &whole)?;
        Ok(Fine { join: Join::new(gpu)?, size: (w, h), now: frame()?, then: frame()?, more: frame()?, known: false, whole, whole_view })
    }

    fn copy(&self, gpu: &Gpu, dec: &Decoder, surface: usize, to: &Frame) {
        let part = D3D11_BOX { left: 0, top: 0, front: 0, right: self.size.0, bottom: self.size.1, back: 1 };
        if let Some(t) = dec.texture() {
            unsafe { gpu.ctx.CopySubresourceRegion(&to.tex, 0, 0, 0, 0, t, surface as u32, Some(&part)) };
        }
    }
}

fn view(gpu: &Gpu, t: &ID3D11Texture2D) -> Result<ID3D11RenderTargetView> {
    let mut v = None;
    unsafe { gpu.dev.CreateRenderTargetView(t, None, Some(&mut v))? };
    v.context("view to draw on")
}

struct Pipe {
    /// Decoder generation, and whether it scales RGB from `Fine` instead.
    source: (u32, bool),
    en: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    out: ID3D11VideoProcessorOutputView,
    inputs: Vec<Option<ID3D11VideoProcessorInputView>>,
}

pub struct Renderer {
    gpu: Gpu,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    sc: IDXGISwapChain1,
    flags: DXGI_SWAP_CHAIN_FLAG,
    size: (u32, u32),
    vsync: bool,
    pipe: Option<Pipe>,
    fine: Option<Fine>,
    /// The shaders do not work here; use ordinary video colours.
    plain: bool,
    query: ID3D11Query,
    /// Drawn over the top left corner of every picture.
    panel: Option<(ID3D11Texture2D, u32, u32)>,
    chart: Option<Chart>,
}

impl Renderer {
    pub fn new(gpu: &Gpu, hwnd: HWND, w: u32, h: u32, vsync: bool) -> Result<Renderer> {
        let f = factory()?;
        let mut tearing = windows::core::BOOL(0);
        if let Ok(f5) = f.cast::<IDXGIFactory5>() {
            unsafe {
                let _ = f5.CheckFeatureSupport(
                    DXGI_FEATURE_PRESENT_ALLOW_TEARING, &mut tearing as *mut _ as *mut _, 4,
                );
            }
        }
        let flags = if tearing.as_bool() && !vsync { DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING } else { DXGI_SWAP_CHAIN_FLAG(0) };
        let size = (w.max(1), h.max(1));
        let d = DXGI_SWAP_CHAIN_DESC1 {
            Width: size.0,
            Height: size.1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 3,
            Scaling: DXGI_SCALING_NONE,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            Flags: flags.0 as u32,
            ..Default::default()
        };
        let sc = unsafe { f.CreateSwapChainForHwnd(&gpu.dev, hwnd, &d, None, None) }.context("creating swap chain")?;
        let mut query = None;
        unsafe {
            // We handle full screen ourselves.
            let _ = f.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER | DXGI_MWA_NO_WINDOW_CHANGES);
            if let Ok(d) = gpu.dev.cast::<IDXGIDevice1>() {
                let _ = d.SetMaximumFrameLatency(1);
            }
            let q = D3D11_QUERY_DESC { Query: D3D11_QUERY_EVENT, MiscFlags: 0 };
            gpu.dev.CreateQuery(&q, Some(&mut query))?;
        }
        Ok(Renderer {
            gpu: gpu.clone(),
            vdev: gpu.dev.cast()?,
            vctx: gpu.ctx.cast()?,
            sc,
            flags,
            size,
            vsync,
            pipe: None,
            fine: None,
            plain: false,
            query: query.unwrap(),
            panel: None,
            chart: None,
        })
    }

    pub fn resize(&mut self, w: u32, h: u32) -> Result<bool> {
        if (w, h) == self.size || w == 0 || h == 0 {
            return Ok(false);
        }
        self.pipe = None;
        self.size = (w, h);
        unsafe {
            self.gpu.ctx.ClearState();
            self.gpu.ctx.Flush();
            self.sc.ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, self.flags)?;
        }
        Ok(true)
    }

    pub fn set_panel(&mut self, i: Option<&Image>) -> Result<()> {
        let Some(i) = i else {
            (self.panel, self.chart) = (None, None);
            return Ok(());
        };
        if self.panel.as_ref().is_none_or(|p| (p.1, p.2) != (i.w, i.h)) {
            let t = self.gpu.texture(i.w, i.h, DXGI_FORMAT_B8G8R8A8_UNORM, 1, D3D11_BIND_SHADER_RESOURCE, false)?;
            self.panel = Some((t, i.w, i.h));
        }
        let t = &self.panel.as_ref().unwrap().0;
        unsafe { self.gpu.ctx.UpdateSubresource(t, 0, None, i.px.as_ptr() as *const _, i.w * 4, 0) };
        self.chart = Some(i.chart);
        Ok(())
    }

    /// Draws the bars of the panel, if it is open; the newest frame comes first.
    pub fn set_chart<'a>(&mut self, bars: impl Iterator<Item = &'a Bar>) {
        let (Some((t, ..)), Some(c)) = (&self.panel, &self.chart) else { return };
        let px = c.draw(bars);
        let part = D3D11_BOX { left: c.x, top: c.y, front: 0, right: c.x + c.w, bottom: c.y + c.h, back: 1 };
        unsafe { self.gpu.ctx.UpdateSubresource(t, 0, Some(&part), px.as_ptr() as *const _, c.w * 4, 0) };
    }

    /// Gets the shaders ready for this picture size. False if they do not work.
    fn open_fine(&mut self, pic: RECT) -> bool {
        let size = (pic.right as u32, pic.bottom as u32);
        if !self.plain && self.fine.as_ref().is_none_or(|f| f.size != size) {
            self.pipe = None;
            match Fine::new(&self.gpu, size.0, size.1) {
                Ok(f) => self.fine = Some(f),
                Err(e) => {
                    println!("No full colour on this PC: {e:#}");
                    (self.fine, self.plain) = (None, true);
                }
            }
        }
        !self.plain
    }

    /// Takes over colour details that belong to the given video surface.
    pub fn set_detail(&mut self, dec: &Decoder, surface: usize, more: &Decoder, detail: usize) {
        let Some(pic) = dec.picture().filter(|p| more.picture() == Some(*p)) else { return };
        if self.open_fine(pic) {
            let f = self.fine.as_mut().unwrap();
            f.copy(&self.gpu, dec, surface, &f.then);
            f.copy(&self.gpu, more, detail, &f.more);
            f.known = true;
        }
    }

    pub fn drop_detail(&mut self) {
        if let Some(f) = &mut self.fine {
            f.known = false;
        }
    }

    fn open_pipe(&mut self, source: (u32, bool), tex: &ID3D11Texture2D, pic: RECT) -> Result<()> {
        if self.pipe.as_ref().is_some_and(|p| p.source == source) {
            return Ok(());
        }
        let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
        let mut td = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut td) };
        let d = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: td.Width,
            InputHeight: td.Height,
            OutputFrameRate: rate,
            OutputWidth: self.size.0,
            OutputHeight: self.size.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        unsafe {
            let en = self.vdev.CreateVideoProcessorEnumerator(&d)?;
            let vp = self.vdev.CreateVideoProcessor(&en, 0)?;
            let back: ID3D11Texture2D = self.sc.GetBuffer(0)?;
            let od = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                ..Default::default()
            };
            let mut out = None;
            self.vdev.CreateVideoProcessorOutputView(&back, &en, &od, Some(&mut out))?;
            let c = &self.vctx;
            c.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            // No driver "enhancements": show exactly what was captured.
            c.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            // Bit 2: BT.709 matrix. Bits 4-5 = 1: studio range 16-235.
            let yuv = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 2 | 1 << 4 };
            // All zero: RGB from 0 to 255.
            let own = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
            c.VideoProcessorSetStreamColorSpace(&vp, 0, if source.1 { &own } else { &yuv });
            let rgb = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 1 << 2 | 2 << 4 };
            c.VideoProcessorSetOutputColorSpace(&vp, if source.1 { &own } else { &rgb });
            let dst = fit(pic.right, pic.bottom, self.size.0 as i32, self.size.1 as i32);
            c.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&pic));
            c.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst));
            self.pipe = Some(Pipe {
                source,
                en,
                vp,
                out: out.unwrap(),
                inputs: (0..td.ArraySize).map(|_| None).collect(),
            });
        }
        Ok(())
    }

    /// Draws a decoded surface. `dump` saves the result; `wait` blocks until the
    /// GPU has finished so the caller can take an honest timestamp.
    pub fn show(&mut self, dec: &Decoder, surface: usize, dump: Option<&str>, wait: bool) -> Result<()> {
        let (Some(tex), Some(pic)) = (dec.texture(), dec.picture()) else { return Ok(()) };
        let (ww, wh) = (self.size.0 as i32, self.size.1 as i32);
        let to = fit(pic.right, pic.bottom, ww, wh);
        let same = (to.right - to.left, to.bottom - to.top) == (pic.right, pic.bottom);
        if self.open_fine(pic) {
            let f = self.fine.as_ref().unwrap();
            f.copy(&self.gpu, dec, surface, &f.now);
            let more = f.known.then_some((&f.then.planes, &f.more.planes));
            if same {
                let back: ID3D11Texture2D = unsafe { self.sc.GetBuffer(0)? };
                let v = view(&self.gpu, &back)?;
                if (pic.right, pic.bottom) != (ww, wh) {
                    unsafe { self.gpu.ctx.ClearRenderTargetView(&v, &[0.0, 0.0, 0.0, 1.0]) };
                }
                f.join.draw(&f.now.planes, more, &v, (pic.right, pic.bottom), (to.left, to.top));
            } else {
                f.join.draw(&f.now.planes, more, &f.whole_view, (pic.right, pic.bottom), (0, 0));
                let whole = f.whole.clone();
                self.scale((0, true), &whole, 0, pic)?;
            }
        } else {
            self.scale((dec.generation, false), tex, surface, pic)?;
        }
        self.present(dump, wait)
    }

    /// Scales a picture into the window with the video processor.
    fn scale(&mut self, source: (u32, bool), tex: &ID3D11Texture2D, surface: usize, pic: RECT) -> Result<()> {
        self.open_pipe(source, tex, pic)?;
        let p = self.pipe.as_mut().unwrap();
        if p.inputs[surface].is_none() {
            let d = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: surface as u32 },
                },
            };
            let mut v = None;
            unsafe { self.vdev.CreateVideoProcessorInputView(tex, &p.en, &d, Some(&mut v))? };
            p.inputs[surface] = v;
        }
        unsafe {
            let mut st = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(p.inputs[surface].clone()),
                ..Default::default()
            };
            let r = self.vctx.VideoProcessorBlt(&p.vp, &p.out, 0, std::slice::from_ref(&st));
            ManuallyDrop::drop(&mut st.pInputSurface);
            r.context("VideoProcessorBlt")
        }
    }

    fn present(&mut self, dump: Option<&str>, wait: bool) -> Result<()> {
        unsafe {
            if let Some((t, w, h)) = &self.panel {
                let back: ID3D11Texture2D = self.sc.GetBuffer(0)?;
                let (w, h) = ((*w).min(self.size.0), (*h).min(self.size.1));
                let part = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
                self.gpu.ctx.CopySubresourceRegion(&back, 0, 0, 0, 0, t, 0, Some(&part));
            }
            if let Some(path) = dump {
                let back: ID3D11Texture2D = self.sc.GetBuffer(0)?;
                let (w, h, px) = self.gpu.read_bgra(&back)?;
                write_bmp(path, w, h, &px)?;
            }
            if wait {
                self.gpu.ctx.End(&self.query);
            }
            let tear = self.flags == DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING;
            let fl = if tear { DXGI_PRESENT_ALLOW_TEARING } else { DXGI_PRESENT(0) };
            self.sc.Present(self.vsync as u32, fl).ok().context("Present")?;
            if wait {
                let until = now_us() + 100_000;
                let mut done = windows::core::BOOL(0);
                while now_us() < until {
                    let r = self.gpu.ctx.GetData(&self.query, Some(&mut done as *mut _ as *mut _), 4, 0);
                    if r.is_err() || done.as_bool() {
                        break;
                    }
                    std::hint::spin_loop();
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn letterbox() {
        let r = |a, b, c, d| RECT { left: a, top: b, right: c, bottom: d };
        assert_eq!(fit(5120, 1440, 5120, 1440), r(0, 0, 5120, 1440));
        assert_eq!(fit(1920, 1080, 5120, 1440), r(1280, 0, 3840, 1440));
        assert_eq!(fit(5120, 1440, 1920, 1080), r(0, 270, 1920, 810));
    }
}
