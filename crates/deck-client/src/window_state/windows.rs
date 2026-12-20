use gpui_kit::Window;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Win32::Foundation::HWND;

fn handle(window: &Window) -> anyhow::Result<HWND> {
    let RawWindowHandle::Win32(raw) = HasWindowHandle::window_handle(window)
        .map_err(|error| anyhow::anyhow!("getting the window handle: {error}"))?
        .as_raw()
    else {
        anyhow::bail!("expected a Win32 window");
    };
    Ok(HWND(raw.hwnd.get() as _))
}

pub(super) fn minimized(window: &Window) -> anyhow::Result<bool> {
    let hwnd = handle(window)?;
    // SAFETY: the handle belongs to this live GPUI window.
    Ok(unsafe { windows::Win32::UI::WindowsAndMessaging::IsIconic(hwnd) }.as_bool())
}

pub(super) fn minimize(window: &Window) -> anyhow::Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{SW_SHOWMINNOACTIVE, ShowWindow};
    let hwnd = handle(window)?;
    // SAFETY: this live window belongs to the current UI thread. The
    // return value is prior visibility, not a success flag.
    unsafe { _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE) };
    Ok(())
}

pub(crate) fn show_behind(window: &Window) -> anyhow::Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_BOTTOM, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
    };
    let hwnd = handle(window)?;
    // SAFETY: GPUI owns the live window for the duration of this call.
    unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_BOTTOM),
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
        )?;
    }
    Ok(())
}
