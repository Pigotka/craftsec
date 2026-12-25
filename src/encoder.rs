//! NVENC HEVC encoder tuned for the lowest delay: no B-frames, no lookahead,
//! an endless GOP and a one-frame rate-control buffer.

use crate::gfx::Gpu;
use crate::nv::*;
use crate::proto::SLOW_KBPS;
use anyhow::{anyhow, bail, Context, Result};
use std::ffi::{c_void, CStr};
use std::mem::MaybeUninit;
use std::ptr::{addr_of_mut, null_mut};
use std::sync::Mutex;
use windows::core::{s, w, Interface};
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_BIND_RENDER_TARGET};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

pub const INPUTS: usize = 4;
pub const OUTPUTS: usize = 3;
/// Slices of a frame, if it is to be read while it is still being encoded. They
/// cost a little quality, which only shows at low data rates.
const SLICES: usize = 8;
const SLICES_SLOW: usize = 4;

/// Pause between questions for the next part.
const PART_WAIT: std::time::Duration = std::time::Duration::from_micros(300);

pub struct Encoder {
    f: Box<NV_ENCODE_API_FUNCTION_LIST>,
    enc: *mut c_void,
    pub inputs: Vec<ID3D11Texture2D>,
    regs: Vec<*mut c_void>,
    outs: Vec<*mut c_void>,
    size: (u32, u32),
    fps: u32,
    /// More than one if frames can be read in parts.
    slices: usize,
    /// Settings in use, and what points at them, for changing the data rate.
    setup: Option<Mutex<(Raw<NV_ENC_PRESET_CONFIG>, Raw<NV_ENC_INITIALIZE_PARAMS>)>>,
}
// NVENC allows submitting on one thread and collecting output on another.
unsafe impl Send for Encoder {}
unsafe impl Sync for Encoder {}

/// An input resource mapped for one encode; handed back to `finish`.
pub struct Mapped(*mut c_void);
unsafe impl Send for Mapped {}

macro_rules! call {
    ($s:expr, $f:ident ( $($a:expr),* )) => {
        $s.check(unsafe { ($s.f.$f.context(stringify!($f))?)($($a),*) }, stringify!($f))
    };
}

/// Zeroed NVENC struct on the heap. Some fields are enums with no zero value,
/// so it stays behind a raw pointer and is never read as a Rust value.
struct Raw<T>(Box<MaybeUninit<T>>);
impl<T> Raw<T> {
    fn new() -> Self {
        let mut b = Box::new(MaybeUninit::uninit());
        unsafe { std::ptr::write_bytes(b.as_mut_ptr(), 0, 1) };
        Raw(b)
    }
    fn p(&mut self) -> *mut T {
        self.0.as_mut_ptr()
    }
}

impl Encoder {
    /// `parts`: `finish` hands out frames piece by piece, if the card can do that.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        gpu: &Gpu, w: u32, h: u32, fps: u32, kbps: u32, inputs: usize, outputs: usize, parts: bool,
    ) -> Result<Encoder> {
        type Create = unsafe extern "C" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> NVENCSTATUS;
        let mut list = Raw::<NV_ENCODE_API_FUNCTION_LIST>::new();
        let f = unsafe {
            let dll = LoadLibraryExW(w!("nvEncodeAPI64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
                .context("NVIDIA driver without NVENC")?;
            let create = GetProcAddress(dll, s!("NvEncodeAPICreateInstance")).context("NVENC entry point")?;
            let create: Create = std::mem::transmute(create);
            (*list.p()).version = NV_ENCODE_API_FUNCTION_LIST_VER;
            let r = create(list.p());
            if r != NVENCSTATUS::NV_ENC_SUCCESS {
                bail!("NVENC refused to start ({r:?}): the driver must be 531 or newer");
            }
            // Only integers and nullable function pointers: all-zero is valid.
            Box::new(std::ptr::read(list.p()))
        };
        let mut e = Encoder { f, enc: null_mut(), inputs: vec![], regs: vec![], outs: vec![], size: (w, h), fps, slices: 1, setup: None };

        let mut open = Raw::<NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS>::new();
        unsafe {
            let p = open.p();
            (*p).version = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER;
            (*p).deviceType = NV_ENC_DEVICE_TYPE::NV_ENC_DEVICE_TYPE_DIRECTX;
            (*p).device = gpu.dev.as_raw();
            (*p).apiVersion = NVENCAPI_VERSION;
        }
        let mut enc = null_mut();
        call!(e, nvEncOpenEncodeSessionEx(open.p(), &mut enc))?;
        e.enc = enc;

        let (codec, preset) = (NV_ENC_CODEC_HEVC_GUID, NV_ENC_PRESET_P1_GUID);
        if parts && e.can(codec, NV_ENC_CAPS::NV_ENC_CAPS_SUPPORT_SUBFRAME_READBACK).unwrap_or(false) {
            e.slices = if kbps < SLOW_KBPS { SLICES_SLOW } else { SLICES };
        }
        let tuning = NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
        let mut pre = Raw::<NV_ENC_PRESET_CONFIG>::new();
        unsafe {
            (*pre.p()).version = NV_ENC_PRESET_CONFIG_VER;
            (*pre.p()).presetCfg.version = NV_ENC_CONFIG_VER;
        }
        call!(e, nvEncGetEncodePresetConfigEx(e.enc, codec, preset, tuning, pre.p()))?;

        let cfg = unsafe { addr_of_mut!((*pre.p()).presetCfg) };
        unsafe {
            (*cfg).profileGUID = NV_ENC_HEVC_PROFILE_MAIN_GUID;
            (*cfg).gopLength = NVENC_INFINITE_GOPLENGTH;
            (*cfg).frameIntervalP = 1;
            let rc = &mut (*cfg).rcParams;
            rc.rateControlMode = NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_CBR;
            rc.averageBitRate = kbps * 1000;
            rc.maxBitRate = kbps * 1000;
            rc.vbvBufferSize = (kbps as u64 * 1000 / fps as u64) as u32;
            rc.vbvInitialDelay = rc.vbvBufferSize;
            rc.multiPass = NV_ENC_MULTI_PASS::NV_ENC_MULTI_PASS_DISABLED;
            rc.set_zeroReorderDelay(1);
            let hc = &mut (*cfg).encodeCodecConfig.hevcConfig;
            hc.idrPeriod = NVENC_INFINITE_GOPLENGTH;
            hc.set_repeatSPSPPS(1);
            hc.maxNumRefFramesInDPB = 1;
            hc.sliceMode = 3;
            hc.sliceModeData = e.slices as u32;
            let vui = &mut hc.hevcVUIParameters;
            vui.videoSignalTypePresentFlag = 1;
            vui.videoFormat = NV_ENC_VUI_VIDEO_FORMAT::NV_ENC_VUI_VIDEO_FORMAT_UNSPECIFIED;
            vui.videoFullRangeFlag = 0;
            vui.colourDescriptionPresentFlag = 1;
            vui.colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES::NV_ENC_VUI_COLOR_PRIMARIES_BT709;
            vui.transferCharacteristics =
                NV_ENC_VUI_TRANSFER_CHARACTERISTIC::NV_ENC_VUI_TRANSFER_CHARACTERISTIC_BT709;
            vui.colourMatrix = NV_ENC_VUI_MATRIX_COEFFS::NV_ENC_VUI_MATRIX_COEFFS_BT709;
        }

        let mut init = Raw::<NV_ENC_INITIALIZE_PARAMS>::new();
        unsafe {
            let p = init.p();
            (*p).version = NV_ENC_INITIALIZE_PARAMS_VER;
            (*p).encodeGUID = codec;
            (*p).presetGUID = preset;
            (*p).encodeWidth = w;
            (*p).encodeHeight = h;
            (*p).darWidth = w;
            (*p).darHeight = h;
            (*p).maxEncodeWidth = w;
            (*p).maxEncodeHeight = h;
            (*p).frameRateNum = fps;
            (*p).frameRateDen = 1;
            (*p).enablePTD = 1;
            (*p).encodeConfig = cfg;
            (*p).tuningInfo = tuning;
            (*p).set_reportSliceOffsets((e.slices > 1) as u32);
            (*p).set_enableSubFrameWrite((e.slices > 1) as u32);
        }
        call!(e, nvEncInitializeEncoder(e.enc, init.p()))
            .with_context(|| format!("HEVC {w}x{h} at {fps} fps"))?;
        e.setup = Some(Mutex::new((pre, init)));

        for _ in 0..inputs {
            let t = gpu.texture(w, h, DXGI_FORMAT_NV12, 1, D3D11_BIND_RENDER_TARGET, false)?;
            let mut r = Raw::<NV_ENC_REGISTER_RESOURCE>::new();
            unsafe {
                let p = r.p();
                (*p).version = NV_ENC_REGISTER_RESOURCE_VER;
                (*p).resourceType = NV_ENC_INPUT_RESOURCE_TYPE::NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX;
                (*p).width = w;
                (*p).height = h;
                (*p).resourceToRegister = t.as_raw();
                (*p).bufferFormat = NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_NV12;
                (*p).bufferUsage = NV_ENC_BUFFER_USAGE::NV_ENC_INPUT_IMAGE;
            }
            call!(e, nvEncRegisterResource(e.enc, r.p()))?;
            e.regs.push(unsafe { (*r.p()).registeredResource });
            e.inputs.push(t);
        }
        for _ in 0..outputs {
            let mut b = Raw::<NV_ENC_CREATE_BITSTREAM_BUFFER>::new();
            unsafe { (*b.p()).version = NV_ENC_CREATE_BITSTREAM_BUFFER_VER };
            call!(e, nvEncCreateBitstreamBuffer(e.enc, b.p()))?;
            e.outs.push(unsafe { (*b.p()).bitstreamBuffer });
        }
        Ok(e)
    }

    fn check(&self, r: NVENCSTATUS, what: &str) -> Result<()> {
        if r == NVENCSTATUS::NV_ENC_SUCCESS {
            return Ok(());
        }
        let mut detail = String::new();
        if let (false, Some(f)) = (self.enc.is_null(), self.f.nvEncGetLastErrorString) {
            let p = unsafe { f(self.enc) };
            if !p.is_null() {
                detail = unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
            }
        }
        Err(anyhow!("{what}: {r:?} {detail}"))
    }

    fn can(&self, codec: GUID, what: NV_ENC_CAPS) -> Result<bool> {
        let (mut q, mut v) = (Raw::<NV_ENC_CAPS_PARAM>::new(), 0);
        unsafe {
            (*q.p()).version = NV_ENC_CAPS_PARAM_VER;
            (*q.p()).capsToQuery = what;
        }
        call!(self, nvEncGetEncodeCaps(self.enc, codec, q.p(), &mut v))?;
        Ok(v == 1)
    }

    /// Changes the data rate from the next frame on, without a key frame.
    pub fn set_rate(&self, kbps: u32) -> Result<()> {
        let mut s = self.setup.as_ref().context("encoder is not ready")?.lock().unwrap();
        let mut r = Raw::<NV_ENC_RECONFIGURE_PARAMS>::new();
        unsafe {
            let rc = &mut (*addr_of_mut!((*s.0.p()).presetCfg)).rcParams;
            rc.averageBitRate = kbps * 1000;
            rc.maxBitRate = kbps * 1000;
            rc.vbvBufferSize = (kbps as u64 * 1000 / self.fps as u64) as u32;
            rc.vbvInitialDelay = rc.vbvBufferSize;
            (*r.p()).version = NV_ENC_RECONFIGURE_PARAMS_VER;
            std::ptr::copy_nonoverlapping(s.1.p(), addr_of_mut!((*r.p()).reInitEncodeParams), 1);
        }
        call!(self, nvEncReconfigureEncoder(self.enc, r.p()))
    }

    /// Starts encoding `inputs[input]` into output slot `out`; returns at once.
    pub fn submit(&self, input: usize, out: usize, key: bool, ts: u64) -> Result<Mapped> {
        let mut m = Raw::<NV_ENC_MAP_INPUT_RESOURCE>::new();
        unsafe {
            (*m.p()).version = NV_ENC_MAP_INPUT_RESOURCE_VER;
            (*m.p()).registeredResource = self.regs[input];
        }
        call!(self, nvEncMapInputResource(self.enc, m.p()))?;
        let mapped = Mapped(unsafe { (*m.p()).mappedResource });
        let mut pic = Raw::<NV_ENC_PIC_PARAMS>::new();
        unsafe {
            let p = pic.p();
            (*p).version = NV_ENC_PIC_PARAMS_VER;
            (*p).inputWidth = self.size.0;
            (*p).inputHeight = self.size.1;
            (*p).inputBuffer = mapped.0;
            (*p).bufferFmt = (*m.p()).mappedBufferFmt;
            (*p).outputBitstream = self.outs[out];
            (*p).pictureStruct = NV_ENC_PIC_STRUCT::NV_ENC_PIC_STRUCT_FRAME;
            (*p).inputTimeStamp = ts;
            if key {
                (*p).encodePicFlags = NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_FORCEIDR as u32
                    | NV_ENC_PIC_FLAGS::NV_ENC_PIC_FLAG_OUTPUT_SPSPPS as u32;
            }
        }
        call!(self, nvEncEncodePicture(self.enc, pic.p()))?;
        Ok(mapped)
    }

    /// Waits for slot `out` and hands its bitstream to `take`, in one or more
    /// pieces. The last one comes with a true, once the frame is complete.
    pub fn finish(&self, out: usize, mapped: Mapped, mut take: impl FnMut(&[u8], bool)) -> Result<()> {
        let (mut taken, mut slices, started) = (0, 0, std::time::Instant::now());
        loop {
            // Sleeps between questions, or a processor core would be busy with
            // them. The end is waited for, as it must not be slept through.
            let wait = slices + 2 >= self.slices || started.elapsed().as_millis() > 50;
            let mut l = Raw::<NV_ENC_LOCK_BITSTREAM>::new();
            let mut offsets = [0u32; SLICES * 2];
            unsafe {
                (*l.p()).version = NV_ENC_LOCK_BITSTREAM_VER;
                (*l.p()).outputBitstream = self.outs[out];
                (*l.p()).sliceOffsets = offsets.as_mut_ptr();
                (*l.p()).set_doNotWait(!wait as u32);
            }
            let r = call!(self, nvEncLockBitstream(self.enc, l.p()));
            if wait {
                r?;
            } else if r.is_err() {
                std::thread::sleep(PART_WAIT);
                continue;
            }
            let (data, done) = unsafe {
                let l = l.p();
                slices = (*l).numSlices as usize;
                // 2: the whole frame is there.
                let done = wait || (*l).hwEncodeStatus == 2;
                (std::slice::from_raw_parts((*l).bitstreamBufferPtr as *const u8, (*l).bitstreamSizeInBytes as usize), done)
            };
            if done || data.len() > taken {
                take(&data[taken.min(data.len())..], done);
                taken = data.len();
            }
            call!(self, nvEncUnlockBitstream(self.enc, self.outs[out]))?;
            if done {
                break;
            }
            if slices + 2 < self.slices {
                std::thread::sleep(PART_WAIT);
            }
        }
        call!(self, nvEncUnmapInputResource(self.enc, mapped.0))
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        if self.enc.is_null() {
            return;
        }
        unsafe {
            if let Some(f) = self.f.nvEncUnregisterResource {
                self.regs.iter().for_each(|r| {
                    f(self.enc, *r);
                });
            }
            if let Some(f) = self.f.nvEncDestroyBitstreamBuffer {
                self.outs.iter().for_each(|o| {
                    f(self.enc, *o);
                });
            }
            if let Some(f) = self.f.nvEncDestroyEncoder {
                f(self.enc);
            }
        }
    }
}
