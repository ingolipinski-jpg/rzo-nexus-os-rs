//! Serializes settings writes and applies the existing runtime reload outside
//! the HTTP task. The reservation spans the config write and the reload;
//! no request pointer or socket is passed to the worker.

use core::ffi::{c_void, CStr};
use std::sync::{Condvar, Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, Ordering};
use crate::idf::httpd::Request;
use crate::idf::EspErr;
use crate::log::log;

const TAG: &CStr = c"rzo_settings";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Job {
    Reload,
    VerifyAndReload([bool; 2]),
}

struct Queue {
    busy: AtomicBool,
    pending: Mutex<Option<Job>>,
    wake: Condvar,
}

impl Queue {
    const fn new() -> Self {
        Self { busy: AtomicBool::new(false), pending: Mutex::new(None), wake: Condvar::new() }
    }

    fn reserve(&self) -> Option<Reservation<'_>> {
        self.busy.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok().map(|_| Reservation { queue: self, armed: true })
    }

    fn take(&self) -> Job {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(job) = pending.take() {
                return job;
            }
            pending = self.wake.wait(pending).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn finish(&self) {
        self.busy.store(false, Ordering::Release);
    }
}

pub(crate) struct Reservation<'a> {
    queue: &'a Queue,
    armed: bool,
}

impl Reservation<'_> {
    pub(crate) fn enqueue(mut self, job: Job) {
        *self.queue.pending.lock().unwrap_or_else(|e| e.into_inner()) = Some(job);
        self.armed = false;
        self.queue.wake.notify_one();
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.queue.finish();
        }
    }
}

static QUEUE: Queue = Queue::new();
static STARTED: OnceLock<bool> = OnceLock::new();

pub(crate) fn start() {
    STARTED.get_or_init(|| {
        let ok = crate::idf::task::create_internal(run, c"rzo_settings", 6144, 2);
        if !ok {
            log!(Error, TAG, "Settings worker unavailable; settings writes return 503");
        }
        ok
    });
}

pub(crate) fn reserve(req: &mut Request) -> Result<Reservation<'static>, EspErr> {
    if STARTED.get() == Some(&true) {
        if let Some(ticket) = QUEUE.reserve() {
            return Ok(ticket);
        }
    }
    // Reject before changing any config. The client can retry after the
    // previous update has finished. Read-only routes remain available.
    req.set_status(c"503 Service Unavailable");
    req.set_hdr(c"Retry-After", c"1");
    req.set_type(c"text/plain");
    Err(req.send(b"Settings update busy or unavailable; retry later"))
}

unsafe extern "C" fn run(_: *mut c_void) {
    loop {
        let job = QUEUE.take();
        let start = crate::util::cutil::now_us();
        log!(Info, TAG, "Settings apply begin");
        // Request persistence even if a runtime subsystem takes longer to
        // reload. The existing NVS worker still owns flash writes.
        crate::config::nvs::request_flush();
        if let Job::VerifyAndReload(changed) = job {
            crate::http::v2::settings::rerun_verification(changed);
        }
        crate::http::sources::reload_settings();
        log!(Info, TAG, "Settings apply complete ({} ms)",
            (crate::util::cutil::now_us() - start) / 1000);
        QUEUE.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_or_invalid_request_releases_reservation() {
        let q = Queue::new();
        let ticket = q.reserve().unwrap();
        assert!(q.reserve().is_none());
        drop(ticket);
        assert!(q.reserve().is_some());
    }

    #[test]
    fn queued_and_running_job_excludes_other_writes() {
        let q = Queue::new();
        q.reserve().unwrap().enqueue(Job::VerifyAndReload([true, false]));
        assert!(q.reserve().is_none());
        assert_eq!(q.take(), Job::VerifyAndReload([true, false]));
        assert!(q.reserve().is_none());
        q.finish();
        q.reserve().unwrap().enqueue(Job::Reload);
        assert_eq!(q.take(), Job::Reload);
        q.finish();
        assert!(q.reserve().is_some());
    }
}
