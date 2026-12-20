/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};
use std::{io, thread};

use crossbeam_channel::{Receiver, Select};
use log::{debug, warn};
#[cfg(unix)]
use nix::errno::Errno;
#[cfg(unix)]
use nix::sys::signal::{Signal, kill};
#[cfg(unix)]
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
#[cfg(unix)]
use nix::unistd::Pid;
use profile_traits::mem::{ProfilerChan, ProfilerMsg};
use servo_base::generic_channel::SendError;

pub enum Process {
    Unsandboxed(Child),
    #[cfg(unix)]
    Sandboxed(SandboxedChild),
}

/// A child process that was not started through [`std::process::Command`], known only by its
/// pid. The pid stays ours until the child is waited for, so a signal cannot reach another
/// process that got the same number.
#[cfg(unix)]
pub struct SandboxedChild(Pid);

#[cfg(unix)]
impl SandboxedChild {
    /// `None` when `pid` is not that of a single process. `kill` and `waitpid` take zero and
    /// negative numbers to mean groups of processes, and -1 is also what a failed `fork` returns.
    pub fn new(pid: i32) -> Option<Self> {
        (pid > 0).then(|| Self(Pid::from_raw(pid)))
    }
}

/// What reaping needs of a child process, however it was started.
trait Reapable {
    type Status;

    fn pid(&self) -> u32;
    /// The status of the process if it has ended, without waiting for it.
    fn try_wait(&mut self) -> io::Result<Option<Self::Status>>;
    fn kill(&mut self) -> io::Result<()>;
    fn wait(&mut self) -> io::Result<Self::Status>;
}

impl Reapable for Child {
    type Status = ExitStatus;

    fn pid(&self) -> u32 {
        self.id()
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        Child::try_wait(self)
    }

    fn kill(&mut self) -> io::Result<()> {
        Child::kill(self)
    }

    fn wait(&mut self) -> io::Result<ExitStatus> {
        Child::wait(self)
    }
}

#[cfg(unix)]
impl Reapable for SandboxedChild {
    type Status = WaitStatus;

    fn pid(&self) -> u32 {
        self.0.as_raw().unsigned_abs()
    }

    fn try_wait(&mut self) -> io::Result<Option<WaitStatus>> {
        match waitpid(self.0, Some(WaitPidFlag::WNOHANG))? {
            WaitStatus::StillAlive => Ok(None),
            status => Ok(Some(status)),
        }
    }

    fn kill(&mut self) -> io::Result<()> {
        Ok(kill(self.0, Signal::SIGKILL)?)
    }

    fn wait(&mut self) -> io::Result<WaitStatus> {
        loop {
            match waitpid(self.0, None) {
                Err(Errno::EINTR) => {},
                result => return Ok(result?),
            }
        }
    }
}

impl Process {
    fn pid(&self) -> u32 {
        match self {
            Self::Unsandboxed(child) => child.id(),
            #[cfg(unix)]
            Self::Sandboxed(child) => child.pid(),
        }
    }

    /// Collect the exit status of a process that has closed its lifeline. This returns at
    /// once: how long the process takes to end is up to the content it ran, and the
    /// constellation, which every page depends on, cannot stop for it.
    fn reap(self) {
        match self {
            Self::Unsandboxed(child) => reap_in_background(child),
            #[cfg(unix)]
            Self::Sandboxed(child) => reap_in_background(child),
        }
    }
}

fn reap_in_background(child: impl Reapable + Send + 'static) {
    let pid = child.pid();
    let reaper = thread::Builder::new()
        .name(format!("Reaper-{pid}"))
        .spawn(move || {
            reap_child(child, EXIT_GRACE_PERIOD);
        });
    if let Err(error) = reaper {
        warn!("Could not start the thread that reaps process {pid}: {error}");
    }
}

/// How long a content process may take to end once its event loop is gone.
const EXIT_GRACE_PERIOD: Duration = Duration::from_secs(5);
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Wait for `child` to end, and kill it when it is still there after `grace_period`.
fn reap_child<C: Reapable>(mut child: C, grace_period: Duration) -> Option<C::Status> {
    let pid = child.pid();
    let deadline = Instant::now() + grace_period;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(EXIT_POLL_INTERVAL),
            Ok(None) => break,
            Err(error) => {
                warn!("Could not wait for process {pid}: {error}");
                return None;
            },
        }
    }
    warn!("Process {pid} did not end in {grace_period:?}, killing it");
    if let Err(error) = child.kill() {
        warn!("Could not kill process {pid}: {error}");
        return None;
    }
    child
        .wait()
        .inspect_err(|error| warn!("Could not wait for process {pid}: {error}"))
        .ok()
}

type ProcessReceiver = Receiver<Result<(), SendError>>;

pub(crate) struct ProcessManager {
    processes: Vec<(Process, ProcessReceiver)>,
    mem_profiler_chan: ProfilerChan,
}

impl ProcessManager {
    pub fn new(mem_profiler_chan: ProfilerChan) -> Self {
        Self {
            processes: vec![],
            mem_profiler_chan,
        }
    }

    pub fn add(&mut self, receiver: ProcessReceiver, process: Process) {
        debug!("Adding process pid={}", process.pid());
        self.processes.push((process, receiver));
    }

    pub fn register<'a>(&'a self, select: &mut Select<'a>) {
        for (_, receiver) in &self.processes {
            select.recv(receiver);
        }
    }

    pub fn receiver_at(&self, index: usize) -> &ProcessReceiver {
        let (_, receiver) = &self.processes[index];
        receiver
    }

    #[servo_tracing::instrument(skip_all)]
    pub fn remove(&mut self, index: usize) {
        let (process, _) = self.processes.swap_remove(index);
        debug!("Removing process pid={}", process.pid());
        // Unregister this process system memory profiler
        self.mem_profiler_chan
            .send(ProfilerMsg::UnregisterReporter(format!(
                "system-content-{}",
                process.pid()
            )));
        process.reap();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::process::Command;

    use super::*;

    #[test]
    fn a_process_that_ends_is_reaped_with_its_status() {
        let child = Command::new("sh").args(["-c", "exit 3"]).spawn().unwrap();
        let status = reap_child(child, Duration::from_secs(30)).unwrap();
        assert_eq!(status.code(), Some(3));
    }

    #[test]
    fn a_process_that_does_not_end_is_killed() {
        let child = Command::new("sleep").arg("600").spawn().unwrap();
        let status = reap_child(child, Duration::from_millis(100)).unwrap();
        assert_eq!(status.code(), None);
    }

    /// Start `command` and keep only its pid, as happens with a sandboxed process.
    fn spawn_sandboxed(command: &mut Command) -> SandboxedChild {
        let pid = command.spawn().unwrap().id();
        SandboxedChild::new(pid.try_into().unwrap()).unwrap()
    }

    #[test]
    fn a_sandboxed_process_that_ends_is_reaped_with_its_status() {
        let child = spawn_sandboxed(Command::new("sh").args(["-c", "exit 3"]));
        let pid = child.0;
        let status = reap_child(child, Duration::from_secs(30)).unwrap();
        assert_eq!(status, WaitStatus::Exited(pid, 3));
        assert_eq!(waitpid(pid, None), Err(Errno::ECHILD));
    }

    #[test]
    fn a_sandboxed_process_that_does_not_end_is_killed() {
        let child = spawn_sandboxed(Command::new("sleep").arg("600"));
        let pid = child.0;
        let status = reap_child(child, Duration::from_millis(100)).unwrap();
        assert_eq!(status, WaitStatus::Signaled(pid, Signal::SIGKILL, false));
        assert_eq!(waitpid(pid, None), Err(Errno::ECHILD));
    }

    #[test]
    fn a_pid_that_means_several_processes_is_refused() {
        assert!(SandboxedChild::new(-1).is_none());
        assert!(SandboxedChild::new(0).is_none());
    }
}
