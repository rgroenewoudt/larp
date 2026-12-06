//! HDR10 presentation (`LARP_HDR=1`): the display's luminance for the
//! title's `XDisplayTryEnableHdrMode`, and the swap chain's colour space
//! from the colour space of the scene plane the title presents.
//!
//! The display is asked once, the first time it is needed: a change of
//! Windows HDR or of the display applies at the next start.
//!
//! With HDR on, the title presents its interface as an SDR plane (colour
//! space 0) and the scene as an HDR10 plane (colour space 12): the scene is
//! shown under the interface (`crate::queue`), and the swap chain is in
//! HDR10 while the scene plane is.
//!
//! The settings' `hdr`, `hdr_paper_white` and `hdr_peak_nits` rows (F10 and
//! `settings.ini`) ask for the same things as the variables. A variable
//! wins over its row, and that is decided in one place for all three:
//! `larp_hle::settings` gives the `ask_*` functions here the variable's
//! value where one is set, else the row's. What was asked is then taken
//! first for all three ([`hdr_wanted`], [`nits_wanted`]); the variable is
//! read here only with nothing asked (a value the settings do not take,
//! the old `DARNER_*` names).
//!
//! Ported from Darner (`host/hdr.rs`) and ReVIctory (`host/hdr.rs`),
//! GPL-3.0-or-later.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, AtomicU32, Ordering};

use windows::Win32::Foundation::{LUID, POINT};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_COLOR_SPACE_TYPE, DXGI_FORMAT, DXGI_FORMAT_R10G10B10A2_UNORM,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_OUTPUT_DESC1, DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT, IDXGIFactory1,
    IDXGIOutput, IDXGIOutput6, IDXGISwapChain3,
};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};
use windows::core::Interface;

static HDR_ACTIVE: AtomicBool = AtomicBool::new(false);

/// What the settings ask of HDR10 output: 0 nothing, 1 off, 2 on.
static HDR_ASKED: AtomicU8 = AtomicU8::new(0);
/// The paper white the settings ask for, as an `f32`'s bits; 0 nothing.
static PAPER_WHITE_ASKED: AtomicU32 = AtomicU32::new(0);
/// The peak luminance the settings ask for, as an `f32`'s bits; 0 nothing
/// (the display's own).
static MAX_NITS_ASKED: AtomicU32 = AtomicU32::new(0);

/// The settings' `hdr` row: on, off, or `None` for the layer's default
/// (the variable, else off). The swap chain's colour space is chosen once
/// ([`display_info`]), so it is for the next start.
pub fn ask_hdr(on: Option<bool>) {
    HDR_ASKED.store(
        match on {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        Ordering::Relaxed,
    );
}

/// The settings' `hdr_paper_white` row, in nits; `None` for the default
/// (the variable, else Windows' SDR content brightness, else 203). Live:
/// the composer reads it at every present.
pub fn ask_paper_white(nits: Option<f32>) {
    PAPER_WHITE_ASKED.store(asked_bits(nits, PAPER_WHITE_RANGE), Ordering::Relaxed);
}

/// The settings' `hdr_peak_nits` row: the peak luminance the title is told
/// the display has, which its own tone mapping aims at; `None` for the
/// display's own (the variable, else what DXGI reports). Read once
/// ([`display_info`]), so it is for the next start.
pub fn ask_max_nits(nits: Option<f32>) {
    MAX_NITS_ASKED.store(asked_bits(nits, MAX_NITS_RANGE), Ordering::Relaxed);
}

const PAPER_WHITE_RANGE: (f32, f32) = (80.0, 500.0);
const MAX_NITS_RANGE: (f32, f32) = (200.0, 10_000.0);

/// A value asked for as kept in its atomic: within `range`, 0 for none or
/// one that is not a number.
fn asked_bits(nits: Option<f32>, range: (f32, f32)) -> u32 {
    match nits {
        Some(v) if v.is_finite() => v.clamp(range.0, range.1).to_bits(),
        _ => 0,
    }
}

/// What [`asked_bits`] kept.
fn asked_nits(bits: u32) -> Option<f32> {
    (bits != 0).then(|| f32::from_bits(bits))
}

/// A number of nits: what the settings ask (the variable's value where one
/// is set, else the row's), else the variable as read here, as
/// [`hdr_wanted`] decides on and off.
fn nits_wanted(asked: Option<f32>, env: Option<f32>) -> Option<f32> {
    asked.or(env)
}

/// The peak a `LARP_HDR_MAX_NITS` value gives: none for one that is not a
/// number, else the number within 200..=10000.
fn env_max_nits(value: Option<&str>) -> Option<f32> {
    value
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .map(|n| n.clamp(MAX_NITS_RANGE.0, MAX_NITS_RANGE.1))
}

/// Whether HDR10 output is on: what the settings ask (0 nothing, 1 off,
/// 2 on), else the variable.
fn hdr_wanted(asked: u8, env_on: bool) -> bool {
    match asked {
        1 => false,
        2 => true,
        _ => env_on,
    }
}

/// Whether HDR10 output was opted in, by `LARP_HDR=1` or the settings'
/// `hdr` row.
pub fn hdr_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    let env_on = *ON.get_or_init(|| {
        std::env::var("LARP_HDR").is_ok_and(|v| asked_on(&v))
            || std::env::var("DARNER_HDR").is_ok_and(|v| asked_on(&v))
    });
    hdr_wanted(HDR_ASKED.load(Ordering::Relaxed), env_on)
}

/// Whether a `LARP_HDR` value asks for HDR10: `1`, the spaces around it
/// left out (a cmd line's `set LARP_HDR=1 && ...` leaves `1 `, which kept
/// HDR off with nothing said), as `LARP_HDR_PAPER_WHITE` is read.
fn asked_on(value: &str) -> bool {
    value.trim() == "1"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_settings_row_has_the_last_word_on_hdr_and_nothing_asked_leaves_the_variable() {
        assert!(!hdr_wanted(0, false), "off by default");
        assert!(hdr_wanted(0, true));
        assert!(!hdr_wanted(1, true));
        assert!(hdr_wanted(2, false));
    }

    #[test]
    fn on_off_paper_white_and_peak_are_decided_the_same_way() {
        // What the settings ask goes first for each (they hand over the
        // variable's value where one is set), the variable read here last.
        assert_eq!(nits_wanted(Some(203.0), Some(150.0)), Some(203.0));
        assert_eq!(nits_wanted(None, Some(150.0)), Some(150.0));
        assert_eq!(nits_wanted(None, None), None);
        for (asked, env) in [(Some(true), false), (Some(false), true), (None, true), (None, false)] {
            let code = match asked {
                None => 0,
                Some(false) => 1,
                Some(true) => 2,
            };
            let nits = nits_wanted(asked.map(|on| if on { 1.0 } else { 0.0 }), Some(if env { 1.0 } else { 0.0 }));
            assert_eq!(hdr_wanted(code, env), nits == Some(1.0), "asked {asked:?}, variable {env}");
        }
    }

    #[test]
    fn the_peak_variable_is_a_number_within_its_range_or_nothing() {
        assert_eq!(env_max_nits(None), None);
        assert_eq!(env_max_nits(Some("bright")), None);
        assert_eq!(env_max_nits(Some("NaN")), None);
        assert_eq!(env_max_nits(Some(" 1450 ")), Some(1450.0));
        assert_eq!(env_max_nits(Some("50")), Some(200.0));
        assert_eq!(env_max_nits(Some("99999")), Some(10_000.0));
    }

    #[test]
    fn the_hdr_row_is_kept_as_asked_for_the_one_read_at_the_titles_question() {
        // `larp_hle::settings::load` asks before a title thread runs; the
        // title's question (`display_info`) reads this once.
        ask_hdr(Some(true));
        assert_eq!(HDR_ASKED.load(Ordering::Relaxed), 2);
        ask_hdr(Some(false));
        assert_eq!(HDR_ASKED.load(Ordering::Relaxed), 1);
        ask_hdr(None);
        assert_eq!(HDR_ASKED.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_value_asked_for_is_kept_within_its_range_and_none_is_none() {
        assert_eq!(asked_nits(asked_bits(None, PAPER_WHITE_RANGE)), None);
        assert_eq!(asked_nits(asked_bits(Some(f32::NAN), PAPER_WHITE_RANGE)), None);
        assert_eq!(asked_nits(asked_bits(Some(203.0), PAPER_WHITE_RANGE)), Some(203.0));
        assert_eq!(asked_nits(asked_bits(Some(20.0), PAPER_WHITE_RANGE)), Some(80.0));
        assert_eq!(asked_nits(asked_bits(Some(900.0), PAPER_WHITE_RANGE)), Some(500.0));
        assert_eq!(asked_nits(asked_bits(Some(1500.0), MAX_NITS_RANGE)), Some(1500.0));
        assert_eq!(asked_nits(asked_bits(Some(50.0), MAX_NITS_RANGE)), Some(200.0));
        assert_eq!(asked_nits(asked_bits(Some(1e9), MAX_NITS_RANGE)), Some(10_000.0));
    }

    #[test]
    fn the_paper_white_variable_is_a_number_within_its_range_or_nothing() {
        assert_eq!(env_paper_white(None), None);
        assert_eq!(env_paper_white(Some("abc")), None);
        assert_eq!(env_paper_white(Some("NaN")), None);
        assert_eq!(env_paper_white(Some(" 203 ")), Some(203.0));
        assert_eq!(env_paper_white(Some("50")), Some(80.0));
        assert_eq!(env_paper_white(Some("2000")), Some(500.0));
    }

    #[test]
    fn hdr_is_asked_for_by_1_with_spaces_around_it() {
        // `set LARP_HDR=1 && larp.exe ...` in cmd leaves `1 `.
        for v in ["1", "1 ", " 1", "\t1\r\n"] {
            assert!(asked_on(v), "{v:?} asks for HDR");
        }
        for v in ["", "0", " 0 ", "10", "on"] {
            assert!(!asked_on(v), "{v:?} does not");
        }
    }

    #[test]
    fn the_status_says_what_is_shown_and_why_not() {
        use DisplayHdr::*;
        assert_eq!(status_of(false, false, true, Off), None);
        assert_eq!(status_of(true, true, false, On(1000)), Some("status.hdr_active"));
        assert_eq!(status_of(true, false, true, On(1000)), Some("status.hdr_refused"));
        assert_eq!(status_of(true, false, false, Off), Some("status.hdr_windows_off"));
        assert_eq!(status_of(true, false, false, Unable), Some("status.hdr_unable"));
        assert_eq!(status_of(true, false, false, On(1000)), Some("status.hdr_waiting"));
    }

    #[test]
    fn the_primary_display_is_picked_then_one_in_hdr_then_the_first() {
        // (Whether the one wanted, whether in HDR.)
        let pick = |all: &[(bool, bool)]| pick_output(all, |d| d.0, |d| d.1);
        assert_eq!(pick(&[(false, true), (true, false)]), Some(1));
        assert_eq!(pick(&[(false, false), (false, true), (false, true)]), Some(1));
        assert_eq!(pick(&[(false, false), (false, false)]), Some(0));
        assert_eq!(pick(&[]), None);
    }

    #[test]
    fn windows_advanced_colour_bits_say_what_the_display_does() {
        assert_eq!(advanced_colour(0b011, 999.6), DisplayHdr::On(1000));
        assert_eq!(advanced_colour(0b001, 1000.0), DisplayHdr::Off);
        assert_eq!(advanced_colour(0b111, 1000.0), DisplayHdr::Off);
        assert_eq!(advanced_colour(0b1011, 1000.0), DisplayHdr::Off);
        assert_eq!(advanced_colour(0b110, 1000.0), DisplayHdr::Unable);
        assert_eq!(advanced_colour(0, 1000.0), DisplayHdr::Unable);
    }

    #[test]
    fn the_windows_white_level_is_80_nits_a_thousand() {
        assert_eq!(white_level_nits(1000), Some(80.0));
        assert_eq!(white_level_nits(2500), Some(200.0));
        assert_eq!(white_level_nits(6000), Some(480.0));
        assert_eq!(white_level_nits(9000), Some(500.0));
        assert_eq!(white_level_nits(0), None);
    }

    #[test]
    fn missing_luminance_gets_a_fallback() {
        assert_eq!(luminance([0.0, 0.0, f32::NAN]), [0.001, 1000.0, 1000.0]);
        assert_eq!(luminance([0.05, 800.0, 400.0]), [0.05, 800.0, 400.0]);
    }

    #[test]
    fn the_scene_plane_picks_the_colour_space() {
        let pq = DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
        let sdr = DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709;
        let ten = DXGI_FORMAT_R10G10B10A2_UNORM;
        assert_eq!(color_space_for(true, ten, 12), pq);
        assert_eq!(color_space_for(true, ten, 0), sdr);
        assert_eq!(color_space_for(false, ten, 12), sdr);
        assert_eq!(color_space_for(true, DXGI_FORMAT(28), 12), sdr);
    }
}

/// Whether the swap chain is currently presenting in HDR10 (PQ / BT.2020).
pub fn hdr_active() -> bool {
    HDR_ACTIVE.load(Ordering::Relaxed)
}

/// The colour space of the scene plane of the title's last present
/// (`crate::queue`), a `DXGI_COLOR_SPACE_TYPE`.
static PLANE_COLOR_SPACE: AtomicU32 = AtomicU32::new(0);

pub(crate) fn set_plane_color_space(color_space: u32) {
    PLANE_COLOR_SPACE.store(color_space, Ordering::Relaxed);
}

/// Whether the scene plane of the title's last present is HDR10 (PQ).
pub(crate) fn scene_pq() -> bool {
    PLANE_COLOR_SPACE.load(Ordering::Relaxed) == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020.0 as u32
}

/// What the display can do and does about HDR.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DisplayHdr {
    /// Windows HDR is on for it; its peak in nits.
    On(u32),
    /// It can do HDR, but HDR is off in Windows.
    Off,
    /// It cannot do HDR.
    Unable,
    /// Windows did not say.
    Unknown,
}

/// What the display was found to be, the one time it is asked.
struct Display {
    /// Its colour space and `[min, max, max_full_frame]` luminance as DXGI
    /// gives them.
    output: Option<(DXGI_COLOR_SPACE_TYPE, [f32; 3])>,
    state: DisplayHdr,
    /// Windows' SDR content brightness for it, in nits.
    sdr_white: Option<f32>,
}

/// The display the game starts on (the primary one), asked once.
fn display() -> &'static Display {
    static DISPLAY: OnceLock<Display> = OnceLock::new();
    DISPLAY.get_or_init(|| {
        // SAFETY: a plain query.
        let monitor = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
        // SAFETY: a plain factory for asking about displays.
        let desc = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }
            .ok()
            .and_then(|factory| output_desc(&factory, |d| d.Monitor == monitor));
        let target = desc.as_ref().and_then(|d| display_target(&d.DeviceName));
        let state = match (desc, target) {
            (Some(d), Some((adapter, id))) => advanced_colour_bits(adapter, id)
                .map_or(DisplayHdr::Unknown, |bits| advanced_colour(bits, d.MaxLuminance)),
            _ => DisplayHdr::Unknown,
        };
        let sdr_white = target.and_then(|(adapter, id)| sdr_white_level(adapter, id)).and_then(white_level_nits);
        match &desc {
            Some(d) => tracing::info!(
                color_space = d.ColorSpace.0,
                min_nits = d.MinLuminance,
                max_nits = d.MaxLuminance,
                max_full_nits = d.MaxFullFrameLuminance,
                primary = d.Monitor == monitor,
                ?state,
                ?sdr_white,
                "HDR: the display, queried via DXGI"
            ),
            None => tracing::warn!("HDR: the display could not be asked about HDR"),
        }
        let output = desc.map(|d| (d.ColorSpace, [d.MinLuminance, d.MaxLuminance, d.MaxFullFrameLuminance]));
        Display { output, state, sdr_white }
    })
}

/// What the display the game starts on can do and does about HDR.
fn display_hdr() -> DisplayHdr {
    display().state
}

/// The paper white a `LARP_HDR_PAPER_WHITE` value gives: none for one that
/// is not a number, else the number within 80..=500.
fn env_paper_white(value: Option<&str>) -> Option<f32> {
    value
        .and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(PAPER_WHITE_RANGE.0, PAPER_WHITE_RANGE.1))
}

/// SDR UI paper white brightness in nits on an HDR10 output: the settings'
/// `hdr_paper_white` row, else `LARP_HDR_PAPER_WHITE` (80..=500), else
/// Windows' SDR content brightness for the display, else 203 as ITU-R
/// BT.2408 gives it.
pub fn paper_white() -> f32 {
    static NITS: OnceLock<f32> = OnceLock::new();
    let default = || {
        *NITS.get_or_init(|| {
            let value = std::env::var("LARP_HDR_PAPER_WHITE").or_else(|_| std::env::var("DARNER_HDR_PAPER_WHITE")).ok();
            env_paper_white(value.as_deref())
                .or_else(|| if hdr_enabled() { display().sdr_white } else { None })
                .unwrap_or(203.0)
                .clamp(PAPER_WHITE_RANGE.0, PAPER_WHITE_RANGE.1)
        })
    };
    asked_nits(PAPER_WHITE_ASKED.load(Ordering::Relaxed)).unwrap_or_else(default)
}

/// Nits of Windows' SDR white level, where 1000 is 80 nits.
fn white_level_nits(level: u32) -> Option<f32> {
    (level > 0).then(|| (level as f32 * 0.08).clamp(80.0, 500.0))
}

/// Host display HDR luminance `[min, max, max_full_frame]` in nits when
/// `LARP_HDR=1` and the Windows display is in HDR mode.
pub fn display_info() -> Option<[f32; 3]> {
    static INFO: OnceLock<Option<[f32; 3]>> = OnceLock::new();
    *INFO.get_or_init(|| {
        if !hdr_enabled() {
            return None;
        }
        tracing::info!(
            asked_by = if HDR_ASKED.load(Ordering::Relaxed) == 2 { "the settings (the hdr row, or LARP_HDR through it)" } else { "the variable" },
            "HDR: asked for"
        );
        let Some((color_space, reported)) = display().output else {
            tracing::warn!("HDR: no display to ask; the game renders SDR");
            return None;
        };
        if color_space != DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
            tracing::warn!(
                color_space = color_space.0,
                "HDR: the display is not in HDR (turn on HDR in Windows for it); the game renders SDR"
            );
            return None;
        }
        let env_max = std::env::var("LARP_HDR_MAX_NITS").or_else(|_| std::env::var("DARNER_HDR_MAX_NITS")).ok();
        let override_max = nits_wanted(asked_nits(MAX_NITS_ASKED.load(Ordering::Relaxed)), env_max_nits(env_max.as_deref()));
        let [min, mut max, mut max_full] = luminance(reported);
        if let Some(m) = override_max {
            max = m;
            max_full = max_full.min(m);
        }
        Some([min, max, max_full])
    })
}

/// `[min, max, max_full_frame]` as the display reports them, with values it
/// leaves out or gets wrong replaced.
fn luminance([min, max, max_full]: [f32; 3]) -> [f32; 3] {
    let min = if min > 0.0 && min.is_finite() { min } else { 0.001 };
    let max = if max > 100.0 && max.is_finite() { max } else { 1000.0 };
    let max_full = if max_full > 100.0 && max_full.is_finite() { max_full } else { max };
    [min, max, max_full]
}

/// The swap chain refused HDR10 once this run.
static PQ_REFUSED: AtomicBool = AtomicBool::new(false);

/// Whether the swap chain refused HDR10.
fn pq_refused() -> bool {
    PQ_REFUSED.load(Ordering::Relaxed)
}

/// Whether a picture of `format` is in HDR10 (PQ): a 10-bit picture while
/// the swap chain shows HDR10.
pub(crate) fn pq_picture(format: DXGI_FORMAT) -> bool {
    format == DXGI_FORMAT_R10G10B10A2_UNORM && hdr_active()
}

/// What the title is told for `XDisplayTryEnableHdrMode`: the display's
/// luminance ([`display_info`]) while HDR can be shown, `None` once the
/// swap chain refused HDR10.
pub fn hdr_mode() -> Option<[f32; 3]> {
    display_info().filter(|_| !pq_refused())
}

/// The DXGI description of the first display `wanted` picks among the
/// outputs of every card (the display may be on the CPU's graphics while
/// the card draws, or on a laptop's other card); where none, the first in
/// HDR, else the first ([`pick_output`]).
fn output_desc(factory: &IDXGIFactory1, wanted: impl Fn(&DXGI_OUTPUT_DESC1) -> bool) -> Option<DXGI_OUTPUT_DESC1> {
    let mut all = Vec::new();
    // SAFETY: DXGI calls on interfaces we own.
    unsafe {
        for a in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(a) else { break };
            for o in 0.. {
                let Ok(output) = adapter.EnumOutputs(o) else { break };
                all.extend(desc1(&output));
            }
        }
    }
    let picked = pick_output(&all, wanted, |d| d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)?;
    Some(all[picked])
}

/// `IDXGIOutput6::GetDesc1` of an output.
fn desc1(output: &IDXGIOutput) -> Option<DXGI_OUTPUT_DESC1> {
    // SAFETY: a live output.
    unsafe { output.cast::<IDXGIOutput6>().ok()?.GetDesc1().ok() }
}

/// Which of the displays to go by: the one wanted, else the first in HDR,
/// else the first.
fn pick_output<T>(all: &[T], wanted: impl Fn(&T) -> bool, hdr: impl Fn(&T) -> bool) -> Option<usize> {
    all.iter().position(wanted).or_else(|| all.iter().position(hdr)).or((!all.is_empty()).then_some(0))
}

/// Windows' advanced colour bits of a display config target.
fn advanced_colour_bits(adapter: LUID, id: u32) -> Option<u32> {
    use windows::Win32::Devices::Display::*;
    let mut colour = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO::default();
    colour.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO;
    colour.header.size = size_of::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>() as u32;
    colour.header.adapterId = adapter;
    colour.header.id = id;
    // SAFETY: a request of its own size.
    if unsafe { DisplayConfigGetDeviceInfo(&mut colour.header) } != 0 {
        return None;
    }
    // SAFETY: the union's only member.
    Some(unsafe { colour.Anonymous.Anonymous._bitfield })
}

/// Windows' SDR white level of a display config target: the SDR content
/// brightness slider, where 1000 is 80 nits.
fn sdr_white_level(adapter: LUID, id: u32) -> Option<u32> {
    use windows::Win32::Devices::Display::*;
    let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
    white.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL;
    white.header.size = size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32;
    white.header.adapterId = adapter;
    white.header.id = id;
    // SAFETY: a request of its own size.
    (unsafe { DisplayConfigGetDeviceInfo(&mut white.header) } == 0).then_some(white.SDRWhiteLevel)
}

/// The display config target (adapter, id) of the active display with GDI
/// name `device` (`\\.\DISPLAY1`).
fn display_target(device: &[u16]) -> Option<(LUID, u32)> {
    use windows::Win32::Devices::Display::*;
    let name = |n: &[u16]| n[..n.iter().position(|&c| c == 0).unwrap_or(n.len())].to_vec();
    let wanted = name(device);
    let (mut paths, mut modes) = (0u32, 0u32);
    // SAFETY: counts into our own integers.
    unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut paths, &mut modes) }.ok().ok()?;
    let mut path = vec![DISPLAYCONFIG_PATH_INFO::default(); paths as usize];
    let mut mode = vec![DISPLAYCONFIG_MODE_INFO::default(); modes as usize];
    // SAFETY: arrays of the sizes asked for, and their lengths.
    unsafe { QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut paths, path.as_mut_ptr(), &mut modes, mode.as_mut_ptr(), None) }
        .ok()
        .ok()?;
    path[..paths as usize].iter().find_map(|p| {
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        source.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        source.header.adapterId = p.sourceInfo.adapterId;
        source.header.id = p.sourceInfo.id;
        // SAFETY: a request of its own size.
        let found = unsafe { DisplayConfigGetDeviceInfo(&mut source.header) } == 0 && name(&source.viewGdiDeviceName) == wanted;
        found.then_some((p.targetInfo.adapterId, p.targetInfo.id))
    })
}

/// [`DisplayHdr`] from the advanced colour bits: bit 0 supported, 1
/// enabled, 2 wide colour enforced (Windows' colour management on an SDR
/// display, not HDR), 3 force disabled (by policy).
fn advanced_colour(bits: u32, peak: f32) -> DisplayHdr {
    let (supported, enabled, wide_only, forced_off) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0, bits & 8 != 0);
    match (supported, enabled && !wide_only && !forced_off) {
        (_, true) => DisplayHdr::On(peak.max(0.0).round() as u32),
        (true, false) => DisplayHdr::Off,
        (false, false) => DisplayHdr::Unable,
    }
}

/// The colour space for a swap chain of `format` showing a scene plane in
/// `plane_color_space`: HDR10 while HDR can be shown ([`hdr_mode`]) and the
/// scene is in it, else SDR.
fn color_space_for(hdr: bool, format: DXGI_FORMAT, plane_color_space: u32) -> DXGI_COLOR_SPACE_TYPE {
    if hdr && format == DXGI_FORMAT_R10G10B10A2_UNORM && plane_color_space == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020.0 as u32 {
        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
    } else {
        DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
    }
}

/// The colour space set on the swap chain (`-1`: one made or resized, in
/// SDR until one is set), and the one it refused (`-1`: none).
static SWAP_SET: AtomicI32 = AtomicI32::new(-1);
static SWAP_REFUSED: AtomicI32 = AtomicI32::new(-1);

/// A swap chain was made, or its buffers made again: in SDR, and no HDR
/// shown until a colour space is set on it.
pub(crate) fn new_swap_chain() {
    HDR_ACTIVE.store(false, Ordering::Relaxed);
    SWAP_SET.store(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709.0, Ordering::Relaxed);
    SWAP_REFUSED.store(-1, Ordering::Relaxed);
}

/// Sets the colour space of `swap_chain` (of `format`) for the scene plane
/// last presented, when it differs. One the swap chain cannot present, or
/// refuses, is not asked for again until another is wanted; a refused
/// HDR10 has the title told HDR is disabled ([`hdr_mode`]).
pub(crate) fn show_color_space(swap_chain: &IDXGISwapChain3, format: DXGI_FORMAT, frame: u64) {
    let plane_color_space = PLANE_COLOR_SPACE.load(Ordering::Relaxed);
    let want = color_space_for(hdr_mode().is_some(), format, plane_color_space);
    if SWAP_SET.load(Ordering::Relaxed) == want.0 || SWAP_REFUSED.load(Ordering::Relaxed) == want.0 {
        return;
    }
    // SAFETY: our live swap chain.
    let support = match unsafe { swap_chain.CheckColorSpaceSupport(want) } {
        Ok(support) => support,
        Err(e) => {
            static ONCE: AtomicBool = AtomicBool::new(false);
            if !ONCE.swap(true, Ordering::Relaxed) {
                tracing::warn!(error = %e, color_space = want.0, frame, "swap chain: colour space support not answered; asked again at the next present (said once)");
            }
            return;
        }
    };
    let refused = if support & DXGI_SWAP_CHAIN_COLOR_SPACE_SUPPORT_FLAG_PRESENT.0 as u32 == 0 {
        Some("the swap chain cannot present it".to_owned())
    } else {
        // SAFETY: as above.
        unsafe { swap_chain.SetColorSpace1(want) }.err().map(|e| e.to_string())
    };
    if let Some(why) = refused {
        tracing::warn!(
            why,
            color_space = want.0,
            format = format.0,
            support,
            frame,
            "swap chain: colour space not set; not asked again until another is wanted"
        );
        SWAP_REFUSED.store(want.0, Ordering::Relaxed);
        if want == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
            PQ_REFUSED.store(true, Ordering::Relaxed);
        }
        return;
    }
    HDR_ACTIVE.store(want == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, Ordering::Relaxed);
    SWAP_SET.store(want.0, Ordering::Relaxed);
    SWAP_REFUSED.store(-1, Ordering::Relaxed);
    tracing::info!(color_space = want.0, format = format.0, plane_color_space, frame, "swap chain: colour space set");
}

/// For the settings menu: what this run shows, or why it shows no HDR;
/// empty while HDR is not asked for.
pub fn status() -> String {
    if !hdr_enabled() {
        return String::new();
    }
    match status_of(true, hdr_active(), pq_refused(), display_hdr()) {
        Some(key @ "status.hdr_active") => {
            let nits = format!("{:.0}", display_info().map_or(0.0, |[_, max, _]| max));
            larp_core::i18n::format(key, &[&nits])
        }
        Some(key) => larp_core::i18n::text(key).to_owned(),
        None => String::new(),
    }
}

/// The status line's key: HDR shown, or why not, in the order the user can
/// do something about it.
fn status_of(enabled: bool, active: bool, refused: bool, display: DisplayHdr) -> Option<&'static str> {
    Some(match display {
        _ if !enabled => return None,
        _ if active => "status.hdr_active",
        _ if refused => "status.hdr_refused",
        DisplayHdr::Off => "status.hdr_windows_off",
        DisplayHdr::Unable => "status.hdr_unable",
        DisplayHdr::On(_) | DisplayHdr::Unknown => "status.hdr_waiting",
    })
}
