use std::fs::File;
use windows::Win32::System::{
    JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    },
    Threading::GetCurrentProcess,
};

/// In a dedicated wrapper only. Ensure the command cannot outlive its owner.
pub fn protect(_ticket: &File) -> anyhow::Result<()> {
    // Assign the wrapper before spawning. A child inherits job membership,
    // never the handle. The kernel closes this sole handle on wrapper exit,
    // including Ctrl-C. Closing it sooner would also terminate the wrapper.
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: The job is private, limits is initialized and the current
    // process pseudo-handle remains valid for the duration of the call.
    unsafe {
        let job = CreateJobObjectW(None, None)?;
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            u32::try_from(size_of_val(&limits))?,
        )?;
        AssignProcessToJobObject(job, GetCurrentProcess())?;
    }
    Ok(())
}
