//! Windows composes covered windows for Alt-Tab, previews and screen capture and doesn't tell a
//! window that others hide all of it. So the vsync thread looks for itself, and a covered window
//! gets frames only often enough to keep those pictures fresh.

use std::time::Duration;

use gpui_scheduler::Instant;
use smallvec::{SmallVec, smallvec};
use windows::Win32::{
    Foundation::{HWND, RECT},
    Graphics::{
        Dwm::{
            DWM_SYSTEMBACKDROP_TYPE, DWMSBT_TRANSIENTWINDOW, DWMWA_SYSTEMBACKDROP_TYPE,
            DwmGetWindowAttribute,
        },
        Gdi::{GetWindowRgnBox, RGN_ERROR},
    },
    UI::WindowsAndMessaging::{
        GW_HWNDPREV, GWL_EXSTYLE, GetClassNameW, GetForegroundWindow, GetLayeredWindowAttributes,
        GetSystemMetrics, GetWindow, GetWindowLongPtrW, GetWindowRect, LWA_ALPHA, LWA_COLORKEY,
        SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
        WINDOW_EX_STYLE, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT,
    },
};
use windows::core::{PCWSTR, w};

use super::{WINDOW_CLASS_NAME, is_cloaked, is_shown_and_not_minimized, visible_frame_rect};

/// How often to look whether a window that wants to draw is covered. An uncovered window shows
/// its last frame for this long at most. Activating it doesn't wait.
pub(crate) const COVER_CHECK_INTERVAL: Duration = Duration::from_millis(200);

/// The shortest time between two frames of a covered window.
const COVERED_FRAME_INTERVAL: Duration = Duration::from_secs(1);

/// Limits the frame rate of a window while others cover it.
#[derive(Default)]
pub(super) struct CoverLimit {
    covered: bool,
    checked_at: Option<Instant>,
    last_frame_at: Option<Instant>,
}

impl CoverLimit {
    /// Whether the frame that the window asked for can wait because nobody would see it.
    pub(super) fn delays_frame(&mut self, hwnd: HWND, now: Instant) -> bool {
        let is_recent = |at: Option<Instant>, interval| {
            at.is_some_and(|at| now.saturating_duration_since(at) < interval)
        };
        if !is_recent(self.checked_at, COVER_CHECK_INTERVAL) {
            self.checked_at = Some(now);
            self.covered = is_covered(hwnd);
        }
        self.covered && is_recent(self.last_frame_at, COVERED_FRAME_INTERVAL)
    }

    pub(super) fn frame_requested(&mut self, now: Instant) {
        self.last_frame_at = Some(now);
    }

    /// Forgets what the last look found. Returns whether the window was covered.
    pub(super) fn uncover(&mut self) -> bool {
        self.checked_at = None;
        std::mem::take(&mut self.covered)
    }
}

/// A window whose uncovered part consists of more rectangles counts as visible.
const MAX_RECTS: usize = 32;

/// Another thread can move a window through the stack while it is walked. This ends the walk.
const MAX_WINDOWS_IN_FRONT: usize = 4096;

/// Whether opaque windows in front of `hwnd` hide all of it.
///
/// Windows that may let others shine through don't count as opaque if they can be recognized. The
/// round corners of windows are ignored.
fn is_covered(hwnd: HWND) -> bool {
    // SAFETY: This query takes no arguments.
    if unsafe { GetForegroundWindow() } == hwnd {
        return false;
    }
    let Some(frame) = frame(hwnd).and_then(|frame| intersection(&frame, &virtual_screen())) else {
        return false;
    };
    let mut uncovered: SmallVec<[RECT; 8]> = smallvec![frame];
    let mut window = hwnd;
    // `EnumWindows` would first copy the handles of all windows, which takes longer than the walk.
    for _ in 0..MAX_WINDOWS_IN_FRONT {
        // SAFETY: This query takes a window handle and fails when the window is gone.
        let Ok(in_front) = (unsafe { GetWindow(window, GW_HWNDPREV) }) else {
            return false;
        };
        window = in_front;
        // The windows of other programs must not change what the tests see.
        #[cfg(test)]
        if !tests::is_own_window(window) {
            continue;
        }
        let Some(cover) = opaque_frame(window, &uncovered) else {
            continue;
        };
        uncovered = uncovered
            .iter()
            .flat_map(|rect| without(rect, &cover))
            .collect();
        if uncovered.is_empty() {
            return true;
        }
        if uncovered.len() > MAX_RECTS {
            return false;
        }
    }
    false
}

/// The frame of a window that hides some of `rects`.
fn opaque_frame(hwnd: HWND, rects: &[RECT]) -> Option<RECT> {
    let overlaps = |cover: &RECT| rects.iter().any(|rect| intersection(rect, cover).is_some());
    if !is_shown_and_not_minimized(hwnd) {
        return None;
    }
    // Most windows are out already here, before the slower questions to the compositor.
    let mut bounds = RECT::default();
    // SAFETY: The rectangle outlives the call.
    unsafe { GetWindowRect(hwnd, &mut bounds) }.ok()?;
    if !overlaps(&bounds) || !is_opaque(hwnd) || is_cloaked(hwnd) {
        return None;
    }
    // Unlike the bounds this is without the invisible borders that a window is resized with.
    frame(hwnd).filter(overlaps)
}

/// Whether nothing behind the window can be seen through it.
pub(super) fn is_opaque(hwnd: HWND) -> bool {
    // SAFETY: These queries take a window handle and buffers that outlive the calls.
    unsafe {
        let style = WINDOW_EX_STYLE(GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32);
        // Overlays of the system and of other programs have these styles.
        if style.0 & (WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE).0 != 0 {
            return false;
        }
        if style.contains(WS_EX_LAYERED) {
            let (mut alpha, mut flags) = (0, Default::default());
            // This fails for layered windows with an alpha channel.
            let attributes =
                GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut flags));
            if attributes.is_err()
                || flags.contains(LWA_COLORKEY)
                || (flags.contains(LWA_ALPHA) && alpha != u8::MAX)
            {
                return false;
            }
        }
        // Without a region of its own a window is a whole rectangle.
        if GetWindowRgnBox(hwnd, &mut RECT::default()) != RGN_ERROR {
            return false;
        }
        // Acrylic shows a blurred picture of what is behind.
        let mut backdrop = DWM_SYSTEMBACKDROP_TYPE::default();
        let has_backdrop = DwmGetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            (&raw mut backdrop).cast(),
            size_of_val(&backdrop) as u32,
        );
        if has_backdrop.is_ok() && backdrop == DWMSBT_TRANSIENTWINDOW {
            return false;
        }
        // GPUI windows and the panels of the system can be transparent without a style that
        // says so.
        let mut class = [0; 64];
        let length = GetClassNameW(hwnd, &mut class) as usize;
        let is_class = |name: PCWSTR| name.as_wide() == &class[..length];
        !is_class(WINDOW_CLASS_NAME) && !is_class(w!("Windows.UI.Core.CoreWindow"))
    }
}

fn frame(hwnd: HWND) -> Option<RECT> {
    visible_frame_rect(hwnd).ok().or_else(|| {
        let mut rect = RECT::default();
        // SAFETY: The rectangle outlives the call.
        unsafe { GetWindowRect(hwnd, &mut rect) }
            .ok()
            .map(|()| rect)
    })
}

/// The smallest rectangle around all displays.
fn virtual_screen() -> RECT {
    // SAFETY: These queries take no pointers.
    let [left, top, width, height] = [
        SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
        SM_CXVIRTUALSCREEN,
        SM_CYVIRTUALSCREEN,
    ]
    .map(|metric| unsafe { GetSystemMetrics(metric) });
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

fn intersection(a: &RECT, b: &RECT) -> Option<RECT> {
    let rect = RECT {
        left: a.left.max(b.left),
        top: a.top.max(b.top),
        right: a.right.min(b.right),
        bottom: a.bottom.min(b.bottom),
    };
    (rect.left < rect.right && rect.top < rect.bottom).then_some(rect)
}

/// What is left of `rect` around `cover`.
fn without(rect: &RECT, cover: &RECT) -> SmallVec<[RECT; 4]> {
    let Some(hidden) = intersection(rect, cover) else {
        return smallvec![*rect];
    };
    let above = RECT {
        bottom: hidden.top,
        ..*rect
    };
    let below = RECT {
        top: hidden.bottom,
        ..*rect
    };
    let beside = RECT {
        top: hidden.top,
        bottom: hidden.bottom,
        ..*rect
    };
    let left = RECT {
        right: hidden.left,
        ..beside
    };
    let right = RECT {
        left: hidden.right,
        ..beside
    };
    [above, below, left, right]
        .into_iter()
        .filter(|rect| rect.left < rect.right && rect.top < rect.bottom)
        .collect()
}

#[cfg(test)]
pub(super) mod tests {
    use anyhow::{Result, ensure};
    use windows::Win32::{
        Foundation::COLORREF,
        Graphics::{
            Dwm::{DWMSBT_MAINWINDOW, DWMWA_CLOAK, DwmSetWindowAttribute},
            Gdi::{CreateRectRgn, SetWindowRgn},
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, GetWindowThreadProcessId, HWND_BOTTOM, HWND_TOP,
            LAYERED_WINDOW_ATTRIBUTES_FLAGS, SHOW_WINDOW_CMD, SW_HIDE, SW_SHOWMINNOACTIVE,
            SW_SHOWNA, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
            SetLayeredWindowAttributes, SetWindowPos, ShowWindow, WS_POPUP,
        },
    };

    use super::*;

    pub(super) fn is_own_window(hwnd: HWND) -> bool {
        let mut process = 0;
        // SAFETY: The process id outlives the call.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut process)) };
        process == std::process::id()
    }

    /// A plain window in front of all others, gone when dropped.
    pub(crate) struct Cover(HWND);

    impl Cover {
        pub(crate) fn new(rect: RECT) -> Result<Self> {
            Self::with_style(rect, WINDOW_EX_STYLE::default())
        }

        fn with_style(rect: RECT, style: WINDOW_EX_STYLE) -> Result<Self> {
            // SAFETY: The class belongs to the system, and the window to this thread.
            let cover = Self(unsafe {
                CreateWindowExW(
                    style,
                    w!("STATIC"),
                    None,
                    WS_POPUP,
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    None,
                    None,
                    None,
                    None,
                )?
            });
            cover.show(SW_SHOWNA);
            cover.stack(HWND_TOP)?;
            Ok(cover)
        }

        fn show(&self, command: SHOW_WINDOW_CMD) {
            // SAFETY: The window belongs to this thread.
            unsafe {
                let _ = ShowWindow(self.0, command);
            }
        }

        fn stack(&self, position: HWND) -> Result<()> {
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
            // SAFETY: The window belongs to this thread.
            unsafe { SetWindowPos(self.0, Some(position), 0, 0, 0, 0, flags)? };
            Ok(())
        }
    }

    impl Drop for Cover {
        fn drop(&mut self) {
            // SAFETY: The window belongs to this thread.
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn a_window_is_covered_while_others_hide_all_of_it() -> Result<()> {
        let _desktop = crate::window::tests::private_desktop()?;
        let window = Cover::new(rect(100, 100, 300, 200))?;
        ensure!(!is_covered(window.0), "alone");

        let left = Cover::new(rect(90, 90, 200, 210))?;
        ensure!(!is_covered(window.0), "the right half is in view");
        let right = Cover::new(rect(200, 90, 299, 210))?;
        ensure!(!is_covered(window.0), "one column is in view");
        let column = Cover::new(rect(299, 100, 300, 200))?;
        ensure!(is_covered(window.0), "three windows hide it together");
        ensure!(!is_covered(column.0), "the frontmost window");

        column.show(SW_HIDE);
        ensure!(!is_covered(window.0), "a hidden window covers nothing");
        column.show(SW_SHOWMINNOACTIVE);
        ensure!(!is_covered(window.0), "nor does a minimized one");
        column.show(SW_SHOWNOACTIVATE);
        ensure!(is_covered(window.0), "shown again");
        right.stack(HWND_BOTTOM)?;
        ensure!(!is_covered(window.0), "a window behind covers nothing");
        right.stack(HWND_TOP)?;
        ensure!(is_covered(window.0), "in front again");
        drop(left);
        ensure!(!is_covered(window.0), "a closed window covers nothing");
        Ok(())
    }

    #[test]
    fn the_part_of_a_window_outside_the_displays_needs_no_cover() -> Result<()> {
        let _desktop = crate::window::tests::private_desktop()?;
        let screen = virtual_screen();
        let (x, y) = (screen.left, screen.top);
        let window = Cover::new(rect(x - 100, y, x + 100, y + 100))?;
        ensure!(!is_covered(window.0));
        let _cover = Cover::new(rect(x, y, x + 100, y + 100))?;
        ensure!(is_covered(window.0));
        let outside = Cover::new(rect(x - 100, y, x, y + 100))?;
        ensure!(!is_covered(outside.0), "nothing of it could be covered");
        Ok(())
    }

    #[test]
    fn windows_that_may_be_transparent_cover_nothing() -> Result<()> {
        let _desktop = crate::window::tests::private_desktop()?;
        let bounds = rect(100, 100, 300, 200);
        let window = Cover::new(bounds)?;
        let is_covered_by = |style, change: &dyn Fn(HWND) -> Result<()>| {
            let cover = Cover::with_style(bounds, style)?;
            change(cover.0)?;
            anyhow::Ok(is_covered(window.0))
        };
        let layered = |alpha, flags: LAYERED_WINDOW_ATTRIBUTES_FLAGS| {
            is_covered_by(WS_EX_LAYERED, &move |hwnd| {
                // SAFETY: The window belongs to this thread.
                unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), alpha, flags)? };
                Ok(())
            })
        };

        ensure!(is_covered_by(WINDOW_EX_STYLE::default(), &|_| Ok(()))?);
        for style in [WS_EX_TRANSPARENT, WS_EX_TOOLWINDOW, WS_EX_NOACTIVATE] {
            ensure!(!is_covered_by(style, &|_| Ok(()))?, "style {style:?}");
        }

        ensure!(layered(255, LWA_ALPHA)?, "an opaque layered window");
        ensure!(!layered(254, LWA_ALPHA)?, "alpha");
        ensure!(!layered(255, LWA_ALPHA | LWA_COLORKEY)?, "color key");
        ensure!(
            !is_covered_by(WS_EX_LAYERED, &|_| Ok(()))?,
            "a layered window without attributes"
        );

        let has_region = is_covered_by(WINDOW_EX_STYLE::default(), &|hwnd| {
            // SAFETY: The window belongs to this thread and takes over the region.
            let set = unsafe { SetWindowRgn(hwnd, Some(CreateRectRgn(0, 0, 200, 50)), false) };
            ensure!(set != 0);
            Ok(())
        })?;
        ensure!(!has_region, "a window with a region");

        // Both attributes are 32 bits wide.
        let has_attribute = |attribute, value: i32| {
            is_covered_by(WINDOW_EX_STYLE::default(), &move |hwnd| {
                let size = size_of_val(&value) as u32;
                // SAFETY: The window belongs to this thread, and the value outlives the call.
                unsafe {
                    DwmSetWindowAttribute(hwnd, attribute, (&raw const value).cast(), size)?;
                }
                Ok(())
            })
        };
        ensure!(!has_attribute(DWMWA_CLOAK, 1)?, "a cloaked window");
        // Windows 11 22H2 introduced this attribute.
        if crate::util::windows_build_number() >= 22621 {
            let backdrop =
                |kind: DWM_SYSTEMBACKDROP_TYPE| has_attribute(DWMWA_SYSTEMBACKDROP_TYPE, kind.0);
            ensure!(!backdrop(DWMSBT_TRANSIENTWINDOW)?, "acrylic");
            ensure!(
                backdrop(DWMSBT_MAINWINDOW)?,
                "Mica shows only the wallpaper"
            );
        }
        Ok(())
    }

    #[test]
    fn what_a_cover_leaves_is_everything_around_it() {
        let whole = rect(0, 0, 10, 10);
        assert_eq!(
            without(&whole, &rect(2, 3, 7, 8)).as_slice(),
            [
                rect(0, 0, 10, 3),
                rect(0, 8, 10, 10),
                rect(0, 3, 2, 8),
                rect(7, 3, 10, 8),
            ]
        );
        assert_eq!(without(&whole, &rect(10, 0, 20, 10)).as_slice(), [whole]);
        assert!(without(&whole, &whole).is_empty());
    }
}
