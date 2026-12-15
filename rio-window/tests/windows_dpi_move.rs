#![cfg(target_os = "windows")]

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use rio_window::{
    event_loop::EventLoop, platform::windows::EventLoopBuilderExtWindows, window::Window,
};
use windows_sys::Win32::{
    Foundation::RECT,
    Graphics::Gdi::{GetUpdateRect, ValidateRect},
    UI::WindowsAndMessaging::{
        GetWindowRect, SendMessageW, WM_DPICHANGED, WM_ENTERSIZEMOVE, WM_EXITSIZEMOVE,
        WM_MOVING,
    },
};

#[test]
fn live_move_uses_suggested_dpi_bounds() {
    let event_loop = EventLoop::builder().with_any_thread(true).build().unwrap();
    #[allow(deprecated)]
    let window = event_loop
        .create_window(Window::default_attributes().with_active(false))
        .unwrap();
    let RawWindowHandle::Win32(handle) = window.window_handle().unwrap().as_raw() else {
        unreachable!()
    };
    let hwnd = handle.hwnd.get() as _;
    let dpi: usize = if window.scale_factor() > 1.0 { 96 } else { 120 };
    // A deliberately distinct size makes the test independent of monitor layout.
    let mut bounds = RECT {
        left: 50,
        top: 50,
        right: 763,
        bottom: 521,
    };
    let mut actual = bounds;
    // SAFETY: the test window belongs to this thread. Both rectangles remain
    // valid for the duration of the synchronous Win32 calls.
    unsafe {
        SendMessageW(hwnd, WM_ENTERSIZEMOVE, 0, 0);
        SendMessageW(hwnd, WM_MOVING, 0, (&mut bounds as *mut RECT) as isize);
        SendMessageW(
            hwnd,
            WM_DPICHANGED,
            dpi | (dpi << 16),
            (&bounds as *const RECT) as isize,
        );
        // Discard any paint scheduled during the drag. The final frame must
        // be requested even if Windows already consumed the resize paint.
        ValidateRect(hwnd, std::ptr::null());
        SendMessageW(hwnd, WM_EXITSIZEMOVE, 0, 0);
        assert_ne!(GetUpdateRect(hwnd, std::ptr::null_mut(), 0), 0);
        assert_ne!(GetWindowRect(hwnd, &mut actual), 0);
    }
    assert_eq!(
        (actual.left, actual.top, actual.right, actual.bottom),
        (50, 50, 763, 521)
    );
}
