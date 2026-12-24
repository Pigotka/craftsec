//! NVENC API 12.1 bindings (driver 531 or newer), taken from the
//! `nvidia-video-codec-sdk` 0.4.0 crate (MIT, see LICENSE file here).
//! The DLL is loaded at run time, so nothing is linked.
#![allow(warnings)]
#![allow(clippy::all)]
mod guid;
mod version;
#[rustfmt::skip]
mod windows_sys;
pub use windows_sys::nvEncodeAPI::*;
