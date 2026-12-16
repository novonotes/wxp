//! In focus-based wheel mode, returning keyboard focus to the host also sends
//! wheel input to the host. Route only input over this WebView back to its
//! content without moving focus or intercepting the host's other windows.

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::UI::HiDpi::{
    LogicalToPhysicalPointForPerMonitorDPI, PhysicalToLogicalPointForPerMonitorDPI,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetFocus;
use windows_sys::Win32::UI::Input::{
    GetCurrentInputMessageSource, IMDT_UNAVAILABLE, INPUT_MESSAGE_SOURCE,
};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetParent, IsChild, PostMessageW, WM_MOUSEHWHEEL, WM_MOUSEWHEEL, WindowFromPoint,
};

pub(super) struct ParentWheel {
    parent: HWND,
    container: HWND,
}

impl ParentWheel {
    pub(super) fn install(container: HWND) -> Result<Self, &'static str> {
        // The wry container exists before WebView2 finishes initializing. Its
        // HWND distinguishes views sharing a parent without storing a Rust pointer.
        let parent = unsafe { GetParent(container) };
        if parent.is_null() {
            return Err("WebView container has no parent");
        }
        if unsafe { SetWindowSubclass(parent, Some(parent_proc), container as usize, 0) } == 0 {
            return Err("SetWindowSubclass failed");
        }
        Ok(Self { parent, container })
    }
}

impl Drop for ParentWheel {
    fn drop(&mut self) {
        // The host may already have destroyed the parent and its subclasses.
        unsafe { RemoveWindowSubclass(self.parent, Some(parent_proc), self.container as usize) };
    }
}

unsafe extern "system" fn parent_proc(
    parent: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    id: usize,
    _data: usize,
) -> LRESULT {
    if matches!(msg, WM_MOUSEWHEEL | WM_MOUSEHWHEEL)
        && unsafe { GetFocus() } == parent
        && is_device_input()
    {
        // Both screen coordinates are signed, including on secondary monitors.
        let point = POINT {
            x: i32::from(lparam as i16),
            y: i32::from((lparam >> 16) as i16),
        };
        let target = unsafe { WindowFromPoint(point) };
        if post_to_content(parent, id as HWND, target, msg, wparam, point) {
            return 0;
        }
    }
    unsafe { DefSubclassProc(parent, msg, wparam, lparam) }
}

fn post_to_content(
    parent: HWND,
    container: HWND,
    target: HWND,
    msg: u32,
    wparam: WPARAM,
    mut point: POINT,
) -> bool {
    // A host may have several views and native controls under the same parent.
    if unsafe { IsChild(container, target) } == 0 {
        return false;
    }

    // PostMessage passes the packed screen coordinates verbatim. Convert via
    // physical pixels because either window can be DPI-virtualized.
    if unsafe { LogicalToPhysicalPointForPerMonitorDPI(parent, &mut point) } == 0
        || unsafe { PhysicalToLogicalPointForPerMonitorDPI(target, &mut point) } == 0
    {
        return false;
    }
    let lparam = (point.x as u16 as LPARAM) | ((point.y as u16 as LPARAM) << 16);
    // Avoid synchronously re-entering the renderer on the host stack.
    unsafe { PostMessageW(target, msg, wparam, lparam) != 0 }
}

fn is_device_input() -> bool {
    // DefWindowProc can propagate an unhandled wheel message back to the parent.
    // Never forward that message again.
    let mut source = INPUT_MESSAGE_SOURCE {
        deviceType: IMDT_UNAVAILABLE,
        originId: 0,
    };
    unsafe {
        GetCurrentInputMessageSource(&mut source) != 0 && source.deviceType != IMDT_UNAVAILABLE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, MSG, PM_REMOVE, PeekMessageW, WS_CHILD, WS_POPUP,
    };
    use windows_sys::core::w;

    fn window(parent: HWND) -> HWND {
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                w!("STATIC"),
                null(),
                if parent.is_null() { WS_POPUP } else { WS_CHILD },
                if parent.is_null() { -30 } else { 0 },
                0,
                64,
                64,
                parent,
                null_mut(),
                null_mut(),
                null(),
            )
        };
        assert!(!hwnd.is_null());
        hwnd
    }

    #[test]
    fn dropping_one_view_keeps_the_other_parent_registration() {
        let parent = window(null_mut());
        let a = window(parent);
        let b = window(parent);
        let first = ParentWheel::install(a).unwrap();
        let second = ParentWheel::install(b).unwrap();
        drop(first);

        // Probe by removing the remaining registration. GetWindowSubclass
        // isn't exported by name on all versions of the common controls DLL.
        unsafe {
            assert_eq!(
                RemoveWindowSubclass(parent, Some(parent_proc), a as usize),
                0
            );
            assert_ne!(
                RemoveWindowSubclass(parent, Some(parent_proc), b as usize),
                0
            );
        }
        drop(second);
        unsafe { DestroyWindow(parent) };
    }

    #[test]
    fn forwards_original_wheel_only_to_own_content() {
        // Hidden windows exercise the actual Win32 hierarchy without moving
        // the cursor, taking focus, or changing the machine's wheel settings.
        let parent = window(null_mut());
        let container = window(parent);
        let content = window(window(container));
        let sibling = window(parent);
        let wparam = (120 << 16) | 0x0004; // One notch with Shift held.
        let point = POINT { x: -20, y: 30 };
        let lparam = (30 << 16) | 0xffec;

        for wheel in [WM_MOUSEWHEEL, WM_MOUSEHWHEEL] {
            assert!(!post_to_content(
                parent, container, sibling, wheel, wparam, point
            ));
            assert!(!post_to_content(
                parent, container, parent, wheel, wparam, point
            ));
            assert!(post_to_content(
                parent, container, content, wheel, wparam, point
            ));
            let mut msg: MSG = unsafe { std::mem::zeroed() };
            let next_wheel =
                |msg: &mut MSG| unsafe { PeekMessageW(msg, parent, wheel, wheel, PM_REMOVE) != 0 };
            assert!(next_wheel(&mut msg));
            assert_eq!(
                (msg.hwnd, msg.message, msg.wParam, msg.lParam),
                (content, wheel, wparam, lparam)
            );
            assert!(!next_wheel(&mut msg));
        }
        unsafe { DestroyWindow(parent) };
    }
}
