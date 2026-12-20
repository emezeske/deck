//! A browser can be registered for HTTPS while Windows still asks which
//! application should handle local .htm files.
use anyhow::{Context as _, ensure};
use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use windows::Win32::UI::Shell::{
    ASSOCF_IS_PROTOCOL, ASSOCF_NOTRUNCATE, ASSOCSTR_EXECUTABLE, AssocQueryStringW,
};
use windows::core::{PWSTR, w};

pub(super) fn open_html(path: &Path) -> anyhow::Result<()> {
    ensure!(path.is_absolute(), "Expected an absolute HTML path");
    let mut buffer = vec![0u16; 32768];
    let mut length = u32::try_from(buffer.len())?;
    // SAFETY: The protocol and verb are terminated UTF-16 strings. The
    // writable buffer holds length wide characters for the synchronous call.
    unsafe {
        AssocQueryStringW(
            ASSOCF_IS_PROTOCOL | ASSOCF_NOTRUNCATE,
            ASSOCSTR_EXECUTABLE,
            w!("https"),
            w!("open"),
            Some(PWSTR(buffer.as_mut_ptr())),
            &raw mut length,
        )
    }
    .ok()
    .context("Finding the default web browser")?;
    let name = buffer
        .get(..length as usize)
        .and_then(|s| s.strip_suffix(&[0]))
        .context("Invalid web browser registration")?;
    let browser = PathBuf::from(OsString::from_wide(name));
    ensure!(browser.is_absolute(), "Expected an absolute browser path");
    // Pass one literal file argument. The browser owns its own lifetime.
    std::process::Command::new(browser)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("Opening the HTML document in the default browser")?;
    Ok(())
}
