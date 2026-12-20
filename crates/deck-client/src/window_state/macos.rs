use anyhow::Context as _;
use gpui_kit::Window;
use objc2_app_kit::NSView;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

fn view(window: &Window) -> anyhow::Result<&NSView> {
    let handle = HasWindowHandle::window_handle(window)
        .map_err(|error| anyhow::anyhow!("getting the window handle: {error}"))?;
    let RawWindowHandle::AppKit(raw) = handle.as_raw() else {
        anyhow::bail!("expected an AppKit window");
    };
    // SAFETY: GPUI lends its live NSView on the AppKit main thread.
    Ok(unsafe { raw.ns_view.cast::<NSView>().as_ref() })
}

pub(super) fn minimized(window: &Window) -> anyhow::Result<bool> {
    Ok(view(window)?
        .window()
        .context("view is detached")?
        .isMiniaturized())
}

pub(crate) fn show_behind(window: &Window) -> anyhow::Result<()> {
    view(window)?
        .window()
        .context("view is detached")?
        .orderBack(None);
    Ok(())
}
