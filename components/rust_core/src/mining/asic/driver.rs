//! The BM13xx chain driver (port of the `Asic` class and the chip classes
//! `BM1366`/`BM1368`/`BM1370`/`BM1373`): init sequences, chip enumeration,
//! jobs, responses, ticket mask, hash and version rolling frequency. The UART
//! is `drivers/serial.rs`, reached through [`Uart`].
//!
//! Several tasks use one driver at the same time (jobs, results, counters,
//! frequency changes), as before; the state is behind a mutex that is never
//! held during RX. The ticket-mask cache is serialized with its short TX enqueue.
//!
//! A chip ID response shorter than 5 bytes is not counted.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::{
    crc16_false, difficulty_mask, encode_frame, frequency_ramp, parse_response, pll_settings, vr_freq_to_reg,
    vr_reg_to_freq, Chip, TaskResult, RESPONSE_LEN, TYPE_JOB,
};
use crate::log::log;

const TAG: &core::ffi::CStr = c"asic";
/// a result read (ms)
const RX_TIMEOUT_MS: u16 = 1000;

const TYPE_CMD: u8 = 0x40;
const GROUP_SINGLE: u8 = 0x00;
const GROUP_ALL: u8 = 0x10;
const CMD_SETADDRESS: u8 = 0x00;
const CMD_WRITE: u8 = 0x01;
const CMD_READ: u8 = 0x02;
const CMD_INACTIVE: u8 = 0x03;
const CMD_WRITE_SINGLE: u8 = TYPE_CMD | GROUP_SINGLE | CMD_WRITE;
const CMD_WRITE_ALL: u8 = TYPE_CMD | GROUP_ALL | CMD_WRITE;
const CMD_READ_ALL: u8 = TYPE_CMD | GROUP_ALL | CMD_READ;

/// A job as the chips take it (`BM1368_job`): job ID, midstate count,
/// starting nonce, nbits, ntime, merkle root and previous block hash (both
/// big endian), version.
pub const JOB_LEN: usize = 82;
const JOB_FRAME_LEN: usize = JOB_LEN + 6;

/// The fixed-size ASIC job frame, encoded without a heap allocation.
/// Byte layout and CRC coverage match encode_frame exactly.
fn encode_job_frame(job: &[u8; JOB_LEN]) -> [u8; JOB_FRAME_LEN] {
    let mut frame = [0u8; JOB_FRAME_LEN];
    frame[..4].copy_from_slice(&[0x55, 0xaa, TYPE_JOB | GROUP_SINGLE | CMD_WRITE, (JOB_LEN + 4) as u8]);
    frame[4..4 + JOB_LEN].copy_from_slice(job);
    let crc = crc16_false(&frame[2..4 + JOB_LEN]).to_be_bytes();
    frame[4 + JOB_LEN..].copy_from_slice(&crc);
    frame
}

/// The serial port to the chain.
pub trait Uart {
    fn send(&mut self, data: &[u8]);
    /// True when the complete frame was accepted by the local transport.
    /// Legacy/mock transports retain their original send behavior.
    fn send_checked(&mut self, data: &[u8]) -> bool {
        self.send(data);
        true
    }
    /// Bytes received (up to `buf.len()`), 0 on a timeout, < 0 on an error.
    fn rx(&mut self, buf: &mut [u8], timeout_ms: u16) -> i32;
    /// Drops what was received so far.
    fn clear(&mut self);
    fn delay_ms(&mut self, ms: u32);
}

impl Chip {
    pub fn name(self) -> &'static core::ffi::CStr {
        match self {
            Chip::Bm1366 => c"BM1366",
            Chip::Bm1368 => c"BM1368",
            Chip::Bm1370 => c"BM1370",
            Chip::Bm1373 => c"BM1373",
        }
    }

    pub fn small_core_count(self) -> u16 {
        match self {
            Chip::Bm1366 => 894,
            Chip::Bm1368 => 1276,
            Chip::Bm1370 => 2040,
            Chip::Bm1373 => 6860, // TODO in the C++ code
        }
    }

    /// The version rolling frequency of the chip's default register 0x10.
    pub fn default_vr_frequency(self) -> u32 {
        let reg = match self {
            Chip::Bm1366 => 0x151c,
            Chip::Bm1368 => 0x15a4,
            Chip::Bm1370 | Chip::Bm1373 => 0x1eb5,
        };
        vr_reg_to_freq(reg).unwrap_or(0)
    }

    /// The response to reading register 0 (the first 5 of AA 55 13 xx 00 ..).
    fn id(self) -> [u8; 5] {
        let model = match self {
            Chip::Bm1366 => 0x66,
            Chip::Bm1368 => 0x68,
            Chip::Bm1370 => 0x70,
            Chip::Bm1373 => 0x72,
        };
        [0xaa, 0x55, 0x13, model, 0x00]
    }
}

struct State {
    current_frequency: f32,
    actual_frequency: f32,
    /// The ticket mask sent last (0xffffffff: none yet).
    asic_difficulty: u32,
    /// Chip address spacing (set by init).
    address_interval: u8,
    /// Nexus uses a framed stream receiver after its native initialization.
    nexus_stream: bool,
    // A failed PLL transport leaves the physical frequency unknown until reset.
    frequency_command_failed: bool,
}

pub struct Driver {
    chip: Chip,
    state: Mutex<State>,
}

impl Driver {
    pub fn new(chip: Chip) -> Self {
        Driver {
            chip,
            state: Mutex::new(State {
                current_frequency: 56.25,
                actual_frequency: 0.0,
                asic_difficulty: 0xffff_ffff,
                address_interval: 2,
                nexus_stream: false,
                frequency_command_failed: false,
            }),
        }
    }

    pub fn chip(&self) -> Chip {
        self.chip
    }

    /// The state of a new driver, for a chain that is enumerated again
    /// (mining resume): the frequency ramp starts at the chips' reset
    /// frequency, and the ticket mask is sent again.
    pub fn reset(&self) {
        *self.state() = Self::new(self.chip)
            .state
            .into_inner()
            .unwrap_or_else(|e| e.into_inner());
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn address_interval(&self) -> u8 {
        self.state().address_interval
    }

    pub fn set_address_interval(&self, interval: u8) {
        self.state().address_interval = interval;
    }

    pub fn actual_frequency(&self) -> f32 {
        self.state().actual_frequency
    }

    /// The hash frequency set last (MHz; the reset frequency after `new()`
    /// and `reset()`).
    pub fn current_frequency(&self) -> f32 {
        self.state().current_frequency
    }

    pub fn send(&self, uart: &mut impl Uart, header: u8, data: &[u8]) {
        uart.send(&encode_frame(header, data));
    }

    fn send6(&self, uart: &mut impl Uart, header: u8, data: [u8; 6]) {
        self.send(uart, header, &data);
    }

    fn write_all(&self, uart: &mut impl Uart, reg: u8, value: [u8; 4]) {
        let [a, b, c, d] = value;
        self.send6(uart, CMD_WRITE_ALL, [0x00, reg, a, b, c, d]);
    }

    fn write_single(&self, uart: &mut impl Uart, addr: u8, reg: u8, value: [u8; 4]) {
        let [a, b, c, d] = value;
        self.send6(uart, CMD_WRITE_SINGLE, [addr, reg, a, b, c, d]);
    }

    /// Reads register 0 on all chips and counts the chip ID responses.
    fn count_asics(&self, uart: &mut impl Uart) -> i32 {
        self.send(uart, CMD_READ_ALL, &[0x00, 0x00]);
        let id = self.chip.id();
        let mut buf = [0u8; RESPONSE_LEN];
        let mut count = 0;
        loop {
            let n = uart.rx(&mut buf, 1000);
            if n <= 0 {
                return count;
            }
            // the former strncmp() over 6 bytes stopped at the NUL of the ID
            if n >= 5 && buf[..5] == id {
                count += 1;
                log!(Info, TAG, "found asic #{count}");
            } else {
                log!(Error, TAG, "unexpected response ... ignoring ...");
            }
        }
    }

    pub(crate) fn uses_nexus_stream(&self) -> bool {
        self.state().nexus_stream
    }

    pub fn frequency_command_failed(&self) -> bool {
        self.state().frequency_command_failed
    }

    /// Local TX completion, not a physical PLL readback or measurement.
    pub fn frequency_commanded(&self, target: f32) -> bool {
        let s = self.state();
        !s.frequency_command_failed && s.actual_frequency > 0.0 && s.current_frequency == target
    }

    /// Sets the PLL for `target` MHz; false without settings or on TX failure.
    pub fn send_hash_frequency(&self, uart: &mut impl Uart, target: f32) -> bool {
        let Some(pll) = pll_settings(target) else {
            log!(
                Error,
                TAG,
                "Didn't find PLL settings for target frequency {}",
                mhz(target)
            );
            let mut s = self.state();
            if s.nexus_stream { s.frequency_command_failed = true; }
            return false;
        };
        if !uart.send_checked(&encode_frame(CMD_WRITE_ALL, &pll.data)) {
            log!(Error, TAG, "PLL UART TX failed for {} MHz", mhz(target));
            let mut s = self.state();
            if s.nexus_stream { s.frequency_command_failed = true; }
            return false;
        }
        log!(
            Info,
            TAG,
            "Setting Frequency to {}MHz ({}) (error: {}MHZ)",
            mhz(target),
            mhz(pll.actual),
            mhz(pll.error)
        );
        let mut s = self.state();
        s.current_frequency = target;
        s.actual_frequency = pll.actual;
        true
    }

    /// Ramps from the current hash frequency to `target` MHz in 6.25 MHz
    /// steps (100 ms apart).
    pub fn set_frequency(&self, uart: &mut impl Uart, target: f32) -> bool {
        let current = self.state().current_frequency;
        let mut ramp = frequency_ramp(current, target).peekable();
        while let Some(f) = ramp.next() {
            if !self.send_hash_frequency(uart, f) {
                log!(Error, TAG, "Failed to set frequency to {} MHz", mhz(f));
                return false;
            }
            if ramp.peek().is_some() {
                uart.delay_ms(100);
            }
        }
        true
    }

    /// Switches the chips to 1 Mbaud; the UART follows with the returned rate.
    pub fn set_max_baud(&self, uart: &mut impl Uart) -> i32 {
        log!(Info, TAG, "Setting max baud of 1000000");
        self.write_all(uart, 0x28, [0x11, 0x30, 0x02, 0x00]);
        1_000_000
    }

    /// Version rolling frequency (register 0x10); 0 Hz is refused.
    pub fn set_vr_frequency(&self, uart: &mut impl Uart, freq_hz: u32) {
        let Some(reg) = vr_freq_to_reg(freq_hz) else {
            log!(
                Error,
                TAG,
                "invalid version rolling frequency 0 Hz, not set"
            );
            return;
        };
        log!(Info, TAG, "setting 0x10 to {reg:08x}");
        self.write_all(uart, 0x10, reg.to_be_bytes());
    }

    /// The ticket mask for `difficulty`, sent only when it changes.
    pub fn set_difficulty_mask(&self, uart: &mut impl Uart, difficulty: i32) -> bool {
        let (mask, data) = difficulty_mask(difficulty);
        let mut s = self.state();
        if s.asic_difficulty == mask {
            return true;
        }
        if !uart.send_checked(&encode_frame(CMD_WRITE_ALL, &data)) {
            // A partial/failed write leaves the actual ASIC mask unknown.
            // Retry even if the next request matches the previous mask.
            s.asic_difficulty = 0xffff_ffff;
            log!(Warn, TAG, "ASIC ticket mask TX failed; will retry");
            return false;
        }
        s.asic_difficulty = mask;
        log!(Info, TAG, "Setting ASIC difficulty mask to {mask}");
        true
    }

    /// Sends a job; returns the job ID the chips got (and report back).
    #[allow(clippy::too_many_arguments)]
    pub fn send_work(
        &self,
        uart: &mut impl Uart,
        job_id: u32,
        starting_nonce: u32,
        nbits: u32,
        ntime: u32,
        merkle_root_be: &[u8; 32],
        prev_block_hash_be: &[u8; 32],
        version: u32,
    ) -> u8 {
        let _ = self.send_work_checked(uart, job_id, starting_nonce, nbits, ntime,
            merkle_root_be, prev_block_hash_be, version);
        self.chip.job_to_asic_id(job_id as u8)
    }

    /// Runtime dispatch: distinguish accepted TX bytes from a failed enqueue.
    #[allow(clippy::too_many_arguments)]
    pub fn send_work_checked(
        &self,
        uart: &mut impl Uart,
        job_id: u32,
        starting_nonce: u32,
        nbits: u32,
        ntime: u32,
        merkle_root_be: &[u8; 32],
        prev_block_hash_be: &[u8; 32],
        version: u32,
    ) -> Option<u8> {
        let asic_id = self.chip.job_to_asic_id(job_id as u8);
        let mut job = [0u8; JOB_LEN];
        job[0] = asic_id;
        job[1] = 0x01; // midstates
        job[2..6].copy_from_slice(&starting_nonce.to_le_bytes());
        job[6..10].copy_from_slice(&nbits.to_le_bytes());
        job[10..14].copy_from_slice(&ntime.to_le_bytes());
        job[14..46].copy_from_slice(merkle_root_be);
        job[46..78].copy_from_slice(prev_block_hash_be);
        job[78..82].copy_from_slice(&version.to_le_bytes());
        self.send_raw_job_checked(uart, &job).then_some(asic_id)
    }

    /// Sends a job built elsewhere (CAN slave).
    pub fn send_raw_job(&self, uart: &mut impl Uart, job: &[u8; JOB_LEN]) {
        let _ = self.send_raw_job_checked(uart, job);
    }

    fn send_raw_job_checked(&self, uart: &mut impl Uart, job: &[u8; JOB_LEN]) -> bool {
        let ok = uart.send_checked(&encode_job_frame(job));
        if !ok {
            log!(Warn, TAG, "ASIC job TX failed");
        }
        ok
    }

    /// Waits up to RX_TIMEOUT_MS for a response. Nexus assembles fragmented
    /// reads and resynchronizes without flushing the UART receive queue.
    pub fn process_work(&self, uart: &mut impl Uart) -> Option<TaskResult> {
        if self.state().nexus_stream {
            let frame = read_nexus_frame(uart)?;
            return super::nexus_result::parse_nexus_response(&frame);
        }
        let mut buf = [0u8; RESPONSE_LEN];
        // short, so the result task reaches its pause point within a power
        // task cycle (an idle chain just gives an empty read)
        let n = uart.rx(&mut buf, RX_TIMEOUT_MS);
        if n < 0 || n as usize > buf.len() {
            log!(Info, TAG, "Error in serial RX");
            return None;
        }
        if n == 0 {
            return None;
        }
        let interval = self.address_interval();
        let result = parse_response(self.chip, interval, &buf[..n as usize]);
        if result.is_none() {
            log!(
                Error,
                TAG,
                "Serial RX invalid {n}: {}",
                crate::util::cutil::to_hex(&buf[..n as usize])
            );
            uart.clear();
        }
        result
    }

    /// Asks the chips for their temperature (BM1368 only; the others answer
    /// nothing useful).
    pub fn request_chip_temp(&self, uart: &mut impl Uart) {
        if self.chip != Chip::Bm1368 {
            return;
        }
        self.send(uart, CMD_READ_ALL, &[0x00, 0xb4]);
        for value in [
            [0x80, 0x00, 0x00, 0x00],
            [0x00, 0x02, 0x00, 0x00],
            [0x01, 0x02, 0x00, 0x00],
            [0x10, 0x02, 0x00, 0x00],
        ] {
            self.write_all(uart, 0xb0, value);
        }
    }

    pub fn reset_counter(&self, uart: &mut impl Uart, reg: u8) {
        self.write_all(uart, reg, [0; 4]);
    }

    pub fn read_counter(&self, uart: &mut impl Uart, reg: u8) {
        self.send(uart, CMD_READ_ALL, &[0x00, reg]);
    }

    /// Initializes the chain (after the board reset it): enumerates the
    /// chips, gives them addresses, configures them and enables version
    /// rolling. Returns the number of chips found. The chips stay at their
    /// reset frequency: the frequency ramp task takes them to the setting
    /// (`ramp.rs`), without holding the locks of the init.
    pub fn init(
        &self,
        uart: &mut impl Uart,
        asic_count: u16,
        difficulty: u32,
        vr_frequency: u32,
    ) -> u8 {
        self.init_inner(uart, asic_count, difficulty, vr_frequency, false)
    }

    // Reuse the same register sequence. Only the Nexus checked path uses
    // strict enumeration; the existing boards retain their original behavior.
    pub(super) fn init_inner(
        &self,
        uart: &mut impl Uart,
        asic_count: u16,
        difficulty: u32,
        vr_frequency: u32,
        strict_nexus: bool,
    ) -> u8 {
        let chip = self.chip;
        if strict_nexus && (chip != Chip::Bm1373 || asic_count != 2) {
            return 0;
        }
        // version rolling mask 0xffff; the BM1373 without the enable bit
        // until the end
        let vr_mask = if chip == Chip::Bm1373 { 0x80 } else { 0x90 };
        for _ in 0..4 {
            self.write_all(uart, 0xa4, [vr_mask, 0x00, 0xff, 0xff]);
        }

        let chips = if strict_nexus {
            if !super::nexus_startup::count_two(uart) {
                return 0;
            }
            2
        } else {
            self.count_asics(uart)
        };
        if chips == asic_count as i32 {
            log!(
                Info,
                TAG,
                "{chips} chip(s) detected on the chain, expected {asic_count}"
            );
        } else {
            log!(
                Error,
                TAG,
                "{chips} chip(s) detected on the chain, expected {asic_count}"
            );
        }

        self.write_all(uart, 0xa4, [vr_mask, 0x00, 0xff, 0xff]);
        self.write_all(uart, 0xa8, [0x00, 0x07, 0x00, 0x00]);
        let misc = match chip {
            Chip::Bm1366 | Chip::Bm1368 => [0xff, 0x0f, 0xc1, 0x00],
            Chip::Bm1370 => [0xf0, 0x00, 0xc1, 0x00],
            Chip::Bm1373 => [0xff, 0x00, 0xc1, 0x00],
        };
        self.write_all(uart, 0x18, misc);
        // chain inactive
        self.send(uart, TYPE_CMD | GROUP_ALL | CMD_INACTIVE, &[0x00, 0x00]);

        // chip addresses spread over 0..256 (a single chip gets interval 0,
        // as before: 256 does not fit into a byte)
        let interval = match chip {
            Chip::Bm1373 => 16,
            _ if chips > 0 => (256 / next_power_of_two(chips)) as u8,
            Chip::Bm1370 => 4,
            _ => 2,
        };
        self.set_address_interval(interval);
        for i in 0..chips {
            let addr = (i as u8).wrapping_mul(interval);
            self.send(
                uart,
                TYPE_CMD | GROUP_SINGLE | CMD_SETADDRESS,
                &[addr, 0x00],
            );
        }

        // core register control
        let core: &[[u8; 4]] = match chip {
            Chip::Bm1366 => &[[0x80, 0x00, 0x85, 0x40], [0x80, 0x00, 0x80, 0x20]],
            Chip::Bm1368 => &[[0x80, 0x00, 0x8b, 0x00], [0x80, 0x00, 0x80, 0x18]],
            Chip::Bm1370 => &[[0x80, 0x00, 0x8b, 0x00], [0x80, 0x00, 0x80, 0x0c]],
            Chip::Bm1373 => &[[0x80, 0x00, 0x80, 0x0c]],
        };
        for &value in core {
            self.write_all(uart, 0x3c, value);
        }

        if !self.set_difficulty_mask(uart, difficulty as i32) && strict_nexus {
            return 0;
        }

        match chip {
            Chip::Bm1366 | Chip::Bm1368 => {
                self.write_all(uart, 0x54, [0x00, 0x00, 0x00, 0x03]); // analog mux
                self.write_all(uart, 0x58, [0x02, 0x11, 0x11, 0x11]); // IO driver strength
            }
            Chip::Bm1370 | Chip::Bm1373 => {
                self.write_all(uart, 0x58, [0x00, 0x01, 0x11, 0x11]); // IO driver strength
                self.write_all(uart, 0x68, [0x5a, 0xa5, 0x5a, 0xa5]); // PLL3 parameter
            }
        }

        let misc_single = match chip {
            Chip::Bm1373 => [0xff, 0x00, 0xc1, 0x00],
            _ => [0xf0, 0x00, 0xc1, 0x00],
        };
        for i in 0..chips {
            let addr = (i as u8).wrapping_mul(interval);
            self.write_single(uart, addr, 0xa8, [0x00, 0x07, 0x01, 0xf0]);
            self.write_single(uart, addr, 0x18, misc_single);
            for &value in core {
                self.write_single(uart, addr, 0x3c, value);
            }
            self.write_single(uart, addr, 0x3c, [0x80, 0x00, 0x82, 0xaa]);
        }

        match chip {
            Chip::Bm1370 => {
                self.write_all(uart, 0xb9, [0x00, 0x00, 0x44, 0x80]);
                self.write_all(uart, 0x54, [0x00, 0x00, 0x00, 0x02]); // analog mux
                self.write_all(uart, 0xb9, [0x00, 0x00, 0x44, 0x80]);
                self.write_all(uart, 0x3c, [0x80, 0x00, 0x8d, 0xee]);
            }
            Chip::Bm1373 => {
                self.write_all(uart, 0x54, [0x00, 0x00, 0x00, 0x02]); // analog mux
            }
            _ => {}
        }

        self.set_vr_frequency(uart, vr_frequency);
        // enable version rolling
        self.write_all(uart, 0xa4, [0x90, 0x00, 0xff, 0xff]);

        self.state().nexus_stream = strict_nexus;
        chips as u8
    }
}

/// Read one structural BM1373 frame from a byte stream. Keep only the
/// bytes needed for this response so subsequent frames stay in the UART.
/// A partial frame is assembled within one bounded read window; after an
/// idle/error boundary it is discarded locally, never by purging queued RX.
/// CRC semantics and the wire job mapping still require physical captures.
fn read_nexus_frame(uart: &mut impl Uart) -> Option<[u8; RESPONSE_LEN]> {
    let mut frame = [0u8; RESPONSE_LEN];
    let mut used = 0;
    let deadline = Instant::now() + Duration::from_millis(RX_TIMEOUT_MS as u64);
    // Bound the CPU work even if a damaged link produces endless garbage.
    for _ in 0..32 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let timeout = remaining.as_millis().clamp(1, RX_TIMEOUT_MS as u128) as u16;
        let n = uart.rx(&mut frame[used..], timeout);
        if n == 0 {
            return None;
        }
        if n < 0 || n as usize > frame.len() - used {
            log!(Warn, TAG, "Nexus UART read failed: {n}");
            return None;
        }
        used += n as usize;
        if let Some(start) = frame[..used].windows(2).position(|w| w == [0xaa, 0x55]) {
            if start != 0 {
                frame.copy_within(start..used, 0);
                used -= start;
            }
            if used == RESPONSE_LEN {
                return Some(frame);
            }
        } else {
            // An AA at the end of a read can be the start of the next frame.
            used = usize::from(frame[used - 1] == 0xaa);
            if used != 0 {
                frame[0] = 0xaa;
            }
        }
    }
    None
}

/// `%.2f` without Rust's float formatting (~10 KB of code); NaN shows as 0.00.
fn mhz(f: f32) -> String {
    let centi = (f as f64 * 100.0).round() as i64;
    let sign = if centi < 0 { "-" } else { "" };
    let centi = centi.unsigned_abs();
    format!("{sign}{}.{:02}", centi / 100, centi % 100)
}

fn next_power_of_two(n: i32) -> i32 {
    let mut power = 1;
    while power < n {
        power <<= 1;
    }
    power
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::VecDeque;

    const FRAME: [u8; RESPONSE_LEN] = [0xaa, 0x55, 1, 2, 3, 4, 0, 0x30, 0x12, 0x34, 0x80];
    const REG: [u8; RESPONSE_LEN] = [0xaa, 0x55, 0, 0, 0, 42, 16, 0x90, 0, 0, 0];

    #[derive(Default)]
    struct Stream {
        reads: VecDeque<Result<Vec<u8>, i32>>,
        calls: usize,
    }
    impl Uart for Stream {
        fn send(&mut self, _: &[u8]) {}
        fn rx(&mut self, buf: &mut [u8], timeout: u16) -> i32 {
            assert!((1..=RX_TIMEOUT_MS).contains(&timeout));
            self.calls += 1;
            match self.reads.pop_front() {
                None => 0,
                Some(Err(n)) => n,
                Some(Ok(mut bytes)) => {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    if n < bytes.len() {
                        self.reads.push_front(Ok(bytes.split_off(n)));
                    }
                    n as i32
                }
            }
        }
        fn clear(&mut self) { panic!("Nexus receiver must not flush queued results"); }
        fn delay_ms(&mut self, _: u32) {}
    }
    fn stream(chunks: &[&[u8]]) -> Stream {
        Stream { reads: chunks.iter().map(|b| Ok(b.to_vec())).collect(), calls: 0 }
    }
    #[derive(Default)]
    struct TxMock {
        fail: bool,
        frames: Vec<Vec<u8>>,
    }
    impl Uart for TxMock {
        fn send(&mut self, data: &[u8]) { self.frames.push(data.to_vec()); }
        fn send_checked(&mut self, data: &[u8]) -> bool {
            self.send(data);
            !self.fail
        }
        fn rx(&mut self, _: &mut [u8], _: u16) -> i32 { 0 }
        fn clear(&mut self) {}
        fn delay_ms(&mut self, _: u32) {}
    }

    #[test]
    fn nexus_failed_pll_tx_keeps_last_command_and_marks_unknown_until_reset() {
        let d = nexus_driver();
        let mut tx = TxMock::default();
        assert!(!d.frequency_commanded(56.25));
        assert!(d.send_hash_frequency(&mut tx, 800.0));
        assert!(d.frequency_commanded(800.0));
        let last = d.actual_frequency();
        tx.fail = true;
        assert!(!d.send_hash_frequency(&mut tx, 793.75));
        assert_eq!(d.current_frequency(), 800.0);
        assert_eq!(d.actual_frequency(), last);
        assert!(d.frequency_command_failed());
        assert!(!d.frequency_commanded(800.0));
        assert!(!d.frequency_commanded(793.75));
        d.reset();
        assert!(!d.frequency_command_failed());
        assert!(!d.frequency_commanded(56.25));
        tx.fail = false;
        assert!(d.send_hash_frequency(&mut tx, 62.5));
        assert!(d.frequency_commanded(62.5));
    }

    #[test]
    fn ticket_mask_failure_invalidates_cache_and_retries() {
        let d = nexus_driver();
        let mut tx = TxMock::default();
        assert!(d.set_difficulty_mask(&mut tx, 1000));
        assert!(d.set_difficulty_mask(&mut tx, 512));
        assert_eq!(tx.frames.len(), 1); // same physical mask
        tx.fail = true;
        assert!(!d.set_difficulty_mask(&mut tx, 2048));
        tx.fail = false;
        assert!(d.set_difficulty_mask(&mut tx, 512));
        assert_eq!(tx.frames.len(), 3); // previous mask must be sent again
        assert_eq!(tx.frames[0], tx.frames[2]);
        assert!(d.set_difficulty_mask(&mut tx, 2048));
        assert!(d.set_difficulty_mask(&mut tx, 2048));
        assert_eq!(tx.frames.len(), 4);
        d.reset();
        assert!(d.set_difficulty_mask(&mut tx, 2048));
        assert_eq!(tx.frames.len(), 5);
    }

    #[test]
    fn fixed_job_frame_matches_original_encoder() {
        for seed in 0u8..=255 {
            let mut job = [0u8; JOB_LEN];
            for (i, byte) in job.iter_mut().enumerate() {
                *byte = seed.wrapping_add((i as u8).wrapping_mul(37));
            }
            let old = encode_frame(TYPE_JOB | GROUP_SINGLE | CMD_WRITE, &job);
            assert_eq!(encode_job_frame(&job).as_slice(), old.as_slice());
        }
    }

    #[test]
    fn job_dispatch_reports_failed_enqueue() {
        let d = nexus_driver();
        let mut tx = TxMock { fail: true, ..Default::default() };
        assert_eq!(d.send_work_checked(&mut tx, 1, 0, 0x1703_a30c, 1, &[1; 32], &[2; 32], 0x2000_0000), None);
        tx.fail = false;
        assert_eq!(d.send_work_checked(&mut tx, 1, 0, 0x1703_a30c, 1, &[1; 32], &[2; 32], 0x2000_0000), Some(d.chip().job_to_asic_id(1)));
        assert_eq!(tx.frames.len(), 2);
        assert_eq!(tx.frames[0], tx.frames[1]);
    }

    fn nexus_driver() -> Driver {
        let d = Driver::new(Chip::Bm1373);
        d.state().nexus_stream = true;
        d.set_address_interval(16);
        d
    }

    #[test]
    fn nexus_stock_nonce_index_preserves_all_other_result_fields() {
        let d = nexus_driver();
        // Real AP14.3 log nonces, old IDs 0/1/2/3 respectively.
        for (nonce, expected_index) in [
            (0x1669_8554u32, 0), (0xbfcf_8051, 0),
            (0x56fa_015e, 0), (0x1795_053f, 0),
            (0x322e_960c, 1), (0x43ab_1215, 1),
            (0x0c82_813a, 0), (0x8ccc_054f, 0),
        ] {
            let mut f = FRAME;
            f[2..6].copy_from_slice(&nonce.to_le_bytes());
            let mut expected = parse_response(Chip::Bm1373, 16, &f).unwrap();
            expected.asic_nr = expected_index;
            assert_eq!(d.process_work(&mut stream(&[&f])), Some(expected));
        }
        // All three bits are decoded, without aliasing or rejecting a nonce.
        for index in 0..8u32 {
            let mut f = FRAME;
            let nonce = 0xa5a5_8003 | (index << 12);
            f[2..6].copy_from_slice(&nonce.to_le_bytes());
            let r = d.process_work(&mut stream(&[&f])).unwrap();
            assert_eq!(r.nonce, nonce);
            assert_eq!(r.asic_nr, index as i32);
        }
        // Register address path and the generic upstream parser stay intact.
        assert_eq!(d.process_work(&mut stream(&[&REG])), parse_response(Chip::Bm1373, 16, &REG));
        assert_eq!(parse_response(Chip::Bm1373, 16, &FRAME).unwrap().asic_nr, 1);
    }

    #[test]
    fn nexus_rx_every_split_position() {
        let d = nexus_driver();
        let expected = super::super::nexus_result::parse_nexus_response(&FRAME);
        for split in 1..FRAME.len() {
            assert_eq!(d.process_work(&mut stream(&[&FRAME[..split], &FRAME[split..]])), expected);
        }
    }

    #[test]
    fn nexus_rx_resync_preserves_following_frames() {
        let d = nexus_driver();
        let mut bytes = vec![0x11, 0xaa, 0xaa, 0x13, 0x44];
        bytes.extend(FRAME);
        bytes.extend(REG);
        let mut u = stream(&[&bytes]);
        assert_eq!(d.process_work(&mut u), super::super::nexus_result::parse_nexus_response(&FRAME));
        assert_eq!(d.process_work(&mut u), parse_response(Chip::Bm1373, 16, &REG));
        assert!(d.process_work(&mut u).is_none());
    }

    #[test]
    fn nexus_rx_partial_timeout_does_not_flush_next_result() {
        let d = nexus_driver();
        let mut u = stream(&[&FRAME[..5], &[], &REG]);
        assert!(d.process_work(&mut u).is_none());
        assert_eq!(d.process_work(&mut u), parse_response(Chip::Bm1373, 16, &REG));
    }

    #[test]
    fn nexus_rx_error_and_invalid_length_do_not_flush() {
        let d = nexus_driver();
        let mut u = stream(&[&FRAME]);
        u.reads.push_front(Err(100));
        u.reads.push_front(Err(-1));
        assert!(d.process_work(&mut u).is_none());
        assert!(d.process_work(&mut u).is_none());
        assert_eq!(d.process_work(&mut u), super::super::nexus_result::parse_nexus_response(&FRAME));
    }

    #[test]
    fn nexus_rx_noise_budget_is_bounded_and_recovers() {
        let d = nexus_driver();
        let noise = [0x11; 32 * RESPONSE_LEN];
        let mut u = stream(&[&noise, &FRAME]);
        assert!(d.process_work(&mut u).is_none());
        assert_eq!(u.calls, 32);
        assert_eq!(d.process_work(&mut u), super::super::nexus_result::parse_nexus_response(&FRAME));
    }

    #[test]
    fn mhz_formats_like_printf() {
        assert_eq!(mhz(525.0), "525.00");
        assert_eq!(mhz(493.75), "493.75");
        assert_eq!(mhz(0.004), "0.00");
        assert_eq!(mhz(-6.25), "-6.25");
        assert_eq!(mhz(f32::NAN), "0.00");
    }
}

pub(crate) mod api {
    use super::*;
    use core::ffi::c_void;

    /// `asic_uart_t`
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct CUart {
        pub ctx: *mut c_void,
        pub send: unsafe extern "C" fn(*mut c_void, *const u8, usize) -> i32,
        pub rx: unsafe extern "C" fn(*mut c_void, *mut u8, usize, u16) -> i32,
        pub clear: unsafe extern "C" fn(*mut c_void),
        pub delay_ms: unsafe extern "C" fn(*mut c_void, u32),
    }

    // SAFETY: thread-safe callbacks (serial.rs locks its sends); the
    // driver is shared between tasks as before.
    unsafe impl Send for CUart {}
    // SAFETY: as for Send; the callbacks are safe to call from several tasks
    unsafe impl Sync for CUart {}

    impl Uart for CUart {
        fn send(&mut self, data: &[u8]) {
            // SAFETY: a valid callback for ctx (asic_driver_new); data readable for its length
            let _ = self.send_checked(data);
        }
        fn send_checked(&mut self, data: &[u8]) -> bool {
            // SAFETY: data is readable for its length; callback copies to TX.
            unsafe { (self.send)(self.ctx, data.as_ptr(), data.len()) == data.len() as i32 }
        }
        fn rx(&mut self, buf: &mut [u8], timeout_ms: u16) -> i32 {
            // SAFETY: a valid callback for ctx (asic_driver_new); buf writable for its length
            unsafe { (self.rx)(self.ctx, buf.as_mut_ptr(), buf.len(), timeout_ms) }
        }
        fn clear(&mut self) {
            // SAFETY: a valid callback for ctx (asic_driver_new)
            unsafe { (self.clear)(self.ctx) }
        }
        fn delay_ms(&mut self, ms: u32) {
            // SAFETY: a valid callback for ctx (asic_driver_new)
            unsafe { (self.delay_ms)(self.ctx, ms) }
        }
    }

    /// `asic_driver_t`
    pub struct Handle {
        driver: Driver,
        uart: CUart,
    }

    impl Handle {
        /// A driver for `chip` (`asic_chip_t`) on `uart`; None for an unknown
        /// chip.
        pub fn new(chip: i32, uart: CUart) -> Option<Self> {
            Some(Handle {
                driver: Driver::new(Chip::from_raw(chip)?),
                uart,
            })
        }

        pub fn driver(&self) -> &Driver {
            &self.driver
        }

        /// Runs `f` with the driver and its UART.
        pub fn run<T>(&self, f: impl FnOnce(&Driver, &mut CUart) -> T) -> T {
            let mut uart = self.uart;
            f(&self.driver, &mut uart)
        }
    }

    // All functions below: `d` from `asic_driver_new()`.
}
