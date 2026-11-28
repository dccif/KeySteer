//! Zero-allocation ownership primitives shared by macOS native services.

use std::ffi::c_void;
use std::ptr::NonNull;

use core_foundation::base::TCFType;
use core_foundation::mach_port::CFMachPort;
use core_foundation::runloop::{CFRunLoopMode, kCFRunLoopDefaultMode};
use core_graphics::display::{
    CGDisplayRegisterReconfigurationCallback, CGDisplayRemoveReconfigurationCallback,
};
use objc2_foundation::{NSDefaultRunLoopMode, NSRunLoopMode};

pub(crate) fn event_character(
    event: &core_graphics::event::CGEvent,
    demand: Option<&crate::platform::common::character_candidates::CharacterDemand>,
) -> Option<char> {
    let raw: &core_graphics::event::CGEventRef = event.as_ref();
    let raw =
        (raw as *const core_graphics::event::CGEventRef).cast::<objc2_core_graphics::CGEvent>();
    let mut units = [0u16; 8];
    let mut count = 0;
    // SAFETY: both crates wrap the same CGEventRef. The borrowed event remains
    // live during this read; buffers and output length have the required size.
    unsafe {
        objc2_core_graphics::CGEvent::keyboard_get_unicode_string(
            Some(&*raw),
            units.len() as u64,
            &mut count,
            units.as_mut_ptr(),
        );
    }
    if count > units.len() as u64 {
        return None;
    }
    let units = &units[..count as usize];
    demand.map_or_else(
        || crate::api::input::single_printable_character(units),
        |demand| demand.decode(units),
    )
}

/// Process-lifetime run-loop modes exported by Core Foundation/Foundation.
pub(crate) struct RunLoopModes {
    pub(crate) core_foundation: CFRunLoopMode,
    pub(crate) foundation: &'static NSRunLoopMode,
}

/// Keep the imported statics behind one reviewed native boundary.
pub(crate) fn default_run_loop_modes() -> RunLoopModes {
    // SAFETY: both frameworks export process-lifetime immutable mode objects.
    // Callers only borrow them for synchronous run-loop API calls.
    unsafe {
        RunLoopModes {
            core_foundation: kCFRunLoopDefaultMode,
            foundation: NSDefaultRunLoopMode,
        }
    }
}

pub(crate) fn register_display_reconfiguration_callback() -> i32 {
    // SAFETY: this callback has the exact CoreGraphics ABI, uses null userdata,
    // and touches only process-lifetime atomics plus the main run loop.
    unsafe {
        CGDisplayRegisterReconfigurationCallback(super::display::display_changed, std::ptr::null())
    }
}

pub(crate) fn remove_display_reconfiguration_callback() -> i32 {
    // SAFETY: this is the exact callback/null-userdata pair installed above;
    // the callback owns no dynamically freed state.
    unsafe {
        CGDisplayRemoveReconfigurationCallback(super::display::display_changed, std::ptr::null())
    }
}

pub(crate) fn event_tap_identity(tap: &CFMachPort) -> usize {
    tap.as_concrete_TypeRef() as usize
}

pub(crate) fn disable_event_tap(tap: &CFMachPort) {
    // SAFETY: the borrowed Create-owned port is live for this call; both crates
    // represent the same CFMachPortRef. This does not transfer ownership.
    unsafe {
        let tap = &*tap
            .as_concrete_TypeRef()
            .cast::<objc2_core_foundation::CFMachPort>();
        objc2_core_graphics::CGEvent::tap_enable(tap, false);
    }
}

extern "C-unwind" fn event_tap_invalidated(
    port: *mut objc2_core_foundation::CFMachPort,
    _info: *mut c_void,
) {
    super::input::hook::event_tap_invalidated(port as usize);
}

fn update_event_tap_invalidation_callback(tap: &CFMachPort, install: bool) -> Result<(), String> {
    let raw = tap.as_concrete_TypeRef();
    // SAFETY: both crates wrap the same documented CFMachPortRef. `raw` comes
    // from the live CGEventTap owner and the typed reference cannot outlive
    // this synchronous function. The installed function has Core Foundation's
    // exact ABI, ignores the private event-tap `info` pointer and finds its
    // Arc-owned state by port identity. Teardown clears it before invalidation.
    unsafe {
        let Some(tap) = raw.cast::<objc2_core_foundation::CFMachPort>().as_ref() else {
            return Err("the macOS event-tap Mach port is unavailable".to_string());
        };
        if install && tap.invalidation_call_back().is_some() {
            return Err(
                "the macOS event-tap Mach port already has an invalidation callback".to_string(),
            );
        }
        let callback: objc2_core_foundation::CFMachPortInvalidationCallBack =
            install.then_some(event_tap_invalidated);
        tap.set_invalidation_call_back(callback);
    }
    Ok(())
}

pub(crate) fn install_event_tap_invalidation_callback(tap: &CFMachPort) -> Result<(), String> {
    update_event_tap_invalidation_callback(tap, true)
}

pub(crate) fn clear_event_tap_invalidation_callback(tap: &CFMachPort) {
    let _ = update_event_tap_invalidation_callback(tap, false);
}

/// A Core Foundation object returned at +1 by a Create/Copy function.
///
/// This is pointer-sized and performs the same single `CFRelease` that callers
/// would otherwise issue manually. It does not retain, clone or allocate.
#[repr(transparent)]
pub(crate) struct OwnedCf(NonNull<c_void>);

impl OwnedCf {
    /// Take ownership of a pointer returned under the Create/Copy rule.
    ///
    /// # Safety
    /// `value` must be either null or a live +1 Core Foundation object.
    #[inline(always)]
    pub(crate) unsafe fn from_create_rule(value: *const c_void) -> Option<Self> {
        // Never construct an owner for null: even a discarded temporary would
        // run Drop, and CFRelease(NULL) aborts the entire process.
        NonNull::new(value.cast_mut()).map(Self)
    }

    #[inline(always)]
    pub(crate) fn as_ptr(&self) -> *const c_void {
        self.0.as_ptr()
    }

    /// Transfer the +1 reference into another typed create-rule wrapper.
    #[inline(always)]
    pub(crate) fn into_raw(self) -> *const c_void {
        let value = self.as_ptr();
        std::mem::forget(self);
        value
    }
}

impl Drop for OwnedCf {
    #[inline(always)]
    fn drop(&mut self) {
        // SAFETY: construction requires one owned Create/Copy reference and
        // this non-Clone wrapper has exactly one Drop path.
        unsafe { core_foundation::base::CFRelease(self.as_ptr()) };
    }
}

// Signalable run-loop source shared by the window worker and AppKit publisher.
pub(super) struct RunLoopWake {
    reader: std::os::unix::net::UnixStream,
    descriptor: core_foundation::filedescriptor::CFFileDescriptor,
    source: core_foundation::runloop::CFRunLoopSource,
    run_loop: core_foundation::runloop::CFRunLoop,
    wake: std::sync::Arc<dyn Fn() + Send + Sync>,
}
impl RunLoopWake {
    pub(super) fn waker(&self) -> std::sync::Arc<dyn Fn() + Send + Sync> {
        self.wake.clone()
    }
    pub(super) fn new() -> Option<Self> {
        extern "C" fn ready(
            _: core_foundation::filedescriptor::CFFileDescriptorRef,
            _: usize,
            _: *mut c_void,
        ) {
        }
        Self::with_callback(ready)
    }
    /// A retained pipe wake cannot be lost between testing a control flag and
    /// entering CFRunLoopRun, unlike a cross-thread CFRunLoopStop by itself.
    pub(super) fn stopping() -> Option<Self> {
        extern "C" fn ready(
            _: core_foundation::filedescriptor::CFFileDescriptorRef,
            _: usize,
            _: *mut c_void,
        ) {
            core_foundation::runloop::CFRunLoop::get_current().stop();
        }
        Self::with_callback(ready)
    }
    fn with_callback(
        ready: extern "C" fn(
            core_foundation::filedescriptor::CFFileDescriptorRef,
            usize,
            *mut c_void,
        ),
    ) -> Option<Self> {
        use core_foundation::filedescriptor::*;
        use std::io::Write;
        use std::os::fd::AsRawFd;
        let (reader, writer) = std::os::unix::net::UnixStream::pair().ok()?;
        reader.set_nonblocking(true).ok()?;
        writer.set_nonblocking(true).ok()?;
        let descriptor = CFFileDescriptor::new(reader.as_raw_fd(), false, ready, None)?;
        let source = descriptor.to_run_loop_source(0)?;
        let run_loop = core_foundation::runloop::CFRunLoop::get_current();
        run_loop.add_source(
            &source,
            crate::platform::macos::native::default_run_loop_modes().core_foundation,
        );
        descriptor.enable_callbacks(kCFFileDescriptorReadCallBack);
        let wake = std::sync::Arc::new(move || {
            let _ = (&writer).write(&[1]);
        });
        Some(Self {
            reader,
            descriptor,
            source,
            run_loop,
            wake,
        })
    }
    pub(super) fn wait(&self, timeout: Option<std::time::Duration>) {
        core_foundation::runloop::CFRunLoop::run_in_mode(
            crate::platform::macos::native::default_run_loop_modes().core_foundation,
            timeout.unwrap_or(std::time::Duration::from_secs(u32::MAX as u64)),
            true,
        );
        self.drain();
    }
    pub(super) fn drain(&self) {
        use std::io::Read;
        let mut bytes = [0; 256];
        while (&self.reader).read(&mut bytes).is_ok_and(|read| read > 0) {}
        self.descriptor
            .enable_callbacks(core_foundation::filedescriptor::kCFFileDescriptorReadCallBack);
    }
}
impl Drop for RunLoopWake {
    fn drop(&mut self) {
        self.run_loop.remove_source(
            &self.source,
            crate::platform::macos::native::default_run_loop_modes().core_foundation,
        );
        self.descriptor.invalidate();
    }
}

#[cfg(test)]
mod input_recovery_tests {
    #[test]
    fn input_recovery_wake_is_retained_before_the_run_loop_starts() {
        use core_foundation::runloop::{CFRunLoop, CFRunLoopRunResult};
        use std::time::Duration;

        let wake = super::RunLoopWake::stopping().unwrap();
        let signal = wake.waker();
        // A plain CFRunLoopStop here would be lost because the loop has not
        // entered yet. The pipe must retain both initial and repeated wakes.
        for _ in 0..2 {
            signal();
            assert_eq!(
                CFRunLoop::run_in_mode(
                    super::default_run_loop_modes().core_foundation,
                    Duration::from_secs(1),
                    false,
                ),
                CFRunLoopRunResult::Stopped,
            );
            wake.drain();
        }
    }
}
