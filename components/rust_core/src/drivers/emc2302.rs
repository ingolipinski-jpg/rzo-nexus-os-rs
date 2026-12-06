//! EMC2302 two-channel fan controller (port of
//! `main/boards/drivers/EMC2302.cpp`): init (polarity, push-pull outputs,
//! 19.53 kHz PWM, 5-edge tach), duty cycle per channel, RPM from the tach
//! counter. Verified against the
//! C++ driver by `tests/emc2302.rs`.
//!
//! Edge cases:
//! - a tach reading of 0 gives 0 RPM;
//! - a negative (or NaN) duty cycle is 0 %.

use core::ffi::{c_int, CStr};

use crate::drivers::i2c::RegBus;
use crate::log::log;
use crate::util::cutil::fixed;

const TAG: &CStr = c"emc2302";
pub const ADDR: u8 = 0x2e;
const POLARITY: u8 = 0x2a;
const OUTPUT_CONFIG: u8 = 0x2b;
const BASE_F123: u8 = 0x2d;
const FAN1: u8 = 0x30;
const FAN2: u8 = 0x40;
const OFS_FAN_SETTING: u8 = 0x00;
const OFS_FAN_CONFIG1: u8 = 0x02;
const OFS_TACH_READING_MSB: u8 = 0x0e;
const OFS_TACH_READING_LSB: u8 = 0x0f;

/// Channel 0 is the controller's fan 2, channel 1 its fan 1.
fn base(channel: c_int) -> u8 {
    if channel == 0 {
        FAN2
    } else {
        FAN1
    }
}

pub fn init(bus: &mut impl RegBus, invert_polarity: bool) -> bool {
    log!(Info, TAG, "initializing EMC2302");
    // polarity of both channels; push-pull outputs; 19.53 kHz base
    // frequency on both (PMB1 bits 1:0, PMB2 bits 3:2 = 01; the former 0x09
    // set PWM2 to 4.882 kHz); manual control with 5 tach edges (2 poles)
    bus.write(ADDR, POLARITY, if invert_polarity { 0x03 } else { 0x00 })
        && bus.write(ADDR, OUTPUT_CONFIG, 0x03)
        && bus.write(ADDR, BASE_F123, (0x01 << 0) | (0x01 << 2))
        && bus.write(ADDR, FAN1 + OFS_FAN_CONFIG1, 0b01 << 3)
        && bus.write(ADDR, FAN2 + OFS_FAN_CONFIG1, 0b01 << 3)
}

pub fn set_polarity(bus: &mut impl RegBus, invert: bool) -> bool {
    bus.write(ADDR, POLARITY, if invert { 0x03 } else { 0x00 })
}

/// The duty register value of `percent` (0..1).
pub fn duty(percent: f32) -> u8 {
    let v = (percent as f64 * 255.0 + 0.5) as i32;
    v.clamp(0, 255) as u8
}

pub fn set_speed(bus: &mut impl RegBus, channel: c_int, percent: f32) -> bool {
    let value = duty(percent);
    log!(
        Info,
        TAG,
        "setting fan {channel} speed to {}% (0x{value:02x})",
        fixed(percent as f64 * 100.0, 2)
    );
    bus.write(ADDR, base(channel) + OFS_FAN_SETTING, value)
}

/// Nexus diagnostic readback: a command register is not a measurement of
/// the PWM waveform or of the physical airflow.
pub fn set_speed_observed(bus: &mut impl RegBus, channel: c_int, percent: f32) -> bool {
    if !(0..=1).contains(&channel) { return false; }
    let expected = duty(percent);
    let written = set_speed(bus, channel, percent);
    let actual = bus.read(ADDR, base(channel) + OFS_FAN_SETTING);
    if written && actual == Some(expected) {
        log!(Info, TAG, "Nexus fan {channel} PWM register confirmed 0x{expected:02x}");
        true
    } else {
        log!(Error, TAG, "Nexus fan {channel} PWM command/readback failed: expected 0x{expected:02x}, got {actual:?}, write={written}");
        false
    }
}

/// RPM from the tach registers (8191 = no fan: 0).
pub fn rpm(msb: u8, lsb: u8) -> u16 {
    // the 3 low bits of the LSB are unused
    let raw = ((msb as i32) << 5) | (lsb as i32 >> 3);
    if raw == 0 || raw >= 8191 {
        return 0;
    }
    // 60 * 32768 Hz * range multiplier 1 * (5 edges - 1) / 2 poles / count
    // (NF-A9x14: 87 Hz tach at 100 %, raw 1487 -> 2644 RPM)
    let rpm = 60 * 32768 * 4 / 2 / raw;
    if rpm > 65535 {
        log!(Error, TAG, "fan speed RPM > 16bit: {rpm}");
        return 0;
    }
    rpm as u16
}

/// Distinguish a valid tach signal, no pulses, invalid data and I/O failure.
/// No pulses alone cannot distinguish an unplugged fan from a stopped fan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tach { Rotating(u16), NoPulses, Invalid, IoError }

pub fn tach(bus: &mut impl RegBus, channel: c_int) -> Tach {
    if !(0..=1).contains(&channel) { return Tach::Invalid; }
    let b = base(channel);
    let Some(hi) = bus.read(ADDR, b + OFS_TACH_READING_MSB) else { return Tach::IoError; };
    let Some(lo) = bus.read(ADDR, b + OFS_TACH_READING_LSB) else { return Tach::IoError; };
    // EMC2302 datasheet rev 1.3, section 5.18, p. 38: the first
    // high-byte read latches its matching low byte. Reading high again
    // can capture a newer tach sample and incorrectly reject valid rotation.
    let raw = ((hi as u16) << 5) | ((lo as u16) >> 3);
    if raw == 8191 { return Tach::NoPulses; }
    match rpm(hi, lo) {
        0 => Tach::Invalid,
        n => Tach::Rotating(n),
    }
}

/// Nexus may have just one fitted fan. Require at least one valid tach signal;
/// a missing optional second fan is not itself a hardware fault.
pub fn any_rotating(bus: &mut impl RegBus) -> bool {
    let first = tach(bus, 0);
    if matches!(first, Tach::Rotating(_)) { return true; }
    let second = tach(bus, 1);
    if matches!(second, Tach::Rotating(_)) { return true; }
    log!(Warn, TAG, "Nexus tach safety check: no valid rotation; channel0={first:?}, channel1={second:?}");
    false
}

/// Startup-only wait: do not request ASIC rail enable before a real tach signal.
/// Allow a cold fan five seconds to start instead of two. This does not
/// change the runtime fan-fault threshold or accept an absent tach signal.
pub(crate) fn wait_for_startup_tach(
    mut sample: impl FnMut() -> bool,
    mut delay: impl FnMut(u32),
) -> bool {
    for _ in 0..20 {
        delay(250);
        if sample() { return true; }
    }
    false
}

/// The channel's RPM; None on a bus error.
pub fn speed(bus: &mut impl RegBus, channel: c_int) -> Option<u16> {
    speed_observed(bus, channel).map(|(r, _)| r)
}

/// Display observation uses the same latched high/low pair as tach().
/// Safety checks still require their own fresh successful sample.
pub(crate) fn speed_observed(bus: &mut impl RegBus, channel: c_int) -> Option<(u16, Tach)> {
    let msb = bus.read(ADDR, base(channel) + OFS_TACH_READING_MSB)?;
    let lsb = bus.read(ADDR, base(channel) + OFS_TACH_READING_LSB)?;
    let r = rpm(msb, lsb);
    let raw = ((msb as u16) << 5) | ((lsb as u16) >> 3);
    let observed = if raw == 8191 { Tach::NoPulses }
        else if r == 0 { Tach::Invalid } else { Tach::Rotating(r) };
    log!(Info, TAG, "fan speed: {r}RPM");
    Some((r, observed))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Readings { values: std::collections::VecDeque<(u8, Option<u8>)> }
    impl RegBus for Readings {
        fn read(&mut self, addr: u8, reg: u8) -> Option<u8> {
            assert_eq!(addr, ADDR);
            let (expected, value) = self.values.pop_front().unwrap();
            assert_eq!(reg, expected);
            value
        }
        fn write(&mut self, _: u8, _: u8, _: u8) -> bool { panic!("tach must not write") }
    }
    #[test]
    fn observed_speed_preserves_original_two_reads_and_rpm() {
        for (hi, lo, expected) in [
            (46, 120, (2644, Tach::Rotating(2644))),
            (255, 248, (0, Tach::NoPulses)),
            (0, 0, (0, Tach::Invalid)),
        ] {
            let mut bus = Readings { values: [(0x4e, Some(hi)), (0x4f, Some(lo))].into() };
            assert_eq!(speed_observed(&mut bus, 0), Some(expected));
            assert!(bus.values.is_empty());
        }
        let mut bus = Readings { values: [(0x4e, None)].into() };
        assert_eq!(speed_observed(&mut bus, 0), None);
        assert!(bus.values.is_empty());
    }

    #[test]
    fn tach_distinguishes_rotation_no_pulses_and_error() {
        for (values, expected) in [
            (vec![(0x4e, Some(46)), (0x4f, Some(120))], Tach::Rotating(2644)),
            (vec![(0x4e, Some(255)), (0x4f, Some(248))], Tach::NoPulses),
            (vec![(0x4e, Some(0)), (0x4f, Some(0))], Tach::Invalid),
            (vec![(0x4e, None)], Tach::IoError),
            (vec![(0x4e, Some(46)), (0x4f, None)], Tach::IoError),
        ] {
            let mut bus = Readings { values: values.into() };
            assert_eq!(tach(&mut bus, 0), expected);
            assert!(bus.values.is_empty());
        }
        let mut bus = Readings { values: [(0x3e, Some(46)), (0x3f, Some(120))].into() };
        assert_eq!(tach(&mut bus, 1), Tach::Rotating(2644));
        assert!(bus.values.is_empty());
    }

    #[test]
    fn tach_accepts_successive_latched_samples_with_different_high_bytes() {
        let mut bus = Readings { values: [
            (0x4e, Some(46)), (0x4f, Some(120)),
            (0x4e, Some(47)), (0x4f, Some(0)),
        ].into() };
        assert_eq!(tach(&mut bus, 0), Tach::Rotating(2644));
        assert_eq!(tach(&mut bus, 0), Tach::Rotating(2614));
        assert!(bus.values.is_empty());
    }

    #[test]
    fn nexus_fan_safety_requires_fresh_rotation_on_at_least_one_channel() {
        for (values, expected) in [
            (vec![(0x4e, Some(46)), (0x4f, Some(120))], true),
            (vec![(0x4e, Some(255)), (0x4f, Some(248)),
                  (0x3e, Some(46)), (0x3f, Some(120))], true),
            (vec![(0x4e, Some(255)), (0x4f, Some(248)),
                  (0x3e, Some(255)), (0x3f, Some(248))], false),
            (vec![(0x4e, None), (0x3e, None)], false),
            (vec![(0x4e, Some(46)), (0x4f, None),
                  (0x3e, Some(0)), (0x3f, Some(0))], false),
        ] {
            let mut bus = Readings { values: values.into() };
            assert_eq!(any_rotating(&mut bus), expected);
            assert!(bus.values.is_empty());
        }
    }

    #[test]
    fn startup_wait_accepts_late_rotation_but_not_absent_tach() {
        use std::cell::Cell;
        let elapsed = Cell::new(0u32);
        assert!(wait_for_startup_tach(|| elapsed.get() >= 3500,
            |ms| elapsed.set(elapsed.get() + ms)));
        assert_eq!(elapsed.get(), 3500);
        elapsed.set(0);
        assert!(!wait_for_startup_tach(|| false,
            |ms| elapsed.set(elapsed.get() + ms)));
        assert_eq!(elapsed.get(), 5000);
    }

    #[test]
    fn nexus_pwm_readback_distinguishes_accepted_and_failed_commands() {
        struct Pwm { written: bool, actual: Option<u8> }
        impl RegBus for Pwm {
            fn write(&mut self, addr: u8, reg: u8, value: u8) -> bool {
                assert_eq!((addr, reg, value), (ADDR, 0x40, 204));
                self.written
            }
            fn read(&mut self, addr: u8, reg: u8) -> Option<u8> {
                assert_eq!((addr, reg), (ADDR, 0x40));
                self.actual
            }
        }
        for (written, actual, expected) in [(true, Some(204), true),
            (true, Some(38), false), (true, None, false), (false, Some(204), false)] {
            assert_eq!(set_speed_observed(&mut Pwm { written, actual }, 0, 0.8), expected);
        }
    }

    #[test]
    fn rpm_and_duty() {
        // raw 1487: 2644 RPM
        assert_eq!(rpm((1487 >> 5) as u8, ((1487 & 0x1f) << 3) as u8), 2644);
        // raw 0: no division, 0 RPM
        assert_eq!(rpm(0, 0x07), 0);
        assert_eq!(rpm(0xff, 0xf8), 0);
        assert_eq!(duty(1.0), 255);
        assert_eq!(duty(2.0), 255);
        assert_eq!(duty(0.5), 128);
        assert_eq!(duty(-0.01), 0);
        assert_eq!(duty(f32::NAN), 0);
    }
}
