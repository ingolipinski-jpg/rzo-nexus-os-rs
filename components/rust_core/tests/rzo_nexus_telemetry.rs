use rust_core::board::nexus_telemetry::{allowed, sample, ReadBus, Status};
use std::collections::BTreeMap;

type Key = (u8,u8,usize);
#[derive(Default)]
struct Mock {
    calls: Vec<Key>,
    // override one occurrence (1-based), or all occurrences (0)
    overrides: BTreeMap<(Key,usize),Result<u16,i32>>,
}
impl Mock {
    fn set(&mut self, key: Key, nth: usize, value: Result<u16,i32>) {
        self.overrides.insert((key,nth),value);
    }
}
impl ReadBus for Mock {
    fn read_register(&mut self, addr:u8, reg:u8, out:&mut [u8]) -> Result<(),i32> {
        let key = (addr,reg,out.len());
        assert!(allowed(addr,reg,out.len()),"unexpected read: {key:?}");
        self.calls.push(key);
        let nth = self.calls.iter().filter(|&&k| k==key).count();
        let default = match key {
            (0x48,0,2) => 0x3e00, // 62 C
            (0x49,0,2) => 0xff00, // -1 C
            (0x2e,0x32|0x42,1) => 0x2b,
            (0x2e,0x3e|0x4e,1) => 0x20,
            (0x2e,0x3f|0x4f,1) => 0x18,
            (0x24,0x20,1) => 0x17, // exponent -9
            (0x24,0x88,2) => 0xf018, // exponent -2, mantissa 24 = 6 V
            (0x24,0x8c,2) => 0x0046,
            (0x24,0x8d,2) => 0x0041,
            (0x24,0x21|0x8b,2) => 0x04b0, // 1200 / 512 V
            _ => 0,
        };
        let raw = self.overrides.get(&(key,nth)).or_else(||self.overrides.get(&(key,0)))
            .copied().unwrap_or(Ok(default))?;
        if out.len()==1 { out[0]=raw as u8; }
        else if addr==0x48 || addr==0x49 { out.copy_from_slice(&raw.to_be_bytes()); }
        else { out.copy_from_slice(&raw.to_le_bytes()); }
        Ok(())
    }
}
#[test]
fn healthy_transport_preserves_values_and_counts() {
    let mut m=Mock::default(); let r=sample(&mut m);
    assert_eq!(r.read_attempts,36); assert_eq!(m.calls.len(),36);
    assert!(r.all_transport_reads_ok()); assert_eq!(r.read_errors,0);
    assert_eq!(r.telemetry.temp[0].value,Some(62.0));
    assert_eq!(r.telemetry.temp[1].value,Some(-1.0));
    assert_eq!(r.telemetry.fan_count[0].value,Some(1027.0));
    assert_eq!(r.telemetry.vin.value,Some(6.0));
    assert_eq!(r.telemetry.iout.value,Some(70.0));
    assert_eq!(r.telemetry.vr_temp.value,Some(65.0));
    assert_eq!(r.telemetry.vout.value,Some(2.34375));
    assert_eq!(r.power.measured.value,Some(2.34375));
    assert!(r.power.stable_context);
}
#[test]
fn missing_regulator_never_becomes_zero_measurement() {
    let mut m=Mock::default();
    for reg in [0x00,0x20,0x01,0x02,0x7a,0x7b,0x7c,0x7d,0x7e] { m.set((0x24,reg,1),0,Err(-1)); }
    for reg in [0x21,0x79,0x88,0x8b,0x8c,0x8d] { m.set((0x24,reg,2),0,Err(-1)); }
    let r=sample(&mut m);
    assert_eq!(r.read_errors,24); assert!(!r.all_transport_reads_ok());
    assert_eq!(r.telemetry.vout.status,Status::IoError(-1));
    assert_eq!(r.telemetry.vout.value,None); assert!(!r.power.stable_context);
    assert_eq!(r.telemetry.temp[0].value,Some(62.0));
}
#[test]
fn invalid_temperature_encoding_preserves_raw() {
    let mut m=Mock::default(); m.set((0x48,0,2),0,Ok(0x3e01));
    let r=sample(&mut m); assert!(r.all_transport_reads_ok());
    assert_eq!(r.telemetry.temp[0].status,Status::InvalidEncoding);
    assert_eq!(r.telemetry.temp[0].raw,Some(0x3e01)); assert_eq!(r.telemetry.temp[0].value,None);
}
#[test]
fn tach_no_signal_is_not_zero_rpm() {
    let mut m=Mock::default(); m.set((0x2e,0x3e,1),0,Ok(255)); m.set((0x2e,0x3f,1),0,Ok(248));
    let r=sample(&mut m); assert_eq!(r.telemetry.fan_count[0].status,Status::NoTach);
    assert_eq!(r.telemetry.fan_count[0].raw,Some(8191)); assert_eq!(r.telemetry.fan_count[0].value,None);
}
#[test]
fn tach_zero_is_invalid() {
    let mut m=Mock::default(); m.set((0x2e,0x3e,1),0,Ok(0)); m.set((0x2e,0x3f,1),0,Ok(0));
    assert_eq!(sample(&mut m).telemetry.fan_count[0].status,Status::InvalidEncoding);
}
#[test]
fn tach_high_byte_change_rejects_sample() {
    let mut m=Mock::default(); m.set((0x2e,0x3e,1),2,Ok(0x21));
    assert_eq!(sample(&mut m).telemetry.fan_count[0].status,Status::Unstable);
}
#[test]
fn fan_config_change_rejects_sample() {
    let mut m=Mock::default(); m.set((0x2e,0x32,1),2,Ok(0x2c));
    assert_eq!(sample(&mut m).telemetry.fan_count[0].status,Status::Unstable);
}
#[test]
fn page_change_invalidates_regulator_measurements() {
    let mut m=Mock::default(); m.set((0x24,0,1),2,Ok(1));
    let s=sample(&mut m).telemetry; assert!(!s.stable_page);
    for x in [s.vin,s.iout,s.vr_temp,s.vout] { assert_eq!(x.status,Status::Unstable); assert_eq!(x.value,None); }
}
#[test]
fn non_linear_vout_mode_rejected() {
    let mut m=Mock::default(); m.set((0x24,0x20,1),0,Ok(0x37));
    let r=sample(&mut m); assert_eq!(r.telemetry.vout.status,Status::UnsupportedMode);
    assert_eq!(r.power.command.status,Status::UnsupportedMode);
}
#[test]
fn operation_change_invalidates_power_context() {
    let mut m=Mock::default(); m.set((0x24,0x01,1),2,Ok(0x80));
    let r=sample(&mut m); assert!(!r.power.stable_context);
    assert_eq!(r.power.measured.status,Status::Unstable); assert_eq!(r.power.command.value,None);
}
#[test]
fn allowlist_blocks_unknown_device_and_wrong_lengths() {
    assert!(!allowed(0x64,0x00,1)); assert!(!allowed(0x24,0xad,7));
    assert!(!allowed(0x24,0x21,1)); assert!(!allowed(0x48,0,1));
    assert!(!allowed(0x2e,0x30,1)); assert!(!allowed(0x24,0x03,1));
}

#[test]
fn relative_mode_keeps_absolute_voltage_telemetry() {
    let mut m=Mock::default(); m.set((0x24,0x20,1),0,Ok(0x97));
    let r=sample(&mut m);
    assert_eq!(r.telemetry.vout.value,Some(2.34375));
    assert_eq!(r.power.command.value,Some(2.34375));
    assert_eq!(r.power.measured.value,Some(2.34375));
}
