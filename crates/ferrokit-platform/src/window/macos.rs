// SPDX-License-Identifier: MIT OR Apache-2.0
use ferrokit_core::object::ThreadContext;
use ferrokit_gui::geometry::Region;
use ferrokit_gui::geometry::primitives::{Point, Rect};
use ferrokit_gui::paint::Pixmap;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};

use crate::backdrop::BackdropState;
use crate::cursor::{CocoaCursor, CursorShape};
use crate::objc_runtime::appkit;
use crate::objc_runtime::{
    CGFloat, CGRect, CGSize, Class, Id, NS_BACKING_STORE_BUFFERED, NS_FLOATING_WINDOW_LEVEL,
    NS_MODAL_PANEL_WINDOW_LEVEL, NS_NORMAL_WINDOW_LEVEL, NS_SCREEN_SAVER_WINDOW_LEVEL,
    NS_VISUAL_EFFECT_STATE_ACTIVE, NS_VISUAL_EFFECT_STATE_INACTIVE,
    NS_WINDOW_STYLE_MASK_BORDERLESS, NS_WINDOW_STYLE_MASK_CLOSABLE,
    NS_WINDOW_STYLE_MASK_MINIATURIZABLE, NS_WINDOW_STYLE_MASK_RESIZABLE,
    NS_WINDOW_STYLE_MASK_TITLED, NSInteger, NSUInteger, ObjcMsg, Sel,
};
use crate::platform_window::PlatformWindow;
use crate::surface::{CocoaLayerSurface, PlatformSurface};
use crate::window::WindowFlags;
use crate::window::macos_input as input;
use crate::window_system_interface::WindowSystemEventHandler;

/// `NSWindowAbove`: orders the child window above its parent in AppKit's window list.
const NS_WINDOW_ABOVE: NSInteger = 1;

/// An input or window lifecycle event delivered through [`CocoaNativeWindow::dispatch_cocoa_event`].
///
/// Pointer coordinates are in flipped `NSView` logical points (origin at the top-left of the
/// content view). `modifiers` and `key` use the platform key/modifier bitmasks expected by
/// [`WindowSystemEventHandler`].
#[derive(Debug, Clone, PartialEq)]
pub enum CocoaNativeEvent {
    MouseDown {
        x: f64,
        y: f64,
        /// `-[NSEvent buttonNumber]`: 0 left, 1 right, 2 middle, 3+ extra buttons.
        button: u16,
        modifiers: u32,
    },
    MouseUp {
        x: f64,
        y: f64,
        button: u16,
        modifiers: u32,
    },
    MouseMoved {
        x: f64,
        y: f64,
        modifiers: u32,
    },
    /// The pointer entered the content view; forwarded to the handler as a move to `(x, y)`.
    MouseEntered {
        x: f64,
        y: f64,
        modifiers: u32,
    },
    /// The pointer left the content view.
    MouseExited,
    /// Angular scroll deltas in 1/8-degree units (120 per standard wheel notch).
    ScrollWheel {
        x: f64,
        y: f64,
        delta_x: f64,
        delta_y: f64,
        modifiers: u32,
    },
    KeyDown {
        key: u32,
        modifiers: u32,
        is_repeat: bool,
    },
    KeyUp {
        key: u32,
        modifiers: u32,
    },
    /// Input-method text event: `commit` is finalized text, while `preedit` is an active
    /// composition string with the caret at `cursor` (in UTF-16 code units).
    TextInput {
        commit: String,
        preedit: String,
        cursor: i32,
    },
    WindowResized {
        width: f64,
        height: f64,
    },
    WindowCloseRequested,
    WindowFocusIn,
    WindowFocusOut,
    WindowMoved {
        geometry: Rect,
    },
    WindowDpiChanged {
        dpi_x: u32,
        dpi_y: u32,
    },
}

/// Visual effect materials for macOS translucent vibrancy backgrounds (`NSVisualEffectView`).
#[repr(i64)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CocoaVibrancyMaterial {
    Titlebar = 3,
    Selection = 4,
    Menu = 5,
    Popover = 6,
    Sidebar = 7,
    HeaderView = 10,
    Sheet = 11,
    WindowBackground = 12,
    HudWindow = 13,
    FullScreenUI = 15,
    ToolTip = 17,
    ContentBackground = 18,
    UnderWindowBackground = 21,
    UnderPageBackground = 22,
}

/// Native macOS AppKit window (`NSWindow`) paired with a flipped, layer-backed `NSView` content
/// view and a `CALayer` backing surface.
pub struct CocoaNativeWindow {
    ns_window: Id,
    ns_view: Id,
    title: String,
    geometry: Rect,
    flags: WindowFlags,
    stays_on_top: bool,
    click_through: bool,
    visible: AtomicBool,
    surface: CocoaLayerSurface,
    pending_events: Mutex<Vec<CocoaNativeEvent>>,
    opacity: f32,
    size_limits: crate::size_limits::SizeLimits,
    vibrancy_view: Option<Id>,
    vibrancy_material: Option<CocoaVibrancyMaterial>,
    /// The `NSVisualEffectView` managed by `set_backdrop`, removed when backdrop is cleared.
    backdrop_view: Option<Id>,
    /// Requested backdrop configuration and whether its blur is currently suspended.
    backdrop_state: BackdropState,
    /// Pending window position applied atomically on the next `present_region`.
    target_pos: Option<Point>,
    /// Tracks whether `apply_mask` turned an opaque window transparent so clearing the mask can
    /// restore opacity.
    mask_made_transparent: bool,
    /// `NSNotificationCenter` observers forwarding window delegate notifications to `macos_input`.
    window_observers: Vec<crate::objc_runtime::ActionTarget>,
    /// Corner radius applied to the active `NSVisualEffectView.layer`.
    backdrop_corner_radius: f32,
    /// Explicit override for `NSWindow.hidesOnDeactivate` set via `set_hides_on_deactivate`.
    hides_on_deactivate_override: Option<bool>,
}

// Deliberately neither `Send` nor `Sync`: AppKit objects (`Id`) may only be messaged from the main
// thread, and the boxed `WindowSystemEventHandler` has no thread-safety bound.

/// Tracks the `ns_window` pointer address of every live `CocoaNativeWindow`.
///
/// Entries are inserted in `new` and removed in `Drop` before the `NSWindow` is released.
/// Handles passed to `set_transient_parent` or returned by `parentWindow` / `childWindows` are
/// only messaged if present here, ensuring we never message arbitrary handles or windows managed
/// outside ferrokit. Stored in a process-wide set rather than thread-local storage so it outlives
/// any window, including those dropped during thread teardown.
static LIVE_WINDOWS: LazyLock<Mutex<HashSet<usize>>> = LazyLock::new(Mutex::default);

fn live_windows() -> MutexGuard<'static, HashSet<usize>> {
    // Only single inserts and removes happen under the lock, so the set remains consistent even
    // after a panic.
    LIVE_WINDOWS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Returns `true` if `handle` is the `ns_window` address of a live `CocoaNativeWindow`.
fn is_live_window(handle: usize) -> bool {
    live_windows().contains(&handle)
}

/// Queries the live content `(width, height)` of a registered `CocoaNativeWindow` handle when
/// called on the AppKit main thread, or `None` if the handle is not a live Cocoa window.
pub(crate) fn live_window_size(handle: usize) -> Option<(i32, i32)> {
    if handle == 0 || !is_live_window(handle) || !appkit::is_main_thread() {
        return None;
    }
    let geo = window_flipped_geometry(Id(handle as *mut std::ffi::c_void));
    (geo.width > 0 && geo.height > 0).then_some((geo.width, geo.height))
}

/// Clamps a window extent to at least 1 pixel so backing-surface allocation never fails on empty or
/// negative initial dimensions after the `NSWindow` has been created.
fn surface_dim(v: i32) -> u32 {
    v.max(1) as u32
}

impl CocoaNativeWindow {
    pub fn new(title: &str, rect: Rect, flags: WindowFlags) -> Result<Self, &'static str> {
        ThreadContext::assert_main_thread("CocoaNativeWindow::new");

        #[cfg(target_os = "macos")]
        let window_class = if flags.contains(WindowFlags::TOOLTIP) {
            // Tooltips never take keyboard focus; a standard borderless NSWindow refuses key status.
            Class::get("NSWindow").ok_or("Cannot find NSWindow class")?
        } else {
            // Borderless/custom-framed windows that need keyboard focus use `FerrokitNSWindow`
            // because plain `NSWindow` instances without a title bar refuse key status.
            appkit::ferrokit_window_class()
        };
        #[cfg(not(target_os = "macos"))]
        let window_class = Class::get("NSWindow").ok_or("Cannot find NSWindow class")?;

        // Content views use `FerrokitNSView`, whose `-isFlipped` returns YES.
        #[cfg(target_os = "macos")]
        let view_class = crate::objc_runtime::ferrokit_view_class();
        #[cfg(not(target_os = "macos"))]
        let view_class = Class::get("FerrokitNSView").ok_or("Cannot find class FerrokitNSView")?;

        let style_mask = cocoa_style_mask(flags);

        // SAFETY: `alloc` takes no arguments and returns an object, matching `send_class_0`;
        // `window_class` is the NSWindow/FerrokitNSWindow class resolved above (a nil class would make
        // the send a no-op returning nil, which is checked right below). `new` asserted the main
        // thread at its start, which AppKit requires.
        let ns_window_alloc =
            unsafe { ObjcMsg::send_class_0(window_class, Sel::register("alloc")) };
        if ns_window_alloc.is_nil() {
            return Err("NSWindow allocation failed");
        }

        let cg_rect = native_rect(rect);

        // SAFETY: `initWithContentRect:styleMask:backing:defer:` takes (NSRect, NSUInteger,
        // NSUInteger, BOOL), exactly the arguments of `send_window_init`; the receiver is the
        // unconsumed `alloc` result checked non-nil above, so it is initialised exactly once.
        let ns_window = unsafe {
            ObjcMsg::send_window_init(
                ns_window_alloc,
                Sel::register("initWithContentRect:styleMask:backing:defer:"),
                cg_rect,
                style_mask,
                NS_BACKING_STORE_BUFFERED,
                false,
            )
        };

        // Disable `releasedWhenClosed` so closing the window via UI does not free `ns_window`
        // before `Drop` runs.
        // SAFETY: `ns_window` is the object initialised above (nil is a no-op); `setReleasedWhenClosed:`
        // takes one BOOL, matching `send_bool`.
        unsafe { ObjcMsg::send_bool(ns_window, Sel::register("setReleasedWhenClosed:"), false) };
        // SAFETY: `ns_window` as above; `setTitle:` takes one NSString, which `send_str` builds from
        // `title` and passes (the string is copied by AppKit).
        unsafe { ObjcMsg::send_str(ns_window, Sel::register("setTitle:"), title) };

        // SAFETY: `alloc` takes no arguments and returns an object, matching `send_class_0`;
        // `view_class` is `FerrokitNSView` (registered by `ferrokit_view_class`).
        let ns_view_alloc = unsafe { ObjcMsg::send_class_0(view_class, Sel::register("alloc")) };
        let view_rect = CGRect::new(0.0, 0.0, rect.width as f64, rect.height as f64);
        // SAFETY: `initWithFrame:` takes one NSRect, matching `send_rect`; the receiver is the
        // unconsumed `alloc` result from the previous statement.
        let ns_view = unsafe {
            ObjcMsg::send_rect(ns_view_alloc, Sel::register("initWithFrame:"), view_rect)
        };

        // SAFETY: `ns_window` and `ns_view` are the freshly created objects above;
        // `setContentView:` takes one object (the window retains it, so our +1 stays ours).
        unsafe { ObjcMsg::send_id(ns_window, Sel::register("setContentView:"), ns_view) };
        // Make the content view the first responder so keyboard events route to it.
        // SAFETY: `ns_window` and `ns_view` as above; `makeFirstResponder:` takes one responder
        // object and returns BOOL, which `send_id_logged` ignores as an object-sized return.
        unsafe {
            ObjcMsg::send_id_logged(ns_window, Sel::register("makeFirstResponder:"), ns_view)
        };
        // Enable mouse-moved delivery on the window in addition to tracking areas on the view.
        // SAFETY: `ns_window` as above; `setAcceptsMouseMovedEvents:` takes one BOOL, matching
        // `send_bool_logged`.
        unsafe {
            ObjcMsg::send_bool_logged(
                ns_window,
                Sel::register("setAcceptsMouseMovedEvents:"),
                true,
            )
        };
        // Enable layer backing on the content view so the surface can present into its CALayer.
        // SAFETY: `ns_view` is the view created above; `setWantsLayer:` takes one BOOL.
        unsafe { ObjcMsg::send_bool(ns_view, Sel::register("setWantsLayer:"), true) };
        // SAFETY: `ns_view` as above; `layer` takes no arguments and returns an object.
        let layer = unsafe { ObjcMsg::send_0(ns_view, Sel::register("layer")) };

        // SAFETY: `ns_window` as above; `setLevel:` takes one NSInteger, which `send_int` passes
        // (`cocoa_window_level` returns an `NSWindowLevel`, an NSInteger).
        unsafe {
            ObjcMsg::send_int(
                ns_window,
                Sel::register("setLevel:"),
                cocoa_window_level(flags),
            )
        };
        let stays_on_top =
            flags.contains(WindowFlags::STAYS_ON_TOP) || flags.contains(WindowFlags::TOOLTIP);

        let click_through = flags.contains(WindowFlags::CLICK_THROUGH);
        if click_through {
            // SAFETY: `ns_window` as above; `setIgnoresMouseEvents:` takes one BOOL.
            unsafe { ObjcMsg::send_bool(ns_window, Sel::register("setIgnoresMouseEvents:"), true) };
        }

        // Tool windows hide automatically when the application deactivates.
        if flags.contains(WindowFlags::TOOL) {
            // SAFETY: `ns_window` as above; `setHidesOnDeactivate:` takes one BOOL.
            unsafe {
                ObjcMsg::send_bool_logged(ns_window, Sel::register("setHidesOnDeactivate:"), true)
            };
        }
        if flags.contains(WindowFlags::LAYERED) {
            Self::apply_window_transparent(ns_window);
        }

        // SAFETY: `layer` is nil or the backing layer of `ns_view`, which owns it; the view is
        // released only in `Drop`, after the last use of `surface`, which this window owns.
        let surface = match unsafe {
            CocoaLayerSurface::new(
                layer.as_ptr() as usize,
                surface_dim(rect.width),
                surface_dim(rect.height),
            )
        } {
            Ok(surface) => surface,
            Err(err) => {
                // Nothing owns the window yet: release our +1 references to `ns_view` and `ns_window`.
                // SAFETY: `ns_view` and `ns_window` are the +1 objects this function created and
                // nothing else owns them yet (`register_view` has not run, no `Self` exists), so
                // each `release` balances exactly one `alloc`/`init`; `release` takes no arguments.
                unsafe { ObjcMsg::send_0(ns_view, Sel::register("release")) };
                // SAFETY: see the `release` of `ns_view` above; `ns_window` is released once.
                unsafe { ObjcMsg::send_0(ns_window, Sel::register("release")) };
                return Err(err);
            }
        };

        // Register the view with the input dispatcher before AppKit can invoke view callbacks.
        input::register_view(ns_view, ns_window);
        input::update_tracking_area(ns_view);
        if !ns_window.is_nil() {
            live_windows().insert(ns_window.0 as usize);
        }

        let center_class = Class::get("NSNotificationCenter").unwrap_or(Class::NIL);
        // SAFETY: `defaultCenter` is a no-argument class method returning an object.
        let center = unsafe { ObjcMsg::send_class_0(center_class, Sel::register("defaultCenter")) };
        let mut window_observers = Vec::new();
        if !center.is_nil() && !ns_window.is_nil() {
            // Close requests are handled synchronously via `FerrokitNSWindow windowShouldClose:`
            // (`input::window_should_close`) so the handler can veto closing.
            const NOTIFICATIONS: [&str; 6] = [
                "NSWindowDidBecomeKeyNotification",
                "NSWindowDidResignKeyNotification",
                "NSWindowDidResizeNotification",
                "NSWindowDidMoveNotification",
                "NSWindowDidChangeBackingPropertiesNotification",
                "NSWindowDidChangeScreenNotification",
            ];
            for &notif in &NOTIFICATIONS {
                let view = ns_view;
                let win = ns_window;
                let notif_name = notif;
                match crate::objc_runtime::ActionTarget::new(move || {
                    input::dispatch_notification(view, win, notif_name);
                }) {
                    Ok(target) => {
                        // SAFETY: `center` is the shared NSNotificationCenter; `target` is a live
                        // ActionTarget responding to `ActionTarget::action()`; `win` is `ns_window`.
                        unsafe {
                            ObjcMsg::send_add_observer_logged(
                                center,
                                Sel::register("addObserver:selector:name:object:"),
                                target.id(),
                                crate::objc_runtime::ActionTarget::action(),
                                notif,
                                win,
                            );
                        }
                        window_observers.push(target);
                    }
                    Err(err) => {
                        eprintln!("ferrokit: cannot observe {notif} for a window: {err}");
                    }
                }
            }
        }

        Ok(Self {
            ns_window,
            ns_view,
            title: title.to_string(),
            geometry: rect,
            flags,
            stays_on_top,
            click_through,
            visible: AtomicBool::new(false),
            surface,
            pending_events: Mutex::new(Vec::new()),
            opacity: 1.0,
            size_limits: crate::size_limits::SizeLimits::default(),
            vibrancy_view: None,
            vibrancy_material: None,
            backdrop_view: None,
            backdrop_state: BackdropState::new(),
            target_pos: None,
            mask_made_transparent: false,
            window_observers,
            backdrop_corner_radius: 0.0,
            hides_on_deactivate_override: None,
        })
    }

    /// Makes `window` non-opaque with a clear background so per-pixel alpha and rounded
    /// content render without an opaque rectangular backing.
    fn apply_window_transparent(window: Id) {
        if window.is_nil() {
            return;
        }
        // SAFETY: `window` is the non-nil `NSWindow` of this window (`new` or `&mut self`);
        // `setOpaque:` takes one BOOL (`send_bool_logged`).
        unsafe { ObjcMsg::send_bool_logged(window, Sel::register("setOpaque:"), false) };
        let color_class = Class::get("NSColor").unwrap_or(Class::NIL);
        // SAFETY: `clearColor` is a no-argument class method of `NSColor` returning an object
        // (a nil class from `unwrap_or` makes the send a no-op returning nil).
        let clear_color =
            unsafe { ObjcMsg::send_class_0(color_class, Sel::register("clearColor")) };
        if !clear_color.is_nil() {
            // SAFETY: `window` is live and `clear_color` was checked non-nil;
            // `setBackgroundColor:` takes one `NSColor`, matching `send_id_logged`.
            unsafe {
                ObjcMsg::send_id_logged(window, Sel::register("setBackgroundColor:"), clear_color)
            };
        }
    }

    /// Applies rounded corner clipping on `effect_view`'s backing layer (`CALayer.cornerRadius`
    /// and `CALayer.masksToBounds`).
    fn apply_effect_view_corner_radius(effect_view: Id, radius: f32) {
        if effect_view.is_nil() {
            return;
        }
        // SAFETY: `effect_view` is a live `NSVisualEffectView` stored in `self.backdrop_view` or
        // `self.vibrancy_view`; `layer` takes no arguments and returns an object (nil checked next).
        let layer = unsafe { ObjcMsg::send_0(effect_view, Sel::register("layer")) };
        if layer.is_nil() {
            return;
        }
        // SAFETY: `layer` is the non-nil `CALayer` of the live effect view; `setCornerRadius:` takes
        // one `CGFloat` (`send_cgfloat_logged`) and `setMasksToBounds:` takes one `BOOL`
        // (`send_bool_logged`).
        unsafe {
            ObjcMsg::send_cgfloat_logged(
                layer,
                Sel::register("setCornerRadius:"),
                f64::from(radius),
            );
            ObjcMsg::send_bool_logged(layer, Sel::register("setMasksToBounds:"), radius > 0.0);
        }
    }

    #[inline]
    pub fn ns_window(&self) -> Id {
        self.ns_window
    }

    #[inline]
    pub fn ns_view(&self) -> Id {
        self.ns_view
    }

    #[inline]
    pub fn vibrancy_material(&self) -> Option<CocoaVibrancyMaterial> {
        self.vibrancy_material
    }

    /// Configures native macOS vibrancy material (`NSVisualEffectView`).
    pub fn set_vibrancy(&mut self, material: Option<CocoaVibrancyMaterial>) {
        self.vibrancy_material = material;
        if let Some(mat) = material {
            // 1. Make the window non-opaque with a clear background.
            // SAFETY: `self.ns_window` is created in `new` (+1) and released only in `Drop`, so it
            // is live for any `&mut self`; this runs on the main thread because the type is `!Send`
            // and was built under `assert_main_thread`. `setOpaque:` takes one BOOL.
            unsafe { ObjcMsg::send_bool(self.ns_window, Sel::register("setOpaque:"), false) };
            let color_class = Class::get("NSColor").unwrap_or(Class::NIL);
            // SAFETY: `clearColor` is a no-argument class method of `NSColor` returning an
            // object, matching `send_class_0` (a nil class from `unwrap_or` is a no-op).
            let clear_color =
                unsafe { ObjcMsg::send_class_0(color_class, Sel::register("clearColor")) };
            // SAFETY: `self.ns_window` is live (see above); `setBackgroundColor:` takes one NSColor,
            // which `clear_color` is (or nil, which AppKit accepts).
            unsafe {
                ObjcMsg::send_id(
                    self.ns_window,
                    Sel::register("setBackgroundColor:"),
                    clear_color,
                )
            };

            // 2. Instantiate or update the NSVisualEffectView behind the content layer.
            if self.vibrancy_view.is_none() {
                let effect_class = Class::get("NSVisualEffectView").unwrap_or(Class::NIL);
                // SAFETY: `alloc` takes no arguments and returns an object, matching
                // `send_class_0` (a nil class from `unwrap_or` is a no-op).
                let effect_alloc =
                    unsafe { ObjcMsg::send_class_0(effect_class, Sel::register("alloc")) };
                let current_geo = self.geometry();
                let view_rect = CGRect::new(
                    0.0,
                    0.0,
                    current_geo.width as f64,
                    current_geo.height as f64,
                );
                // SAFETY: `initWithFrame:` takes one NSRect, matching `send_rect`; the receiver is
                // the unconsumed `alloc` result above (nil is a no-op, checked below).
                let effect_view = unsafe {
                    ObjcMsg::send_rect(effect_alloc, Sel::register("initWithFrame:"), view_rect)
                };
                if !effect_view.is_nil() {
                    // NSVisualEffectBlendingModeBehindWindow = 0
                    // SAFETY: `effect_view` is the non-nil `NSVisualEffectView` initialised above;
                    // `setBlendingMode:` takes one NSInteger.
                    unsafe { ObjcMsg::send_int(effect_view, Sel::register("setBlendingMode:"), 0) };
                    // NSVisualEffectStateActive = 1
                    // SAFETY: as above; `setState:` takes one NSInteger.
                    unsafe { ObjcMsg::send_int(effect_view, Sel::register("setState:"), 1) };
                    // Place the effect view's CALayer behind the content layer by enabling layer
                    // backing and setting zPosition to -f32::MAX.
                    // SAFETY: `effect_view` is live; `setWantsLayer:` takes one BOOL.
                    unsafe {
                        ObjcMsg::send_bool(effect_view, Sel::register("setWantsLayer:"), true);
                    }
                    // SAFETY: `effect_view` is live; `layer` takes no arguments and returns an object.
                    let effect_layer =
                        unsafe { ObjcMsg::send_0(effect_view, Sel::register("layer")) };
                    // SAFETY: `effect_layer` is the layer just returned by the live view (nil is a
                    // no-op); `setZPosition:` takes one CGFloat.
                    unsafe {
                        ObjcMsg::send_cgfloat_logged(
                            effect_layer,
                            Sel::register("setZPosition:"),
                            f64::from(-f32::MAX),
                        );
                    }
                    // Autoresizing mask: NSViewWidthSizable (0x02) | NSViewHeightSizable (0x10) = 0x12
                    // SAFETY: `effect_view` is live; `setAutoresizingMask:` takes NSUInteger.
                    unsafe {
                        ObjcMsg::send_uint_logged(
                            effect_view,
                            Sel::register("setAutoresizingMask:"),
                            0x12,
                        );
                    }
                    // SAFETY: `self.ns_view` is live (created in `new`, released in `Drop`) and
                    // `effect_view` is a live view; `addSubview:positioned:relativeTo:` with
                    // `NSWindowBelow` and `nil` places the effect view at the bottom of the
                    // subview list and retains it, so our +1 from `alloc`/`init` is kept and
                    // released in `set_vibrancy(None)`/`Drop`.
                    unsafe {
                        ObjcMsg::send_add_subview_positioned(
                            self.ns_view,
                            effect_view,
                            crate::objc_runtime::NS_WINDOW_BELOW,
                            Id::NIL,
                        )
                    };
                    self.vibrancy_view = Some(effect_view);
                }
            }

            if let Some(effect_view) = self.vibrancy_view {
                // SAFETY: `effect_view` is the live view stored in `self.vibrancy_view`, owned (+1)
                // by this window; `setMaterial:` takes one NSInteger (`mat` is a `#[repr(i64)]` enum).
                unsafe {
                    ObjcMsg::send_int(effect_view, Sel::register("setMaterial:"), mat as isize)
                };
                if self.backdrop_corner_radius > 0.0 {
                    Self::apply_effect_view_corner_radius(effect_view, self.backdrop_corner_radius);
                }
            }
        } else {
            let had_vibrancy_view = self.vibrancy_view.is_some();
            if let Some(effect_view) = self.vibrancy_view.take() {
                // SAFETY: `effect_view` was just taken from `self.vibrancy_view`, so it is the +1
                // object this window created and still owns; `removeFromSuperview` takes no arguments.
                unsafe { ObjcMsg::send_0(effect_view, Sel::register("removeFromSuperview")) };
                // Drop our +1 from `alloc`/`init`.
                // SAFETY: `effect_view` is still live (the superview's retain was just dropped, ours
                // remains); this `release` balances our own `alloc`/`init` and the value was taken
                // out of `self.vibrancy_view`, so it is released once.
                unsafe { ObjcMsg::send_0(effect_view, Sel::register("release")) };
            }
            if had_vibrancy_view {
                // A backdrop or mask may still require transparency; otherwise restore opacity.
                self.update_window_opacity();
            }
        }
    }

    #[inline]
    pub fn title(&self) -> &str {
        &self.title
    }

    #[inline]
    pub fn flags(&self) -> WindowFlags {
        self.flags
    }

    /// Delivers `event` to the window's installed [`WindowSystemEventHandler`], returning `false`
    /// if no handler is registered. Local positions are in flipped `NSView` coordinates and are
    /// translated to desktop coordinates using the live window origin.
    pub fn dispatch_cocoa_event(&mut self, event: CocoaNativeEvent) -> bool {
        if !input::has_handler(self.ns_view) {
            return false;
        }
        if let CocoaNativeEvent::WindowMoved { geometry } = &event {
            // Record the moved geometry so the notification path does not emit a duplicate move.
            self.geometry = *geometry;
            input::with_slot(self.ns_view, |slot| slot.last_geometry = Some(*geometry));
        } else {
            // Refresh geometry from AppKit in case the window was dragged or resized externally.
            self.geometry = self.geometry();
            if let CocoaNativeEvent::WindowResized { width, height } = &event {
                let _ = self
                    .surface
                    .resize(surface_dim(*width as i32), surface_dim(*height as i32));
            }
        }
        let origin = Point::new(self.geometry.x, self.geometry.y);
        input::dispatch(self.ns_view, event, origin)
    }

    pub fn queue_cocoa_event(&self, event: CocoaNativeEvent) {
        ferrokit_core::poison::lock_unpoisoned(&self.pending_events).push(event);
    }

    #[inline]
    pub fn is_visible(&self) -> bool {
        self.visible.load(Ordering::Acquire)
    }

    #[inline]
    pub fn is_flipped(&self) -> bool {
        // SAFETY: `self.ns_view` is created in `new` and released only in `Drop`, so it is live;
        // `isFlipped` takes no arguments and returns BOOL, matching `send_bool_return`.
        unsafe { ObjcMsg::send_bool_return(self.ns_view, Sel::register("isFlipped")) }
    }

    /// The backing surface the window presents into.
    #[inline]
    pub fn surface(&self) -> &CocoaLayerSurface {
        &self.surface
    }

    /// Sets the `NSVisualEffectView` state of the applied backdrop. Inactive state renders a flat
    /// material fill (suspending live blur). Returns `false` when no backdrop view is attached.
    fn set_backdrop_effect_active(&mut self, active: bool) -> bool {
        let Some(view) = self.backdrop_view else {
            return false;
        };
        let state = if active {
            NS_VISUAL_EFFECT_STATE_ACTIVE
        } else {
            NS_VISUAL_EFFECT_STATE_INACTIVE
        };
        // SAFETY: `view` is `self.backdrop_view`, the +1 effect view this window added and
        // releases when the backdrop is removed, so it is live; `setState:` takes one NSInteger.
        unsafe { ObjcMsg::send_int_logged(view, Sel::register("setState:"), state) };
        true
    }

    /// Clips the content layer to `region` (client-area points, origin top-left) with a
    /// `CAShapeLayer` mask. An opaque window is switched to non-opaque with `clearColor` while a
    /// mask is active so masked-out areas remain transparent and click-through. An empty region
    /// clears the mask.
    fn apply_mask(&mut self, region: &Region) {
        let window = self.ns_window;
        // SAFETY: `self.ns_view` is live (see `is_flipped`); `layer` takes no arguments and
        // returns an object (nil is checked next).
        let layer = unsafe { ObjcMsg::send_0(self.ns_view, Sel::register("layer")) };
        if layer.is_nil() {
            return;
        }
        if region.is_empty() {
            // SAFETY: `layer` is the non-nil backing layer just obtained; `setMask:` takes one
            // CALayer, here nil to remove the mask.
            unsafe { ObjcMsg::send_id_logged(layer, Sel::register("setMask:"), Id::NIL) };
            self.restore_opaque_after_mask();
            // SAFETY: `window` is `self.ns_window`, live from `new` to `Drop`; `invalidateShadow`
            // takes no arguments.
            unsafe { ObjcMsg::send_0_logged(window, Sel::register("invalidateShadow")) };
            return;
        }
        let rects: Vec<CGRect> = region
            .rects()
            .iter()
            .map(|r| CGRect::new(r.x as f64, r.y as f64, r.width as f64, r.height as f64))
            .collect();
        // SAFETY: `layer` is the live, non-nil backing layer of the content view; `bounds` and
        // `isGeometryFlipped` take no arguments and return an NSRect / BOOL, matching
        // `send_rect_return` / `send_bool_prop`. The shape layer is created (+1) by
        // `make_region_mask_layer` from a slice that outlives the call; `setMask:` takes one
        // CALayer and retains it, so the +1 is then released exactly once with `appkit::release`.
        unsafe {
            let bounds = ObjcMsg::send_rect_return(layer, Sel::register("bounds"));
            let flipped = ObjcMsg::send_bool_prop(layer, Sel::register("isGeometryFlipped"));
            let shape = appkit::make_region_mask_layer(&rects, bounds, flipped);
            if shape.is_nil() {
                return;
            }
            ObjcMsg::send_id_logged(layer, Sel::register("setMask:"), shape);
            appkit::release(shape);
        }
        if !self.mask_made_transparent
            && self.vibrancy_material.is_none()
            && self.backdrop_view.is_none()
            && !self.flags.contains(WindowFlags::LAYERED)
            // SAFETY: `window` is `self.ns_window`, live from `new` to `Drop`; `isOpaque` takes no
            // arguments and returns BOOL.
            && unsafe { ObjcMsg::send_bool_prop(window, Sel::register("isOpaque")) }
        {
            // SAFETY: `clearColor` is a no-argument class method of `NSColor` returning an object
            // (a nil class from `unwrap_or` is a no-op).
            let clear = unsafe {
                ObjcMsg::send_class_0(
                    Class::get("NSColor").unwrap_or(Class::NIL),
                    Sel::register("clearColor"),
                )
            };
            // SAFETY: `window` is live (see above); `setOpaque:` takes one BOOL and
            // `setBackgroundColor:` one NSColor, matching `send_bool_logged` / `send_id_logged`.
            unsafe {
                ObjcMsg::send_bool_logged(window, Sel::register("setOpaque:"), false);
                ObjcMsg::send_id_logged(window, Sel::register("setBackgroundColor:"), clear);
            }
            self.mask_made_transparent = true;
        }
        // SAFETY: `window` is `self.ns_window`, live from `new` to `Drop`; `invalidateShadow`
        // takes no arguments.
        unsafe { ObjcMsg::send_0_logged(window, Sel::register("invalidateShadow")) };
    }

    /// Restores window opacity if `apply_mask` had made it transparent and no other feature
    /// requires transparency.
    fn restore_opaque_after_mask(&mut self) {
        if std::mem::take(&mut self.mask_made_transparent) {
            self.update_window_opacity();
        }
    }

    /// Restores opaque `windowBackgroundColor` styling when no vibrancy view, backdrop view,
    /// `LAYERED` flag, or active mask requires transparency.
    fn update_window_opacity(&mut self) {
        if self.vibrancy_material.is_some()
            || self.vibrancy_view.is_some()
            || self.backdrop_view.is_some()
            || self.mask_made_transparent
            || self.flags.contains(WindowFlags::LAYERED)
        {
            return;
        }
        let window = self.ns_window;
        // SAFETY: `windowBackgroundColor` is a no-argument class method of `NSColor` returning an
        // object (a nil class from `unwrap_or` is a no-op).
        let color = unsafe {
            ObjcMsg::send_class_0(
                Class::get("NSColor").unwrap_or(Class::NIL),
                Sel::register("windowBackgroundColor"),
            )
        };
        // SAFETY: `window` is `self.ns_window`, live from `new` to `Drop`; `setOpaque:` takes one
        // BOOL and `setBackgroundColor:` one NSColor, matching `send_bool_logged` / `send_id_logged`.
        unsafe {
            ObjcMsg::send_bool_logged(window, Sel::register("setOpaque:"), true);
            ObjcMsg::send_id_logged(window, Sel::register("setBackgroundColor:"), color);
        }
    }

    /// Moves and resizes the window to `pos` and `pixmap`'s logical dimensions in one frame
    /// update before `present_region` commits new surface contents.
    fn move_to_target(&mut self, pos: Point, pixmap: &Pixmap) {
        let target = Rect::new(
            pos.x,
            pos.y,
            pixmap.logical_width().round() as i32,
            pixmap.logical_height().round() as i32,
        );
        if target == self.geometry() {
            return;
        }
        self.geometry = target;
        let frame = native_frame_rect(self.ns_window, target);
        // SAFETY: `self.ns_window` is live from `new` to `Drop`; `setFrame:display:` takes (NSRect,
        // BOOL), matching `send_rect_display`.
        unsafe {
            ObjcMsg::send_rect_display(
                self.ns_window,
                Sel::register("setFrame:display:"),
                frame,
                false,
            )
        };
    }
}

impl PlatformWindow for CocoaNativeWindow {
    fn show(&self) {
        // Tooltips and click-through overlays order front without stealing key focus.
        let order = if self.flags.contains(WindowFlags::TOOLTIP)
            || self.flags.contains(WindowFlags::CLICK_THROUGH)
        {
            "orderFront:"
        } else {
            "makeKeyAndOrderFront:"
        };
        // SAFETY: `self.ns_window` is live from `new` to `Drop`; `orderFront:` /
        // `makeKeyAndOrderFront:` each take one sender object (nil here), matching `send_id_logged`.
        unsafe { ObjcMsg::send_id_logged(self.ns_window, Sel::register(order), Id::NIL) };
        self.visible.store(true, Ordering::Release);
    }

    fn is_active(&self) -> bool {
        // SAFETY: `self.ns_window` is live from `new` to `Drop`; `isKeyWindow` takes no arguments
        // and returns BOOL, matching `send_bool_return`.
        unsafe { ObjcMsg::send_bool_return(self.ns_window, Sel::register("isKeyWindow")) }
    }

    fn raise(&self) {
        // Bring a visible window to the front of its window level without activating or taking
        // key focus. Skip hidden windows because `-[NSWindow orderFront:]` would show them.
        if !self.is_visible() {
            return;
        }
        // SAFETY: `self.ns_window` is live from `new` to `Drop`; `isVisible` takes no arguments
        // and returns BOOL, matching `send_bool_return`.
        if !unsafe { ObjcMsg::send_bool_return(self.ns_window, Sel::register("isVisible")) } {
            return;
        }
        // SAFETY: `self.ns_window` is live from `new` to `Drop`; `orderFront:` takes one sender
        // object (the window itself), matching `send_id_logged`.
        unsafe {
            ObjcMsg::send_id_logged(self.ns_window, Sel::register("orderFront:"), self.ns_window)
        };
    }

    /// Orders this window directly below `sibling` using `-[NSWindow orderWindow:NSWindowBelow
    /// relativeTo:[sibling windowNumber]]` without making it key.
    ///
    /// Returns `false` if `sibling` is not a live `CocoaNativeWindow`, either window is hidden,
    /// they belong to different `NSWindowLevel`s, or `sibling` has no valid window number.
    fn stack_under(&self, sibling: isize) -> bool {
        let sibling = Id(sibling as *mut std::ffi::c_void);
        if sibling.is_nil() || sibling == self.ns_window || !self.is_visible() {
            return false;
        }
        if !is_live_window(sibling.0 as usize) {
            return false;
        }
        // SAFETY: `self.ns_window` is live from `new` to `Drop` and `sibling` was just found in
        // `LIVE_WINDOWS`, so it is the live window of a `CocoaNativeWindow` of this thread.
        // `isVisible` takes no arguments and returns BOOL (`send_bool_return`), `level` and
        // `windowNumber` take none and return an NSInteger (`send_isize_return`).
        let (visible, same_level, number) = unsafe {
            let level = Sel::register("level");
            (
                ObjcMsg::send_bool_return(self.ns_window, Sel::register("isVisible"))
                    && ObjcMsg::send_bool_return(sibling, Sel::register("isVisible")),
                ObjcMsg::send_isize_return(self.ns_window, level)
                    == ObjcMsg::send_isize_return(sibling, level),
                ObjcMsg::send_isize_return(sibling, Sel::register("windowNumber")),
            )
        };
        // Window numbers are positive once the window has an underlying window device.
        if !visible || !same_level || number <= 0 {
            return false;
        }
        // SAFETY: `self.ns_window` is live from `new` to `Drop`; `orderWindow:relativeTo:` takes an
        // `NSWindowOrderingMode` and a window number, both NSInteger, matching
        // `send_int_int_logged`.
        unsafe {
            ObjcMsg::send_int_int_logged(
                self.ns_window,
                Sel::register("orderWindow:relativeTo:"),
                crate::objc_runtime::NS_WINDOW_BELOW,
                number,
            )
        };
        true
    }

    fn request_activate_window(&self) {
        // Tooltips, click-through overlays, and hidden windows never take activation.
        if self.flags.contains(WindowFlags::TOOLTIP)
            || self.flags.contains(WindowFlags::CLICK_THROUGH)
            || !self.is_visible()
        {
            return;
        }
        // `-[NSWindow isVisible]` is NO when miniaturized or hidden, even if `self.visible` is set.
        // SAFETY: `self.ns_window` is live from `new` to `Drop`; `isVisible` takes no arguments
        // and returns BOOL, matching `send_bool_return`.
        if !unsafe { ObjcMsg::send_bool_return(self.ns_window, Sel::register("isVisible")) } {
            return;
        }
        // SAFETY: `sharedApplication` is a no-argument class method of `NSApplication` returning
        // an object (a nil class from `unwrap_or` is a no-op).
        let nsapp = unsafe {
            ObjcMsg::send_class_0(
                Class::get("NSApplication").unwrap_or(Class::NIL),
                Sel::register("sharedApplication"),
            )
        };
        if !nsapp.is_nil() {
            // SAFETY: `activateIgnoringOtherApps:` takes one BOOL, matching `send_bool_logged`.
            unsafe {
                ObjcMsg::send_bool_logged(nsapp, Sel::register("activateIgnoringOtherApps:"), true)
            };
        }
        // Make the content view first responder and make the already-visible window key.
        // SAFETY: `self.ns_window` and `self.ns_view` are live from `new` to `Drop`;
        // `makeFirstResponder:` takes one responder and returns BOOL, ignored as in `new`.
        unsafe {
            ObjcMsg::send_id_logged(
                self.ns_window,
                Sel::register("makeFirstResponder:"),
                self.ns_view,
            )
        };
        // SAFETY: `self.ns_window` is live (see above); `makeKeyWindow` takes no arguments.
        unsafe { ObjcMsg::send_0_logged(self.ns_window, Sel::register("makeKeyWindow")) };
    }

    fn hide(&self) {
        // SAFETY: `self.ns_window` is live from `new` to `Drop`; `orderOut:` takes one sender
        // object (nil here), matching `send_id_logged`.
        unsafe { ObjcMsg::send_id_logged(self.ns_window, Sel::register("orderOut:"), Id::NIL) };
        self.visible.store(false, Ordering::Release);
    }

    fn geometry(&self) -> Rect {
        if !self.ns_window.is_nil() {
            return window_flipped_geometry(self.ns_window);
        }
        self.geometry
    }

    fn set_geometry(&mut self, rect: Rect) {
        self.geometry = rect;
        // Convert the requested top-left content rect into AppKit's bottom-left outer frame rect.
        let cg_rect = native_frame_rect(self.ns_window, rect);
        // SAFETY: `self.ns_window` is live from `new` to `Drop`; `setFrame:display:` takes
        // (NSRect, BOOL), matching `send_rect_display`.
        unsafe {
            ObjcMsg::send_rect_display(
                self.ns_window,
                Sel::register("setFrame:display:"),
                cg_rect,
                true,
            )
        };
        let _ = self
            .surface
            .resize(surface_dim(rect.width), surface_dim(rect.height));
    }

    fn set_stays_on_top(&mut self, enabled: bool) {
        // Update `WindowFlags::STAYS_ON_TOP` and recompute the `NSWindowLevel` from all flags.
        self.stays_on_top = enabled;
        self.flags.set(WindowFlags::STAYS_ON_TOP, enabled);
        // SAFETY: `self.ns_window` is live from `new` to `Drop`; `setLevel:` takes one NSInteger.
        unsafe {
            ObjcMsg::send_int(
                self.ns_window,
                Sel::register("setLevel:"),
                cocoa_window_level(self.flags),
            )
        };
    }

    fn set_click_through(&mut self, enabled: bool) {
        self.click_through = enabled;
        self.flags.set(WindowFlags::CLICK_THROUGH, enabled);
        // SAFETY: `self.ns_window` is live from `new` to `Drop`; `setIgnoresMouseEvents:` takes
        // one BOOL.
        unsafe {
            ObjcMsg::send_bool(
                self.ns_window,
                Sel::register("setIgnoresMouseEvents:"),
                enabled,
            )
        };
    }

    fn flags(&self) -> WindowFlags {
        self.flags
    }

    /// Updates `WindowFlags` and synchronizes AppKit window state: `NSWindowStyleMask` for frame
    /// flags, `NSWindowLevel` for stacking flags, `hidesOnDeactivate` for `WindowFlags::TOOL`
    /// (unless overridden via `set_hides_on_deactivate`), `ignoresMouseEvents` for
    /// `CLICK_THROUGH`, and transparency for `LAYERED`.
    fn set_window_flag(&mut self, flag: WindowFlags, on: bool) {
        let old = self.flags;
        self.flags.set(flag, on);
        let changed = old ^ self.flags;
        if changed.is_empty() {
            return;
        }
        if changed.intersects(
            WindowFlags::FRAMELESS | WindowFlags::TOOLTIP | WindowFlags::CUSTOM_FRAMELESS,
        ) {
            // SAFETY: `self.ns_window` is live from `new` to `Drop`; `setStyleMask:` takes one
            // NSUInteger, which `cocoa_style_mask` returns.
            unsafe {
                ObjcMsg::send_uint_logged(
                    self.ns_window,
                    Sel::register("setStyleMask:"),
                    cocoa_style_mask(self.flags),
                );
            };
        }
        if changed.intersects(WindowFlags::STAYS_ON_TOP | WindowFlags::TOOL | WindowFlags::TOOLTIP)
        {
            self.stays_on_top = self
                .flags
                .intersects(WindowFlags::STAYS_ON_TOP | WindowFlags::TOOLTIP);
            // SAFETY: `self.ns_window` is live from `new` to `Drop`; `setLevel:` takes one NSInteger.
            unsafe {
                ObjcMsg::send_int_logged(
                    self.ns_window,
                    Sel::register("setLevel:"),
                    cocoa_window_level(self.flags),
                )
            };
        }
        if changed.contains(WindowFlags::TOOL) && self.hides_on_deactivate_override.is_none() {
            // SAFETY: `self.ns_window` is live from `new` to `Drop`; `setHidesOnDeactivate:` takes
            // one BOOL.
            unsafe {
                ObjcMsg::send_bool_logged(
                    self.ns_window,
                    Sel::register("setHidesOnDeactivate:"),
                    self.flags.contains(WindowFlags::TOOL),
                )
            };
        }
        if changed.contains(WindowFlags::CLICK_THROUGH) {
            self.click_through = self.flags.contains(WindowFlags::CLICK_THROUGH);
            // SAFETY: `self.ns_window` is live from `new` to `Drop`; `setIgnoresMouseEvents:` takes
            // one BOOL.
            unsafe {
                ObjcMsg::send_bool_logged(
                    self.ns_window,
                    Sel::register("setIgnoresMouseEvents:"),
                    self.click_through,
                )
            };
        }
        if changed.contains(WindowFlags::LAYERED) {
            if self.flags.contains(WindowFlags::LAYERED) {
                Self::apply_window_transparent(self.ns_window);
            } else {
                self.update_window_opacity();
            }
        }
    }

    /// Assigns the cursor on the content `NSView` via its cursor rect and `cursorUpdate:`.
    fn set_cursor(&mut self, shape: CursorShape) {
        let cursor = CocoaCursor::native_cursor(shape);
        input::replace_cursor(self.ns_view, cursor);
    }

    /// Clears the content `NSView`'s cursor rect so AppKit falls back to the default arrow cursor
    /// (or the cursor of the view under the pointer).
    fn unset_cursor(&mut self) {
        input::replace_cursor(self.ns_view, Id::NIL);
    }

    /// AppKit provides no API to capture all application mouse events globally for one window,
    /// though pressed buttons receive implicit drag/release delivery. Explicit grab tracks state
    /// for visible windows and is reported by `has_mouse_grab`.
    fn set_mouse_grab_enabled(&mut self, grab: bool) -> bool {
        if grab && !self.is_visible() {
            return false;
        }
        input::with_slot(self.ns_view, |slot| slot.mouse_grab = grab).is_some() && grab
    }

    fn has_mouse_grab(&self) -> bool {
        input::with_slot(self.ns_view, |slot| {
            slot.mouse_grab || !slot.pressed.buttons().is_empty()
        })
        .unwrap_or(false)
    }

    fn set_target_pos(&mut self, pos: Option<Point>) {
        self.target_pos = pos;
    }

    fn set_mask(&mut self, region: &Region) {
        self.apply_mask(region);
    }

    /// Attaches this window as a child of `parent` via `-[NSWindow addChildWindow:ordered:]`
    /// (standard AppKit child-window attachment for popups and tool windows), or detaches it when
    /// `parent` is `None`.
    ///
    /// `parent` must be the `native_handle` of another live `CocoaNativeWindow`; self-parenting,
    /// cycles, and unknown handles are ignored. Any externally attached AppKit parent is left
    /// untouched.
    fn set_transient_parent(&mut self, parent: Option<isize>) {
        let me = self.ns_window;
        let wanted = parent
            .filter(|&handle| handle != 0 && handle != me.0 as isize)
            .map(|handle| Id(handle as *mut std::ffi::c_void))
            .unwrap_or(Id::NIL);
        if !wanted.is_nil() && !is_live_window(wanted.0 as usize) {
            eprintln!(
                "ferrokit: set_transient_parent: {:#x} is not a live CocoaNativeWindow; it is \
                 ignored",
                wanted.0 as usize
            );
            return;
        }
        // Walk ancestors bounded by `live_windows().len()` to prevent cycles before calling
        // `addChildWindow:ordered:`, which could otherwise raise an Objective-C exception.
        let live_count = live_windows().len();
        let mut ancestor = wanted;
        for _ in 0..live_count {
            if ancestor.is_nil() || !is_live_window(ancestor.0 as usize) {
                break;
            }
            if ancestor == me {
                eprintln!(
                    "ferrokit: set_transient_parent: {:#x} is a transient child of this window; \
                     it is ignored",
                    wanted.0 as usize
                );
                return;
            }
            // SAFETY: `ancestor` was just found in `LIVE_WINDOWS`, so it is the `ns_window` of a
            // live `CocoaNativeWindow` of this thread (windows leave the set before they are
            // released). `parentWindow` takes no arguments and returns an object.
            ancestor = unsafe { ObjcMsg::send_id_prop(ancestor, Sel::register("parentWindow")) };
        }
        // SAFETY: `me` is `self.ns_window`, live from `new` to `Drop`; `parentWindow` takes no
        // arguments and returns an object, which is only compared here.
        let current = unsafe { ObjcMsg::send_id_prop(me, Sel::register("parentWindow")) };
        if current == wanted {
            return;
        }
        if !current.is_nil() {
            if is_live_window(current.0 as usize) {
                // SAFETY: `current` was just found in `LIVE_WINDOWS`, so it is the live window
                // of a `CocoaNativeWindow` of this thread, and `me` is live;
                // `removeChildWindow:` takes one window.
                unsafe {
                    ObjcMsg::send_id_logged(current, Sel::register("removeChildWindow:"), me)
                };
            } else {
                // Not a ferrokit-managed window, so its lifetime is unknown and we do not message it.
                eprintln!(
                    "ferrokit: set_transient_parent: the current parent {:#x} is not a live \
                     CocoaNativeWindow; it is left alone",
                    current.0 as usize
                );
            }
        }
        // Re-check liveness because `removeChildWindow:` above may trigger AppKit callbacks.
        if !wanted.is_nil() && is_live_window(wanted.0 as usize) {
            // SAFETY: `wanted` was just found in `LIVE_WINDOWS`, so it is the live window of a
            // `CocoaNativeWindow` of this thread, and `me` is live.
            // `addChildWindow:ordered:` takes a window and an `NSWindowOrderingMode` (NSInteger).
            unsafe {
                ObjcMsg::send_id_int_logged(
                    wanted,
                    Sel::register("addChildWindow:ordered:"),
                    me,
                    NS_WINDOW_ABOVE,
                )
            };
        }
    }

    /// Returns the `native_handle` of the live `CocoaNativeWindow` parent, or `None` if detached
    /// or attached to a non-ferrokit window.
    fn transient_parent(&self) -> Option<isize> {
        // SAFETY: `ns_window` is created in `new` and released only in `Drop`, so it is live;
        // `parentWindow` takes no arguments and returns an object.
        let parent =
            unsafe { ObjcMsg::send_id_prop(self.ns_window, Sel::register("parentWindow")) };
        (!parent.is_nil() && is_live_window(parent.0 as usize)).then_some(parent.0 as isize)
    }

    /// Updates the IME candidate-window anchor (in flipped view coordinates) and notifies the
    /// `NSTextInputContext`.
    fn set_ime_focus(&mut self, pos: Point) {
        input::with_slot(self.ns_view, |slot| slot.ime_pos = Some(pos));
        // SAFETY: `ns_view` is live (created in `new`, released in `Drop`); `inputContext` takes
        // no arguments and returns an object that is nil unless the view conforms to
        // `NSTextInputClient` (`install_view_methods` declares it); a nil context makes the next
        // send a no-op, and a non-nil one belongs to the view.
        unsafe {
            let context = ObjcMsg::send_id_prop(self.ns_view, Sel::register("inputContext"));
            ObjcMsg::send_0_logged(context, Sel::register("invalidateCharacterCoordinates"));
        }
    }

    fn enable_drop_target(&mut self, enabled: bool) -> bool {
        input::set_drop_target_enabled(self.ns_view, enabled)
    }

    fn start_system_drag(&self) {
        let _ = self.start_system_move();
    }

    fn start_system_move(&self) -> bool {
        // Only initiate a system window drag when the primary (left) mouse button alone is pressed.
        let ns_event = Id(Class::get("NSEvent").unwrap_or(Class::NIL).0);
        // SAFETY: `ns_event` is the `NSEvent` class object (nil makes the send a no-op);
        // `pressedMouseButtons` is a class method with no arguments returning NSUInteger,
        // matching `send_usize_return`.
        if unsafe { ObjcMsg::send_usize_return(ns_event, Sel::register("pressedMouseButtons")) }
            != 1
        {
            return false;
        }
        // SAFETY: `sharedApplication` is a no-argument class method of `NSApplication` returning
        // an object (a nil class from `unwrap_or` is a no-op).
        let nsapp = unsafe {
            ObjcMsg::send_class_0(
                Class::get("NSApplication").unwrap_or(Class::NIL),
                Sel::register("sharedApplication"),
            )
        };
        if !nsapp.is_nil() {
            // SAFETY: `nsapp` was checked non-nil; `currentEvent` takes no arguments and returns an
            // object (nil is checked next).
            let current_event = unsafe { ObjcMsg::send_0(nsapp, Sel::register("currentEvent")) };
            if !current_event.is_nil() {
                // SAFETY: `self.ns_window` is live from `new` to `Drop` and `current_event` is the
                // non-nil event AppKit is currently dispatching; `performWindowDragWithEvent:`
                // takes one NSEvent.
                unsafe {
                    ObjcMsg::send_id(
                        self.ns_window,
                        Sel::register("performWindowDragWithEvent:"),
                        current_event,
                    )
                };
            }
        }
        true
    }

    /// AppKit does not expose an edge-based system resize API.
    fn start_system_resize(&self, _edges: crate::platform_window::WindowEdges) -> bool {
        false
    }

    fn set_opacity(&mut self, opacity: f32) {
        self.opacity = opacity.clamp(0.0, 1.0);
        // SAFETY: `self.ns_window` is live from `new` to `Drop`; `setAlphaValue:` takes one
        // CGFloat, which `send_length` passes (it is the one-`CGFloat` sender).
        unsafe {
            ObjcMsg::send_length(
                self.ns_window,
                Sel::register("setAlphaValue:"),
                self.opacity as CGFloat,
            )
        };
    }

    fn opacity(&self) -> f32 {
        self.opacity
    }

    fn set_minimum_size(&mut self, min_w: i32, min_h: i32) {
        // Apply minimum size to `NSWindow.contentMinSize` (content area, excluding title bar).
        self.size_limits.min = crate::size_limits::clamp_size_limit(min_w, min_h);
        // SAFETY: `self.ns_window` is live from `new` to `Drop`; `setContentMinSize:` takes one
        // NSSize, matching `send_size`.
        unsafe {
            ObjcMsg::send_size(
                self.ns_window,
                Sel::register("setContentMinSize:"),
                CGSize::new(
                    self.size_limits.min.0 as CGFloat,
                    self.size_limits.min.1 as CGFloat,
                ),
            )
        };
    }

    fn minimum_size(&self) -> (i32, i32) {
        self.size_limits.min
    }

    fn set_maximum_size(&mut self, max_w: i32, max_h: i32) {
        // Apply maximum size directly to `NSWindow.contentMaxSize` (including clamped unbounded axes).
        self.size_limits.max = crate::size_limits::clamp_size_limit(max_w, max_h);
        // SAFETY: `self.ns_window` is live from `new` to `Drop`; `setContentMaxSize:` takes one
        // NSSize, matching `send_size`.
        unsafe {
            ObjcMsg::send_size(
                self.ns_window,
                Sel::register("setContentMaxSize:"),
                CGSize::new(
                    self.size_limits.max.0 as CGFloat,
                    self.size_limits.max.1 as CGFloat,
                ),
            )
        };
    }

    fn maximum_size(&self) -> (i32, i32) {
        self.size_limits.max
    }

    fn present(&mut self, pixmap: &mut Pixmap, opacity: f32) -> Result<(), &'static str> {
        self.surface.present(pixmap, opacity)
    }

    fn present_dirty(
        &mut self,
        pixmap: &mut Pixmap,
        opacity: f32,
        dirty: Rect,
    ) -> Result<(), &'static str> {
        // Fall back to a full present (and surface resize) if the pixmap dimensions differ.
        if pixmap.physical_width() != self.surface.width()
            || pixmap.physical_height() != self.surface.height()
        {
            return self.surface.present(pixmap, opacity);
        }
        self.surface.present_dirty(pixmap, opacity, dirty)
    }

    fn present_region(&mut self, pixmap: &Pixmap, dirty: &Region) -> Result<(), &'static str> {
        if let Some(pos) = self.target_pos.take() {
            self.move_to_target(pos, pixmap);
        }
        self.surface.present_region(pixmap, dirty.rects())
    }

    fn set_event_handler(&mut self, handler: Box<dyn WindowSystemEventHandler>) {
        input::set_handler(self.ns_view, handler);
    }

    fn native_handle(&self) -> isize {
        self.ns_window.0 as isize
    }

    fn raw_window_handle(
        &self,
    ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        cocoa_raw_window_handle(self)
    }

    fn raw_display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        cocoa_raw_display_handle(self)
    }

    fn device_pixel_ratio(&self) -> f32 {
        if !self.ns_window.is_nil() {
            // SAFETY: `self.ns_window` is live and non-nil; `backingScaleFactor` takes no
            // arguments and returns a CGFloat (double), matching `send_f64_return`.
            let scale = unsafe {
                ObjcMsg::send_f64_return(self.ns_window, Sel::register("backingScaleFactor"))
            };
            if scale > 0.0 {
                return scale as f32;
            }
        }
        crate::platform().primary_screen().device_pixel_ratio()
    }

    fn set_backdrop(&mut self, backdrop: crate::backdrop::BackdropType, dark_mode: bool) -> bool {
        self.backdrop_state.request(backdrop, dark_mode);
        let had_backdrop_view = self.backdrop_view.is_some();
        // Apply the requested material even when suspended; suspension only toggles the effect
        // view state to inactive below without removing the view.
        let applied = crate::backdrop::set_cocoa_window_backdrop(
            self.ns_window,
            self.ns_view,
            backdrop,
            dark_mode,
            &mut self.backdrop_view,
        );
        if had_backdrop_view && self.backdrop_view.is_none() {
            self.update_window_opacity();
        }
        if let Some(view) = self.backdrop_view
            && self.backdrop_corner_radius > 0.0
        {
            Self::apply_effect_view_corner_radius(view, self.backdrop_corner_radius);
        }
        if self.backdrop_state.is_suspended() {
            self.set_backdrop_effect_active(false);
        }
        applied
    }

    fn set_backdrop_corner_radius(&mut self, radius: f32) {
        let radius = if radius.is_finite() {
            radius.max(0.0)
        } else {
            0.0
        };
        self.backdrop_corner_radius = radius;
        if let Some(view) = self.backdrop_view {
            Self::apply_effect_view_corner_radius(view, radius);
        }
        if let Some(view) = self.vibrancy_view {
            Self::apply_effect_view_corner_radius(view, radius);
        }
    }

    fn set_hides_on_deactivate(&mut self, hides: bool) {
        self.hides_on_deactivate_override = Some(hides);
        // SAFETY: `self.ns_window` is live from `new` to `Drop`; `setHidesOnDeactivate:` takes one
        // BOOL (`send_bool_logged`).
        unsafe {
            ObjcMsg::send_bool_logged(
                self.ns_window,
                Sel::register("setHidesOnDeactivate:"),
                hides,
            )
        };
    }

    fn supports_modal_event_loop(&self) -> bool {
        !self.ns_window.is_nil()
    }

    /// Suspends backdrop blur by switching `NSVisualEffectView` to inactive state (rendering a
    /// flat fill without removing the view), avoiding flicker during drags or resizes.
    fn suspend_backdrop(&mut self) -> bool {
        let changed = self.backdrop_state.suspend();
        changed && self.set_backdrop_effect_active(false)
    }

    fn resume_backdrop(&mut self) -> bool {
        let changed = self.backdrop_state.resume();
        changed && self.set_backdrop_effect_active(true)
    }

    fn poll_events(&mut self) -> usize {
        let events = std::mem::take(&mut *ferrokit_core::poison::lock_unpoisoned(
            &self.pending_events,
        ));
        let count = events.len();
        for event in events {
            self.dispatch_cocoa_event(event);
        }
        count
    }
}

#[cfg(target_os = "macos")]
fn cocoa_raw_window_handle(
    window: &CocoaNativeWindow,
) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
    let Some(ns_view) = std::ptr::NonNull::new(window.ns_view.0) else {
        return Err(raw_window_handle::HandleError::Unavailable);
    };
    let handle = raw_window_handle::AppKitWindowHandle::new(ns_view);
    // SAFETY: `window.ns_view` is non-null and stays live for the lifetime of `&window` (released
    // only in `CocoaNativeWindow::drop`).
    Ok(unsafe {
        raw_window_handle::WindowHandle::borrow_raw(raw_window_handle::RawWindowHandle::AppKit(
            handle,
        ))
    })
}

#[cfg(not(target_os = "macos"))]
fn cocoa_raw_window_handle(
    _window: &CocoaNativeWindow,
) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
    Err(raw_window_handle::HandleError::Unavailable)
}

#[cfg(target_os = "macos")]
fn cocoa_raw_display_handle(
    _window: &CocoaNativeWindow,
) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
    // SAFETY: AppKit display handles carry no borrowed pointer; `AppKitDisplayHandle` is valid for
    // `&window`.
    Ok(unsafe {
        raw_window_handle::DisplayHandle::borrow_raw(raw_window_handle::RawDisplayHandle::AppKit(
            raw_window_handle::AppKitDisplayHandle::new(),
        ))
    })
}

#[cfg(not(target_os = "macos"))]
fn cocoa_raw_display_handle(
    _window: &CocoaNativeWindow,
) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
    Err(raw_window_handle::HandleError::Unavailable)
}

impl raw_window_handle::HasWindowHandle for CocoaNativeWindow {
    fn window_handle(
        &self,
    ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        PlatformWindow::raw_window_handle(self)
    }
}

impl raw_window_handle::HasDisplayHandle for CocoaNativeWindow {
    fn display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        PlatformWindow::raw_display_handle(self)
    }
}

impl Drop for CocoaNativeWindow {
    /// Detaches parent/child window links, unregisters notification observers, tears down the
    /// input view, orders the `NSWindow` off screen, closes it, and releases the effect views,
    /// content view, and `NSWindow`.
    fn drop(&mut self) {
        let me = self.ns_window;
        // Remove from `LIVE_WINDOWS` first so no handle lookup can target this window during
        // teardown.
        live_windows().remove(&(me.0 as usize));

        // Detach from any live ferrokit parent window.
        // SAFETY: `me` is alive until the releases below; `parentWindow` takes no arguments and
        // returns an object, which is only compared and looked up here.
        let parent = unsafe { ObjcMsg::send_id_prop(me, Sel::register("parentWindow")) };
        if !parent.is_nil() && is_live_window(parent.0 as usize) {
            // SAFETY: `parent` was just found in `LIVE_WINDOWS`, so it is the live window of a
            // `CocoaNativeWindow` of this thread, and `me` is alive; `removeChildWindow:` takes
            // one window.
            unsafe { ObjcMsg::send_id_logged(parent, Sel::register("removeChildWindow:"), me) };
        }

        // Snapshot and detach any live ferrokit child windows before releasing `me`.
        // SAFETY: `me` is alive; `childWindows` takes no arguments and returns an NSArray of
        // windows or nil (a nil array makes `count` return 0), which is autoreleased and so
        // valid for this block, in which no pool is drained.
        // `count` returns an NSUInteger, and `objectAtIndex:` takes one NSUInteger, called only
        // for `index < count` so it does not raise. The items are only copied as handles.
        let children: Vec<usize> = unsafe {
            let array = ObjcMsg::send_id_prop(me, Sel::register("childWindows"));
            let count = ObjcMsg::send_usize_return(array, Sel::register("count"));
            (0..count)
                .map(|index| {
                    ObjcMsg::send_id_with_usize(array, Sel::register("objectAtIndex:"), index).0
                        as usize
                })
                .collect()
        };
        for handle in children {
            if !is_live_window(handle) {
                continue;
            }
            let child = Id(handle as *mut std::ffi::c_void);
            // SAFETY: `child` is the window of a live `CocoaNativeWindow` (checked just above;
            // windows leave the set before they are released) and `me` is still alive;
            // `parentWindow` takes no arguments and returns an object, `removeChildWindow:`
            // takes one window.
            unsafe {
                if ObjcMsg::send_id_prop(child, Sel::register("parentWindow")) == me {
                    ObjcMsg::send_id_logged(me, Sel::register("removeChildWindow:"), child);
                }
            }
        }

        let center_class = Class::get("NSNotificationCenter").unwrap_or(Class::NIL);
        // SAFETY: `defaultCenter` is a no-argument class method returning an object.
        let center = unsafe { ObjcMsg::send_class_0(center_class, Sel::register("defaultCenter")) };
        if !center.is_nil() {
            for observer in self.window_observers.drain(..) {
                // SAFETY: `center` is the shared NSNotificationCenter; `observer.id()` is the live
                // target registered in `new`; `removeObserver:` takes one object, matching `send_remove_observer_logged`.
                unsafe {
                    ObjcMsg::send_remove_observer_logged(
                        center,
                        Sel::register("removeObserver:"),
                        observer.id(),
                    );
                }
            }
        }

        // Tear down the view slot, tracking area, and cursor before ordering out / releasing.
        input::teardown_view(self.ns_view);

        // Keep `releasedWhenClosed` off so `close` does not double-release `ns_window`.
        // SAFETY: `self.ns_window` is still live (its only release is at the end of this
        // function); `setReleasedWhenClosed:` takes one BOOL.
        unsafe {
            ObjcMsg::send_bool(
                self.ns_window,
                Sel::register("setReleasedWhenClosed:"),
                false,
            )
        };
        // SAFETY: `self.ns_window` is still live; `orderOut:` takes one sender object (nil).
        unsafe { ObjcMsg::send_id(self.ns_window, Sel::register("orderOut:"), Id::NIL) };
        // SAFETY: `self.ns_window` is still live; `close` takes no arguments. With
        // `releasedWhenClosed` turned off above it does not release the window.
        unsafe { ObjcMsg::send_0(self.ns_window, Sel::register("close")) };

        for view in [self.vibrancy_view.take(), self.backdrop_view.take()]
            .into_iter()
            .flatten()
        {
            // SAFETY: `view` was taken out of the `Option` just above, so it is the +1 effect view
            // this window alone still owned and is released once; the superview's own retain keeps
            // it live until then; `release` takes no arguments.
            unsafe { ObjcMsg::send_0(view, Sel::register("release")) };
        }
        // `setContentView:` retained `ns_view`; the window releases that when it deallocates.
        // SAFETY: `self.ns_view` is the +1 view created in `new` and released only here; the
        // window's own retain from `setContentView:` is separate and dropped by the window.
        unsafe { ObjcMsg::send_0(self.ns_view, Sel::register("release")) };
        // SAFETY: `self.ns_window` is the +1 window created in `new` and released only here, after
        // `close` and with `releasedWhenClosed` off, so this is its one balancing release.
        unsafe { ObjcMsg::send_0(self.ns_window, Sel::register("release")) };
    }
}

/// Maps [`WindowFlags`] to an AppKit `NSWindowLevel`: `TOOLTIP` sits at screen-saver level,
/// `STAYS_ON_TOP` at modal-panel level, `TOOL` at floating level, and normal windows at standard
/// level.
pub fn cocoa_window_level(flags: WindowFlags) -> isize {
    if flags.contains(WindowFlags::TOOLTIP) {
        NS_SCREEN_SAVER_WINDOW_LEVEL
    } else if flags.contains(WindowFlags::STAYS_ON_TOP) {
        NS_MODAL_PANEL_WINDOW_LEVEL
    } else if flags.contains(WindowFlags::TOOL) {
        NS_FLOATING_WINDOW_LEVEL
    } else {
        NS_NORMAL_WINDOW_LEVEL
    }
}

/// Maps [`WindowFlags`] to an AppKit `NSWindowStyleMask`: frameless and tooltip windows are
/// borderless; titled windows include close, miniaturize, and resize controls; `CUSTOM_FRAMELESS`
/// adds `NSWindowStyleMaskResizable`.
pub fn cocoa_style_mask(flags: WindowFlags) -> NSUInteger {
    let mut style_mask =
        if flags.contains(WindowFlags::FRAMELESS) || flags.contains(WindowFlags::TOOLTIP) {
            NS_WINDOW_STYLE_MASK_BORDERLESS
        } else {
            NS_WINDOW_STYLE_MASK_TITLED
                | NS_WINDOW_STYLE_MASK_CLOSABLE
                | NS_WINDOW_STYLE_MASK_MINIATURIZABLE
                | NS_WINDOW_STYLE_MASK_RESIZABLE
        };
    if flags.contains(WindowFlags::CUSTOM_FRAMELESS) {
        style_mask |= NS_WINDOW_STYLE_MASK_RESIZABLE;
    }
    style_mask
}

#[inline]
pub fn cocoa_flip_point(pos: Point, reference_height: i32) -> Point {
    Point::new(pos.x, reference_height - pos.y)
}

#[inline]
pub fn cocoa_flip_rect(rect: Rect, reference_height: i32) -> Rect {
    Rect::new(
        rect.x,
        reference_height - (rect.y + rect.height),
        rect.width,
        rect.height,
    )
}

/// Height of the primary screen (`[NSScreen screens][0]`), used as the reference height for
/// top-left <-> Cocoa bottom-left coordinate conversions.
#[inline]
pub fn cocoa_primary_screen_height() -> i32 {
    crate::screen::CocoaScreen::primary_height()
}

#[inline]
pub fn cocoa_flip_global_point(pos: Point) -> Point {
    cocoa_flip_point(pos, cocoa_primary_screen_height())
}

#[inline]
pub fn cocoa_flip_global_rect(rect: Rect) -> Rect {
    cocoa_flip_rect(rect, cocoa_primary_screen_height())
}

#[inline]
pub fn qt_mac_flip_point(pos: Point, reference_height: i32) -> Point {
    cocoa_flip_point(pos, reference_height)
}

#[inline]
pub fn qt_mac_flip_rect(rect: Rect, reference_height: i32) -> Rect {
    cocoa_flip_rect(rect, reference_height)
}

/// Height of the primary screen (`[NSScreen screens][0]`).
#[inline]
pub fn qt_mac_primary_screen_height() -> i32 {
    cocoa_primary_screen_height()
}

/// Queries an `NSWindow`'s live content rect (excluding the title bar frame) and converts it from
/// Cocoa bottom-left desktop coordinates to top-left desktop coordinates.
pub fn window_flipped_geometry(window: Id) -> Rect {
    if !window.is_nil() {
        // SAFETY: `window` is live from `new` to `Drop`; `frame` takes no arguments
        // and returns NSRect in Cocoa bottom-left desktop coordinates.
        let frame = unsafe { ObjcMsg::send_rect_return(window, Sel::register("frame")) };
        // SAFETY: `window` is live (see above); `contentRectForFrameRect:` takes one NSRect and
        // returns an NSRect, matching `send_rect_arg_rect_return`.
        let rect = unsafe {
            ObjcMsg::send_rect_arg_rect_return(
                window,
                Sel::register("contentRectForFrameRect:"),
                frame,
            )
        };
        let primary_height = cocoa_primary_screen_height() as f64;
        let top_left_y = primary_height - rect.origin.y - rect.size.height;
        return Rect::new(
            rect.origin.x.round() as i32,
            top_left_y.round() as i32,
            rect.size.width.round() as i32,
            rect.size.height.round() as i32,
        );
    }
    Rect::new(0, 0, 0, 0)
}

/// Computes the `NSWindow` outer frame rect (including title bar) whose content rect corresponds to
/// top-left `rect`.
fn native_frame_rect(window: Id, rect: Rect) -> CGRect {
    // SAFETY: `window` is live (callers pass `self.ns_window`); `frameRectForContentRect:` takes
    // one NSRect and returns an NSRect, matching `send_rect_arg_rect_return`.
    unsafe {
        ObjcMsg::send_rect_arg_rect_return(
            window,
            Sel::register("frameRectForContentRect:"),
            native_rect(rect),
        )
    }
}

/// Converts a top-left global rect into the bottom-left `CGRect` expected by AppKit.
fn native_rect(rect: Rect) -> CGRect {
    let flipped = cocoa_flip_global_rect(rect);
    CGRect::new(
        flipped.x as f64,
        flipped.y as f64,
        flipped.width as f64,
        flipped.height as f64,
    )
}

#[inline]
pub fn qt_mac_flip_global_point(pos: Point) -> Point {
    cocoa_flip_global_point(pos)
}

#[inline]
pub fn qt_mac_flip_global_rect(rect: Rect) -> Rect {
    cocoa_flip_global_rect(rect)
}
