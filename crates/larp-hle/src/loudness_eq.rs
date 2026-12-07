//! Loudness equalization of the title's sound on its way out, as chosen in
//! the `F10` menu: `low`, `medium` or `high`; `off` leaves it as it is.
//!
//! Quiet sound is raised toward the preset's target level, by at most its
//! boost. Loud sound is not raised past a ceiling just below full scale,
//! and nothing is made softer than the title made it.
//!
//! The title mixes by itself and hands its mix to the host's Spatial Audio
//! API through COM: `CoCreateInstance` gives it the `MMDeviceEnumerator`,
//! an endpoint's `IMMDevice::Activate` an `ISpatialAudioClient`, and that
//! client an `ISpatialAudioObjectRenderStream`. Each update fills one buffer
//! per audio object between `BeginUpdatingAudioObjects` and
//! `EndUpdatingAudioObjects`. `ISpatialAudioObject::SetVolume` stops at 1.0,
//! so the samples themselves are scaled: every buffer `GetBuffer` handed out
//! on a thread is scaled when that thread ends the update, all of one update
//! by the same gain so the objects keep their balance. What the host's mix
//! of them still puts over full scale is left to its audio engine's limiter.
//!
//! The title's `CoCreateInstance` import is ours, and passes the call on to
//! the host's. The other hooks are slots of the host's vtables, patched in
//! place as the title first meets each interface. A vtable is shared by
//! every object of its class, so other users of these classes pass through
//! them: only Spatial Audio objects are scaled.

use std::cell::RefCell;
use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Memory::{
    MEMORY_BASIC_INFORMATION, PAGE_EXECUTE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
    PAGE_EXECUTE_WRITECOPY, PAGE_READWRITE, VirtualProtect, VirtualQuery,
};

use larp_gpu::object::{HRESULT, Iid, guid};

use crate::{HleModule, hle_export};

const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;

/// Peaks are kept below this, -1 dBFS.
const CEILING: f32 = 0.891;
/// Below this level, in dBFS, the gain is held: silence and hiss are not raised.
const GATE_DB: f32 = -60.0;
/// Time constants in seconds: of the level going up and down, and of the
/// gain going down and up.
const LEVEL_ATTACK_TIME: f32 = 0.01;
const LEVEL_RELEASE_TIME: f32 = 0.3;
const ATTACK_TIME: f32 = 0.05;
const RELEASE_TIME: f32 = 1.5;

const CLSID_MM_DEVICE_ENUMERATOR: Iid = guid(
    0xbcde0395,
    0xe52f,
    0x467c,
    [0x8e, 0x3d, 0xc4, 0x57, 0x92, 0x91, 0x69, 0x2e],
);
const IID_MM_DEVICE_ENUMERATOR: Iid = guid(
    0xa95664d2,
    0x9614,
    0x4f35,
    [0xa7, 0x46, 0xde, 0x8d, 0xb6, 0x36, 0x17, 0xe6],
);
const IID_SPATIAL_AUDIO_CLIENT: Iid = guid(
    0xbbf8e066,
    0xaaaa,
    0x49be,
    [0x9a, 0x4d, 0xfd, 0x2a, 0x85, 0x8e, 0xa2, 0x7f],
);
const IID_SPATIAL_AUDIO_RENDER_STREAM: Iid = guid(
    0xbab5f473,
    0xb423,
    0x477b,
    [0x85, 0xf5, 0xb5, 0xa3, 0x32, 0xa0, 0x41, 0x53],
);
const SUBTYPE_PCM: Iid = guid(1, 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
const SUBTYPE_IEEE_FLOAT: Iid = guid(3, 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);

// Vtable slots, counted from `QueryInterface`.
const RELEASE: usize = 2;
const ENUMERATOR_GET_DEFAULT_AUDIO_ENDPOINT: usize = 4;
const DEVICE_ACTIVATE: usize = 3;
const CLIENT_ACTIVATE_SPATIAL_AUDIO_STREAM: usize = 10;
const STREAM_BEGIN_UPDATING_AUDIO_OBJECTS: usize = 8;
const STREAM_END_UPDATING_AUDIO_OBJECTS: usize = 9;
const STREAM_ACTIVATE_SPATIAL_AUDIO_OBJECT: usize = 10;
const OBJECT_GET_BUFFER: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq)]
struct Preset {
    /// The most quiet sound is raised by, in dB.
    max_boost_db: f32,
    /// The level quiet sound is raised toward, in dBFS.
    target_db: f32,
}

static PRESET: OnceLock<Option<Preset>> = OnceLock::new();

/// Takes the preset chosen in the `F10` menu's own file beside `settings`,
/// for this run; before the modules are made.
pub fn configure(settings: &Path) {
    let text = crate::settings::menu_value(settings, "loudness_eq").unwrap_or_default();
    let preset = match parse_preset(&text) {
        Ok(Some(preset)) => {
            tracing::info!(?preset, "loudness eq asked for");
            Some(preset)
        }
        Ok(None) => None,
        Err(()) => {
            tracing::warn!(value = %text, "loudness eq: expected off, low, medium or high");
            None
        }
    };
    let _ = PRESET.set(preset);
}

/// The preset asked for, `None` when the sound is left as it is.
fn preset() -> Option<Preset> {
    PRESET.get().copied().flatten()
}

fn parse_preset(text: &str) -> Result<Option<Preset>, ()> {
    let (max_boost_db, target_db) = match text.trim().to_ascii_lowercase().as_str() {
        "" | "off" => return Ok(None),
        "low" => (2.0, -24.0),
        "medium" => (4.0, -20.0),
        "high" => (6.0, -18.0),
        _ => return Err(()),
    };
    Ok(Some(Preset {
        max_boost_db,
        target_db,
    }))
}

/// The title's `CoCreateInstance`, from the DLLs the host would serve it
/// from; no exports when the sound is left as it is.
pub(crate) fn module() -> HleModule {
    let exports = match preset() {
        Some(_) => {
            tracing::info!("loudness eq: the title's CoCreateInstance is ours");
            vec![hle_export!(CoCreateInstance)]
        }
        None => Vec::new(),
    };
    HleModule {
        name: "loudness_eq",
        dlls: &["ole32.dll", "api-ms-win-core-com-*"],
        exports,
    }
}

/// Whether the 16 bytes at `at` are `id`.
///
/// # Safety
/// `at` is null or points at 16 readable bytes.
unsafe fn is(at: *const c_void, id: &Iid) -> bool {
    // SAFETY: as the caller says.
    !at.is_null() && unsafe { at.cast::<[u8; 16]>().read_unaligned() } == *id
}

/// Function `index` of the vtable of COM object `this`.
///
/// # Safety
/// `this` is a live COM object with at least `index + 1` slots.
unsafe fn slot(this: *mut c_void, index: usize) -> usize {
    // SAFETY: as the caller says.
    unsafe { (*this.cast::<*const usize>()).add(index).read() }
}

/// # Safety
/// `this` is a live COM object the caller holds a reference to.
unsafe fn release(this: *mut c_void) {
    // SAFETY: slot 2 of every COM vtable is `Release`.
    let release: unsafe extern "system" fn(*mut c_void) -> u32 =
        unsafe { std::mem::transmute(slot(this, RELEASE)) };
    // SAFETY: as the caller says.
    unsafe { release(this) };
}

/// One hooked vtable slot: the host's function it held, by vtable.
struct Hook(RwLock<Vec<(usize, usize)>>);

impl Hook {
    const fn new() -> Self {
        Hook(RwLock::new(Vec::new()))
    }

    /// Points slot `index` of `this`'s vtable at `ours`, once per vtable;
    /// whether it points there.
    ///
    /// # Safety
    /// `this` is a live COM object with at least `index + 1` slots.
    unsafe fn install(&self, this: *mut c_void, index: usize, ours: usize) -> bool {
        // SAFETY: as the caller says.
        let vtable = unsafe { *this.cast::<usize>() };
        let mut all = self.0.write().unwrap_or_else(|e| e.into_inner());
        if all.iter().any(|&(v, _)| v == vtable) {
            return true;
        }
        let at = (vtable as *mut usize).wrapping_add(index);
        // SAFETY: the slot is in the vtable, readable memory of a loaded module.
        match unsafe { swap(at, ours) } {
            Some(original) => {
                all.push((vtable, original));
                true
            }
            None => {
                tracing::warn!(index, "loudness eq: could not hook a vtable slot");
                false
            }
        }
    }

    /// The host's function behind our hook in `this`'s vtable, as `F`;
    /// `None` for a vtable this hook was not installed in.
    ///
    /// # Safety
    /// `this` is a live COM object, and `F` the function type of the slot.
    unsafe fn original<F: Copy>(&self, this: *mut c_void) -> Option<F> {
        const { assert!(size_of::<F>() == size_of::<usize>()) };
        // SAFETY: as the caller says.
        unsafe { self.address(this) }.map(|a| unsafe { std::mem::transmute_copy(&a) })
    }

    /// # Safety
    /// `this` is a live COM object.
    unsafe fn address(&self, this: *mut c_void) -> Option<usize> {
        // SAFETY: as the caller says.
        let vtable = unsafe { *this.cast::<usize>() };
        let all = self.0.read().unwrap_or_else(|e| e.into_inner());
        let original = all.iter().find(|&&(v, _)| v == vtable).map(|&(_, o)| o);
        if original.is_none() {
            tracing::error!(
                vtable,
                "loudness eq: a hook was reached through a vtable it does not know"
            );
        }
        original
    }
}

/// Puts `value` in the read-only word at `at`; what it held, or `None`
/// when the page could not be made writable.
///
/// # Safety
/// `at` is an aligned word of mapped memory.
unsafe fn swap(at: *mut usize, value: usize) -> Option<usize> {
    // Slots share pages: one swap's restore must not land in another's write.
    static PROTECT: Mutex<()> = Mutex::new(());
    let _protect = PROTECT.lock().unwrap_or_else(|e| e.into_inner());
    let size = size_of::<usize>();
    // SAFETY: a plain-data struct, all zeros.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a plain query of `at`'s page.
    if unsafe { VirtualQuery(at.cast(), &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 {
        return None;
    }
    let executable =
        PAGE_EXECUTE | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY;
    let writable = if info.Protect & executable != 0 {
        PAGE_EXECUTE_READWRITE
    } else {
        PAGE_READWRITE
    };
    let mut old = 0;
    // SAFETY: `at`'s page, made writable for the swap and put back after it.
    if unsafe { VirtualProtect(at.cast(), size, writable, &mut old) } == 0 {
        return None;
    }
    // SAFETY: aligned and now writable; other threads may call through it meanwhile.
    let original = unsafe { AtomicUsize::from_ptr(at) }.swap(value, Ordering::SeqCst);
    // SAFETY: as above.
    unsafe { VirtualProtect(at.cast(), size, old, &mut old) };
    Some(original)
}

static DEVICE_HOOKED: AtomicBool = AtomicBool::new(false);
static DEVICE_ACTIVATE_HOOK: Hook = Hook::new();
static CLIENT_STREAM_HOOK: Hook = Hook::new();
static STREAM_BEGIN_HOOK: Hook = Hook::new();
static STREAM_END_HOOK: Hook = Hook::new();
static STREAM_RELEASE_HOOK: Hook = Hook::new();
static STREAM_OBJECT_HOOK: Hook = Hook::new();
static OBJECT_BUFFER_HOOK: Hook = Hook::new();

/// The loudness equalization of each live render stream of a sample format
/// we scale, by stream.
static STREAMS: Mutex<Vec<(usize, Arc<Mutex<Leveler>>)>> = Mutex::new(Vec::new());

thread_local! {
    /// The updates this thread has begun and not ended, the latest last:
    /// each stream with the buffers handed out for it. A buffer belongs to
    /// the latest update, so an update nested in another keeps its own.
    static UPDATES: RefCell<Vec<(usize, Vec<(usize, usize)>)>> = const { RefCell::new(Vec::new()) };
}

fn leveler_of(stream: usize) -> Option<Arc<Mutex<Leveler>>> {
    let all = STREAMS.lock().unwrap_or_else(|e| e.into_inner());
    all.iter()
        .find(|(s, _)| *s == stream)
        .map(|(_, l)| Arc::clone(l))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sample {
    F32,
    I16,
}

impl Sample {
    fn bytes(self) -> usize {
        match self {
            Sample::F32 => 4,
            Sample::I16 => 2,
        }
    }
}

/// The object format of a render stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Format {
    sample: Sample,
    channels: u16,
    rate: u32,
}

/// The level of scaled samples, as a fraction of full scale.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Level {
    peak: f32,
    /// Samples over full scale.
    over: u64,
    samples: u64,
}

impl Level {
    fn add(&mut self, other: Level) {
        self.peak = self.peak.max(other.peak);
        self.over += other.over;
        self.samples += other.samples;
    }
}

/// Reports the level once a second, at debug level.
struct Meter {
    level: Level,
    since: Instant,
}

impl Meter {
    fn new() -> Self {
        Meter {
            level: Level::default(),
            since: Instant::now(),
        }
    }

    fn add(&mut self, level: Level, gain_db: f32) {
        self.level.add(level);
        if self.since.elapsed() < Duration::from_secs(1) {
            return;
        }
        let Level {
            peak,
            over,
            samples,
        } = self.level;
        let peak_db = 20.0 * peak.max(1e-6).log10();
        tracing::debug!(peak_db, gain_db, over, samples, "loudness eq: level");
        *self = Meter::new();
    }
}

/// The part of the way to a new value taken in `seconds`, for a time
/// constant of `time` seconds.
fn smoothing(seconds: f32, time: f32) -> f32 {
    1.0 - (-seconds / time).exp()
}

/// The loudness equalization of one render stream.
struct Leveler {
    format: Format,
    preset: Preset,
    /// The level: a smoothed mean square, summed over the objects.
    power: f32,
    /// The gain, in dB.
    gain_db: f32,
    meter: Meter,
}

impl Leveler {
    fn new(format: Format, preset: Preset) -> Self {
        Leveler {
            format,
            preset,
            power: 0.0,
            gain_db: 0.0,
            meter: Meter::new(),
        }
    }

    /// Moves the gain on by `seconds` of sound of mean square `power` whose
    /// samples reach `peak`; the linear gains to go from and to over them.
    fn step(&mut self, power: f32, peak: f32, seconds: f32) -> (f32, f32) {
        let level_time = if power > self.power {
            LEVEL_ATTACK_TIME
        } else {
            LEVEL_RELEASE_TIME
        };
        self.power += smoothing(seconds, level_time) * (power - self.power);
        let level_db = 10.0 * self.power.max(1e-12).log10();
        let wanted = if level_db < GATE_DB {
            self.gain_db
        } else {
            (self.preset.target_db - level_db).clamp(0.0, self.preset.max_boost_db)
        };
        let time = if wanted < self.gain_db {
            ATTACK_TIME
        } else {
            RELEASE_TIME
        };
        let mut gain_db = self.gain_db + smoothing(seconds, time) * (wanted - self.gain_db);
        if peak > 0.0 {
            gain_db = gain_db.min(20.0 * (CEILING / peak).log10());
        }
        let gain_db = gain_db.max(0.0);
        let linear = |db: f32| 10f32.powf(db / 20.0);
        // Down at once, so no sample of these passes the ceiling; up gradually.
        let from = gain_db.min(self.gain_db);
        self.gain_db = gain_db;
        (linear(from), linear(gain_db))
    }

    /// Scales the buffers of one update.
    ///
    /// # Safety
    /// Each buffer is `(address, bytes)` of writable bytes no one else
    /// touches meanwhile.
    unsafe fn update(&mut self, buffers: &[(usize, usize)]) {
        let Format {
            sample,
            channels,
            rate,
        } = self.format;
        let (mut power, mut peak, mut frames) = (0.0, 0.0f32, 0);
        for &(at, len) in buffers {
            // SAFETY: as the caller says.
            let (sum, p, count) = unsafe { measure(sample, at as *const u8, len) };
            power += sum;
            peak = peak.max(p);
            frames = frames.max(count / usize::from(channels.max(1)));
        }
        if frames == 0 {
            return;
        }
        let seconds = frames as f32 / rate.max(1) as f32;
        let (from, to) = self.step(power / frames as f32, peak, seconds);
        let mut level = Level::default();
        for &(at, len) in buffers {
            // SAFETY: as the caller says.
            level.add(unsafe { scale(sample, from, to, at as *mut u8, len) });
        }
        self.meter.add(level, self.gain_db);
    }
}

#[allow(non_snake_case)]
unsafe extern "system" fn CoCreateInstance(
    clsid: *const c_void,
    outer: *mut c_void,
    context: u32,
    iid: *const c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    type Real = unsafe extern "system" fn(
        *const c_void,
        *mut c_void,
        u32,
        *const c_void,
        *mut *mut c_void,
    ) -> HRESULT;
    let real = crate::modules::files::host!("ole32.dll", "CoCreateInstance": Real);
    // SAFETY: the title's own arguments.
    let hr = unsafe { real(clsid, outer, context, iid, out) };
    // SAFETY: the title's GUIDs; on success `out` holds an enumerator.
    unsafe {
        if hr >= 0
            && is(clsid, &CLSID_MM_DEVICE_ENUMERATOR)
            && is(iid, &IID_MM_DEVICE_ENUMERATOR)
            && !(*out).is_null()
        {
            hook_devices(*out);
        }
    }
    hr
}

/// Hooks `IMMDevice::Activate` through the default render endpoint.
///
/// # Safety
/// `enumerator` is a live `IMMDeviceEnumerator`.
unsafe fn hook_devices(enumerator: *mut c_void) {
    if DEVICE_HOOKED.load(Ordering::Acquire) {
        return;
    }
    type GetDefault = unsafe extern "system" fn(*mut c_void, i32, i32, *mut *mut c_void) -> HRESULT;
    const E_RENDER: i32 = 0;
    const E_CONSOLE: i32 = 0;
    // SAFETY: as the caller says.
    let get: GetDefault =
        unsafe { std::mem::transmute(slot(enumerator, ENUMERATOR_GET_DEFAULT_AUDIO_ENDPOINT)) };
    let mut device = std::ptr::null_mut();
    // SAFETY: as above; `device` takes the endpoint.
    if unsafe { get(enumerator, E_RENDER, E_CONSOLE, &mut device) } < 0 || device.is_null() {
        tracing::warn!("loudness eq: no default audio endpoint to hook");
        return;
    }
    // SAFETY: a live `IMMDevice`, released after.
    let hooked = unsafe {
        let ours = device_activate as *const () as usize;
        let hooked = DEVICE_ACTIVATE_HOOK.install(device, DEVICE_ACTIVATE, ours);
        release(device);
        hooked
    };
    DEVICE_HOOKED.store(hooked, Ordering::Release);
}

unsafe extern "system" fn device_activate(
    this: *mut c_void,
    iid: *const c_void,
    context: u32,
    params: *const c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    type Real = unsafe extern "system" fn(
        *mut c_void,
        *const c_void,
        u32,
        *const c_void,
        *mut *mut c_void,
    ) -> HRESULT;
    // SAFETY: called through the vtable we hooked.
    let Some(real) = (unsafe { DEVICE_ACTIVATE_HOOK.original::<Real>(this) }) else {
        return E_FAIL;
    };
    // SAFETY: the caller's own arguments.
    let hr = unsafe { real(this, iid, context, params, out) };
    // SAFETY: on success `out` holds an object of interface `iid`.
    unsafe {
        if hr >= 0 && is(iid, &IID_SPATIAL_AUDIO_CLIENT) && !(*out).is_null() {
            let client = *out;
            let ours = client_activate_stream as *const () as usize;
            CLIENT_STREAM_HOOK.install(client, CLIENT_ACTIVATE_SPATIAL_AUDIO_STREAM, ours);
        }
    }
    hr
}

unsafe extern "system" fn client_activate_stream(
    this: *mut c_void,
    params: *const c_void,
    iid: *const c_void,
    out: *mut *mut c_void,
) -> HRESULT {
    type Real = unsafe extern "system" fn(
        *mut c_void,
        *const c_void,
        *const c_void,
        *mut *mut c_void,
    ) -> HRESULT;
    // SAFETY: called through the vtable we hooked.
    let Some(real) = (unsafe { CLIENT_STREAM_HOOK.original::<Real>(this) }) else {
        return E_FAIL;
    };
    // SAFETY: the caller's own arguments.
    let hr = unsafe { real(this, params, iid, out) };
    // SAFETY: on success `out` holds an object of interface `iid`; `params`
    // is the activation `PROPVARIANT` the call just took.
    unsafe {
        if hr >= 0 && is(iid, &IID_SPATIAL_AUDIO_RENDER_STREAM) && !(*out).is_null() {
            let stream = *out;
            let format = stream_format(params.cast());
            match format {
                Some(format) => tracing::info!(
                    ?format,
                    preset = ?preset(),
                    "loudness eq on a spatial audio stream"
                ),
                None => tracing::warn!(
                    "loudness eq: a spatial audio stream of another sample format is left as it is"
                ),
            }
            let leveler = format.and_then(|f| preset().map(|p| Leveler::new(f, p)));
            {
                let mut all = STREAMS.lock().unwrap_or_else(|e| e.into_inner());
                all.retain(|&(s, _)| s != stream as usize);
                if let Some(leveler) = leveler {
                    all.push((stream as usize, Arc::new(Mutex::new(leveler))));
                }
            }
            let begin = stream_begin_updating as *const () as usize;
            STREAM_BEGIN_HOOK.install(stream, STREAM_BEGIN_UPDATING_AUDIO_OBJECTS, begin);
            let end = stream_end_updating as *const () as usize;
            STREAM_END_HOOK.install(stream, STREAM_END_UPDATING_AUDIO_OBJECTS, end);
            let release = stream_release as *const () as usize;
            STREAM_RELEASE_HOOK.install(stream, RELEASE, release);
            let object = stream_activate_object as *const () as usize;
            STREAM_OBJECT_HOOK.install(stream, STREAM_ACTIVATE_SPATIAL_AUDIO_OBJECT, object);
        }
    }
    hr
}

unsafe extern "system" fn stream_activate_object(
    this: *mut c_void,
    kind: u32,
    out: *mut *mut c_void,
) -> HRESULT {
    type Real = unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> HRESULT;
    // SAFETY: called through the vtable we hooked.
    let Some(real) = (unsafe { STREAM_OBJECT_HOOK.original::<Real>(this) }) else {
        return E_FAIL;
    };
    // SAFETY: the caller's own arguments.
    let hr = unsafe { real(this, kind, out) };
    // SAFETY: on success `out` holds an `ISpatialAudioObject`.
    unsafe {
        if hr >= 0 && !(*out).is_null() {
            let ours = object_get_buffer as *const () as usize;
            OBJECT_BUFFER_HOOK.install(*out, OBJECT_GET_BUFFER, ours);
        }
    }
    hr
}

unsafe extern "system" fn object_get_buffer(
    this: *mut c_void,
    buffer: *mut *mut u8,
    bytes: *mut u32,
) -> HRESULT {
    type Real = unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32) -> HRESULT;
    // SAFETY: called through the vtable we hooked.
    let Some(real) = (unsafe { OBJECT_BUFFER_HOOK.original::<Real>(this) }) else {
        return E_FAIL;
    };
    // SAFETY: the caller's own arguments.
    let hr = unsafe { real(this, buffer, bytes) };
    if hr >= 0 && !buffer.is_null() && !bytes.is_null() {
        // SAFETY: on success both hold the object's buffer for this update.
        let (at, len) = unsafe { (*buffer as usize, *bytes as usize) };
        if at != 0 {
            UPDATES.with(|u| {
                if let Some((_, pending)) = u.borrow_mut().last_mut()
                    && !pending.iter().any(|&(a, _)| a == at)
                {
                    pending.push((at, len));
                }
            });
        }
    }
    hr
}

unsafe extern "system" fn stream_begin_updating(
    this: *mut c_void,
    dynamic: *mut u32,
    frames: *mut u32,
) -> HRESULT {
    type Real = unsafe extern "system" fn(*mut c_void, *mut u32, *mut u32) -> HRESULT;
    // SAFETY: called through the vtable we hooked.
    let Some(real) = (unsafe { STREAM_BEGIN_HOOK.original::<Real>(this) }) else {
        return E_FAIL;
    };
    // SAFETY: the caller's own arguments.
    let hr = unsafe { real(this, dynamic, frames) };
    UPDATES.with(|u| {
        let mut updates = u.borrow_mut();
        updates.retain(|&(s, _)| s != this as usize);
        if hr >= 0 {
            updates.push((this as usize, Vec::new()));
        }
    });
    hr
}

unsafe extern "system" fn stream_end_updating(this: *mut c_void) -> HRESULT {
    type Real = unsafe extern "system" fn(*mut c_void) -> HRESULT;
    let pending = UPDATES.with(|u| {
        let mut updates = u.borrow_mut();
        let at = updates.iter().position(|&(s, _)| s == this as usize)?;
        Some(updates.remove(at).1)
    });
    if let Some(pending) = pending
        && let Some(leveler) = leveler_of(this as usize)
    {
        let mut leveler = leveler.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: buffers `GetBuffer` handed out for the update this call ends.
        unsafe { leveler.update(&pending) };
    }
    // SAFETY: called through the vtable we hooked.
    let Some(real) = (unsafe { STREAM_END_HOOK.original::<Real>(this) }) else {
        return E_FAIL;
    };
    // SAFETY: the caller's own argument.
    unsafe { real(this) }
}

unsafe extern "system" fn stream_release(this: *mut c_void) -> u32 {
    type Real = unsafe extern "system" fn(*mut c_void) -> u32;
    // SAFETY: called through the vtable we hooked.
    let Some(real) = (unsafe { STREAM_RELEASE_HOOK.original::<Real>(this) }) else {
        return 0;
    };
    // SAFETY: the caller's own argument.
    let left = unsafe { real(this) };
    if left == 0 {
        let mut all = STREAMS.lock().unwrap_or_else(|e| e.into_inner());
        all.retain(|&(s, _)| s != this as usize);
    }
    left
}

/// The object format a stream activation asks for, from its
/// `PROPVARIANT` (a blob of `SpatialAudioObjectRenderStreamActivationParams`,
/// whose first field is the `WAVEFORMATEX`).
///
/// # Safety
/// `params` is null or a valid `PROPVARIANT`.
unsafe fn stream_format(params: *const u8) -> Option<Format> {
    const VT_BLOB: u16 = 65;
    if params.is_null() {
        return None;
    }
    // SAFETY: as the caller says: `vt`, then a `BLOB` at offset 8.
    let (vt, size, data) = unsafe {
        (
            params.cast::<u16>().read_unaligned(),
            params.add(8).cast::<u32>().read_unaligned(),
            params.add(16).cast::<*const u8>().read_unaligned(),
        )
    };
    if vt != VT_BLOB || size < 8 || data.is_null() {
        return None;
    }
    // SAFETY: the blob's first field.
    let format = unsafe { data.cast::<*const u8>().read_unaligned() };
    // SAFETY: the stream's `WAVEFORMATEX`, as the API takes it.
    unsafe { wave_format(format) }
}

/// # Safety
/// `format` is null or a valid `WAVEFORMATEX` (with its extension when it
/// says it has one).
unsafe fn wave_format(format: *const u8) -> Option<Format> {
    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xfffe;
    if format.is_null() {
        return None;
    }
    // SAFETY: as the caller says.
    let (tag, channels, rate, bits, extra) = unsafe {
        (
            format.cast::<u16>().read_unaligned(),
            format.add(2).cast::<u16>().read_unaligned(),
            format.add(4).cast::<u32>().read_unaligned(),
            format.add(14).cast::<u16>().read_unaligned(),
            format.add(16).cast::<u16>().read_unaligned(),
        )
    };
    let tag = match tag {
        // SAFETY: an extensible format's `SubFormat`, 24 bytes in.
        WAVE_FORMAT_EXTENSIBLE if extra >= 22 => unsafe {
            if is(format.add(24).cast(), &SUBTYPE_IEEE_FLOAT) {
                WAVE_FORMAT_IEEE_FLOAT
            } else if is(format.add(24).cast(), &SUBTYPE_PCM) {
                WAVE_FORMAT_PCM
            } else {
                return None;
            }
        },
        tag => tag,
    };
    let sample = match (tag, bits) {
        (WAVE_FORMAT_IEEE_FLOAT, 32) => Sample::F32,
        (WAVE_FORMAT_PCM, 16) => Sample::I16,
        _ => return None,
    };
    Some(Format {
        sample,
        channels,
        rate,
    })
}

/// The sum of squares, the peak and the count of the samples of `bytes`
/// bytes at `at`, as fractions of full scale; samples that are not finite
/// are counted but not measured.
///
/// # Safety
/// `at` points at `bytes` readable bytes.
unsafe fn measure(sample: Sample, at: *const u8, bytes: usize) -> (f32, f32, usize) {
    let (mut sum, mut peak, mut count) = (0.0f32, 0.0f32, 0);
    let mut meet = |v: f32| {
        count += 1;
        if v.is_finite() {
            sum += v * v;
            peak = peak.max(v.abs());
        }
    };
    match sample {
        Sample::F32 if at.align_offset(4) == 0 => {
            // SAFETY: as the caller says, aligned.
            let all = unsafe { std::slice::from_raw_parts(at.cast::<f32>(), bytes / 4) };
            all.iter().for_each(|&s| meet(s));
        }
        Sample::I16 if at.align_offset(2) == 0 => {
            // SAFETY: as the caller says, aligned.
            let all = unsafe { std::slice::from_raw_parts(at.cast::<i16>(), bytes / 2) };
            all.iter().for_each(|&s| meet(f32::from(s) / 32768.0));
        }
        _ => {}
    }
    (sum, peak, count)
}

/// Multiplies the samples of `bytes` bytes at `at` by a gain going from
/// `from` to `to` over them; their level after.
///
/// # Safety
/// `at` points at `bytes` writable bytes no one else touches meanwhile.
unsafe fn scale(sample: Sample, from: f32, to: f32, at: *mut u8, bytes: usize) -> Level {
    let mut level = Level::default();
    let mut meet = |v: f32| {
        let v = v.abs();
        level.peak = level.peak.max(v);
        level.over += u64::from(v > 1.0);
        level.samples += 1;
    };
    let n = (bytes / sample.bytes()).max(1) as f32;
    let gain = |i: usize| from + (to - from) * (i + 1) as f32 / n;
    match sample {
        Sample::F32 if at.align_offset(4) == 0 => {
            // SAFETY: as the caller says, aligned.
            let all = unsafe { std::slice::from_raw_parts_mut(at.cast::<f32>(), bytes / 4) };
            for (i, s) in all.iter_mut().enumerate() {
                *s *= gain(i);
                meet(*s);
            }
        }
        Sample::I16 if at.align_offset(2) == 0 => {
            // SAFETY: as the caller says, aligned.
            let all = unsafe { std::slice::from_raw_parts_mut(at.cast::<i16>(), bytes / 2) };
            for (i, s) in all.iter_mut().enumerate() {
                let v = f32::from(*s) * gain(i);
                meet(v / 32768.0);
                // (`as` saturates.)
                *s = v.round() as i16;
            }
        }
        _ => {}
    }
    level
}

#[cfg(test)]
mod tests {
    use super::*;

    const HIGH: Preset = Preset {
        max_boost_db: 6.0,
        target_db: -18.0,
    };

    #[test]
    fn the_preset_is_read() {
        assert_eq!(parse_preset("high"), Ok(Some(HIGH)));
        assert_eq!(parse_preset(" Low "), Ok(parse_preset("low").unwrap()));
        assert!(parse_preset("medium").unwrap().is_some());
        assert_eq!(parse_preset(""), Ok(None));
        assert_eq!(parse_preset("off"), Ok(None));
        assert_eq!(parse_preset("2"), Err(()));
    }

    #[test]
    fn guids_are_the_documented_ones() {
        use larp_gpu::object::guid_text;
        for (id, text) in [
            (
                CLSID_MM_DEVICE_ENUMERATOR,
                "bcde0395-e52f-467c-8e3d-c4579291692e",
            ),
            (
                IID_MM_DEVICE_ENUMERATOR,
                "a95664d2-9614-4f35-a746-de8db63617e6",
            ),
            (
                IID_SPATIAL_AUDIO_CLIENT,
                "bbf8e066-aaaa-49be-9a4d-fd2a858ea27f",
            ),
            (
                IID_SPATIAL_AUDIO_RENDER_STREAM,
                "bab5f473-b423-477b-85f5-b5a332a04153",
            ),
            (SUBTYPE_PCM, "00000001-0000-0010-8000-00aa00389b71"),
            (SUBTYPE_IEEE_FLOAT, "00000003-0000-0010-8000-00aa00389b71"),
        ] {
            assert_eq!(guid_text(&id), text);
        }
    }

    fn wave(tag: u16, bits: u16, sub: Option<[u8; 16]>) -> Vec<u8> {
        let mut w = vec![0u8; 40];
        w[0..2].copy_from_slice(&tag.to_le_bytes());
        w[2..4].copy_from_slice(&2u16.to_le_bytes());
        w[4..8].copy_from_slice(&48000u32.to_le_bytes());
        w[14..16].copy_from_slice(&bits.to_le_bytes());
        if let Some(sub) = sub {
            w[16..18].copy_from_slice(&22u16.to_le_bytes());
            w[24..40].copy_from_slice(&sub);
        }
        w
    }

    #[test]
    fn sample_formats_are_told() {
        // SAFETY: a whole extensible format.
        let f = |w: Vec<u8>| unsafe { wave_format(w.as_ptr()) }.map(|f| f.sample);
        assert_eq!(
            // SAFETY: as above.
            unsafe { wave_format(wave(3, 32, None).as_ptr()) },
            Some(Format {
                sample: Sample::F32,
                channels: 2,
                rate: 48000
            })
        );
        assert_eq!(f(wave(3, 32, None)), Some(Sample::F32));
        assert_eq!(f(wave(1, 16, None)), Some(Sample::I16));
        assert_eq!(f(wave(1, 24, None)), None);
        assert_eq!(
            f(wave(0xfffe, 32, Some(SUBTYPE_IEEE_FLOAT))),
            Some(Sample::F32)
        );
        assert_eq!(f(wave(0xfffe, 16, Some(SUBTYPE_PCM))), Some(Sample::I16));
        assert_eq!(f(wave(0xfffe, 32, Some([7; 16]))), None);
        // SAFETY: null is allowed.
        assert_eq!(unsafe { wave_format(std::ptr::null()) }, None);
    }

    #[test]
    fn the_stream_format_is_found_in_its_activation() {
        let format = wave(3, 32, None);
        let blob: [usize; 4] = [format.as_ptr() as usize, 0, 0, 0];
        let mut variant = [0u8; 24];
        variant[0..2].copy_from_slice(&65u16.to_le_bytes());
        variant[8..12].copy_from_slice(&(size_of_val(&blob) as u32).to_le_bytes());
        variant[16..24].copy_from_slice(&(blob.as_ptr() as usize).to_le_bytes());
        // SAFETY: a `PROPVARIANT` blob of the format, both alive.
        assert_eq!(
            unsafe { stream_format(variant.as_ptr()) }.map(|f| f.sample),
            Some(Sample::F32)
        );
        variant[0] = 0;
        // SAFETY: as above.
        assert_eq!(unsafe { stream_format(variant.as_ptr()) }, None);
    }

    #[test]
    fn samples_are_scaled() {
        let mut f = [0.25f32, -0.5, 0.8];
        let (at, n) = (f.as_mut_ptr().cast(), size_of_val(&f));
        // SAFETY: the array's own bytes.
        let level = unsafe { scale(Sample::F32, 2.0, 2.0, at, n) };
        assert_eq!(f, [0.5, -1.0, 1.6]);
        assert_eq!(
            level,
            Level {
                peak: 1.6,
                over: 1,
                samples: 3
            }
        );
        let mut i = [1000i16, -1000, 30000, -30000];
        let (at, n) = (i.as_mut_ptr().cast(), size_of_val(&i));
        // SAFETY: as above.
        let level = unsafe { scale(Sample::I16, 1.5, 1.5, at, n) };
        assert_eq!(i, [1500, -1500, i16::MAX, i16::MIN]);
        assert_eq!((level.over, level.samples), (2, 4));
        let mut i = [3i16, -3];
        let (at, n) = (i.as_mut_ptr().cast(), size_of_val(&i));
        // SAFETY: as above.
        unsafe { scale(Sample::I16, 1.5, 1.5, at, n) };
        assert_eq!(i, [5, -5]);
        let mut ramp = [1.0f32; 4];
        let (at, n) = (ramp.as_mut_ptr().cast(), size_of_val(&ramp));
        // SAFETY: as above.
        unsafe { scale(Sample::F32, 1.0, 2.0, at, n) };
        assert_eq!(ramp, [1.25, 1.5, 1.75, 2.0]);
    }

    #[test]
    fn samples_that_are_not_finite_are_not_measured() {
        let f = [0.5f32, f32::NAN, f32::INFINITY, -0.25];
        // SAFETY: the array's own bytes.
        let (sum, peak, count) = unsafe { measure(Sample::F32, f.as_ptr().cast(), 16) };
        assert_eq!((sum, peak, count), (0.3125, 0.5, 4));
        let mut l = leveler();
        let mut buffer = vec![0.01f32; 480];
        buffer[7] = f32::NAN;
        let buffers = [(buffer.as_mut_ptr() as usize, buffer.len() * 4)];
        for _ in 0..100 {
            // SAFETY: the vector's own bytes.
            unsafe { l.update(&buffers) };
        }
        assert!(
            l.power.is_finite() && l.gain_db > 0.0,
            "{} {}",
            l.power,
            l.gain_db
        );
    }

    unsafe extern "system" fn host_begin(_: *mut c_void, _: *mut u32, _: *mut u32) -> HRESULT {
        0
    }

    unsafe extern "system" fn host_end(_: *mut c_void) -> HRESULT {
        0
    }

    unsafe extern "system" fn host_release(_: *mut c_void) -> u32 {
        0
    }

    /// The buffer the stand-in object's `GetBuffer` hands out.
    static HOST_BUFFER: AtomicUsize = AtomicUsize::new(0);

    unsafe extern "system" fn host_get_buffer(
        _: *mut c_void,
        buffer: *mut *mut u8,
        bytes: *mut u32,
    ) -> HRESULT {
        // SAFETY: the caller's out parameters.
        unsafe {
            *buffer = HOST_BUFFER.load(Ordering::SeqCst) as *mut u8;
            *bytes = 16;
        }
        0
    }

    #[test]
    fn only_buffers_of_a_whole_update_are_scaled_once() {
        let mut stream_vtable = Box::new([0usize; 11]);
        stream_vtable[RELEASE] = host_release as *const () as usize;
        stream_vtable[STREAM_BEGIN_UPDATING_AUDIO_OBJECTS] = host_begin as *const () as usize;
        stream_vtable[STREAM_END_UPDATING_AUDIO_OBJECTS] = host_end as *const () as usize;
        let mut object_vtable = Box::new([0usize; 4]);
        object_vtable[OBJECT_GET_BUFFER] = host_get_buffer as *const () as usize;
        let mut stream_object = stream_vtable.as_ptr() as usize;
        let mut other_object = stream_vtable.as_ptr() as usize;
        let mut object_object = object_vtable.as_ptr() as usize;
        let stream = (&raw mut stream_object).cast::<c_void>();
        let other = (&raw mut other_object).cast::<c_void>();
        let object = (&raw mut object_object).cast::<c_void>();
        for s in [stream, other] {
            let mut l = leveler();
            l.power = 1e-4;
            l.gain_db = HIGH.max_boost_db;
            STREAMS
                .lock()
                .unwrap()
                .push((s as usize, Arc::new(Mutex::new(l))));
        }
        let mut samples = [0.01f32; 4];
        HOST_BUFFER.store(samples.as_mut_ptr() as usize, Ordering::SeqCst);
        let (mut at, mut len) = (std::ptr::null_mut(), 0);
        // SAFETY: stand-in objects whose vtables have the slots used, alive
        // throughout; `samples` is the buffer they hand out.
        unsafe {
            let begin = stream_begin_updating as *const () as usize;
            assert!(STREAM_BEGIN_HOOK.install(stream, STREAM_BEGIN_UPDATING_AUDIO_OBJECTS, begin));
            let end = stream_end_updating as *const () as usize;
            assert!(STREAM_END_HOOK.install(stream, STREAM_END_UPDATING_AUDIO_OBJECTS, end));
            let release = stream_release as *const () as usize;
            assert!(STREAM_RELEASE_HOOK.install(stream, RELEASE, release));
            let get = object_get_buffer as *const () as usize;
            assert!(OBJECT_BUFFER_HOOK.install(object, OBJECT_GET_BUFFER, get));
            let null = std::ptr::null_mut();

            // Outside an update: not kept.
            object_get_buffer(object, &mut at, &mut len);
            stream_end_updating(stream);
            assert_eq!(samples, [0.01; 4]);

            // Handed out twice in one update: scaled once.
            stream_begin_updating(stream, null, null);
            object_get_buffer(object, &mut at, &mut len);
            object_get_buffer(object, &mut at, &mut len);
            stream_end_updating(stream);
            let gain = 10f32.powf(HIGH.max_boost_db / 20.0);
            assert!((samples[0] / 0.01 - gain).abs() < 0.01, "{}", samples[0]);

            // An update left without its end: not scaled by the next one's.
            samples = [0.01; 4];
            stream_begin_updating(stream, null, null);
            object_get_buffer(object, &mut at, &mut len);
            stream_begin_updating(stream, null, null);
            stream_end_updating(stream);
            assert_eq!(samples, [0.01; 4]);

            // An update of another stream nested in it: each scales its own.
            samples = [0.01; 4];
            let mut inner = [0.01f32; 4];
            stream_begin_updating(stream, null, null);
            stream_begin_updating(other, null, null);
            HOST_BUFFER.store(inner.as_mut_ptr() as usize, Ordering::SeqCst);
            object_get_buffer(object, &mut at, &mut len);
            stream_end_updating(other);
            HOST_BUFFER.store(samples.as_mut_ptr() as usize, Ordering::SeqCst);
            object_get_buffer(object, &mut at, &mut len);
            stream_end_updating(stream);
            assert!((samples[0] / 0.01 - gain).abs() < 0.01, "{}", samples[0]);
            assert!((inner[0] / 0.01 - gain).abs() < 0.01, "{}", inner[0]);

            // Released for good: forgotten.
            stream_release(stream);
            stream_release(other);
        }
        assert!(leveler_of(stream as usize).is_none());
        assert!(leveler_of(other as usize).is_none());
    }

    fn leveler() -> Leveler {
        let format = Format {
            sample: Sample::F32,
            channels: 1,
            rate: 48000,
        };
        Leveler::new(format, HIGH)
    }

    /// Runs `leveler` for `seconds` of 10 ms updates of steady sound.
    fn run(leveler: &mut Leveler, power: f32, peak: f32, seconds: f32) {
        for _ in 0..(seconds / 0.01) as usize {
            leveler.step(power, peak, 0.01);
        }
    }

    #[test]
    fn quiet_sound_is_raised_by_at_most_the_boost() {
        let mut l = leveler();
        // -40 dBFS: 22 dB under the target.
        run(&mut l, 1e-4, 0.01, 10.0);
        assert!((l.gain_db - HIGH.max_boost_db).abs() < 0.1, "{}", l.gain_db);
        // -20 dBFS: 2 dB under the target.
        run(&mut l, 0.01, 0.1, 2.0);
        assert!((l.gain_db - 2.0).abs() < 0.1, "{}", l.gain_db);
    }

    #[test]
    fn loud_sound_is_not_raised() {
        let mut l = leveler();
        run(&mut l, 0.1, 0.5, 5.0);
        assert_eq!(l.gain_db, 0.0);
    }

    #[test]
    fn a_loud_peak_lowers_the_gain_at_once() {
        let mut l = leveler();
        run(&mut l, 1e-4, 0.01, 10.0);
        let (from, to) = l.step(1e-4, 0.5, 0.01);
        assert_eq!(from, to);
        assert!(0.5 * to <= CEILING, "{to}");
        // Over the ceiling already: left as the title made it.
        assert_eq!(l.step(1e-4, 0.95, 0.01), (1.0, 1.0));
    }

    #[test]
    fn sound_under_the_gate_is_not_raised() {
        let mut l = leveler();
        // -70 dBFS.
        run(&mut l, 1e-7, 0.001, 10.0);
        assert_eq!(l.gain_db, 0.0);
    }

    #[test]
    fn loud_sound_after_quiet_is_not_raised_for_long() {
        let mut l = leveler();
        run(&mut l, 1e-4, 0.01, 10.0);
        // -10 dBFS, peaks at -6 dBFS.
        run(&mut l, 0.1, 0.5, 0.2);
        assert!(l.gain_db < 0.5, "{}", l.gain_db);
    }

    #[test]
    fn an_update_scales_all_its_buffers_alike() {
        let mut l = leveler();
        let (mut a, mut b) = (vec![0.0f32; 480], vec![0.0f32; 480]);
        for _ in 0..1000 {
            a.fill(0.01);
            b.fill(-0.005);
            let buffers = [
                (a.as_mut_ptr() as usize, a.len() * 4),
                (b.as_mut_ptr() as usize, b.len() * 4),
            ];
            // SAFETY: both vectors' own bytes.
            unsafe { l.update(&buffers) };
        }
        let gain = 10f32.powf(HIGH.max_boost_db / 20.0);
        assert!((a[0] / 0.01 - gain).abs() < 0.01, "{}", a[0]);
        assert_eq!(a[0] / 0.01, b[0] / -0.005);
    }

    /// The time one update takes on the audio thread, per sample format and
    /// object count, for 10 ms buffers at 48 kHz:
    /// `cargo test --release -p larp-hle loudness_eq_cost -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn loudness_eq_cost() {
        const RATE: u32 = 48000;
        const FRAMES: usize = 480;
        const UPDATES: u32 = 20_000;
        let block = FRAMES as f64 / f64::from(RATE);
        for sample in [Sample::F32, Sample::I16] {
            for objects in [1, 8, 32] {
                let source: Vec<Vec<u8>> = (0..objects)
                    .map(|o| {
                        (0..FRAMES)
                            .flat_map(|i| {
                                let v = 0.05 * ((i + 37 * o) as f32 * 0.03).sin();
                                match sample {
                                    Sample::F32 => v.to_le_bytes().to_vec(),
                                    Sample::I16 => ((v * 32767.0) as i16).to_le_bytes().to_vec(),
                                }
                            })
                            .collect()
                    })
                    .collect();
                let mut buffers: Vec<Vec<u64>> = (0..objects)
                    .map(|_| vec![0u64; FRAMES * sample.bytes() / 8])
                    .collect();
                let list: Vec<(usize, usize)> = buffers
                    .iter_mut()
                    .map(|b| (b.as_mut_ptr() as usize, FRAMES * sample.bytes()))
                    .collect();
                let format = Format {
                    sample,
                    channels: 1,
                    rate: RATE,
                };
                let mut l = Leveler::new(format, HIGH);
                let mut spent = Duration::ZERO;
                for _ in 0..UPDATES {
                    for (&(at, len), s) in list.iter().zip(&source) {
                        // SAFETY: the buffer's own bytes, as long as `s`.
                        unsafe { std::ptr::copy_nonoverlapping(s.as_ptr(), at as *mut u8, len) };
                    }
                    let start = Instant::now();
                    // SAFETY: the buffers' own bytes.
                    unsafe { l.update(std::hint::black_box(&list)) };
                    spent += start.elapsed();
                }
                let per = spent / UPDATES;
                let share = per.as_secs_f64() / block * 100.0;
                println!(
                    "{sample:?} {objects:>2} objects x {FRAMES} frames: {:>7.2} us per update, {share:.3}% of its {:.0} ms",
                    per.as_secs_f64() * 1e6,
                    block * 1e3,
                );
            }
        }
    }

    unsafe extern "system" fn host_get(_: *mut c_void) -> u32 {
        7
    }

    unsafe extern "system" fn our_get(_: *mut c_void) -> u32 {
        9
    }

    #[test]
    fn a_vtable_slot_is_hooked_once() {
        let vtable: Box<[usize; 4]> = Box::new([0, 0, 0, host_get as *const () as usize]);
        let mut object = vtable.as_ptr() as usize;
        let this = (&raw mut object).cast::<c_void>();
        let hook = Hook::new();
        // SAFETY: a stand-in object whose vtable has 4 slots, alive throughout.
        unsafe {
            assert!(hook.install(this, 3, our_get as *const () as usize));
            assert!(hook.install(this, 3, our_get as *const () as usize));
            assert_eq!(slot(this, 3), our_get as *const () as usize);
            assert_eq!(hook.address(this), Some(host_get as *const () as usize));
        }
        assert_eq!(hook.0.read().unwrap().len(), 1);
    }
}
