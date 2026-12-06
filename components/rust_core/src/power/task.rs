//! The power management task (port of
//! `main/tasks/power_management_task.cpp`): every 2 s, under the hardware
//! lock, it applies changed core voltage / ASIC frequency / version rolling
//! frequency settings, requests and logs the chip temperatures, reads and
//! publishes the buck telemetry (switching the ASIC voltage off on a buck
//! fault), picks the temperature for the fan control, runs the fan
//! controller and switches the ASIC voltage off when a channel overheats.
//! The board, the fan controller and the system error are the caller's
//! hooks. The cycle is checked step by step against
//! the C++ sequence by the tests below.
//!
//! The overheat status word is built from the temperatures with saturating
//! conversions (negative and NaN give 0).

use core::ffi::{c_int, CStr};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::log::log;
pub use crate::mining::pause::{Request, State as MiningState};
use crate::util::cutil::fixed;

const TAG: &CStr = c"power_management";
pub const POLL_MS: u64 = 2000;
/// the chain stays off at least this long before a resume
pub const PAUSE_MIN_US: u64 = 5_000_000;
const TELEMETRY_PERIOD_US: u64 = 15_000_000;

pub const ERROR_NONE: c_int = 0;
pub const ERROR_TEMP_FAULT: c_int = 1;
pub const ERROR_VREG_TEMP_FAULT: c_int = 2;
pub const ERROR_TEMP_SENSOR_FAULT: c_int = 7;
const ERROR_FAN_FAULT: c_int = 8;
const ERROR_ASIC_FREQUENCY_FAULT: c_int = 9;
const FAN_MISS_LIMIT: u8 = 3;
const ERROR_PSU_FAULT: c_int = 3;
const ERROR_IOUT_OC_FAULT: c_int = 4;
const ERROR_VOUT_FAULT: c_int = 5;

// Conservative startup checks derived from the Nexus board profile. The
// 100 mV readback tolerance is a software engineering choice, to be verified
// against a physical meter; it is not a measured hardware specification.
pub fn nexus_start_temperatures_ok(chip: f32, vr: f32) -> bool {
    chip.is_finite() && vr.is_finite() && chip < 80.0 && vr < 105.0
}
pub fn nexus_rail_matches(expected: f32, measured: f32) -> bool {
    expected.is_finite() && (1.8..=2.6).contains(&expected)
        && measured.is_finite() && measured > 0.0 && measured <= 2.6
        && (expected - measured).abs() <= 0.1
}

// Input power/current are stock estimates, NOT direct fuse measurements.
pub(crate) fn nexus_power_fault(vin: f32, iout: f32, vout: f32, internal_temp: f32) -> c_int {
    if !(10.0..14.0).contains(&vin) || !internal_temp.is_finite() || !iout.is_finite() {
        ERROR_PSU_FAULT
    } else if internal_temp >= 105.0 {
        ERROR_VREG_TEMP_FAULT
    } else if !(0.0..100.0).contains(&iout) {
        ERROR_IOUT_OC_FAULT
    } else if !(1.7..=2.6).contains(&vout) {
        ERROR_VOUT_FAULT
    } else { ERROR_NONE }
}

/// Conservative Nexus cooling floor, separate from the configured PID and
/// all overtemperature limits. These are engineering starting values, not
/// measured stock-firmware calibration. An absent internal reading is allowed
/// only when the regulator is off; live telemetry faults retain their existing
/// shutdown path. External sensors still govern idle cooldown.
fn nexus_cooling_floor(chip: f32, vr: f32, internal: Option<f32>, powered: bool) -> u16 {
    if !chip.is_finite() || !vr.is_finite() || (powered && internal.is_none())
        || internal.is_some_and(|t| !t.is_finite()) {
        return 100;
    }
    let board = ((chip.max(vr) - 40.0) * (100.0 / 30.0)).clamp(0.0, 100.0);
    let regulator = internal.map_or(0.0, |t| {
        ((t - 45.0) * (100.0 / 45.0)).clamp(0.0, 100.0)
    });
    let minimum: f32 = if powered { 50.0 } else { 0.0 };
    board.max(regulator).max(minimum).ceil() as u16
}

/// The board, the fan controller and the outputs of one cycle.
pub trait Env {
    fn lock(&mut self);
    fn unlock(&mut self);
    fn is_shutdown(&mut self) -> bool;
    fn is_initialized(&mut self) -> bool;
    fn is_buck_initialized(&mut self) -> bool;
    fn asic_voltage_millis(&mut self) -> u16;
    fn set_voltage(&mut self, volts: f32);
    fn set_voltage_checked(&mut self, volts: f32) -> bool { self.set_voltage(volts); true }
    fn asic_frequency(&mut self) -> u16;
    /// Starts the ramp to `mhz` (`mining/asic/ramp.rs`, returns at once);
    /// false without PLL settings.
    fn set_asic_frequency(&mut self, mhz: f32) -> bool;
    /// The ramp has not reached the requested frequency yet.
    fn frequency_ramping(&mut self) -> bool;
    /// Nexus: an unsuccessful PLL command makes the physical state uncertain.
    fn frequency_command_failed(&mut self) -> bool { false }
    /// Nexus: last successfully transmitted PLL target, not measured frequency.
    fn frequency_commanded(&mut self, _mhz: f32) -> bool { true }
    fn vr_frequency(&mut self) -> u32;
    fn set_vr_frequency(&mut self, hz: u32);
    fn request_chip_temps(&mut self);
    fn max_chip_temp(&mut self) -> f32;
    fn asic_count(&mut self) -> c_int;
    fn chip_temp(&mut self, i: c_int) -> f32;
    fn request_buck_telemetry(&mut self);
    /// 0 vin, 1 iin, 2 pin, 3 pout, 4 vout, 5 iout, 6 VR temp, 7 VR temp
    /// (internal)
    fn power(&mut self, what: c_int) -> f32;
    /// (error, status)
    fn fault(&mut self) -> (c_int, u32);
    fn set_board_error(&mut self, error: c_int, status: u32);
    fn num_temp_sensors(&mut self) -> c_int;
    fn temperature(&mut self, i: c_int) -> f32;
    /// Nexus has two required board temperature sensors with explicit invalid readings.
    fn nexus_temperature_sensors(&self) -> bool { false }
    fn nexus_fan_rotating(&mut self) -> bool { true }
    /// `idle`: the ASIC chain is off (paused or shut down), the fans may
    /// slow down to what the board temperature needs.
    fn fan_update(&mut self, chip_temp_max: f32, vr_temp: f32, idle: bool);
    fn fan_update_with_floor(&mut self, chip_temp_max: f32, vr_temp: f32, idle: bool, floor: u16);
    /// `what` as `fan_control_get()`: 0 RPM, 1 %, 2 overheated, 3 threshold
    fn fan_get(&mut self, ch: c_int, what: c_int) -> u16;
    fn influx_pwr(&mut self, v: [f32; 6]);
    fn influx_temperature(&mut self, chip: f32, vr: f32);
    fn influx_fan(&mut self, v: [f32; 4]);
    fn now_us(&mut self) -> u64;
    /// Mining pause/resume (`mining/pause.rs`): the request since the last
    /// cycle, the published state, the mining tasks' gate.
    fn take_mining_request(&mut self) -> Option<Request>;
    fn set_mining_state(&mut self, s: MiningState);
    /// Closed: the mining tasks park; opened: they run again.
    fn close_mining_gate(&mut self, closed: bool);
    fn mining_parked(&mut self) -> bool;
    /// The chain off (`Board::pause()`), the hashrate cleared.
    fn pause_board(&mut self);
    /// Faults cleared, the chain powered and enumerated as at boot.
    fn resume_board(&mut self) -> bool;
    /// The hardware errors (overheat, regulator faults) cleared.
    fn clear_hardware_errors(&mut self);
}

/// The values the other tasks read (single-word atomics).
#[derive(Default)]
struct Published {
    power: AtomicU32,
    voltage: AtomicU32,
    current: AtomicU32,
    chip_temp_max: AtomicU32,
    vr_temp: AtomicU32,
    vr_temp_int: AtomicU32,
}

fn store(a: &AtomicU32, v: f32) {
    a.store(v.to_bits(), Ordering::Relaxed);
}

fn load(a: &AtomicU32) -> f32 {
    f32::from_bits(a.load(Ordering::Relaxed))
}

#[derive(Default)]
struct Last {
    core_voltage: u16,
    asic_frequency: u16,
    vr_frequency: u32,
    /// the 15 s buck telemetry request (due at the first telemetry read)
    telemetry_due: Option<u64>,
    /// the regulator fault last logged
    fault: c_int,
    /// a lower core voltage waits for the frequency ramp down (logged once)
    voltage_waits: bool,
    fan_misses: u8,
    pause: Pause,
}

/// The pause state machine (a step per cycle).
struct Pause {
    state: MiningState,
    /// the latest request not acted on yet
    wish: Option<Request>,
    /// when the chain was switched off
    since_us: u64,
}

impl Default for Pause {
    fn default() -> Self {
        Self {
            state: MiningState::Running,
            wish: None,
            since_us: 0,
        }
    }
}

pub struct PowerTask {
    /// NerdQAxe+: the PID uses max(board sensors, chip temps)
    use_max_temp: bool,
    last: Mutex<Last>,
    out: Published,
}

/// `std::max(a, b)`: `b` only if `a < b` (a NaN `b` is ignored).
fn cmax(a: f32, b: f32) -> f32 {
    if a < b {
        b
    } else {
        a
    }
}

fn truthy(x: f32) -> bool {
    x != 0.0
}

impl PowerTask {
    pub fn new(use_max_temp: bool) -> Self {
        Self {
            use_max_temp,
            last: Mutex::new(Last::default()),
            out: Published::default(),
        }
    }

    /// Called under the hardware lock after the ordinary boot initialization
    /// failed. The startup path has already attempted shutdown. Do not retry
    /// power commands here or invent a new permission state.
    pub(crate) fn record_failed_nexus_start(&self, env: &mut impl Env) {
        if !env.nexus_temperature_sensors() || env.is_initialized() {
            return;
        }
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        env.close_mining_gate(true);
        last.pause.state = MiningState::Paused;
        last.pause.wish = None;
        last.pause.since_us = env.now_us();
        env.set_mining_state(MiningState::Paused);
        log!(Error, TAG, "Nexus startup failed; ordinary Resume can retry hardware initialization");
    }

    /// 0 power (W), 1 input voltage (mV), 2 input current (mA), 3 chip
    /// temperature for the fan control, 4 VR temperature, 5 VR internal
    /// temperature.
    pub fn get(&self, what: c_int) -> f32 {
        let o = &self.out;
        load(match what {
            0 => &o.power,
            1 => &o.voltage,
            2 => &o.current,
            3 => &o.chip_temp_max,
            4 => &o.vr_temp,
            _ => &o.vr_temp_int,
        })
    }

    fn apply_asic_settings(&self, env: &mut impl Env, last: &mut Last) {
        if env.is_shutdown() || !env.is_initialized() {
            return;
        }
        let nexus = env.nexus_temperature_sensors();
        if nexus && env.frequency_command_failed() {
            self.nexus_fault_pause(env, last, ERROR_ASIC_FREQUENCY_FAULT, 0);
            return;
        }
        let mhz = env.asic_frequency();
        let mv = env.asic_voltage_millis();
        if mv != last.core_voltage {
            // a higher voltage at once (before the frequency goes up), a
            // lower one only once the frequency has come down
            let lowering = last.core_voltage != 0 && mv < last.core_voltage;
            let frequency_down = last.asic_frequency != 0 && mhz < last.asic_frequency;
            if lowering && (frequency_down || env.frequency_ramping()
                || (nexus && !env.frequency_commanded(mhz as f32))) {
                if !last.voltage_waits {
                    log!(Info, TAG, "vcore {mv}mV after the frequency ramp");
                    last.voltage_waits = true;
                }
            } else {
                log!(Info, TAG, "setting new vcore voltage to {mv}mV");
                let volts = (mv as f64 / 1000.0) as f32;
                if env.nexus_temperature_sensors() {
                    if !env.set_voltage_checked(volts) {
                        self.nexus_fault_pause(env, last, ERROR_VOUT_FAULT, 0);
                        return;
                    }
                } else { env.set_voltage(volts); }
                last.core_voltage = mv;
                last.voltage_waits = false;
            }
        }
        if mhz != last.asic_frequency {
            log!(Info, TAG, "setting new asic frequency to {mhz}MHz");
            if !env.set_asic_frequency(mhz as f32) {
                log!(Error, TAG, "pll setting not found for {mhz}MHz");
                if nexus {
                    self.nexus_fault_pause(env, last, ERROR_ASIC_FREQUENCY_FAULT, 0);
                    return;
                }
            }
            last.asic_frequency = mhz;
        }
        let hz = env.vr_frequency();
        if hz != last.vr_frequency {
            env.set_vr_frequency(hz);
            log!(Info, TAG, "setting version rolling frequency to {hz}Hz");
            last.vr_frequency = hz;
        }
    }

    fn log_chip_temps(&self, env: &mut impl Env) {
        if env.max_chip_temp() == 0.0 {
            return;
        }
        let temps: Vec<String> = (0..env.asic_count())
            .map(|i| format!("{}°C", fixed(env.chip_temp(i) as f64, 2)))
            .collect();
        log!(Info, TAG, "chip temperatures: {}", temps.join(" / "));
    }

    /// Real hardware fault: switch off now, use existing pause/resume state.
    fn nexus_fault_pause(&self, env: &mut impl Env, last: &mut Last, error: c_int, status: u32) {
        if last.pause.state == MiningState::Paused { return; }
        env.set_board_error(error, status);
        env.close_mining_gate(true);
        env.set_voltage(0.0);
        env.pause_board();
        last.pause.wish = None;
        last.pause.since_us = env.now_us();
        last.pause.state = MiningState::Paused;
        env.set_mining_state(MiningState::Paused);
        log!(Error, TAG, "Nexus hardware fault {error} (status {status:#x}); mining paused");
    }

    fn telemetry(&self, env: &mut impl Env, last: &mut Last, powered: bool) {
        if !env.is_buck_initialized() {
            return;
        }
        let now = env.now_us();
        let due = last.telemetry_due.get_or_insert(now);
        if now.wrapping_sub(*due) as i64 >= 0 {
            while now.wrapping_sub(*due) as i64 >= 0 {
                *due = due.wrapping_add(TELEMETRY_PERIOD_US);
            }
            env.request_buck_telemetry();
        }
        let [vin, iin, pin, pout, vout, iout] = [0, 1, 2, 3, 4, 5].map(|w| env.power(w));
        let vr_temp = env.power(6);
        let vr_temp_int = env.power(7);
        store(&self.out.vr_temp, vr_temp);
        store(&self.out.vr_temp_int, vr_temp_int);
        let f = |x: f32| fixed(x as f64, 2);
        log!(
            Info,
            TAG,
            "vin: {}, iin: {}, pin: {}, vout: {}, iout: {}, pout: {}, vr-temp: {}, vr-temp-int: {}",
            f(vin),
            f(iin),
            f(pin),
            f(vout),
            f(iout),
            f(pout),
            f(vr_temp),
            f(vr_temp_int)
        );
        let values = [vin, iin, pin, vout, iout, pout];
        if !env.nexus_temperature_sensors() || values.iter().all(|v| v.is_finite()) {
            env.influx_pwr(values);
        }
        // (paused: the regulator is off on purpose; its faults are cleared
        // on resume)
        let nexus = env.nexus_temperature_sensors();
        let (mut error, status) = if powered {
            env.fault()
        } else {
            (ERROR_NONE, 0)
        };
        if nexus && powered && error == ERROR_NONE {
            error = nexus_power_fault(vin, iout, vout, vr_temp_int);
            if error == ERROR_NONE && !values.iter().all(|v| v.is_finite()) {
                error = ERROR_PSU_FAULT;
            }
        }
        if error != ERROR_NONE {
            if error != last.fault {
                log!(
                    Error,
                    TAG,
                    "voltage regulator fault {error} (status {status:08X}) - Shutting down asic voltage"
                );
            }
            if nexus { self.nexus_fault_pause(env, last, error, status); }
            else {
                env.set_board_error(error, status);
                env.set_voltage(0.0);
            }
        }
        last.fault = error;
        store(&self.out.voltage, (vin as f64 * 1000.0) as f32);
        store(&self.out.current, (iin as f64 * 1000.0) as f32);
        store(&self.out.power, pin);
    }

    /// One step of pause/resume; false while the chain is off for a pause.
    ///
    /// Running → Pausing: the gate closes. Pausing → Paused: once every
    /// mining task is parked, the chain is switched off. Paused → Resuming
    /// → Running: after at least `PAUSE_MIN_US` off, the regulator faults
    /// are cleared, the chain is powered and enumerated as at boot (in this
    /// cycle), the remembered settings are dropped so this cycle applies
    /// the configured ones, and the gate opens. A failed enumeration
    /// switches the chain off again and stays paused.
    fn pause_step(&self, env: &mut impl Env, last: &mut Last) -> bool {
        if let Some(r) = env.take_mining_request() {
            last.pause.wish = Some(r);
        }
        if env.is_shutdown() {
            return last.pause.state != MiningState::Paused;
        }
        let now = env.now_us();
        let p = &mut last.pause;
        match (p.state, p.wish) {
            (MiningState::Running, Some(Request::Pause)) => {
                p.wish = None;
                log!(Warn, TAG, "pausing mining");
                env.close_mining_gate(true);
                p.state = MiningState::Pausing;
                env.set_mining_state(p.state);
            }
            (MiningState::Running, Some(Request::Resume)) => p.wish = None,
            (MiningState::Pausing, _) if env.mining_parked() => {
                env.pause_board();
                p.since_us = now;
                p.state = MiningState::Paused;
                env.set_mining_state(p.state);
                log!(Warn, TAG, "mining paused");
            }
            (MiningState::Paused, Some(Request::Pause)) => p.wish = None,
            (MiningState::Paused, Some(Request::Resume))
                if now.wrapping_sub(p.since_us) >= PAUSE_MIN_US
                    && (!env.nexus_temperature_sensors() || env.mining_parked()) =>
            {
                p.wish = None;
                log!(Warn, TAG, "resuming mining");
                p.state = MiningState::Resuming;
                env.set_mining_state(p.state);
                if env.resume_board() {
                    last.core_voltage = 0;
                    last.asic_frequency = 0;
                    last.vr_frequency = 0;
                    last.fault = ERROR_NONE;
                    last.voltage_waits = false;
                    last.fan_misses = 0;
                    env.clear_hardware_errors();
                    env.close_mining_gate(false);
                    last.pause.state = MiningState::Running;
                    log!(Warn, TAG, "mining resumed");
                } else {
                    log!(Error, TAG, "resume failed, staying paused");
                    env.pause_board();
                    last.pause.since_us = now;
                    last.pause.state = MiningState::Paused;
                }
                env.set_mining_state(last.pause.state);
            }
            _ => {}
        }
        last.pause.state != MiningState::Paused
    }

    /// One cycle under the hardware lock.
    pub fn cycle(&self, env: &mut impl Env) {
        env.lock();
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());

        let powered = self.pause_step(env, &mut last);
        let nexus = env.nexus_temperature_sensors();
        if !nexus { self.apply_asic_settings(env, &mut last); }
        if env.is_initialized() {
            env.request_chip_temps();
        }
        self.log_chip_temps(env);
        // Capture availability before telemetry, which may pause on a fault.
        let internal_sampled = nexus && env.is_buck_initialized();
        self.telemetry(env, &mut last, powered);

        // the hottest board sensor
        let mut sensor_invalid = false;
        let mut sensors_max = if nexus { f32::NEG_INFINITY } else { 0.0 };
        for i in 0..env.num_temp_sensors() {
            let t = env.temperature(i);
            if truthy(t) {
                log!(Info, TAG, "Temperature {i}: {} C", fixed(t as f64, 2));
            }
            if nexus && !t.is_finite() { sensor_invalid = true; }
            else { sensors_max = cmax(sensors_max, t); }
        }
        // the hottest chip (0 if not available)
        let chips_max = env.max_chip_temp();
        let chip_temp_max = if nexus {
            if sensor_invalid || !sensors_max.is_finite() { f32::NAN }
            else if chips_max.is_finite() && truthy(chips_max) { sensors_max.max(chips_max) }
            else { sensors_max }
        } else if self.use_max_temp {
            // NQ+: the chips' internal sensors are too slow for the PID
            cmax(sensors_max, chips_max)
        } else if truthy(chips_max) {
            chips_max
        } else {
            sensors_max
        };
        store(&self.out.chip_temp_max, chip_temp_max);
        let vr_temp = if nexus && !env.is_buck_initialized() {
            // This sensor is independent of ASIC power, including while idle.
            let t = env.power(6);
            store(&self.out.vr_temp, t);
            t
        } else { load(&self.out.vr_temp) };
        // Avoid poisoning InfluxDB's temperature accumulator with NaN.
        if !nexus || (chip_temp_max.is_finite() && vr_temp.is_finite()) {
            env.influx_temperature(chip_temp_max, vr_temp);
        }

        // the chain is off while paused or shut down: let the fans idle
        let idle = !powered || env.is_shutdown();
        let sensor_fault = nexus && (!chip_temp_max.is_finite() || !vr_temp.is_finite());
        if sensor_fault {
            // The existing fan controller drives both channels to 100% on NaN.
            env.fan_update(f32::NAN, f32::NAN, idle);
            if powered && env.is_initialized() && !env.is_shutdown() {
                let status = (!chip_temp_max.is_finite()) as u32
                    | (((!vr_temp.is_finite()) as u32) << 1);
                self.nexus_fault_pause(env, &mut last, ERROR_TEMP_SENSOR_FAULT, status);
            }
        } else if nexus {
            let internal = if internal_sampled { Some(load(&self.out.vr_temp_int)) } else { None };
            let floor = nexus_cooling_floor(chip_temp_max, vr_temp, internal, !idle);
            env.fan_update_with_floor(chip_temp_max, vr_temp, idle, floor);
        } else {
            env.fan_update(chip_temp_max, vr_temp, idle);
        }

        let over = [env.fan_get(0, 2) != 0 || (nexus && chip_temp_max >= 80.0),
                    env.fan_get(1, 2) != 0 || (nexus && vr_temp >= 105.0)];
        if over[0] || over[1] {
            let (mut oh0, mut oh1) = (env.fan_get(0, 3), env.fan_get(1, 3));
            if nexus {
                oh0 = if oh0 == 0 { 80 } else { oh0.min(80) };
                oh1 = if oh1 == 0 { 105 } else { oh1.min(105) };
            }
            let status = ((chip_temp_max as u32) << 24)
                | ((oh0 as u32) << 16)
                | ((vr_temp as u32) << 8)
                | oh1 as u32;
            // the ASIC takes priority over the VR
            let error = if over[0] {
                ERROR_TEMP_FAULT
            } else {
                ERROR_VREG_TEMP_FAULT
            };
            if nexus {
                env.fan_update(f32::NAN, f32::NAN, false);
                if powered && env.is_initialized() { self.nexus_fault_pause(env, &mut last, error, status); }
            } else {
                env.set_board_error(error, status);
                env.set_voltage(0.0);
            }
            log!(
                Error,
                TAG,
                "System overheated (chip={}°C/thresh={oh0}°C vr={}°C/thresh={oh1}°C) - Shutting down asic voltage",
                fixed(chip_temp_max as f64, 1),
                fixed(vr_temp as f64, 2)
            );
        }
        // A missing second fan is legitimate. Three consecutive samples with
        // neither channel reporting rotation trigger ordinary hardware pause.
        // Force maximum cooling immediately on the first failed tach sample.
        if nexus && powered && env.is_initialized() && !env.is_shutdown() {
            if env.nexus_fan_rotating() {
                last.fan_misses = 0;
            } else {
                last.fan_misses = last.fan_misses.saturating_add(1);
                env.fan_update(f32::NAN, f32::NAN, false);
                if last.fan_misses >= FAN_MISS_LIMIT {
                    self.nexus_fault_pause(env, &mut last, ERROR_FAN_FAULT, 0);
                }
            }
        } else { last.fan_misses = 0; }
        // For Nexus, evaluate actual telemetry and temperatures BEFORE any
        // settings changes; never re-enable a rail in a fault cycle.
        if nexus && powered && last.pause.state == MiningState::Running && !sensor_fault
            && !over[0] && !over[1] && last.fan_misses == 0 {
            self.apply_asic_settings(env, &mut last);
        }
        let fan = [
            env.fan_get(0, 1) as f32,
            env.fan_get(0, 0) as f32,
            env.fan_get(1, 1) as f32,
            env.fan_get(1, 0) as f32,
        ];
        env.influx_fan(fan);
        drop(last);
        env.unlock();
    }

    /// The task: a cycle every 2 s (fixed rate; a late cycle skips the
    /// missed ticks).
    pub fn run(&self, env: &mut impl Env) -> ! {
        std::thread::sleep(Duration::from_millis(1000));
        let period = Duration::from_millis(POLL_MS);
        let mut next = Instant::now() + period;
        loop {
            let now = Instant::now();
            if next > now {
                std::thread::sleep(next - now);
            }
            self.cycle(env);
            next += period;
            let now = Instant::now();
            while next <= now {
                next += period;
            }
        }
    }
}

#[cfg(test)]
mod tests;
