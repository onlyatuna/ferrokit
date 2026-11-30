// SPDX-License-Identifier: MIT OR Apache-2.0
//! macOS AppKit / CoreFoundation GUI event dispatcher.
//!
//! ferrokit's `EventLoop` delivers posted events and timer events around each
//! `process_events` call. Accordingly, `CocoaEventDispatcher` ensures `NSApp` has completed
//! launch initialization, drains queued `NSEvent`s through the native event filters and
//! `[NSApp sendEvent:]`, and—when nothing was dispatched and `can_wait` is true—blocks in
//! `[NSApp nextEventMatchingMask:untilDate:inMode:dequeue:]` (which drives the main
//! `CFRunLoop`) until an event arrives or the next ferrokit timer is due. `wake_up` may be
//! called from any thread and signals a version-0 `CFRunLoopSource` on the main run loop,
//! whose callback posts an application-defined `NSEvent` to unblock a waiting
//! `nextEventMatchingMask:` call.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use crate::event::{NativeEventFilter, NativeEventFilterChain, NativeMessage};
use crate::event_loop::dispatcher::{DispatchResult, EventDispatcher, EventDispatcherHandle};
use crate::timer::{TimerEntry, TimerRegistry};

mod ffi {
    use std::ffi::{c_char, c_void};

    pub type Id = *mut c_void;
    pub type Sel = *const c_void;
    pub type CFTypeRef = *mut c_void;

    #[repr(C)]
    pub struct NSPoint {
        pub x: f64,
        pub y: f64,
    }

    /// `CFRunLoopSourceContext` (version 0).
    #[repr(C)]
    pub struct CFRunLoopSourceContext {
        pub version: isize,
        pub info: *mut c_void,
        pub retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
        pub release: Option<extern "C" fn(*const c_void)>,
        pub copy_description: Option<extern "C" fn(*const c_void) -> *const c_void>,
        pub equal: Option<extern "C" fn(*const c_void, *const c_void) -> u8>,
        pub hash: Option<extern "C" fn(*const c_void) -> usize>,
        pub schedule: Option<extern "C" fn(*mut c_void, CFTypeRef, *const c_void)>,
        pub cancel: Option<extern "C" fn(*mut c_void, CFTypeRef, *const c_void)>,
        pub perform: Option<extern "C" fn(*mut c_void)>,
    }

    pub type TimerCallback = extern "C" fn(CFTypeRef, *mut c_void);

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        pub static kCFRunLoopCommonModes: *const c_void;
        pub fn CFRunLoopGetMain() -> CFTypeRef;
        pub fn CFRunLoopWakeUp(run_loop: CFTypeRef);
        pub fn CFRunLoopSourceCreate(
            allocator: *const c_void,
            order: isize,
            context: *mut CFRunLoopSourceContext,
        ) -> CFTypeRef;
        pub fn CFRunLoopAddSource(run_loop: CFTypeRef, source: CFTypeRef, mode: *const c_void);
        pub fn CFRunLoopSourceSignal(source: CFTypeRef);
        pub fn CFRunLoopSourceInvalidate(source: CFTypeRef);
        pub fn CFAbsoluteTimeGetCurrent() -> f64;
        pub fn CFRunLoopTimerCreate(
            allocator: *const c_void,
            fire_date: f64,
            interval: f64,
            flags: usize,
            order: isize,
            callout: TimerCallback,
            context: *mut c_void,
        ) -> CFTypeRef;
        pub fn CFRunLoopAddTimer(run_loop: CFTypeRef, timer: CFTypeRef, mode: *const c_void);
        pub fn CFRunLoopTimerInvalidate(timer: CFTypeRef);
        pub fn CFRelease(object: CFTypeRef);
    }

    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {
        pub static NSDefaultRunLoopMode: Id;
    }

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "objc")]
    unsafe extern "C" {
        pub fn objc_getClass(name: *const c_char) -> Id;
        pub fn sel_registerName(name: *const c_char) -> Sel;
        pub fn objc_autoreleasePoolPush() -> *mut c_void;
        pub fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    #[link(name = "objc")]
    unsafe extern "C-unwind" {
        pub fn objc_msgSend();
    }
}

use ffi::{CFTypeRef, Id, Sel};

/// `NSEventTypeApplicationDefined`.
const NS_EVENT_TYPE_APPLICATION_DEFINED: usize = 15;
/// `NSEventMaskAny`.
const NS_EVENT_MASK_ANY: usize = usize::MAX;
/// Application-defined `NSEvent` subtype used to wake the Cocoa event loop.
const WAKEUP_SUBTYPE: i16 = 0x464B;

/// Cached Objective-C classes and selectors used by the Cocoa dispatcher.
struct Runtime {
    ns_application: Id,
    ns_event: Id,
    ns_date: Id,
    shared_application: Sel,
    is_running: Sel,
    run: Sel,
    stop: Sel,
    next_event: Sel,
    send_event: Sel,
    post_event: Sel,
    other_event: Sel,
    distant_future: Sel,
    date_from_now: Sel,
}

// SAFETY: The `Id` and `Sel` fields hold Objective-C class pointers and interned selectors
// resolved once during initialization and never mutated afterwards. Per the Objective-C runtime
// specification, class objects and selectors are process-wide immutable handles safe to share
// across threads.
unsafe impl Send for Runtime {}
// SAFETY: Same as `Send`: all fields are immutable after construction, so concurrent reads
// from multiple threads only access constant pointers.
unsafe impl Sync for Runtime {}

// SAFETY: `objc_getClass` and `sel_registerName` receive NUL-terminated static C-string
// literals (`c"..."`) that outlive the calls and are thread-safe per the Objective-C runtime
// specification. AppKit and Foundation are linked via the `#[link]` blocks in `ffi`, so these
// classes are present at runtime; a null pointer would simply make subsequent message sends
// no-ops.
static RUNTIME: LazyLock<Runtime> = LazyLock::new(|| unsafe {
    use ffi::{objc_getClass, sel_registerName};
    Runtime {
        ns_application: objc_getClass(c"NSApplication".as_ptr()),
        ns_event: objc_getClass(c"NSEvent".as_ptr()),
        ns_date: objc_getClass(c"NSDate".as_ptr()),
        shared_application: sel_registerName(c"sharedApplication".as_ptr()),
        is_running: sel_registerName(c"isRunning".as_ptr()),
        run: sel_registerName(c"run".as_ptr()),
        stop: sel_registerName(c"stop:".as_ptr()),
        next_event: sel_registerName(c"nextEventMatchingMask:untilDate:inMode:dequeue:".as_ptr()),
        send_event: sel_registerName(c"sendEvent:".as_ptr()),
        post_event: sel_registerName(c"postEvent:atStart:".as_ptr()),
        other_event: sel_registerName(
            c"otherEventWithType:location:modifierFlags:timestamp:windowNumber:context:subtype:data1:data2:"
                .as_ptr(),
        ),
        distant_future: sel_registerName(c"distantFuture".as_ptr()),
        date_from_now: sel_registerName(c"dateWithTimeIntervalSinceNow:".as_ptr()),
    }
});

/// Invokes `[receiver sel]` via `objc_msgSend` cast to `extern "C-unwind" fn(Id, Sel) -> R`.
///
/// # Safety
/// `receiver` must be nil or a valid Objective-C object/class that responds to `sel`. The
/// target method must take zero arguments and return `R` under the C ABI (`()` for `void`, or
/// a register-sized scalar/pointer such as `Id` or `i8` for `BOOL`, never a struct requiring
/// `objc_msgSend_stret`). Any thread-affinity requirements of `receiver` (such as main-thread
/// access for AppKit objects) must be upheld by the caller.
unsafe fn send0<R>(receiver: Id, sel: Sel) -> R {
    // SAFETY: `objc_msgSend` dispatches to the method implementation with the exact ABI
    // registers passed by the caller. Transmuting its symbol address (`*const ()`) to a
    // function pointer of matching arity and return type is valid, and the call is sound under
    // this function's safety contract.
    unsafe {
        let f: unsafe extern "C-unwind" fn(Id, Sel) -> R =
            std::mem::transmute(ffi::objc_msgSend as *const ());
        f(receiver, sel)
    }
}

/// Invokes `[receiver sel:a]` via `objc_msgSend` cast to `extern "C-unwind" fn(Id, Sel, A) -> R`.
///
/// # Safety
/// Same invariants as [`send0`], for a method taking one by-value argument whose C ABI type
/// matches `A`.
unsafe fn send1<A, R>(receiver: Id, sel: Sel, a: A) -> R {
    // SAFETY: Per `send0`, the caller guarantees `(Id, Sel, A) -> R` matches the Objective-C
    // method signature for `sel` on `receiver`.
    unsafe {
        let f: unsafe extern "C-unwind" fn(Id, Sel, A) -> R =
            std::mem::transmute(ffi::objc_msgSend as *const ());
        f(receiver, sel, a)
    }
}

/// Invokes `[receiver sel:a with:b]` via `objc_msgSend` cast to
/// `extern "C-unwind" fn(Id, Sel, A, B) -> R`.
///
/// # Safety
/// Same invariants as [`send0`], for a method taking two by-value arguments whose C ABI types
/// match `A` and `B`.
unsafe fn send2<A, B, R>(receiver: Id, sel: Sel, a: A, b: B) -> R {
    // SAFETY: Per `send0`, the caller guarantees `(Id, Sel, A, B) -> R` matches the Objective-C
    // method signature for `sel` on `receiver`.
    unsafe {
        let f: unsafe extern "C-unwind" fn(Id, Sel, A, B) -> R =
            std::mem::transmute(ffi::objc_msgSend as *const ());
        f(receiver, sel, a, b)
    }
}

/// Scoped Objective-C autorelease pool guard backed by `objc_autoreleasePoolPush` /
/// `objc_autoreleasePoolPop`.
struct AutoreleasePool(*mut c_void);

impl AutoreleasePool {
    fn new() -> Self {
        // SAFETY: `objc_autoreleasePoolPush` takes no arguments and returns an opaque pool
        // token that is popped once when `Drop` runs.
        Self(unsafe { ffi::objc_autoreleasePoolPush() })
    }
}

impl Drop for AutoreleasePool {
    fn drop(&mut self) {
        // SAFETY: `self.0` is the token returned by `objc_autoreleasePoolPush` in `new`, and
        // stack-scoped guards are dropped in LIFO order on the creating thread.
        unsafe { ffi::objc_autoreleasePoolPop(self.0) }
    }
}

fn ns_app() -> Id {
    let rt = &*RUNTIME;
    // SAFETY: `rt.ns_application` is the `NSApplication` class and `sharedApplication` takes no
    // arguments and returns `Id`, matching `send0::<Id>`.
    unsafe { send0(rt.ns_application, rt.shared_application) }
}

/// Calls `[app nextEventMatchingMask:NSEventMaskAny untilDate:until inMode:NSDefaultRunLoopMode
/// dequeue:YES]`.
fn next_event(app: Id, until: Id) -> Id {
    let rt = &*RUNTIME;
    // SAFETY: `f` matches `nextEventMatchingMask:untilDate:inMode:dequeue:` (`NSUInteger`,
    // `NSDate *`, `NSRunLoopMode`, `BOOL` -> `NSEvent *`). `app` is `NSApp` and `until` is
    // either null or a live `NSDate` created on the main thread inside an active autorelease
    // pool; `NSDefaultRunLoopMode` is a Foundation constant.
    unsafe {
        let f: unsafe extern "C-unwind" fn(Id, Sel, usize, Id, Id, i8) -> Id =
            std::mem::transmute(ffi::objc_msgSend as *const ());
        f(
            app,
            rt.next_event,
            NS_EVENT_MASK_ANY,
            until,
            ffi::NSDefaultRunLoopMode,
            1,
        )
    }
}

/// Posts an application-defined `NSEvent` to unblock `nextEventMatchingMask:`.
fn post_wakeup_event() {
    let _pool = AutoreleasePool::new();
    let rt = &*RUNTIME;
    // SAFETY: `make` matches `+[NSEvent otherEventWithType:location:modifierFlags:timestamp:
    // windowNumber:context:subtype:data1:data2:]` returning an autoreleased `NSEvent *` bound
    // to `_pool` above. `rt.ns_event` is the `NSEvent` class, `NSPoint` is passed by value, and
    // `postEvent:atStart:` takes `(Id, i8)` returning `()`, matching `send2::<Id, i8, ()>`.
    // Called on the main thread from `wake_source_perform` or `stop_nsapp_after_launch`.
    unsafe {
        let make: unsafe extern "C-unwind" fn(
            Id,
            Sel,
            usize,
            ffi::NSPoint,
            usize,
            f64,
            isize,
            Id,
            i16,
            isize,
            isize,
        ) -> Id = std::mem::transmute(ffi::objc_msgSend as *const ());
        let event = make(
            rt.ns_event,
            rt.other_event,
            NS_EVENT_TYPE_APPLICATION_DEFINED,
            ffi::NSPoint { x: 0.0, y: 0.0 },
            0,
            0.0,
            0,
            std::ptr::null_mut(),
            WAKEUP_SUBTYPE,
            0,
            0,
        );
        send2::<Id, i8, ()>(ns_app(), rt.post_event, event, 0);
    }
}

/// Tracks whether `ensure_nsapp_initialized` has already invoked `[NSApp run]`.
static NSAPP_RUN_CALLED: AtomicBool = AtomicBool::new(false);
/// True while `[NSApp run]` is executing its initial launch cycle.
static INITIALIZING_NSAPP: AtomicBool = AtomicBool::new(false);
/// Records a wake-up signal received while `INITIALIZING_NSAPP` was true so it is re-signaled
/// once launch completes.
static WAKE_DEFERRED: AtomicBool = AtomicBool::new(false);
/// True while the main thread is in `process_events` with `can_wait == true` and may be
/// waiting inside `nextEventMatchingMask:`.
static WAIT_FOR_MORE_EVENTS: AtomicBool = AtomicBool::new(false);

/// Run-loop source callback executed on the main thread when `WakeSource` is signaled.
extern "C" fn wake_source_perform(_info: *mut c_void) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if INITIALIZING_NSAPP.load(Ordering::SeqCst) {
            WAKE_DEFERRED.store(true, Ordering::SeqCst);
            return;
        }
        if WAIT_FOR_MORE_EVENTS.load(Ordering::SeqCst) {
            post_wakeup_event();
        }
    }));
}

/// One-shot main run-loop timer callback that stops `[NSApp run]` right after AppKit finishes
/// launching.
extern "C" fn stop_nsapp_after_launch(_timer: CFTypeRef, _info: *mut c_void) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let app = ns_app();
        // SAFETY: `stop:` takes one `Id` sender argument and returns `()`, matching
        // `send1::<Id, ()>`. Executed on the main thread by the main run loop timer scheduled
        // in `ensure_nsapp_initialized`.
        unsafe { send1::<Id, ()>(app, RUNTIME.stop, app) };
        post_wakeup_event();
    }));
}

/// Version-0 `CFRunLoopSource` attached to the main run loop in `kCFRunLoopCommonModes`.
struct WakeSource(CFTypeRef);

// SAFETY: `CFRunLoopSourceSignal`, `CFRunLoopWakeUp`, `CFRunLoopGetMain`, and
// `CFRunLoopSourceInvalidate` are thread-safe CoreFoundation functions, so transferring
// ownership of the source handle across threads is sound.
unsafe impl Send for WakeSource {}
// SAFETY: Shared references only invoke thread-safe CoreFoundation signaling/wakeup calls.
unsafe impl Sync for WakeSource {}

impl WakeSource {
    fn new() -> Self {
        let mut context = ffi::CFRunLoopSourceContext {
            version: 0,
            info: std::ptr::null_mut(),
            retain: None,
            release: None,
            copy_description: None,
            equal: None,
            hash: None,
            schedule: None,
            cancel: None,
            perform: Some(wake_source_perform),
        };
        // SAFETY: `context` is a stack-allocated version-0 `CFRunLoopSourceContext` with
        // unused callbacks set to `None` and `perform` set to `wake_source_perform`;
        // `CFRunLoopSourceCreate` copies `context` during the call. The returned handle is
        // asserted non-null before registering on the main run loop with `kCFRunLoopCommonModes`.
        unsafe {
            let source = ffi::CFRunLoopSourceCreate(std::ptr::null(), 0, &mut context);
            assert!(!source.is_null(), "CFRunLoopSourceCreate");
            ffi::CFRunLoopAddSource(ffi::CFRunLoopGetMain(), source, ffi::kCFRunLoopCommonModes);
            Self(source)
        }
    }

    fn signal(&self) {
        // SAFETY: `self.0` remains valid for the lifetime of `&self` (invalidated and released
        // only in `Drop`). `CFRunLoopSourceSignal`, `CFRunLoopWakeUp`, and `CFRunLoopGetMain`
        // are thread-safe CoreFoundation APIs.
        unsafe {
            ffi::CFRunLoopSourceSignal(self.0);
            ffi::CFRunLoopWakeUp(ffi::CFRunLoopGetMain());
        }
    }
}

impl Drop for WakeSource {
    fn drop(&mut self) {
        // SAFETY: `self.0` is owned exclusively by this `WakeSource` (shared via `Arc` with
        // handles, so `Drop` runs once when the last reference drops). Invalidation and
        // `CFRelease` happen exactly once.
        unsafe {
            ffi::CFRunLoopSourceInvalidate(self.0);
            ffi::CFRelease(self.0);
        }
    }
}

#[derive(Clone)]
pub struct CocoaEventDispatcherHandle {
    wake: Arc<WakeSource>,
}

impl EventDispatcherHandle for CocoaEventDispatcherHandle {
    fn wake_up(&self) {
        self.wake.signal();
    }
}

pub struct CocoaEventDispatcher {
    wake: Arc<WakeSource>,
    native_filters: NativeEventFilterChain,
}

impl Default for CocoaEventDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII guard that clears `INITIALIZING_NSAPP` and replays any deferred wake-up on scope exit,
/// including during stack unwinding.
struct InitializingNsAppGuard<'a> {
    wake: &'a WakeSource,
}

impl Drop for InitializingNsAppGuard<'_> {
    fn drop(&mut self) {
        INITIALIZING_NSAPP.store(false, Ordering::SeqCst);
        if WAKE_DEFERRED.swap(false, Ordering::SeqCst) {
            self.wake.signal();
        }
    }
}

/// RAII guard that invalidates and releases a `CFRunLoopTimer` on scope exit, including
/// during stack unwinding.
struct LaunchTimerGuard(CFTypeRef);

impl Drop for LaunchTimerGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` is the non-null `CFRunLoopTimer` created in
        // `ensure_nsapp_initialized` and owned exclusively by this guard, so it is invalidated
        // and released exactly once.
        unsafe {
            ffi::CFRunLoopTimerInvalidate(self.0);
            ffi::CFRelease(self.0);
        }
    }
}

/// RAII guard that restores `WAIT_FOR_MORE_EVENTS` to its previous value on scope exit,
/// including during stack unwinding.
struct WaitForMoreEventsGuard {
    outer_wait: bool,
}

impl WaitForMoreEventsGuard {
    fn enter(can_wait: bool) -> Self {
        Self {
            outer_wait: WAIT_FOR_MORE_EVENTS.swap(can_wait, Ordering::SeqCst),
        }
    }
}

impl Drop for WaitForMoreEventsGuard {
    fn drop(&mut self) {
        WAIT_FOR_MORE_EVENTS.store(self.outer_wait, Ordering::SeqCst);
    }
}

impl CocoaEventDispatcher {
    pub fn new() -> Self {
        Self {
            wake: Arc::new(WakeSource::new()),
            native_filters: NativeEventFilterChain::new(),
        }
    }

    pub fn clone_handle(&self) -> CocoaEventDispatcherHandle {
        CocoaEventDispatcherHandle {
            wake: Arc::clone(&self.wake),
        }
    }

    /// Ensures `NSApp` has completed AppKit launch initialization by scheduling a zero-interval
    /// `CFRunLoopTimer` that stops `[NSApp run]` immediately after launch.
    fn ensure_nsapp_initialized(&self, app: Id) {
        let rt = &*RUNTIME;
        if NSAPP_RUN_CALLED.load(Ordering::SeqCst)
            // SAFETY: `app` is `NSApp` and `isRunning` takes zero arguments and returns `BOOL`
            // (`i8`), matching `send0::<i8>`.
            || unsafe { send0::<i8>(app, rt.is_running) } != 0
        {
            return;
        }
        NSAPP_RUN_CALLED.store(true, Ordering::SeqCst);
        INITIALIZING_NSAPP.store(true, Ordering::SeqCst);
        let _init_guard = InitializingNsAppGuard { wake: &self.wake };
        // SAFETY: Called on the main thread (enforced by `process_events`).
        // `CFRunLoopTimerCreate` receives a null default allocator, `stop_nsapp_after_launch`
        // matching `TimerCallback`, and a null context; the timer is asserted non-null and
        // guarded by `LaunchTimerGuard` so it is invalidated and released on exit or unwind.
        // `[NSApp run]` takes no arguments and returns `()`, matching `send0::<()>`.
        unsafe {
            let main = ffi::CFRunLoopGetMain();
            let now = ffi::CFAbsoluteTimeGetCurrent();
            let timer = ffi::CFRunLoopTimerCreate(
                std::ptr::null(),
                now,
                0.0,
                0,
                0,
                stop_nsapp_after_launch,
                std::ptr::null_mut(),
            );
            assert!(!timer.is_null(), "CFRunLoopTimerCreate");
            let _timer_guard = LaunchTimerGuard(timer);
            ffi::CFRunLoopAddTimer(main, timer, ffi::kCFRunLoopCommonModes);
            send0::<()>(app, rt.run);
        }
    }

    /// Drains all currently queued `NSEvent`s through the native event filter chain and
    /// `[NSApp sendEvent:]`. Returns `true` if at least one event was dispatched.
    fn send_queued_events(&self, app: Id) -> bool {
        let rt = &*RUNTIME;
        let mut sent = false;
        loop {
            let _pool = AutoreleasePool::new();
            let event = next_event(app, std::ptr::null_mut());
            if event.is_null() {
                return sent;
            }
            let mut result = 0isize;
            if !self.native_filters.filter_native(
                "NSEvent",
                &NativeMessage::Mac(event),
                &mut result,
            ) {
                // SAFETY: `sendEvent:` takes one `Id` argument and returns `()`, matching
                // `send1::<Id, ()>`. `app` is `NSApp` and `event` is the non-null `NSEvent`
                // dequeued on the main thread inside this iteration's autorelease pool.
                unsafe { send1::<Id, ()>(app, rt.send_event, event) };
                sent = true;
            }
        }
    }

    /// Waits in `nextEventMatchingMask:untilDate:inMode:dequeue:` up to `timeout` (or
    /// `distantFuture` when `None`), then re-posts any received event at the front of the queue
    /// so the caller's drain loop dispatches it.
    fn wait_for_more_events(app: Id, timeout: Option<Duration>) -> bool {
        let rt = &*RUNTIME;
        let _pool = AutoreleasePool::new();
        // SAFETY: `rt.ns_date` is the `NSDate` class; `dateWithTimeIntervalSinceNow:` takes
        // `f64` and returns `Id`, and `distantFuture` takes no arguments and returns `Id`,
        // matching `send1`/`send0`. `until` is passed to `next_event` on the main thread, and
        // any non-null `NSEvent` returned is re-enqueued at the front via `postEvent:atStart:`
        // (`send2::<Id, i8, ()>` with `atStart = 1`).
        unsafe {
            let until: Id = match timeout {
                Some(timeout) => send1(rt.ns_date, rt.date_from_now, timeout.as_secs_f64()),
                None => send0(rt.ns_date, rt.distant_future),
            };
            let event = next_event(app, until);
            if event.is_null() {
                return false;
            }
            send2::<Id, i8, ()>(app, rt.post_event, event, 1);
        }
        true
    }
}

impl EventDispatcher for CocoaEventDispatcher {
    fn wake_up(&self) {
        self.wake.signal();
    }

    fn clone_handle(&self) -> Arc<dyn EventDispatcherHandle> {
        Arc::new(self.clone_handle())
    }

    fn install_native_event_filter(&self, filter: Box<dyn NativeEventFilter>) {
        self.native_filters.install(filter);
    }

    fn filter_native_event(
        &self,
        event_type: &str,
        msg: &NativeMessage,
        result: &mut isize,
    ) -> bool {
        self.native_filters.filter_native(event_type, msg, result)
    }

    fn process_events(
        &self,
        can_wait: bool,
        next_timer_timeout: Option<Duration>,
    ) -> DispatchResult {
        crate::object::ThreadContext::assert_main_thread("CocoaEventDispatcher::process_events");

        let _pool = AutoreleasePool::new();
        let app = ns_app();
        let _wait_guard = WaitForMoreEventsGuard::enter(can_wait);
        self.ensure_nsapp_initialized(app);

        let mut wait = can_wait;
        let sent = loop {
            if self.send_queued_events(app) {
                break true;
            }
            if !wait || !Self::wait_for_more_events(app, next_timer_timeout) {
                break false;
            }
            // Drain the event that ended the wait without blocking a second time.
            WAIT_FOR_MORE_EVENTS.store(false, Ordering::SeqCst);
            wait = false;
        };
        drop(_wait_guard);

        if sent {
            DispatchResult::Normal
        } else {
            DispatchResult::Timeout
        }
    }

    fn register_timer(&self, _entry: &TimerEntry) {}

    fn unregister_timer(&self, _entry: &TimerEntry) {}

    fn send_timer_events(&self, registry: &Mutex<TimerRegistry>) {
        crate::timer::deliver_due_timers(registry, crate::timer::current_time_ms(), []);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cocoa_dispatcher_main_thread_enforcement() {
        let handle = std::thread::spawn(|| {
            crate::object::ThreadContext::init_current(false, None);
            let dispatcher = CocoaEventDispatcher::new();
            let _ = dispatcher.process_events(false, None);
        });

        let join_res = handle.join();
        assert!(
            join_res.is_err(),
            "Calling process_events from non-main thread must panic"
        );
    }
}
