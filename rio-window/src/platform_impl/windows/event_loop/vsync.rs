//! DwmFlush-driven vsync worker that drives all window repaints.
//!
//! Mirrors the macOS CVDisplayLink model: `Window::request_redraw`
//! sets a per-window `Arc<AtomicBool>` dirty flag, and the worker
//! is the single source of frame timing. Per composition cycle it
//! iterates the window registry and, for each window where
//! `dirty || should_present_after_input`, fires
//! `RedrawWindow(.., RDW_INVALIDATE)`. The app's `WM_PAINT` /
//! `RedrawRequested` path is unchanged. A window created hidden
//! gets exactly one synthesized `WM_PAINT` so it can render its
//! first frame before being shown; Windows does not paint hidden
//! windows on its own, and later hidden redraws are dropped so a
//! hidden window does not keep rendering.
//!
//! `should_present_after_input` keeps the loop firing for one
//! second *after a high-rate input burst* (≥ 60 events/sec over
//! a 100 ms window) even if the app never sets the dirty flag —
//! same gate macOS / Wayland / X11 use via `InputRateTracker`.
//! Single keystrokes / lone mouse events no longer force a
//! 1-second redraw storm.
//!
//! When DWM is disabled, the monitor is unplugged, or under some
//! RDP modes, `DwmFlush` returns immediately. The 1 ms threshold
//! catches that and we fall back to `thread::sleep` at the queried
//! refresh interval. Same heuristic as zed's
//! `gpui_windows/src/vsync.rs`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::platform_impl::input_rate::InputRateTracker;

use windows_sys::Win32::Foundation::{HWND, S_OK};
use windows_sys::Win32::Graphics::Dwm::{
    DwmFlush, DwmGetCompositionTimingInfo, DWM_TIMING_INFO,
};
use windows_sys::Win32::Graphics::Gdi::{RedrawWindow, RDW_INVALIDATE};
use windows_sys::Win32::System::Performance::QueryPerformanceFrequency;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IsWindowVisible, PostMessageW, WM_PAINT,
};

const VSYNC_INTERVAL_THRESHOLD: Duration = Duration::from_millis(1);
const DEFAULT_VSYNC_INTERVAL: Duration = Duration::from_micros(16_666); // ~60Hz

/// What the worker should do for one window on one tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RedrawAction {
    /// Nothing to deliver this tick.
    None,
    /// Visible window: invalidate so Windows sends `WM_PAINT`.
    Invalidate,
    /// Hidden window's first frame: post `WM_PAINT` directly,
    /// because Windows never paints hidden windows by itself.
    PostPaint,
}

/// Per-window redraw state shared with the worker thread.
struct WindowRedrawState {
    /// Set by `Window::request_redraw` through the handle returned
    /// at registration; cleared by the worker.
    pending: Arc<AtomicBool>,
    /// Whether this window may still receive its one synthesized
    /// redraw while hidden. Only windows created hidden start with
    /// this set, and it is consumed by the first hidden delivery
    /// (or by the window becoming visible).
    initial_hidden_redraw_allowed: AtomicBool,
}

impl WindowRedrawState {
    fn new(allow_initial_hidden_redraw: bool) -> Self {
        Self {
            pending: Arc::new(AtomicBool::new(false)),
            initial_hidden_redraw_allowed: AtomicBool::new(allow_initial_hidden_redraw),
        }
    }

    /// Consume the pending flag and decide this tick's action.
    fn take_action(&self, present_after_input: bool, is_visible: bool) -> RedrawAction {
        let was_dirty = self.pending.swap(false, Ordering::AcqRel);
        if is_visible {
            self.initial_hidden_redraw_allowed
                .store(false, Ordering::Release);
            if was_dirty || present_after_input {
                RedrawAction::Invalidate
            } else {
                RedrawAction::None
            }
        } else if was_dirty
            && self
                .initial_hidden_redraw_allowed
                .swap(false, Ordering::AcqRel)
        {
            RedrawAction::PostPaint
        } else {
            RedrawAction::None
        }
    }

    /// Restore the one-shot hidden redraw after a failed delivery
    /// so the next tick can retry instead of leaving the window
    /// without its first frame.
    fn restore_initial_hidden_redraw(&self) {
        self.initial_hidden_redraw_allowed
            .store(true, Ordering::Release);
        self.pending.store(true, Ordering::Release);
    }
}

/// State shared between the event loop, window-callback thread,
/// and the DwmFlush worker thread. Holds the per-window dirty-flag
/// registry plus the rate-gated post-input sustain tracker.
pub(crate) struct VSyncSharedState {
    /// HWND (as `usize` for `Hash`/`Eq`) → per-window redraw state.
    /// `Window::request_redraw` sets the pending flag; the worker
    /// reads and clears it on each tick.
    windows: RwLock<HashMap<usize, Arc<WindowRedrawState>>>,
    /// Rate-gated post-input sustain. Only sustained high-rate
    /// input (≥ 60 events/sec over 100 ms) keeps the worker fanning
    /// out redraws after the app stops marking windows dirty.
    /// `Mutex` because the worker thread and the window-message
    /// thread both touch this. See `platform_impl::input_rate`.
    input_rate_tracker: Mutex<InputRateTracker>,
}

impl VSyncSharedState {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            windows: RwLock::new(HashMap::new()),
            input_rate_tracker: Mutex::new(InputRateTracker::new()),
        })
    }

    /// Insert a window and return its dirty-flag handle. The
    /// caller (the `Window` constructor) keeps the returned `Arc`
    /// so `request_redraw` can flip it without taking the registry
    /// lock. `allow_initial_hidden_redraw` is set for windows
    /// created hidden, which need one synthesized redraw to render
    /// their first frame before being shown.
    pub(crate) fn register_window(
        &self,
        hwnd: HWND,
        allow_initial_hidden_redraw: bool,
    ) -> Arc<AtomicBool> {
        let state = Arc::new(WindowRedrawState::new(allow_initial_hidden_redraw));
        let flag = state.pending.clone();
        self.windows.write().unwrap().insert(hwnd as usize, state);
        flag
    }

    pub(crate) fn unregister_window(&self, hwnd: HWND) {
        self.windows.write().unwrap().remove(&(hwnd as usize));
    }

    pub(crate) fn window_count(&self) -> usize {
        self.windows.read().unwrap().len()
    }

    #[inline]
    pub(crate) fn mark_input_received(&self) {
        self.input_rate_tracker.lock().unwrap().record_input();
    }

    #[inline]
    pub(crate) fn should_present_after_input(&self) -> bool {
        self.input_rate_tracker.lock().unwrap().is_high_rate()
    }
}

/// Owns the worker thread. Drop signals stop and joins.
pub(super) struct VSyncThread {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl VSyncThread {
    pub(super) fn spawn(state: Arc<VSyncSharedState>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = stop.clone();

        let handle = std::thread::Builder::new()
            .name("rio-window::vsync".to_owned())
            .spawn(move || {
                let provider = VSyncProvider::new();
                while !stop_worker.load(Ordering::Acquire) {
                    provider.wait_for_vsync();
                    if stop_worker.load(Ordering::Acquire) {
                        break;
                    }

                    let present_after_input = state.should_present_after_input();

                    // Snapshot HWND + state pairs so we don't hold
                    // the registry lock across `RedrawWindow`.
                    let snapshot: Vec<(usize, Arc<WindowRedrawState>)> = state
                        .windows
                        .read()
                        .unwrap()
                        .iter()
                        .map(|(&hwnd, state)| (hwnd, state.clone()))
                        .collect();

                    for (hwnd_bits, window_state) in snapshot {
                        let hwnd = hwnd_bits as HWND;
                        // SAFETY: `IsWindowVisible`, `RedrawWindow`
                        // and `PostMessageW` are documented
                        // thread-safe.
                        let is_visible = unsafe { IsWindowVisible(hwnd) != 0 };
                        match window_state.take_action(present_after_input, is_visible) {
                            RedrawAction::None => {}
                            RedrawAction::Invalidate => unsafe {
                                RedrawWindow(
                                    hwnd,
                                    std::ptr::null(),
                                    std::ptr::null_mut(),
                                    RDW_INVALIDATE,
                                );
                            },
                            RedrawAction::PostPaint => {
                                // Deliver the hidden window's first
                                // redraw on its own thread, where the
                                // `WM_PAINT` handler turns it into
                                // `RedrawRequested`.
                                let posted =
                                    unsafe { PostMessageW(hwnd, WM_PAINT, 0, 0) };
                                if posted == 0 {
                                    window_state.restore_initial_hidden_redraw();
                                }
                            }
                        }
                    }
                }
            })
            .expect("failed to spawn rio-window vsync thread");

        Self {
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for VSyncThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            // Worker exits at the start of the next iteration after
            // the current DwmFlush returns (typically <16 ms).
            let _ = handle.join();
        }
    }
}

struct VSyncProvider {
    interval: Duration,
}

impl VSyncProvider {
    fn new() -> Self {
        let interval = query_dwm_interval().unwrap_or(DEFAULT_VSYNC_INTERVAL);
        Self { interval }
    }

    fn wait_for_vsync(&self) {
        let start = Instant::now();
        let hr = unsafe { DwmFlush() };
        let elapsed = start.elapsed();
        if hr != S_OK || elapsed < VSYNC_INTERVAL_THRESHOLD {
            std::thread::sleep(self.interval);
        }
    }
}

fn query_dwm_interval() -> Option<Duration> {
    let mut frequency: i64 = 0;
    if unsafe { QueryPerformanceFrequency(&mut frequency) } == 0 || frequency <= 0 {
        return None;
    }
    let qpc_per_second = frequency as u64;

    let mut info: DWM_TIMING_INFO = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<DWM_TIMING_INFO>() as u32;
    if unsafe { DwmGetCompositionTimingInfo(std::ptr::null_mut(), &mut info) } != S_OK {
        return None;
    }

    let interval = ticks_to_duration(info.qpcRefreshPeriod, qpc_per_second);
    if interval >= VSYNC_INTERVAL_THRESHOLD {
        return Some(interval);
    }
    if info.rateRefresh.uiNumerator == 0 {
        return None;
    }
    Some(ticks_to_duration(
        info.rateRefresh.uiDenominator as u64,
        info.rateRefresh.uiNumerator as u64,
    ))
}

#[inline]
fn ticks_to_duration(counts: u64, ticks_per_second: u64) -> Duration {
    let ticks_per_microsecond = (ticks_per_second / 1_000_000).max(1);
    Duration::from_micros(counts / ticks_per_microsecond)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirty(state: &WindowRedrawState) {
        state.pending.store(true, Ordering::Release);
    }

    #[test]
    fn visible_dirty_window_invalidates() {
        let state = WindowRedrawState::new(false);
        dirty(&state);
        assert_eq!(state.take_action(false, true), RedrawAction::Invalidate);
        // The pending flag was consumed.
        assert_eq!(state.take_action(false, true), RedrawAction::None);
    }

    #[test]
    fn visible_window_present_after_input_invalidates() {
        let state = WindowRedrawState::new(false);
        assert_eq!(state.take_action(true, true), RedrawAction::Invalidate);
    }

    #[test]
    fn hidden_first_dirty_posts_paint_once() {
        let state = WindowRedrawState::new(true);
        dirty(&state);
        assert_eq!(state.take_action(false, false), RedrawAction::PostPaint);
        // Later hidden redraws are dropped so a hidden window does
        // not keep rendering.
        dirty(&state);
        assert_eq!(state.take_action(false, false), RedrawAction::None);
    }

    #[test]
    fn hidden_window_without_initial_allowance_never_paints() {
        let state = WindowRedrawState::new(false);
        dirty(&state);
        assert_eq!(state.take_action(false, false), RedrawAction::None);
    }

    #[test]
    fn hidden_present_after_input_alone_does_not_paint() {
        let state = WindowRedrawState::new(true);
        assert_eq!(state.take_action(true, false), RedrawAction::None);
        // The one-shot allowance survives until a real request.
        dirty(&state);
        assert_eq!(state.take_action(false, false), RedrawAction::PostPaint);
    }

    #[test]
    fn becoming_visible_consumes_hidden_allowance() {
        let state = WindowRedrawState::new(true);
        dirty(&state);
        assert_eq!(state.take_action(false, true), RedrawAction::Invalidate);
        dirty(&state);
        assert_eq!(state.take_action(false, false), RedrawAction::None);
    }

    #[test]
    fn failed_delivery_restores_hidden_redraw() {
        let state = WindowRedrawState::new(true);
        dirty(&state);
        assert_eq!(state.take_action(false, false), RedrawAction::PostPaint);
        state.restore_initial_hidden_redraw();
        assert_eq!(state.take_action(false, false), RedrawAction::PostPaint);
    }
}
