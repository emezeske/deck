//! The private X display the dev instance runs on under Linux, and the
//! screenshot, clicks and typing done there.
//!
//! On Linux the dev tools cannot reach a Deck window on the owner's own
//! desktop. A Wayland session lets no program capture another's window or
//! send it input. Under X11, GPUI reads the mouse only as `XInput2` events,
//! which `XSendEvent` cannot fake, and `XTest`, which can, moves the one real
//! pointer. So the dev instance runs on a private headless X server (Xvfb)
//! that shows nothing but Deck: `XTest` there reaches Deck alone, and the
//! owner's pointer, keyboard and windows are never touched. Every function
//! here takes the display to act on; the commands pass only the private one,
//! never `$DISPLAY`.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{
    self, AtomEnum, ConnectionExt as _, ImageFormat, ImageOrder, InputFocus, MapState, Window,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::UsageError;
use crate::screenshot::Image;

/// The dev instance's display, numbered after its port.
pub(crate) const DEV_DISPLAY: &str = ":7712";

/// Larger than any window Deck opens, so a saved size always fits.
const SCREEN: &str = "2560x1600x24";

/// Mesa's software Vulkan driver. Xvfb has no DRI3, so a GPU driver renders
/// frames it can never present there and the window stays blank; lavapipe
/// presents through plain X requests.
pub(crate) const LAVAPIPE_ICD: &str = "/usr/share/vulkan/icd.d/lvp_icd.json";

/// How long a new Xvfb may take to accept connections.
const START_TIMEOUT: Duration = Duration::from_secs(5);

/// Time between the events of one gesture, as on Windows: long enough for
/// the client to handle each in order, short enough that two clicks are a
/// double click.
const STEP: Duration = Duration::from_millis(30);

/// Time for the client to reload its keymap after a keycode is remapped,
/// before that key is pressed.
const KEYMAP_SETTLE: Duration = Duration::from_millis(100);

const SHIFT_L: u32 = 0xffe1;
const RETURN: u32 = 0xff0d;
const ESCAPE: u32 = 0xff1b;
const TAB: u32 = 0xff09;

const PAGE_UP: u32 = 0xff55;
const PAGE_DOWN: u32 = 0xff56;

/// The keys `type` spells in braces: their keysyms, and whether Shift is
/// held with them.
const NAMED_KEYS: [(&str, u32, bool); 12] = [
    ("{enter}", RETURN, false),
    ("{escape}", ESCAPE, false),
    ("{tab}", TAB, false),
    ("{backspace}", 0xff08, false),
    ("{left}", 0xff51, false),
    ("{up}", 0xff52, false),
    ("{right}", 0xff53, false),
    ("{down}", 0xff54, false),
    ("{pageup}", PAGE_UP, false),
    ("{pagedown}", PAGE_DOWN, false),
    ("{shift+pageup}", PAGE_UP, true),
    ("{shift+pagedown}", PAGE_DOWN, true),
];

/// The core buttons X sends a wheel notch as.
const WHEEL_UP: u8 = 4;
const WHEEL_DOWN: u8 = 5;

fn failed<E: std::fmt::Display>(what: &str) -> impl FnOnce(E) -> UsageError + '_ {
    move |error| UsageError(format!("{what}: {error}"))
}

/// Starts Xvfb on `display`, detached so that it outlives this command, and
/// waits until it accepts connections. Returns its process id.
pub(crate) fn start_xvfb(display: &str, log: &Path) -> Result<u32, UsageError> {
    use std::os::unix::process::CommandExt as _;
    let log_file = std::fs::File::create(log)
        .map_err(|error| UsageError(format!("could not create {}: {error}", log.display())))?;
    let stderr = log_file
        .try_clone()
        .map_err(failed("could not share Xvfb's log"))?;
    let mut child = Command::new("Xvfb")
        .args([display, "-screen", "0", SCREEN, "-nolisten", "tcp"])
        .stdin(Stdio::null())
        .stdout(log_file)
        .stderr(stderr)
        // Its own process group, so a Ctrl+C in this terminal never ends it.
        .process_group(0)
        .spawn()
        .map_err(failed("could not start Xvfb (install the xvfb package)"))?;
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if x11rb::connect(Some(display)).is_ok() {
            return Ok(child.id());
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(UsageError(format!(
                "Xvfb {display} exited ({status}); its log is {}",
                log.display()
            )));
        }
        if Instant::now() >= deadline {
            return Err(UsageError(format!(
                "Xvfb {display} did not accept a connection within {} s; its log is {}",
                START_TIMEOUT.as_secs(),
                log.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct Display {
    connection: RustConnection,
    root: Window,
    name: String,
}

impl Display {
    fn connect(name: &str) -> Result<Self, UsageError> {
        let (connection, screen) = x11rb::connect(Some(name))
            .map_err(failed(&format!("could not connect to X display {name}")))?;
        let root = connection
            .setup()
            .roots
            .get(screen)
            .ok_or_else(|| UsageError(format!("X display {name} has no screen {screen}")))?
            .root;
        Ok(Self {
            connection,
            root,
            name: name.to_owned(),
        })
    }

    fn atom(&self, name: &[u8]) -> Result<xproto::Atom, UsageError> {
        Ok(self
            .connection
            .intern_atom(false, name)
            .map_err(failed("X request failed"))?
            .reply()
            .map_err(failed("X request failed"))?
            .atom)
    }

    /// The mapped window with this title, searched depth first from the root.
    fn find_window(&self, title: &str) -> Result<Window, UsageError> {
        let net_wm_name = self.atom(b"_NET_WM_NAME")?;
        let utf8_string = self.atom(b"UTF8_STRING")?;
        let mut pending = vec![self.root];
        while let Some(window) = pending.pop() {
            if window != self.root
                && self.title_of(window, net_wm_name, utf8_string)?.as_deref() == Some(title)
                && self.is_viewable(window)?
            {
                return Ok(window);
            }
            let tree = self
                .connection
                .query_tree(window)
                .map_err(failed("X request failed"))?
                .reply();
            // A window can close between being listed and being asked.
            if let Ok(tree) = tree {
                pending.extend(tree.children);
            }
        }
        Err(UsageError(format!(
            "no window titled {title:?} on X display {}: is the dev instance running \
             (`cargo xtask dev`)?",
            self.name
        )))
    }

    fn title_of(
        &self,
        window: Window,
        net_wm_name: xproto::Atom,
        utf8_string: xproto::Atom,
    ) -> Result<Option<String>, UsageError> {
        for (property, kind) in [
            (net_wm_name, utf8_string),
            (AtomEnum::WM_NAME.into(), AtomEnum::ANY.into()),
        ] {
            let Ok(reply) = self
                .connection
                .get_property(false, window, property, kind, 0, 1024)
                .map_err(failed("X request failed"))?
                .reply()
            else {
                return Ok(None);
            };
            if !reply.value.is_empty() {
                return Ok(Some(String::from_utf8_lossy(&reply.value).into_owned()));
            }
        }
        Ok(None)
    }

    fn is_viewable(&self, window: Window) -> Result<bool, UsageError> {
        Ok(self
            .connection
            .get_window_attributes(window)
            .map_err(failed("X request failed"))?
            .reply()
            .is_ok_and(|attributes| attributes.map_state == MapState::VIEWABLE))
    }

    /// Sends one `XTest` event and waits until the server has handled it.
    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) -> Result<(), UsageError> {
        self.connection
            .xtest_fake_input(kind, detail, x11rb::CURRENT_TIME, self.root, x, y, 0)
            .map_err(failed("could not send XTest input"))?;
        self.connection
            .sync()
            .map_err(failed("XTest input failed"))?;
        std::thread::sleep(STEP);
        Ok(())
    }
}

/// The window's pixels as the X server holds them. On Xvfb with no window
/// manager nothing ever covers Deck, so these are exactly what it drew.
pub(crate) fn capture(display: &str, title: &str) -> Result<Image, UsageError> {
    let display = Display::connect(display)?;
    let window = display.find_window(title)?;
    let connection = &display.connection;
    let geometry = connection
        .get_geometry(window)
        .map_err(failed("X request failed"))?
        .reply()
        .map_err(failed("could not read the window's size"))?;
    let image = connection
        .get_image(
            ImageFormat::Z_PIXMAP,
            window,
            0,
            0,
            geometry.width,
            geometry.height,
            u32::MAX,
        )
        .map_err(failed("X request failed"))?
        .reply()
        .map_err(failed("could not read the window's pixels"))?;
    let setup = connection.setup();
    if setup.image_byte_order != ImageOrder::LSB_FIRST {
        return Err(UsageError(
            "the X server sends most significant bytes first, which capture does not read"
                .to_owned(),
        ));
    }
    let bits_per_pixel = setup
        .pixmap_formats
        .iter()
        .find(|format| format.depth == image.depth)
        .map(|format| format.bits_per_pixel);
    if bits_per_pixel != Some(32) {
        return Err(UsageError(format!(
            "the window's depth {} is stored at {bits_per_pixel:?} bits a pixel; capture reads 32",
            image.depth
        )));
    }
    let visual = setup
        .roots
        .iter()
        .flat_map(|screen| &screen.allowed_depths)
        .flat_map(|depth| &depth.visuals)
        .find(|visual| visual.visual_id == image.visual)
        .ok_or_else(|| UsageError(format!("the window's visual {} is unknown", image.visual)))?;
    let rgba = decode_pixels(
        &image.data,
        [visual.red_mask, visual.green_mask, visual.blue_mask],
    )?;
    Ok(Image {
        width: u32::from(geometry.width),
        height: u32::from(geometry.height),
        rgba,
    })
}

/// 32-bit little-endian pixels to RGBA, by the visual's channel masks. The
/// alpha is opaque: a depth-32 window's alpha says how a compositor would
/// blend it, not what it shows.
fn decode_pixels(data: &[u8], masks: [u32; 3]) -> Result<Vec<u8>, UsageError> {
    let shifts = masks.map(u32::trailing_zeros);
    if masks
        .iter()
        .zip(shifts)
        .any(|(mask, shift)| mask.checked_shr(shift) != Some(0xff))
    {
        return Err(UsageError(format!(
            "the window's color masks {masks:#x?} are not 8 bits a channel"
        )));
    }
    let (pixels, rest) = data.as_chunks::<4>();
    if !rest.is_empty() {
        return Err(UsageError("the X server sent a partial pixel".to_owned()));
    }
    let mut rgba = Vec::with_capacity(data.len());
    for pixel in pixels {
        let value = u32::from_le_bytes(*pixel);
        for (mask, shift) in masks.iter().zip(shifts) {
            rgba.push(u8::try_from((value & mask) >> shift).unwrap_or(u8::MAX));
        }
        rgba.push(u8::MAX);
    }
    Ok(rgba)
}

/// A click at a pixel of the window, counted from its top-left corner.
pub(crate) fn click(
    display: &str,
    title: &str,
    x: i32,
    y: i32,
    double: bool,
    right: bool,
) -> Result<(), UsageError> {
    let display = Display::connect(display)?;
    display.pointer_to(title, x, y)?;
    let button = if right { 3 } else { 1 };
    for _ in 0..if double { 2 } else { 1 } {
        display.fake(xproto::BUTTON_PRESS_EVENT, button, 0, 0)?;
        display.fake(xproto::BUTTON_RELEASE_EVENT, button, 0, 0)?;
    }
    Ok(())
}

/// Turns the wheel by `notches` over a pixel of the window, counted from its
/// top-left corner; positive scrolls up. Each notch is a press and release
/// of the wheel's core button, as a real wheel sends it.
pub(crate) fn wheel(
    display: &str,
    title: &str,
    x: i32,
    y: i32,
    notches: i32,
) -> Result<(), UsageError> {
    let display = Display::connect(display)?;
    display.pointer_to(title, x, y)?;
    let button = if notches > 0 { WHEEL_UP } else { WHEEL_DOWN };
    for _ in 0..notches.unsigned_abs() {
        display.fake(xproto::BUTTON_PRESS_EVENT, button, 0, 0)?;
        display.fake(xproto::BUTTON_RELEASE_EVENT, button, 0, 0)?;
    }
    Ok(())
}

impl Display {
    /// Brings the window to the top and moves the display's pointer over a
    /// pixel of it, counted from its top-left corner.
    fn pointer_to(&self, title: &str, x: i32, y: i32) -> Result<(), UsageError> {
        let window = self.find_window(title)?;
        // XTest clicks land on whatever is on top at that point, and the dev
        // client's windows open over each other (no window manager places
        // them), so the target comes to the top first.
        self.connection
            .configure_window(
                window,
                &xproto::ConfigureWindowAux::new().stack_mode(xproto::StackMode::ABOVE),
            )
            .map_err(failed("could not raise the window"))?;
        let origin = self
            .connection
            .translate_coordinates(window, self.root, 0, 0)
            .map_err(failed("X request failed"))?
            .reply()
            .map_err(failed("could not read the window's position"))?;
        let (Ok(root_x), Ok(root_y)) = (
            i16::try_from(i32::from(origin.dst_x) + x),
            i16::try_from(i32::from(origin.dst_y) + y),
        ) else {
            return Err(UsageError(format!("({x}, {y}) is far outside the window")));
        };
        self.fake(xproto::MOTION_NOTIFY_EVENT, 0, root_x, root_y)
    }
}

/// Types text into the window, where the `NAMED_KEYS` (`{enter}`,
/// `{down}`) press those keys. A character the keymap lacks is given a spare keycode first, which
/// it keeps for the display's life.
pub(crate) fn type_text(display: &str, title: &str, text: &str) -> Result<(), UsageError> {
    let display = Display::connect(display)?;
    let window = display.find_window(title)?;
    let connection = &display.connection;
    // Keys go to the focused window, and Xvfb has no window manager to focus
    // Deck when it opens.
    connection
        .set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)
        .map_err(failed("could not focus the window"))?;
    let mut keymap = Keymap::read(connection)?;
    for (keysym, with_shift) in keysyms(text) {
        let (keycode, shifted) = match keymap.find(keysym) {
            Some(found) => found,
            None => (keymap.assign_spare(connection, keysym)?, false),
        };
        let shift = if shifted || with_shift {
            Some(
                keymap
                    .find(SHIFT_L)
                    .map(|(keycode, _)| keycode)
                    .ok_or_else(|| UsageError("the X keymap has no Shift key".to_owned()))?,
            )
        } else {
            None
        };
        if let Some(shift) = shift {
            display.fake(xproto::KEY_PRESS_EVENT, shift, 0, 0)?;
        }
        display.fake(xproto::KEY_PRESS_EVENT, keycode, 0, 0)?;
        display.fake(xproto::KEY_RELEASE_EVENT, keycode, 0, 0)?;
        if let Some(shift) = shift {
            display.fake(xproto::KEY_RELEASE_EVENT, shift, 0, 0)?;
        }
    }
    Ok(())
}

/// The keysyms that type a text, each with whether Shift is held with it
/// whatever the keymap says: the `NAMED_KEYS` name keys, and every other
/// character is its own keysym.
fn keysyms(text: &str) -> Vec<(u32, bool)> {
    let mut keysyms = Vec::new();
    let mut rest = text;
    'text: while !rest.is_empty() {
        for (name, keysym, with_shift) in NAMED_KEYS {
            if let Some(after) = rest.strip_prefix(name) {
                keysyms.push((keysym, with_shift));
                rest = after;
                continue 'text;
            }
        }
        let mut characters = rest.chars();
        let Some(character) = characters.next() else {
            break;
        };
        keysyms.push((keysym_of(character), false));
        rest = characters.as_str();
    }
    keysyms
}

/// X11 keysyms: Latin-1 characters are their own code, other characters are
/// `0x0100_0000` plus their code point, and newline and tab are keys.
fn keysym_of(character: char) -> u32 {
    match character {
        '\n' | '\r' => RETURN,
        '\t' => TAB,
        ' '..='~' | '\u{a0}'..='\u{ff}' => u32::from(character),
        _ => 0x0100_0000 | u32::from(character),
    }
}

/// The server's keycode-to-keysym table.
struct Keymap {
    first_keycode: u8,
    per_keycode: usize,
    keysyms: Vec<u32>,
}

impl Keymap {
    fn read(connection: &RustConnection) -> Result<Self, UsageError> {
        let setup = connection.setup();
        let first_keycode = setup.min_keycode;
        let count = setup.max_keycode - first_keycode + 1;
        let reply = connection
            .get_keyboard_mapping(first_keycode, count)
            .map_err(failed("X request failed"))?
            .reply()
            .map_err(failed("could not read the X keymap"))?;
        Ok(Self {
            first_keycode,
            per_keycode: usize::from(reply.keysyms_per_keycode).max(1),
            keysyms: reply.keysyms,
        })
    }

    fn keycode_at(&self, row: usize) -> u8 {
        u8::try_from(usize::from(self.first_keycode) + row).unwrap_or(u8::MAX)
    }

    /// The keycode that types a keysym, and whether it takes Shift: the
    /// keysym in a row's first column types alone, in its second with Shift.
    fn find(&self, keysym: u32) -> Option<(u8, bool)> {
        self.keysyms
            .chunks(self.per_keycode)
            .enumerate()
            .find_map(|(row, columns)| {
                if columns.first() == Some(&keysym) {
                    Some((self.keycode_at(row), false))
                } else if columns.get(1) == Some(&keysym) {
                    Some((self.keycode_at(row), true))
                } else {
                    None
                }
            })
    }

    /// Maps a keysym onto a keycode that has none, in both columns so that
    /// Shift does not matter, and waits for clients to see the change.
    fn assign_spare(&mut self, connection: &RustConnection, keysym: u32) -> Result<u8, UsageError> {
        let row = self
            .keysyms
            .chunks(self.per_keycode)
            .position(|columns| columns.iter().all(|&column| column == 0))
            .ok_or_else(|| UsageError("the X keymap has no spare keycode".to_owned()))?;
        let keycode = self.keycode_at(row);
        let start = row * self.per_keycode;
        let columns = &mut self.keysyms[start..start + self.per_keycode];
        for (index, column) in columns.iter_mut().enumerate() {
            *column = if index < 2 { keysym } else { 0 };
        }
        connection
            .change_keyboard_mapping(
                1,
                keycode,
                u8::try_from(self.per_keycode).unwrap_or(u8::MAX),
                columns,
            )
            .map_err(failed("could not remap a keycode"))?;
        connection
            .sync()
            .map_err(failed("could not remap a keycode"))?;
        std::thread::sleep(KEYMAP_SETTLE);
        Ok(keycode)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead as _, BufReader};
    use std::process::Child;

    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{CreateWindowAux, EventMask, PropMode, WindowClass};

    use super::*;

    #[test]
    fn decode_pixels_reads_channels_by_mask() {
        // 0x80112233 in a BGRA visual: alpha 0x80, red 0x11, green 0x22,
        // blue 0x33.
        let rgba = decode_pixels(
            &0x8011_2233_u32.to_le_bytes(),
            [0x00ff_0000, 0x0000_ff00, 0x0000_00ff],
        )
        .unwrap();
        assert_eq!(rgba, vec![0x11, 0x22, 0x33, 0xff]);
        assert!(decode_pixels(&[0; 4], [0xffff_0000, 0xff00, 0xff]).is_err());
    }

    #[test]
    fn keysyms_spell_keys_and_characters() {
        assert_eq!(
            keysyms("aB{enter}\u{e9}\u{3b1}{escape}{down}{shift+pageup}{pagedown}{"),
            vec![
                (0x61, false),
                (0x42, false),
                (RETURN, false),
                (0xe9, false),
                (0x0100_03b1, false),
                (ESCAPE, false),
                (0xff54, false),
                (PAGE_UP, true),
                (PAGE_DOWN, false),
                (0x7b, false),
            ]
        );
    }

    /// An Xvfb that is ended when the test ends, passing or not.
    struct TestServer {
        child: Child,
        display: String,
    }

    impl TestServer {
        fn start() -> Self {
            // -displayfd picks a free display and writes its number to
            // stdout, so tests running at once never collide.
            let mut child = Command::new("Xvfb")
                .args([
                    "-displayfd",
                    "1",
                    "-screen",
                    "0",
                    "640x480x24",
                    "-nolisten",
                    "tcp",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("Xvfb starts: Linux dev machines need the xvfb package");
            let mut line = String::new();
            BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            let display = format!(":{}", line.trim());
            Self { child, display }
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            let _killed = self.child.kill().is_ok();
            let _waited = self.child.wait().is_ok();
        }
    }

    const TITLE: &str = "Deck (test)";

    /// A 200x100 window of a known color that reports its input events.
    fn open_window(display: &str) -> (RustConnection, Window) {
        let (connection, screen) = x11rb::connect(Some(display)).unwrap();
        let screen = &connection.setup().roots[screen];
        let window = connection.generate_id().unwrap();
        connection
            .create_window(
                screen.root_depth,
                window,
                screen.root,
                30,
                40,
                200,
                100,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new()
                    .background_pixel(0x0033_6699)
                    .event_mask(
                        EventMask::BUTTON_PRESS | EventMask::KEY_PRESS | EventMask::EXPOSURE,
                    ),
            )
            .unwrap();
        connection
            .change_property8(
                PropMode::REPLACE,
                window,
                AtomEnum::WM_NAME,
                AtomEnum::STRING,
                TITLE.as_bytes(),
            )
            .unwrap();
        connection.map_window(window).unwrap();
        connection.sync().unwrap();
        // Mapped and painted once the first Expose arrives.
        loop {
            if let Event::Expose(_) = connection.wait_for_event().unwrap() {
                break;
            }
        }
        (connection, window)
    }

    fn next_events(connection: &RustConnection) -> Vec<Event> {
        connection.sync().unwrap();
        std::iter::from_fn(|| connection.poll_for_event().unwrap()).collect()
    }

    #[test]
    fn capture_click_and_type_reach_the_window() {
        let server = TestServer::start();
        let (connection, _window) = open_window(&server.display);

        let image = capture(&server.display, TITLE).unwrap();
        assert_eq!((image.width, image.height), (200, 100));
        assert_eq!(&image.rgba[..4], &[0x33, 0x66, 0x99, 0xff]);

        click(&server.display, TITLE, 10, 20, false, true).unwrap();
        let presses: Vec<_> = next_events(&connection)
            .into_iter()
            .filter_map(|event| match event {
                Event::ButtonPress(press) => Some((press.detail, press.event_x, press.event_y)),
                _ => None,
            })
            .collect();
        assert_eq!(presses, vec![(3, 10, 20)]);

        type_text(&server.display, TITLE, "aB\u{e9}{enter}").unwrap();
        let keymap = Keymap::read(&connection).unwrap();
        let typed: Vec<u32> = next_events(&connection)
            .into_iter()
            .filter_map(|event| match event {
                Event::KeyPress(press) => {
                    let row = usize::from(press.detail - keymap.first_keycode);
                    let shifted =
                        u16::from(press.state) & u16::from(xproto::KeyButMask::SHIFT) != 0;
                    let column = row * keymap.per_keycode + usize::from(shifted);
                    Some(keymap.keysyms[column])
                }
                _ => None,
            })
            .filter(|&keysym| keysym != SHIFT_L)
            .collect();
        assert_eq!(typed, vec![0x61, 0x42, 0xe9, RETURN]);

        // A named key with Shift held: the key, pressed while Shift is down.
        type_text(&server.display, TITLE, "{shift+pageup}{pagedown}").unwrap();
        let pages: Vec<(u32, bool)> = next_events(&connection)
            .into_iter()
            .filter_map(|event| match event {
                Event::KeyPress(press) => {
                    let row = usize::from(press.detail - keymap.first_keycode);
                    let shifted =
                        u16::from(press.state) & u16::from(xproto::KeyButMask::SHIFT) != 0;
                    Some((keymap.keysyms[row * keymap.per_keycode], shifted))
                }
                _ => None,
            })
            .filter(|&(keysym, _)| keysym != SHIFT_L)
            .collect();
        assert_eq!(pages, vec![(PAGE_UP, true), (PAGE_DOWN, false)]);

        wheel(&server.display, TITLE, 30, 40, -2).unwrap();
        let notches: Vec<_> = next_events(&connection)
            .into_iter()
            .filter_map(|event| match event {
                Event::ButtonPress(press) => Some((press.detail, press.event_x, press.event_y)),
                _ => None,
            })
            .collect();
        assert_eq!(notches, vec![(WHEEL_DOWN, 30, 40), (WHEEL_DOWN, 30, 40)]);
    }
}
