//! Minimal Windows Job Object wrapper.
//!
//! A job with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` owns every process assigned
//! to it and every descendant those processes create. Closing the handle (or
//! calling `terminate`) therefore also kills children that detached from the
//! original process tree, including when the leader exited normally first.
//!
//! This is deliberately the only unsafe module in the crate. It is a thin
//! wrapper around documented `windows-sys` calls with no aliasing or lifetime
//! tricks. Handles are stored as `usize` so the type is `Send` without an
//! additional unsafe impl.

#![allow(unsafe_code)]

use std::mem::size_of;

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};

#[derive(Debug)]
pub struct WinJob {
    handle: usize,
}

impl WinJob {
    pub fn create() -> Option<Self> {
        // SAFETY: a null security descriptor and unnamed job are valid inputs;
        // the returned handle is checked before use.
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if handle.is_null() {
                return None;
            }
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                CloseHandle(handle);
                return None;
            }
            Some(Self {
                handle: handle as usize,
            })
        }
    }

    /// Assign a process to the job. Returns false (and leaves the caller to
    /// fall back to `taskkill /T`) when the process handle cannot be opened or
    /// the process already belongs to an incompatible job.
    pub fn assign(&self, pid: u32) -> bool {
        // SAFETY: OpenProcess and AssignProcessToJobObject take plain handles;
        // both results are checked and the process handle is always closed.
        unsafe {
            let handle = self.handle as HANDLE;
            let process = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if process.is_null() {
                return false;
            }
            let ok = AssignProcessToJobObject(handle, process);
            CloseHandle(process);
            ok != 0
        }
    }

    /// Number of processes still active in the job, if the query succeeds.
    pub fn active_processes(&self) -> Option<u32> {
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        // SAFETY: `info` has the exact documented layout and size for
        // JobObjectBasicAccountingInformation; the handle is owned by self.
        let ok = unsafe {
            QueryInformationJobObject(
                self.handle as HANDLE,
                JobObjectBasicAccountingInformation,
                &mut info as *mut _ as *mut std::ffi::c_void,
                size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        (ok != 0).then_some(info.ActiveProcesses)
    }

    /// Kill every process in the job. Safe to call after the leader exited.
    pub fn terminate(&self) {
        // SAFETY: the handle was created by CreateJobObjectW and is owned by
        // this value until Drop; TerminateJobObject is valid on it.
        unsafe {
            let _ = TerminateJobObject(self.handle as HANDLE, 1);
        }
    }
}

impl Drop for WinJob {
    fn drop(&mut self) {
        // SAFETY: this is the only owner of the handle. Closing a
        // KILL_ON_JOB_CLOSE job also terminates any remaining processes.
        unsafe {
            CloseHandle(self.handle as HANDLE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_and_drops_a_kill_on_close_job() {
        let job = WinJob::create();
        assert!(job.is_some());
        if let Some(job) = job {
            job.terminate();
        }
    }
}
