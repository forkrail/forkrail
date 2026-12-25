//! The function role's keys, which Lambda puts in this process's environment.
//!
//! An app that runs as the shared role never gets them (app.rs `keep_role_keys_out`), but it runs
//! as the same user as this process, and Lambda refuses to close this process to it
//! (`PR_SET_DUMPABLE`, main.rs): it can read our environment and memory (checked on Lambda with an
//! app that looks for them). So before anything of the app's runs, whatever needs the keys is done
//! in a process of its own (`apart`), which leaves no copy of them here, and they're overwritten in
//! ours (`forget`).

use std::fs::File;
use std::io::{Error, Read, Result, Write};
use std::os::fd::FromRawFd;
use std::panic::{AssertUnwindSafe, catch_unwind};

use forkrail_common::install::{ROLE_KEY_VARS, SHARED_ROLE_ENV};

/// Whether the function runs as the role all projects share, whose keys no app gets.
pub fn shared_role() -> bool {
    crate::userenv::var(SHARED_ROLE_ENV).as_deref() == Some("1")
}

/// What `work` returns, done in a child process that has ended by then: what it read and worked
/// out on the way is gone with it. Empty when it returned None.
///
/// # Safety
/// No other thread may run yet: the child has this thread alone.
pub unsafe fn apart(work: impl FnOnce() -> Option<Vec<u8>>) -> Result<Vec<u8>> {
    let mut pipe = [0; 2];
    // SAFETY: the pipe's two ends are ours, each closed once: by the `File` made of it, or here.
    // The child never returns from here, nor unwinds.
    unsafe {
        if libc::pipe(pipe.as_mut_ptr()) != 0 {
            return Err(Error::last_os_error());
        }
        let [from, to] = pipe;
        match libc::fork() {
            -1 => {
                let e = Error::last_os_error();
                libc::close(from);
                libc::close(to);
                Err(e)
            }
            0 => {
                let done = catch_unwind(AssertUnwindSafe(|| work().is_none_or(|out| File::from_raw_fd(to).write_all(&out).is_ok())));
                libc::_exit(i32::from(!matches!(done, Ok(true))))
            }
            child => {
                libc::close(to);
                let mut out = Vec::new();
                let read = File::from_raw_fd(from).read_to_end(&mut out);
                libc::waitpid(child, std::ptr::null_mut(), 0);
                read.map(|_| out)
            }
        }
    }
}

/// Overwrite the role's keys where the kernel put them, which is what `/proc/<pid>/environ` shows,
/// and take them out of the environment.
///
/// # Safety
/// No other thread may run yet: one could be reading the environment.
pub unsafe fn forget() {
    for name in ROLE_KEY_VARS {
        let Ok(c_name) = std::ffi::CString::new(name) else { continue };
        // SAFETY: `getenv` gives a string of the environment, writable and ended by a zero, and
        // nothing else reads or changes it meanwhile.
        unsafe {
            let value = libc::getenv(c_name.as_ptr());
            if !value.is_null() {
                for i in 0..libc::strlen(value) {
                    value.add(i).write_volatile(0);
                }
            }
            std::env::remove_var(name);
        }
    }
}
