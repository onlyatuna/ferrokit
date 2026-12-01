// SPDX-License-Identifier: MIT OR Apache-2.0
//! Native input and event delivery for [`CocoaNativeWindow`](crate::window::macos::CocoaNativeWindow).
//!
//! AppKit dispatches `NSEvent` and delegate callbacks to the window's content `NSView`
//! (see `objc_runtime::appkit`). Because the Rust window struct is boxed behind
//! `PlatformWindow`, may be moved, or may be borrowed during an AppKit callback, each
//! registered view stores its input state and [`WindowSystemEventHandler`] inside a
//! thread-local [`ViewSlot`] table keyed by the view's pointer address. Re-entrant callbacks
//! that fire while a handler is actively executing are queued in FIFO order and drained
//! immediately after the active handler returns.
//!
//! [`handle_ns_event`] translates an `NSEvent` into a [`CocoaNativeEvent`] using logical
//! view coordinates (y-downward) and normalized key/modifier bitfields, and [`dispatch`]
//! converts that into a [`WindowSystemEvent`] for the registered handler. Every Objective-C
//! message goes through [`ObjcMsg`] so tests on non-macOS hosts can exercise the same code
//! against `MockObjcRuntime`.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};

use ferrokit_core::object::ThreadContext;
use ferrokit_gui::geometry::primitives::{Point, Rect, Size};

use crate::objc_runtime::appkit::{self, NS_NOT_FOUND, NSRange};
use crate::objc_runtime::{CGFloat, CGPoint, CGRect, Id, NSUInteger, ObjcMsg, Sel};
use crate::window::macos::{CocoaNativeEvent, cocoa_primary_screen_height};
use crate::window_system_interface::{
    KeyboardModifiers, MouseButton, PressedButtons, WheelDelta, WindowSystemEvent,
    WindowSystemEventHandler,
};

pub const NS_EVENT_MODIFIER_FLAG_CAPS_LOCK: usize = 1 << 16;
pub const NS_EVENT_MODIFIER_FLAG_SHIFT: usize = 1 << 17;
pub const NS_EVENT_MODIFIER_FLAG_CONTROL: usize = 1 << 18;
pub const NS_EVENT_MODIFIER_FLAG_OPTION: usize = 1 << 19;
pub const NS_EVENT_MODIFIER_FLAG_COMMAND: usize = 1 << 20;

/// Device-dependent modifier flag masks from `<IOKit/hidsystem/IOLLEvent.h>`,
/// distinguishing left and right modifier keys in `NSEvent.modifierFlags`.
pub const NX_DEVICELCTLKEYMASK: usize = 0x0000_0001;
pub const NX_DEVICELSHIFTKEYMASK: usize = 0x0000_0002;
pub const NX_DEVICERSHIFTKEYMASK: usize = 0x0000_0004;
pub const NX_DEVICELCMDKEYMASK: usize = 0x0000_0008;
pub const NX_DEVICERCMDKEYMASK: usize = 0x0000_0010;
pub const NX_DEVICELALTKEYMASK: usize = 0x0000_0020;
pub const NX_DEVICERALTKEYMASK: usize = 0x0000_0040;
pub const NX_DEVICERCTLKEYMASK: usize = 0x0000_2000;
/// Bitmask of all side-specific device-dependent modifier bits; when zero, the event
/// carries no side-specific modifier state.
pub const NX_ALL_DEVICE_MODIFIER_MASKS: usize = NX_DEVICELCTLKEYMASK
    | NX_DEVICELSHIFTKEYMASK
    | NX_DEVICERSHIFTKEYMASK
    | NX_DEVICELCMDKEYMASK
    | NX_DEVICERCMDKEYMASK
    | NX_DEVICELALTKEYMASK
    | NX_DEVICERALTKEYMASK
    | NX_DEVICERCTLKEYMASK;

const MODIFIER_SHIFT: u32 = 0x0200_0000;
const MODIFIER_CONTROL: u32 = 0x0400_0000;
const MODIFIER_ALT: u32 = 0x0800_0000;
const MODIFIER_META: u32 = 0x1000_0000;

/// `NSTrackingMouseEnteredAndExited | NSTrackingMouseMoved | NSTrackingCursorUpdate |
/// NSTrackingActiveAlways | NSTrackingInVisibleRect`.
const TRACKING_AREA_OPTIONS: NSUInteger = 0x01 | 0x02 | 0x04 | 0x80 | 0x200;

/// Identifies which `NSResponder` method delivered an `NSEvent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NsEventKind {
    MouseDown,
    MouseUp,
    MouseDragged,
    RightMouseDown,
    RightMouseUp,
    RightMouseDragged,
    OtherMouseDown,
    OtherMouseUp,
    OtherMouseDragged,
    MouseMoved,
    MouseEntered,
    MouseExited,
    ScrollWheel,
    KeyDown,
    KeyUp,
    FlagsChanged,
}

/// Converts `NSEvent.modifierFlags` into [`KeyboardModifiers`] raw bits.
/// On macOS, Command maps to the primary shortcut modifier (`MODIFIER_CONTROL`) and
/// Control maps to `MODIFIER_META`.
pub fn qt_modifiers_from_ns_flags(flags: usize) -> u32 {
    let mut modifiers = 0;
    if flags & NS_EVENT_MODIFIER_FLAG_SHIFT != 0 {
        modifiers |= MODIFIER_SHIFT;
    }
    if flags & NS_EVENT_MODIFIER_FLAG_COMMAND != 0 {
        modifiers |= MODIFIER_CONTROL;
    }
    if flags & NS_EVENT_MODIFIER_FLAG_OPTION != 0 {
        modifiers |= MODIFIER_ALT;
    }
    if flags & NS_EVENT_MODIFIER_FLAG_CONTROL != 0 {
        modifiers |= MODIFIER_META;
    }
    modifiers
}

// ---------------------------------------------------------------------------
// Virtual keys and character mapping
// ---------------------------------------------------------------------------

/// Platform-independent key codes matching `KeyboardModifiers` / `WindowSystemEvent` conventions.
mod key_code {
    pub const ESCAPE: u32 = 0x0100_0000;
    pub const TAB: u32 = 0x0100_0001;
    pub const BACKTAB: u32 = 0x0100_0002;
    pub const BACKSPACE: u32 = 0x0100_0003;
    pub const RETURN: u32 = 0x0100_0004;
    pub const ENTER: u32 = 0x0100_0005;
    pub const INSERT: u32 = 0x0100_0006;
    pub const DELETE: u32 = 0x0100_0007;
    pub const PAUSE: u32 = 0x0100_0008;
    pub const PRINT: u32 = 0x0100_0009;
    pub const CLEAR: u32 = 0x0100_000b;
    pub const HOME: u32 = 0x0100_0010;
    pub const END: u32 = 0x0100_0011;
    pub const LEFT: u32 = 0x0100_0012;
    pub const UP: u32 = 0x0100_0013;
    pub const RIGHT: u32 = 0x0100_0014;
    pub const DOWN: u32 = 0x0100_0015;
    pub const PAGE_UP: u32 = 0x0100_0016;
    pub const PAGE_DOWN: u32 = 0x0100_0017;
    pub const SHIFT: u32 = 0x0100_0020;
    pub const CONTROL: u32 = 0x0100_0021;
    pub const META: u32 = 0x0100_0022;
    pub const ALT: u32 = 0x0100_0023;
    pub const CAPS_LOCK: u32 = 0x0100_0024;
    pub const SCROLL_LOCK: u32 = 0x0100_0026;
    pub const F1: u32 = 0x0100_0030;
    pub const MENU: u32 = 0x0100_0055;
    pub const HELP: u32 = 0x0100_0058;
    pub const UNKNOWN: u32 = 0x01ff_ffff;
}

/// Maps Carbon/HIToolbox `kVK_*` virtual key codes for non-printable/special keys
/// independent of keyboard layout. When `shift` is true, Tab maps to Backtab.
pub fn special_qt_key(vk_code: u16, shift: bool) -> Option<u32> {
    // kVK_F1..kVK_F20 in sequential order.
    const FUNCTION_KEYS: [u16; 20] = [
        0x7A, 0x78, 0x63, 0x76, 0x60, 0x61, 0x62, 0x64, 0x65, 0x6D, 0x67, 0x6F, 0x69, 0x6B, 0x71,
        0x6A, 0x40, 0x4F, 0x50, 0x5A,
    ];
    if let Some(index) = FUNCTION_KEYS.iter().position(|&code| code == vk_code) {
        return Some(key_code::F1 + index as u32);
    }
    Some(match vk_code {
        0x24 => key_code::RETURN,
        0x4C => key_code::ENTER,
        0x30 if shift => key_code::BACKTAB,
        0x30 => key_code::TAB,
        0x33 => key_code::BACKSPACE,
        0x75 => key_code::DELETE,
        0x35 => key_code::ESCAPE,
        0x72 => key_code::HELP,
        0x73 => key_code::HOME,
        0x77 => key_code::END,
        0x74 => key_code::PAGE_UP,
        0x79 => key_code::PAGE_DOWN,
        0x7B => key_code::LEFT,
        0x7C => key_code::RIGHT,
        0x7D => key_code::DOWN,
        0x7E => key_code::UP,
        0x47 => key_code::CLEAR,
        0x6E => key_code::MENU,
        // Command maps to CONTROL and Control maps to META on macOS.
        0x36 | 0x37 => key_code::CONTROL,
        0x3B | 0x3E => key_code::META,
        0x3A | 0x3D => key_code::ALT,
        0x38 | 0x3C => key_code::SHIFT,
        0x39 => key_code::CAPS_LOCK,
        _ => return None,
    })
}

/// Maps AppKit Private Use Area function-key scalars (`U+F700..=U+F8FF`, such as
/// `NSUpArrowFunctionKey`) from `charactersIgnoringModifiers`.
fn function_char_key(c: char) -> Option<u32> {
    Some(match c as u32 {
        0xF700 => key_code::UP,
        0xF701 => key_code::DOWN,
        0xF702 => key_code::LEFT,
        0xF703 => key_code::RIGHT,
        n @ 0xF704..=0xF726 => key_code::F1 + (n - 0xF704),
        0xF727 => key_code::INSERT,
        0xF728 => key_code::DELETE,
        0xF729 => key_code::HOME,
        0xF72B => key_code::END,
        0xF72C => key_code::PAGE_UP,
        0xF72D => key_code::PAGE_DOWN,
        0xF72E => key_code::PRINT,
        0xF72F => key_code::SCROLL_LOCK,
        0xF730 => key_code::PAUSE,
        0xF735 => key_code::MENU,
        0xF746 => key_code::HELP,
        _ => return None,
    })
}

/// Resolves the normalized key code for a key event from its `kVK_*` code,
/// `charactersIgnoringModifiers`, and shift state. Printable keys use the upper-cased
/// first scalar of `charactersIgnoringModifiers` so shortcuts follow the active layout.
pub fn qt_key_for_event(
    vk_code: u16,
    characters_ignoring_modifiers: Option<&str>,
    shift: bool,
) -> u32 {
    if let Some(key) = special_qt_key(vk_code, shift) {
        return key;
    }
    let Some(c) = characters_ignoring_modifiers.and_then(|s| s.chars().next()) else {
        return key_code::UNKNOWN;
    };
    if let Some(key) = function_char_key(c) {
        return key;
    }
    if ('\u{F700}'..='\u{F8FF}').contains(&c) || c.is_control() {
        return key_code::UNKNOWN;
    }
    let mut upper = c.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(u), None) => u as u32,
        _ => c as u32,
    }
}

/// Returns `(normalized_key, device_independent_flag, side_specific_mask)` for a
/// modifier `kVK_*` code, or `None` if `vk_code` is not a modifier key.
pub fn modifier_key(vk_code: u16) -> Option<(u32, usize, usize)> {
    Some(match vk_code {
        0x37 => (
            key_code::CONTROL,
            NS_EVENT_MODIFIER_FLAG_COMMAND,
            NX_DEVICELCMDKEYMASK,
        ),
        0x36 => (
            key_code::CONTROL,
            NS_EVENT_MODIFIER_FLAG_COMMAND,
            NX_DEVICERCMDKEYMASK,
        ),
        0x3B => (
            key_code::META,
            NS_EVENT_MODIFIER_FLAG_CONTROL,
            NX_DEVICELCTLKEYMASK,
        ),
        0x3E => (
            key_code::META,
            NS_EVENT_MODIFIER_FLAG_CONTROL,
            NX_DEVICERCTLKEYMASK,
        ),
        0x3A => (
            key_code::ALT,
            NS_EVENT_MODIFIER_FLAG_OPTION,
            NX_DEVICELALTKEYMASK,
        ),
        0x3D => (
            key_code::ALT,
            NS_EVENT_MODIFIER_FLAG_OPTION,
            NX_DEVICERALTKEYMASK,
        ),
        0x38 => (
            key_code::SHIFT,
            NS_EVENT_MODIFIER_FLAG_SHIFT,
            NX_DEVICELSHIFTKEYMASK,
        ),
        0x3C => (
            key_code::SHIFT,
            NS_EVENT_MODIFIER_FLAG_SHIFT,
            NX_DEVICERSHIFTKEYMASK,
        ),
        0x39 => (key_code::CAPS_LOCK, NS_EVENT_MODIFIER_FLAG_CAPS_LOCK, 0),
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Per-view state and event delivery
// ---------------------------------------------------------------------------

/// Per-view state stored in the thread-local registry for AppKit callbacks.
pub(crate) struct ViewSlot {
    handler: Option<Box<dyn WindowSystemEventHandler>>,
    /// True while a handler is popped from this slot and actively executing.
    delivering: bool,
    queued: VecDeque<WindowSystemEvent>,
    /// Currently held mouse buttons, reported on subsequent move events.
    pub(crate) pressed: PressedButtons,
    /// True when a Control+left-click was translated to a right button press so its
    /// matching release is also emitted as a right button release.
    ctrl_click_as_right: bool,
    /// Uncommitted `NSTextInputClient` marked text.
    marked_text: Option<String>,
    /// Cleared when `interpretKeyEvents:` consumes the active key press.
    send_key_event: bool,
    /// Virtual key codes whose `keyDown:` was consumed by IME and whose `keyUp:` must be suppressed.
    suppressed_keys: Vec<u16>,
    /// Caret position for the IME candidate window, in view coordinates.
    pub(crate) ime_pos: Option<Point>,
    /// Retained `NSCursor` for this view, or nil for the default cursor.
    pub(crate) cursor: Id,
    /// Whether `set_mouse_grab_enabled(true)` is active.
    pub(crate) mouse_grab: bool,
    /// Owning `NSWindow`, valid for the lifetime of this slot.
    pub(crate) ns_window: Id,
    /// Retained `NSTrackingArea` installed on the view, or nil before the first update.
    tracking_area: Id,
    /// Last reported window geometry in flipped top-left screen coordinates.
    pub(crate) last_geometry: Option<Rect>,
    /// Whether `enable_drop_target(true)` is active on this view.
    pub(crate) drop_target_enabled: bool,
    /// Whether the active drag session carries at least one supported pasteboard format.
    drag_accepts: bool,
}

thread_local! {
    static VIEWS: RefCell<HashMap<usize, ViewSlot>> = RefCell::new(HashMap::new());
}

/// Registers `view` (content view of `window`) in the thread-local callback table.
pub(crate) fn register_view(view: Id, window: Id) {
    let slot = ViewSlot {
        handler: None,
        delivering: false,
        queued: VecDeque::new(),
        pressed: PressedButtons::default(),
        ctrl_click_as_right: false,
        marked_text: None,
        send_key_event: true,
        suppressed_keys: Vec::new(),
        ime_pos: None,
        cursor: Id::NIL,
        mouse_grab: false,
        ns_window: window,
        tracking_area: Id::NIL,
        last_geometry: (!window.is_nil())
            .then(|| crate::window::macos::window_flipped_geometry(window)),
        drop_target_enabled: false,
        drag_accepts: false,
    };
    let _ = VIEWS.try_with(|views| views.borrow_mut().insert(view.0 as usize, slot));
}

/// Removes `view` from the registry and releases its owned tracking area and cursor.
pub(crate) fn teardown_view(view: Id) {
    let slot = VIEWS
        .try_with(|views| views.borrow_mut().remove(&(view.0 as usize)))
        .ok()
        .flatten();
    let Some(slot) = slot else {
        return;
    };
    if !slot.tracking_area.is_nil() {
        // SAFETY: `view` is live: the only caller is `CocoaNativeWindow::drop`, which calls this
        // before it releases the view. The area was added to this very view by
        // `update_tracking_area` and the slot owns one reference of it, which the `release`
        // here balances once (the slot was removed from the table above, so no second release
        // can happen). `removeTrackingArea:` takes one NSTrackingArea.
        unsafe {
            ObjcMsg::send_id_logged(
                view,
                Sel::register("removeTrackingArea:"),
                slot.tracking_area,
            );
            appkit::release(slot.tracking_area);
        }
    }
    // SAFETY: `slot.cursor` is nil (a no-op) or the cursor `replace_cursor` retained for this
    // slot; the slot was removed from the table above, so this is the one release of that +1.
    unsafe { appkit::release(slot.cursor) };
    drop(slot);
}

/// Mutates the [`ViewSlot`] for `view` if registered. `f` must not send Objective-C messages
/// that could re-enter the slot table.
pub(crate) fn with_slot<R>(view: Id, f: impl FnOnce(&mut ViewSlot) -> R) -> Option<R> {
    VIEWS
        .try_with(|views| views.borrow_mut().get_mut(&(view.0 as usize)).map(f))
        .ok()
        .flatten()
}

/// Installs `handler` for `view`, dropping any previously installed handler.
pub(crate) fn set_handler(view: Id, handler: Box<dyn WindowSystemEventHandler>) {
    let previous = with_slot(view, |slot| slot.handler.replace(handler)).flatten();
    drop(previous);
}

/// Returns `true` if `view` has an active or currently executing event handler.
pub(crate) fn has_handler(view: Id) -> bool {
    with_slot(view, |slot| slot.handler.is_some() || slot.delivering).unwrap_or(false)
}

/// RAII guard restoring the popped handler back into its [`ViewSlot`] on drop.
struct Delivery {
    key: usize,
    handler: Option<Box<dyn WindowSystemEventHandler>>,
}

impl Drop for Delivery {
    fn drop(&mut self) {
        let Some(handler) = self.handler.take() else {
            return;
        };
        let key = self.key;
        let leftover = VIEWS
            .try_with(|views| match views.borrow_mut().get_mut(&key) {
                Some(slot) => {
                    slot.delivering = false;
                    if slot.handler.is_none() {
                        slot.handler = Some(handler);
                        None
                    } else {
                        Some(handler)
                    }
                }
                None => Some(handler),
            })
            .unwrap_or(None);
        drop(leftover);
    }
}

/// Translates `event` and delivers it to `view`'s handler, returning `false` if no slot or
/// handler is registered. `origin` is the view's top-left corner in flipped screen coordinates.
pub(crate) fn dispatch(view: Id, event: CocoaNativeEvent, origin: Point) -> bool {
    dispatch_with(view, |slot| translate(slot, event, origin))
}

fn dispatch_window_event(view: Id, event: WindowSystemEvent) -> bool {
    dispatch_with(view, |_| event)
}

fn dispatch_with(view: Id, make: impl FnOnce(&mut ViewSlot) -> WindowSystemEvent) -> bool {
    enum Next {
        Ignore,
        Queued,
        Run(Box<dyn WindowSystemEventHandler>, WindowSystemEvent),
    }
    let key = view.0 as usize;
    let next = VIEWS
        .try_with(|views| {
            let mut views = views.borrow_mut();
            let Some(slot) = views.get_mut(&key) else {
                return Next::Ignore;
            };
            if slot.delivering {
                let event = make(slot);
                slot.queued.push_back(event);
                return Next::Queued;
            }
            let Some(handler) = slot.handler.take() else {
                return Next::Ignore;
            };
            slot.delivering = true;
            let event = make(slot);
            Next::Run(handler, event)
        })
        .unwrap_or(Next::Ignore);
    match next {
        Next::Ignore => false,
        Next::Queued => true,
        Next::Run(handler, first) => {
            let mut delivery = Delivery {
                key,
                handler: Some(handler),
            };
            if let Some(h) = delivery.handler.as_mut() {
                h.handle_window_event(first);
            }
            drain_queued_events(key, &mut delivery);
            true
        }
    }
}

fn drain_queued_events(key: usize, delivery: &mut Delivery) {
    while let Some(queued) = VIEWS
        .try_with(|views| {
            views
                .borrow_mut()
                .get_mut(&key)
                .and_then(|slot| slot.queued.pop_front())
        })
        .ok()
        .flatten()
    {
        if let Some(h) = delivery.handler.as_mut() {
            h.handle_window_event(queued);
        }
    }
}

fn mouse_button(button: u16) -> MouseButton {
    match button {
        0 => MouseButton::Left,
        1 => MouseButton::Right,
        2 => MouseButton::Middle,
        other => MouseButton::Other(other),
    }
}

/// Floors view coordinates toward negative infinity so drags past the top/left edge report -1.
fn local_point(x: f64, y: f64) -> Point {
    Point::new(x.floor() as i32, y.floor() as i32)
}

fn translate(slot: &mut ViewSlot, event: CocoaNativeEvent, origin: Point) -> WindowSystemEvent {
    let global = |local: Point| Point::new(origin.x + local.x, origin.y + local.y);
    match event {
        CocoaNativeEvent::MouseDown {
            x,
            y,
            button,
            modifiers,
        } => {
            let pos = local_point(x, y);
            let button = mouse_button(button);
            slot.pressed.press(button);
            WindowSystemEvent::MousePress {
                pos,
                global_pos: global(pos),
                button,
                modifiers: KeyboardModifiers::from_bits(modifiers),
                timestamp: crate::window_system_interface::event_time_ms(),
            }
        }
        CocoaNativeEvent::MouseUp {
            x,
            y,
            button,
            modifiers,
        } => {
            let pos = local_point(x, y);
            let button = mouse_button(button);
            slot.pressed.release(button);
            WindowSystemEvent::MouseRelease {
                pos,
                global_pos: global(pos),
                button,
                modifiers: KeyboardModifiers::from_bits(modifiers),
            }
        }
        CocoaNativeEvent::MouseMoved { x, y, modifiers: _ }
        | CocoaNativeEvent::MouseEntered { x, y, modifiers: _ } => {
            let pos = local_point(x, y);
            WindowSystemEvent::MouseMove {
                pos,
                global_pos: global(pos),
                buttons: slot.pressed.buttons(),
            }
        }
        CocoaNativeEvent::MouseExited => WindowSystemEvent::MouseLeave,
        CocoaNativeEvent::ScrollWheel {
            x,
            y,
            delta_x,
            delta_y,
            modifiers,
        } => {
            let pos = local_point(x, y);
            WindowSystemEvent::Wheel {
                pos,
                global_pos: global(pos),
                delta: WheelDelta::new(delta_x as i32, delta_y as i32),
                modifiers: KeyboardModifiers::from_bits(modifiers),
            }
        }
        CocoaNativeEvent::KeyDown {
            key,
            modifiers,
            is_repeat,
        } => WindowSystemEvent::KeyPress {
            key,
            modifiers: KeyboardModifiers::from_bits(modifiers),
            is_repeat,
        },
        CocoaNativeEvent::KeyUp { key, modifiers } => WindowSystemEvent::KeyRelease {
            key,
            modifiers: KeyboardModifiers::from_bits(modifiers),
        },
        CocoaNativeEvent::TextInput {
            commit,
            preedit,
            cursor,
        } => WindowSystemEvent::InputMethod {
            commit_string: commit,
            preedit_string: preedit,
            cursor_position: cursor,
        },
        CocoaNativeEvent::WindowResized { width, height } => WindowSystemEvent::Resize {
            size: Size::new(width as i32, height as i32),
        },
        CocoaNativeEvent::WindowCloseRequested => WindowSystemEvent::CloseRequest,
        CocoaNativeEvent::WindowFocusIn => WindowSystemEvent::FocusIn,
        CocoaNativeEvent::WindowFocusOut => WindowSystemEvent::FocusOut,
        CocoaNativeEvent::WindowMoved { geometry } => {
            WindowSystemEvent::GeometryChange { geometry }
        }
        CocoaNativeEvent::WindowDpiChanged { dpi_x, dpi_y } => {
            WindowSystemEvent::DpiChanged { dpi_x, dpi_y }
        }
    }
}

/// Dispatches an `NSWindow` delegate notification to `view`'s handler.
pub fn dispatch_notification(view: Id, window: Id, name: &str) -> bool {
    ThreadContext::assert_main_thread("dispatch_notification");
    if !has_handler(view) {
        return false;
    }
    match name {
        "NSWindowDidBecomeKeyNotification" => {
            dispatch(view, CocoaNativeEvent::WindowFocusIn, Point::new(0, 0))
        }
        "NSWindowDidResignKeyNotification" => {
            dispatch(view, CocoaNativeEvent::WindowFocusOut, Point::new(0, 0))
        }
        "NSWindowDidResizeNotification" => {
            // AppKit uses a bottom-left screen origin, so a height change shifts the flipped
            // top-left y coordinate (`screen_h - y - h`) even when bottom-left y is unchanged.
            let (geometry, prev_geo) = take_geometry_change(view, window);
            let moved = prev_geo != Some(geometry)
                && dispatch(
                    view,
                    CocoaNativeEvent::WindowMoved { geometry },
                    Point::new(0, 0),
                );
            let size_changed =
                prev_geo.is_none_or(|p| p.width != geometry.width || p.height != geometry.height);
            let resized = size_changed
                && dispatch(
                    view,
                    CocoaNativeEvent::WindowResized {
                        width: geometry.width as f64,
                        height: geometry.height as f64,
                    },
                    Point::new(0, 0),
                );
            moved || resized
        }
        "NSWindowDidMoveNotification" => {
            let (geometry, prev_geo) = take_geometry_change(view, window);
            prev_geo != Some(geometry)
                && dispatch(
                    view,
                    CocoaNativeEvent::WindowMoved { geometry },
                    Point::new(0, 0),
                )
        }
        "NSWindowDidChangeScreenNotification" => {
            let (geometry, prev_geo) = take_geometry_change(view, window);
            let moved = prev_geo != Some(geometry)
                && dispatch(
                    view,
                    CocoaNativeEvent::WindowMoved { geometry },
                    Point::new(0, 0),
                );
            dispatch_dpi(view, window) || moved
        }
        "NSWindowDidChangeBackingPropertiesNotification" => dispatch_dpi(view, window),
        _ => false,
    }
}

fn take_geometry_change(view: Id, window: Id) -> (Rect, Option<Rect>) {
    let geometry = crate::window::macos::window_flipped_geometry(window);
    let prev_geo = with_slot(view, |slot| slot.last_geometry.replace(geometry)).flatten();
    (geometry, prev_geo)
}

fn dispatch_dpi(view: Id, window: Id) -> bool {
    // SAFETY: `window` is the NSWindow; `backingScaleFactor` returns CGFloat.
    let scale = unsafe { ObjcMsg::send_f64_return(window, Sel::register("backingScaleFactor")) };
    let scale = if scale > 0.0 {
        scale
    } else {
        crate::platform().primary_screen().device_pixel_ratio() as f64
    };
    let dpi = (scale * 96.0).round() as u32;
    dispatch(
        view,
        CocoaNativeEvent::WindowDpiChanged {
            dpi_x: dpi,
            dpi_y: dpi,
        },
        Point::new(0, 0),
    )
}

/// Handles `-[NSWindowDelegate windowShouldClose:]`. When a handler is installed, delivers
/// [`WindowSystemEvent::CloseRequest`] and returns `false` so AppKit defers closing to the
/// handler; without a handler, returns `true` so AppKit closes the window.
pub fn window_should_close(window: Id) -> bool {
    ThreadContext::assert_main_thread("window_should_close");
    // SAFETY: `window` is the live NSWindow AppKit is sending `windowShouldClose:` to (or a
    // test's window); `contentView` takes no arguments and returns an object.
    let view = unsafe { ObjcMsg::send_0(window, Sel::register("contentView")) };
    !dispatch(
        view,
        CocoaNativeEvent::WindowCloseRequested,
        Point::new(0, 0),
    )
}

// ---------------------------------------------------------------------------
// NSEvent -> CocoaNativeEvent
// ---------------------------------------------------------------------------

fn sel(name: &str) -> Sel {
    Sel::register(name)
}

/// Computes `(local_view_point, view_top_left_in_flipped_screen)` for `event`.
fn locate(view: Id, event: Id) -> Option<(CGPoint, Point)> {
    let window = with_slot(view, |slot| slot.ns_window)?;
    // SAFETY: `event` is the NSEvent AppKit passed to the view method on the main thread, live
    // for that call; `view` is its receiver, which `with_slot` just found registered, so the
    // owning `CocoaNativeWindow` has not been dropped; `window` is that window's `ns_window`,
    // live for the same reason. `locationInWindow` returns NSPoint, `convertPoint:fromView:`
    // and `convertPointToScreen:` take and return NSPoint, matching the `send_*point*` senders.
    unsafe {
        let in_window = ObjcMsg::send_point_return(event, sel("locationInWindow"));
        let local =
            ObjcMsg::send_convert_point(view, sel("convertPoint:fromView:"), in_window, Id::NIL);
        let screen =
            ObjcMsg::send_point_arg_return(window, sel("convertPointToScreen:"), in_window);
        let global_x = screen.x.floor() as i32;
        let global_y = (cocoa_primary_screen_height() as CGFloat - screen.y).floor() as i32;
        let local_int = local_point(local.x, local.y);
        Some((
            local,
            Point::new(global_x - local_int.x, global_y - local_int.y),
        ))
    }
}

fn button_number(event: Id) -> u16 {
    // SAFETY: `event` is a live mouse NSEvent (callers only pass the mouse kinds from
    // `handle_ns_event`), for which `buttonNumber` (NSInteger, no arguments) is defined per the
    // NSEvent documentation [inferred].
    let number = unsafe { ObjcMsg::send_isize_return(event, sel("buttonNumber")) };
    number.clamp(0, u16::MAX as isize) as u16
}

/// Translates an `NSEvent` received by `view` for `kind` and delivers it. Returns `true`
/// when a registered handler accepted the event.
///
/// # Safety
/// `event` is nil or a live `NSEvent` of the kind `kind` names: the event AppKit passed to the
/// platform NSView method `kind` stands for (`mouseDown:` for [`NsEventKind::MouseDown`], `keyDown:`
/// for [`NsEventKind::KeyDown`], ...), since each kind sends the selectors defined only for its
/// events. `view` needs no guarantee: it is only used once found in the table of live views.
/// The mock runtime of other targets never dereferences an `Id`, so there any value will do.
pub unsafe fn handle_ns_event(view: Id, kind: NsEventKind, event: Id) -> bool {
    ThreadContext::assert_main_thread("handle_ns_event");
    if with_slot(view, |_| ()).is_none() || event.is_nil() {
        return false;
    }
    // SAFETY: `event` is a non-nil live NSEvent (checked above; the rest is this function's
    // contract); `modifierFlags` is defined for every NSEvent and returns NSUInteger, matching
    // `send_nsuinteger_return`.
    let flags = unsafe { ObjcMsg::send_nsuinteger_return(event, sel("modifierFlags")) };
    let modifiers = qt_modifiers_from_ns_flags(flags);
    match kind {
        NsEventKind::MouseDown
        | NsEventKind::MouseUp
        | NsEventKind::RightMouseDown
        | NsEventKind::RightMouseUp
        | NsEventKind::OtherMouseDown
        | NsEventKind::OtherMouseUp => {
            let Some((local, origin)) = locate(view, event) else {
                return false;
            };
            let mut button = match kind {
                NsEventKind::MouseDown | NsEventKind::MouseUp => 0,
                NsEventKind::RightMouseDown | NsEventKind::RightMouseUp => 1,
                _ => button_number(event),
            };
            let pressed = matches!(
                kind,
                NsEventKind::MouseDown | NsEventKind::RightMouseDown | NsEventKind::OtherMouseDown
            );
            let control = flags & NS_EVENT_MODIFIER_FLAG_CONTROL != 0;
            let ctrl_as_right = with_slot(view, |slot| {
                if pressed {
                    slot.ctrl_click_as_right = button == 0 && control;
                    slot.ctrl_click_as_right
                } else {
                    std::mem::take(&mut slot.ctrl_click_as_right) && button == 0
                }
            })
            .unwrap_or(false);
            if ctrl_as_right {
                button = 1;
            }
            let native = if pressed {
                CocoaNativeEvent::MouseDown {
                    x: local.x,
                    y: local.y,
                    button,
                    modifiers,
                }
            } else {
                CocoaNativeEvent::MouseUp {
                    x: local.x,
                    y: local.y,
                    button,
                    modifiers,
                }
            };
            dispatch(view, native, origin)
        }
        NsEventKind::MouseDragged
        | NsEventKind::RightMouseDragged
        | NsEventKind::OtherMouseDragged
        | NsEventKind::MouseMoved
        | NsEventKind::MouseEntered => {
            let Some((local, origin)) = locate(view, event) else {
                return false;
            };
            let native = if kind == NsEventKind::MouseEntered {
                CocoaNativeEvent::MouseEntered {
                    x: local.x,
                    y: local.y,
                    modifiers,
                }
            } else {
                CocoaNativeEvent::MouseMoved {
                    x: local.x,
                    y: local.y,
                    modifiers,
                }
            };
            dispatch(view, native, origin)
        }
        NsEventKind::MouseExited => dispatch(view, CocoaNativeEvent::MouseExited, Point::new(0, 0)),
        NsEventKind::ScrollWheel => {
            let Some((local, origin)) = locate(view, event) else {
                return false;
            };
            let (delta_x, delta_y) = wheel_angle_delta(event);
            dispatch(
                view,
                CocoaNativeEvent::ScrollWheel {
                    x: local.x,
                    y: local.y,
                    delta_x,
                    delta_y,
                    modifiers,
                },
                origin,
            )
        }
        NsEventKind::KeyDown => handle_key_down(view, event, flags, modifiers),
        NsEventKind::KeyUp => {
            let (key, vk_code) = key_of_event(event, flags);
            let suppressed = with_slot(view, |slot| {
                let before = slot.suppressed_keys.len();
                slot.suppressed_keys.retain(|&code| code != vk_code);
                slot.suppressed_keys.len() != before
            })
            .unwrap_or(false);
            if suppressed {
                return true;
            }
            dispatch(
                view,
                CocoaNativeEvent::KeyUp { key, modifiers },
                Point::new(0, 0),
            )
        }
        NsEventKind::FlagsChanged => {
            // SAFETY: `event` is the live flagsChanged NSEvent; `keyCode` (unsigned short, no
            // arguments) is defined for key-type events, which include flagsChanged
            // [inferred: NSEvent documentation].
            let vk_code = unsafe { ObjcMsg::send_u16_return(event, sel("keyCode")) };
            let Some((key, flag, side_mask)) = modifier_key(vk_code) else {
                return false;
            };
            let is_pressed = if side_mask != 0 && (flags & NX_ALL_DEVICE_MODIFIER_MASKS) != 0 {
                flags & side_mask != 0
            } else {
                flags & flag != 0
            };
            let native = if is_pressed {
                CocoaNativeEvent::KeyDown {
                    key,
                    modifiers,
                    is_repeat: false,
                }
            } else {
                CocoaNativeEvent::KeyUp { key, modifiers }
            };
            dispatch(view, native, Point::new(0, 0))
        }
    }
}

/// Converts `NSEvent` scroll deltas into 1/8-degree units (120 per wheel notch).
fn wheel_angle_delta(event: Id) -> (f64, f64) {
    // SAFETY: `event` is the live scroll-wheel NSEvent `handle_ns_event` passed; the selectors
    // used (`hasPreciseScrollingDeltas` BOOL; `scrollingDeltaX/Y`, `deltaX/Y` CGFloat; none take
    // arguments) are defined for scroll-wheel events [inferred: NSEvent documentation], and each
    // matches the sender used for it.
    unsafe {
        if ObjcMsg::send_bool_prop(event, sel("hasPreciseScrollingDeltas")) {
            let pixels_to_degrees = 2.0;
            (
                ObjcMsg::send_cgfloat_return(event, sel("scrollingDeltaX")) * pixels_to_degrees,
                ObjcMsg::send_cgfloat_return(event, sel("scrollingDeltaY")) * pixels_to_degrees,
            )
        } else {
            let notch = |delta: CGFloat| ((delta * 10000.0) as i32).clamp(-120, 120) as f64;
            (
                notch(ObjcMsg::send_cgfloat_return(event, sel("deltaX"))),
                notch(ObjcMsg::send_cgfloat_return(event, sel("deltaY"))),
            )
        }
    }
}

fn key_of_event(event: Id, flags: usize) -> (u32, u16) {
    // SAFETY: `event` is the live keyDown/keyUp NSEvent from `handle_ns_event`; `keyCode`
    // (unsigned short) and `charactersIgnoringModifiers` (NSString or nil, copied by
    // `send_string_prop`) are defined for key events, and the latter raises for flagsChanged,
    // which is handled in its own arm and never reaches here [inferred: NSEvent documentation].
    let (vk_code, characters) = unsafe {
        (
            ObjcMsg::send_u16_return(event, sel("keyCode")),
            ObjcMsg::send_string_prop(event, sel("charactersIgnoringModifiers")),
        )
    };
    let shift = flags & NS_EVENT_MODIFIER_FLAG_SHIFT != 0;
    (
        qt_key_for_event(vk_code, characters.as_deref(), shift),
        vk_code,
    )
}

fn handle_key_down(view: Id, event: Id, flags: usize, modifiers: u32) -> bool {
    let (key, vk_code) = key_of_event(event, flags);
    // SAFETY: `event` is the live keyDown NSEvent; `isARepeat` (BOOL, no arguments) is defined
    // for keyDown/keyUp and raises for flagsChanged, which never reaches here [inferred:
    // NSEvent documentation].
    let is_repeat = unsafe { ObjcMsg::send_bool_prop(event, sel("isARepeat")) };
    let was_composing = has_marked_text(view);
    let chord = flags & (NS_EVENT_MODIFIER_FLAG_COMMAND | NS_EVENT_MODIFIER_FLAG_CONTROL) != 0;
    if !chord {
        with_slot(view, |slot| slot.send_key_event = true);
        // SAFETY: `view` is the live receiver of the keyDown being handled (found in the slot
        // table by `handle_ns_event`); `array_with_object` builds an autoreleased one-element
        // NSArray holding the live `event`, and `interpretKeyEvents:` takes exactly one NSArray
        // of NSEvents. AppKit calls back into this view's NSTextInputClient methods before it
        // returns, which is why no slot borrow is held across the call.
        unsafe {
            let events = appkit::array_with_object(event);
            ObjcMsg::send_id_logged(view, sel("interpretKeyEvents:"), events);
        }
    }
    let send = with_slot(view, |slot| slot.send_key_event).unwrap_or(false);
    if was_composing || !send {
        with_slot(view, |slot| {
            if !slot.suppressed_keys.contains(&vk_code) {
                slot.suppressed_keys.push(vk_code);
            }
        });
        return true;
    }
    with_slot(view, |slot| {
        slot.suppressed_keys.retain(|&code| code != vk_code)
    });
    dispatch(
        view,
        CocoaNativeEvent::KeyDown {
            key,
            modifiers,
            is_repeat,
        },
        Point::new(0, 0),
    )
}

// ---------------------------------------------------------------------------
// NSTextInputClient
// ---------------------------------------------------------------------------

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Handles `-[NSTextInputClient insertText:replacementRange:]`.
///
/// # Safety
/// `text` is nil or a live `NSString` or `NSAttributedString`, as AppKit passes to
/// `insertText:replacementRange:`. The mock runtime of other targets never dereferences an
/// `Id`, so there any value will do.
pub unsafe fn text_input_insert(view: Id, text: Id) {
    // SAFETY: `text` is nil or a live NSString or NSAttributedString (this function's contract);
    // `ns_text_to_string` accepts exactly that.
    if let Some(text) = unsafe { appkit::ns_text_to_string(text) } {
        text_input_insert_str(view, &text);
    }
}

/// Commits `text` from the input method, skipping plain single-character ASCII keystrokes
/// when not composing so they are delivered solely as `KeyPress`.
pub fn text_input_insert_str(view: Id, text: &str) {
    let was_composing = with_slot(view, |slot| slot.marked_text.take().is_some());
    let Some(was_composing) = was_composing else {
        return;
    };
    let mut chars = text.chars();
    let plain_key_text = matches!(
        (chars.next(), chars.next()),
        (Some(c), None) if c.is_ascii_graphic() || c == ' '
    );
    if !was_composing && plain_key_text {
        return;
    }
    with_slot(view, |slot| slot.send_key_event = false);
    dispatch(
        view,
        CocoaNativeEvent::TextInput {
            commit: text.to_string(),
            preedit: String::new(),
            cursor: 0,
        },
        Point::new(0, 0),
    );
}

/// Handles `-[NSTextInputClient setMarkedText:selectedRange:replacementRange:]`.
///
/// # Safety
/// `text` is nil or a live `NSString` or `NSAttributedString`, as AppKit passes to
/// `setMarkedText:selectedRange:replacementRange:`. The mock runtime of other targets never
/// dereferences an `Id`, so there any value will do.
pub unsafe fn text_input_set_marked(view: Id, text: Id, selected: NSRange) {
    // SAFETY: `text` is nil or a live NSString or NSAttributedString (this function's contract);
    // `ns_text_to_string` accepts exactly that.
    let text = unsafe { appkit::ns_text_to_string(text) }.unwrap_or_default();
    text_input_set_marked_str(view, &text, selected);
}

/// Updates the active composition string and UTF-16 caret offset.
pub fn text_input_set_marked_str(view: Id, text: &str, selected: NSRange) {
    let was_composing = with_slot(view, |slot| {
        slot.send_key_event = false;
        let was = slot.marked_text.is_some();
        slot.marked_text = (!text.is_empty()).then(|| text.to_string());
        was
    });
    let Some(was_composing) = was_composing else {
        return;
    };
    if text.is_empty() && !was_composing {
        return;
    }
    let length = utf16_len(text);
    let cursor = if selected.location == NS_NOT_FOUND {
        length
    } else {
        selected.location.min(length)
    };
    dispatch(
        view,
        CocoaNativeEvent::TextInput {
            commit: String::new(),
            preedit: text.to_string(),
            cursor: cursor as i32,
        },
        Point::new(0, 0),
    );
}

/// Handles `-[NSTextInputClient unmarkText]`, committing any active marked text.
pub fn text_input_unmark(view: Id) {
    let marked = with_slot(view, |slot| slot.marked_text.take()).flatten();
    if let Some(text) = marked {
        dispatch(
            view,
            CocoaNativeEvent::TextInput {
                commit: text,
                preedit: String::new(),
                cursor: 0,
            },
            Point::new(0, 0),
        );
    }
}

pub fn text_input_has_marked_text(view: Id) -> bool {
    has_marked_text(view)
}

fn has_marked_text(view: Id) -> bool {
    with_slot(view, |slot| slot.marked_text.is_some()).unwrap_or(false)
}

/// Handles `-[NSTextInputClient markedRange]`.
pub fn text_input_marked_range(view: Id) -> NSRange {
    with_slot(view, |slot| {
        slot.marked_text.as_ref().map(|text| NSRange {
            location: 0,
            length: utf16_len(text),
        })
    })
    .flatten()
    .unwrap_or(NSRange::NOT_FOUND)
}

/// Logical line height used for `firstRectForCharacterRange:actualRange:`.
pub const IME_LINE_HEIGHT: i32 = 20;

/// Handles `-[NSTextInputClient firstRectForCharacterRange:actualRange:]`, returning the
/// caret rectangle in bottom-left screen coordinates.
pub fn text_input_first_rect(view: Id) -> CGRect {
    let Some((window, pos)) = with_slot(view, |slot| {
        (slot.ns_window, slot.ime_pos.unwrap_or(Point::new(0, 0)))
    }) else {
        return CGRect::ZERO;
    };
    // SAFETY: `view` is the receiver of the NSTextInputClient call being handled, live for that
    // call, and `window` is its slot's window (kept alive by the owning `CocoaNativeWindow`);
    // `convertPoint:toView:` and `convertPointToScreen:` take and return NSPoint, matching the
    // senders used.
    let bottom = unsafe {
        let in_window = ObjcMsg::send_convert_point(
            view,
            sel("convertPoint:toView:"),
            CGPoint::new(pos.x as CGFloat, (pos.y + IME_LINE_HEIGHT) as CGFloat),
            Id::NIL,
        );
        ObjcMsg::send_point_arg_return(window, sel("convertPointToScreen:"), in_window)
    };
    CGRect::new(bottom.x, bottom.y, 1.0, IME_LINE_HEIGHT as CGFloat)
}

// ---------------------------------------------------------------------------
// Tracking area and window cursor
// ---------------------------------------------------------------------------

/// Replaces the `NSTrackingArea` on `view` so AppKit delivers mouse enter/exit/move and
/// cursor-update events across its visible rect.
pub fn update_tracking_area(view: Id) {
    let Some(old) = with_slot(view, |slot| {
        std::mem::replace(&mut slot.tracking_area, Id::NIL)
    }) else {
        return;
    };
    // SAFETY: `view` is live: AppKit invoked this from the view's own method, or the window
    // just registered it. `old` was taken out of the slot just above, so it is the area this
    // slot added to the view and holds one reference to; it is removed and released once here.
    // The new area comes from `alloc` + `initWithRect:options:owner:userInfo:` (+1) with the
    // view's own bounds and the view as owner, and is either stored in the slot (which then
    // owns the +1) or removed and released again, so each path balances. `bounds` returns
    // NSRect; `addTrackingArea:` / `removeTrackingArea:` take one NSTrackingArea.
    unsafe {
        if !old.is_nil() {
            ObjcMsg::send_id_logged(view, sel("removeTrackingArea:"), old);
            appkit::release(old);
        }
        let class = crate::objc_runtime::objc_get_class("NSTrackingArea");
        let alloc = ObjcMsg::send_class_0(class, sel("alloc"));
        let bounds = ObjcMsg::send_rect_return(view, sel("bounds"));
        let area = ObjcMsg::send_tracking_area_init(alloc, bounds, TRACKING_AREA_OPTIONS, view);
        if area.is_nil() {
            return;
        }
        ObjcMsg::send_id_logged(view, sel("addTrackingArea:"), area);
        let kept = with_slot(view, |slot| slot.tracking_area = area).is_some();
        if !kept {
            ObjcMsg::send_id_logged(view, sel("removeTrackingArea:"), area);
            appkit::release(area);
        }
    }
}

/// Handles `-[NSView resetCursorRects]`, applying the active override or view cursor over
/// `visibleRect`. Returns `false` if no cursor is configured.
pub fn reset_cursor_rects(view: Id) -> bool {
    let override_cursor = crate::cursor::CocoaCursor::override_shape()
        .map(crate::cursor::CocoaCursor::native_cursor)
        .filter(|c| !c.is_nil());
    let cursor =
        override_cursor.unwrap_or_else(|| with_slot(view, |slot| slot.cursor).unwrap_or(Id::NIL));
    if cursor.is_nil() {
        return false;
    }
    // SAFETY: `view` is the receiver of the AppKit call being handled, live for that call;
    // `cursor` is non-nil (checked above) and is either a live cached/standard `NSCursor` for the
    // active override or the cursor retained by the slot (`replace_cursor`), so it outlives
    // `addCursorRect:cursor:` (AppKit retains it for the rect too) [inferred]. `visibleRect`
    // returns NSRect; `discardCursorRects` takes no arguments.
    unsafe {
        ObjcMsg::send_0_logged(view, sel("discardCursorRects"));
        let visible = ObjcMsg::send_rect_return(view, sel("visibleRect"));
        ObjcMsg::send_rect_id_logged(view, sel("addCursorRect:cursor:"), visible, cursor);
    }
    true
}

/// Handles `-[NSView cursorUpdate:]`, activating the override or view cursor if set.
pub fn cursor_update(view: Id) -> bool {
    let override_cursor = crate::cursor::CocoaCursor::override_shape()
        .map(crate::cursor::CocoaCursor::native_cursor)
        .filter(|c| !c.is_nil());
    let cursor =
        override_cursor.unwrap_or_else(|| with_slot(view, |slot| slot.cursor).unwrap_or(Id::NIL));
    if cursor.is_nil() {
        return false;
    }
    // SAFETY: `cursor` is non-nil (see `reset_cursor_rects`); `set` takes no arguments.
    unsafe { ObjcMsg::send_0_logged(cursor, sel("set")) };
    true
}

/// Retains `cursor` in `view`'s slot and invalidates cursor rects on its owning `NSWindow`.
pub(crate) fn replace_cursor(view: Id, cursor: Id) {
    // SAFETY: `cursor` is nil (retain on nil is a no-op) or a shared NSCursor; retaining it
    // takes the +1 the slot will own, released when the cursor is replaced (below), when the
    // slot is torn down, or in the early-return branch if there is no slot.
    unsafe { appkit::retain(cursor) };
    let slot = with_slot(view, |slot| {
        (std::mem::replace(&mut slot.cursor, cursor), slot.ns_window)
    });
    let Some((previous, window)) = slot else {
        // SAFETY: balances the `retain` above: no slot took ownership, so this releases the +1
        // taken a few lines up and nothing else holds that reference.
        unsafe { appkit::release(cursor) };
        return;
    };
    // SAFETY: `previous` is nil or the cursor this slot retained earlier, swapped out of the
    // slot above, so this is the one release of that +1. `window` is the slot's `ns_window`,
    // live while the slot exists (the window removes the slot before releasing the window);
    // `invalidateCursorRectsForView:` takes one NSView, here `view`.
    unsafe {
        appkit::release(previous);
        ObjcMsg::send_id_logged(window, sel("invalidateCursorRectsForView:"), view);
    }
}

/// Invalidates cursor rects for every registered view on the current thread.
pub(crate) fn invalidate_all_cursor_rects() {
    let pairs: Vec<(Id, Id)> = VIEWS
        .try_with(|views| {
            views
                .borrow()
                .iter()
                .map(|(&view, slot)| (Id(view as *mut std::ffi::c_void), slot.ns_window))
                .collect()
        })
        .unwrap_or_default();
    for (view, window) in pairs {
        // SAFETY: `view` and `window` belong to a live `ViewSlot` collected before dropping the
        // `VIEWS` borrow; `invalidateCursorRectsForView:` takes one `NSView`.
        unsafe { ObjcMsg::send_id_logged(window, sel("invalidateCursorRectsForView:"), view) };
    }
}

// ---------------------------------------------------------------------------
// Drag and drop (`NSDraggingDestination`)
// ---------------------------------------------------------------------------

pub const NS_DRAG_OPERATION_NONE: NSUInteger = 0;
pub const NS_DRAG_OPERATION_COPY: NSUInteger = 1;
pub const NS_DRAG_OPERATION_LINK: NSUInteger = 2;
pub const NS_DRAG_OPERATION_GENERIC: NSUInteger = 4;
pub const NS_DRAG_OPERATION_MOVE: NSUInteger = 16;
pub const NS_DRAG_OPERATION_DELETE: NSUInteger = 32;

const DROP_ACTION_COPY: u32 = 1;
const DROP_ACTION_MOVE: u32 = 2;
const DROP_ACTION_LINK: u32 = 4;

/// Pasteboard UTIs/types registered via `-[NSView registerForDraggedTypes:]`.
pub const DRAGGED_PASTEBOARD_TYPES: [&str; 10] = [
    "public.utf8-plain-text",
    "public.utf16-plain-text",
    "NSStringPboardType",
    "public.html",
    "public.file-url",
    "public.url",
    "public.png",
    "public.tiff",
    "public.jpeg",
    // Kept solely for macOS drag-and-drop MIME UTI interoperability.
    "com.trolltech.qt.MimeTypeName",
];

/// Enables or disables `NSDraggingDestination` registration on `view`.
pub fn set_drop_target_enabled(view: Id, enabled: bool) -> bool {
    ThreadContext::assert_main_thread("set_drop_target_enabled");
    let Some((was_enabled, was_active)) = with_slot(view, |slot| {
        let prev = slot.drop_target_enabled;
        let active = slot.drag_accepts;
        slot.drop_target_enabled = enabled;
        if !enabled {
            slot.drag_accepts = false;
        }
        (prev, active)
    }) else {
        return false;
    };
    if enabled {
        if !was_enabled {
            // SAFETY: `view` was just found in `VIEWS`, so it is the live platform NSView of a
            // `CocoaNativeWindow` on the main thread.
            unsafe {
                ObjcMsg::send_register_dragged_types(view, &DRAGGED_PASTEBOARD_TYPES);
            }
        }
    } else if was_enabled {
        // SAFETY: `view` is live (found in `VIEWS` above); `unregisterDraggedTypes` takes no
        // arguments.
        unsafe {
            ObjcMsg::send_0_logged(view, sel("unregisterDraggedTypes"));
        }
        if was_active {
            let _ = dispatch_window_event(view, WindowSystemEvent::DragLeave);
        }
    }
    true
}

/// Maps an AppKit `NSDragOperation` mask into platform drop-action bits (`Copy = 1`, `Move = 2`, `Link = 4`).
pub fn qt_drop_actions_from_ns(ns_ops: NSUInteger) -> u32 {
    let mut actions = 0;
    if ns_ops & (NS_DRAG_OPERATION_COPY | NS_DRAG_OPERATION_GENERIC) != 0 {
        actions |= DROP_ACTION_COPY;
    }
    if ns_ops & (NS_DRAG_OPERATION_MOVE | NS_DRAG_OPERATION_DELETE) != 0 {
        actions |= DROP_ACTION_MOVE;
    }
    if ns_ops & NS_DRAG_OPERATION_LINK != 0 {
        actions |= DROP_ACTION_LINK;
    }
    actions
}

/// Chooses the proposed single drop action from `allowed` and `modifiers`
/// (Command+Option -> Link, Option -> Copy, Command -> Move, default Copy).
pub fn proposed_drop_action(allowed: u32, modifiers: u32) -> u32 {
    if allowed == 0 {
        return 0;
    }
    let cmd = modifiers & MODIFIER_CONTROL != 0;
    let alt = modifiers & MODIFIER_ALT != 0;
    let wanted = if cmd && alt {
        DROP_ACTION_LINK
    } else if alt {
        DROP_ACTION_COPY
    } else if cmd {
        DROP_ACTION_MOVE
    } else {
        DROP_ACTION_COPY
    };
    if allowed & wanted != 0 {
        return wanted;
    }
    [DROP_ACTION_COPY, DROP_ACTION_MOVE, DROP_ACTION_LINK]
        .into_iter()
        .find(|&a| allowed & a != 0)
        .unwrap_or(0)
}

/// Maps an accepted drop-action bitmask (intersected with `allowed`) back to an `NSDragOperation`.
pub fn ns_drag_operation_from_qt(reply: u32, allowed: u32) -> NSUInteger {
    let mask = reply & allowed;
    if mask & DROP_ACTION_LINK != 0 {
        NS_DRAG_OPERATION_LINK
    } else if mask & DROP_ACTION_MOVE != 0 {
        NS_DRAG_OPERATION_MOVE
    } else if mask & DROP_ACTION_COPY != 0 {
        NS_DRAG_OPERATION_COPY
    } else {
        NS_DRAG_OPERATION_NONE
    }
}

fn dispatch_accepted(view: Id, event: WindowSystemEvent) -> u32 {
    let key = view.0 as usize;
    let handler = VIEWS
        .try_with(|views| {
            let mut views = views.borrow_mut();
            let slot = views.get_mut(&key)?;
            if slot.delivering {
                return None;
            }
            let h = slot.handler.take()?;
            slot.delivering = true;
            Some(h)
        })
        .ok()
        .flatten();
    let Some(handler) = handler else {
        return 0;
    };
    let mut delivery = Delivery {
        key,
        handler: Some(handler),
    };
    let accepted = delivery
        .handler
        .as_mut()
        .map_or(0, |h| h.handle_window_event_accepted(event));
    drain_queued_events(key, &mut delivery);
    accepted
}

/// Reads `(pos, allowed_actions, proposed_action)` from an `id<NSDraggingInfo>` for `view`.
///
/// # Safety
/// `view` is a live platform NSView and `sender` is a non-nil `id<NSDraggingInfo>`.
unsafe fn drag_info_location_and_actions(view: Id, sender: Id) -> (Point, u32, u32) {
    // SAFETY: `sender` responds to `draggingLocation` (NSPoint) and `draggingSourceOperationMask`
    // (NSDragOperation = NSUInteger); `view` responds to `convertPoint:fromView:`; `+[NSEvent
    // modifierFlags]` returns NSUInteger.
    unsafe {
        let in_window = ObjcMsg::send_point_return(sender, sel("draggingLocation"));
        let local =
            ObjcMsg::send_convert_point(view, sel("convertPoint:fromView:"), in_window, Id::NIL);
        let pos = Point::new(local.x.round() as i32, local.y.round() as i32);
        let mask = ObjcMsg::send_nsuinteger_return(sender, sel("draggingSourceOperationMask"));
        let allowed = qt_drop_actions_from_ns(mask);
        let ns_event_cls = Id(crate::objc_runtime::objc_get_class("NSEvent").0);
        let flags = ObjcMsg::send_nsuinteger_return(ns_event_cls, sel("modifierFlags"));
        let modifiers = qt_modifiers_from_ns_flags(flags);
        let proposed = proposed_drop_action(allowed, modifiers);
        (pos, allowed, proposed)
    }
}

/// Handles `-[NSView draggingEntered:]`.
///
/// # Safety
/// `sender` is nil or a live `id<NSDraggingInfo>` whose `draggingPasteboard` is nil or a live
/// `NSPasteboard`.
pub unsafe fn dragging_entered(view: Id, sender: Id) -> NSUInteger {
    ThreadContext::assert_main_thread("dragging_entered");
    if sender.is_nil() || !with_slot(view, |slot| slot.drop_target_enabled).unwrap_or(false) {
        with_slot(view, |slot| slot.drag_accepts = false);
        return NS_DRAG_OPERATION_NONE;
    }
    // SAFETY: `sender` is non-nil and conforms to `NSDraggingInfo` (caller contract); `view` was
    // found in `VIEWS` above, so it is live. Only pasteboard type names are inspected here; data
    // payloads are fetched on `performDragOperation:`.
    let (pos, allowed, proposed, formats) = unsafe {
        let (pos, allowed, proposed) = drag_info_location_and_actions(view, sender);
        let pboard = ObjcMsg::send_id_prop(sender, sel("draggingPasteboard"));
        let formats = crate::clipboard::macos::pasteboard_formats(pboard);
        (pos, allowed, proposed, formats)
    };
    let active = !formats.is_empty() && allowed != 0;
    with_slot(view, |slot| slot.drag_accepts = active);
    if !active {
        return NS_DRAG_OPERATION_NONE;
    }
    let reply = dispatch_accepted(
        view,
        WindowSystemEvent::DragEnter {
            pos,
            formats,
            drop_action: proposed,
        },
    );
    ns_drag_operation_from_qt(reply, allowed)
}

/// Handles `-[NSView draggingUpdated:]`.
///
/// # Safety
/// `sender` is nil or a live `id<NSDraggingInfo>`.
pub unsafe fn dragging_updated(view: Id, sender: Id) -> NSUInteger {
    ThreadContext::assert_main_thread("dragging_updated");
    let Some((enabled, active)) =
        with_slot(view, |slot| (slot.drop_target_enabled, slot.drag_accepts))
    else {
        return NS_DRAG_OPERATION_NONE;
    };
    if !enabled || !active || sender.is_nil() {
        return NS_DRAG_OPERATION_NONE;
    }
    // SAFETY: `view` is live (found in `VIEWS` above) and `sender` is a non-nil `NSDraggingInfo`.
    let (pos, allowed, proposed) = unsafe { drag_info_location_and_actions(view, sender) };
    if allowed == 0 {
        return NS_DRAG_OPERATION_NONE;
    }
    let reply = dispatch_accepted(
        view,
        WindowSystemEvent::DragMove {
            pos,
            drop_action: proposed,
        },
    );
    ns_drag_operation_from_qt(reply, allowed)
}

/// Handles `-[NSView draggingExited:]`.
pub fn dragging_exited(view: Id) {
    ThreadContext::assert_main_thread("dragging_exited");
    let Some(was_active) = with_slot(view, |slot| {
        let active = slot.drag_accepts;
        slot.drag_accepts = false;
        slot.drop_target_enabled && active
    }) else {
        return;
    };
    if !was_active {
        return;
    }
    let _ = dispatch_window_event(view, WindowSystemEvent::DragLeave);
}

/// Handles `-[NSView performDragOperation:]`.
///
/// # Safety
/// `sender` is nil or a live `id<NSDraggingInfo>` whose `draggingPasteboard` is nil or a live
/// `NSPasteboard`.
pub unsafe fn perform_drag_operation(view: Id, sender: Id) -> bool {
    ThreadContext::assert_main_thread("perform_drag_operation");
    let Some(was_active) = with_slot(view, |slot| {
        let active = slot.drag_accepts;
        slot.drag_accepts = false;
        slot.drop_target_enabled && active
    }) else {
        return false;
    };
    if !was_active {
        return false;
    }
    if sender.is_nil() {
        let _ = dispatch_window_event(view, WindowSystemEvent::DragLeave);
        return false;
    }
    // SAFETY: `view` is live (found in `VIEWS` above) and `sender` is a non-nil `NSDraggingInfo`.
    let (pos, allowed, proposed, formats, data) = unsafe {
        let (pos, allowed, proposed) = drag_info_location_and_actions(view, sender);
        let pboard = ObjcMsg::send_id_prop(sender, sel("draggingPasteboard"));
        let mime_data = crate::clipboard::macos::pasteboard_mime_data(pboard);
        let formats: Vec<String> = mime_data.formats().map(str::to_owned).collect();
        let data: Vec<(String, Vec<u8>)> = formats
            .iter()
            .filter_map(|f| mime_data.data(f).map(|b| (f.clone(), b.to_vec())))
            .collect();
        (pos, allowed, proposed, formats, data)
    };
    if formats.is_empty() || allowed == 0 {
        let _ = dispatch_window_event(view, WindowSystemEvent::DragLeave);
        return false;
    }
    let reply = dispatch_accepted(
        view,
        WindowSystemEvent::Drop {
            pos,
            formats,
            data,
            drop_action: proposed,
        },
    );
    ns_drag_operation_from_qt(reply, allowed) != NS_DRAG_OPERATION_NONE
}
