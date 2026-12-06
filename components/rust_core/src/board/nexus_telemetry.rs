//! AP4-r114 Nexus telemetry, port of rzo_nexus_telemetry.cpp and the
//! read allowlist in rzo_nexus_preflight.cpp. No ESP-IDF binding, actuator,
//! regulator initialization, bus scanning, or permission to energize a rail.
//! A caller must own the bus exclusively and qualify the physical hardware.
use super::nexus_reference::{EXPECTED_PMBUS, FAN_ADDRESS, TEMP_ADDRESSES};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    NotRead,
    Ok,
    IoError(i32),
    InvalidEncoding,
    UnsupportedMode,
    NoTach,
    Unstable,
    Denied,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sample {
    pub status: Status,
    pub value: Option<f32>,
    pub raw: Option<u16>,
}
impl Sample {
    fn error(status: Status, raw: Option<u16>) -> Self {
        Self { status, value: None, raw }
    }
    fn ok(value: f32, raw: u16) -> Self {
        Self { status: Status::Ok, value: Some(value), raw: Some(raw) }
    }
}
impl Default for Sample {
    fn default() -> Self { Self::error(Status::NotRead, None) }
}

/// Register-pointer transaction followed by a read. No register-value write.
/// Implementations must fill the entire buffer or return an error.
pub trait ReadBus {
    fn read_register(&mut self, address: u8, register: u8, out: &mut [u8]) -> Result<(), i32>;
}

/// AP4 basic telemetry allowlist (not the reference-audit extension).
pub fn allowed(address: u8, register: u8, len: usize) -> bool {
    if TEMP_ADDRESSES.contains(&address) {
        register == 0 && len == 2
    } else if address == FAN_ADDRESS {
        len == 1 && matches!(register, 0x32 | 0x42 | 0x3e | 0x3f | 0x4e | 0x4f)
    } else if address == EXPECTED_PMBUS {
        match len {
            1 => matches!(register, 0x00 | 0x20 | 0x01 | 0x02 | 0x7a..=0x7e),
            2 => matches!(register, 0x21 | 0x79 | 0x88 | 0x8b | 0x8c | 0x8d),
            _ => false,
        }
    } else { false }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub temp: [Sample; 2],
    pub fan_count: [Sample; 2],
    pub fan_config: [Sample; 2],
    pub fan_config_after: [Sample; 2],
    pub vin: Sample,
    pub vout: Sample,
    pub iout: Sample,
    pub vr_temp: Sample,
    pub vout_mode: Sample,
    pub vout_mode_after: Sample,
    pub page_before: Sample,
    pub page_after: Sample,
    pub stable_page: bool,
    pub stable_vout_mode: bool,
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PowerSnapshot {
    pub page_before: Sample,
    pub page_after: Sample,
    pub mode_before: Sample,
    pub mode_after: Sample,
    pub operation_before: Sample,
    pub operation_after: Sample,
    pub on_off_config: Sample,
    pub command: Sample,
    pub measured: Sample,
    pub status_before: Sample,
    pub status_after: Sample,
    pub status_vout: Sample,
    pub status_iout: Sample,
    pub status_input: Sample,
    pub status_temp: Sample,
    pub status_cml: Sample,
    pub stable_context: bool,
}
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Report {
    pub sampled: bool,
    pub read_attempts: u32,
    pub read_errors: u32,
    pub telemetry: Snapshot,
    pub power: PowerSnapshot,
}
impl Report {
    /// Transport success only, not a health verdict or physical rail-off proof.
    pub fn all_transport_reads_ok(&self) -> bool {
        self.sampled && self.read_attempts > 0 && self.read_errors == 0
    }
}

struct Reader<'a, B> { bus: &'a mut B, attempts: u32, errors: u32 }
impl<B: ReadBus> Reader<'_, B> {
    fn raw(&mut self, addr: u8, reg: u8, n: usize, be: bool) -> Sample {
        if !allowed(addr, reg, n) { return Sample::error(Status::Denied, None); }
        let mut bytes = [0u8; 2];
        self.attempts += 1;
        if let Err(code) = self.bus.read_register(addr, reg, &mut bytes[..n]) {
            self.errors += 1;
            return Sample::error(Status::IoError(code), None);
        }
        let raw = if n == 1 { bytes[0] as u16 } else if be {
            u16::from_be_bytes(bytes)
        } else { u16::from_le_bytes(bytes) };
        Sample::ok(raw as f32, raw)
    }
    fn vr(&mut self, reg: u8, n: usize) -> Sample { self.raw(EXPECTED_PMBUS, reg, n, false) }
    fn temp(&mut self, addr: u8) -> Sample {
        let s = self.raw(addr, 0, 2, true);
        let Some(raw) = s.raw else { return s; };
        if raw & 15 != 0 { return Sample::error(Status::InvalidEncoding, Some(raw)); }
        Sample::ok(sign_extend(raw >> 4, 12) as f32 * 0.0625, raw)
    }
    fn tach(&mut self, base: u8) -> Sample {
        let h = self.raw(FAN_ADDRESS, base+0x0e, 1, false);
        let Some(hi) = h.raw else { return h; };
        let l = self.raw(FAN_ADDRESS, base+0x0f, 1, false);
        let Some(lo) = l.raw else { return l; };
        let h2 = self.raw(FAN_ADDRESS, base+0x0e, 1, false);
        let Some(hi2) = h2.raw else { return h2; };
        let count = (hi << 5) | (lo >> 3);
        if hi != hi2 { return Sample::error(Status::Unstable, Some(count)); }
        if count == 8191 { return Sample::error(Status::NoTach, Some(count)); }
        if count == 0 { return Sample::error(Status::InvalidEncoding, Some(count)); }
        // Raw tach counts, not RPM (fan configuration must be reviewed).
        Sample::ok(count as f32, count)
    }
    fn snapshot(&mut self) -> Snapshot {
        let mut s = Snapshot::default();
        for (i, addr) in TEMP_ADDRESSES.iter().copied().enumerate() {
            s.temp[i] = self.temp(addr);
        }
        for i in 0..2 {
            let base = 0x30 + 0x10 * i as u8;
            s.fan_config[i] = self.raw(FAN_ADDRESS, base+2, 1, false);
            s.fan_count[i] = self.tach(base);
            s.fan_config_after[i] = self.raw(FAN_ADDRESS, base+2, 1, false);
            s.fan_count[i] = qualify(s.fan_count[i], s.fan_config[i], s.fan_config_after[i]);
        }
        s.page_before = self.vr(0x00, 1);
        s.vout_mode = self.vr(0x20, 1);
        s.vin = linear11(self.vr(0x88, 2));
        s.iout = linear11(self.vr(0x8c, 2));
        s.vr_temp = linear11(self.vr(0x8d, 2));
        s.vout = self.vr(0x8b, 2);
        s.vout_mode_after = self.vr(0x20, 1);
        s.page_after = self.vr(0x00, 1);
        s.stable_page = same(s.page_before, s.page_after);
        s.stable_vout_mode = same(s.vout_mode, s.vout_mode_after);
        for v in [&mut s.vin, &mut s.iout, &mut s.vr_temp, &mut s.vout] {
            *v = qualify(*v, s.page_before, s.page_after);
        }
        s.vout = linear16(qualify(s.vout, s.vout_mode, s.vout_mode_after), s.vout_mode);
        s
    }
    fn power(&mut self) -> PowerSnapshot {
        let mut p = PowerSnapshot {
            page_before: self.vr(0x00, 1), mode_before: self.vr(0x20, 1),
            operation_before: self.vr(0x01, 1), status_before: self.vr(0x79, 2),
            on_off_config: self.vr(0x02, 1), command: self.vr(0x21, 2),
            measured: self.vr(0x8b, 2), status_vout: self.vr(0x7a, 1),
            status_iout: self.vr(0x7b, 1), status_input: self.vr(0x7c, 1),
            status_temp: self.vr(0x7d, 1), status_cml: self.vr(0x7e, 1),
            status_after: self.vr(0x79, 2), operation_after: self.vr(0x01, 1),
            mode_after: self.vr(0x20, 1), page_after: self.vr(0x00, 1),
            stable_context: false,
        };
        p.stable_context = same(p.page_before,p.page_after) && same(p.mode_before,p.mode_after)
            && same(p.operation_before,p.operation_after) && same(p.status_before,p.status_after);
        let decode = |s: Sample| {
            let s = linear16(s,p.mode_before);
            if s.status == Status::Ok && !p.stable_context {
                Sample::error(Status::Unstable,s.raw)
            } else { s }
        };
        p.command = decode(p.command);
        p.measured = decode(p.measured);
        p
    }
}
fn sign_extend(value: u16, bits: u32) -> i32 {
    let v = value as i32;
    if v & (1 << (bits-1)) != 0 { v - (1 << bits) } else { v }
}
fn same(a: Sample, b: Sample) -> bool {
    a.status == Status::Ok && b.status == Status::Ok && a.raw.is_some() && a.raw == b.raw
}
fn qualify(s: Sample, before: Sample, after: Sample) -> Sample {
    if s.status != Status::Ok { return s; }
    if before.status != Status::Ok { return Sample::error(before.status,s.raw); }
    if after.status != Status::Ok { return Sample::error(after.status,s.raw); }
    if !same(before,after) { return Sample::error(Status::Unstable,s.raw); }
    s
}
fn linear11(s: Sample) -> Sample {
    if s.status != Status::Ok { return s; }
    let Some(raw) = s.raw else { return Sample::error(Status::InvalidEncoding,None); };
    Sample::ok(sign_extend(raw & 0x7ff,11) as f32 * 2f32.powi(sign_extend(raw >> 11,5)),raw)
}
fn linear16(s: Sample, mode: Sample) -> Sample {
    if s.status != Status::Ok { return s; }
    if mode.status != Status::Ok { return Sample::error(mode.status,s.raw); }
    let (Some(raw),Some(m)) = (s.raw,mode.raw) else { return Sample::error(Status::InvalidEncoding,s.raw); };
    if m > u8::MAX as u16 || !crate::drivers::tps546::nexus_linear_mode(m as u8) { return Sample::error(Status::UnsupportedMode,Some(raw)); }
    Sample::ok(raw as f32 * 2f32.powi(sign_extend(m & 31,5)),raw)
}

/// Measurement core for the board's existing bus owner.
/// Call only after identifying the hardware and initializing its bus.
/// Matching boundary reads are not an atomic sample or a health verdict.
pub fn sample<B: ReadBus>(bus: &mut B) -> Report {
    let mut r = Reader { bus, attempts: 0, errors: 0 };
    let telemetry = r.snapshot();
    let power = r.power();
    Report { sampled: true, read_attempts: r.attempts, read_errors: r.errors, telemetry, power }
}
