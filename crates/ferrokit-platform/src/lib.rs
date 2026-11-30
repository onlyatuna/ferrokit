// SPDX-License-Identifier: MIT OR Apache-2.0
//! ferrokit-platform: Platform abstraction and window integration.

/// Real user id of this process (the `/run/user/<uid>` runtime directory, D-Bus `AUTH EXTERNAL`).
#[cfg(target_os = "linux")]
pub(crate) fn current_uid() -> u32 {
    unsafe extern "C" {
        fn getuid() -> u32;
    }
    // SAFETY: getuid takes no arguments, cannot fail and touches no memory.
    unsafe { getuid() }
}

pub mod dialogs;
pub use dialogs::macos as dialogs_cocoa;
pub use dialogs::{
    AsyncDialogs, DialogHandle, DialogIcon, FileFilter, MessageBoxButtons, MessageBoxResult,
    PlatformDialogs, SystemDialogs, message_box_async, open_file_async, open_files_async,
    platform_dialogs, save_file_async, select_folder_async,
};
pub mod desktop_services;
pub use desktop_services::{UrlHandler, open_file, open_url, set_url_handler};
pub mod backdrop;
pub mod clipboard;
pub use clipboard::macos as clipboard_cocoa;
pub mod cursor;
pub use cursor::{bitmap as cursor_bitmap, macos as cursor_cocoa};
pub mod dark_mode;
pub mod drag_drop;
pub mod high_dpi;
pub use high_dpi::*;
pub mod global_hotkey;
pub use dark_mode::{DarkModeHandling, dark_mode_handling, set_dark_mode_handling};
pub use global_hotkey::GlobalHotkeyManager;
pub mod headless;
pub use headless::{HeadlessIntegration, HeadlessWindow, HeadlessWindowHandle};
pub mod hotkey;
pub use raw_window_handle;
pub mod ime;
pub mod integration;
pub mod layered;
pub mod menu;
pub mod objc_runtime;
pub mod platform_tray;
pub mod platform_window;
pub mod presenter;
pub mod resize_debug;
pub mod resize_trace;
pub mod screen;
pub mod single_instance;
pub mod size_limits;
pub mod surface;
pub mod theme;
// The portal protocol runs on any `DbusConnection`; only Linux uses it outside tests (and not
// under Miri, which cannot open a bus socket).
#[cfg(any(all(target_os = "linux", not(miri)), test))]
mod theme_portal;
#[cfg(test)]
mod thread_affinity;
pub mod tray;
pub use tray::win32 as tray_icon;
#[cfg(windows)]
pub(crate) mod win32_handles;
pub mod window;
pub use window::{
    macos as window_cocoa, macos_input as window_cocoa_input, wayland as window_wayland,
    x11 as window_x11,
};
// Window handle -> shared state routing for window procedures (the tray's); platform neutral so
// Miri can check its protocol off Windows.
#[cfg(any(windows, test))]
mod window_registry;
pub mod window_system_interface;
pub use single_instance::*;

#[cfg(windows)]
pub use windows_sys::Win32::Foundation::HWND;
#[cfg(not(windows))]
pub type HWND = isize;
#[cfg(windows)]
pub use clipboard::Win32Clipboard;
pub use clipboard::{Clipboard, GenericClipboard, MimeData, PlatformClipboard};
pub use clipboard_cocoa::CocoaClipboard;
#[cfg(windows)]
pub use cursor::Win32Cursor;
pub use cursor::{
    CocoaCursor, CursorShape, GenericCursor, PlatformCursor, UnixCursor, set_cursor_shape,
};

#[cfg(windows)]
pub use hotkey::Win32HotkeyManager;
pub use hotkey::{
    CocoaHotkeyManager, GenericHotkeyManager, HotkeyError, HotkeyModifiers, PlatformHotkeyManager,
    UnixHotkeyManager,
};
#[cfg(windows)]
pub use integration::Win32PlatformIntegration;
pub use integration::{
    PlatformIntegration, cocoa::CocoaPlatformIntegration, generic::GenericPlatformIntegration,
    platform, set_platform_integration, unix::DisplayServerKind, unix::UnixPlatformIntegration,
};
#[cfg(windows)]
pub use layered::LayeredSurface;
pub use menu::{
    CocoaMenu, CocoaMenuItem, DBusMenu, DBusMenuItem, PlatformMenu, PlatformMenuItem,
    create_platform_menu,
};
#[cfg(windows)]
pub use menu::{Win32Menu, Win32MenuItem};
pub use objc_runtime::{
    ActionTarget, BOOL, CGFloat, CGPoint, CGRect, CGSize, Class, Id, MockObjcRuntime, NO,
    NS_CONTROL_STATE_VALUE_MIXED, NS_CONTROL_STATE_VALUE_OFF, NS_CONTROL_STATE_VALUE_ON,
    NS_FLOATING_WINDOW_LEVEL, NS_MODAL_PANEL_WINDOW_LEVEL, NS_NORMAL_WINDOW_LEVEL,
    NS_SCREEN_SAVER_WINDOW_LEVEL, NS_SQUARE_STATUS_ITEM_LENGTH, NS_STATUS_WINDOW_LEVEL,
    NS_VARIABLE_STATUS_ITEM_LENGTH, NS_WINDOW_STYLE_MASK_BORDERLESS, NS_WINDOW_STYLE_MASK_CLOSABLE,
    NS_WINDOW_STYLE_MASK_FULL_SIZE_CONTENT_VIEW, NS_WINDOW_STYLE_MASK_MINIATURIZABLE,
    NS_WINDOW_STYLE_MASK_RESIZABLE, NS_WINDOW_STYLE_MASK_TITLED, NSInteger, NSUInteger, ObjcMsg,
    Sel, YES, objc_get_class, sel_register_name,
};
pub use platform_tray::{GenericTrayIcon, PlatformTrayIcon, TrayMessageIcon};
pub use platform_window::{GenericWindow, PlatformWindow, WindowEdge, WindowEdges};
pub use presenter::SurfacePresenter;
#[cfg(windows)]
pub use presenter::{Win32DcPresenter, Win32LayeredPresenter, WindowsPresenter};
#[cfg(windows)]
pub use screen::Win32Screen;
pub use screen::{
    CocoaScreen, GenericScreen, PlatformScreen, WaylandScreen, X11Screen,
    clamp_window_rect_to_screens, ensure_within_screens,
};
pub use surface::PlatformSurface;
#[cfg(windows)]
pub use surface::Win32LayeredSurface;
pub use surface::{CocoaLayerSurface, WaylandShmSurface, X11ShmSurface};

#[cfg(windows)]
pub use theme::Win32Theme;
pub use theme::{
    CocoaTheme, ColorScheme, GenericTheme, NativeStyle, PlatformTheme, UnixTheme,
    install_style_hints_theme,
};
#[cfg(windows)]
pub use tray::Win32TrayIcon;
pub use tray::{
    CocoaStatusItem, DbusConnection, DbusMessage, DbusStatusNotifierItem,
    dbus_connection::DBUS_MESSAGE_TYPE_METHOD_CALL,
};
pub use tray_icon::{Menu, MenuItem, TrayActivation, TrayIcon, WM_TRAY_CALLBACK};
pub use window::{
    CustomFramelessConfig, NativeWindow, PlatformWindowStateFlags, SetGeometryGuard, WindowFlags,
    dispatch_window_system_event, flush_window_system_events, handle_geometry_change,
    post_window_system_event, send_window_system_event_immediately, set_dpi_awareness,
    unregister_window_event_binding,
};
#[cfg(windows)]
pub use window::{is_dcomp_enabled, set_dcomp_enabled};
pub use window_cocoa::{CocoaNativeEvent, CocoaNativeWindow, qt_mac_flip_point, qt_mac_flip_rect};
pub use window_system_interface::{
    ClosureWindowEventHandler, Delivery, KeyboardModifiers, MouseButton, PowerEvent, WheelDelta,
    WindowSystemEvent, WindowSystemEventHandler,
};
pub use window_wayland::{WaylandEvent, WaylandNativeWindow};
pub use window_x11::{X11Event, X11NativeWindow};
