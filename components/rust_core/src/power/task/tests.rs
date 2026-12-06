//! The cycle against the sequence of the former C++ task
//! (`power_management_task.cpp`), on a recording fake board.

use super::*;

#[derive(Default)]
struct Fake {
    log: Vec<String>,
    shutdown: bool,
    initialized: bool,
    buck: bool,
    mv: u16,
    mhz: u16,
    vr_hz: u32,
    chips: Vec<f32>,
    sensors: Vec<f32>,
    power: [f32; 8],
    fault: (c_int, u32),
    overheated: [bool; 2],
    now: u64,
    request: Option<Request>,
    parked: bool,
    resume_ok: bool,
    mining_state: Option<MiningState>,
    ramping: bool,
    nexus: bool,
    voltage_fail: bool,
    frequency_fail: bool,
    frequency_request_fail: bool,
    commanded_frequency: Option<f32>,
    fan_missing: bool,
}

impl Fake {
    fn rec(&mut self, s: impl Into<String>) {
        self.log.push(s.into());
    }
    fn take(&mut self) -> Vec<String> {
        std::mem::take(&mut self.log)
    }
}

impl Env for Fake {
    fn lock(&mut self) {
        self.rec("lock");
    }
    fn unlock(&mut self) {
        self.rec("unlock");
    }
    fn is_shutdown(&mut self) -> bool {
        self.shutdown
    }
    fn is_initialized(&mut self) -> bool {
        self.initialized
    }
    fn is_buck_initialized(&mut self) -> bool {
        self.buck
    }
    fn asic_voltage_millis(&mut self) -> u16 {
        self.mv
    }
    fn set_voltage(&mut self, volts: f32) {
        self.rec(format!("voltage {volts}"));
    }
    fn set_voltage_checked(&mut self, volts: f32) -> bool {
        self.set_voltage(volts);
        !self.voltage_fail
    }
    fn asic_frequency(&mut self) -> u16 {
        self.mhz
    }
    fn set_asic_frequency(&mut self, mhz: f32) -> bool {
        self.rec(format!("frequency {mhz}"));
        !self.frequency_request_fail
    }
    fn frequency_ramping(&mut self) -> bool {
        self.ramping
    }
    fn frequency_command_failed(&mut self) -> bool { self.frequency_fail }
    fn frequency_commanded(&mut self, mhz: f32) -> bool {
        self.commanded_frequency == Some(mhz)
    }
    fn vr_frequency(&mut self) -> u32 {
        self.vr_hz
    }
    fn set_vr_frequency(&mut self, hz: u32) {
        self.rec(format!("vr {hz}"));
    }
    fn request_chip_temps(&mut self) {
        self.rec("chip temps");
    }
    fn max_chip_temp(&mut self) -> f32 {
        self.chips.iter().fold(0.0, |a, &b| cmax(a, b))
    }
    fn asic_count(&mut self) -> c_int {
        self.chips.len() as c_int
    }
    fn chip_temp(&mut self, i: c_int) -> f32 {
        self.chips[i as usize]
    }
    fn request_buck_telemetry(&mut self) {
        self.rec("buck telemetry");
    }
    fn power(&mut self, what: c_int) -> f32 {
        self.power[what as usize]
    }
    fn fault(&mut self) -> (c_int, u32) {
        self.fault
    }
    fn set_board_error(&mut self, error: c_int, status: u32) {
        self.rec(format!("error {error} {status:08x}"));
    }
    fn num_temp_sensors(&mut self) -> c_int {
        self.sensors.len() as c_int
    }
    fn temperature(&mut self, i: c_int) -> f32 {
        self.sensors[i as usize]
    }
    fn nexus_temperature_sensors(&self) -> bool { self.nexus }
    fn nexus_fan_rotating(&mut self) -> bool { !self.fan_missing }
    fn fan_update(&mut self, chip: f32, vr: f32, idle: bool) {
        self.rec(format!(
            "fan {chip} {vr}{}",
            if idle { " idle" } else { "" }
        ));
    }
    fn fan_update_with_floor(&mut self, chip: f32, vr: f32, idle: bool, floor: u16) {
        self.fan_update(chip, vr, idle);
        self.rec(format!("cooling floor {floor}"));
    }
    fn fan_get(&mut self, ch: c_int, what: c_int) -> u16 {
        match what {
            0 => 1000 + ch as u16,
            1 => 30 + ch as u16,
            2 => self.overheated[ch as usize] as u16,
            _ => 70 + ch as u16,
        }
    }
    fn influx_pwr(&mut self, v: [f32; 6]) {
        self.rec(format!("influx pwr {v:?}"));
    }
    fn influx_temperature(&mut self, chip: f32, vr: f32) {
        self.rec(format!("influx temp {chip} {vr}"));
    }
    fn influx_fan(&mut self, v: [f32; 4]) {
        self.rec(format!("influx fan {v:?}"));
    }
    fn now_us(&mut self) -> u64 {
        self.now
    }
    fn take_mining_request(&mut self) -> Option<Request> {
        self.request.take()
    }
    fn set_mining_state(&mut self, s: MiningState) {
        self.mining_state = Some(s);
    }
    fn close_mining_gate(&mut self, closed: bool) {
        self.rec(if closed { "gate closed" } else { "gate open" });
    }
    fn mining_parked(&mut self) -> bool {
        self.parked
    }
    fn pause_board(&mut self) {
        self.rec("board pause");
        self.initialized = false;
        self.chips.iter_mut().for_each(|c| *c = 0.0);
    }
    fn resume_board(&mut self) -> bool {
        self.rec("board resume");
        self.initialized = self.resume_ok;
        self.resume_ok
    }
    fn clear_hardware_errors(&mut self) {
        self.rec("errors cleared");
    }
}

fn running() -> Fake {
    Fake {
        initialized: true,
        buck: true,
        mv: 1010,
        mhz: 600,
        vr_hz: 4000,
        chips: vec![55.5, 57.25, 56.0, 0.0],
        sensors: vec![],
        power: [12.1, 11.5, 139.0, 120.0, 1.01, 118.8, 57.0, 52.0],
        ..Fake::default()
    }
}

#[test]
fn first_cycles() {
    let t = PowerTask::new(false);
    let mut f = running();
    t.cycle(&mut f);
    // first cycle: settings applied, telemetry requested, chip max for the PID
    assert_eq!(
        f.take(),
        [
            "lock",
            "voltage 1.01",
            "frequency 600",
            "vr 4000",
            "chip temps",
            "buck telemetry",
            "influx pwr [12.1, 11.5, 139.0, 1.01, 118.8, 120.0]",
            "influx temp 57.25 57",
            "fan 57.25 57",
            "influx fan [30.0, 1000.0, 31.0, 1001.0]",
            "unlock",
        ]
    );
    assert_eq!(t.get(0), 139.0);
    assert_eq!(t.get(1), (12.1f32 as f64 * 1000.0) as f32);
    assert_eq!(t.get(2), 11500.0);
    assert_eq!(t.get(3), 57.25);
    assert_eq!(t.get(4), 57.0);
    assert_eq!(t.get(5), 52.0);

    // unchanged settings: nothing applied; telemetry request every 15 s
    f.now = 14_999_999;
    t.cycle(&mut f);
    let l = f.take();
    assert!(!l
        .iter()
        .any(|s| s.starts_with("voltage") || s == "buck telemetry"));
    f.now = 15_000_000;
    f.mhz = 625;
    t.cycle(&mut f);
    let l = f.take();
    assert_eq!(l[1], "frequency 625");
    assert_eq!(l[3], "buck telemetry");
    // late: one request, the next one on the 15 s grid
    f.now = 47_000_000;
    t.cycle(&mut f);
    assert_eq!(
        f.take().iter().filter(|s| *s == "buck telemetry").count(),
        1
    );
    f.now = 59_000_000;
    t.cycle(&mut f);
    assert!(!f.take().iter().any(|s| s == "buck telemetry"));
    f.now = 60_000_000;
    t.cycle(&mut f);
    assert!(f.take().iter().any(|s| s == "buck telemetry"));
}

#[test]
fn not_initialized_and_shutdown() {
    let t = PowerTask::new(false);
    let mut f = Fake {
        sensors: vec![41.0, 0.0, 43.5],
        ..Fake::default()
    };
    t.cycle(&mut f);
    // no settings, no chip temps, no telemetry; the board sensors drive the fan
    assert_eq!(
        f.take(),
        [
            "lock",
            "influx temp 43.5 0",
            "fan 43.5 0",
            "influx fan [30.0, 1000.0, 31.0, 1001.0]",
            "unlock"
        ]
    );
    let mut f = running();
    f.shutdown = true;
    t.cycle(&mut f);
    let l = f.take();
    assert_eq!(l[1], "chip temps");
}

#[test]
fn temperature_selection() {
    // other boards: the chips if available, else the board sensors
    let t = PowerTask::new(false);
    let mut f = running();
    f.sensors = vec![60.0];
    t.cycle(&mut f);
    assert!(f.take().contains(&"fan 57.25 57".to_string()));
    // NQ+: the maximum of both
    let t = PowerTask::new(true);
    let mut f = running();
    f.sensors = vec![60.0, f32::NAN];
    t.cycle(&mut f);
    assert!(f.take().contains(&"fan 60 57".to_string()));
}

#[test]
fn faults_and_overheat() {
    let t = PowerTask::new(false);
    let mut f = running();
    f.fault = (4, 0x1234);
    t.cycle(&mut f);
    let l = f.take();
    let i = l.iter().position(|s| s.starts_with("influx pwr")).unwrap();
    assert_eq!(l[i + 1..i + 3], ["error 4 00001234", "voltage 0"]);

    // the VR channel overheated
    f.fault = (0, 0);
    f.overheated = [false, true];
    t.cycle(&mut f);
    let l = f.take();
    let i = l.iter().position(|s| s.starts_with("fan ")).unwrap();
    assert_eq!(l[i + 1..i + 3], ["error 2 39463947", "voltage 0"]);
    // both: the ASIC wins
    f.overheated = [true, true];
    t.cycle(&mut f);
    assert!(f.take().contains(&"error 1 39463947".to_string()));
    // negative/NaN temperatures saturate in the status word
    f.chips = vec![];
    f.sensors = vec![-5.0];
    f.power[6] = f32::NAN;
    t.cycle(&mut f);
    assert!(f.take().contains(&"error 1 00460047".to_string()));
}

/// Runs cycles until `n` have passed, `dt_us` apart.
fn cycles(t: &PowerTask, f: &mut Fake, n: usize, dt_us: u64) -> Vec<String> {
    let mut l = Vec::new();
    for _ in 0..n {
        f.now += dt_us;
        t.cycle(f);
        l.extend(f.take());
    }
    l
}

#[test]
fn pause_waits_for_the_parked_tasks() {
    let t = PowerTask::new(false);
    let mut f = running();
    t.cycle(&mut f);
    f.take();

    f.request = Some(Request::Pause);
    t.cycle(&mut f);
    let l = f.take();
    assert_eq!(l[..2], ["lock", "gate closed"]);
    assert_eq!(f.mining_state, Some(MiningState::Pausing));
    // still powered: faults count until the chain is off
    f.fault = (4, 1);
    t.cycle(&mut f);
    let l = f.take();
    assert!(
        !l.contains(&"board pause".to_string()),
        "tasks not parked yet"
    );
    assert!(l.contains(&"error 4 00000001".to_string()));

    f.parked = true;
    t.cycle(&mut f);
    let l = f.take();
    assert_eq!(l[..2], ["lock", "board pause"]);
    assert_eq!(f.mining_state, Some(MiningState::Paused));
    // paused: no settings, no chip temperatures, no regulator faults; the
    // telemetry and the fans go on
    f.mv = 1100;
    let l = cycles(&t, &mut f, 3, 2_000_000);
    assert!(!l
        .iter()
        .any(|s| s.starts_with("voltage") || s.starts_with("error") || s == "chip temps"));
    assert!(l.iter().any(|s| s.starts_with("fan ")));
    // the chain is off: the fans idle
    assert!(l
        .iter()
        .filter(|s| s.starts_with("fan "))
        .all(|s| s.ends_with(" idle")));
    assert!(l.iter().any(|s| s.starts_with("influx pwr")));
    // a second pause changes nothing
    f.request = Some(Request::Pause);
    assert!(!cycles(&t, &mut f, 1, 2_000_000).contains(&"board pause".to_string()));
}

#[test]
fn resume_reinitializes_and_applies_the_settings() {
    let t = PowerTask::new(false);
    let mut f = running();
    f.parked = true;
    f.resume_ok = true;
    t.cycle(&mut f);
    f.request = Some(Request::Pause);
    cycles(&t, &mut f, 2, 2_000_000);
    assert_eq!(f.mining_state, Some(MiningState::Paused));

    // too early: the request waits for the minimum off time
    f.request = Some(Request::Resume);
    let l = cycles(&t, &mut f, 2, 2_000_000);
    assert!(!l.contains(&"board resume".to_string()));
    assert_eq!(f.mining_state, Some(MiningState::Paused));

    // a voltage changed while paused is applied after the resume, the
    // unchanged frequency is sent again (the chain was reset)
    f.mv = 1100;
    let l = cycles(&t, &mut f, 1, 2_000_000);
    assert_eq!(
        l[..7],
        [
            "lock",
            "board resume",
            "errors cleared",
            "gate open",
            "voltage 1.1",
            "frequency 600",
            "vr 4000"
        ]
    );
    assert_eq!(f.mining_state, Some(MiningState::Running));
    // faults count again
    f.fault = (3, 2);
    assert!(cycles(&t, &mut f, 1, 2_000_000).contains(&"error 3 00000002".to_string()));
}

#[test]
fn a_failed_resume_stays_paused() {
    let t = PowerTask::new(false);
    let mut f = running();
    f.parked = true;
    t.cycle(&mut f);
    f.request = Some(Request::Pause);
    cycles(&t, &mut f, 2, 2_000_000);
    f.request = Some(Request::Resume);
    let l = cycles(&t, &mut f, 1, PAUSE_MIN_US);
    assert_eq!(l[..3], ["lock", "board resume", "board pause"]);
    assert!(!l.contains(&"gate open".to_string()));
    assert_eq!(f.mining_state, Some(MiningState::Paused));
    // a new request tries again
    f.resume_ok = true;
    f.request = Some(Request::Resume);
    let l = cycles(&t, &mut f, 1, PAUSE_MIN_US);
    assert!(l.contains(&"gate open".to_string()));
}

#[test]
fn no_pause_steps_in_shutdown() {
    let t = PowerTask::new(false);
    let mut f = running();
    f.shutdown = true;
    f.request = Some(Request::Pause);
    t.cycle(&mut f);
    assert!(!f.take().contains(&"gate closed".to_string()));
    assert_eq!(f.mining_state, None);
}

#[test]
fn a_lower_voltage_waits_for_the_frequency_ramp() {
    let t = PowerTask::new(false);
    let mut f = running();
    t.cycle(&mut f);
    f.take();
    // both lower: the frequency first, the voltage once the ramp is down
    f.mhz = 500;
    f.mv = 950;
    t.cycle(&mut f);
    let l = f.take();
    assert!(l.contains(&"frequency 500".to_string()));
    assert!(!l.iter().any(|s| s.starts_with("voltage")));
    f.ramping = true;
    t.cycle(&mut f);
    assert!(!f.take().iter().any(|s| s.starts_with("voltage")));
    f.ramping = false;
    t.cycle(&mut f);
    assert!(f.take().contains(&"voltage 0.95".to_string()));

    // both higher: the voltage at once (before the frequency ramp)
    f.mhz = 650;
    f.mv = 1100;
    t.cycle(&mut f);
    let l = f.take();
    let v = l.iter().position(|s| s == "voltage 1.1").unwrap();
    let fr = l.iter().position(|s| s == "frequency 650").unwrap();
    assert!(v < fr);
}

#[test]
fn fans_idle_only_while_the_chain_is_off() {
    let fan = |l: &[String]| l.iter().find(|s| s.starts_with("fan ")).cloned().unwrap();
    let t = PowerTask::new(false);
    let mut f = running();
    f.parked = true;
    f.resume_ok = true;
    t.cycle(&mut f);
    assert!(!fan(&f.take()).ends_with(" idle"), "mining");

    // pausing: the chain is still on until the tasks are parked
    f.parked = false;
    f.request = Some(Request::Pause);
    assert!(!fan(&cycles(&t, &mut f, 1, 2_000_000)).ends_with(" idle"));
    f.parked = true;
    assert!(
        fan(&cycles(&t, &mut f, 1, 2_000_000)).ends_with(" idle"),
        "paused"
    );

    // resumed: the configured fan mode again
    f.request = Some(Request::Resume);
    let l = cycles(&t, &mut f, 1, PAUSE_MIN_US);
    assert!(l.contains(&"gate open".to_string()));
    assert!(!fan(&l).ends_with(" idle"), "resumed");

    // shut down (the chain off until the restart)
    f.shutdown = true;
    assert!(
        fan(&cycles(&t, &mut f, 1, 2_000_000)).ends_with(" idle"),
        "shutdown"
    );
}

#[test]
fn nexus_temperature_failure_uses_normal_power_off() {
    let task = PowerTask::new(false);
    let mut f = Fake { nexus: true, initialized: true, buck: true,
        sensors: vec![f32::NAN], ..Default::default() };
    f.power = [12.0, 10.0, 120.0, 105.0, 2.35, 45.0, 50.0, 45.0];
    task.cycle(&mut f);
    assert!(f.log.iter().any(|v| v == "fan NaN NaN"));
    assert!(f.log.iter().any(|v| v == "error 7 00000001"));
    assert!(f.log.iter().any(|v| v == "voltage 0"));
    assert!(task.get(3).is_nan());
    assert_eq!(task.get(4), 50.0);
    assert_eq!(f.mining_state, Some(MiningState::Paused));
    assert!(f.log.iter().any(|v| v == "board pause"));
    // Fix the sensor and resume through the existing user-facing path.
    f.sensors[0] = 45.0;
    f.mv = 2350;
    f.mhz = 800;
    f.resume_ok = true;
    f.parked = true;
    f.now = PAUSE_MIN_US;
    f.request = Some(Request::Resume);
    f.log.clear();
    task.cycle(&mut f);
    assert_eq!(f.mining_state, Some(MiningState::Running));
    assert!(f.log.iter().any(|v| v == "gate open"));
    assert!(!f.log.iter().any(|v| v.starts_with("error 7")));
}

#[test]
fn nexus_zero_temperature_and_valid_sensor_do_not_stop_mining() {
    let task = PowerTask::new(false);
    let mut f = Fake { nexus: true, initialized: true, buck: true,
        mv: 2350, mhz: 800, sensors: vec![0.0], ..Default::default() };
    f.power = [12.0, 10.0, 120.0, 105.0, 2.35, 45.0, 25.0, 30.0];
    task.cycle(&mut f);
    assert!(f.log.iter().any(|v| v == "fan 0 25"));
    assert!(!f.log.iter().any(|v| v.starts_with("error 7") || v == "voltage 0"));
}

fn nexus_running() -> Fake {
    Fake { nexus: true, initialized: true, buck: true, mv: 2350, mhz: 800,
        sensors: vec![55.0], power: [12.0, 10.0, 120.0, 105.0, 2.35, 45.0, 50.0, 45.0],
        ..Default::default() }
}

#[test]
fn nexus_cooling_floor_uses_external_and_internal_temperatures() {
    assert_eq!(nexus_cooling_floor(30.0, 30.0, Some(40.0), true), 50);
    assert!(nexus_cooling_floor(55.0, 55.0, Some(81.0), true) >= 80);
    assert_eq!(nexus_cooling_floor(62.8, 65.9, Some(93.0), true), 100);
    assert_eq!(nexus_cooling_floor(70.0, 50.0, Some(45.0), true), 100);
    assert_eq!(nexus_cooling_floor(30.0, 30.0, None, false), 0);
    assert_eq!(nexus_cooling_floor(30.0, 30.0, None, true), 100);
    assert!(nexus_cooling_floor(65.0, 50.0, None, false) >= 83);
    assert_eq!(nexus_cooling_floor(35.0, 35.0, Some(f32::NAN), true), 100);
}

#[test]
fn nexus_cycle_uses_internal_temperature_without_faking_external_sensor() {
    let t = PowerTask::new(false);
    let mut f = nexus_running();
    f.power[7] = 93.0;
    t.cycle(&mut f);
    assert!(f.log.contains(&"fan 55 50".into()));
    assert!(f.log.contains(&"cooling floor 100".into()));
    assert_eq!(t.get(4), 50.0);
    assert_eq!(t.get(5), 93.0);
    assert!(!f.log.contains(&"board pause".into()));
}

#[test]
fn nexus_regulator_fault_pauses_before_settings_and_cannot_reenergize() {
    let t = PowerTask::new(false);
    let mut f = nexus_running();
    f.fault = (ERROR_PSU_FAULT, 0x40);
    t.cycle(&mut f);
    assert_eq!(f.mining_state, Some(MiningState::Paused));
    assert!(f.log.contains(&"board pause".into()));
    assert!(!f.log.contains(&"voltage 2.35".into()));
    f.mv = 2400; f.fault = (0, 0); f.log.clear();
    t.cycle(&mut f);
    assert!(!f.log.iter().any(|v| v.starts_with("voltage ") && v != "voltage 0"));
}

#[test]
fn nexus_invalid_measurements_are_not_influx_zeroes() {
    let t = PowerTask::new(false);
    let mut f = nexus_running();
    f.power[4] = f32::NAN;
    t.cycle(&mut f);
    assert_eq!(f.mining_state, Some(MiningState::Paused));
    assert!(!f.log.iter().any(|s| s.starts_with("influx pwr")));
    assert!(f.log.contains(&"error 5 00000000".into()));
}

#[test]
fn nexus_overheat_uses_normal_pause_even_if_user_threshold_disabled() {
    let t = PowerTask::new(false);
    let mut f = nexus_running();
    f.sensors[0] = 80.0;
    t.cycle(&mut f);
    assert_eq!(f.mining_state, Some(MiningState::Paused));
    assert!(f.log.contains(&"board pause".into()));
    assert!(!f.log.contains(&"voltage 2.35".into()));
}

#[test]
fn nexus_failed_voltage_change_does_not_ramp_frequency() {
    let t = PowerTask::new(false);
    let mut f = nexus_running();
    f.voltage_fail = true;
    t.cycle(&mut f);
    assert_eq!(f.mining_state, Some(MiningState::Paused));
    assert!(!f.log.iter().any(|s| s.starts_with("frequency ")));
}

#[test]
fn nexus_voltage_reduction_requires_completed_target_command() {
    let t = PowerTask::new(false);
    let mut f = nexus_running();
    t.cycle(&mut f);
    f.take();
    f.commanded_frequency = Some(800.0);
    f.mv = 2300;
    f.mhz = 700;
    t.cycle(&mut f);
    assert!(f.take().contains(&"frequency 700".into()));
    // A false ramping flag is not sufficient evidence of a finished ramp.
    t.cycle(&mut f);
    assert!(!f.take().iter().any(|s| s.starts_with("voltage ")));
    f.commanded_frequency = Some(700.0);
    t.cycle(&mut f);
    assert!(f.take().contains(&"voltage 2.3".into()));
}

#[test]
fn nexus_failed_frequency_command_uses_normal_pause_without_reducing_to_target_voltage() {
    let t = PowerTask::new(false);
    let mut f = nexus_running();
    t.cycle(&mut f);
    f.take();
    f.mv = 2300;
    f.frequency_fail = true;
    t.cycle(&mut f);
    assert_eq!(f.mining_state, Some(MiningState::Paused));
    assert!(f.log.contains(&"error 9 00000000".into()));
    assert!(f.log.contains(&"board pause".into()));
    assert!(!f.log.contains(&"voltage 2.3".into()));
}

#[test]
fn nexus_rejected_frequency_request_pauses() {
    let t = PowerTask::new(false);
    let mut f = nexus_running();
    f.frequency_request_fail = true;
    t.cycle(&mut f);
    assert_eq!(f.mining_state, Some(MiningState::Paused));
    assert!(f.log.contains(&"error 9 00000000".into()));
}

#[test]
fn nexus_preflight_temperature_and_rail_boundaries() {
    assert!(nexus_start_temperatures_ok(55.0, 60.0));
    assert!(!nexus_start_temperatures_ok(f32::NAN, 60.0));
    assert!(!nexus_start_temperatures_ok(80.0, 60.0));
    assert!(!nexus_start_temperatures_ok(55.0, 105.0));
    assert!(nexus_rail_matches(2.35, 2.34));
    assert!(!nexus_rail_matches(2.35, 0.0));
    assert!(!nexus_rail_matches(2.35, f32::NAN));
    assert!(!nexus_rail_matches(2.35, 2.55));
    assert!(!nexus_rail_matches(2.6, 2.65));
}

#[test]
fn nexus_no_tach_forces_full_cooling_then_pauses_and_recovers() {
    let t = PowerTask::new(false);
    let mut f = nexus_running();
    f.fan_missing = true;
    for _ in 0..2 {
        t.cycle(&mut f);
        assert!(f.log.contains(&"fan NaN NaN".into()));
        assert!(f.initialized);
        f.log.clear();
    }
    f.fan_missing = false;
    t.cycle(&mut f);
    assert!(f.initialized);
    f.fan_missing = true;
    for _ in 0..3 { t.cycle(&mut f); }
    assert_eq!(f.mining_state, Some(MiningState::Paused));
    assert!(f.log.contains(&"error 8 00000000".into()));
}

#[test]
fn nexus_failed_boot_uses_existing_resume_path() {
    let t = PowerTask::new(false);
    let mut f = nexus_running();
    f.initialized = false;
    f.buck = false;
    f.parked = true;
    f.now = 1_000_000;
    t.record_failed_nexus_start(&mut f);
    assert_eq!(f.mining_state, Some(MiningState::Paused));
    assert_eq!(f.take(), ["gate closed"]);
    f.request = Some(Request::Resume);
    f.now += PAUSE_MIN_US - 1;
    t.cycle(&mut f);
    assert!(!f.take().contains(&"board resume".to_string()));
    f.now += 1;
    t.cycle(&mut f);
    assert!(f.take().contains(&"board resume".to_string()));
    assert_eq!(f.mining_state, Some(MiningState::Paused));
    f.resume_ok = true;
    f.request = Some(Request::Resume);
    f.now += PAUSE_MIN_US;
    t.cycle(&mut f);
    assert_eq!(f.mining_state, Some(MiningState::Running));
    assert!(f.take().contains(&"gate open".to_string()));
}

#[test]
fn nexus_successful_boot_does_not_enter_recovery() {
    let t = PowerTask::new(false);
    let mut f = nexus_running();
    t.record_failed_nexus_start(&mut f);
    assert!(f.take().is_empty());
    assert_eq!(f.mining_state, None);
}
