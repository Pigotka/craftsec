//! Shared Direct3D 11 and clock helpers.

use anyhow::{bail, Context, Result};
use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
#[cfg(test)]
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

pub const VENDOR_NVIDIA: u32 = 0x10DE;
pub const VENDOR_AMD: u32 = 0x1002;

pub fn qpc_to_us(t: i64) -> u64 {
    static F: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    let f = *F.get_or_init(|| {
        let mut f = 0;
        unsafe {
            let _ = QueryPerformanceFrequency(&mut f);
        }
        f.max(1)
    });
    (t as i128 * 1_000_000 / f as i128) as u64
}

pub fn now_us() -> u64 {
    let mut t = 0;
    unsafe {
        let _ = QueryPerformanceCounter(&mut t);
    }
    qpc_to_us(t)
}

#[derive(Clone)]
pub struct Gpu {
    pub dev: ID3D11Device,
    pub ctx: ID3D11DeviceContext,
}
// The immediate context is switched to multithread-protected mode below.
unsafe impl Send for Gpu {}
unsafe impl Sync for Gpu {}

pub fn factory() -> Result<IDXGIFactory2> {
    Ok(unsafe { CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))? })
}

pub fn adapters() -> Result<Vec<(IDXGIAdapter1, DXGI_ADAPTER_DESC1)>> {
    let f = factory()?;
    let mut v = vec![];
    unsafe {
        while let Ok(a) = f.EnumAdapters1(v.len() as u32) {
            let d = a.GetDesc1()?;
            v.push((a, d));
        }
    }
    Ok(v)
}

pub fn wide_str(w: &[u16]) -> String {
    String::from_utf16_lossy(&w[..w.iter().position(|&c| c == 0).unwrap_or(w.len())])
}

/// NV_SET_SLEEP_MODE_PARAMS_V1 from NVIDIA's public nvapi.h.
#[repr(C)]
struct SleepMode {
    version: u32,
    low_latency: u8,
    boost: u8,
    min_interval_us: u32,
    markers: u8,
    reserved: [u8; 31],
}
type SetSleepMode = unsafe extern "C" fn(*mut std::ffi::c_void, *mut SleepMode) -> i32;

fn set_sleep_mode() -> Option<SetSleepMode> {
    use windows::core::{s, w};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
    static F: std::sync::OnceLock<Option<SetSleepMode>> = std::sync::OnceLock::new();
    *F.get_or_init(|| unsafe {
        let dll = LoadLibraryExW(w!("nvapi64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let query = GetProcAddress(dll, s!("nvapi_QueryInterface"))?;
        let query: unsafe extern "C" fn(u32) -> *const std::ffi::c_void = std::mem::transmute(query);
        let (init, set) = (query(0x0150e828), query(0xac1ca9e0));
        if init.is_null() || set.is_null() {
            return None;
        }
        let init: unsafe extern "C" fn() -> i32 = std::mem::transmute(init);
        (init() == 0).then(|| std::mem::transmute::<*const std::ffi::c_void, SetSleepMode>(set))
    })
}

/// Keeps an NVIDIA card at full clock while pictures flow, as games do with
/// "Reflex + Boost". Our work comes in short bursts, which the driver takes for
/// little load: it clocks down, and every frame takes longer. The driver forgets
/// the wish together with the device. Other cards just stay as they are.
pub struct FullClock {
    gpu: Gpu,
    on: bool,
    busy_at: u64,
}

impl FullClock {
    pub fn new(gpu: &Gpu) -> FullClock {
        FullClock { gpu: gpu.clone(), on: false, busy_at: 0 }
    }

    /// Call often; with a picture after it is on its way, as asking can take a
    /// millisecond. With a still picture the card may rest after a while.
    pub fn update(&mut self, now: u64, picture: bool) {
        if picture {
            self.busy_at = now;
        }
        let on = self.busy_at > 0 && now.saturating_sub(self.busy_at) < 5_000_000;
        if on != self.on {
            self.on = on;
            self.ask(on);
        }
    }

    fn ask(&self, on: bool) -> bool {
        let version = std::mem::size_of::<SleepMode>() as u32 | 1 << 16;
        let mut m = SleepMode { version, low_latency: on as u8, boost: on as u8, min_interval_us: 0, markers: 0, reserved: [0; 31] };
        set_sleep_mode().is_some_and(|f| unsafe { f(self.gpu.dev.as_raw(), &mut m) == 0 })
    }
}

impl Gpu {
    pub fn new(adapter: &IDXGIAdapter1) -> Result<Gpu> {
        let (mut dev, mut ctx) = (None, None);
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                Some(&mut ctx),
            )
            .context("creating a Direct3D 11 device")?;
        }
        let (dev, ctx) = (dev.unwrap(), ctx.unwrap());
        unsafe {
            let _ = dev.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
            // Best effort: keeps us responsive while a game loads the GPU.
            let _ = dev.cast::<IDXGIDevice>()?.SetGPUThreadPriority(7);
        }
        Ok(Gpu { dev, ctx })
    }

    /// Windows' own renderer: slow, but the same everywhere.
    #[cfg(test)]
    pub fn software() -> Result<Gpu> {
        let (mut dev, mut ctx) = (None, None);
        unsafe {
            D3D11CreateDevice(
                None, D3D_DRIVER_TYPE_WARP, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION,
                Some(&mut dev), None, Some(&mut ctx),
            )?;
        }
        Ok(Gpu { dev: dev.unwrap(), ctx: ctx.unwrap() })
    }

    #[cfg(test)]
    pub fn nvidia() -> Result<Gpu> {
        Gpu::of(VENDOR_NVIDIA)?.context("no NVIDIA GPU found")
    }

    /// The card for a host without a display of its own (tests): one from
    /// NVIDIA, or else one from AMD.
    pub fn for_hosting() -> Result<Gpu> {
        Ok(match Gpu::of(VENDOR_NVIDIA)? {
            Some(g) => g,
            None => Gpu::of(VENDOR_AMD)?.context("no NVIDIA or AMD GPU found")?,
        })
    }

    fn of(vendor: u32) -> Result<Option<Gpu>> {
        adapters()?.iter().find(|(_, d)| d.VendorId == vendor).map(|(a, _)| Gpu::new(a)).transpose()
    }

    /// Who made the card.
    pub fn vendor(&self) -> Option<u32> {
        unsafe { self.dev.cast::<IDXGIDevice>().ok()?.GetAdapter().ok()?.GetDesc().ok().map(|d| d.VendorId) }
    }

    /// First real GPU, in the order Windows prefers them.
    pub fn any_hardware() -> Result<Gpu> {
        for (a, d) in adapters()? {
            if d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0 {
                if let Ok(g) = Gpu::new(&a) {
                    return Ok(g);
                }
            }
        }
        bail!("no usable GPU found")
    }

    pub fn texture(
        &self, w: u32, h: u32, fmt: DXGI_FORMAT, array: u32, bind: D3D11_BIND_FLAG, staging: bool,
    ) -> Result<ID3D11Texture2D> {
        let d = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: array,
            Format: fmt,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: if staging { D3D11_USAGE_STAGING } else { D3D11_USAGE_DEFAULT },
            BindFlags: bind.0 as u32,
            CPUAccessFlags: if staging { D3D11_CPU_ACCESS_READ.0 as u32 } else { 0 },
            MiscFlags: 0,
        };
        let mut t = None;
        unsafe { self.dev.CreateTexture2D(&d, None, Some(&mut t))? };
        Ok(t.unwrap())
    }

    /// Copies a BGRA texture to memory (tests and frame dumps only).
    pub fn read_bgra(&self, tex: &ID3D11Texture2D) -> Result<(u32, u32, Vec<u8>)> {
        let mut d = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut d) };
        let st = self.texture(d.Width, d.Height, d.Format, 1, D3D11_BIND_FLAG(0), true)?;
        let mut out = Vec::with_capacity((d.Width * d.Height * 4) as usize);
        unsafe {
            self.ctx.CopyResource(&st, tex);
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.ctx.Map(&st, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            for y in 0..d.Height as usize {
                let row = (m.pData as *const u8).add(y * m.RowPitch as usize);
                out.extend_from_slice(std::slice::from_raw_parts(row, d.Width as usize * 4));
            }
            self.ctx.Unmap(&st, 0);
        }
        Ok((d.Width, d.Height, out))
    }
}

pub fn write_bmp(path: &str, w: u32, h: u32, bgra: &[u8]) -> Result<()> {
    let mut f = Vec::with_capacity(54 + bgra.len());
    f.extend(b"BM");
    f.extend((54 + bgra.len() as u32).to_le_bytes());
    f.extend([0; 4]);
    f.extend(54u32.to_le_bytes());
    f.extend(40u32.to_le_bytes());
    f.extend(w.to_le_bytes());
    f.extend((-(h as i32)).to_le_bytes());
    f.extend(1u16.to_le_bytes());
    f.extend(32u16.to_le_bytes());
    f.extend([0; 24]);
    f.extend(bgra);
    std::fs::write(path, f)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs an NVIDIA card.
    #[test]
    #[ignore]
    fn driver_takes_the_wish_for_full_clock() {
        let c = FullClock::new(&Gpu::nvidia().unwrap());
        for on in [true, false, true] {
            let t = now_us();
            assert!(c.ask(on));
            println!("{on}: {} us", now_us() - t);
        }
    }

    #[test]
    fn full_clock_only_while_pictures_flow() {
        let mut c = FullClock::new(&Gpu::software().unwrap());
        let mut at = |s: u64, picture| {
            c.update(s * 1_000_000, picture);
            c.on
        };
        assert!(!at(1, false) && at(2, true) && at(6, false) && !at(7, false) && !at(60, false) && at(61, true));
    }
}
