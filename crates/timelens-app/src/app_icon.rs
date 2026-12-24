//! Local executable icons and names for the native application list.
//!
//! Extraction reads an EXE's icon resources through Shell, or a packaged or
//! AppUserModelID application's Start menu entry; it never launches the
//! application. Names come from FileDescription version resources or that entry,
//! never window titles.
//!
//! Reading touches the disk and Shell, which may take long, so it happens on a
//! worker thread. The UI thread asks as it draws, shows a stand-in, and draws
//! again once `take_arrived` says that something came in.

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, VecDeque},
    ffi::OsStr,
    os::windows::ffi::OsStrExt,
    path::{Component, Path, PathBuf, Prefix},
    ptr::{NonNull, null_mut},
    sync::{Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

use crate::icon_cache::IconCache;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use timelens_storage::ApplicationIconSource;
use windows::{
    Win32::{
        Foundation::SIZE,
        Graphics::Gdi::{
            BI_RGB, BITMAP, BITMAPINFO, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
            DeleteDC, DeleteObject, GdiFlush, GetDIBits, GetObjectW, HBITMAP, HDC, HGDIOBJ,
            SelectObject,
        },
        Storage::FileSystem::{
            FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_REPARSE_POINT,
            GetDriveTypeW, GetFileAttributesW, GetFileVersionInfoSizeW, GetFileVersionInfoW,
            INVALID_FILE_ATTRIBUTES, VerQueryValueW,
        },
        System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize},
        System::WindowsProgramming::{DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOVABLE},
        UI::{
            Shell::{
                IShellItem, IShellItemImageFactory, SHCreateItemFromParsingName, SHDefExtractIconW,
                SIGDN_NORMALDISPLAY, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
            },
            WindowsAndMessaging::{DI_NORMAL, DestroyIcon, DrawIconEx, HICON},
        },
    },
    core::{Interface, PCWSTR},
};

const ICON_SIZE: u32 = 256;
// At 32 bits per pixel every scanline is already DWORD aligned. The negative
// DIB height below makes its memory order top-to-bottom, matching Slint.
const STRIDE: usize = ICON_SIZE as usize * 4;
const BYTE_COUNT: usize = STRIDE * ICON_SIZE as usize;
/// The largest icons drawn are 44 to 48 pixels, tripled on the densest displays;
/// they are kept no larger, so all of a dataset's icons fit in the cache.
const KEPT_SIZE: u32 = 144;
const MAX_VERSION_RESOURCE_BYTES: u32 = 4 * 1024 * 1024;
const MAX_DESCRIPTION_UTF16_UNITS: usize = 1_024;

thread_local! {
    static CACHE: RefCell<IconCache> = RefCell::new(IconCache::default());
    static APPS: RefCell<HashMap<String, App>> = RefCell::new(HashMap::new());
    static SOURCES: RefCell<Vec<ApplicationIconSource>> = const { RefCell::new(Vec::new()) };
    /// Whether something came in since it was last shown, and when that was.
    static ARRIVED: Cell<bool> = const { Cell::new(false) };
    static SHOWN: Cell<Option<Instant>> = const { Cell::new(None) };
    /// Whether a name changed since that was last told.
    static RENAMED: Cell<bool> = const { Cell::new(false) };
}

/// What is known of one application, with its icon in the cache. Kept for every
/// application asked for, a few dozen bytes each.
#[derive(Default)]
struct App {
    name: Option<String>,
    tint: Option<slint::Color>,
    /// Whether a read is on its way.
    reading: bool,
    /// When to read it (again): at once at first and after its source changed,
    /// later after a read that found no icon.
    due: Option<Instant>,
    failures: u32,
}

/// One application to read, with the source it had when asked for.
#[derive(Clone)]
struct Request {
    identity: String,
    source: Option<ApplicationIconSource>,
}

/// What reading an application found.
#[derive(Default)]
struct Found {
    icon: Option<Pixels>,
    tint: Option<slint::Color>,
    name: Option<String>,
}

/// Premultiplied pixels, which unlike an image may cross threads.
type Pixels = SharedPixelBuffer<Rgba8Pixel>;

/// Requests waiting for the worker, which runs while there are any.
struct Queue {
    waiting: VecDeque<Request>,
    running: bool,
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue {
    waiting: VecDeque::new(),
    running: false,
});

fn queue() -> MutexGuard<'static, Queue> {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn register_sources(sources: Vec<ApplicationIconSource>) {
    SOURCES.with(|previous| {
        let mut previous = previous.borrow_mut();
        if *previous == sources {
            return;
        }
        APPS.with(|apps| {
            let mut apps = apps.borrow_mut();
            for source in &sources {
                // What is shown stays until the new source has been read.
                if !previous.contains(source)
                    && let Some(app) = apps.get_mut(&source.identity)
                {
                    app.due = Some(Instant::now());
                    app.reading = false;
                    app.failures = 0;
                }
            }
        });
        *previous = sources;
    });
}

fn source_of(identity: &str) -> Option<ApplicationIconSource> {
    SOURCES.with(|sources| {
        sources
            .borrow()
            .iter()
            .find(|source| source.identity == identity)
            .cloned()
    })
}

/// Has an application read unless that was done or is under way, then says what
/// `known` picks from what is known of it so far.
fn ask<T>(identity: &str, known: impl FnOnce(&App) -> T) -> T {
    // An activity nobody was focused in belongs to no application.
    if identity.is_empty() {
        return known(&App::default());
    }
    APPS.with(|apps| {
        let mut apps = apps.borrow_mut();
        if !apps.contains_key(identity) {
            apps.insert(
                identity.to_owned(),
                App {
                    due: Some(Instant::now()),
                    ..App::default()
                },
            );
        }
        let app = apps.get_mut(identity).expect("just inserted");
        if !app.reading && app.due.is_some_and(|due| due <= Instant::now()) {
            app.reading = true;
            app.due = None;
            request(Request {
                identity: identity.to_owned(),
                source: source_of(identity),
            });
        }
        known(app)
    })
}

/// Queues a read, starting the worker if none runs. It ends with the queue, so
/// no thread stays around for the rare application met later.
fn request(request: Request) {
    let mut queue = queue();
    queue.waiting.push_back(request);
    if queue.running {
        return;
    }
    queue.running = true;
    drop(queue);
    thread::spawn(|| {
        // Shell's image factory wants a single-threaded apartment.
        // SAFETY: Initializes COM for this new thread, and is undone below once nothing here uses it any more.
        let joined = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
        loop {
            let next = {
                let mut queue = self::queue();
                let next = queue.waiting.pop_front();
                queue.running = next.is_some();
                next
            };
            let Some(request) = next else {
                break;
            };
            let found = read(&request);
            // Without an event loop the process is ending.
            let _ = slint::invoke_from_event_loop(move || arrived(&request, found, Instant::now()));
        }
        if joined {
            // SAFETY: Balances the successful initialization above; every COM object of this thread is gone.
            unsafe { CoUninitialize() };
        }
    });
}

/// Takes in what the worker found.
fn arrived(request: &Request, found: Found, now: Instant) {
    // The source changed meanwhile: it is asked for again with the new one.
    if source_of(&request.identity) != request.source {
        return;
    }
    let mut changed = false;
    APPS.with(|apps| {
        let mut apps = apps.borrow_mut();
        let app = apps.entry(request.identity.clone()).or_default();
        app.reading = false;
        if found.icon.is_some() {
            app.failures = 0;
            app.due = None;
        } else {
            // An installation or update under way can pass; an application that
            // is gone stays gone.
            app.failures += 1;
            app.due = Some(now + retry_after(app.failures));
        }
        if found.name.is_some() && app.name != found.name {
            app.name = found.name;
            RENAMED.set(true);
            changed = true;
        }
        if found.icon.is_some() && app.tint != found.tint {
            app.tint = found.tint;
            changed = true;
        }
    });
    if let Some(icon) = found.icon {
        CACHE.with(|cache| {
            let image = Image::from_rgba8_premultiplied(icon);
            changed |= cache.borrow_mut().insert(&request.identity, image);
        });
    }
    if changed {
        ARRIVED.set(true);
    }
}

/// How long after `failures` reads in a row without an icon the next one waits:
/// half a minute, doubling up to half an hour.
fn retry_after(failures: u32) -> Duration {
    Duration::from_secs(30 << failures.saturating_sub(1).min(6)).min(Duration::from_secs(1_800))
}

/// That names or icons came in and are to be drawn.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Arrived {
    /// Names changed, and no more are on their way: what goes by names, such as
    /// a search, can be done again once instead of with every few.
    pub renamed: bool,
}

/// Whether to draw again because names or icons came in. While more are on
/// their way, once a second is enough.
pub(crate) fn take_arrived(now: Instant) -> Option<Arrived> {
    take_arrived_with(!queue().running, now)
}

fn take_arrived_with(settled: bool, now: Instant) -> Option<Arrived> {
    let due = if settled {
        ARRIVED.get() || RENAMED.get()
    } else {
        ARRIVED.get()
            && SHOWN
                .get()
                .is_none_or(|shown| now.duration_since(shown) >= Duration::from_secs(1))
    };
    due.then(|| {
        ARRIVED.set(false);
        SHOWN.set(Some(now));
        Arrived {
            renamed: settled && RENAMED.take(),
        }
    })
}

/// Everything about one application, read from its own files or its Start menu
/// entry. For the worker thread.
fn read(request: &Request) -> Found {
    let Request { identity, source } = request;
    let registered = source
        .as_ref()
        .and_then(|source| source.app_user_model_id.as_ref())
        .map(|id| format!("aumid:{id}"));
    let recorded = source
        .as_ref()
        .and_then(|source| source.executable_path.as_ref())
        .map(|path| format!("path:{path}"));
    let icon = extract(identity)
        .or_else(|| extract_app_item(registered.as_deref().unwrap_or(identity)))
        .or_else(|| recorded.as_deref().and_then(extract))
        .map(readable_icon);
    Found {
        name: read_file_description(identity)
            .or_else(|| app_item_name(identity))
            .or_else(|| recorded.as_deref().and_then(read_file_description)),
        tint: icon.as_ref().and_then(icon_tint),
        icon: icon
            .as_ref()
            .and_then(Image::to_rgba8_premultiplied)
            .map(|pixels| fitted(pixels, KEPT_SIZE)),
    }
}

/// Return the application's icon, or an empty image for the caller's generic
/// fallback until it is read or where there is none. `path:` identities on local
/// drives and `aumid:` identities registered in the Start menu qualify. Other
/// AUMIDs fall back to the executable recorded for that identity; no
/// application-name allowlist is used.
///
/// An icon is read once, and again when its recorded source changes; failed reads
/// are tried again after 30 seconds and then ever more rarely.
pub fn for_identity(identity: &str) -> Image {
    ask(identity, |_| ());
    CACHE
        .with(|cache| cache.borrow_mut().get(identity))
        .unwrap_or_default()
}

/// The software renderer samples raster images without a reduction filter.
/// Resize once to the displayed physical pixels, including the window's DPI,
/// so thin strokes retain their coverage instead of disappearing between samples.
pub fn for_display(image: Image, physical_size: i32) -> Image {
    let size = physical_size.clamp(1, ICON_SIZE as i32) as u32;
    let original = image.size();
    if original.width == 0
        || original.height == 0
        || fitted_size(original.width, original.height, size) == (original.width, original.height)
    {
        return image;
    }
    if let Some(scaled) = CACHE.with(|cache| cache.borrow_mut().get_size(&image, size)) {
        return scaled;
    }
    let Some(pixels) = image.to_rgba8_premultiplied() else {
        return image;
    };
    let scaled = Image::from_rgba8_premultiplied(scaled_to(&pixels, size));
    CACHE.with(|cache| cache.borrow_mut().insert_size(image, size, scaled.clone()));
    scaled
}

/// `width` by `height` with the longer side made `size`.
fn fitted_size(width: u32, height: u32, size: u32) -> (u32, u32) {
    let longest = u64::from(width.max(height)).max(1);
    let side = |value| ((u64::from(value) * u64::from(size) + longest / 2) / longest).max(1) as u32;
    (side(width), side(height))
}

/// The pixels with neither side over `size`.
fn fitted(pixels: Pixels, size: u32) -> Pixels {
    if pixels.width().max(pixels.height()) <= size {
        pixels
    } else {
        scaled_to(&pixels, size)
    }
}

/// The pixels, premultiplied, with the longer side made `size`.
pub(crate) fn scaled_to(pixels: &Pixels, size: u32) -> Pixels {
    let (width, height) = fitted_size(pixels.width(), pixels.height(), size);
    let source = image::ImageBuffer::<image::Rgba<u8>, &[u8]>::from_raw(
        pixels.width(),
        pixels.height(),
        pixels.as_bytes(),
    )
    .expect("RGBA buffers contain four bytes per pixel");
    let mut resized = image::imageops::resize(
        &source,
        width,
        height,
        image::imageops::FilterType::Lanczos3,
    );
    // A sharp filter can overshoot at an edge. Keep the premultiplied channels
    // within alpha so transparent edges neither acquire halos nor overflow.
    for pixel in resized.pixels_mut() {
        for channel in 0..3 {
            pixel[channel] = pixel[channel].min(pixel[3]);
        }
    }
    SharedPixelBuffer::clone_from_slice(resized.as_raw(), width, height)
}

/// White transparent artwork needs a backing on the light native surfaces.
/// Keep colored and dark icons unchanged, and preserve the original artwork.
fn readable_icon(image: Image) -> Image {
    let Some(mut pixels) = image.to_rgba8() else {
        return image;
    };
    let (visible, white) = pixels.as_slice().iter().filter(|p| p.a >= 96).fold(
        (0usize, 0usize),
        |(visible, white), pixel| {
            (
                visible + 1,
                white + usize::from(pixel.r.min(pixel.g).min(pixel.b) >= 225),
            )
        },
    );
    if visible == 0 || white * 4 < visible * 3 || pixels.as_slice().iter().all(|p| p.a == 255) {
        return image;
    }
    let width = pixels.width();
    let height = pixels.height();
    let radius = width.min(height) as f32 * 0.22;
    for (index, pixel) in pixels.make_mut_slice().iter_mut().enumerate() {
        let x = (index as u32 % width) as f32 + 0.5;
        let y = (index as u32 / width) as f32 + 0.5;
        let dx = (radius - x).max(x - (width as f32 - radius)).max(0.0);
        let dy = (radius - y).max(y - (height as f32 - radius)).max(0.0);
        if dx * dx + dy * dy > radius * radius {
            continue;
        }
        let a = u16::from(pixel.a);
        let blend = |v: u8| ((u16::from(v) * a + 32 * (255 - a) + 127) / 255) as u8;
        *pixel = Rgba8Pixel {
            r: blend(pixel.r),
            g: blend(pixel.g),
            b: blend(pixel.b),
            a: 255,
        };
    }
    Image::from_rgba8(pixels)
}

/// Hues chosen to stay distinct from each other and readable on white.
const TINTS: [(u8, u8, u8); 12] = [
    (0x4a, 0x7f, 0xd6), // blue
    (0x8a, 0x6c, 0xd8), // violet
    (0x16, 0x9a, 0x94), // teal
    (0x3f, 0x9c, 0x58), // green
    (0xd0, 0x8f, 0x28), // amber
    (0xe0, 0x72, 0x3c), // orange
    (0xd2, 0x52, 0x78), // rose
    (0x2f, 0x96, 0xc0), // cyan
    (0x6a, 0x76, 0x8d), // slate
    (0xb5, 0x5a, 0xc8), // orchid
    (0x7c, 0x9a, 0x2f), // olive
    (0xc4, 0x4f, 0x45), // brick
];

/// A stable color for an application identity, shared by every view so the same
/// application always reads the same on rails, bars and fallback icons. It follows
/// the dominant hue of the application's own icon when there is one.
pub fn tint(identity: &str) -> slint::Color {
    ask(identity, |app| app.tint).unwrap_or_else(|| palette_tint(identity))
}

fn palette_tint(identity: &str) -> slint::Color {
    // FNV-1a keeps the mapping stable across runs and platforms.
    let hash = identity
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
    let (r, g, b) = TINTS[(hash % TINTS.len() as u64) as usize];
    slint::Color::from_rgb_u8(r, g, b)
}

/// The most prominent saturated hue of an icon, with its lightness clamped so it
/// stays readable as a bar or rail on white. Grey or empty icons yield None.
fn icon_tint(image: &Image) -> Option<slint::Color> {
    let pixels = image.to_rgba8()?;
    // Twelve 30-degree hue buckets: (weight, red, green, blue) weighted sums.
    let mut buckets = [(0.0_f32, 0.0_f32, 0.0_f32, 0.0_f32); 12];
    for pixel in pixels.as_slice() {
        if pixel.a < 200 {
            continue;
        }
        let (hue, saturation, value) = hsv(pixel.r, pixel.g, pixel.b);
        if saturation < 0.28 || value < 0.3 {
            continue;
        }
        let weight = saturation * value;
        let bucket = &mut buckets[((hue / 30.0) as usize).min(11)];
        bucket.0 += weight;
        bucket.1 += weight * f32::from(pixel.r);
        bucket.2 += weight * f32::from(pixel.g);
        bucket.3 += weight * f32::from(pixel.b);
    }
    let (weight, r, g, b) = buckets.into_iter().max_by(|a, b| a.0.total_cmp(&b.0))?;
    // Ignore a few stray colored pixels on an otherwise grey icon.
    if weight < 12.0 {
        return None;
    }
    let (hue, saturation, lightness) = hsl(r / weight, g / weight, b / weight);
    let (r, g, b) = from_hsl(
        hue,
        saturation.clamp(0.45, 0.78),
        lightness.clamp(0.42, 0.56),
    );
    Some(slint::Color::from_rgb_u8(r, g, b))
}

fn hsv(r: u8, g: u8, b: u8) -> (f32, f32, f32) {
    let (r, g, b) = (
        f32::from(r) / 255.0,
        f32::from(g) / 255.0,
        f32::from(b) / 255.0,
    );
    let max = r.max(g).max(b);
    let delta = max - r.min(g).min(b);
    let saturation = if max > 0.0 { delta / max } else { 0.0 };
    (hue_of(r, g, b, max, delta), saturation, max)
}

fn hsl(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let (r, g, b) = (r / 255.0, g / 255.0, b / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    let lightness = (max + min) / 2.0;
    let saturation = if delta == 0.0 {
        0.0
    } else {
        delta / (1.0 - (2.0 * lightness - 1.0).abs())
    };
    (hue_of(r, g, b, max, delta), saturation, lightness)
}

fn hue_of(r: f32, g: f32, b: f32, max: f32, delta: f32) -> f32 {
    if delta == 0.0 {
        return 0.0;
    }
    let hue = if max == r {
        60.0 * ((g - b) / delta).rem_euclid(6.0)
    } else if max == g {
        60.0 * ((b - r) / delta + 2.0)
    } else {
        60.0 * ((r - g) / delta + 4.0)
    };
    hue.rem_euclid(360.0)
}

fn from_hsl(hue: f32, saturation: f32, lightness: f32) -> (u8, u8, u8) {
    let chroma = (1.0 - (2.0 * lightness - 1.0).abs()) * saturation;
    let x = chroma * (1.0 - ((hue / 60.0).rem_euclid(2.0) - 1.0).abs());
    let m = lightness - chroma / 2.0;
    let (r, g, b) = match (hue / 60.0) as u32 {
        0 => (chroma, x, 0.0),
        1 => (x, chroma, 0.0),
        2 => (0.0, chroma, x),
        3 => (0.0, x, chroma),
        4 => (x, 0.0, chroma),
        _ => (chroma, 0.0, x),
    };
    let channel = |value: f32| ((value + m) * 255.0).round().clamp(0.0, 255.0) as u8;
    (channel(r), channel(g), channel(b))
}

/// Prefer a readable FileDescription from the executable's version resource, then
/// the Start menu name of an `aumid:` identity, then the FileDescription of the
/// executable recorded for an unregistered one. Otherwise, and until that is
/// read, use the stored name. The same local-path restrictions as for icons apply;
/// an updated EXE's description may stay until a restart.
pub fn display_name(identity: &str, fallback: &str) -> String {
    ask(identity, |app| app.name.clone()).unwrap_or_else(|| fallback.to_owned())
}

fn read_file_description(identity: &str) -> Option<String> {
    let path = local_executable_path(identity)?;
    // SAFETY: `path` is a NUL-terminated wide string that outlives the call.
    let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(path.as_ptr()), None) };
    if size == 0 || size > MAX_VERSION_RESOURCE_BYTES {
        return None;
    }
    let mut resource = vec![0_u8; size as usize];
    // SAFETY: `path` outlives the call and `resource` holds the `size` bytes the call may write.
    unsafe {
        GetFileVersionInfoW(
            PCWSTR(path.as_ptr()),
            None,
            size,
            resource.as_mut_ptr().cast(),
        )
    }
    .ok()?;

    // Translation contains little-endian WORD language/code-page pairs. Use
    // the file's own translation order without guessing an application's brand.
    let mut translations = version_value(&resource, r"\VarFileInfo\Translation", 1)
        .into_iter()
        .flat_map(|bytes| bytes.chunks_exact(4))
        .take(256)
        .map(|pair| {
            (
                u16::from_le_bytes([pair[0], pair[1]]),
                u16::from_le_bytes([pair[2], pair[3]]),
            )
        })
        .collect::<Vec<_>>();
    // Some files omit Translation while retaining the conventional Unicode or
    // Windows-1252 string table. These are resource keys, not name mappings.
    for translation in [(0x0409, 0x04b0), (0x0409, 0x04e4), (0x0000, 0x04b0)] {
        if !translations.contains(&translation) {
            translations.push(translation);
        }
    }
    for (language, code_page) in translations {
        let query = format!(r"\StringFileInfo\{language:04x}{code_page:04x}\FileDescription");
        let Some(bytes) = version_value(&resource, &query, 2) else {
            continue;
        };
        if let Some(description) = readable_description(bytes) {
            return Some(description);
        }
    }
    None
}

fn version_value<'a>(resource: &'a [u8], query: &str, unit_width: usize) -> Option<&'a [u8]> {
    let query = wide(OsStr::new(query));
    let mut pointer = null_mut();
    let mut units = 0;
    // SAFETY: `resource` is a version block loaded above and `query` is NUL-terminated; the returned pointer is bounds-checked against `resource` before any read.
    if !unsafe {
        VerQueryValueW(
            resource.as_ptr().cast(),
            PCWSTR(query.as_ptr()),
            &mut pointer,
            &mut units,
        )
    }
    .as_bool()
        || pointer.is_null()
        || units == 0
    {
        return None;
    }
    // The API returns pointers into this resource block. Validate both ends
    // before accessing it, and decode bytes without assuming WORD alignment.
    let offset = (pointer as usize).checked_sub(resource.as_ptr() as usize)?;
    let length = (units as usize).checked_mul(unit_width)?;
    resource.get(offset..offset.checked_add(length)?)
}

fn readable_description(bytes: &[u8]) -> Option<String> {
    if bytes.len() > MAX_DESCRIPTION_UTF16_UNITS * 2 || !bytes.len().is_multiple_of(2) {
        return None;
    }
    let utf16 = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .take_while(|unit| *unit != 0)
        .collect::<Vec<_>>();
    let text = String::from_utf16(&utf16).ok()?;
    let description = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!description.is_empty() && !description.chars().any(char::is_control)).then_some(description)
}

fn extract(identity: &str) -> Option<Image> {
    let path = local_executable_path(identity)?;
    let mut raw_icon = HICON::default();
    // SAFETY: `path` outlives the call and `raw_icon` is a live out value whose handle the guard below releases.
    let status = unsafe {
        SHDefExtractIconW(
            PCWSTR(path.as_ptr()),
            0,
            0,
            Some(&mut raw_icon),
            None,
            ICON_SIZE,
        )
    };
    // Even an unsuccessful extraction may have written a handle. Install its
    // guard before inspecting the result so every exit releases it.
    let icon = OwnedIcon(raw_icon);
    if status.is_err() || icon.0.is_invalid() {
        return None;
    }

    let mut surface = Surface::new()?;
    let black = surface.draw_on(icon.0, 0)?;
    let white = surface.draw_on(icon.0, 255)?;
    let rgba = recover_premultiplied_rgba(&black, &white);
    if rgba.chunks_exact(4).all(|pixel| pixel[3] == 0) {
        return None;
    }
    let pixels = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&rgba, ICON_SIZE, ICON_SIZE);
    Some(Image::from_rgba8_premultiplied(pixels))
}

/// Packaged applications and programs with an explicit AppUserModelID, such as
/// MSIX apps under WindowsApps, are resolved through the Start menu's Apps folder.
/// Shell only reads the registered metadata; nothing is launched.
fn app_item(identity: &str) -> Option<IShellItem> {
    let aumid = identity.strip_prefix("aumid:")?;
    if aumid.is_empty() || aumid.contains(['\0', '\\', '/']) {
        return None;
    }
    let name = wide(OsStr::new(&format!("shell:AppsFolder\\{aumid}")));
    // SAFETY: The worker thread initialized COM, and `name` is a NUL-terminated wide string that outlives the call.
    unsafe { SHCreateItemFromParsingName(PCWSTR(name.as_ptr()), None) }.ok()
}

fn app_item_name(identity: &str) -> Option<String> {
    let item = app_item(identity)?;
    // SAFETY: `item` is a live shell item on this thread.
    let name = unsafe { item.GetDisplayName(SIGDN_NORMALDISPLAY) }.ok()?;
    // SAFETY: GetDisplayName returned a NUL-terminated string that stays allocated until the free below.
    let text = unsafe { name.to_string() };
    // SAFETY: `name` was allocated with CoTaskMemAlloc, is freed once and not used again.
    unsafe { CoTaskMemFree(Some(name.0.cast())) };
    let text = text.ok()?.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty() && !text.chars().any(char::is_control)).then_some(text)
}

fn extract_app_item(identity: &str) -> Option<Image> {
    let factory: IShellItemImageFactory = app_item(identity)?.cast().ok()?;
    let size = SIZE {
        cx: ICON_SIZE as i32,
        cy: ICON_SIZE as i32,
    };
    let bitmap =
        // SAFETY: `factory` is a live shell image factory on this thread; the returned bitmap is owned by the guard.
        OwnedBitmap(unsafe { factory.GetImage(size, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK) }.ok()?);
    let mut dimensions = BITMAP::default();
    // SAFETY: `bitmap` is a live GDI bitmap, and the output pointer and size describe the same live BITMAP.
    if unsafe {
        GetObjectW(
            bitmap.0.into(),
            std::mem::size_of_val(&dimensions) as i32,
            Some((&mut dimensions as *mut BITMAP).cast()),
        )
    } == 0
        || dimensions.bmWidth <= 0
        || dimensions.bmHeight <= 0
        || dimensions.bmWidth > ICON_SIZE as i32 * 4
        || dimensions.bmHeight > ICON_SIZE as i32 * 4
    {
        return None;
    }
    let width = dimensions.bmWidth as u32;
    let height = dimensions.bmHeight as u32;
    // SAFETY: A null DC asks for one compatible with the screen; the guard deletes it.
    let dc = OwnedDc(unsafe { CreateCompatibleDC(None) });
    if dc.0.is_invalid() {
        return None;
    }
    let mut info = BITMAPINFO::default();
    info.bmiHeader.biSize = std::mem::size_of_val(&info.bmiHeader) as u32;
    info.bmiHeader.biWidth = dimensions.bmWidth;
    info.bmiHeader.biHeight = -dimensions.bmHeight;
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 32;
    info.bmiHeader.biCompression = BI_RGB.0;
    let mut bgra = vec![0_u8; width as usize * height as usize * 4];
    // SAFETY: `dc` and `bitmap` are live; `info` describes 32-bit top-down rows of `width`, so `bgra` holds exactly `height` rows.
    let rows = unsafe {
        GetDIBits(
            dc.0,
            bitmap.0,
            0,
            height,
            Some(bgra.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        )
    };
    if rows != dimensions.bmHeight {
        return None;
    }
    let pixels = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        &premultiplied_from_bgra(&bgra),
        width,
        height,
    );
    Some(Image::from_rgba8_premultiplied(pixels))
}

/// Shell bitmaps arrive as BGRA whose alpha may be straight or premultiplied, or
/// absent (all zero) for opaque images. A channel above its alpha proves straight
/// alpha. The renderer requires premultiplied input; out-of-range channels would
/// overflow its blending.
fn premultiplied_from_bgra(bgra: &[u8]) -> Vec<u8> {
    let opaque = bgra.chunks_exact(4).all(|pixel| pixel[3] == 0);
    let straight = !opaque
        && bgra
            .chunks_exact(4)
            .any(|pixel| pixel[0].max(pixel[1]).max(pixel[2]) > pixel[3]);
    bgra.chunks_exact(4)
        .flat_map(|pixel| {
            let alpha = if opaque { 255 } else { pixel[3] };
            let channel = |value: u8| {
                if straight {
                    ((u16::from(value) * u16::from(alpha) + 127) / 255) as u8
                } else {
                    value.min(alpha)
                }
            };
            [
                channel(pixel[2]),
                channel(pixel[1]),
                channel(pixel[0]),
                alpha,
            ]
        })
        .collect()
}

fn local_executable_path(identity: &str) -> Option<Vec<u16>> {
    let value = identity.strip_prefix("path:")?;
    if value.contains('\0') {
        return None;
    }
    let path = Path::new(value);
    if !path
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
    {
        return None;
    }
    let mut components = path.components();
    let Component::Prefix(prefix) = components.next()? else {
        return None;
    };
    let drive = match prefix.kind() {
        Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
        // UNC, verbatim UNC and device namespaces are not local file paths.
        _ => return None,
    };
    if components.next()? != Component::RootDir {
        return None;
    }
    let root = wide(OsStr::new(&format!("{}:\\", char::from(drive))));
    // SAFETY: `root` is a NUL-terminated wide string that outlives the call.
    match unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) } {
        DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_CDROM | DRIVE_RAMDISK => {}
        _ => return None,
    }

    let mut checked = PathBuf::from(prefix.as_os_str());
    checked.push(Component::RootDir.as_os_str());
    let mut last_attributes = FILE_ATTRIBUTE_DIRECTORY.0;
    for component in components {
        let Component::Normal(part) = component else {
            return None;
        };
        checked.push(part);
        let candidate = wide(checked.as_os_str());
        // SAFETY: `candidate` is a NUL-terminated wide string that outlives the call.
        let attributes = unsafe { GetFileAttributesW(PCWSTR(candidate.as_ptr())) };
        // Check from the drive down, refusing a junction/link before visiting
        // children. This also avoids fetching cloud/offline executable content.
        if attributes == INVALID_FILE_ATTRIBUTES
            || attributes & (FILE_ATTRIBUTE_REPARSE_POINT.0 | FILE_ATTRIBUTE_OFFLINE.0) != 0
        {
            return None;
        }
        last_attributes = attributes;
    }
    if last_attributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0 {
        return None;
    }
    Some(wide(checked.as_os_str()))
}

fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

/// A modern icon uses source alpha, whereas older icons use an AND mask and
/// often leave the DIB alpha bytes unset. Drawing on opaque black and white
/// supports both: white - black = 255 * (1 - alpha), and the black rendering's
/// channels are already premultiplied. Do not trust DrawIconEx's output alpha.
/// Destination-inverting monochrome pixels have no standalone RGBA equivalent;
/// those rare pixels resolve against the black rendering.
fn recover_premultiplied_rgba(black: &[u8], white: &[u8]) -> Vec<u8> {
    debug_assert_eq!(black.len(), white.len());
    debug_assert_eq!(black.len() % 4, 0);
    let mut rgba = Vec::with_capacity(black.len());
    for (black, white) in black.chunks_exact(4).zip(white.chunks_exact(4)) {
        let difference = white[0]
            .saturating_sub(black[0])
            .max(white[1].saturating_sub(black[1]))
            .max(white[2].saturating_sub(black[2]));
        let alpha = 255 - difference;
        rgba.extend_from_slice(&[
            black[2].min(alpha),
            black[1].min(alpha),
            black[0].min(alpha),
            alpha,
        ]);
    }
    rgba
}

struct OwnedIcon(HICON);

impl Drop for OwnedIcon {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: The guard owns the icon handle and destroys it once.
            let _ = unsafe { DestroyIcon(self.0) };
        }
    }
}

struct OwnedDc(HDC);

impl Drop for OwnedDc {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: The guard owns the DC and deletes it once, after any selected object was restored.
            let _ = unsafe { DeleteDC(self.0) };
        }
    }
}

struct OwnedBitmap(HBITMAP);

impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: The guard owns the bitmap and deletes it once, when it is no longer selected into any DC.
            let _ = unsafe { DeleteObject(self.0.into()) };
        }
    }
}

struct Surface {
    // Surface::drop restores the previous selection first. The DC is then
    // dropped before the bitmap, also covering a failed restoration.
    dc: OwnedDc,
    _bitmap: OwnedBitmap,
    previous: HGDIOBJ,
    bits: NonNull<u8>,
}

impl Surface {
    fn new() -> Option<Self> {
        // SAFETY: A null DC asks for one compatible with the screen; the guard deletes it.
        let dc = OwnedDc(unsafe { CreateCompatibleDC(None) });
        if dc.0.is_invalid() {
            return None;
        }
        let mut info = BITMAPINFO::default();
        info.bmiHeader.biSize = std::mem::size_of_val(&info.bmiHeader) as u32;
        info.bmiHeader.biWidth = ICON_SIZE as i32;
        info.bmiHeader.biHeight = -(ICON_SIZE as i32);
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = BI_RGB.0;
        info.bmiHeader.biSizeImage = BYTE_COUNT as u32;
        let mut bits = null_mut();
        let bitmap = OwnedBitmap(
            // SAFETY: `dc` and `info` are live and `bits` is a live out pointer; the DIB memory belongs to the bitmap, which `Surface` keeps alive.
            unsafe { CreateDIBSection(Some(dc.0), &info, DIB_RGB_COLORS, &mut bits, None, 0) }
                .ok()?,
        );
        if bitmap.0.is_invalid() {
            return None;
        }
        let bits = NonNull::new(bits.cast::<u8>())?;
        // SAFETY: `dc` and `bitmap` are live; the previous object is restored in Drop.
        let previous = unsafe { SelectObject(dc.0, bitmap.0.into()) };
        if previous.is_invalid() {
            return None;
        }
        Some(Self {
            dc,
            _bitmap: bitmap,
            previous,
            bits,
        })
    }

    fn draw_on(&mut self, icon: HICON, background: u8) -> Option<Vec<u8>> {
        // Synchronize GDI before accessing DIB memory directly, including when
        // reusing the surface for the second background.
        // SAFETY: Takes no arguments; it finishes pending GDI work before the DIB memory is touched.
        if !unsafe { GdiFlush() }.as_bool() {
            return None;
        }
        {
            // SAFETY: `bits` points at the DIB section's BYTE_COUNT bytes, which the bitmap owned by `self` keeps alive; GDI was flushed and `&mut self` makes this the only access.
            let pixels = unsafe { std::slice::from_raw_parts_mut(self.bits.as_ptr(), BYTE_COUNT) };
            for pixel in pixels.chunks_exact_mut(4) {
                pixel.copy_from_slice(&[background, background, background, 255]);
            }
        }
        // SAFETY: The DC, its selected DIB and `icon` are live for the duration of the call.
        unsafe {
            DrawIconEx(
                self.dc.0,
                0,
                0,
                icon,
                ICON_SIZE as i32,
                ICON_SIZE as i32,
                0,
                None,
                DI_NORMAL,
            )
        }
        .ok()?;
        // SAFETY: Takes no arguments; it finishes the drawing before the DIB memory is read.
        if !unsafe { GdiFlush() }.as_bool() {
            return None;
        }
        // SAFETY: `bits` points at the DIB section's BYTE_COUNT bytes, which the bitmap owned by `self` keeps alive, and GDI was flushed above.
        Some(unsafe { std::slice::from_raw_parts(self.bits.as_ptr(), BYTE_COUNT) }.to_vec())
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        // SAFETY: Selects the original object back into the DC before the DC and bitmap are deleted.
        let _ = unsafe { SelectObject(self.dc.0, self.previous) };
    }
}

#[cfg(test)]
mod tests {
    use super::{
        APPS, ARRIVED, Arrived, Found, KEPT_SIZE, Request, display_name, icon_tint,
        premultiplied_from_bgra, read, readable_description, recover_premultiplied_rgba,
        take_arrived_with,
    };
    use std::time::{Duration, Instant};
    use timelens_storage::ApplicationIconSource;

    #[test]
    fn shell_bitmaps_become_valid_premultiplied_rgba() {
        // Straight alpha: a half-transparent pure blue pixel.
        assert_eq!(
            premultiplied_from_bgra(&[255, 0, 0, 128]),
            vec![0, 0, 128, 128]
        );
        // Already premultiplied input is kept as is.
        assert_eq!(
            premultiplied_from_bgra(&[100, 0, 0, 128, 0, 0, 0, 0]),
            vec![0, 0, 100, 128, 0, 0, 0, 0]
        );
        // No alpha at all means an opaque image.
        assert_eq!(
            premultiplied_from_bgra(&[10, 20, 30, 0]),
            vec![30, 20, 10, 255]
        );
        // Every channel stays within its alpha, as the renderer requires.
        let mixed = premultiplied_from_bgra(&[255, 255, 255, 10, 40, 30, 20, 200]);
        assert!(
            mixed
                .chunks_exact(4)
                .all(|pixel| pixel[..3].iter().all(|&channel| channel <= pixel[3]))
        );
    }
    use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

    #[test]
    fn downsampling_retains_fine_strokes_and_transparent_edge_colors() {
        let mut stripes = SharedPixelBuffer::<Rgba8Pixel>::new(48, 48);
        for (index, pixel) in stripes.make_mut_slice().iter_mut().enumerate() {
            let channel = if index % 2 == 0 { 0 } else { 255 };
            *pixel = Rgba8Pixel {
                r: channel,
                g: channel,
                b: channel,
                a: 255,
            };
        }
        let resized = super::for_display(Image::from_rgba8(stripes), 24)
            .to_rgba8()
            .unwrap();
        // Point sampling the old 48px buffer at 24px loses alternate strokes.
        // Proper reduction retains their roughly half-pixel coverage.
        assert!(resized.as_slice().iter().all(|p| p.r > 0 && p.r < 255));
        for row in resized.as_slice().chunks_exact(24) {
            assert!(row[3..21].iter().all(|p| (124..=131).contains(&p.r)));
        }
        let average = resized
            .as_slice()
            .iter()
            .map(|p| u32::from(p.r))
            .sum::<u32>()
            / resized.as_slice().len() as u32;
        assert!((126..=129).contains(&average));

        let mut edge = SharedPixelBuffer::<Rgba8Pixel>::new(2, 2);
        for row in 0..2 {
            edge.make_mut_slice()[row * 2] = Rgba8Pixel {
                r: 0,
                g: 0,
                b: 255,
                a: 255,
            };
            edge.make_mut_slice()[row * 2 + 1] = Rgba8Pixel {
                r: 255,
                g: 0,
                b: 0,
                a: 0,
            };
        }
        let pixel = super::for_display(Image::from_rgba8(edge), 1)
            .to_rgba8()
            .unwrap()
            .as_slice()[0];
        assert_eq!((pixel.r, pixel.g, pixel.b), (0, 0, 255));
        assert!((126..=129).contains(&pixel.a));
    }

    #[test]
    fn display_sizes_are_cached_independently_and_keep_aspect_ratio() {
        let original = solid_icon(40, 120, 200);
        for size in [24, 28, 30, 35, 36, 42, 44, 48, 55, 56, 66, 88] {
            let first = super::for_display(original.clone(), size);
            assert_eq!(
                (first.size().width, first.size().height),
                (size as u32, size as u32)
            );
            assert_eq!(first, super::for_display(original.clone(), size));
        }
        let rectangle = Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::new(64, 32));
        let fitted = super::for_display(rectangle, 28);
        assert_eq!((fitted.size().width, fitted.size().height), (28, 14));
        assert_eq!(super::for_display(Image::default(), 24).size().width, 0);
    }

    #[test]
    fn light_transparent_icons_get_contrast_without_recoloring_other_icons() {
        let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(16, 16);
        buffer.make_mut_slice()[8 * 16 + 8] = Rgba8Pixel {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
        };
        let readable = super::readable_icon(Image::from_rgba8(buffer))
            .to_rgba8()
            .unwrap();
        assert_eq!(
            readable.as_slice()[8 * 16 + 8],
            Rgba8Pixel {
                r: 255,
                g: 255,
                b: 255,
                a: 255
            }
        );
        assert_eq!(
            readable.as_slice()[8 * 16 + 7],
            Rgba8Pixel {
                r: 32,
                g: 32,
                b: 32,
                a: 255
            }
        );
        assert_eq!(readable.as_slice()[0].a, 0);
        for original in [
            solid_icon(40, 120, 200),
            solid_icon(32, 32, 32),
            solid_icon(255, 255, 255),
        ] {
            let pixels = original.to_rgba8().unwrap();
            assert_eq!(
                super::readable_icon(original)
                    .to_rgba8()
                    .unwrap()
                    .as_slice(),
                pixels.as_slice()
            );
        }
    }

    /// The app's own executable, which carries an icon resource.
    fn executable() -> String {
        std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned()
    }

    fn request(identity: &str, executable: Option<String>) -> Request {
        Request {
            identity: identity.into(),
            source: executable.map(|path| ApplicationIconSource {
                identity: identity.into(),
                executable_path: Some(path),
                app_user_model_id: None,
            }),
        }
    }

    #[test]
    fn unregistered_app_ids_use_recorded_executables() {
        let own = read(&request(&format!("path:{}", executable()), None));
        let icon = own.icon.expect("the test executable has an icon");
        assert!(icon.width() <= KEPT_SIZE && icon.height() <= KEPT_SIZE);
        let identity = "aumid:Timelens.Unregistered.Icon.Regression";
        assert!(read(&request(identity, None)).icon.is_none());
        let recorded = read(&request(identity, Some(executable())));
        assert_eq!(recorded.icon.unwrap().as_bytes(), icon.as_bytes());
        assert_eq!(recorded.name, own.name);
    }

    #[test]
    fn stand_ins_give_way_to_what_was_read_and_only_that_draws_again() {
        let now = Instant::now();
        let identity = "aumi:arriving";
        assert_eq!(display_name(identity, "stored.exe"), "stored.exe");
        assert_eq!(super::for_identity(identity).size().width, 0);
        assert_eq!(super::tint(identity), super::palette_tint(identity));
        let asked = request(identity, None);
        super::arrived(&asked, Found::default(), now);
        // Nothing came of it, so nothing is drawn again.
        assert!(!ARRIVED.get());
        let red = slint::Color::from_rgb_u8(200, 40, 40);
        let found = || Found {
            icon: Some(SharedPixelBuffer::new(8, 8)),
            tint: Some(red),
            name: Some("Friendly".into()),
        };
        super::arrived(&asked, found(), now);
        assert!(ARRIVED.take());
        assert_eq!(display_name(identity, "stored.exe"), "Friendly");
        assert_eq!(super::for_identity(identity).size().width, 8);
        assert_eq!(super::tint(identity), red);
        super::arrived(&asked, found(), now);
        assert!(!ARRIVED.get());
    }

    #[test]
    fn names_are_told_of_once_the_last_has_come() {
        let now = Instant::now();
        let later = now + Duration::from_secs(2);
        let arrived = |renamed| Some(Arrived { renamed });
        let named = |name: &str| Found {
            name: Some(name.into()),
            ..Found::default()
        };
        let asked = request("aumi:named", None);
        super::arrived(&asked, named("One"), now);
        assert_eq!(take_arrived_with(false, now), arrived(false));
        assert_eq!(take_arrived_with(false, later), None);
        super::arrived(&asked, named("Two"), now);
        assert_eq!(take_arrived_with(false, now), None);
        assert_eq!(take_arrived_with(false, later), arrived(false));
        // Nothing new to draw, but the last of the names is in.
        assert_eq!(take_arrived_with(true, later), arrived(true));
        assert_eq!(take_arrived_with(true, later), None);
        let icon = Found {
            icon: Some(SharedPixelBuffer::new(8, 8)),
            ..Found::default()
        };
        super::arrived(&asked, icon, now);
        assert_eq!(take_arrived_with(true, later), arrived(false));
    }

    #[test]
    fn a_changed_source_is_read_again_and_a_late_answer_for_the_old_one_is_dropped() {
        let now = Instant::now();
        let identity = "aumi:moving";
        display_name(identity, "");
        let old = request(identity, None);
        let new = request(identity, Some(r"C:\new\app.exe".into()));
        let named = |name: &str| Found {
            name: Some(name.into()),
            ..Found::default()
        };
        super::arrived(&old, named("Old"), now);
        super::register_sources(vec![new.source.clone().unwrap()]);
        super::arrived(&old, named("Late"), now);
        // What was known stays until the new source has been read.
        assert_eq!(display_name(identity, ""), "Old");
        assert!(APPS.with(|apps| apps.borrow()[identity].reading));
        super::arrived(&new, named("New"), now);
        assert_eq!(display_name(identity, ""), "New");
    }

    #[test]
    fn failed_reads_are_tried_again_ever_more_rarely() {
        let now = Instant::now();
        let identity = "aumi:failing";
        display_name(identity, "");
        let asked = request(identity, None);
        for wait in [30, 60, 120, 240, 480, 960, 1_800, 1_800] {
            super::arrived(&asked, Found::default(), now);
            let due = APPS.with(|apps| apps.borrow()[identity].due.unwrap());
            assert_eq!(due.duration_since(now), Duration::from_secs(wait));
        }
    }

    fn solid_icon(r: u8, g: u8, b: u8) -> Image {
        let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(16, 16);
        for pixel in buffer.make_mut_slice() {
            *pixel = Rgba8Pixel { r, g, b, a: 255 };
        }
        Image::from_rgba8(buffer)
    }

    #[test]
    fn icon_tints_follow_the_icon_hue_and_skip_grey_icons() {
        let blue = icon_tint(&solid_icon(0x00, 0x7a, 0xcc)).unwrap();
        assert!(blue.blue() > blue.red() && blue.blue() > blue.green());
        let green = icon_tint(&solid_icon(0x07, 0xc1, 0x60)).unwrap();
        assert!(green.green() > green.red() && green.green() > green.blue());
        assert!(icon_tint(&solid_icon(0x80, 0x80, 0x80)).is_none());
        assert!(icon_tint(&Image::default()).is_none());
    }

    #[test]
    fn missing_metadata_does_not_cache_an_outdated_stored_name() {
        let identity = "aumi:metadata-fallback-test";
        assert_eq!(display_name(identity, "原名称"), "原名称");
        assert_eq!(display_name(identity, "已修改名称"), "已修改名称");
    }

    #[test]
    fn file_description_preserves_unicode_and_rejects_invalid_utf16() {
        let bytes = "  应用名称\t测试 \0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>();
        assert_eq!(
            readable_description(&bytes).as_deref(),
            Some("应用名称 测试")
        );
        assert!(readable_description(&[0x00, 0xd8, 0, 0]).is_none());
        assert!(readable_description(&[0, 0]).is_none());
    }

    #[test]
    fn transparent_opaque_and_half_alpha_pixels_keep_rgba_order_and_premultiplication() {
        let black = [0, 0, 0, 0, 11, 22, 33, 0, 16, 32, 64, 255];
        let white = [255, 255, 255, 0, 11, 22, 33, 0, 143, 159, 191, 255];
        assert_eq!(
            recover_premultiplied_rgba(&black, &white),
            [0, 0, 0, 0, 33, 22, 11, 255, 64, 32, 16, 128],
        );
    }
}
