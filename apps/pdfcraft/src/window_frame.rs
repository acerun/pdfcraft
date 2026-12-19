//! Keeps the custom (integrated) title bar's undecorated window truly borderless on Windows
//! (#8845, #8793, #9040).
//!
//! winit 0.30 gives an undecorated window the `WS_CAPTION | WS_BORDER` styles and hides the
//! non-client area by spreading the client rect over it (`WM_NCCALCSIZE`). On some systems the
//! desktop compositor still reserves that frame for the window surface: the content is drawn
//! offset by the caption and border, leaving a black bar at the top, while the pointer keeps the
//! un-offset client coordinates, so a click lands above the control that is drawn under it.
//!
//! PhotoCraft (storytold/photocraft#2401, #2246), VectorCraft, FigCraft and DesignCraft fixed the
//! same symptom the same way: strip `WS_CAPTION`/`WS_BORDER` and have Windows recalculate the
//! frame. winit puts the styles back whenever it changes the window flags (maximize, restore,
//! ...), so the guard runs every frame; once they are gone it only reads the style.
//!
//! The Windows calls go through safe `winsafe` wrappers; the workspace forbids `unsafe`, and
//! winsafe cannot wrap a raw handle without it, so the window is found among the UI thread's
//! windows by its handle, as `window_placement` does.

use std::sync::Weak;

use winit::raw_window_handle::{HasWindowHandle as _, RawWindowHandle};
use winsafe::{HWND, HwndPlace, POINT, SIZE, co};

/// Cached window flags and physical size that can cause winit to re-apply Win32 frame styles.
type WindowFrameState = (bool, bool, bool, (u32, u32));

/// Initial frames after creation during which the style is re-verified even if state looks unchanged.
const INITIAL_SETTLE_FRAMES: u8 = 2;

/// Locate the window's [`HWND`] once among the UI thread's windows without `unsafe`, stopping
/// enumeration as soon as the matching handle is found.
fn find_hwnd(target: isize) -> Option<HWND> {
    let mut found = None;
    let _ = winsafe::EnumThreadWindows(winsafe::GetCurrentThreadId(), |hwnd| {
        if hwnd.ptr() as isize == target {
            found = Some(hwnd);
            return false;
        }
        true
    });
    found
}

/// Returns whether [`strip`] should run this frame and updates the cached state and settle counter.
fn should_strip(last_state: &mut Option<WindowFrameState>, settle_frames: &mut u8, state: WindowFrameState) -> bool {
    if *last_state != Some(state) {
        *last_state = Some(state);
        *settle_frames = (*settle_frames).max(1);
        return true;
    }
    if *settle_frames > 0 {
        *settle_frames = settle_frames.saturating_sub(1);
        return true;
    }
    false
}

/// A guard that keeps `window` borderless; call it once per frame on the UI thread. `None` when
/// the window's handle is not a Win32 one or cannot be located on the UI thread.
pub(super) fn guard(window: &std::sync::Arc<winit::window::Window>) -> Option<Box<dyn FnMut()>> {
    let RawWindowHandle::Win32(raw) = window.window_handle().ok()?.as_raw() else { return None };
    let hwnd = find_hwnd(raw.hwnd.get())?;
    let root: Weak<winit::window::Window> = std::sync::Arc::downgrade(window);
    let mut last_state: Option<WindowFrameState> = None;
    let mut settle_frames: u8 = INITIAL_SETTLE_FRAMES;
    let mut guard = move || {
        // The window is gone once the app is closing.
        let Some(window) = root.upgrade() else { return };
        let size = window.inner_size();
        let state = (window.is_maximized(), window.fullscreen().is_some(), window.is_decorated(), (size.width, size.height));
        if should_strip(&mut last_state, &mut settle_frames, state) {
            strip(&hwnd);
        }
    };
    guard();
    Some(Box::new(guard))
}

/// Removes `WS_CAPTION`/`WS_BORDER` and has Windows recalculate the frame. A no-op once they are
/// gone, so it is cheap to call every frame.
fn strip(hwnd: &HWND) {
    let style = hwnd.style();
    let without = borderless(style);
    if without.raw() == style.raw() {
        return;
    }
    hwnd.set_style(without);
    let _ = hwnd.SetWindowPos(
        HwndPlace::None,
        POINT::new(),
        SIZE::new(),
        co::SWP::FRAMECHANGED | co::SWP::NOMOVE | co::SWP::NOSIZE | co::SWP::NOZORDER | co::SWP::NOACTIVATE,
    );
}

/// `style` without the OS title bar and frame (`WS_CAPTION`, which already includes `WS_BORDER`).
/// The sizing border (`WS_THICKFRAME`) stays, so edge resizing and Aero snap keep working.
fn borderless(style: co::WS) -> co::WS {
    style & !(co::WS::CAPTION | co::WS::BORDER)
}

#[cfg(test)]
mod tests {
    use super::{INITIAL_SETTLE_FRAMES, borderless, should_strip};
    use winsafe::co;

    #[test]
    fn the_borderless_style_drops_the_caption_and_border_only() {
        // `WS_CAPTION` is 0x00c0_0000 and already contains `WS_BORDER` (0x0080_0000).
        let decorated = co::WS::CAPTION | co::WS::BORDER | co::WS::SYSMENU | co::WS::THICKFRAME | co::WS::MAXIMIZEBOX | co::WS::MINIMIZEBOX;
        let bare = borderless(decorated);
        assert!(!bare.has(co::WS::CAPTION), "caption gone");
        assert!(!bare.has(co::WS::BORDER), "border gone");
        assert!(bare.has(co::WS::THICKFRAME), "edge resizing kept");
        assert!(bare.has(co::WS::MAXIMIZEBOX) && bare.has(co::WS::SYSMENU), "window buttons kept");
        // Already borderless: unchanged, so the per-frame call does nothing.
        assert_eq!(bare.raw(), borderless(bare).raw());
    }

    #[test]
    fn steady_state_skips_strip_after_settle_and_retriggers_on_state_change() {
        let mut last = None;
        let mut settle = INITIAL_SETTLE_FRAMES;
        let normal = (false, false, false, (1440, 920));
        // Creation plus two settle frames strip, then steady-state frames skip.
        assert!(should_strip(&mut last, &mut settle, normal));
        assert!(should_strip(&mut last, &mut settle, normal));
        assert!(should_strip(&mut last, &mut settle, normal));
        assert!(!should_strip(&mut last, &mut settle, normal));
        assert!(!should_strip(&mut last, &mut settle, normal));
        // Maximizing retriggers immediately plus one settle frame, then returns to steady state.
        let maximized = (true, false, false, (1920, 1040));
        assert!(should_strip(&mut last, &mut settle, maximized));
        assert!(should_strip(&mut last, &mut settle, maximized));
        assert!(!should_strip(&mut last, &mut settle, maximized));
    }
}
