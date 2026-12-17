//! The screenshot, clicks and typing done on a Deck window under macOS.
//!
//! The window is found in the window server's list by its title, and only
//! among windows a `deck-client` process owns, so a Finder window or a
//! document that happens to be named "Deck" is never touched. The capture is
//! `screencapture -l`, which asks the window server for that one window's
//! contents. Input is posted with `CGEventPostToPid` straight into the
//! client's event queue: it never goes through the window server's routing,
//! so the real pointer stays where it is and no other app sees the events.
//!
//! A window that is completely covered does not draw: GPUI stops a window's
//! display link while macOS reports it occluded. A capture of it would show
//! an old frame, and a click would be hit-tested against that old frame, so
//! a menu it opened would never be laid out to click on. So when the dev
//! instance's window is completely covered, a command raises it, and the
//! focus goes back to the app that had it a few seconds after the last
//! command (the owner chose this over leaving the window uncovered; `uncover`
//! says why not after each command). The everyday Deck is raised only with
//! `--raise`, for when the owner is not using Deck: without it, a command on
//! it while it is covered or inactive is an error.
//!
//! macOS gates all of this on the privacy settings of the app this command
//! runs under (the terminal or editor): Screen Recording for the capture and
//! for reading other programs' window titles, Accessibility for posting
//! events and raising a window. Each is checked first with a preflight call,
//! which never shows a prompt, and a missing one is an error naming it.
//!
//! Coordinates are points, the unit macOS positions windows and events in:
//! the capture, taken at the display's backing scale (two pixels per point
//! on a Retina screen), is box-filtered down to one pixel per point, so a
//! screenshot's pixel is the point `click` takes.

use std::ffi::{c_char, c_void};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use crate::screenshot::{Image, scale_down};
use crate::{DEV_WINDOW_TITLE, UsageError, repo_root};

/// Time between the events of one gesture, as on Windows and Linux: long
/// enough for the client to handle each in order, short enough that two
/// clicks are a double click.
const STEP: Duration = Duration::from_millis(30);

/// How long a raised window may take to come out from under the others.
const RAISE_TIMEOUT: Duration = Duration::from_secs(3);

/// Time for a window that has just become visible to draw: GPUI restarts
/// its display link on the occlusion change and draws on the next frames.
const DRAW_SETTLE: Duration = Duration::from_millis(300);

/// How long a raised dev window stays in front after the last command that
/// acted on it: long enough to bridge the commands of one step (an agent's
/// click, type and screenshot), short enough that the owner gets the focus
/// back soon after.
const RAISED_GRACE: Duration = Duration::from_secs(3);

/// The longest a restorer runs, however often commands keep the window
/// raised, so a runaway loop of commands cannot hold the focus for good.
const RESTORER_LIFETIME: Duration = Duration::from_mins(30);

/// Spacing of the points sampled to decide whether any part of a window is
/// visible. A sliver thinner than this can be missed, which only means the
/// window is raised when it did not strictly need to be.
const COVERAGE_STEP: f64 = 8.0;

/// The process name the windows must belong to.
const CLIENT_PROCESS: &str = "deck-client";

/// macOS virtual key codes (`kVK_*` in Carbon's `Events.h`).
const RETURN: u16 = 36;
const TAB: u16 = 48;
const ESCAPE: u16 = 53;

/// The keys `type` spells in braces: the same names as on Linux, with each
/// key's virtual key code and the character `AppKit` gives that key's event
/// (`NSUpArrowFunctionKey` and its siblings for the arrows). The character
/// is attached to the event because one created from a key code alone, with
/// a private event source, carries none.
const NAMED_KEYS: [(&str, u16, char); 10] = [
    ("{enter}", RETURN, '\r'),
    ("{escape}", ESCAPE, '\u{1b}'),
    ("{tab}", TAB, '\t'),
    ("{backspace}", 51, '\u{7f}'),
    ("{left}", 123, '\u{f702}'),
    ("{right}", 124, '\u{f703}'),
    ("{down}", 125, '\u{f701}'),
    ("{up}", 126, '\u{f700}'),
    ("{pageup}", 116, '\u{f72c}'),
    ("{pagedown}", 121, '\u{f72d}'),
];

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct CgPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct CgSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct CgRect {
    origin: CgPoint,
    size: CgSize,
}

impl CgRect {
    fn contains(&self, point: CgPoint) -> bool {
        point.x >= self.origin.x
            && point.y >= self.origin.y
            && point.x < self.origin.x + self.size.width
            && point.y < self.origin.y + self.size.height
    }
}

type CfTypeRef = *const c_void;

/// `kCGWindowListExcludeDesktopElements`: every window but the desktop's,
/// including covered ones and those on other Spaces.
const WINDOW_LIST_EXCLUDE_DESKTOP: u32 = 1 << 4;
/// `kCGWindowListOptionOnScreenAboveWindow`: the on-screen windows in front
/// of the one named.
const WINDOW_LIST_ABOVE: u32 = 1 << 1;
/// `kCGDockWindowLevel`. The Dock's window spans the whole screen but is
/// transparent outside the Dock, and the menu bar and other system layers
/// sit above it; only the windows below it (normal, floating and modal
/// ones) count as covering Deck.
const DOCK_WINDOW_LEVEL: i64 = 20;
/// `kCFNumberSInt64Type`.
const CF_NUMBER_SINT64: isize = 4;
/// `kCFNumberDoubleType`.
const CF_NUMBER_DOUBLE: isize = 13;
/// `kCFStringEncodingUTF8`.
const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
/// `kCGEventSourceStatePrivate`: a source with its own modifier state, so
/// the events carry no Shift or Command the owner happens to be holding.
const EVENT_SOURCE_STATE_PRIVATE: i32 = -1;
/// `CGEventType` values.
const LEFT_MOUSE_DOWN: u32 = 1;
const LEFT_MOUSE_UP: u32 = 2;
const RIGHT_MOUSE_DOWN: u32 = 3;
const RIGHT_MOUSE_UP: u32 = 4;
const MOUSE_MOVED: u32 = 5;
/// `CGMouseButton` values.
const BUTTON_LEFT: u32 = 0;
const BUTTON_RIGHT: u32 = 1;
/// `kCGMouseEventClickState`: the click count, which tells `AppKit` a
/// double click from two single clicks.
const FIELD_CLICK_STATE: u32 = 1;
/// The window a mouse event is for. Undocumented: it is the field the
/// window server fills in when it routes an event, and `AppKit` dispatches
/// a mouse event to that window. A posted event skips the routing, and
/// without it `AppKit` receives the event but hands it to no window. (The
/// documented `kCGMouseEventWindowUnderMousePointer` fields, 91 and 92, do
/// not do this; that was tried.)
const FIELD_WINDOW: u32 = 51;
/// `dlsym`'s `RTLD_DEFAULT`: search every image the process has loaded.
const RTLD_DEFAULT: *mut c_void = -2_isize as *mut c_void;
/// `kAXErrorSuccess`.
const AX_SUCCESS: i32 = 0;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: CfTypeRef;
    fn CFRelease(object: CfTypeRef);
    fn CFGetTypeID(object: CfTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFDataGetTypeID() -> usize;
    fn CFDataGetBytePtr(data: CfTypeRef) -> *const u8;
    fn CFArrayGetCount(array: CfTypeRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CfTypeRef, index: isize) -> CfTypeRef;
    fn CFDictionaryGetValue(dictionary: CfTypeRef, key: CfTypeRef) -> CfTypeRef;
    fn CFNumberGetValue(number: CfTypeRef, kind: isize, value: *mut c_void) -> u8;
    fn CFStringCreateWithBytes(
        allocator: CfTypeRef,
        bytes: *const u8,
        length: isize,
        encoding: u32,
        external_representation: u8,
    ) -> CfTypeRef;
    fn CFStringGetLength(string: CfTypeRef) -> isize;
    fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
    fn CFStringGetCString(string: CfTypeRef, buffer: *mut c_char, size: isize, encoding: u32)
    -> u8;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    static kCGWindowNumber: CfTypeRef;
    static kCGWindowOwnerPID: CfTypeRef;
    static kCGWindowName: CfTypeRef;
    static kCGWindowBounds: CfTypeRef;
    static kCGWindowLayer: CfTypeRef;
    static kCGWindowAlpha: CfTypeRef;
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGPreflightPostEventAccess() -> bool;
    fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> CfTypeRef;
    fn CGRectMakeWithDictionaryRepresentation(dictionary: CfTypeRef, rect: *mut CgRect) -> bool;
    fn CGGetActiveDisplayList(capacity: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayBounds(display: u32) -> CgRect;
    fn CGEventSourceCreate(state: i32) -> CfTypeRef;
    fn CGEventCreateMouseEvent(
        source: CfTypeRef,
        kind: u32,
        location: CgPoint,
        button: u32,
    ) -> CfTypeRef;
    fn CGEventCreateKeyboardEvent(source: CfTypeRef, key: u16, down: bool) -> CfTypeRef;
    fn CGEventKeyboardSetUnicodeString(event: CfTypeRef, length: usize, string: *const u16);
    fn CGEventSetIntegerValueField(event: CfTypeRef, field: u32, value: i64);
    fn CGEventSetFlags(event: CfTypeRef, flags: u64);
    fn CGEventSetLocation(event: CfTypeRef, location: CgPoint);
    fn CGEventCreateScrollWheelEvent2(
        source: CfTypeRef,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> CfTypeRef;
    fn CGEventPostToPid(pid: i32, event: CfTypeRef);
}

/// `kUCKeyActionDown`.
const UC_KEY_ACTION_DOWN: u16 = 0;

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    static kTISPropertyUnicodeKeyLayoutData: CfTypeRef;
    fn TISCopyCurrentKeyboardLayoutInputSource() -> CfTypeRef;
    fn TISGetInputSourceProperty(source: CfTypeRef, key: CfTypeRef) -> CfTypeRef;
    fn LMGetKbdType() -> u8;
    fn UCKeyTranslate(
        layout: *const c_void,
        key: u16,
        action: u16,
        modifier_state: u32,
        keyboard_type: u32,
        options: u32,
        dead_key_state: *mut u32,
        capacity: usize,
        length: *mut usize,
        text: *mut u16,
    ) -> i32;
}

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXUIElementCreateApplication(pid: i32) -> CfTypeRef;
    fn AXUIElementCopyAttributeValue(
        element: CfTypeRef,
        attribute: CfTypeRef,
        value: *mut CfTypeRef,
    ) -> i32;
    fn AXUIElementSetAttributeValue(
        element: CfTypeRef,
        attribute: CfTypeRef,
        value: CfTypeRef,
    ) -> i32;
    fn AXUIElementPerformAction(element: CfTypeRef, action: CfTypeRef) -> i32;
}

// libSystem, which every program links: libproc and the dynamic loader.
unsafe extern "C" {
    fn proc_name(pid: i32, buffer: *mut c_void, size: u32) -> i32;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

// The Objective-C runtime, for `NSWorkspace`. `objc_msgSend` is declared
// without a signature: each call casts it to the method's own.
#[link(name = "objc")]
unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> *mut c_void;
    fn sel_registerName(name: *const c_char) -> *mut c_void;
    fn objc_msgSend();
}

// Linked so that `objc_getClass` finds `NSWorkspace`.
#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

/// `CGEventSetWindowLocation`: where in its window a mouse event falls, in
/// points from the window frame's top-left corner. Undocumented, and looked
/// up when used rather than linked, so that its absence fails only `click`
/// and says so. Without it, an event sent to a window (`FIELD_WINDOW`)
/// lands at the window's corner whatever its screen position says.
type SetWindowLocation = unsafe extern "C" fn(event: CfTypeRef, location: CgPoint);

/// A Core Foundation object this code owns (from a Create or Copy call),
/// released when dropped.
struct Owned(CfTypeRef);

impl Owned {
    fn new(object: CfTypeRef, what: &str) -> Result<Self, UsageError> {
        if object.is_null() {
            return Err(UsageError(format!("macOS could not create {what}")));
        }
        Ok(Self(object))
    }

    /// A `CFString` of `text`.
    fn string(text: &str) -> Result<Self, UsageError> {
        let length = isize::try_from(text.len())
            .map_err(|_| UsageError("a string too long for macOS".to_owned()))?;
        // SAFETY: the bytes are valid UTF-8 for the length passed, and the
        // call copies them.
        let string = unsafe {
            CFStringCreateWithBytes(
                std::ptr::null(),
                text.as_ptr(),
                length,
                CF_STRING_ENCODING_UTF8,
                0,
            )
        };
        Self::new(string, "a string")
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: `new` took a non-null object from a Create or Copy call,
        // whose one reference this value owns and releases exactly once.
        unsafe { CFRelease(self.0) };
    }
}

/// A Deck client window: the window server's id for it, its owner's
/// process id, and its frame in global points from the top-left corner of
/// the main display.
#[derive(Debug)]
struct Window {
    id: u32,
    pid: i32,
    bounds: CgRect,
}

/// Reads a value of `dictionary` if it has the expected Core Foundation
/// type; `None` if it is missing or of another type.
///
/// # Safety
///
/// `dictionary` must be a live `CFDictionary`.
unsafe fn typed_value(dictionary: CfTypeRef, key: CfTypeRef, type_id: usize) -> Option<CfTypeRef> {
    // SAFETY: the caller passes a live dictionary; the value is borrowed
    // from it (the Get rule) and its type is checked before it is returned.
    unsafe {
        let value = CFDictionaryGetValue(dictionary, key);
        (!value.is_null() && CFGetTypeID(value) == type_id).then_some(value)
    }
}

/// # Safety
///
/// `dictionary` must be a live `CFDictionary`.
unsafe fn integer_value(dictionary: CfTypeRef, key: CfTypeRef) -> Option<i64> {
    // SAFETY: a CFNumber from a live dictionary, read into a local of the
    // requested 64-bit type.
    unsafe {
        let number = typed_value(dictionary, key, CFNumberGetTypeID())?;
        let mut value = 0_i64;
        let read = CFNumberGetValue(number, CF_NUMBER_SINT64, (&raw mut value).cast());
        (read != 0).then_some(value)
    }
}

/// # Safety
///
/// `dictionary` must be a live `CFDictionary`.
unsafe fn float_value(dictionary: CfTypeRef, key: CfTypeRef) -> Option<f64> {
    // SAFETY: a CFNumber from a live dictionary, read into a local of the
    // requested double type.
    unsafe {
        let number = typed_value(dictionary, key, CFNumberGetTypeID())?;
        let mut value = 0.0_f64;
        let read = CFNumberGetValue(number, CF_NUMBER_DOUBLE, (&raw mut value).cast());
        (read != 0).then_some(value)
    }
}

/// The text of a `CFString`, or `None` if it is not one.
///
/// # Safety
///
/// `string` must be a live Core Foundation object.
unsafe fn string_text(string: CfTypeRef) -> Option<String> {
    // SAFETY: a type-checked CFString, copied into a buffer sized for its
    // longest UTF-8 form plus the terminating NUL, which CFStringGetCString
    // writes on success.
    unsafe {
        if string.is_null() || CFGetTypeID(string) != CFStringGetTypeID() {
            return None;
        }
        let size =
            CFStringGetMaximumSizeForEncoding(CFStringGetLength(string), CF_STRING_ENCODING_UTF8)
                + 1;
        let mut buffer = vec![0_u8; usize::try_from(size).ok()?];
        if CFStringGetCString(
            string,
            buffer.as_mut_ptr().cast(),
            size,
            CF_STRING_ENCODING_UTF8,
        ) == 0
        {
            return None;
        }
        let length = buffer.iter().position(|&byte| byte == 0)?;
        buffer.truncate(length);
        String::from_utf8(buffer).ok()
    }
}

/// # Safety
///
/// `dictionary` must be a live `CFDictionary`.
unsafe fn bounds_value(dictionary: CfTypeRef) -> Option<CgRect> {
    // SAFETY: a type-checked dictionary from a live one, read into a local.
    unsafe {
        let bounds = typed_value(dictionary, kCGWindowBounds, CFDictionaryGetTypeID())?;
        let mut rect = CgRect::default();
        CGRectMakeWithDictionaryRepresentation(bounds, &raw mut rect).then_some(rect)
    }
}

/// The name of the program a process runs, or `None` if the process is
/// gone.
fn process_name(pid: i32) -> Option<String> {
    // MAXCOMLEN is 16; twice that leaves room for the NUL and any growth.
    let mut buffer = [0_u8; 64];
    // SAFETY: proc_name writes at most `size` bytes into the buffer passed
    // and returns how many it wrote.
    let written = unsafe {
        proc_name(
            pid,
            buffer.as_mut_ptr().cast(),
            u32::try_from(buffer.len()).ok()?,
        )
    };
    let written = usize::try_from(written)
        .ok()
        .filter(|&written| written > 0)?;
    let name = buffer.get(..written)?;
    let name = name.split(|&byte| byte == 0).next()?;
    Some(String::from_utf8_lossy(name).into_owned())
}

/// Calls `visit` with each window dictionary of a window list, front to
/// back, until it returns `Some`.
fn find_in_window_list<T>(
    option: u32,
    relative_to: u32,
    mut visit: impl FnMut(CfTypeRef) -> Option<T>,
) -> Result<Option<T>, UsageError> {
    // SAFETY: the list is a Copy result, owned and released by `Owned`;
    // every entry passed on is type-checked and borrowed from it while it
    // lives.
    unsafe {
        let list = Owned::new(
            CGWindowListCopyWindowInfo(option, relative_to),
            "the window list",
        )?;
        for index in 0..CFArrayGetCount(list.0) {
            let entry = CFArrayGetValueAtIndex(list.0, index);
            if entry.is_null() || CFGetTypeID(entry) != CFDictionaryGetTypeID() {
                continue;
            }
            if let Some(found) = visit(entry) {
                return Ok(Some(found));
            }
        }
    }
    Ok(None)
}

/// The frontmost window titled `title` that a Deck client owns.
fn find_window(title: &str) -> Result<Window, UsageError> {
    // SAFETY: preflight only reads the permission; it never prompts.
    if !unsafe { CGPreflightScreenCaptureAccess() } {
        return Err(UsageError(
            "this app lacks Screen Recording permission, which macOS requires to see \
             another program's windows: grant it in System Settings, Privacy & Security"
                .to_owned(),
        ));
    }
    let found = find_in_window_list(WINDOW_LIST_EXCLUDE_DESKTOP, 0, |entry| {
        // SAFETY: `entry` is a live window dictionary.
        unsafe {
            if string_text(CFDictionaryGetValue(entry, kCGWindowName)).as_deref() != Some(title) {
                return None;
            }
            let id = u32::try_from(integer_value(entry, kCGWindowNumber)?).ok()?;
            let pid = i32::try_from(integer_value(entry, kCGWindowOwnerPID)?).ok()?;
            if process_name(pid).as_deref() != Some(CLIENT_PROCESS) {
                return None;
            }
            Some(Window {
                id,
                pid,
                bounds: bounds_value(entry)?,
            })
        }
    })?;
    found.ok_or_else(|| {
        UsageError(format!(
            "no window titled {title:?} belongs to a {CLIENT_PROCESS}: is that Deck client running?"
        ))
    })
}

/// The bounds of every display, in the same global points as windows.
fn display_bounds() -> Result<Vec<CgRect>, UsageError> {
    let mut displays = [0_u32; 16];
    let mut count = 0_u32;
    // SAFETY: the list is written into the array, at most its length, and
    // the count into the local.
    let error = unsafe {
        CGGetActiveDisplayList(
            u32::try_from(displays.len()).unwrap_or(u32::MAX),
            displays.as_mut_ptr(),
            &raw mut count,
        )
    };
    if error != 0 {
        return Err(UsageError(format!(
            "macOS could not list the displays (error {error})"
        )));
    }
    let count = usize::try_from(count).unwrap_or(0).min(displays.len());
    // SAFETY: display ids the call above just returned.
    Ok(displays[..count]
        .iter()
        .map(|&display| unsafe { CGDisplayBounds(display) })
        .collect())
}

/// Whether no part of the window is on a display and in front of every
/// other window. The windows in front of it and the displays are read from
/// the window server; `is_covered_by` decides.
fn is_covered(window: &Window) -> Result<bool, UsageError> {
    let mut in_front = Vec::new();
    find_in_window_list(WINDOW_LIST_ABOVE, window.id, |entry| {
        // SAFETY: `entry` is a live window dictionary.
        unsafe {
            let layer = integer_value(entry, kCGWindowLayer)?;
            let alpha = float_value(entry, kCGWindowAlpha).unwrap_or(1.0);
            if (0..DOCK_WINDOW_LEVEL).contains(&layer) && alpha > 0.0 {
                in_front.push(bounds_value(entry)?);
            }
        }
        None::<()>
    })?;
    Ok(is_covered_by(window.bounds, &display_bounds()?, &in_front))
}

/// Whether every point of `bounds`, sampled `COVERAGE_STEP` apart, is off
/// every display or inside one of the `in_front` rectangles.
fn is_covered_by(bounds: CgRect, displays: &[CgRect], in_front: &[CgRect]) -> bool {
    let mut y = bounds.origin.y;
    while y < bounds.origin.y + bounds.size.height {
        let mut x = bounds.origin.x;
        while x < bounds.origin.x + bounds.size.width {
            let point = CgPoint { x, y };
            let shown = displays.iter().any(|display| display.contains(point))
                && !in_front.iter().any(|rect| rect.contains(point));
            if shown {
                return false;
            }
            x += COVERAGE_STEP;
        }
        y += COVERAGE_STEP;
    }
    true
}

fn require_accessibility() -> Result<(), UsageError> {
    // SAFETY: both only read the permission; neither prompts.
    if unsafe { CGPreflightPostEventAccess() && AXIsProcessTrusted() } {
        return Ok(());
    }
    Err(UsageError(
        "this app lacks Accessibility permission, which macOS requires to send input to \
         another program and raise its window: grant it in System Settings, Privacy & Security"
            .to_owned(),
    ))
}

/// The Accessibility attribute of an element, owned by the caller.
fn copy_attribute(element: CfTypeRef, name: &str) -> Result<Option<Owned>, UsageError> {
    let attribute = Owned::string(name)?;
    let mut value: CfTypeRef = std::ptr::null();
    // SAFETY: a live element and attribute name; on success the value is a
    // Copy result, which `Owned` takes.
    let error = unsafe { AXUIElementCopyAttributeValue(element, attribute.0, &raw mut value) };
    if error != AX_SUCCESS || value.is_null() {
        return Ok(None);
    }
    Ok(Some(Owned(value)))
}

/// Makes a process the active app, which brings its windows in front.
fn make_frontmost(pid: i32) -> Result<(), UsageError> {
    // SAFETY: creates an element for a process id; `Owned` releases it.
    let application = Owned::new(
        unsafe { AXUIElementCreateApplication(pid) },
        "an Accessibility element",
    )?;
    let attribute = Owned::string("AXFrontmost")?;
    // SAFETY: a live element, attribute name and the shared true value.
    let error = unsafe { AXUIElementSetAttributeValue(application.0, attribute.0, kCFBooleanTrue) };
    if error != AX_SUCCESS {
        return Err(UsageError(format!(
            "macOS refused to bring process {pid} to the front (Accessibility error {error})"
        )));
    }
    Ok(())
}

/// Whether a process is the active app, read live from its Accessibility
/// `AXFrontmost` attribute.
fn is_frontmost(pid: i32) -> Result<bool, UsageError> {
    // SAFETY: creates an element for a process id; `Owned` releases it.
    let application = Owned::new(
        unsafe { AXUIElementCreateApplication(pid) },
        "an Accessibility element",
    )?;
    let value = copy_attribute(application.0, "AXFrontmost")?;
    // SAFETY: kCFBooleanTrue is a constant CoreFoundation object; booleans
    // are singletons, so pointer equality is value equality.
    Ok(value.is_some_and(|value| std::ptr::eq(value.0, unsafe { kCFBooleanTrue })))
}

/// The process id of the active app, or `None` when there is none:
/// `NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier`.
/// (The Accessibility system-wide `AXFocusedApplication` is no substitute:
/// it fails while some apps, Chrome among them, are active.) Read once per
/// process: `NSWorkspace` refreshes it from notifications delivered on a run
/// loop, which this command never runs, so a second read can be stale; poll
/// with `is_frontmost`.
fn frontmost_pid() -> Option<i32> {
    type SendObject = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
    type SendPid = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
    // SAFETY: each message is sent to a non-null receiver with
    // objc_msgSend cast to that method's signature: sharedWorkspace and
    // frontmostApplication take no arguments and return an object;
    // processIdentifier takes none and returns a pid_t. The objects are
    // borrowed (autoreleased or owned by the workspace), never released here.
    unsafe {
        let send_object: SendObject = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        let send_pid: SendPid = std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
        let workspace_class = objc_getClass(c"NSWorkspace".as_ptr());
        if workspace_class.is_null() {
            return None;
        }
        let workspace = send_object(
            workspace_class,
            sel_registerName(c"sharedWorkspace".as_ptr()),
        );
        if workspace.is_null() {
            return None;
        }
        let application = send_object(
            workspace,
            sel_registerName(c"frontmostApplication".as_ptr()),
        );
        if application.is_null() {
            return None;
        }
        Some(send_pid(
            application,
            sel_registerName(c"processIdentifier".as_ptr()),
        ))
    }
}

/// Raises the client's window titled `title` above its other windows.
fn raise_window(pid: i32, title: &str) -> Result<(), UsageError> {
    // SAFETY: creates an element for a process id; `Owned` releases it.
    let application = Owned::new(
        unsafe { AXUIElementCreateApplication(pid) },
        "an Accessibility element",
    )?;
    let Some(windows) = copy_attribute(application.0, "AXWindows")? else {
        return Err(UsageError(
            "macOS did not list the Deck client's windows".to_owned(),
        ));
    };
    let raise = Owned::string("AXRaise")?;
    // SAFETY: a type-checked array owned above; each window element is
    // borrowed from it while it lives.
    unsafe {
        if CFGetTypeID(windows.0) != CFArrayGetTypeID() {
            return Err(UsageError(
                "macOS listed the Deck client's windows oddly".to_owned(),
            ));
        }
        for index in 0..CFArrayGetCount(windows.0) {
            let window = CFArrayGetValueAtIndex(windows.0, index);
            let Some(window_title) = copy_attribute(window, "AXTitle")? else {
                continue;
            };
            if string_text(window_title.0).as_deref() != Some(title) {
                continue;
            }
            let error = AXUIElementPerformAction(window, raise.0);
            if error != AX_SUCCESS {
                return Err(UsageError(format!(
                    "macOS refused to raise the window (Accessibility error {error})"
                )));
            }
            return Ok(());
        }
    }
    Err(UsageError(format!(
        "the Deck client has no Accessibility window titled {title:?}"
    )))
}

/// The marker of a raised dev window: `<restorer pid> <previous app's pid
/// or "none">`. Its modification time is when a command last acted on the
/// window; the restorer gives the focus back once it is `RAISED_GRACE` old.
fn raised_marker() -> PathBuf {
    repo_root()
        .join("tmp")
        .join("dev-state")
        .join("xtask-raised")
}

/// Whether the marker's restorer is still running: the pid it names runs
/// xtask. A restorer that died leaves a stale marker, which is ignored.
fn restorer_is_running(path: &std::path::Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    text.split_whitespace()
        .next()
        .and_then(|restorer| restorer.parse::<i32>().ok())
        .and_then(process_name)
        .is_some_and(|name| name.starts_with("xtask"))
}

/// Marks the raised window as just used, which restarts its grace period.
/// False if the marker is gone: its restorer has finished or is finishing.
fn touch_marker(path: &std::path::Path) -> bool {
    std::fs::File::options()
        .write(true)
        .open(path)
        .and_then(|file| file.set_modified(std::time::SystemTime::now()))
        .is_ok()
}

/// The command acting on a window that `uncover` raised; when dropped, the
/// window's grace period restarts from the end of the command.
struct Uncovered {
    raised: bool,
}

impl Drop for Uncovered {
    fn drop(&mut self) {
        if self.raised {
            // Gone means the restorer is already giving the focus back.
            let _touched = touch_marker(&raised_marker());
        }
    }
}

/// Whether a window belongs to the dev instance, which may be raised: its
/// main window, "Deck (dev)", or one of its windows on another host,
/// "Deck (dev) - <machine>". The everyday Deck's are "Deck" and
/// "Deck - <machine>".
fn is_dev_window(title: &str) -> bool {
    title
        .strip_prefix(DEV_WINDOW_TITLE)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(" - "))
}

/// What a command needs of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Need {
    /// To draw, which any visible part allows: a screenshot.
    Drawing,
    /// To be the active app's window as well: input. GPUI counts nothing in
    /// an inactive window as focused, so typed keys reach no element, and a
    /// text field a click opens loses its focus at once.
    Focus,
}

/// Makes sure the window can do what the command needs: returns at once if
/// it already can, else raises it if it is the dev instance's, or any Deck
/// window with `raise` (`--raise`, for when the owner is not using Deck),
/// and otherwise refuses. Keep the returned value alive while acting on the
/// window.
///
/// A raised window stays in front for `RAISED_GRACE` after the last command
/// that acted on it, not just for one command: a sequence of commands
/// (click a tab's Rename, type the name, take a screenshot) needs the window
/// active throughout, since handing the focus back in between blurs what the
/// last command focused. A detached restorer (`return_focus`) gives the focus
/// back once the commands stop.
fn uncover(window: &Window, title: &str, need: Need, raise: bool) -> Result<Uncovered, UsageError> {
    let marker = raised_marker();
    let restorer = restorer_is_running(&marker) && touch_marker(&marker);
    let unfocused = need == Need::Focus && !is_frontmost(window.pid)?;
    if !unfocused && !is_covered(window)? {
        return Ok(Uncovered { raised: restorer });
    }
    if !raise && !is_dev_window(title) {
        return Err(UsageError(format!(
            "the window {title:?} is {}: make it the active window (only the dev instance's \
             windows are raised automatically; --raise raises any Deck window, for when the \
             owner is not using Deck)",
            if unfocused {
                "not the active window, and GPUI takes input only in the active window"
            } else {
                "completely covered, and macOS stops a covered window from drawing"
            }
        )));
    }
    require_accessibility()?;
    if !restorer {
        let previous = frontmost_pid().filter(|&pid| pid != window.pid);
        // Started before raising, so that a failure partway still gives the
        // focus back.
        start_restorer(&marker, window.pid, previous)?;
    }
    make_frontmost(window.pid)?;
    raise_window(window.pid, title)?;
    let deadline = Instant::now() + RAISE_TIMEOUT;
    while is_covered(window)? || !is_frontmost(window.pid)? {
        if Instant::now() >= deadline {
            return Err(UsageError(format!(
                "the raised window was still covered or inactive after {} s",
                RAISE_TIMEOUT.as_secs()
            )));
        }
        std::thread::sleep(STEP);
    }
    std::thread::sleep(DRAW_SETTLE);
    Ok(Uncovered { raised: true })
}

/// Starts the detached restorer for a window just raised, and writes its
/// marker.
fn start_restorer(
    marker: &std::path::Path,
    client: i32,
    previous: Option<i32>,
) -> Result<(), UsageError> {
    use std::os::unix::process::CommandExt as _;
    let previous = previous.map_or_else(|| "none".to_owned(), |pid| pid.to_string());
    let executable = std::env::current_exe()
        .map_err(|error| UsageError(format!("could not find xtask's own path: {error}")))?;
    if let Some(folder) = marker.parent() {
        std::fs::create_dir_all(folder).map_err(|error| {
            UsageError(format!("could not create {}: {error}", folder.display()))
        })?;
    }
    // The marker exists before the restorer starts, which would otherwise
    // find no marker and exit at once.
    std::fs::write(marker, format!("0 {previous}"))
        .map_err(|error| UsageError(format!("could not write {}: {error}", marker.display())))?;
    let child = Command::new(executable)
        .arg(RETURN_FOCUS_COMMAND)
        .arg(marker)
        .arg(client.to_string())
        .arg(&previous)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        // Its own process group, so a Ctrl+C in this terminal never ends it.
        .process_group(0)
        .spawn()
        .map_err(|error| UsageError(format!("could not start the focus restorer: {error}")))?;
    std::fs::write(marker, format!("{} {previous}", child.id()))
        .map_err(|error| UsageError(format!("could not write {}: {error}", marker.display())))
}

/// The hidden xtask command `start_restorer` runs.
pub(crate) const RETURN_FOCUS_COMMAND: &str = "macos-return-focus";

/// The restorer: waits until no command has acted on the raised window for
/// `RAISED_GRACE`, then removes the marker and makes the app that was
/// active before the raise active again. It leaves the focus alone if the
/// Deck client is no longer the active app: the owner has moved on, and
/// taking the focus from where they put it would be worse than leaving it.
pub(crate) fn return_focus(arguments: &[String]) -> crate::CommandResult {
    let [marker, client, previous] = arguments else {
        return Err(UsageError(format!(
            "{RETURN_FOCUS_COMMAND} takes a marker file, the client's pid and the previous \
             app's pid (it is started by screenshot, click and type)"
        )));
    };
    let marker = PathBuf::from(marker);
    let client = client
        .parse::<i32>()
        .map_err(|_| UsageError(format!("not a process id: {client}")))?;
    let previous = previous.parse::<i32>().ok();
    let started = Instant::now();
    loop {
        std::thread::sleep(Duration::from_millis(100));
        let Ok(modified) = std::fs::metadata(&marker).and_then(|metadata| metadata.modified())
        else {
            // Removed by hand: nothing left to do.
            return Ok(crate::Outcome::Passed);
        };
        let idle = modified.elapsed().unwrap_or_default();
        if idle >= RAISED_GRACE || started.elapsed() >= RESTORER_LIFETIME {
            break;
        }
    }
    // Removed first, so a command starting now raises the window afresh
    // rather than relying on a restorer that is about to hand it back.
    if let Err(error) = std::fs::remove_file(&marker) {
        eprintln!("xtask: could not remove {}: {error}", marker.display());
    }
    if let Some(previous) = previous
        && is_frontmost(client)?
    {
        make_frontmost(previous)?;
    }
    Ok(crate::Outcome::Passed)
}

/// The window's contents at one pixel per point.
pub(crate) fn capture(title: &str, raise: bool) -> Result<Image, UsageError> {
    let window = find_window(title)?;
    if window.bounds.size.width < 1.0 || window.bounds.size.height < 1.0 {
        return Err(UsageError("the window has no size".to_owned()));
    }
    let _uncovered = uncover(&window, title, Need::Drawing, raise)?;
    let folder = repo_root().join("tmp").join("screenshots");
    std::fs::create_dir_all(&folder)
        .map_err(|error| UsageError(format!("could not create {}: {error}", folder.display())))?;
    let file = TemporaryFile(folder.join(format!("capture-{}.png", std::process::id())));
    // -x: no camera sound. -o: no drop shadow, so the image is the window's
    // frame exactly and its pixels map onto the window's points.
    let status = Command::new("screencapture")
        .args(["-x", "-o", "-t", "png", &format!("-l{}", window.id)])
        .arg(&file.0)
        .status()
        .map_err(|error| UsageError(format!("could not run screencapture: {error}")))?;
    if !status.success() {
        return Err(UsageError(format!(
            "screencapture could not capture the window ({status}): is it minimized?"
        )));
    }
    let image = read_png(&file.0)?;
    let factor = backing_scale(image.width, window.bounds.size.width);
    Ok(scale_down(image, factor))
}

/// A file deleted when dropped, also when the capture fails midway.
struct TemporaryFile(PathBuf);

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        // Missing if screencapture failed before writing it.
        let _removed = std::fs::remove_file(&self.0).is_ok();
    }
}

/// Pixels per point: the captured width over the window's width in points,
/// rounded, since a window's frame need not be a whole number of points.
fn backing_scale(pixel_width: u32, point_width: f64) -> u32 {
    let ratio = (f64::from(pixel_width) / point_width).round();
    if ratio >= 1.0 {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a rounded positive ratio of two window sizes, a display's scale, fits a u32"
        )]
        let ratio = ratio as u32;
        ratio
    } else {
        1
    }
}

fn read_png(path: &std::path::Path) -> Result<Image, UsageError> {
    let failed = |error: &dyn std::fmt::Display| {
        UsageError(format!("could not read {}: {error}", path.display()))
    };
    let file = std::fs::File::open(path).map_err(|error| failed(&error))?;
    let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
    // Palette and 16-bit images become 8-bit RGB or RGBA.
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().map_err(|error| failed(&error))?;
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| failed(&"the image is too large"))?;
    let mut buffer = vec![0_u8; size];
    let frame = reader
        .next_frame(&mut buffer)
        .map_err(|error| failed(&error))?;
    buffer.truncate(frame.buffer_size());
    let rgba = match frame.color_type {
        png::ColorType::Rgba => buffer,
        png::ColorType::Rgb => buffer
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|&[red, green, blue]| [red, green, blue, u8::MAX])
            .collect(),
        other => return Err(failed(&format!("unexpected color type {other:?}"))),
    };
    Ok(Image {
        width: frame.width,
        height: frame.height,
        rgba,
    })
}

/// Posts an event to the client and releases it.
fn post(window: &Window, event: CfTypeRef, what: &str) -> Result<(), UsageError> {
    let event = Owned::new(event, what)?;
    // SAFETY: a live event this function owns, posted to a process id; a
    // process that is gone drops it.
    unsafe { CGEventPostToPid(window.pid, event.0) };
    std::thread::sleep(STEP);
    Ok(())
}

fn set_window_location() -> Result<SetWindowLocation, UsageError> {
    // SAFETY: looks a symbol up by a NUL-terminated name; checked for null.
    let symbol = unsafe { dlsym(RTLD_DEFAULT, c"CGEventSetWindowLocation".as_ptr()) };
    if symbol.is_null() {
        return Err(UsageError(
            "this macOS lacks CGEventSetWindowLocation, which click needs to aim at a covered \
             window"
                .to_owned(),
        ));
    }
    // SAFETY: CoreGraphics's CGEventSetWindowLocation has this signature: it
    // takes an event and a CGPoint by value and returns nothing.
    Ok(unsafe { std::mem::transmute::<*mut c_void, SetWindowLocation>(symbol) })
}

/// A click at a point of the window, counted from its top-left corner.
pub(crate) fn click(
    title: &str,
    x: i32,
    y: i32,
    double: bool,
    right: bool,
    raise: bool,
) -> Result<(), UsageError> {
    require_accessibility()?;
    let set_window_location = set_window_location()?;
    let window = find_window(title)?;
    let _uncovered = uncover(&window, title, Need::Focus, raise)?;
    let in_window = CgPoint {
        x: f64::from(x),
        y: f64::from(y),
    };
    let on_screen = CgPoint {
        x: window.bounds.origin.x + in_window.x,
        y: window.bounds.origin.y + in_window.y,
    };
    let (down, up, button) = if right {
        (RIGHT_MOUSE_DOWN, RIGHT_MOUSE_UP, BUTTON_RIGHT)
    } else {
        (LEFT_MOUSE_DOWN, LEFT_MOUSE_UP, BUTTON_LEFT)
    };
    // SAFETY: creates an event source this function owns.
    let source = Owned::new(
        unsafe { CGEventSourceCreate(EVENT_SOURCE_STATE_PRIVATE) },
        "an event source",
    )?;
    let mouse_event = |kind: u32, clicks: i64| -> CfTypeRef {
        // SAFETY: creates an event from a live source; the fields and the
        // window location set are plain values on that new event, which
        // `post` checks and owns.
        unsafe {
            let event = CGEventCreateMouseEvent(source.0, kind, on_screen, button);
            if !event.is_null() {
                CGEventSetIntegerValueField(event, FIELD_WINDOW, i64::from(window.id));
                CGEventSetIntegerValueField(event, FIELD_CLICK_STATE, clicks);
                set_window_location(event, in_window);
            }
            event
        }
    };
    post(&window, mouse_event(MOUSE_MOVED, 0), "a mouse event")?;
    for clicks in 1..=if double { 2 } else { 1 } {
        post(&window, mouse_event(down, clicks), "a mouse event")?;
        post(&window, mouse_event(up, clicks), "a mouse event")?;
    }
    Ok(())
}

/// `kCGScrollEventUnitPixel` and `kCGScrollEventUnitLine`.
const SCROLL_UNIT_PIXEL: u32 = 0;
const SCROLL_UNIT_LINE: u32 = 1;
/// `kCGScrollWheelEventIsContinuous`: set on a touchpad's scroll events, so
/// `AppKit` reports them as precise pixel deltas, not wheel notches.
const FIELD_SCROLL_IS_CONTINUOUS: u32 = 88;
/// Pixels per event of a `--pixels` scroll, about what one touchpad event
/// carries in a steady swipe.
const PIXELS_PER_SCROLL_EVENT: i32 = 10;

/// Scrolls at a point of the window: `amount` wheel notches, one line event
/// each, or with `pixels` that many pixels as a touchpad sends them, in
/// steps of `PIXELS_PER_SCROLL_EVENT`. Positive scrolls up, back through
/// earlier output; negative scrolls down.
pub(crate) fn scroll(
    title: &str,
    x: i32,
    y: i32,
    amount: i32,
    pixels: bool,
    raise: bool,
) -> Result<(), UsageError> {
    require_accessibility()?;
    let set_window_location = set_window_location()?;
    let window = find_window(title)?;
    let _uncovered = uncover(&window, title, Need::Focus, raise)?;
    let in_window = CgPoint {
        x: f64::from(x),
        y: f64::from(y),
    };
    let on_screen = CgPoint {
        x: window.bounds.origin.x + in_window.x,
        y: window.bounds.origin.y + in_window.y,
    };
    // SAFETY: creates an event source this function owns.
    let source = Owned::new(
        unsafe { CGEventSourceCreate(EVENT_SOURCE_STATE_PRIVATE) },
        "an event source",
    )?;
    let (units, step) = if pixels {
        (SCROLL_UNIT_PIXEL, PIXELS_PER_SCROLL_EVENT)
    } else {
        (SCROLL_UNIT_LINE, 1)
    };
    let mut left = amount;
    while left != 0 {
        let delta = left.signum() * step.min(left.abs());
        left -= delta;
        // SAFETY: creates a scroll event from a live source; the location,
        // fields and window location set are plain values on that new event,
        // which `post` checks and owns.
        let event = unsafe {
            let event = CGEventCreateScrollWheelEvent2(source.0, units, 1, delta, 0, 0);
            if !event.is_null() {
                CGEventSetLocation(event, on_screen);
                CGEventSetIntegerValueField(event, FIELD_WINDOW, i64::from(window.id));
                CGEventSetIntegerValueField(event, FIELD_SCROLL_IS_CONTINUOUS, i64::from(pixels));
                set_window_location(event, in_window);
            }
            event
        };
        post(&window, event, "a scroll event")?;
    }
    Ok(())
}

/// The modifier combinations searched for a character, simplest first: the
/// `UCKeyTranslate` modifier state (`EventModifiers` shifted right 8) and
/// the matching `CGEventFlags` (`kCGEventFlagMaskShift`, `...Alternate`).
const LAYOUT_MODIFIERS: [(u32, u64); 4] = [
    (0, 0),
    (0x02, 0x0002_0000),
    (0x08, 0x0008_0000),
    (0x0a, 0x000a_0000),
];

/// Which key and modifiers type each character on the active keyboard
/// layout. GPUI turns a key event into text by looking its key code up in
/// that layout, ignoring any text attached to the event, so `type` must
/// press the very key that makes each character.
struct KeyboardLayout {
    keys: std::collections::HashMap<char, (u16, u64)>,
}

impl KeyboardLayout {
    fn current() -> Result<Self, UsageError> {
        // SAFETY: the input source is a Copy result that `Owned` releases;
        // the layout data is a CFData borrowed from it (the Get rule),
        // type-checked, and read only while the source lives. UCKeyTranslate
        // writes at most `units.len()` units and its length into locals.
        unsafe {
            let source = Owned::new(
                TISCopyCurrentKeyboardLayoutInputSource(),
                "the keyboard layout",
            )?;
            let data = TISGetInputSourceProperty(source.0, kTISPropertyUnicodeKeyLayoutData);
            if data.is_null() || CFGetTypeID(data) != CFDataGetTypeID() {
                return Err(UsageError(
                    "the keyboard layout has no Unicode key table".to_owned(),
                ));
            }
            let layout = CFDataGetBytePtr(data).cast::<c_void>();
            let keyboard_type = u32::from(LMGetKbdType());
            let mut keys = std::collections::HashMap::new();
            for (modifier_state, flags) in LAYOUT_MODIFIERS {
                for key in 0..128_u16 {
                    let mut dead_key_state = 0_u32;
                    let mut units = [0_u16; 4];
                    let mut length = 0_usize;
                    // Options 0, as GPUI translates: a dead key yields no
                    // text, so it is never chosen for a character.
                    let status = UCKeyTranslate(
                        layout,
                        key,
                        UC_KEY_ACTION_DOWN,
                        modifier_state,
                        keyboard_type,
                        0,
                        &raw mut dead_key_state,
                        units.len(),
                        &raw mut length,
                        units.as_mut_ptr(),
                    );
                    if status != 0 {
                        continue;
                    }
                    let mut text =
                        char::decode_utf16(units[..length.min(units.len())].iter().copied());
                    if let (Some(Ok(character)), None) = (text.next(), text.next()) {
                        keys.entry(character).or_insert((key, flags));
                    }
                }
            }
            Ok(Self { keys })
        }
    }

    /// The key and modifier flags that type `character`.
    fn find(&self, character: char) -> Option<(u16, u64)> {
        self.keys.get(&character).copied()
    }
}

/// One keystroke of `type`, before it is found on the keyboard layout.
#[derive(Debug, PartialEq, Eq)]
enum Typed {
    /// A `NAMED_KEYS` key: its key code, the character its event carries,
    /// and its modifier flags (`SHIFT_FLAG` for `{shift+name}`).
    Key(u16, char, u64),
    /// A character, typed with whichever key makes it on the layout.
    Character(char),
}

/// `kCGEventFlagMaskShift`.
const SHIFT_FLAG: u64 = 0x0002_0000;

/// The keystrokes that type a text: the `NAMED_KEYS` name keys, with Shift
/// held when written `{shift+name}`; newline and tab are those keys, and
/// every other character is its own keystroke.
fn keystrokes(text: &str) -> Vec<Typed> {
    let mut keystrokes = Vec::new();
    let mut rest = text;
    'text: while !rest.is_empty() {
        for (name, key, character) in NAMED_KEYS {
            if let Some(after) = rest.strip_prefix(name) {
                keystrokes.push(Typed::Key(key, character, 0));
                rest = after;
                continue 'text;
            }
            let shifted = format!("{{shift+{}", &name[1..]);
            if let Some(after) = rest.strip_prefix(shifted.as_str()) {
                keystrokes.push(Typed::Key(key, character, SHIFT_FLAG));
                rest = after;
                continue 'text;
            }
        }
        let mut characters = rest.chars();
        let Some(character) = characters.next() else {
            break;
        };
        keystrokes.push(match character {
            '\n' | '\r' => Typed::Key(RETURN, '\r', 0),
            '\t' => Typed::Key(TAB, '\t', 0),
            _ => Typed::Character(character),
        });
        rest = characters.as_str();
    }
    keystrokes
}

/// Types text into the window, where the `NAMED_KEYS` (`{enter}`, `{down}`)
/// press those keys. A posted key event goes to the client's key window, or
/// its main window when it has no key window, so the Deck window gets it
/// whether or not Deck is the active app.
pub(crate) fn type_text(title: &str, text: &str, raise: bool) -> Result<(), UsageError> {
    require_accessibility()?;
    let window = find_window(title)?;
    // Every character is found on the layout before anything is sent, so
    // one it cannot type sends nothing rather than half the text.
    let layout = KeyboardLayout::current()?;
    let mut presses = Vec::new();
    for keystroke in keystrokes(text) {
        presses.push(match keystroke {
            Typed::Key(key, character, flags) => (key, flags, character),
            Typed::Character(character) => {
                let Some((key, flags)) = layout.find(character) else {
                    return Err(UsageError(format!(
                        "the keyboard layout has no key for {character:?}, and GPUI reads \
                         typed text from the key pressed"
                    )));
                };
                (key, flags, character)
            }
        });
    }
    let _uncovered = uncover(&window, title, Need::Focus, raise)?;
    // SAFETY: creates an event source this function owns.
    let source = Owned::new(
        unsafe { CGEventSourceCreate(EVENT_SOURCE_STATE_PRIVATE) },
        "an event source",
    )?;
    for (key, flags, character) in presses {
        let mut units = [0_u16; 2];
        let units = character.encode_utf16(&mut units);
        for down in [true, false] {
            // SAFETY: creates a keyboard event from a live source and sets
            // its modifiers, and its text from a buffer that outlives the
            // call, which copies it.
            let event = unsafe {
                let event = CGEventCreateKeyboardEvent(source.0, key, down);
                if !event.is_null() {
                    CGEventSetFlags(event, flags);
                    CGEventKeyboardSetUnicodeString(event, units.len(), units.as_ptr());
                }
                event
            };
            post(&window, event, "a keyboard event")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keystrokes_spell_keys_and_characters() {
        assert_eq!(
            keystrokes("aB{enter}\u{e9}\n{escape}{down}{shift+pageup}{pagedown}{"),
            vec![
                Typed::Character('a'),
                Typed::Character('B'),
                Typed::Key(RETURN, '\r', 0),
                Typed::Character('\u{e9}'),
                Typed::Key(RETURN, '\r', 0),
                Typed::Key(ESCAPE, '\u{1b}', 0),
                Typed::Key(125, '\u{f701}', 0),
                Typed::Key(116, '\u{f72c}', SHIFT_FLAG),
                Typed::Key(121, '\u{f72d}', 0),
                Typed::Character('{'),
            ]
        );
    }

    #[test]
    fn keyboard_layout_finds_keys_for_plain_text() {
        // Every layout has a space bar; the rest assume a Latin layout,
        // which the owner's machines use. A capital needs Shift.
        let layout = KeyboardLayout::current().unwrap();
        assert_eq!(layout.find(' ').map(|(key, _)| key), Some(49));
        let (_, lower_flags) = layout.find('a').unwrap();
        let (_, upper_flags) = layout.find('A').unwrap();
        assert_eq!(lower_flags, 0);
        assert_eq!(upper_flags, 0x0002_0000);
        assert!(layout.find('\u{3b1}').is_none());
    }

    #[test]
    fn is_dev_window_takes_the_dev_instance_s_windows_only() {
        assert!(is_dev_window("Deck (dev)"));
        assert!(is_dev_window("Deck (dev) - wintermute"));
        assert!(!is_dev_window("Deck"));
        assert!(!is_dev_window("Deck - wintermute"));
        assert!(!is_dev_window("Deck (dev)x"));
    }

    #[test]
    fn backing_scale_rounds_pixels_per_point() {
        assert_eq!(backing_scale(2400, 1200.0), 2);
        assert_eq!(backing_scale(2401, 1200.5), 2);
        assert_eq!(backing_scale(1200, 1200.0), 1);
        assert_eq!(backing_scale(10, 1200.0), 1);
    }

    fn rect(x: f64, y: f64, width: f64, height: f64) -> CgRect {
        CgRect {
            origin: CgPoint { x, y },
            size: CgSize { width, height },
        }
    }

    #[test]
    fn is_covered_by_needs_every_visible_point_covered() {
        let screen = [rect(0.0, 0.0, 1000.0, 800.0)];
        let window = rect(100.0, 100.0, 200.0, 100.0);
        assert!(!is_covered_by(window, &screen, &[]));
        assert!(is_covered_by(
            window,
            &screen,
            &[rect(0.0, 0.0, 1000.0, 700.0)]
        ));
        // Two windows that cover it between them.
        assert!(is_covered_by(
            window,
            &screen,
            &[rect(0.0, 0.0, 200.0, 800.0), rect(200.0, 0.0, 800.0, 800.0)]
        ));
        // A strip left uncovered on the right.
        assert!(!is_covered_by(
            window,
            &screen,
            &[rect(0.0, 0.0, 280.0, 800.0)]
        ));
        // Off every display counts as covered.
        assert!(is_covered_by(rect(2000.0, 0.0, 50.0, 50.0), &screen, &[]));
    }

    #[test]
    fn find_window_reads_the_window_list_and_refuses_a_missing_title() {
        // Walks every window on the machine through the parsing above; no
        // Deck client is titled this.
        let error = find_window("Deck (no such instance)").unwrap_err();
        assert!(error.0.contains("no window titled"), "{}", error.0);
    }

    #[test]
    fn display_bounds_lists_a_display() {
        let displays = display_bounds().unwrap();
        assert!(
            displays
                .first()
                .is_some_and(|display| display.size.width > 0.0),
            "{displays:?}"
        );
        assert!(displays.iter().all(|display| display.size.width > 0.0));
    }

    #[test]
    fn frontmost_pid_names_a_running_app() {
        let pid = frontmost_pid().unwrap();
        assert!(process_name(pid).is_some(), "{pid}");
        assert!(is_frontmost(pid).unwrap(), "{pid}");
        let this_process = i32::try_from(std::process::id()).unwrap();
        assert!(!is_frontmost(this_process).unwrap());
    }

    #[test]
    fn process_name_names_this_process() {
        let pid = i32::try_from(std::process::id()).unwrap();
        let name = process_name(pid).unwrap();
        assert!(name.starts_with("xtask"), "{name}");
    }
}
