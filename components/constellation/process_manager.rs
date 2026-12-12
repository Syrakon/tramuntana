/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::process::{Child, ExitStatus};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Select};
use log::{debug, warn};
use profile_traits::mem::{ProfilerChan, ProfilerMsg};
use servo_base::generic_channel::SendError;

pub enum Process {
    Unsandboxed(Child),
    Sandboxed(u32),
}

impl Process {
    fn pid(&self) -> u32 {
        match self {
            Self::Unsandboxed(child) => child.id(),
            Self::Sandboxed(pid) => *pid,
        }
    }

    /// Collect the exit status of a process that has closed its lifeline. This returns at
    /// once: how long the process takes to end is up to the content it ran, and the
    /// constellation, which every page depends on, cannot stop for it.
    fn reap(self) {
        match self {
            Self::Unsandboxed(child) => {
                let pid = child.id();
                let reaper = thread::Builder::new()
                    .name(format!("Reaper-{pid}"))
                    .spawn(move || reap_child(child, EXIT_GRACE_PERIOD));
                if let Err(error) = reaper {
                    warn!("Could not start the thread that reaps process {pid}: {error}");
                }
            },
            Self::Sandboxed(_pid) => {
                // TODO: use nix::waitpid() on supported platforms.
                warn!("reap() is not yet implemented for sandboxed processes.");
            },
        }
    }
}

/// How long a content process may take to end once its event loop is gone.
const EXIT_GRACE_PERIOD: Duration = Duration::from_secs(5);
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Wait for `child` to end, and kill it when it is still there after `grace_period`.
fn reap_child(mut child: Child, grace_period: Duration) -> Option<ExitStatus> {
    let pid = child.id();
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
}
