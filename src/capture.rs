//! Screen sources: DXGI desktop duplication, and a synthetic pattern for tests.

use crate::gfx::*;
use anyhow::{anyhow, bail, Context, Result};
use windows::core::Interface;
use windows::Win32::Foundation::{E_ACCESSDENIED, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;

pub enum Grab {
    /// A new image was copied to the target; the value is its timestamp.
    New(u64),
    Nothing,
    /// The desktop changed (resolution, lock screen, ...): open the source again.
    Lost,
}

pub trait Source {
    fn gpu(&self) -> &Gpu;
    fn size(&self) -> (u32, u32);
    /// Where this image sits on the virtual desktop.
    fn rect(&self) -> RECT;
    /// Likely reason if no image ever comes; None if one always does.
    fn why_silent(&self) -> Option<&'static str> {
        None
    }
    fn grab(&mut self, timeout_ms: u32, dst: &ID3D11Texture2D) -> Result<Grab>;
}

pub struct OutputInfo {
    pub adapter: IDXGIAdapter1,
    pub adapter_name: String,
    pub vendor: u32,
    pub output: IDXGIOutput1,
    pub name: String,
    pub rect: RECT,
}

pub fn outputs() -> Result<Vec<OutputInfo>> {
    let mut v = vec![];
    for (a, ad) in adapters()? {
        let mut i = 0;
        while let Ok(o) = unsafe { a.EnumOutputs(i) } {
            i += 1;
            let d = unsafe { o.GetDesc()? };
            if d.AttachedToDesktop.as_bool() {
                v.push(OutputInfo {
                    adapter: a.clone(),
                    adapter_name: wide_str(&ad.Description),
                    vendor: ad.VendorId,
                    output: o.cast()?,
                    name: wide_str(&d.DeviceName),
                    rect: d.DesktopCoordinates,
                });
            }
        }
    }
    Ok(v)
}

/// Capture runs on its own D3D device. AcquireNextFrame holds the device lock for
/// as long as it waits, and on a shared device that would keep finished frames
/// stuck in the encoder until the next one shows up.
pub struct Desktop {
    gpu: Gpu,
    cap: Gpu,
    dup: IDXGIOutputDuplication,
    /// The same texture, as seen by the capture and the encoder device.
    ours: Shared,
    theirs: Shared,
    size: (u32, u32),
    rect: RECT,
    monitor: bool,
}

/// Without any monitor Windows keeps a small placeholder screen that it never
/// draws. It has no real monitor behind it.
fn has_monitor(display: &str) -> bool {
    use windows::Win32::Graphics::Gdi::{EnumDisplayDevicesW, DISPLAY_DEVICEW};
    let mut d = DISPLAY_DEVICEW { cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32, ..Default::default() };
    let found = unsafe { EnumDisplayDevicesW(&windows::core::HSTRING::from(display), 0, &mut d, 0) };
    found.as_bool() && !wide_str(&d.DeviceID).to_lowercase().contains("default_monitor")
}

struct Shared {
    tex: ID3D11Texture2D,
    lock: IDXGIKeyedMutex,
}

impl Shared {
    fn with(&self, f: impl FnOnce(&ID3D11Texture2D)) -> Result<()> {
        unsafe {
            self.lock.AcquireSync(0, 1000)?;
            f(&self.tex);
            self.lock.ReleaseSync(0)?;
        }
        Ok(())
    }
}

fn shared_texture(a: &Gpu, b: &Gpu, (w, h): (u32, u32)) -> Result<(Shared, Shared)> {
    let d = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE).0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
    };
    unsafe {
        let (mut t, mut o) = (None, None::<ID3D11Texture2D>);
        a.dev.CreateTexture2D(&d, None, Some(&mut t))?;
        let t = t.unwrap();
        let handle = t.cast::<IDXGIResource>()?.GetSharedHandle()?;
        b.dev.OpenSharedResource(handle, &mut o)?;
        let o = o.context("sharing the capture texture")?;
        Ok((Shared { lock: t.cast()?, tex: t }, Shared { lock: o.cast()?, tex: o }))
    }
}

impl Desktop {
    pub fn open(index: usize) -> Result<Desktop> {
        let all = outputs()?;
        let n = all.len();
        let o = all.into_iter().nth(index).ok_or_else(|| {
            anyhow!("display {index} not found ({n} active): a PC without a monitor needs a virtual display")
        })?;
        if o.vendor != VENDOR_NVIDIA && o.vendor != VENDOR_AMD {
            bail!("display {} is driven by \"{}\", not an NVIDIA or AMD GPU", o.name, o.adapter_name);
        }
        let (gpu, cap) = (Gpu::new(&o.adapter)?, Gpu::new(&o.adapter)?);
        let dup = unsafe { o.output.DuplicateOutput(&cap.dev) }.map_err(|e| {
            if e.code() == E_ACCESSDENIED {
                anyhow!(
                    "Windows does not allow capturing the screen right now. Either this PC is open in Remote Desktop and \
                     that window is minimised or closed, or the PC is locked or shows an administrator prompt \
                     (`craftsec install` handles those)."
                )
            } else {
                anyhow!("capturing {}: {e}", o.name)
            }
        })?;
        let d = unsafe { dup.GetDesc() };
        if d.Rotation != DXGI_MODE_ROTATION_IDENTITY && d.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED {
            bail!("rotated displays are not supported yet");
        }
        // Encoders need even dimensions.
        let size = (d.ModeDesc.Width & !1, d.ModeDesc.Height & !1);
        let (ours, theirs) = shared_texture(&cap, &gpu, size)?;
        Ok(Desktop { gpu, cap, dup, ours, theirs, size, rect: o.rect, monitor: has_monitor(&o.name) })
    }
}

impl Source for Desktop {
    fn gpu(&self) -> &Gpu {
        &self.gpu
    }
    fn size(&self) -> (u32, u32) {
        self.size
    }
    fn rect(&self) -> RECT {
        self.rect
    }
    fn why_silent(&self) -> Option<&'static str> {
        Some(if self.monitor {
            "Windows is not drawing its screen; it may be asleep."
        } else {
            "It has no monitor, and no virtual display is working in its place, so Windows draws nothing. Check the virtual \
             display driver."
        })
    }
    fn grab(&mut self, timeout_ms: u32, dst: &ID3D11Texture2D) -> Result<Grab> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut res = None;
        if let Err(e) = unsafe { self.dup.AcquireNextFrame(timeout_ms, &mut info, &mut res) } {
            return match e.code() {
                DXGI_ERROR_WAIT_TIMEOUT => Ok(Grab::Nothing),
                DXGI_ERROR_ACCESS_LOST | DXGI_ERROR_INVALID_CALL | E_ACCESSDENIED => Ok(Grab::Lost),
                _ => Err(e).context("AcquireNextFrame"),
            };
        }
        let mut r = Grab::Nothing;
        if let (Some(res), true) = (res, info.LastPresentTime != 0) {
            let tex: ID3D11Texture2D = res.cast()?;
            let bx = D3D11_BOX { left: 0, top: 0, front: 0, right: self.size.0, bottom: self.size.1, back: 1 };
            self.ours.with(|t| unsafe { self.cap.ctx.CopySubresourceRegion(t, 0, 0, 0, 0, &tex, 0, Some(&bx)) })?;
            self.theirs.with(|t| unsafe { self.gpu.ctx.CopyResource(dst, t) })?;
            r = Grab::New(qpc_to_us(info.LastPresentTime));
        }
        unsafe {
            let _ = self.dup.ReleaseFrame();
        }
        Ok(r)
    }
}

/// Colour patches (left) and moving bars over scrolling text-like detail, at a
/// fixed rate. Needs no display and costs the encoder about as much as real use.
pub struct TestPattern {
    gpu: Gpu,
    ctx1: ID3D11DeviceContext1,
    size: (u32, u32),
    step_us: u64,
    next: u64,
    n: u64,
    detail: ID3D11Texture2D,
    /// Coloured text that stands still, with one moving square, instead.
    text: bool,
}

pub const PATCHES: [[u8; 3]; 8] = [
    [255, 255, 255], [255, 0, 0], [0, 255, 0], [0, 0, 255],
    [255, 255, 0], [0, 255, 255], [128, 128, 128], [0, 0, 0],
];
pub const PATCH: u32 = 64;

impl TestPattern {
    pub fn new(w: u32, h: u32, fps: u32, text: bool) -> Result<Self> {
        let gpu = Gpu::for_hosting()?;
        let ctx1 = gpu.ctx.cast()?;
        // Lines of random 2x2 dots with gaps, twice as wide so it can scroll.
        let seed = 0x2545F491u32;
        let mut px = vec![0xFFF4F4F4u32; (w * 2 * h) as usize];
        for (y, row) in px.chunks_exact_mut(w as usize * 2).enumerate() {
            if y % 18 < 12 {
                let mut s = seed.wrapping_add(y as u32 / 2 * 7919) | 1;
                for (x, p) in row.chunks_mut(2).enumerate() {
                    s ^= s << 13;
                    s ^= s >> 17;
                    s ^= s << 5;
                    if s & 1 == 0 && x % 6 != 0 {
                        p.fill(0xFF202830);
                    }
                }
            }
        }
        let detail = gpu.texture(w * 2, h, DXGI_FORMAT_B8G8R8A8_UNORM, 1, D3D11_BIND_SHADER_RESOURCE, false)?;
        unsafe { gpu.ctx.UpdateSubresource(&detail, 0, None, px.as_ptr() as *const _, w * 8, 0) };
        if text {
            let page = crate::colour::text_page(w as i32, h as i32)?;
            let bx = D3D11_BOX { left: 0, top: 0, front: 0, right: w, bottom: h, back: 1 };
            unsafe { gpu.ctx.UpdateSubresource(&detail, 0, Some(&bx), page.as_ptr() as *const _, w * 4, 0) };
        }
        Ok(TestPattern { gpu, ctx1, size: (w, h), step_us: 1_000_000 / fps as u64, next: now_us(), n: 0, detail, text })
    }
}

impl Source for TestPattern {
    fn gpu(&self) -> &Gpu {
        &self.gpu
    }
    fn size(&self) -> (u32, u32) {
        self.size
    }
    fn rect(&self) -> RECT {
        RECT { left: 0, top: 0, right: self.size.0 as i32, bottom: self.size.1 as i32 }
    }
    fn grab(&mut self, timeout_ms: u32, dst: &ID3D11Texture2D) -> Result<Grab> {
        let now = now_us();
        if self.next > now {
            let wait = (self.next - now).min(timeout_ms as u64 * 1000);
            std::thread::sleep(std::time::Duration::from_micros(wait));
            if now_us() < self.next {
                return Ok(Grab::Nothing);
            }
        }
        let ts = now_us();
        self.next = (self.next + self.step_us).max(ts.saturating_sub(self.step_us));
        self.n += 1;
        let (w, h) = (self.size.0 as i32, self.size.1 as i32);
        let mut view = None;
        unsafe {
            self.gpu.dev.CreateRenderTargetView(dst, None, Some(&mut view))?;
            let v = view.unwrap();
            let fill = |c: [f32; 3], r: &[RECT]| {
                self.ctx1.ClearView(&v, &[c[0], c[1], c[2], 1.0], Some(r));
            };
            if self.text {
                let bx = D3D11_BOX { left: 0, top: 0, front: 0, right: self.size.0, bottom: self.size.1, back: 1 };
                self.gpu.ctx.CopySubresourceRegion(dst, 0, 0, 0, 0, &self.detail, 0, Some(&bx));
                let x = w - 100 + (self.n % 60) as i32;
                fill([0.9, 0.2, 0.1], &[RECT { left: x, top: h - 40, right: x + 40, bottom: h }]);
                return Ok(Grab::New(ts));
            }
            let x = (self.n * 6 % w as u64) as u32;
            let bx = D3D11_BOX { left: x, top: 0, front: 0, right: x + self.size.0, bottom: self.size.1, back: 1 };
            self.gpu.ctx.CopySubresourceRegion(dst, 0, 0, 0, 0, &self.detail, 0, Some(&bx));
            for i in 0..48 {
                let x = ((self.n as i32 * (4 + i % 7) + i * 211) % w).max(PATCH as i32 * 2);
                let y = i * h / 48;
                let c = [(i % 5) as f32 / 4.0, (i % 3) as f32 / 2.0, (i % 7) as f32 / 6.0];
                fill(c, &[RECT { left: x, top: y, right: (x + 240).min(w), bottom: y + h / 48 }]);
            }
            for (i, p) in PATCHES.iter().enumerate() {
                let (t, s) = (i as i32 * PATCH as i32, PATCH as i32);
                fill(p.map(|c| c as f32 / 255.0), &[RECT { left: 0, top: t, right: s, bottom: t + s }]);
            }
        }
        Ok(Grab::New(ts))
    }
}
