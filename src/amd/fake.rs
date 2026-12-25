//! An imitation of AMD's library, for tests on PCs without an AMD card. It
//! checks how it is used, and stops the test if a function is called that it
//! does not have. The places in the tables are written out once more here.

use super::amf::{Code, Value};
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::ptr::null;
use std::sync::atomic::{AtomicI32, AtomicU32, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex};
use windows::core::{GUID, PCWSTR};

type Ptr = *mut c_void;
type Table = [*const c_void; 64];

/// Turns a picture (an ID3D11Texture2D) into a frame. Gets a true for key frames.
pub type Work = Box<dyn FnMut(Ptr, bool, &HashMap<String, Value>) -> Vec<u8> + Send>;

pub struct World {
    /// Objects that were not given back yet.
    pub alive: AtomicUsize,
    /// How the encoder was set up, and everything that happened, in order.
    pub props: Mutex<HashMap<String, Value>>,
    pub log: Mutex<Vec<String>>,
    /// Properties this "driver" does not know.
    pub unknown: Mutex<Vec<&'static str>>,
    /// SubmitInput is refused so many times.
    pub full: AtomicU32,
    /// QueryOutput says "not yet" so many times for each frame.
    pub slow: AtomicU32,
    waited: AtomicU32,
    pub max_bits: Mutex<Option<i64>>,
    queue: Mutex<VecDeque<Vec<u8>>>,
    /// Makes the encoder for a device, width and height.
    #[allow(clippy::type_complexity)]
    pub start: Box<dyn Fn(Ptr, u32, u32) -> Work + Send + Sync>,
    work: Mutex<Option<Work>>,
    device: Mutex<usize>,
}

impl World {
    pub fn new(start: Box<dyn Fn(Ptr, u32, u32) -> Work + Send + Sync>) -> Arc<World> {
        Arc::new(World {
            alive: AtomicUsize::new(0),
            props: Default::default(),
            log: Default::default(),
            unknown: Default::default(),
            full: AtomicU32::new(0),
            slow: AtomicU32::new(2),
            waited: AtomicU32::new(0),
            max_bits: Mutex::new(None),
            queue: Default::default(),
            start,
            work: Mutex::new(None),
            device: Mutex::new(0),
        })
    }

    /// Stays in memory for good, like the real one.
    pub fn factory(self: &Arc<World>) -> Ptr {
        make(self, &table(&[(0, create_context as _), (1, create_component as _)]), Kind::Factory)
    }

    fn say(&self, s: impl Into<String>) {
        self.log.lock().unwrap().push(s.into());
    }
}

enum Kind {
    Factory,
    Context,
    Encoder,
    Caps,
    Surface { texture: usize, time: i64, props: HashMap<String, Value> },
    Buffer(Vec<u8>),
}

#[repr(C)]
struct Thing {
    table: *const Table,
    refs: AtomicI32,
    world: Arc<World>,
    kind: Kind,
}

extern "system" fn missing() {
    eprintln!("AMF: a function was called that the test does not expect");
    std::process::abort();
}

fn table(have: &[(usize, *const c_void)]) -> Table {
    let mut t = [missing as *const c_void; 64];
    for (n, f) in have {
        t[*n] = *f;
    }
    t
}

fn make(world: &Arc<World>, t: &Table, kind: Kind) -> Ptr {
    world.alive.fetch_add(1, SeqCst);
    let table = Box::into_raw(Box::new(*t));
    Box::into_raw(Box::new(Thing { table, refs: AtomicI32::new(1), world: world.clone(), kind })) as Ptr
}

unsafe fn of<'a>(p: Ptr) -> &'a mut Thing {
    &mut *(p as *mut Thing)
}

fn counted(more: &[(usize, *const c_void)]) -> Table {
    let mut all = vec![(0, acquire as *const c_void), (1, release as _), (3, set as _), (4, get as _)];
    all.extend(more);
    table(&all)
}

unsafe extern "system" fn acquire(p: Ptr) -> i32 {
    of(p).refs.fetch_add(1, SeqCst) + 1
}

unsafe extern "system" fn release(p: Ptr) -> i32 {
    let left = of(p).refs.fetch_sub(1, SeqCst) - 1;
    assert!(left >= 0);
    if left == 0 {
        let t = Box::from_raw(p as *mut Thing);
        t.world.alive.fetch_sub(1, SeqCst);
        drop(Box::from_raw(t.table as *mut Table));
    }
    left
}

unsafe extern "system" fn set(p: Ptr, name: PCWSTR, v: Value) -> Code {
    let (t, name) = (of(p), name.to_string().unwrap());
    if t.world.unknown.lock().unwrap().contains(&name.as_str()) {
        return 11;
    }
    match &mut t.kind {
        Kind::Surface { props, .. } => {
            props.insert(name, v);
        }
        Kind::Encoder => {
            t.world.say(format!("set {name}"));
            t.world.props.lock().unwrap().insert(name, v);
        }
        _ => return 10,
    }
    0
}

unsafe extern "system" fn get(p: Ptr, name: PCWSTR, v: *mut Value) -> Code {
    let (t, name) = (of(p), name.to_string().unwrap());
    let found = match &t.kind {
        Kind::Caps if name == "HevcMaxBitrate" => t.world.max_bits.lock().unwrap().map(Value::int),
        Kind::Encoder => t.world.props.lock().unwrap().get(&name).copied(),
        _ => None,
    };
    found.map_or(11, |f| {
        *v = f;
        0
    })
}

unsafe extern "system" fn create_context(p: Ptr, out: *mut Ptr) -> Code {
    *out = make(&of(p).world, &counted(&[(13, end_context as _), (18, init_dx11 as _), (49, surface as _)]), Kind::Context);
    0
}

unsafe extern "system" fn end_context(p: Ptr) -> Code {
    of(p).world.say("context ends");
    0
}

unsafe extern "system" fn init_dx11(p: Ptr, device: Ptr, version: i32) -> Code {
    assert!(!device.is_null() && version == 110);
    *of(p).world.device.lock().unwrap() = device as usize;
    0
}

unsafe extern "system" fn surface(p: Ptr, texture: Ptr, out: *mut Ptr, observer: Ptr) -> Code {
    assert!(!texture.is_null() && observer.is_null());
    let kind = Kind::Surface { texture: texture as usize, time: 0, props: HashMap::new() };
    *out = make(&of(p).world, &counted(&[(19, set_pts as _)]), kind);
    0
}

unsafe extern "system" fn set_pts(p: Ptr, t: i64) {
    if let Kind::Surface { time, .. } = &mut of(p).kind {
        *time = t;
    }
}

unsafe extern "system" fn create_component(p: Ptr, context: Ptr, id: PCWSTR, out: *mut Ptr) -> Code {
    assert!(matches!(of(context).kind, Kind::Context));
    if id.to_string().unwrap() != "AMFVideoEncoderHW_HEVC" {
        return 11;
    }
    let t = counted(&[(17, init as _), (19, end_encoder as _), (22, submit as _), (23, query as _), (26, caps as _)]);
    *out = make(&of(p).world, &t, Kind::Encoder);
    0
}

unsafe extern "system" fn init(p: Ptr, format: i32, w: i32, h: i32) -> Code {
    assert_eq!(format, 1);
    let world = &of(p).world;
    if w > 4096 {
        return 29;
    }
    world.say(format!("start {w}x{h}"));
    let work = (world.start)(*world.device.lock().unwrap() as Ptr, w as u32, h as u32);
    *world.work.lock().unwrap() = Some(work);
    0
}

unsafe extern "system" fn end_encoder(p: Ptr) -> Code {
    let world = &of(p).world;
    world.say("encoder ends");
    *world.work.lock().unwrap() = None;
    0
}

unsafe extern "system" fn caps(p: Ptr, out: *mut Ptr) -> Code {
    *out = make(&of(p).world, &counted(&[]), Kind::Caps);
    0
}

unsafe extern "system" fn submit(p: Ptr, picture: Ptr) -> Code {
    let world = &of(p).world;
    if world.full.try_update(SeqCst, SeqCst, |n| n.checked_sub(1)).is_ok() {
        return 25;
    }
    let Kind::Surface { texture, time, props } = &of(picture).kind else { return 28 };
    let key = props.get("HevcForcePictureType") == Some(&Value::int(2));
    assert_eq!(key, props.get("HevcInsertHeader") == Some(&Value::flag(true)));
    world.say(format!("{} {time}", if key { "key" } else { "frame" }));
    let settings = world.props.lock().unwrap().clone();
    let data = world.work.lock().unwrap().as_mut().unwrap()(*texture as Ptr, key, &settings);
    world.queue.lock().unwrap().push_back(data);
    0
}

unsafe extern "system" fn query(p: Ptr, out: *mut Ptr) -> Code {
    let world = &of(p).world;
    *out = null::<c_void>() as Ptr;
    if world.queue.lock().unwrap().is_empty() || world.waited.fetch_add(1, SeqCst) < world.slow.load(SeqCst) {
        // Both mean "not yet".
        return if world.waited.load(SeqCst) % 2 == 0 { 24 } else { 0 };
    }
    world.waited.store(0, SeqCst);
    let data = world.queue.lock().unwrap().pop_front().unwrap();
    *out = make(world, &counted(&[(2, cast as _), (24, size as _), (25, native as _)]), Kind::Buffer(data));
    0
}

unsafe extern "system" fn cast(p: Ptr, id: *const GUID, out: *mut Ptr) -> Code {
    let want = [0x48, 0x72, 0x4b, 0xb0, 0xf0, 0xb6, 0x21, 0x43, 0xb6, 0x91, 0xba, 0xa4, 0x74, 0x0f, 0x9f, 0xcb];
    if *(id as *const [u8; 16]) != want {
        return 8;
    }
    acquire(p);
    *out = p;
    0
}

unsafe extern "system" fn size(p: Ptr) -> usize {
    if let Kind::Buffer(b) = &of(p).kind { b.len() } else { 0 }
}

unsafe extern "system" fn native(p: Ptr) -> *const u8 {
    if let Kind::Buffer(b) = &of(p).kind { b.as_ptr() } else { null() }
}
