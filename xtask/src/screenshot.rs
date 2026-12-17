//! `cargo xtask screenshot`: a PNG of the Deck client's window, for seeing
//! what it draws while developing it. The window is captured as it renders
//! itself, so it may be covered or unfocused. Images are scaled down to at
//! most `MAX_WIDTH` pixels wide, which an agent can read in one look.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{CommandResult, Outcome, UsageError, repo_root};

/// Wider images are scaled down: Claude refuses an image over 2000 pixels on
/// a side.
const MAX_WIDTH: u32 = 1900;

/// Time a window asked to redraw gets to present the new frame before it
/// is captured.
#[cfg(windows)]
const REDRAW_WAIT: std::time::Duration = std::time::Duration::from_millis(150);

pub(crate) fn run(arguments: &[String]) -> CommandResult {
    let (title, mut arguments) = crate::window_title_and_rest(arguments)?;
    let raise = take_flag(&mut arguments, "--raise");
    let output = match &arguments[..] {
        [] => default_path()?,
        [flag, path] if flag == "--out" => PathBuf::from(path),
        _ => {
            return Err(UsageError(
                "screenshot takes [--dev | --window <title>] [--raise] [--out <file.png>]"
                    .to_owned(),
            ));
        }
    };
    let image = capture(&title, raise)?;
    let image = scale_to_width(image, MAX_WIDTH);
    write_png(&output, &image)?;
    println!("{}", output.display());
    Ok(Outcome::Passed)
}

/// Takes `flag` out of the arguments, saying whether it was there.
pub(crate) fn take_flag(arguments: &mut Vec<String>, flag: &str) -> bool {
    let before = arguments.len();
    arguments.retain(|argument| argument != flag);
    arguments.len() != before
}

fn default_path() -> Result<PathBuf, UsageError> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| UsageError(format!("the system clock is before 1970: {error}")))?
        .as_millis();
    Ok(repo_root()
        .join("tmp")
        .join("screenshots")
        .join(format!("deck-{seconds}.png")))
}

/// Pixels as RGBA rows, top to bottom.
pub(crate) struct Image {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) rgba: Vec<u8>,
}

/// The whole factor a screenshot of a window this many pixels wide is
/// scaled down by, which `click` multiplies its point by.
#[cfg(windows)]
pub(crate) fn scale_factor(width: u32) -> u32 {
    width.div_ceil(MAX_WIDTH).max(1)
}

/// Box-filters the image down by a whole factor until it fits the width.
fn scale_to_width(image: Image, max_width: u32) -> Image {
    let factor = image.width.div_ceil(max_width);
    scale_down(image, factor)
}

/// Box-filters the image down by a whole factor: each `factor` by `factor`
/// block becomes one pixel, their average.
pub(crate) fn scale_down(image: Image, factor: u32) -> Image {
    if factor <= 1 {
        return image;
    }
    let width = image.width / factor;
    let height = image.height / factor;
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    let samples = factor * factor;
    for y in 0..height {
        for x in 0..width {
            let mut sums = [0_u32; 4];
            for dy in 0..factor {
                for dx in 0..factor {
                    let source = (((y * factor + dy) * image.width + x * factor + dx) * 4) as usize;
                    for (sum, value) in sums.iter_mut().zip(&image.rgba[source..source + 4]) {
                        *sum += u32::from(*value);
                    }
                }
            }
            rgba.extend(
                sums.iter()
                    .map(|sum| u8::try_from(sum / samples).unwrap_or(u8::MAX)),
            );
        }
    }
    Image {
        width,
        height,
        rgba,
    }
}

fn write_png(path: &Path, image: &Image) -> Result<(), UsageError> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).map_err(|error| {
            UsageError(format!("could not create {}: {error}", folder.display()))
        })?;
    }
    let file = std::fs::File::create(path)
        .map_err(|error| UsageError(format!("could not create {}: {error}", path.display())))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), image.width, image.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(&image.rgba))
        .map_err(|error| UsageError(format!("could not write {}: {error}", path.display())))
}

#[cfg(windows)]
fn capture(title: &str, raise: bool) -> Result<Image, UsageError> {
    use windows_sys::Win32::Foundation::RECT;
    use windows_sys::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleBitmap, CreateCompatibleDC,
        DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, RDW_INVALIDATE, RDW_UPDATENOW,
        RedrawWindow, ReleaseDC, SelectObject,
    };
    use windows_sys::Win32::Storage::Xps::PrintWindow;
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, GetWindowRect, PW_RENDERFULLCONTENT,
    };

    let wide_title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: plain Win32 calls on handles this function owns or looked up,
    // each checked before use; every GDI object made here is released on
    // every path below before returning.
    unsafe {
        // Window sizes in physical pixels, not the system's scaled ones. A
        // failure means the process already chose; the capture still works.
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let window = FindWindowW(std::ptr::null(), wide_title.as_ptr());
        if window.is_null() {
            return Err(UsageError(format!(
                "no window titled {title:?}: is the Deck client running?"
            )));
        }
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if GetWindowRect(window, &raw mut rect) == 0 {
            return Err(UsageError("could not read the window's size".to_owned()));
        }
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        if width <= 0 || height <= 0 {
            return Err(UsageError("the window has no size (minimized?)".to_owned()));
        }
        // Windows composes a covered window's new frames late, so its
        // capture can show the screen from before the host's last update.
        // A window other than the everyday Deck's, or that one with
        // `--raise`, goes above the rest, without the focus, while it is
        // captured, and back afterwards.
        let _raised = (raise || title != crate::EVERYDAY_WINDOW_TITLE).then(|| Raised::new(window));
        RedrawWindow(
            window,
            std::ptr::null(),
            std::ptr::null_mut(),
            RDW_INVALIDATE | RDW_UPDATENOW,
        );
        std::thread::sleep(REDRAW_WAIT);
        let screen = GetDC(std::ptr::null_mut());
        let memory = CreateCompatibleDC(screen);
        let bitmap = CreateCompatibleBitmap(screen, width, height);
        let previous = SelectObject(memory, bitmap);
        // PW_RENDERFULLCONTENT asks the window to render itself, which
        // captures a GPU-drawn window that BitBlt would show black.
        let printed = PrintWindow(window, memory, PW_RENDERFULLCONTENT);
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: u32::try_from(std::mem::size_of::<BITMAPINFOHEADER>()).unwrap_or(40),
                biWidth: width,
                // Negative: rows top to bottom.
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [std::mem::zeroed()],
        };
        let width = width.unsigned_abs();
        let height = height.unsigned_abs();
        let mut bgra = vec![0_u8; (width * height * 4) as usize];
        SelectObject(memory, previous);
        let copied = GetDIBits(
            memory,
            bitmap,
            0,
            height,
            bgra.as_mut_ptr().cast(),
            &raw mut info,
            DIB_RGB_COLORS,
        );
        DeleteObject(bitmap);
        DeleteDC(memory);
        ReleaseDC(std::ptr::null_mut(), screen);
        if printed == 0 || copied == 0 {
            return Err(UsageError(
                "Windows could not capture the window".to_owned(),
            ));
        }
        let mut rgba = bgra;
        // Windows gives BGRA with an undefined alpha; PNG wants RGBA.
        let (pixels, _) = rgba.as_chunks_mut::<4>();
        for pixel in pixels {
            pixel.swap(0, 2);
            pixel[3] = u8::MAX;
        }
        Ok(Image {
            width,
            height,
            rgba,
        })
    }
}

/// A window lifted above all others without the focus, which goes back
/// below the window that was above it when this is dropped.
#[cfg(windows)]
struct Raised {
    window: windows_sys::Win32::Foundation::HWND,
    above: windows_sys::Win32::Foundation::HWND,
}

#[cfg(windows)]
const QUIET_REORDER: u32 = windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOMOVE
    | windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOSIZE
    | windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE
    | windows_sys::Win32::UI::WindowsAndMessaging::SWP_NOOWNERZORDER;

#[cfg(windows)]
impl Raised {
    fn new(window: windows_sys::Win32::Foundation::HWND) -> Self {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GW_HWNDPREV, GetWindow, HWND_TOPMOST, SetWindowPos,
        };
        // SAFETY: reads and reorders a window handle just looked up; a
        // stale handle makes the calls fail, which leaves things as they were.
        unsafe {
            let above = GetWindow(window, GW_HWNDPREV);
            SetWindowPos(window, HWND_TOPMOST, 0, 0, 0, 0, QUIET_REORDER);
            Self { window, above }
        }
    }
}

#[cfg(windows)]
impl Drop for Raised {
    fn drop(&mut self) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{HWND_NOTOPMOST, SetWindowPos};
        // SAFETY: as in `new`.
        unsafe {
            SetWindowPos(self.window, HWND_NOTOPMOST, 0, 0, 0, 0, QUIET_REORDER);
            if !self.above.is_null() {
                SetWindowPos(self.window, self.above, 0, 0, 0, 0, QUIET_REORDER);
            }
        }
    }
}

/// Only the dev instance, on its private display: see `x11.rs` for why the
/// owner's own window is out of reach.
#[cfg(target_os = "linux")]
fn capture(title: &str, _raise: bool) -> Result<Image, UsageError> {
    crate::x11::capture(crate::instance::dev_display(title)?, title)
}

#[cfg(target_os = "macos")]
fn capture(title: &str, raise: bool) -> Result<Image, UsageError> {
    crate::macos::capture(title, raise)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn capture(_title: &str, _raise: bool) -> Result<Image, UsageError> {
    Err(UsageError(
        "screenshot is only built for Windows, Linux and macOS".to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_to_width_averages_whole_blocks() {
        // 4x2 image: two 2x2 blocks, black and white.
        let mut rgba = Vec::new();
        for _ in 0..2 {
            rgba.extend([
                0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255,
            ]);
        }
        let scaled = scale_to_width(
            Image {
                width: 4,
                height: 2,
                rgba,
            },
            2,
        );
        assert_eq!((scaled.width, scaled.height), (2, 1));
        assert_eq!(scaled.rgba, vec![0, 0, 0, 255, 255, 255, 255, 255]);
    }
}
