//! The `--execute` command's whole process tree, killed as one unit.
//!
//! Unix: the command leads its own process group, and the group gets
//! SIGKILL. Windows: the command is put in a Job Object, and the job is
//! terminated. Either way, what the command started dies with it.

use tokio::process::{Child, Command};

/// A running command's process tree. Dropped while armed (the run was
/// abandoned: the worker is stopping), it kills the tree.
pub struct Tree {
    armed: bool,
    #[cfg(unix)]
    pgid: Option<u32>,
    #[cfg(windows)]
    job: Option<job::Job>,
}

impl Tree {
    /// Make `cmd`'s tree killable. Call before `spawn`.
    pub fn prepare(cmd: &mut Command) {
        // Its own process group: the child's pid is then the group id.
        #[cfg(unix)]
        cmd.process_group(0);
        #[cfg(not(unix))]
        let _ = cmd;
    }

    /// The tree of the just-spawned `child`, armed.
    ///
    /// On Windows the child joins its job a moment after it starts, so a
    /// process it creates in that moment is outside the tree.
    pub fn of(child: &Child) -> Self {
        Self {
            armed: true,
            #[cfg(unix)]
            pgid: child.id(),
            #[cfg(windows)]
            job: job::Job::holding(child),
        }
    }

    /// Kill everything in the tree, once. The caller still kills and reaps
    /// the command itself, which also covers a tree that could not be set up.
    pub fn kill(&mut self) {
        if !std::mem::take(&mut self.armed) {
            return;
        }
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.and_then(|pid| libc::pid_t::try_from(pid).ok()) {
            if pgid > 1 {
                // SAFETY: killpg only sends a signal; any pgid value is memory-safe.
                unsafe {
                    libc::killpg(pgid, libc::SIGKILL);
                }
            }
        }
        #[cfg(windows)]
        if let Some(job) = &self.job {
            job.terminate();
        }
    }

    /// The command ended by itself and was reaped. Its pid may be reused,
    /// and whatever it left running is not ours to kill.
    pub fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(windows)]
mod job {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, TerminateJobObject,
    };

    /// A Job Object: the command and every process it starts from then on.
    pub struct Job(HANDLE);

    // SAFETY: the handle names a kernel object, and the three calls made on
    // it (assign, terminate, close) are safe from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        /// A job holding `child`. `None` when Windows refuses the job or the
        /// child can't join it (it already exited).
        pub fn holding(child: &tokio::process::Child) -> Option<Self> {
            let process = child.raw_handle()?;
            // SAFETY: null attributes and a null name are valid arguments.
            // The handle returned is owned by `Job`, which closes it once.
            let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if job.is_null() {
                return None;
            }
            let job = Self(job);
            // SAFETY: both handles are open for the length of the call.
            let joined = unsafe { AssignProcessToJobObject(job.0, process) };
            (joined != 0).then_some(job)
        }

        /// End every process in the job.
        pub fn terminate(&self) {
            // SAFETY: the handle stays open until `drop`.
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle came from CreateJobObjectW and is closed here only.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}
