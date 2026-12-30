use crate::InstallerWindow;
use i_slint_core::{
    lengths::{LogicalPoint, LogicalRect, LogicalSize},
    partial_renderer::DirtyRegion,
    window::WindowInner,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::ComponentHandle;
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST},
    System::Threading::GetCurrentThreadId,
    UI::{
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            GetGUIThreadInfo, GetWindowRect, IsIconic, IsZoomed, SetWindowPos, GUITHREADINFO,
            SIZE_MAXIMIZED, SIZE_MINIMIZED, SIZE_RESTORED, SWP_NOACTIVATE, SWP_NOSIZE,
            SWP_NOZORDER, WM_NCDESTROY, WM_PAINT, WM_SIZE,
        },
    },
};

const REPAINT_SUBCLASS_ID: usize = 0x4D415849;

pub fn after_show(ui: &InstallerWindow) {
    if initialize_if_ready(ui).is_none() {
        // Winit may defer creating the native window until the event loop resumes.
        // Try once on that loop, before ordinary window interaction.
        let _ = ui.as_weak().upgrade_in_event_loop(|ui| {
            if ui.window().is_visible() {
                let _ = initialize_if_ready(&ui);
            }
        });
    }
}

fn native_hwnd(window: &slint::Window) -> Option<HWND> {
    let handle = window.window_handle();
    let raw = handle.window_handle().ok()?;
    match raw.as_raw() {
        RawWindowHandle::Win32(handle) => Some(HWND(handle.hwnd.get() as _)),
        _ => None,
    }
}

fn initialize_if_ready(ui: &InstallerWindow) -> Option<()> {
    let hwnd = native_hwnd(ui.window())?;
    install_restore_repaint(hwnd, ui.as_weak());
    fit_native_window(hwnd);
    Some(())
}

#[derive(Default)]
struct RestoreRepaint {
    minimized: bool,
    paint_pending: bool,
}

impl RestoreRepaint {
    fn on_message(&mut self, message: u32, parameter: u32) -> bool {
        match (message, parameter) {
            (WM_SIZE, SIZE_MINIMIZED) => {
                self.minimized = true;
                self.paint_pending = false;
                false
            }
            (WM_SIZE, SIZE_RESTORED | SIZE_MAXIMIZED) if self.minimized => {
                self.minimized = false;
                self.paint_pending = true;
                true
            }
            // Repeat once after Winit handles the first native paint on restore.
            (WM_PAINT, _) => std::mem::take(&mut self.paint_pending),
            _ => false,
        }
    }
}

struct RepaintSubclass {
    ui: slint::Weak<InstallerWindow>,
    restore: RestoreRepaint,
}

fn install_restore_repaint(hwnd: HWND, ui: slint::Weak<InstallerWindow>) {
    let state = Box::into_raw(Box::new(RepaintSubclass {
        ui,
        restore: RestoreRepaint::default(),
    }));
    // The HWND and this code run on Slint's GUI thread. Once registered, the
    // subclass owns the allocation until its WM_NCDESTROY notification.
    if !unsafe {
        SetWindowSubclass(
            hwnd,
            Some(restore_repaint_subclass),
            REPAINT_SUBCLASS_ID,
            state as usize,
        )
    }
    .as_bool()
    {
        unsafe { drop(Box::from_raw(state)) };
        log::warn!("Could not register the installer window's restore repaint callback");
    }
}

unsafe extern "system" fn restore_repaint_subclass(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    subclass_id: usize,
    data: usize,
) -> LRESULT {
    let state = data as *mut RepaintSubclass;
    if message == WM_NCDESTROY {
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(restore_repaint_subclass), subclass_id);
            drop(Box::from_raw(state));
            return DefSubclassProc(hwnd, message, wparam, lparam);
        }
    }

    // End the state borrow before forwarding, since native handling can call
    // this subclass again or destroy the window.
    let repaint = unsafe {
        let state = &mut *state;
        state
            .restore
            .on_message(message, wparam.0 as u32)
            .then(|| state.ui.clone())
    };
    let result = unsafe { DefSubclassProc(hwnd, message, wparam, lparam) };
    if let Some(ui) = repaint {
        let native_window = hwnd.0 as usize;
        let _ = ui.upgrade_in_event_loop(move |ui| {
            let window = ui.window();
            let hwnd = HWND(native_window as _);
            if window.is_visible()
                && native_hwnd(window) == Some(hwnd)
                && !unsafe { IsIconic(hwnd).as_bool() }
            {
                full_redraw(window);
            }
        });
    }
    result
}

fn full_redraw(window: &slint::Window) {
    let size = window.size().to_logical(window.scale_factor());
    if size.width <= 0.0 || size.height <= 0.0 {
        return;
    }
    let mut dirty = DirtyRegion::default();
    dirty.add_rect(LogicalRect::new(
        LogicalPoint::new(0.0, 0.0),
        LogicalSize::new(size.width, size.height),
    ));
    // Windows can clear the native surface while Slint retains its partial
    // rendering cache. Keep this bridge pinned to the same version as Slint.
    WindowInner::from_pub(window)
        .window_adapter()
        .renderer()
        .mark_dirty_region(dirty);
    window.request_redraw();
}

fn fit_native_window(hwnd: HWND) {
    let mut rect = RECT::default();
    let mut monitor = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let mut gui = GUITHREADINFO {
        cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        if IsIconic(hwnd).as_bool()
            || IsZoomed(hwnd).as_bool()
            || GetGUIThreadInfo(GetCurrentThreadId(), &mut gui).is_err()
            || gui.hwndMoveSize == hwnd
            || GetWindowRect(hwnd, &mut rect).is_err()
            || !GetMonitorInfoW(
                MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
                &mut monitor,
            )
            .as_bool()
        {
            return;
        }

        let fitted = fit_rect(rect, monitor.rcWork);
        if fitted == rect {
            return;
        }
        let width = fitted.right - fitted.left;
        let height = fitted.bottom - fitted.top;
        let mut flags = SWP_NOACTIVATE | SWP_NOZORDER;
        if width == rect.right - rect.left && height == rect.bottom - rect.top {
            flags |= SWP_NOSIZE;
        }
        let _ = SetWindowPos(hwnd, None, fitted.left, fitted.top, width, height, flags);
    }
}

// Both rectangles are in screen pixels and the window rectangle includes its frame.
fn fit_rect(rect: RECT, work: RECT) -> RECT {
    let work_width = work.right - work.left;
    let work_height = work.bottom - work.top;
    if work_width <= 0 || work_height <= 0 {
        return rect;
    }
    let width = (rect.right - rect.left).min(work_width);
    let height = (rect.bottom - rect.top).min(work_height);
    let left = rect.left.clamp(work.left, work.right - width);
    let top = rect.top.clamp(work.top, work.bottom - height);
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::platform::{
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
        Platform, PlatformError, WindowAdapter,
    };
    use std::{rc::Rc, time::Duration};

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn fits_clipped_startup_window_above_taskbar_without_resizing() {
        let work = rect(0, 0, 1024, 720);
        let original = rect(156, 157, 1132, 875);
        let fitted = rect(48, 2, 1024, 720);
        assert_eq!(fit_rect(original, work), fitted);
        assert_eq!(fit_rect(fitted, work), fitted);
    }

    #[test]
    fn bounds_oversize_window_on_monitor_with_negative_origin() {
        let work = rect(-1280, -900, -20, -40);
        assert_eq!(fit_rect(rect(-1300, -920, 120, 10), work), work);
    }

    #[test]
    fn redraws_only_on_restore_and_its_first_paint() {
        let mut state = RestoreRepaint::default();
        assert!(!state.on_message(WM_SIZE, SIZE_RESTORED));
        assert!(!state.on_message(WM_PAINT, 0));
        for restored_size in [SIZE_RESTORED, SIZE_MAXIMIZED] {
            assert!(!state.on_message(WM_SIZE, SIZE_MINIMIZED));
            assert!(!state.on_message(WM_PAINT, 0));
            assert!(state.on_message(WM_SIZE, restored_size));
            assert!(!state.on_message(WM_SIZE, restored_size));
            assert!(state.on_message(WM_PAINT, 0));
            assert!(!state.on_message(WM_PAINT, 0));
        }
    }

    #[test]
    fn minimizing_again_cancels_the_pending_paint() {
        let mut state = RestoreRepaint::default();
        assert!(!state.on_message(WM_SIZE, SIZE_MINIMIZED));
        assert!(state.on_message(WM_SIZE, SIZE_RESTORED));
        assert!(!state.on_message(WM_SIZE, SIZE_MINIMIZED));
        assert!(!state.on_message(WM_PAINT, 0));
        assert!(state.on_message(WM_SIZE, SIZE_RESTORED));
        assert!(state.on_message(WM_PAINT, 0));
    }

    #[test]
    fn full_redraw_recovers_a_cleared_reused_buffer() {
        struct Headless(Rc<MinimalSoftwareWindow>);
        impl Platform for Headless {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
                Ok(self.0.clone())
            }

            fn duration_since_start(&self) -> Duration {
                Duration::ZERO
            }
        }

        let adapter = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
        slint::platform::set_platform(Box::new(Headless(adapter.clone()))).unwrap();
        let ui = InstallerWindow::new().unwrap();
        ui.set_english(true);
        adapter.set_size(slint::LogicalSize::new(960.0, 680.0));
        ui.show().unwrap();
        let size = ui.window().size();
        let mut frame = vec![slint::Rgb8Pixel::default(); (size.width * size.height) as usize];
        assert!(adapter.draw_if_needed(|renderer| {
            renderer.render(&mut frame, size.width as usize);
        }));

        // Simulate the native surface losing its pixels while Slint still
        // regards the previous frame as current.
        let mut restored = vec![slint::Rgb8Pixel::default(); frame.len()];
        ui.window().request_redraw();
        assert!(adapter.draw_if_needed(|renderer| {
            renderer.render(&mut restored, size.width as usize);
        }));
        assert!(restored != frame, "the fixture retained the whole frame");

        full_redraw(ui.window());
        assert!(adapter.draw_if_needed(|renderer| {
            let damage = renderer.render(&mut restored, size.width as usize);
            assert_eq!(damage.bounding_box_size(), size);
        }));
        assert!(
            restored == frame,
            "the full repaint must restore every pixel"
        );
    }
}
