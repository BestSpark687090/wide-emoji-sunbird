//! Stretches jumbo emoji in Discord Phoenix, as CSS's `object-fit: fill` in a
//! wider box would. A native library for Sunbird's `phoenix.native`, x86-64
//! Linux only.
//!
//! It hooks GPUI's `Window::paint_image`. While Discord paints, the window
//! holds the stack of element IDs down to what is being painted, so a picture
//! under an `emoji-tree-…` ID is an emoji in a message. Its bounds are swapped
//! for wider copies; nothing of Discord's own is written.

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
compile_error!("wide-emoji is for x86-64 Linux");

use std::{
    borrow::Cow,
    cell::Cell,
    ffi::c_void,
    fs::File,
    os::unix::fs::FileExt as _,
    panic::catch_unwind,
    slice,
    sync::{
        OnceLock,
        atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, Ordering},
    },
};

use phoenix_hook::image::Image;
use phoenix_sigs::{
    index::{Index, Isa, Parts},
    locate::{
        elements::{IdStack, element_layout},
        paint::{paints, picture},
    },
};

type Bounds = [f32; 4];
type Reply = unsafe extern "C" fn(*mut c_void, *const u8, usize);

/// The start of Sunbird's `SunbirdApi`, version 1 (`crates/runtime/src/native.rs`).
#[derive(Clone, Copy)]
#[repr(C)]
pub struct Api {
    version: u32,
    context: usize,
    log: unsafe extern "C" fn(usize, u32, *const u8, usize),
    hook: unsafe extern "C" fn(usize, *mut c_void, *mut c_void, *mut *mut c_void) -> i32,
    unhook: unsafe extern "C" fn(usize, *mut c_void) -> i32,
    query: unsafe extern "C" fn(usize, *const u8, usize, Reply, *mut c_void) -> i32,
    observe_draw: unsafe extern "C" fn(usize, Option<unsafe extern "C" fn(usize, i32)>) -> i32,
    redraw: unsafe extern "C" fn(usize),
    index: unsafe extern "C" fn(usize) -> *const c_void,
    cached: unsafe extern "C" fn(usize, *const u8, usize, Reply, *mut c_void) -> i32,
    cache: unsafe extern "C" fn(usize, *const u8, usize, *const u8, usize) -> i32,
}

const ERROR: u32 = 0;
const INFO: u32 = 2;

impl Api {
    fn log(&self, level: u32, text: &str) {
        // SAFETY: Sunbird's own function, and `text` outlives the call.
        unsafe { (self.log)(self.context, level, text.as_ptr(), text.len()) };
    }
}

/// Where this build of Discord keeps what the hook needs.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Located {
    /// `paint_image(window, ..)`.
    paint: usize,
    /// Its arguments that point to what shows of the picture, and all of it.
    bounds: [usize; 2],
    ids: IdStack,
    /// The tags of `ElementId`s with a name, and where the name is.
    names: [(u8, usize); 2],
}

struct Ready {
    at: Located,
    /// `[start, end)` of Discord's segments, where a static name lies.
    segments: Vec<(usize, usize)>,
}

static READY: OnceLock<Ready> = OnceLock::new();
static ORIGINAL: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static LOGGER: OnceLock<AtomicPtr<Api>> = OnceLock::new();
static ON: AtomicBool = AtomicBool::new(false);
/// Which one-time messages were logged: 1 a stretch, 2 an emoji left alone.
static SAID: AtomicU8 = AtomicU8::new(0);

/// How many times as wide as high an emoji gets, an `f32`'s bits.
static RATIO: AtomicU32 = AtomicU32::new(4.0_f32.to_bits());
/// Emoji lower than this many pixels are left alone, an `f32`'s bits.
static LEAST: AtomicU32 = AtomicU32::new(36.0_f32.to_bits());
/// 1 when an emoji keeps its left edge, 0 when it keeps its middle.
static LEFT: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// What `paint_image` reads in place of its own bounds.
    static COPIES: Cell<[Bounds; 2]> = const { Cell::new([[0.0; 4]; 2]) };
}

fn say(level: u32, text: &str) {
    if let Some(api) = LOGGER.get().map(|api| api.load(Ordering::Acquire)).filter(|api| !api.is_null()) {
        // SAFETY: leaked by `sunbird_native_init`.
        unsafe { &*api }.log(level, text);
    }
}

fn say_once(bit: u8, text: impl FnOnce() -> String) {
    if SAID.fetch_or(bit, Ordering::Relaxed) & bit == 0 {
        say(INFO, &text());
    }
}

/// Runs once Sunbird loaded the library. Locating takes seconds the first time
/// on a Discord build, so it has a thread of its own.
///
/// # Safety
/// `api` is Sunbird's `SunbirdApi`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sunbird_native_init(api: *const Api) -> i32 {
    // SAFETY: every version starts with its number.
    if api.is_null() || unsafe { (*api).version } != 1 {
        return 1;
    }
    // SAFETY: version 1 starts with these fields. Leaked, since the hook may
    // still log while the plugin unloads.
    let api: &'static Api = Box::leak(Box::new(unsafe { *api }));
    let kept = std::ptr::from_ref(api).cast_mut();
    LOGGER.get_or_init(AtomicPtr::default).store(kept, Ordering::Release);
    SAID.store(0, Ordering::Relaxed);
    ON.store(true, Ordering::Release);
    std::thread::spawn(move || {
        let done = catch_unwind(|| start(api)).unwrap_or_else(|_| Err("starting panicked".to_owned()));
        match done {
            Ok(()) => api.log(INFO, "ready: emoji are stretched as Discord next draws them"),
            Err(err) => api.log(ERROR, &format!("not stretching emoji: {err}")),
        }
    });
    0
}

/// Sunbird takes the hook out after this.
#[unsafe(no_mangle)]
pub extern "C" fn sunbird_native_unload() {
    ON.store(false, Ordering::Release);
}

/// `phoenix.native.call(id, "configure", "<ratio> <least height> <center|left>")`.
///
/// # Safety
/// `arg` holds `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn configure(arg: *const u8, len: usize, _: Reply, _: *mut c_void) {
    if arg.is_null() {
        return;
    }
    // SAFETY: the caller's.
    let text = String::from_utf8_lossy(unsafe { slice::from_raw_parts(arg, len) });
    let mut words = text.split_whitespace();
    let mut number = |least: f32, most: f32| {
        let number = words.next()?.parse::<f32>().ok()?;
        number.is_finite().then(|| number.clamp(least, most).to_bits())
    };
    if let Some(ratio) = number(0.1, 20.0) {
        RATIO.store(ratio, Ordering::Relaxed);
    }
    if let Some(least) = number(0.0, 1000.0) {
        LEAST.store(least, Ordering::Relaxed);
    }
    LEFT.store(words.next() == Some("left"), Ordering::Relaxed);
}

fn start(api: &'static Api) -> Result<(), String> {
    if READY.get().is_none() {
        let ready = match recalled(api) {
            Some(ready) => ready,
            None => locate(api)?,
        };
        let _ = READY.set(ready);
    }
    let at = READY.get().ok_or("nothing located")?.at;
    // SAFETY: `paint` is `paint_image`, whose arguments the locators checked fit
    // `PaintFn`, and `ORIGINAL` lives for good.
    let hooked = unsafe {
        (api.hook)(
            api.context,
            std::ptr::with_exposed_provenance_mut(at.paint),
            painted as *mut c_void,
            ORIGINAL.as_ptr(),
        )
    };
    if hooked != 0 {
        return Err("Sunbird already hooks the image painter. Turn off theme rules ending in \
                    ::image and plugins that gray or magnify pictures, then reload this plugin"
            .to_owned());
    }
    Ok(())
}

const CACHE: &[u8] = b"wide-emoji";

/// What an earlier start located on this build of Discord.
fn recalled(api: &Api) -> Option<Ready> {
    unsafe extern "C" fn keep(slot: *mut c_void, bytes: *const u8, len: usize) {
        // SAFETY: `slot` is the `Vec` below, and `bytes` holds `len`.
        unsafe { (*slot.cast::<Vec<u8>>()).extend_from_slice(slice::from_raw_parts(bytes, len)) };
    }
    let mut json = Vec::new();
    // SAFETY: `keep` fits the slot it is given.
    let known = unsafe {
        (api.cached)(api.context, CACHE.as_ptr(), CACHE.len(), keep, (&raw mut json).cast())
    };
    let at = (known == 0).then(|| serde_json::from_slice::<Located>(&json).ok())??;
    // SAFETY: modules stay mapped while they are read.
    let images = unsafe { Image::loaded() };
    let image = images.iter().find(|image| image.is_code(at.paint))?;
    Some(Ready { at, segments: segments(image) })
}

fn locate(api: &Api) -> Result<Ready, String> {
    api.log(INFO, "reading this version of Discord, which takes a few seconds the first time");
    // SAFETY: Sunbird's index, null when it has none, valid for good.
    let parts = unsafe { (api.index)(api.context).cast::<Parts>().as_ref() };
    let parts: &'static Parts = parts.ok_or("Sunbird could not index Discord")?;
    // SAFETY: Discord's own image stays mapped.
    let images = unsafe { Image::loaded() };
    let mut image = images
        .into_iter()
        .find(|image| image.segments.iter().map(|segment| segment.addr).min() == Some(parts.base))
        .ok_or("the indexed image is not loaded")?;
    let live = segments(&image);
    unhook(&mut image)?;
    let image = &image;
    // SAFETY: `parts` is of this image, in this process, and never freed.
    let ix = unsafe { Index::from_parts(image, Isa::HOST, parts) }?;
    let paint = paints(&ix)?.image;
    // SAFETY: the start of a function in Discord's mapped code.
    let running = unsafe { slice::from_raw_parts(paint as *const u8, 5) };
    if image.read(paint, 5) != Some(running) {
        api.log(INFO, "something already hooks the image painter");
    }
    let layout = element_layout(&ix)?;
    let at = Located {
        paint,
        bounds: picture(&ix, paint)?.bounds,
        ids: layout.id_stack,
        names: layout.names,
    };
    if let Ok(json) = serde_json::to_vec(&at) {
        // SAFETY: both slices outlive the call.
        unsafe {
            (api.cache)(api.context, CACHE.as_ptr(), CACHE.len(), json.as_ptr(), json.len());
        }
    }
    Ok(Ready { at, segments: live })
}

/// Puts the code of the file on disk in place of the running code in `image`,
/// a copy. Sunbird's hooks overwrite the start of the functions they are on,
/// where the locators read how a function lays out its stack.
fn unhook(image: &mut Image<'_>) -> Result<(), String> {
    let maps = std::fs::read_to_string("/proc/self/maps").map_err(|err| format!("reading the memory map: {err}"))?;
    for segment in image.segments.iter_mut().filter(|segment| segment.executable) {
        let (start, end) = (segment.addr, segment.addr + segment.bytes.len());
        let mut code = segment.bytes.to_vec();
        for line in maps.lines() {
            let Some((from, to, offset, path)) = mapping(line) else {
                continue;
            };
            let (low, high) = (from.max(start), to.min(end));
            if low >= high {
                continue;
            }
            let file = File::open(path)
                .or_else(|_| File::open("/proc/self/exe"))
                .map_err(|err| format!("opening {path}: {err}"))?;
            file.read_exact_at(&mut code[low - start..high - start], offset + (low - from) as u64)
                .map_err(|err| format!("reading {path}: {err}"))?;
        }
        // Hooks are a few bytes each. More means this is not the file running.
        let changed = code.iter().zip(&*segment.bytes).filter(|(file, live)| file != live).count();
        if changed > 64 * 1024 {
            return Err(format!("{changed} bytes of Discord's code differ from its file"));
        }
        segment.bytes = Cow::Owned(code);
    }
    Ok(())
}

/// The start, end, file offset and path of a line of `/proc/self/maps` that
/// maps a file.
fn mapping(line: &str) -> Option<(usize, usize, u64, &str)> {
    let mut rest = line;
    let mut word = || {
        let (word, after) = rest.trim_start().split_once(' ')?;
        rest = after;
        Some(word)
    };
    let (from, to) = word()?.split_once('-')?;
    let (_, offset, _, _) = (word()?, word()?, word()?, word()?);
    let path = rest.trim_start();
    path.starts_with('/').then_some(())?;
    let hex = |text| usize::from_str_radix(text, 16).ok();
    Some((hex(from)?, hex(to)?, u64::from_str_radix(offset, 16).ok()?, path))
}

fn segments(image: &Image<'_>) -> Vec<(usize, usize)> {
    let span = |addr: usize, len: usize| (addr, addr + len);
    image.segments.iter().map(|segment| span(segment.addr, segment.bytes.len())).collect()
}

/// Eight integer and eight float arguments, so the original gets whatever it
/// takes. The locators refuse a build where it takes more.
type PaintFn = unsafe extern "C-unwind" fn(
    usize, usize, usize, usize, usize, usize, usize, usize,
    f64, f64, f64, f64, f64, f64, f64, f64,
) -> usize;

#[allow(clippy::too_many_arguments)]
unsafe extern "C-unwind" fn painted(
    x0: usize, x1: usize, x2: usize, x3: usize, x4: usize, x5: usize, x6: usize, x7: usize,
    d0: f64, d1: f64, d2: f64, d3: f64, d4: f64, d5: f64, d6: f64, d7: f64,
) -> usize {
    let mut x = [x0, x1, x2, x3, x4, x5, x6, x7];
    if ON.load(Ordering::Acquire) && let Some(ready) = READY.get() {
        // SAFETY: Discord's own call of `paint_image`.
        let changed = catch_unwind(|| unsafe { widen(ready, x) });
        match changed {
            Ok(Some(changed)) => x = changed,
            Ok(None) => {},
            Err(_) => ON.store(false, Ordering::Release),
        }
    }
    // SAFETY: written before the jump to this function was.
    let original = unsafe {
        std::mem::transmute::<*mut c_void, PaintFn>(ORIGINAL.load(Ordering::Acquire))
    };
    let [x0, x1, x2, x3, x4, x5, x6, x7] = x;
    // SAFETY: Discord's own arguments, the bounds aside.
    unsafe { original(x0, x1, x2, x3, x4, x5, x6, x7, d0, d1, d2, d3, d4, d5, d6, d7) }
}

/// The arguments with wider bounds, when they paint a jumbo emoji.
///
/// # Safety
/// `x` are the arguments of `paint_image`.
unsafe fn widen(ready: &Ready, mut x: [usize; 8]) -> Option<[usize; 8]> {
    let slots = ready.at.bounds;
    if x[0] == 0 || slots.iter().any(|&slot| x[slot] == 0) {
        return None;
    }
    // SAFETY: the window being painted.
    if !unsafe { in_emoji(ready, x[0] as *const u8) } {
        return None;
    }
    // SAFETY: the locator checked these are read as the four floats of a
    // `Bounds`.
    let bounds = slots.map(|slot| unsafe { (x[slot] as *const Bounds).read_unaligned() });
    let [_, _, width, height] = bounds[0];
    let least = f32::from_bits(LEAST.load(Ordering::Relaxed));
    if !(height >= least && width > 0.0 && height > 0.0) {
        say_once(2, || format!("an emoji {width}x{height} is under the minimum height, left alone"));
        return None;
    }
    let want = height * f32::from_bits(RATIO.load(Ordering::Relaxed));
    say_once(1, || format!("stretching an emoji from {width}x{height} to {want}x{height}"));
    let copies = COPIES.with(|cell| {
        cell.set(stretched(bounds, want, LEFT.load(Ordering::Relaxed)));
        cell.as_ptr().cast::<Bounds>()
    });
    for (copy, slot) in slots.into_iter().enumerate() {
        x[slot] = copies.wrapping_add(copy) as usize;
    }
    Some(x)
}

/// What shows of a picture and all of it, each `[left, top, width, height]`,
/// scaled sideways until what shows is `want` wide.
fn stretched(bounds: [Bounds; 2], want: f32, left: bool) -> [Bounds; 2] {
    let [at, _, width, _] = bounds[0];
    let fixed = if left { at } else { width.mul_add(0.5, at) };
    let scale = want / width;
    bounds.map(|[x, y, width, height]| [(x - fixed).mul_add(scale, fixed), y, width * scale, height])
}

/// Whether what `window` paints is under an emoji's ID.
///
/// # Safety
/// `window` is GPUI's live `Window`.
unsafe fn in_emoji(ready: &Ready, window: *const u8) -> bool {
    let at = &ready.at.ids;
    // SAFETY: the `SmallVec` of IDs, where the locator found it.
    let (data, len) = unsafe {
        let capacity = window.add(at.capacity).cast::<usize>().read_unaligned();
        if capacity > at.inline {
            let [data, len] = window.add(at.data).cast::<[usize; 2]>().read_unaligned();
            (data as *const u8, len)
        } else {
            (window.add(at.data), capacity)
        }
    };
    if data.is_null() || len > 256 {
        return false;
    }
    // SAFETY: `len` live entries of `entry` bytes.
    let entries = unsafe { slice::from_raw_parts(data, len * at.entry) };
    // The innermost entries first, where an emoji's ID is.
    entries
        .chunks_exact(at.entry)
        .rev()
        // SAFETY: a live entry of the stack.
        .any(|entry| unsafe { name(ready, entry) }.is_some_and(|name| name.starts_with(b"emoji-tree")))
}

/// The name an `ElementId` holds, a `SharedString`: up to 23 bytes inline after
/// a length, a static string, or an `Arc<str>`.
///
/// # Safety
/// `entry` is a live `ElementId`.
unsafe fn name<'a>(ready: &Ready, entry: &'a [u8]) -> Option<&'a [u8]> {
    const STATIC: u8 = 0x18;
    const ARC: u8 = 0x19;
    let &(_, at) = ready.at.names.iter().find(|&&(tag, _)| entry[0] == tag)?;
    let string = entry.get(at..at + 24)?;
    let word = |at: usize| usize::from_ne_bytes(string[at..at + 8].try_into().unwrap_or_default());
    let (ptr, len) = match string[0] {
        len @ 0..STATIC => return string.get(1..1 + usize::from(len)),
        STATIC => (word(8), word(16)),
        ARC if word(8).is_multiple_of(8) && word(8) != 0 => (word(8) + 16, word(16)),
        _ => return None,
    };
    if len == 0 || len > 512 {
        return None;
    }
    let inside = || {
        ready.segments.iter().any(|&(start, end)| start <= ptr && ptr.saturating_add(len) <= end)
    };
    if string[0] == STATIC && !inside() {
        return None;
    }
    // SAFETY: a string in Discord's image, or one the entry keeps alive.
    Some(unsafe { slice::from_raw_parts(ptr as *const u8, len) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[inline(never)]
    extern "C" fn seven(a: usize, b: usize, c: usize, d: usize, e: usize, f: usize, g: usize) -> usize {
        std::hint::black_box(a + b + c + d + e + f) * std::hint::black_box(g)
    }
    extern "C" fn detour() -> usize {
        1
    }

    /// Sunbird's hook on a function hides its stack arguments from the
    /// locators, until the image has the file's code.
    #[test]
    fn a_hooked_function_is_read_as_its_file_has_it() {
        use phoenix_hook::{Hook as _, Inline};
        use phoenix_sigs::locate::stack_arity;
        let at = seven as *const () as usize;
        let image = || unsafe { Image::loaded() }.into_iter().find(|image| image.is_code(at)).unwrap();
        let arity = |image: &Image<'_>| {
            let ix = Index::new(image, Isa::HOST);
            stack_arity(&ix, &ix.func(at).unwrap())
        };
        assert_eq!(arity(&image()), Some(7));
        let pointer = |at| std::ptr::NonNull::new(at as *mut c_void).unwrap();
        static SLOT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
        let hook = unsafe { Inline::attach_into(pointer(at), pointer(detour as *const () as usize), &SLOT) }.unwrap();
        println!("hooked, from memory: {:?}", arity(&image()));
        assert_ne!(arity(&image()), Some(7), "the bug");
        let mut fixed = image();
        unhook(&mut fixed).unwrap();
        assert_eq!(arity(&fixed), Some(7));
        unsafe { hook.detach() }.unwrap();
    }

    #[test]
    fn a_map_line_is_read_with_spaces_in_its_path() {
        assert_eq!(
            mapping("7f00-7fff r-xp 00001000 00:1f 42                         /tmp/.mount x/discord"),
            Some((0x7f00, 0x7fff, 0x1000, "/tmp/.mount x/discord"))
        );
        assert_eq!(mapping("7f00-7fff rw-p 00000000 00:00 0 "), None);
    }

    #[test]
    fn a_picture_widens_about_its_middle_or_from_its_left() {
        let emoji = [172.0, 10.0, 48.0, 48.0];
        assert_eq!(stretched([emoji; 2], 192.0, false), [[100.0, 10.0, 192.0, 48.0]; 2]);
        assert_eq!(stretched([emoji; 2], 192.0, true), [[172.0, 10.0, 192.0, 48.0]; 2]);
        let (part, all) = ([10.0, 0.0, 20.0, 20.0], [0.0, 0.0, 40.0, 20.0]);
        assert_eq!(stretched([part, all], 40.0, false), [[0.0, 0.0, 40.0, 20.0], [-20.0, 0.0, 80.0, 20.0]]);
    }
}
