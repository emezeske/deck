//! Rename relative to the validated directory handle, without replacement.
use cap_fs_ext::{FollowSymlinks, OpenOptionsFollowExt as _};
use cap_std::fs::{Dir, OpenOptions, OpenOptionsExt as _};
use std::ffi::c_void;
use std::os::windows::io::AsRawHandle as _;

#[repr(C)]
struct RenameInformation {
    replace: u32,
    root: *mut c_void,
    length: u32,
    name: [u16; 256],
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtSetInformationFile(
        file: *mut c_void,
        status: *mut [usize; 2],
        information: *const RenameInformation,
        length: u32,
        class: u32,
    ) -> i32;
    fn RtlNtStatusToDosError(status: i32) -> u32;
}

pub(crate) fn rename_new(parent: &Dir, name: &str, target: &str) -> std::io::Result<()> {
    const DELETE: u32 = 0x10000;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_RENAME_INFORMATION: u32 = 10;
    let file = parent.open_with(
        name,
        OpenOptions::new()
            .read(true)
            .access_mode(DELETE)
            .custom_flags(BACKUP_SEMANTICS)
            .follow(FollowSymlinks::No),
    )?;
    let mut info = RenameInformation {
        replace: 0,
        root: parent.as_raw_handle(),
        length: 0,
        name: [0; 256],
    };
    for (i, unit) in target.encode_utf16().enumerate() {
        *info
            .name
            .get_mut(i)
            .ok_or(std::io::ErrorKind::InvalidInput)? = unit;
        info.length += 2;
    }
    let mut io_status = [0usize; 2];
    // SAFETY: Both handles and the two-word IO_STATUS_BLOCK remain valid
    // throughout the synchronous call. The inline name length is in bytes.
    let status = unsafe {
        NtSetInformationFile(
            file.as_raw_handle(),
            &raw mut io_status,
            &raw const info,
            u32::try_from(std::mem::size_of_val(&info)).expect("fixed size structure"),
            FILE_RENAME_INFORMATION,
        )
    };
    if status < 0 {
        // SAFETY: This converter takes an NTSTATUS by value.
        let code = unsafe { RtlNtStatusToDosError(status) };
        return Err(std::io::Error::from_raw_os_error(code.cast_signed()));
    }
    Ok(())
}
