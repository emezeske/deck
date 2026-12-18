use ::windows::Win32::{
    System::{
        Com::{CoTaskMemFree, IDataObject},
        Ole::{DROPEFFECT_COPY, IDropSource},
    },
    UI::{
        Input::KeyboardAndMouse::{GetAsyncKeyState, ReleaseCapture, VK_LBUTTON},
        Shell::{
            BHID_DataObject, Common::ITEMIDLIST, SHCreateShellItemArrayFromIDLists, SHDoDragDrop,
            SHParseDisplayName,
        },
    },
};
use ::windows::core::HSTRING;
use gpui_kit::{App, FileDragPaths};
use gpui_kit::{Pixels, Point, Window, point, px};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

pub(super) fn left_pressed() -> bool {
    // SAFETY: VK_LBUTTON is a valid virtual key. Check the high bit only.
    unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0 }
}

struct ShellPath(*mut ITEMIDLIST);

impl Drop for ShellPath {
    fn drop(&mut self) {
        // SAFETY: Each path owns one allocation from SHParseDisplayName.
        unsafe { CoTaskMemFree(Some(self.0.cast())) };
    }
}

fn data(paths: &FileDragPaths) -> anyhow::Result<IDataObject> {
    let mut items = Vec::new();
    for (path, _) in paths.entries() {
        let mut item = ShellPath(std::ptr::null_mut());
        // SAFETY: The UTF-16 path and out pointer live through the call.
        unsafe {
            SHParseDisplayName(
                &HSTRING::from(path.as_os_str()),
                None,
                &raw mut item.0,
                0,
                None,
            )?;
        };
        items.push(item);
    }
    let pointers: Vec<_> = items.iter().map(|item| item.0.cast_const()).collect();
    // SAFETY: The PIDLs remain owned above until the Shell creates its
    // own data object. GPUI initializes OLE on this thread.
    unsafe {
        let array = SHCreateShellItemArrayFromIDLists(&pointers)?;
        Ok(array.BindToHandler(None, &BHID_DataObject)?)
    }
}

pub(super) fn start(paths: FileDragPaths, window: &mut Window, cx: &mut App) {
    cx.stop_active_drag(window);
    // The Shell pumps a nested event loop, including callbacks into Deck.
    // Return from GPUI's borrowed input callback before handing off.
    cx.spawn(async move |cx| {
        let result = (|| -> anyhow::Result<()> {
            let object = data(&paths)?;
            if left_pressed() {
                // SAFETY: The initiating window owns capture on this UI
                // thread. The Shell borrows the live object and supplies
                // a default drag source. Never offer destructive moves.
                unsafe {
                    ReleaseCapture()?;
                    SHDoDragDrop(None, &object, None::<&IDropSource>, DROPEFFECT_COPY)?;
                }
            }
            Ok(())
        })();
        if let Err(error) = result {
            cx.update(|cx| crate::show_error("Drag files", &error, cx));
        }
    })
    .detach();
}

#[test]
fn shell_exposes_the_actual_local_files_in_selection_order() {
    use ::windows::Win32::{
        System::{
            Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL},
            Ole::{CF_HDROP, OleInitialize, OleUninitialize, ReleaseStgMedium},
        },
        UI::Shell::{DragQueryFileW, HDROP},
    };
    let folder = tempfile::tempdir().unwrap();
    let paths = ["z test.txt", "aλ.txt"].map(|name| folder.path().join(name));
    for file in &paths {
        std::fs::write(file, "local").unwrap();
    }
    let files = FileDragPaths::new(paths.clone().map(|file| (file, false)));
    let format = FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0.unsigned_abs(),
    };
    // SAFETY: Initialize OLE on this test thread. Request only HDROP
    // data and release the medium and object before leaving the apartment.
    unsafe {
        OleInitialize(None).unwrap();
        let object = data(&files).unwrap();
        let mut medium = object.GetData(&raw const format).unwrap();
        let files = HDROP(medium.u.hGlobal.0);
        assert_eq!(DragQueryFileW(files, u32::MAX, None), 2);
        for (index, expected) in (0..).zip(paths) {
            let mut buffer = [0; 1024];
            let count = DragQueryFileW(files, index, Some(&mut buffer));
            assert_eq!(
                String::from_utf16(&buffer[..count as usize]).unwrap(),
                expected.to_str().unwrap()
            );
        }
        ReleaseStgMedium(&raw mut medium);
        drop(object);
        OleUninitialize();
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Pixel {
    x: i32,
    y: i32,
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetDesktopWindow() -> isize;
    fn ChildWindowFromPointEx(parent: isize, point: Pixel, flags: u32) -> isize;
    fn ClientToScreen(handle: isize, point: *mut Pixel) -> i32;
    fn ScreenToClient(handle: isize, point: *mut Pixel) -> i32;
}

fn handle(window: &Window) -> Option<isize> {
    match HasWindowHandle::window_handle(window).ok()?.as_raw() {
        RawWindowHandle::Win32(value) => Some(value.hwnd.get()),
        _ => None,
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "physical mouse coordinates fit the desktop and are rounded to pixels"
)]
pub(super) fn position(
    source: &Window,
    target: &Window,
    location: Point<Pixels>,
) -> Option<Point<Pixels>> {
    let from = handle(source)?;
    let to = handle(target)?;
    let mut physical = Pixel {
        x: (f32::from(location.x) * source.scale_factor()).round() as i32,
        y: (f32::from(location.y) * source.scale_factor()).round() as i32,
    };
    // WindowFromPoint sends WM_NCHITTEST synchronously, re-entering GPUI
    // while dispatching a drag. Query desktop z-order without messaging
    // any windows. Skip invisible, disabled and transparent windows.
    const SKIP: u32 = 1 | 2 | 4;
    // SAFETY: Both borrowed windows live throughout. The conversion APIs
    // update a single initialized POINT and do not retain its address.
    unsafe {
        if ClientToScreen(from, &raw mut physical) == 0
            || ChildWindowFromPointEx(GetDesktopWindow(), physical, SKIP) != to
            || ScreenToClient(to, &raw mut physical) == 0
        {
            return None;
        }
    }
    Some(point(
        px(physical.x as f32 / target.scale_factor()),
        px(physical.y as f32 / target.scale_factor()),
    ))
}
