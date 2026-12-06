//! TMP1075 temperature sensors (port of `main/boards/drivers/TMP1075.cpp`):
//! the temperature register of the sensor at 0x48 + index, 0.0625 °C per
//! bit in the upper 12 bits; 0 on a bus error or an invalid reading.

use core::ffi::{c_int, CStr};

use crate::idf::{i2c, ESP_OK};
use crate::drivers::i2c::{Master, RegBus};
use crate::log::log;

const TAG: &CStr = c"TMP1075.c";
const ADDR: u8 = 0x48;
const TEMP_REG: u8 = 0x00;

/// The temperature of a raw register value; None if invalid.
pub fn celsius(raw: u16) -> Option<f32> {
    (raw <= 0x7ff0).then_some((raw >> 4) as f32 * 0.0625)
}

/// Signed 12-bit TMP1075 reading. Unlike the legacy API, a valid 0 C is
/// distinct from an I2C error, and negative temperatures are represented.
pub fn checked_celsius(raw: u16) -> Option<f32> {
    if raw & 0x0f != 0 { return None; }
    let t = (raw as i16 >> 4) as f32 * 0.0625;
    (-55.0..=125.0).contains(&t).then_some(t)
}

/// Read the fixed sensor address using a normal register-pointer transaction.
pub fn read_checked(bus: &mut impl RegBus, index: u8) -> Option<f32> {
    let addr = ADDR.checked_add(index)?;
    if addr > 0x4f { return None; }
    let mut raw = [0; 2];
    if !bus.read_into(addr, TEMP_REG, &mut raw) { return None; }
    checked_celsius(u16::from_be_bytes(raw))
}

pub fn read_temperature_checked(index: u8) -> Option<f32> {
    read_checked(&mut Master, index)
}

/// The temperature of sensor `index` (0x48 + index); 0 on a bus error or
/// an invalid reading.
pub fn read_temperature(index: c_int) -> f32 {
    let mut raw = 0u16;
    if i2c::read_word_be_acked(ADDR.wrapping_add(index as u8), TEMP_REG, &mut raw) != ESP_OK {
        log!(Info, TAG, "Failed to read temperature from TMP1075");
        return 0.0;
    }
    match celsius(raw) {
        Some(t) => t,
        None => {
            log!(Info, TAG, "Invalid TMP1075 reading: {raw:04x}");
            0.0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Reading(Option<[u8; 2]>);
    impl RegBus for Reading {
        fn read(&mut self, _: u8, _: u8) -> Option<u8> { panic!("word read expected") }
        fn write(&mut self, _: u8, _: u8, _: u8) -> bool { panic!("temperature must not write") }
        fn read_into(&mut self, addr: u8, reg: u8, data: &mut [u8]) -> bool {
            assert_eq!((addr, reg, data.len()), (0x49, TEMP_REG, 2));
            if let Some(raw) = self.0 { data.copy_from_slice(&raw); true } else { false }
        }
    }
    #[test]
    fn checked_sensor_read_distinguishes_bus_error() {
        assert_eq!(read_checked(&mut Reading(Some([0, 0])), 1), Some(0.0));
        assert_eq!(read_checked(&mut Reading(None), 1), None);
        assert_eq!(read_checked(&mut Reading(Some([0x19, 1])), 1), None);
        assert_eq!(read_checked(&mut Reading(None), 8), None);
    }

    #[test]
    fn checked_temperature_keeps_zero_and_negative() {
        assert_eq!(checked_celsius(0), Some(0.0));
        assert_eq!(checked_celsius(0xfff0), Some(-0.0625));
        assert_eq!(checked_celsius(0x1900), Some(25.0));
        assert_eq!(checked_celsius(0x1901), None);
        assert_eq!(checked_celsius(0x7ff0), None);
        assert_eq!(checked_celsius(0x8000), None);
    }

    #[test]
    fn conversion() {
        assert_eq!(celsius(0x1900), Some(25.0));
        assert_eq!(celsius(0x7ff0), Some(127.9375));
        assert_eq!(celsius(0x7ff1), None);
        assert_eq!(celsius(0xe700), None);
    }
}
