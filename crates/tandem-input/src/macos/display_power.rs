//! Real [`DisplayPower`] on macOS (T-341): `CGSConfigureDisplayEnabled`, the private SkyLight
//! call that removes a display from the desktop and brings it back, inside a public Quartz
//! display configuration.
//!
//! It is resolved with `dlsym` at run time, like `monitor-ddc`'s `IOAVService`: a macOS without
//! it still loads the binary and reports display control as unavailable.
//!
//! Scopes. External displays go off `kCGConfigureForSession` (T-341): left off by a crash, they
//! come back at the latest when the user logs out, and the agent turns them on at start-up. The
//! built-in display goes off `kCGConfigureForAppOnly` (T-374): macOS gives it back when this very
//! process ends, even if it is killed, so a dead agent never leaves the Mac without its screen;
//! if the system does not honour that scope for a disabled display, the change is repeated
//! `ForSession`. Turning a display on tries `ForSession` and then `Permanently`.
//!
//! A display that is off is missing from `CGGetOnlineDisplayList`, so the list of every display
//! comes from SkyLight's `CGSGetDisplayList`, which keeps the disabled ones (T-374): without it
//! the agent could not even see the built-in display it had turned off.

use std::ffi::{CStr, c_void};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use objc2_core_graphics::{
    CGBeginDisplayConfiguration, CGCancelDisplayConfiguration, CGCompleteDisplayConfiguration,
    CGConfigureDisplayMirrorOfDisplay, CGConfigureOption, CGDirectDisplayID,
    CGDisplayChangeSummaryFlags, CGDisplayConfigRef, CGDisplayIsActive, CGDisplayIsBuiltin,
    CGDisplayIsMain, CGDisplayMirrorsDisplay, CGDisplayModelNumber,
    CGDisplayRegisterReconfigurationCallback, CGDisplaySerialNumber, CGDisplayVendorNumber,
    CGError, CGGetOnlineDisplayList,
};

use crate::display_thread::ReconfigWatch;
use crate::displays::{
    BuiltinState, DisplayControl, DisplayPower, DisplayPowerError, PowerDisplay, SystemDisplay,
    mac_display_key, with_disabled,
};

/// Maximum number of displays requested from CoreGraphics; plenty for a desktop.
const MAX_DISPLAYS: usize = 32;

/// `kCGNullDirectDisplay`: as the master of a mirror, "mirror nothing".
const NO_DISPLAY: CGDirectDisplayID = 0;

const SKYLIGHT: &CStr = c"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight";
const SYMBOL: &CStr = c"CGSConfigureDisplayEnabled";
const LIST_SYMBOL: &CStr = c"CGSGetDisplayList";

/// `CGError CGSConfigureDisplayEnabled(CGDisplayConfigRef, CGDirectDisplayID, bool)`.
// SAFETY: only a type; each call says why it is sound.
type ConfigureEnabledFn = unsafe extern "C" fn(CGDisplayConfigRef, CGDirectDisplayID, bool) -> i32;

/// The address of `name`: first among the images already loaded, then in `library`.
fn resolve(library: &CStr, name: &CStr) -> Option<usize> {
    // SAFETY: both strings are NUL-terminated; `RTLD_DEFAULT` searches the loaded images and
    // `dlopen` of a system framework has no other preconditions. The handle is never closed,
    // so the address stays valid for the life of the process.
    let p = unsafe {
        let mut p = libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr());
        if p.is_null() {
            let lib = libc::dlopen(library.as_ptr(), libc::RTLD_LAZY);
            if !lib.is_null() {
                p = libc::dlsym(lib, name.as_ptr());
            }
        }
        p
    };
    (!p.is_null()).then_some(p as usize)
}

fn configure_enabled() -> Option<ConfigureEnabledFn> {
    static ADDR: OnceLock<Option<usize>> = OnceLock::new();
    let addr = (*ADDR.get_or_init(|| resolve(SKYLIGHT, SYMBOL)))?;
    // SAFETY: the address comes from `dlsym` of this symbol, which has this C signature (the one
    // display utilities declare); data and function pointers have the same size on Apple targets.
    Some(unsafe { std::mem::transmute::<*mut c_void, ConfigureEnabledFn>(addr as *mut c_void) })
}

/// `CGError CGSGetDisplayList(uint32_t max, CGDirectDisplayID *ids, uint32_t *count)`: every
/// display the window server knows, the disabled ones too.
// SAFETY: only a type; each call says why it is sound.
type DisplayListFn = unsafe extern "C" fn(u32, *mut CGDirectDisplayID, *mut u32) -> i32;

fn display_list() -> Option<DisplayListFn> {
    static ADDR: OnceLock<Option<usize>> = OnceLock::new();
    let addr = (*ADDR.get_or_init(|| resolve(SKYLIGHT, LIST_SYMBOL)))?;
    // SAFETY: the address comes from `dlsym` of this symbol, which has this C signature;
    // data and function pointers have the same size on Apple targets.
    Some(unsafe { std::mem::transmute::<*mut c_void, DisplayListFn>(addr as *mut c_void) })
}

/// The ids of every display, the disabled ones included, or `None` without the SkyLight call.
fn all_display_ids() -> Option<Vec<CGDirectDisplayID>> {
    let list = display_list()?;
    let mut ids: [CGDirectDisplayID; MAX_DISPLAYS] = [0; MAX_DISPLAYS];
    let mut count: u32 = 0;
    // SAFETY: `ids` has room for `MAX_DISPLAYS` and `count` is a valid u32; the call writes no
    // more than it is told.
    let err = unsafe { list(MAX_DISPLAYS as u32, ids.as_mut_ptr(), &mut count) };
    (err == CGError::Success.0).then(|| ids[..(count as usize).min(MAX_DISPLAYS)].to_vec())
}

/// How long after the last reconfiguration event of the system a change still waits.
const QUIET: Duration = Duration::from_millis(750);
/// A "reconfiguring" state older than this is taken as lost (an end event never came).
const STUCK: Duration = Duration::from_secs(10);

/// What `CGDisplayRegisterReconfigurationCallback` tells: whether the system is in the middle of
/// a reconfiguration and when the last event was.
#[derive(Debug)]
struct WatchState {
    start: Instant,
    reconfiguring: AtomicBool,
    last_ms: AtomicU64,
}

fn watch_state() -> &'static WatchState {
    static STATE: OnceLock<WatchState> = OnceLock::new();
    STATE.get_or_init(|| WatchState {
        start: Instant::now(),
        reconfiguring: AtomicBool::new(false),
        last_ms: AtomicU64::new(0),
    })
}

/// Called by CoreGraphics before (with `BeginConfigurationFlag`) and after every reconfiguration,
/// Tandem's own included.
// SAFETY: CoreGraphics calls it with valid arguments; it only touches atomics and never
// dereferences `_user`.
unsafe extern "C-unwind" fn on_reconfiguration(
    _display: CGDirectDisplayID,
    flags: CGDisplayChangeSummaryFlags,
    _user: *mut c_void,
) {
    let s = watch_state();
    s.last_ms
        .store(s.start.elapsed().as_millis() as u64, Ordering::SeqCst);
    s.reconfiguring.store(
        flags.contains(CGDisplayChangeSummaryFlags::BeginConfigurationFlag),
        Ordering::SeqCst,
    );
}

#[derive(Debug)]
struct MacReconfigWatch;

impl ReconfigWatch for MacReconfigWatch {
    fn busy(&self) -> bool {
        let s = watch_state();
        let since = s
            .start
            .elapsed()
            .saturating_sub(Duration::from_millis(s.last_ms.load(Ordering::SeqCst)));
        if since < QUIET {
            return true;
        }
        s.reconfiguring.load(Ordering::SeqCst) && since < STUCK
    }
}

/// The watch of the system's display reconfigurations, registered once. If the callback never
/// arrives (a process without a main run loop) it is never busy: the other guards still hold.
pub fn reconfig_watch() -> Arc<dyn ReconfigWatch> {
    static REGISTERED: OnceLock<()> = OnceLock::new();
    REGISTERED.get_or_init(|| {
        let _ = watch_state();
        // SAFETY: the callback has the signature CoreGraphics expects, never unwinds into it and
        // lives for the whole process; the user pointer is null and unused.
        let err = unsafe {
            CGDisplayRegisterReconfigurationCallback(Some(on_reconfiguration), std::ptr::null_mut())
        };
        if err != CGError::Success {
            tracing::warn!("could not watch the display reconfigurations: {}", err.0);
        }
    });
    Arc::new(MacReconfigWatch)
}

fn failed(what: &str, err: CGError) -> DisplayPowerError {
    DisplayPowerError::Platform(format!("{what} failed: {}", err.0))
}

#[derive(Debug, Default, Clone, Copy)]
pub struct MacDisplayPower;

impl MacDisplayPower {
    pub fn new() -> Self {
        MacDisplayPower
    }
}

impl DisplayPower for MacDisplayPower {
    fn control(&self) -> DisplayControl {
        match configure_enabled() {
            Some(_) => DisplayControl::Available,
            None => DisplayControl::Unavailable(
                "this macOS does not have CGSConfigureDisplayEnabled".into(),
            ),
        }
    }

    fn active(&self) -> Result<Vec<PowerDisplay>, DisplayPowerError> {
        super::emulate::power_displays().map_err(|e| DisplayPowerError::Platform(e.to_string()))
    }

    fn set_enabled(&self, id: u32, on: bool) -> Result<(), DisplayPowerError> {
        let Some(configure) = configure_enabled() else {
            return Err(DisplayPowerError::Unavailable(
                "this macOS does not have CGSConfigureDisplayEnabled".into(),
            ));
        };
        if on {
            enable_display(configure, id)
        } else {
            apply(
                CGConfigureOption::ForSession,
                &format!("CGSConfigureDisplayEnabled({id}, false)"),
                // SAFETY: `config` is open and `configure` has the signature it was resolved with.
                |config| unsafe { configure(config, id, false) },
            )
        }
    }

    fn online(&self) -> Result<Vec<SystemDisplay>, DisplayPowerError> {
        let mut ids: [CGDirectDisplayID; MAX_DISPLAYS] = [0; MAX_DISPLAYS];
        let mut count: u32 = 0;
        // SAFETY: `ids` has room for `MAX_DISPLAYS` and `count` is a valid u32; CoreGraphics
        // writes no more than it is told.
        let err =
            unsafe { CGGetOnlineDisplayList(MAX_DISPLAYS as u32, ids.as_mut_ptr(), &mut count) };
        if err != CGError::Success {
            return Err(failed("CGGetOnlineDisplayList", err));
        }
        let count = (count as usize).min(MAX_DISPLAYS);
        let online = ids[..count].to_vec();
        let all = match all_display_ids() {
            Some(all) => with_disabled(&online, &all),
            None => online.clone(),
        };
        Ok(all
            .iter()
            .map(|&id| {
                let mirror = CGDisplayMirrorsDisplay(id);
                let mirror_of = (mirror != NO_DISPLAY).then_some(mirror);
                let key = mac_display_key(
                    CGDisplayVendorNumber(id),
                    CGDisplayModelNumber(id),
                    CGDisplaySerialNumber(id),
                );
                (id, key, mirror_of)
            })
            // A disabled display is known by its EDID identity; the empty ids of displays that
            // never existed (4 and 5 on the user's Mac) are not displays.
            .filter(|(id, key, _)| online.contains(id) || key.is_some() || CGDisplayIsBuiltin(*id))
            .map(|(id, key, mirror_of)| SystemDisplay {
                id,
                key,
                builtin: CGDisplayIsBuiltin(id),
                enabled: CGDisplayIsActive(id) || mirror_of.is_some(),
                mirror_of,
                main: CGDisplayIsMain(id),
            })
            .collect())
    }

    fn lid_closed(&self) -> bool {
        super::iokit::lid_closed()
    }

    fn set_builtin(&self, id: u32, state: BuiltinState) -> Result<(), DisplayPowerError> {
        let Some(configure) = configure_enabled() else {
            return Err(DisplayPowerError::Unavailable(
                "this macOS does not have CGSConfigureDisplayEnabled".into(),
            ));
        };
        let on = CGDisplayIsActive(id) || CGDisplayMirrorsDisplay(id) != NO_DISPLAY;
        // One change per configuration (T-374): enabling a display and unmirroring it in the same
        // configuration is what macOS refused with 1001 (`CGCompleteDisplayConfiguration`), and a
        // display that is off cannot be mirrored or unmirrored before it is back.
        if state != BuiltinState::Off && !on {
            enable_display(configure, id)?;
        }
        let master = match state {
            BuiltinState::Mirror(of) => of,
            BuiltinState::Off | BuiltinState::Own => NO_DISPLAY,
        };
        if CGDisplayMirrorsDisplay(id) != master && (state != BuiltinState::Off || on) {
            apply(
                CGConfigureOption::ForSession,
                &format!("CGConfigureDisplayMirrorOfDisplay({id}, {state:?})"),
                // SAFETY: `config` is open; a null master leaves the display unmirrored.
                |config| unsafe { CGConfigureDisplayMirrorOfDisplay(config, id, master) }.0,
            )?;
        }
        if state == BuiltinState::Off && on {
            disable_builtin(configure, id)?;
        }
        Ok(())
    }
}

/// Turns a display on: for the session and, if macOS refuses, permanently.
fn enable_display(configure: ConfigureEnabledFn, id: u32) -> Result<(), DisplayPowerError> {
    let what = format!("CGSConfigureDisplayEnabled({id}, true)");
    // SAFETY: `config` is open and `configure` has the signature it was resolved with.
    let turn_on = |config| unsafe { configure(config, id, true) };
    match apply(CGConfigureOption::ForSession, &what, turn_on) {
        Ok(()) => Ok(()),
        Err(first) => apply(CGConfigureOption::Permanently, &what, turn_on).map_err(|second| {
            DisplayPowerError::Platform(format!("{first}; permanently: {second}"))
        }),
    }
}

/// Turns the built-in display off for the life of this process (`ForAppOnly`): when the agent
/// ends, killed or not, macOS gives it back. It checks that the change took and, if it did not,
/// repeats it for the session.
fn disable_builtin(configure: ConfigureEnabledFn, id: u32) -> Result<(), DisplayPowerError> {
    let what = format!("CGSConfigureDisplayEnabled({id}, false)");
    // SAFETY: `config` is open and `configure` has the signature it was resolved with.
    let turn_off = |config| unsafe { configure(config, id, false) };
    if apply(CGConfigureOption::ForAppOnly, &what, turn_off).is_ok() && !CGDisplayIsActive(id) {
        return Ok(());
    }
    apply(CGConfigureOption::ForSession, &what, turn_off)
}

/// One display configuration: `change` edits it and, if it says `0`, it is completed with `scope`.
fn apply(
    scope: CGConfigureOption,
    what: &str,
    change: impl FnOnce(CGDisplayConfigRef) -> i32,
) -> Result<(), DisplayPowerError> {
    let config = begin()?;
    let err = change(config);
    if err != CGError::Success.0 {
        cancel(config);
        return Err(DisplayPowerError::Platform(format!("{what} failed: {err}")));
    }
    complete(config, scope)
}

fn begin() -> Result<CGDisplayConfigRef, DisplayPowerError> {
    let mut config: CGDisplayConfigRef = std::ptr::null_mut();
    // SAFETY: `config` is a valid place where CoreGraphics leaves the new configuration.
    let err = unsafe { CGBeginDisplayConfiguration(&mut config) };
    if err != CGError::Success || config.is_null() {
        return Err(failed("CGBeginDisplayConfiguration", err));
    }
    Ok(config)
}

fn cancel(config: CGDisplayConfigRef) {
    // SAFETY: `config` comes from a successful `CGBeginDisplayConfiguration` and is used no more.
    let _ = unsafe { CGCancelDisplayConfiguration(config) };
}

fn complete(config: CGDisplayConfigRef, scope: CGConfigureOption) -> Result<(), DisplayPowerError> {
    // SAFETY: `config` comes from a successful `CGBeginDisplayConfiguration`; completing it
    // releases it, and it is used no more.
    let err = unsafe { CGCompleteDisplayConfiguration(config, scope) };
    if err != CGError::Success {
        return Err(failed("CGCompleteDisplayConfiguration", err));
    }
    Ok(())
}
