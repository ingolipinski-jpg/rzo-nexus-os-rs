//! The mining tasks' and the telemetry tasks' entries (port of
//! `main/tasks/create_jobs_task.cpp`, `asic_result_task.cpp`,
//! `influx_task.cpp` and `hashrate_monitor_task.cpp`): the loops were
//! Rust already (`mining/tasks.rs`, `services/influx.rs`, `mining/hashrate.rs`); what they
//! reach (the ASIC chain, the board, the pool manager, the CAN slaves, the
//! HTTP client) is now reached directly instead of through C++ hook
//! tables.

use core::ffi::{c_int, c_void, CStr};
use std::ffi::CString;
use std::time::Duration;

use crate::log::log;
use crate::mining::asic::driver::api as asic;
use crate::mining::jobs::{BmJob, Job, JOB_TABLES};
use crate::mining::pause::Task;
use crate::mining::tasks::TaskResult;
use crate::mining::tasks::{JobEnv, ResultEnv};
use crate::pool::manager::api as mgr;
use crate::services::influx::{Inputs, Method, Response};

/// the influx client's answer limit (`services/influx.rs`)
const RESPONSE_MAX: usize = 32768;

fn suspend_if_shutdown(tag: &CStr) {
    if crate::power::mgmt::is_shutdown() {
        log!(Warn, tag, "suspended");
        crate::idf::task::suspend_self();
    }
}

/// The ASIC driver while the ASICs are initialized (`getAsics()`).
fn asics() -> Option<&'static asic::Handle> {
    crate::board::get()?.asic_handle()
}

use crate::board::api::info as board_info;

// ---------------------------------------------------------------------------
// jobs

struct Jobs;
const JOBS_TAG: &CStr = c"create_jobs_task";

impl JobEnv for Jobs {
    fn suspend_if_shutdown(&mut self) {
        suspend_if_shutdown(JOBS_TAG);
    }
    fn park_if_paused(&mut self) {
        crate::mining::pause::park(Task::Jobs);
    }
    fn job_interval_ms(&mut self) -> u32 {
        board_info().job_interval_ms as u32
    }
    fn next_pool(&mut self) -> Option<c_int> {
        if !mgr::pool_mgr_exists() || asics().is_none() {
            return None;
        }
        let pool = mgr::pool_mgr_next_active_pool();
        (pool >= 0).then_some(pool)
    }
    fn select_asic_diff(&mut self, pool: c_int, pool_diff: u32) -> u32 {
        mgr::pool_mgr_select_asic_diff(pool, pool_diff)
    }
    fn set_difficulty_mask(&mut self, difficulty: u32) -> bool {
        asics().is_some_and(|a| a.run(|d, u| d.set_difficulty_mask(u, difficulty.min(i32::MAX as u32) as i32)))
    }
    fn send_work(&mut self, extranonce2: u32, job: &Job) -> Option<u8> {
        let a = asics()?;
        a.run(|d, u| {
            let id = d.chip().job_to_asic_id(extranonce2 as u8);
            if !JOB_TABLES[0].store(job.clone(), id) {
                return None;
            }
            let sent = d.send_work_checked(
                u,
                extranonce2,
                job.starting_nonce,
                job.target,
                job.ntime,
                &job.merkle_root_be,
                &job.prev_block_hash_be,
                job.version,
            );
            if sent.is_none() {
                JOB_TABLES[0].remove_dispatch(id, job.generation());
            }
            sent
        })
    }
    fn slave_active(&mut self, slave: u8) -> bool {
        crate::can::master::api::can_master_is_slave_active(slave)
    }
    fn send_slave_job(&mut self, slave: u8, job_id: u8, job: &BmJob) {
        crate::can::send_raw_job(slave, job_id, job)
    }
}

// ---------------------------------------------------------------------------
// results

struct Results;
const RESULT_TAG: &CStr = c"asic_result";

impl ResultEnv for Results {
    fn suspend_if_shutdown(&mut self) {
        suspend_if_shutdown(RESULT_TAG);
    }
    fn park_if_paused(&mut self) {
        crate::mining::pause::park(Task::Results);
    }
    fn process_work(&mut self) -> Option<TaskResult> {
        let r = asics()?.run(|d, u| d.process_work(u))?;
        if r.is_reg_resp != 0
            && r.reg == crate::mining::hashrate::REG_PLL0_PARAMETER
            && board_info().device_model.to_bytes() == b"NexusS1_2"
        {
            // Parsed register response, not a measured clock or proof of PLL lock.
            log!(Info, c"rzo_pll", "response chip={} reg=0x08 raw=0x{:08x}", r.asic_nr, r.data);
        }
        Some(TaskResult {
            job_id: r.job_id,
            nonce: r.nonce,
            rolled_version: r.rolled_version,
            asic_nr: r.asic_nr,
            data: r.data,
            reg: r.reg,
            is_reg_resp: r.is_reg_resp,
        })
    }
    fn set_chip_temp(&mut self, asic_nr: c_int, temp: f32) {
        crate::board::board_core::CHIP_TEMPS.set(asic_nr, temp);
    }
    fn asic_max_difficulty(&mut self) -> u32 {
        board_info().max_difficulty
    }
    fn best_session_diff(&mut self) -> String {
        let best = crate::pool::manager::get().map_or(0, |m| m.best_session());
        crate::util::suffix::suffix_string(best, 3)
    }
    fn push_share(&mut self, asic_nr: c_int) {
        crate::mining::history::api::history_push_share(asic_nr);
    }
    fn submit_share(
        &mut self,
        pool: c_int,
        job_id: &CStr,
        extranonce2: &CStr,
        ntime: u32,
        nonce: u32,
        version_rolled: u32,
        version: u32,
    ) -> bool {
        if let Some(m) = crate::pool::manager::get() {
            m.submit_share(
                (pool & 1) as usize,
                job_id,
                extranonce2,
                ntime,
                nonce,
                version_rolled,
                version,
            )
        } else {
            false
        }
    }
    fn check_difficulty(&mut self, pool: c_int, difficulty: f64, nbits: u32, hash: &[u8; 32]) {
        mgr::pool_mgr_check_best_diff(pool, difficulty, nbits);
        mgr::pool_mgr_check_found_block(pool, difficulty, nbits, hash);
    }
}

// ---------------------------------------------------------------------------
// influx

struct Influx;
const INFLUX_TAG: &CStr = c"influx_task";

impl crate::services::influx::Env for Influx {
    fn request(
        &mut self,
        method: Method,
        url: &str,
        auth: Option<&str>,
        content_type: Option<&str>,
        accept: Option<&str>,
        body: &[u8],
    ) -> Response {
        use crate::idf::http_client::{Client, METHOD_GET, METHOD_POST};
        const T: &CStr = c"InfluxDB";
        let fail = Response {
            status: -1,
            body: Vec::new(),
        };
        let Ok(c_url) = CString::new(url) else {
            return fail;
        };
        let m = if method == Method::Post {
            METHOD_POST
        } else {
            METHOD_GET
        };
        // https:// URLs are verified against the certificate bundle
        let Some(c) = Client::new(&c_url, m, 0) else {
            log!(Error, T, "Failed to create HTTP client for {url}");
            return fail;
        };
        for (k, v) in [
            (c"Authorization", auth),
            (c"Content-Type", content_type),
            (c"Accept", accept),
        ] {
            if let Some(v) = v.and_then(|v| CString::new(v).ok()) {
                c.set_header(k, &v);
            }
        }
        let e = c.open(body.len());
        if e != crate::idf::ESP_OK {
            log!(
                Error,
                T,
                "HTTP request failed: {}",
                crate::idf::nvs::err_name(e)
            );
            return fail;
        }
        let mut r = fail;
        if !body.is_empty() && c.write(body) < 0 {
            log!(Error, T, "Write failed");
        } else if c.fetch_headers() < 0 {
            log!(Error, T, "HTTP client fetch headers failed");
        } else {
            r.status = c.status();
            let mut buf = vec![0u8; RESPONSE_MAX];
            let n = c.read_response(&mut buf);
            if n > 0 {
                buf.truncate(n as usize);
                r.body = buf;
            }
        }
        c.close();
        r
    }
}

impl crate::services::influx::TaskEnv for Influx {
    fn suspend_if_shutdown(&mut self) {
        suspend_if_shutdown(INFLUX_TAG);
    }
    fn inputs(&mut self) -> Inputs {
        let mut i = Inputs {
            hashrate: crate::system::current_hashrate(),
            hashrate_1m: crate::mining::history::api::history_current(0) as f32,
            last_ping_rtt: mgr::pool_mgr_ping_rtt(),
            recent_ping_loss: mgr::pool_mgr_ping_loss(),
            duplicates: crate::mining::tasks::api::asic_result_duplicates(),
            ..Inputs::default()
        };
        if let Some(m) = crate::pool::manager::get() {
            let s = m.summary();
            i.best_session_diff = s.best_session;
            i.best_diff = s.total_best;
            i.accepted = s.accepted;
            i.rejected = s.rejected;
            i.pool_errors = m.pool_errors();
            i.pool_difficulty = s.pool_difficulty;
            i.found_blocks = s.found_blocks;
        }
        i
    }
    fn sleep(&mut self, d: Duration) {
        std::thread::sleep(d);
    }
}

// ---------------------------------------------------------------------------
// hashrate monitor

struct Counters(&'static asic::Handle);
const HR_TAG: &CStr = c"hashrate_monitor";
use std::sync::atomic::{AtomicBool, Ordering};
static HR_STARTED: AtomicBool = AtomicBool::new(false);

/// A failed allocation may be retried; a successful task is never duplicated.
fn start_monitor_once(started: &AtomicBool, spawn: impl FnOnce() -> bool) -> bool {
    if started.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
        return true;
    }
    let ok = spawn();
    if !ok {
        started.store(false, Ordering::Release);
    }
    ok
}

impl crate::mining::hashrate::Env for Counters {
    fn counter_diagnostics_enabled(&self) -> bool {
        board_info().device_model.to_bytes() == b"NexusS1_2"
    }
    fn suspend_if_shutdown(&mut self) {
        suspend_if_shutdown(HR_TAG);
    }
    fn park_if_paused(&mut self) -> bool {
        crate::mining::pause::park(Task::Hashrate)
    }
    fn reset_counter(&mut self, reg: u8) {
        self.0.run(|d, u| d.reset_counter(u, reg));
    }
    fn read_counter(&mut self, reg: u8) {
        self.0.run(|d, u| {
            if reg == crate::mining::hashrate::REG_PLL0_PARAMETER {
                let commanded = d.current_frequency();
                if let Some(pll) = crate::mining::asic::pll_settings(commanded) {
                    let word = u32::from_be_bytes([pll.data[2], pll.data[3], pll.data[4], pll.data[5]]);
                    log!(Info, c"rzo_pll", "request reg=0x08 commanded_mhz={} expected_word=0x{:08x} tx_state_known={}", commanded, word, d.frequency_commanded(commanded));
                } else {
                    log!(Info, c"rzo_pll", "request reg=0x08 commanded_mhz={} expected_word=unknown", commanded);
                }
            }
            d.read_counter(u, reg);
        });
    }
}

unsafe extern "C" fn hashrate_task(arg: *mut c_void) {
    crate::mining::pause::register(Task::Hashrate);
    // SAFETY: the board's driver (it lives as long as the board), see
    // hashrate_monitor_start()
    crate::mining::hashrate::run(&mut Counters(&*(arg as *const asic::Handle)))
}

// ---------------------------------------------------------------------------
// frequency ramp

struct Ramp;
const RAMP_TAG: &CStr = c"freq_ramp";

impl crate::mining::asic::ramp::Env for Ramp {
    fn suspend_if_shutdown(&mut self) {
        suspend_if_shutdown(RAMP_TAG);
    }
    fn park_if_paused(&mut self) -> bool {
        crate::mining::pause::park(Task::Ramp)
    }
    fn current(&mut self) -> Option<f32> {
        asics().map(|a| a.driver().current_frequency())
    }
    fn step(&mut self, mhz: f32) -> bool {
        asics().is_some_and(|a| {
            if a.driver().uses_nexus_stream() {
                let mut uart = crate::drivers::serial::NexusStartupUart;
                crate::mining::asic::nexus_startup::send_frequency(a.driver(), &mut uart, mhz)
            } else {
                a.run(|d, u| d.send_hash_frequency(u, mhz))
            }
        })
    }
    fn sleep_ms(&mut self, ms: u32) {
        std::thread::sleep(Duration::from_millis(ms as u64));
    }
}

pub(crate) mod api {
    use super::*;

    /// The frequency ramp task; never returns.
    ///
    /// # Safety
    /// A FreeRTOS task entry.
    pub unsafe extern "C" fn freq_ramp_task(_: *mut c_void) {
        crate::mining::pause::register(Task::Ramp);
        crate::mining::asic::ramp::run(&mut Ramp)
    }

    /// The job task (`create_jobs_task`); never returns.
    ///
    /// # Safety
    /// A FreeRTOS task entry.
    pub unsafe extern "C" fn create_jobs_task(_: *mut c_void) {
        log!(
            Info,
            JOBS_TAG,
            "ASIC Job Interval: {} ms",
            board_info().job_interval_ms
        );
        if asics().is_some() {
            log!(Info, JOBS_TAG, "ASIC Ready!");
        } else {
            log!(Warn, JOBS_TAG, "ASIC initialization not complete; no ASIC work will be dispatched");
        }
        crate::mining::pause::register(Task::Jobs);
        crate::mining::tasks::JobTask::default().run(&mut Jobs)
    }

    /// The result task (`ASIC_result_task`); never returns.
    ///
    /// # Safety
    /// A FreeRTOS task entry.
    #[allow(non_snake_case)]
    pub unsafe extern "C" fn ASIC_result_task(_: *mut c_void) {
        crate::mining::pause::register(Task::Results);
        crate::mining::tasks::ResultTask::default().run(&mut Results)
    }

    /// The InfluxDB task (`influx_task`); never returns.
    ///
    /// # Safety
    /// A FreeRTOS task entry.
    pub unsafe extern "C" fn influx_task(_: *mut c_void) {
        let settings = crate::services::influx::Settings {
            enabled: crate::config::cfg::influx_enabled(),
            url: crate::config::cfg::influx_url()
                .to_string_lossy()
                .into_owned(),
            port: crate::config::cfg::influx_port(),
            token: crate::config::cfg::influx_token()
                .to_string_lossy()
                .into_owned(),
            bucket: crate::config::cfg::influx_bucket()
                .to_string_lossy()
                .into_owned(),
            org: crate::config::cfg::influx_org()
                .to_string_lossy()
                .into_owned(),
            prefix: crate::config::cfg::influx_prefix()
                .to_string_lossy()
                .into_owned(),
        };
        crate::services::influx::run(settings, &mut Influx)
    }

    /// Starts the hashrate monitor (the counters read every 5 s); false
    /// without initialized ASICs.
    pub fn hashrate_monitor_start() -> bool {
        let Some(a) = asics() else {
            log!(
                Error,
                HR_TAG,
                "start(): missing dependencies (the ASICs are not initialized)"
            );
            return false;
        };
        start_monitor_once(&HR_STARTED, || {
            crate::mining::hashrate::api::hashrate_monitor_init(board_info().asic_count);
            let ok = crate::idf::task::spawn_psram(
                hashrate_task,
                c"hr_monitor",
                8192,
                a as *const asic::Handle as usize,
                10,
            );
            if ok {
                log!(Info, HR_TAG, "started (period=5000ms)");
            } else {
                log!(Error, HR_TAG, "cannot create hashrate monitor task");
            }
            ok
        })
    }
}

#[cfg(test)]
mod monitor_start_tests {
    use super::*;

    #[test]
    fn retry_failed_spawn_without_duplicate_monitor() {
        let started = AtomicBool::new(false);
        assert!(!start_monitor_once(&started, || false));
        assert!(!started.load(Ordering::Acquire));
        assert!(start_monitor_once(&started, || true));
        assert!(start_monitor_once(&started, || panic!("duplicate monitor")));
    }
}
