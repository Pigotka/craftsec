//! The few parts of AMD's Advanced Media Framework (AMF) that we need, written
//! after its public headers, version 1.5.3 (MIT, see LICENSE-amf). The library
//! itself comes with the graphics driver.
//!
//! Its objects are like COM objects: a pointer to a table of functions. The
//! numbers below are places in those tables, on Windows.

use anyhow::{anyhow, Context as _, Result};
use std::ffi::c_void;
use std::mem::transmute_copy;
use std::ptr::null_mut;
use windows::core::{s, w, PCWSTR};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

type Ptr = *mut c_void;
/// AMF_RESULT.
pub type Code = i32;
pub const OK: Code = 0;
const NOT_FOUND: Code = 11;
const REPEAT: Code = 24;
pub const INPUT_FULL: Code = 25;
const NEED_MORE_INPUT: Code = 44;

const DX11_0: i32 = 110;
const NV12: i32 = 1;

fn name_of(c: Code) -> &'static str {
    match c {
        1 => "failed",
        4 => "invalid argument",
        5 => "value out of range",
        6 => "out of memory",
        10 => "not supported",
        NOT_FOUND => "not found",
        17 => "no device",
        18 => "Direct3D failed",
        INPUT_FULL => "queue full",
        29 => "resolution not supported",
        30 => "codec not supported",
        36 => "this card has no such encoder",
        _ => "error",
    }
}

pub fn check(c: Code, what: &str) -> Result<()> {
    if c == OK { Ok(()) } else { Err(anyhow!("{what}: AMF {} ({c})", name_of(c))) }
}

/// AMFVariantStruct. It is larger than 16 bytes, so C passes it by address, and
/// so does Rust.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Value {
    kind: i32,
    data: [u64; 2],
}

impl Value {
    pub const NONE: Value = Value { kind: 0, data: [0; 2] };
    pub fn flag(b: bool) -> Value {
        Value { kind: 1, data: [b as u64, 0] }
    }
    pub fn int(v: i64) -> Value {
        Value { kind: 2, data: [v as u64, 0] }
    }
    /// So many in a second.
    pub fn rate(v: u32) -> Value {
        Value { kind: 7, data: [v as u64 | 1 << 32, 0] }
    }
    pub fn as_int(&self) -> Option<i64> {
        (self.kind == 2).then_some(self.data[0] as i64)
    }
}

/// The function at place `n` in the table of `o`.
unsafe fn at<F: Copy>(o: Ptr, n: usize) -> F {
    let table = *(o as *const *const *const c_void);
    transmute_copy(&*table.add(n))
}

/// One counted reference to an object that has properties.
pub struct Obj(Ptr);
// The encoder component may be used from several threads; the others stay with
// the one that made them.
unsafe impl Send for Obj {}
unsafe impl Sync for Obj {}

impl Obj {
    fn new(p: Ptr, what: &str) -> Result<Obj> {
        if p.is_null() { Err(anyhow!("{what}: AMF gave nothing")) } else { Ok(Obj(p)) }
    }

    pub fn set(&self, name: PCWSTR, v: Value) -> Code {
        unsafe { at::<unsafe extern "system" fn(Ptr, PCWSTR, Value) -> Code>(self.0, 3)(self.0, name, v) }
    }

    pub fn get(&self, name: PCWSTR) -> Option<Value> {
        let mut v = Value::NONE;
        let r = unsafe { at::<unsafe extern "system" fn(Ptr, PCWSTR, *mut Value) -> Code>(self.0, 4)(self.0, name, &mut v) };
        (r == OK).then_some(v)
    }
}

impl Drop for Obj {
    fn drop(&mut self) {
        unsafe { at::<unsafe extern "system" fn(Ptr) -> i32>(self.0, 1)(self.0) };
    }
}

/// Lives as long as the library, which is never unloaded.
#[derive(Clone, Copy)]
pub struct Factory(Ptr);

impl Factory {
    pub fn load() -> Result<Factory> {
        type Version = unsafe extern "C" fn(*mut u64) -> Code;
        type Init = unsafe extern "C" fn(u64, *mut Ptr) -> Code;
        unsafe {
            let dll = LoadLibraryExW(w!("amfrt64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
                .context("the AMD driver has no video encoder library (amfrt64.dll); install the full driver from AMD")?;
            let version = GetProcAddress(dll, s!("AMFQueryVersion")).context("AMFQueryVersion is missing")?;
            let init = GetProcAddress(dll, s!("AMFInit")).context("AMFInit is missing")?;
            let (version, init): (Version, Init) = (std::mem::transmute(version), std::mem::transmute(init));
            let (mut v, mut p) = (0, null_mut());
            check(version(&mut v), "AMFQueryVersion")?;
            check(init(v, &mut p), "AMFInit")?;
            Factory::from_raw(p)
        }
    }

    pub fn from_raw(p: Ptr) -> Result<Factory> {
        anyhow::ensure!(!p.is_null(), "AMF gave no factory");
        Ok(Factory(p))
    }

    /// `device` is an ID3D11Device.
    pub fn context(&self, device: Ptr) -> Result<Context> {
        let mut p = null_mut();
        unsafe {
            check(at::<unsafe extern "system" fn(Ptr, *mut Ptr) -> Code>(self.0, 0)(self.0, &mut p), "CreateContext")?;
            let c = Context(Obj::new(p, "CreateContext")?);
            check(at::<unsafe extern "system" fn(Ptr, Ptr, i32) -> Code>(p, 18)(p, device, DX11_0), "InitDX11")?;
            Ok(c)
        }
    }

    pub fn component(&self, c: &Context, id: PCWSTR) -> Result<Component> {
        let mut p = null_mut();
        type F = unsafe extern "system" fn(Ptr, Ptr, PCWSTR, *mut Ptr) -> Code;
        check(unsafe { at::<F>(self.0, 1)(self.0, c.0 .0, id, &mut p) }, "CreateComponent")?;
        Ok(Component(Obj::new(p, "CreateComponent")?))
    }
}

pub struct Context(Obj);

impl Context {
    /// Wraps an ID3D11Texture2D, without a copy.
    pub fn surface(&self, texture: Ptr) -> Result<Surface> {
        let mut p = null_mut();
        type F = unsafe extern "system" fn(Ptr, Ptr, *mut Ptr, Ptr) -> Code;
        let r = unsafe { at::<F>(self.0 .0, 49)(self.0 .0, texture, &mut p, null_mut()) };
        check(r, "CreateSurfaceFromDX11Native")?;
        Ok(Surface(Obj::new(p, "CreateSurfaceFromDX11Native")?))
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        unsafe { at::<unsafe extern "system" fn(Ptr) -> Code>(self.0 .0, 13)(self.0 .0) };
    }
}

pub struct Surface(pub Obj);

impl Surface {
    pub fn set_time(&self, t: i64) {
        unsafe { at::<unsafe extern "system" fn(Ptr, i64)>(self.0 .0, 19)(self.0 .0, t) }
    }
}

pub struct Component(pub Obj);

impl Component {
    pub fn init(&self, w: u32, h: u32) -> Code {
        unsafe { at::<unsafe extern "system" fn(Ptr, i32, i32, i32) -> Code>(self.0 .0, 17)(self.0 .0, NV12, w as i32, h as i32) }
    }

    /// Hands a picture over. INPUT_FULL means: again, once another is finished.
    pub fn submit(&self, s: &Surface) -> Code {
        match unsafe { at::<unsafe extern "system" fn(Ptr, Ptr) -> Code>(self.0 .0, 22)(self.0 .0, s.0 .0) } {
            NEED_MORE_INPUT => OK,
            r => r,
        }
    }

    /// The next finished frame, if there is one yet.
    pub fn finished(&self) -> Result<Option<Buffer>> {
        let mut p = null_mut();
        let r = unsafe { at::<unsafe extern "system" fn(Ptr, *mut Ptr) -> Code>(self.0 .0, 23)(self.0 .0, &mut p) };
        if p.is_null() {
            return if r == REPEAT || r == OK { Ok(None) } else { check(r, "QueryOutput").map(|_| None) };
        }
        let data = Obj(p);
        check(r, "QueryOutput")?;
        // AMFBuffer.
        let id = windows::core::GUID::from_u128(0xb04b7248_b6f0_4321_b691_baa4740f9fcb);
        let mut b = null_mut();
        type F = unsafe extern "system" fn(Ptr, *const windows::core::GUID, *mut Ptr) -> Code;
        check(unsafe { at::<F>(data.0, 2)(data.0, &id, &mut b) }, "QueryInterface")?;
        Ok(Some(Buffer(Obj::new(b, "QueryInterface")?)))
    }

    /// What the card can do.
    pub fn abilities(&self) -> Option<Obj> {
        let mut p = null_mut();
        let r = unsafe { at::<unsafe extern "system" fn(Ptr, *mut Ptr) -> Code>(self.0 .0, 26)(self.0 .0, &mut p) };
        (r == OK && !p.is_null()).then(|| Obj(p))
    }
}

impl Drop for Component {
    fn drop(&mut self) {
        unsafe { at::<unsafe extern "system" fn(Ptr) -> Code>(self.0 .0, 19)(self.0 .0) };
    }
}

pub struct Buffer(Obj);

impl Buffer {
    pub fn bytes(&self) -> &[u8] {
        let o = self.0 .0;
        unsafe {
            let n = at::<unsafe extern "system" fn(Ptr) -> usize>(o, 24)(o);
            let p = at::<unsafe extern "system" fn(Ptr) -> *const u8>(o, 25)(o);
            if p.is_null() { &[] } else { std::slice::from_raw_parts(p, n) }
        }
    }
}
