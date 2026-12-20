/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Memory profiling functions.

use std::borrow::ToOwned;
use std::collections::HashMap;
use std::fs::File;
use std::thread;

use log::{debug, warn};
use profile_traits::mem::{
    MemoryReport, MemoryReportResult, ProfilerChan, ProfilerMsg, Report, Reporter, ReporterRequest,
    ReportsChan,
};
use servo_base::generic_channel::{self, GenericCallback, GenericReceiver};

use crate::system_reporter;

const LOG_FILE_VAR: &str = "UNTRACKED_LOG_FILE";

pub struct Profiler {
    /// The port through which messages are received.
    pub port: GenericReceiver<ProfilerMsg>,

    /// Registered memory reporters.
    reporters: HashMap<String, Reporter>,
}

impl Profiler {
    pub fn create() -> ProfilerChan {
        let (chan, port) = generic_channel::channel().unwrap();

        if servo_allocator::is_tracking_unmeasured() && std::env::var(LOG_FILE_VAR).is_err() {
            eprintln!("Allocation tracking is enabled but {LOG_FILE_VAR} is unset.");
            servo_allocator::disable_unmeasured_tracking();
        }

        // Always spawn the memory profiler. If there is no timer thread it won't receive regular
        // `Print` events, but it will still receive the other events.
        thread::Builder::new()
            .name("MemoryProfiler".to_owned())
            .spawn(move || {
                let mut mem_profiler = Profiler::new(port);
                mem_profiler.start();
            })
            .expect("Thread spawning failed");

        let mem_profiler_chan = ProfilerChan(chan);

        // Register the system memory reporter, which will run on its own thread. It never needs to
        // be unregistered, because as long as the memory profiler is running the system memory
        // reporter can make measurements.
        let callback = GenericCallback::new(|message| {
            let request: ReporterRequest = message.unwrap();
            system_reporter::collect_reports(request)
        })
        .expect("Could not create system reporter callback");
        mem_profiler_chan.send(ProfilerMsg::RegisterReporter(
            "system-main".to_owned(),
            Reporter(callback),
        ));

        mem_profiler_chan
    }

    pub fn new(port: GenericReceiver<ProfilerMsg>) -> Profiler {
        Profiler {
            port,
            reporters: HashMap::new(),
        }
    }

    pub fn start(&mut self) {
        while let Ok(msg) = self.port.recv() {
            if !self.handle_msg(msg) {
                break;
            }
        }
    }

    fn handle_msg(&mut self, msg: ProfilerMsg) -> bool {
        match msg {
            ProfilerMsg::RegisterReporter(name, reporter) => {
                debug!("Registering memory reporter: {}", name);
                // Content processes register themselves, and one that dies may leave its
                // reporter behind: when the system hands its pid to another process, the name
                // comes back. The newest reporter is the one that can still answer.
                if self.reporters.insert(name.clone(), reporter).is_some() {
                    warn!("Memory reporter {name} was already registered, replacing it");
                }
                true
            },

            ProfilerMsg::UnregisterReporter(name) => {
                debug!("Unregistering memory reporter: {}", name);
                // The constellation unregisters a content process when it ends, which may be
                // before the process got to register, or after a report found it gone and
                // `collect_reports` forgot it. Either way there is nothing left to do.
                if self.reporters.remove(&name).is_none() {
                    debug!("Memory reporter {name} was not registered");
                }
                true
            },

            ProfilerMsg::Report(sender) => {
                let main_pid = std::process::id();

                let reports = self.collect_reports();
                // Turn the pid -> reports map into a vector and add the
                // hint to find the main process.
                let results: Vec<MemoryReport> = reports
                    .into_iter()
                    .map(|(pid, reports)| MemoryReport {
                        pid,
                        reports,
                        is_main_process: pid == main_pid,
                    })
                    .collect();
                let _ = sender.send(MemoryReportResult { results });

                if let Ok(value) = std::env::var(LOG_FILE_VAR) {
                    match File::create(&value) {
                        Ok(file) => {
                            servo_allocator::dump_unmeasured(file);
                        },
                        Err(error) => {
                            log::error!("Error creating log file: {error:?}");
                        },
                    }
                }
                true
            },
            ProfilerMsg::Exit => false,
        }
    }

    /// Returns a map of pid -> reports
    fn collect_reports(&mut self) -> HashMap<u32, Vec<Report>> {
        let mut result = HashMap::new();

        // A process that ends never unregisters its reporters: forget them
        // rather than letting the first report after that take this thread down.
        self.reporters.retain(|name, reporter| {
            let Some((chan, port)) = generic_channel::channel() else {
                return true;
            };
            if let Err(error) = reporter.collect_reports(ReportsChan(chan)) {
                debug!("Dropping memory reporter {name}, which is gone: {error:?}");
                return false;
            }
            if let Ok(mut reports) = port.recv() {
                result
                    .entry(reports.pid)
                    .or_insert(vec![])
                    .append(&mut reports.reports);
            }
            true
        });
        result
    }
}

#[cfg(test)]
mod tests {
    use profile_traits::mem::{ProcessReports, ReportKind};

    use super::*;

    /// A reporter that answers with a single report of `size` bytes.
    fn reporter(size: usize) -> Reporter {
        let callback = GenericCallback::new(move |message| {
            let request: ReporterRequest = message.unwrap();
            request
                .reports_channel
                .send(ProcessReports::new(vec![Report {
                    path: vec!["test".to_owned()],
                    kind: ReportKind::ExplicitJemallocHeapSize,
                    size,
                }]));
        });
        Reporter(callback.unwrap())
    }

    fn profiler() -> Profiler {
        let (_chan, port) = generic_channel::channel().unwrap();
        Profiler::new(port)
    }

    fn register(profiler: &mut Profiler, name: &str, size: usize) -> bool {
        profiler.handle_msg(ProfilerMsg::RegisterReporter(
            name.to_owned(),
            reporter(size),
        ))
    }

    fn unregister(profiler: &mut Profiler, name: &str) -> bool {
        profiler.handle_msg(ProfilerMsg::UnregisterReporter(name.to_owned()))
    }

    fn reported_sizes(profiler: &mut Profiler) -> Vec<usize> {
        let mut sizes: Vec<usize> = profiler
            .collect_reports()
            .into_values()
            .flatten()
            .map(|report| report.size)
            .collect();
        sizes.sort_unstable();
        sizes
    }

    #[test]
    fn a_process_that_ends_before_it_registers_does_not_stop_the_profiler() {
        let mut profiler = profiler();
        assert!(register(&mut profiler, "system-main", 1));
        assert!(unregister(&mut profiler, "system-content-7"));
        assert_eq!(reported_sizes(&mut profiler), [1]);
    }

    #[test]
    fn a_name_that_comes_back_belongs_to_the_newest_reporter() {
        let mut profiler = profiler();
        assert!(register(&mut profiler, "system-content-7", 1));
        assert!(register(&mut profiler, "system-content-7", 2));
        assert_eq!(reported_sizes(&mut profiler), [2]);
    }

    #[test]
    fn an_unregistered_reporter_is_not_asked_again() {
        let mut profiler = profiler();
        assert!(register(&mut profiler, "system-main", 1));
        assert!(register(&mut profiler, "system-content-7", 2));
        assert!(unregister(&mut profiler, "system-content-7"));
        assert_eq!(reported_sizes(&mut profiler), [1]);
    }
}
