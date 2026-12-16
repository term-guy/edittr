//! Where the pointer is while files are dragged over the window from another program: no
//! pointer events arrive then, and the drop itself doesn't say where it was, so ask the system.

use eframe::egui::{Context, Pos2};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

/// The pointer in the window, in egui's points. `None`: the system doesn't tell.
pub(crate) fn position(window: &impl HasWindowHandle, ctx: &Context) -> Option<Pos2> {
    system_position(window.window_handle().ok()?.as_raw(), ctx)
}

#[cfg(target_os = "macos")]
fn system_position(window: RawWindowHandle, ctx: &Context) -> Option<Pos2> {
    let RawWindowHandle::AppKit(handle) = window else { return None };
    // SAFETY: the handle is the view of the window that is being drawn, on the main thread.
    let view = unsafe { handle.ns_view.cast::<objc2_app_kit::NSView>().as_ref() };
    let at = view.convertPoint_fromView(view.window()?.mouseLocationOutsideOfEventStream(), None);
    // winit's view counts from the top left, as egui does.
    Some(Pos2::new(at.x as f32, at.y as f32) / ctx.zoom_factor())
}

#[cfg(windows)]
fn system_position(window: RawWindowHandle, ctx: &Context) -> Option<Pos2> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let RawWindowHandle::Win32(handle) = window else { return None };
    let mut at = POINT { x: 0, y: 0 };
    // SAFETY: `at` outlives both calls, and the window is the one being drawn.
    let known = unsafe { GetCursorPos(&mut at) != 0 && ScreenToClient(handle.hwnd.get() as _, &mut at) != 0 };
    known.then(|| Pos2::new(at.x as f32, at.y as f32) / ctx.pixels_per_point())
}

/// X11 only: winit has no file drops on Wayland.
#[cfg(target_os = "linux")]
fn system_position(window: RawWindowHandle, ctx: &Context) -> Option<Pos2> {
    use std::sync::OnceLock;
    use x11rb::protocol::xproto::ConnectionExt;
    use x11rb::rust_connection::RustConnection;
    static X11: OnceLock<Option<RustConnection>> = OnceLock::new();
    let id = match window {
        RawWindowHandle::Xlib(handle) => u32::try_from(handle.window).ok()?,
        RawWindowHandle::Xcb(handle) => handle.window.get(),
        _ => return None,
    };
    let x11 = X11.get_or_init(|| Some(x11rb::connect(None).ok()?.0)).as_ref()?;
    let at = x11.query_pointer(id).ok()?.reply().ok()?;
    Some(Pos2::new(f32::from(at.win_x), f32::from(at.win_y)) / ctx.pixels_per_point())
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn system_position(_window: RawWindowHandle, _ctx: &Context) -> Option<Pos2> {
    None
}
