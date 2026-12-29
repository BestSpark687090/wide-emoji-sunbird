//! Loads the built library as Sunbird does, into a host whose `paint_image` is
//! a stand-in, with Sunbird's own inline hook. What it cannot cover is
//! locating the real function in Discord's binary.
use std::{ffi::{CString, c_void}, hint::black_box, ptr::NonNull, sync::{Mutex, atomic::AtomicPtr, mpsc}, time::Duration};
use phoenix_hook::{Hook as _, Inline};

type Bounds = [f32; 4];
type Reply = unsafe extern "C" fn(*mut c_void, *const u8, usize);
static HOOKS: Mutex<Vec<Inline>> = Mutex::new(Vec::new());
static LOGS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static READY: Mutex<Option<mpsc::Sender<()>>> = Mutex::new(None);

// As `paint_image`: (window, &shown, &all, &corners, image, frame, gray, extra), the
// last two on the stack, and a float.
#[inline(never)]
unsafe extern "C" fn paint(w: usize, shown: *const Bounds, all: *const Bounds, corners: *const Bounds, image: usize, frame: usize, gray: usize, extra: usize, f: f64) -> usize {
    black_box(w);
    unsafe {
        LOGS.lock().unwrap().push(format!("paint {:?} {:?} {:?} {image} {frame} {gray} {extra} {f}", *shown, *all, *corners));
    }
    77
}

unsafe extern "C" fn log(_: usize, level: u32, p: *const u8, n: usize) {
    let text = String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(p, n) }).into_owned();
    println!("[{level}] {text}");
    if (text.starts_with("ready") || level == 0) && let Some(tx) = &*READY.lock().unwrap() { tx.send(()).unwrap(); }
}
unsafe extern "C" fn hook(_: usize, t: *mut c_void, d: *mut c_void, o: *mut *mut c_void) -> i32 {
    match unsafe { Inline::attach_into(NonNull::new(t).unwrap(), NonNull::new(d).unwrap(), &*o.cast::<AtomicPtr<c_void>>()) } {
        Ok(h) => { HOOKS.lock().unwrap().push(h); 0 }
        Err(e) => { println!("{e}"); -1 }
    }
}
unsafe extern "C" fn cached(_: usize, _: *const u8, _: usize, reply: Reply, slot: *mut c_void) -> i32 {
    let json = format!(r#"{{"paint":{},"bounds":[1,2],"ids":{{"data":16,"capacity":8,"inline":2,"entry":40}},"names":[[3,8],[5,8]]}}"#, paint as *const () as usize);
    unsafe { reply(slot, json.as_ptr(), json.len()) };
    0
}
unsafe extern "C" fn unused() -> i32 { panic!("not for this test") }

#[repr(C)]
struct Api { version: u32, context: usize, f: [*const (); 9] }

fn entry(tag: u8, name: &[u8]) -> Vec<u8> {
    let mut e = vec![0u8; 40];
    e[0] = tag;
    if name.len() < 24 { e[8] = name.len() as u8; e[9..9 + name.len()].copy_from_slice(name); }
    else {
        let mut arc = vec![1u64, 1];
        arc.resize(2 + name.len().div_ceil(8), 0);
        let arc = arc.leak();
        unsafe { std::ptr::copy_nonoverlapping(name.as_ptr(), arc.as_mut_ptr().add(2).cast(), name.len()) };
        e[8] = 0x19;
        e[16..24].copy_from_slice(&(arc.as_ptr() as usize).to_ne_bytes());
        e[24..32].copy_from_slice(&name.len().to_ne_bytes());
    }
    e
}
fn static_entry(name: &'static str) -> Vec<u8> {
    let mut e = vec![0u8; 40];
    e[0] = 3; e[8] = 0x18;
    e[16..24].copy_from_slice(&(name.as_ptr() as usize).to_ne_bytes());
    e[24..32].copy_from_slice(&name.len().to_ne_bytes());
    e
}
/// A `Window` with its ID stack spilled to the heap, or inline for two or fewer.
fn window(entries: &[Vec<u8>]) -> usize {
    let bytes = entries.concat();
    let mut w = vec![0u64; 32];
    let base = w.as_mut_ptr().cast::<u8>();
    unsafe {
        if entries.len() > 2 {
            base.add(8).cast::<usize>().write(entries.len() + 5);
            base.add(16).cast::<[usize; 2]>().write([bytes.leak().as_ptr() as usize, entries.len()]);
        } else {
            base.add(8).cast::<usize>().write(entries.len());
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), base.add(16), bytes.len());
        }
    }
    w.leak().as_ptr() as usize
}
fn draw(window: usize, b: Bounds) -> String {
    let (shown, all, corners) = (b, b, [1.0f32; 4]);
    let p: unsafe extern "C" fn(usize, *const Bounds, *const Bounds, *const Bounds, usize, usize, usize, usize, f64) -> usize = black_box(paint);
    assert_eq!(unsafe { p(window, &shown, &all, &corners, 11, 22, 33, 44, 5.5) }, 77);
    assert_eq!((shown, all), (b, b), "Discord's own bounds stay");
    LOGS.lock().unwrap().pop().unwrap()
}
fn want(b: Bounds) -> String { format!("paint {b:?} {b:?} [1.0, 1.0, 1.0, 1.0] 11 22 33 44 5.5") }

#[test]
fn stretches_only_jumbo_emoji() {
    let path = std::env::var("WIDE_EMOJI_SO").expect("WIDE_EMOJI_SO is the built library");
    let lib = unsafe { libc::dlopen(CString::new(path).unwrap().as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    assert!(!lib.is_null());
    let sym = |n: &str| { let p = unsafe { libc::dlsym(lib, CString::new(n).unwrap().as_ptr()) }; assert!(!p.is_null(), "{n}"); p };
    let init: unsafe extern "C" fn(*const Api) -> i32 = unsafe { std::mem::transmute(sym("sunbird_native_init")) };
    let unload: unsafe extern "C" fn() = unsafe { std::mem::transmute(sym("sunbird_native_unload")) };
    let configure: unsafe extern "C" fn(*const u8, usize, *const (), *mut c_void) = unsafe { std::mem::transmute(sym("configure")) };
    let set = |s: &str| unsafe { configure(s.as_ptr(), s.len(), unused as *const (), std::ptr::null_mut()) };
    let u = unused as *const ();
    let api = Api { version: 1, context: 7, f: [log as *const (), hook as *const (), u, u, u, u, u, cached as *const (), u] };
    let (tx, rx) = mpsc::channel();
    *READY.lock().unwrap() = Some(tx);
    assert_eq!(unsafe { init(&Api { version: 2, ..Api { version: 1, context: 7, f: api.f } }) }, 1);
    assert_eq!(unsafe { init(&api) }, 0);
    drop(api);
    rx.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(HOOKS.lock().unwrap().len(), 1);

    let tree = b"emoji-tree-227633267519-1587275105359368276-0-0";
    let other = { let mut e = entry(3, b"x"); e[0] = 9; e };
    let emoji = window(&[static_entry("page-language"), entry(3, b"root"), other.clone(), entry(5, b"message-content-1587275105359368276"), entry(3, tree), entry(3, b"image")]);
    let avatar = window(&[static_entry("page-language"), other, entry(3, b"message-content-1587275105359368276"), entry(3, b"image")]);
    let inline_stack = window(&[entry(5, b"emoji-tree"), entry(3, b"image")]);
    let jumbo = [172.0, 10.0, 48.0, 48.0];
    set("4 36 center");
    assert_eq!(draw(emoji, jumbo), want([100.0, 10.0, 192.0, 48.0]));
    assert_eq!(draw(inline_stack, jumbo), want([100.0, 10.0, 192.0, 48.0]));
    assert_eq!(draw(emoji, [172.0, 10.0, 22.0, 22.0]), want([172.0, 10.0, 22.0, 22.0]), "inline emoji");
    assert_eq!(draw(avatar, jumbo), want(jumbo), "not an emoji");
    assert_eq!(draw(window(&[]), jumbo), want(jumbo));
    set("2 36 left");
    assert_eq!(draw(emoji, jumbo), want([172.0, 10.0, 96.0, 48.0]));
    unsafe { unload() };
    assert_eq!(draw(emoji, jumbo), want(jumbo), "off");
    // A reload: the hook comes off, then `init` runs again on the same image.
    for hook in HOOKS.lock().unwrap().drain(..) { unsafe { hook.detach() }.unwrap(); }
    assert_eq!(draw(emoji, jumbo), want(jumbo), "unhooked");
    let api = Api { version: 1, context: 8, f: [log as *const (), hook as *const (), u, u, u, u, u, cached as *const (), u] };
    assert_eq!(unsafe { init(&api) }, 0);
    rx.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(draw(emoji, jumbo), want([172.0, 10.0, 96.0, 48.0]), "on again");
    assert_eq!(HOOKS.lock().unwrap().len(), 1);
    assert!(!LOGS.lock().unwrap().iter().any(|l| l.contains("not stretching")));
}
