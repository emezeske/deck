//! Rename relative to the validated directory handle, without replacement.
pub(super) mod gpu;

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

// The generic group launcher enumerates every thread on Windows to resume
// the suspended child. Rust already gives us its primary thread handle.
use std::os::windows::{
    io::{FromRawHandle as _, OwnedHandle, RawHandle},
    process::{ChildExt as _, CommandExt as _},
};
use std::process::{Child, Command, ExitStatus};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> RawHandle;
    fn AssignProcessToJobObject(job: RawHandle, process: RawHandle) -> i32;
    fn TerminateJobObject(job: RawHandle, code: u32) -> i32;
    fn ResumeThread(thread: RawHandle) -> u32;
    fn WaitForSingleObject(handle: RawHandle, milliseconds: u32) -> u32;
}

pub(crate) struct Job {
    child: Child,
    group: OwnedHandle,
}

impl Job {
    pub(crate) fn pipes(
        &mut self,
    ) -> (
        &mut Option<std::process::ChildStdin>,
        &mut Option<std::process::ChildStdout>,
    ) {
        (&mut self.child.stdin, &mut self.child.stdout)
    }

    pub(crate) fn spawn(command: &mut Command) -> std::io::Result<Self> {
        const CREATE_SUSPENDED: u32 = 4;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // SAFETY: Both parameters are optional. The new, unnamed job has one owner.
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: The handle is valid and ownership transfers exactly once.
        let group = unsafe { OwnedHandle::from_raw_handle(handle) };
        let mut child = command
            .creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW)
            .spawn()?;
        // SAFETY: All three handles remain live and belong to this job and child.
        // Assign before resuming so descendants cannot escape cancellation.
        let failed = unsafe {
            AssignProcessToJobObject(group.as_raw_handle(), child.as_raw_handle()) == 0
                || ResumeThread(child.main_thread_handle().as_raw_handle()) == u32::MAX
        };
        if failed {
            let error = std::io::Error::last_os_error();
            child.kill()?;
            return Err(error);
        }
        Ok(Self { child, group })
    }

    pub(crate) fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    pub(crate) fn wait_interval(&self) -> std::io::Result<()> {
        const WAIT_FAILED: u32 = u32::MAX;
        // SAFETY: Child owns the process handle for this bounded wait.
        // Both timeout and exit return to the status and cancellation checks.
        if unsafe { WaitForSingleObject(self.child.as_raw_handle(), 20) } == WAIT_FAILED {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    pub(crate) fn kill(&self) -> std::io::Result<()> {
        // SAFETY: The job belongs to this run and remains open during the call.
        if unsafe { TerminateJobObject(self.group.as_raw_handle(), 1) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}
