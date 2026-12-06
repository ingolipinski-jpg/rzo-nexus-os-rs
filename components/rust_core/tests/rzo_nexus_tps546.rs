//! AP5.5a: exercise the actual shared TPS546 driver through its normal API.
use rust_core::drivers::tps546::{cmd, ulinear16_to_float, Bus, Config, Tps546};

#[derive(Clone, Debug, PartialEq, Eq)]
enum Write {
    Byte(u8, u8),
    Word(u8, u16),
    Block(u8, Vec<u8>),
    Command(u8),
}

struct Fake {
    regs: [u16; 256],
    id: [u8; 6],
    writes: Vec<Write>,
    calls: usize,
    fail_at: Option<usize>,
    ignore_operation: bool,
    ignore_voltage: bool,
}

impl Fake {
    fn new() -> Self {
        let mut regs = [0; 256];
        regs[cmd::VOUT_MODE as usize] = 0x17; // linear exponent -9
        regs[cmd::OPERATION as usize] = 0x80;
        // Pin-detected two-phase master; INTERLEAVE is read-only.
        regs[cmd::STACK_CONFIG as usize] = 0x0001;
        regs[cmd::INTERLEAVE as usize] = 0x0020;
        Self {
            regs,
            id: [0x54, 0x49, 0x54, 0x6d, 0x24, 0x41],
            writes: Vec::new(),
            calls: 0,
            fail_at: None,
            ignore_operation: false,
            ignore_voltage: false,
        }
    }
    fn access(&mut self, addr: u8) -> bool {
        assert_eq!(addr, 0x24);
        self.calls += 1;
        self.fail_at != Some(self.calls)
    }
    fn enabled(&self) -> bool {
        self.regs[cmd::OPERATION as usize] == 0x80
    }
    fn attempted_enable(&self) -> bool {
        self.writes.contains(&Write::Byte(cmd::OPERATION, 0x80))
    }
}

impl Bus for Fake {
    fn read_byte(&mut self, a: u8, c: u8) -> Option<u8> {
        self.access(a).then_some(self.regs[c as usize] as u8)
    }
    fn read_word(&mut self, a: u8, c: u8) -> Option<u16> {
        self.access(a).then_some(self.regs[c as usize])
    }
    fn write_byte(&mut self, a: u8, c: u8, v: u8) -> bool {
        self.writes.push(Write::Byte(c, v));
        if !self.access(a) { return false; }
        if !(c == cmd::OPERATION && self.ignore_operation) {
            self.regs[c as usize] = v as u16;
        }
        true
    }
    fn write_word(&mut self, a: u8, c: u8, v: u16) -> bool {
        self.writes.push(Write::Word(c, v));
        if !self.access(a) { return false; }
        if c == cmd::INTERLEAVE { return false; }
        if !(c == cmd::VOUT_COMMAND && self.ignore_voltage) {
            self.regs[c as usize] = v;
        }
        true
    }
    fn write_command(&mut self, a: u8, c: u8) -> bool {
        self.writes.push(Write::Command(c));
        self.access(a)
    }
    fn read_block(&mut self, a: u8, c: u8, out: &mut [u8]) -> bool {
        if !self.access(a) { return false; }
        assert_eq!(c, cmd::IC_DEVICE_ID);
        out.copy_from_slice(&self.id);
        true
    }
    fn write_block(&mut self, a: u8, c: u8, data: &[u8]) -> bool {
        self.writes.push(Write::Block(c, data.to_vec()));
        self.access(a)
    }
}

fn initialized() -> (Tps546, Fake) {
    let d = Tps546::nexus();
    let mut b = Fake::new();
    assert_eq!(d.init(&mut b), 0);
    assert!(!b.enabled());
    (d, b)
}

#[test]
fn stock_config_uses_total_rail() {
    let c = Config::nexus();
    assert_eq!((c.vout_min, c.vout_command, c.vout_max), (1.8, 2.35, 2.6));
    assert_eq!((c.vin_on, c.vin_off, c.scale_loop), (10.5, 10.0, 0.25));
    assert_eq!((c.iout_oc_warn_limit, c.iout_oc_fault_limit), (90.0, 100.0));
}

#[test]
fn init_writes_stock_order_except_read_only_interleave_without_enabling_or_clearing_faults() {
    let (_, b) = initialized();
    let regs: Vec<_> = b.writes.iter().map(|w| match w {
        Write::Byte(c, _) | Write::Word(c, _) | Write::Block(c, _) | Write::Command(c) => *c,
    }).collect();
    assert_eq!(regs, [0x01, 0x02, 0xec, 0xe4, 0xb1, 0x04, 0x33,
        0x58, 0x35, 0x36, 0x55, 0x56, 0x29, 0x21, 0x24, 0x2b,
        0x40, 0x42, 0x25, 0x26, 0x43, 0x44, 0x4a, 0x46, 0x47,
        0x51, 0x4f, 0x50, 0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0xee]);
    assert!(!b.writes.iter().any(|w| matches!(w, Write::Word(0x37, _))));
    assert_eq!(b.regs[cmd::INTERLEAVE as usize], 0x0020);
    assert!(b.writes.contains(&Write::Block(0xb1, vec![0x12, 0x38, 0x82, 0x11, 0x06])));
    assert_eq!(b.regs[0xee], 0xffff);
    assert!(!b.attempted_enable());
}

#[test]
fn ordinary_enable_voltage_change_off_and_restart() {
    let (d, mut b) = initialized();
    for volts in [2.35, 2.30, 2.40] {
        assert!(d.set_vout(&mut b, volts));
        assert!(b.enabled());
        assert!((ulinear16_to_float(b.regs[0x21], 0x17) - volts).abs() < 0.002);
    }
    assert!(d.disable_vout(&mut b));
    assert!(!b.enabled());
    assert!(d.set_vout(&mut b, 2.35));
    assert!(b.enabled());
    assert_eq!(d.init(&mut b), 0);
    assert!(!b.enabled());
    assert!(d.set_vout(&mut b, 2.35));
}

#[test]
fn total_rail_telemetry_not_divided_by_two() {
    let (d, mut b) = initialized();
    b.regs[cmd::READ_VOUT as usize] = 1200;
    assert_eq!(d.vout(&mut b), 1200.0 / 512.0);
    assert_eq!(d.vout(&mut b), d.vout_total(&mut b));
}

#[test]
fn unknown_id_never_receives_configuration() {
    let d = Tps546::nexus();
    let mut b = Fake::new();
    b.id[5] = 0xff;
    assert_ne!(d.init(&mut b), 0);
    assert!(!d.set_vout(&mut b, 2.35));
    assert!(!d.disable_vout(&mut b));
    assert!(b.writes.is_empty());
}

#[test]
fn failed_off_readback_aborts_init() {
    let d = Tps546::nexus();
    let mut b = Fake::new();
    b.ignore_operation = true;
    assert_ne!(d.init(&mut b), 0);
    assert_eq!(b.writes, [Write::Byte(cmd::OPERATION, 0)]);
}

#[test]
fn invalid_voltage_encoding_never_enables_output() {
    for mode in [0x40, 0x10, 0x0f] {
        let d = Tps546::nexus();
        let mut b = Fake::new();
        b.regs[cmd::VOUT_MODE as usize] = mode;
        assert_ne!(d.init(&mut b), 0);
        assert!(!b.enabled());
        assert!(!b.attempted_enable());
    }
}

#[test]
fn all_init_io_failures_abort_and_recovery_is_possible() {
    let (_, good) = initialized();
    for fail_at in 1..=good.calls {
        let d = Tps546::nexus();
        let mut b = Fake::new();
        b.fail_at = Some(fail_at);
        assert_ne!(d.init(&mut b), 0, "call {fail_at}");
        assert!(!d.set_vout(&mut b, 2.35));
        assert!(!b.attempted_enable());
        b.fail_at = None;
        assert_eq!(d.init(&mut b), 0);
        assert!(d.set_vout(&mut b, 2.35));
    }
}

#[test]
fn invalid_voltage_does_not_write() {
    let (d, mut b) = initialized();
    b.writes.clear();
    for volts in [1.35, 1.79, 2.61, -1.0, f32::NAN, f32::INFINITY] {
        assert!(!d.set_vout(&mut b, volts));
    }
    assert!(b.writes.is_empty());
}

#[test]
fn failed_voltage_readback_requests_off_and_reinit_recovers() {
    let (d, mut b) = initialized();
    b.ignore_voltage = true;
    b.writes.clear();
    assert!(!d.set_vout(&mut b, 2.40));
    assert!(!b.attempted_enable());
    assert!(!b.enabled());
    b.ignore_voltage = false;
    assert_eq!(d.init(&mut b), 0);
    assert!(d.set_vout(&mut b, 2.40));
}

#[test]
fn off_works_before_init_for_recognized_regulator() {
    let d = Tps546::nexus();
    let mut b = Fake::new();
    assert!(d.disable_vout(&mut b));
    assert_eq!(b.writes, [Write::Byte(cmd::OPERATION, 0)]);
    assert!(!b.enabled());
}

#[test]
fn enable_io_failures_request_off_and_allow_normal_recovery() {
    let (d, mut good) = initialized();
    let before = good.calls;
    assert!(d.set_vout(&mut good, 2.35));
    for offset in 1..=good.calls - before {
        let (d, mut b) = initialized();
        b.fail_at = Some(b.calls + offset);
        assert!(!d.set_vout(&mut b, 2.35));
        assert!(!b.enabled());
        assert_eq!(b.writes.last(), Some(&Write::Byte(cmd::OPERATION, 0)));
        b.fail_at = None;
        assert_eq!(d.init(&mut b), 0);
        assert!(d.set_vout(&mut b, 2.35));
    }
}

#[test]
fn nexus_vout_mode_absolute_and_relative_encode_same_intent() {
    for mode in [0x17, 0x97] {
        let d = Tps546::nexus();
        let mut b = Fake::new();
        b.regs[cmd::VOUT_MODE as usize] = mode;
        assert_eq!(d.init(&mut b), 0);
        let target = 1203.0f32 / 512.0;
        assert_eq!(b.regs[0x21], 1203);
        for (reg, ratio) in [(0x40,1.25f32),(0x42,1.1),(0x25,1.1),
                            (0x26,0.9),(0x43,0.9),(0x44,0.75)] {
            let expected = if mode & 0x80 != 0 { ratio } else { target * ratio };
            assert_eq!(b.regs[reg], (expected * 512.0) as u16);
        }
        assert!(!b.writes.iter().any(|w| matches!(w, Write::Byte(0x20, _))));
        assert!(!b.enabled());
        assert!(d.set_vout(&mut b, 2.35));
        b.regs[cmd::READ_VOUT as usize] = 1200;
        assert_eq!(d.vout(&mut b), 2.34375);
    }
}

#[test]
fn nexus_rejects_all_unsupported_linear_modes_before_configuration() {
    for mode in 0u8..=255 {
        if mode & 0x60 == 0 && (20..=28).contains(&(mode & 31)) { continue; }
        let d = Tps546::nexus();
        let mut b = Fake::new();
        b.regs[cmd::VOUT_MODE as usize] = mode as u16;
        assert_ne!(d.init(&mut b), 0, "mode {mode:02x}");
        assert_eq!(b.writes, [Write::Byte(cmd::OPERATION, 0)]);
        assert!(!b.enabled());
    }
}

#[test]
fn nexus_config_rejects_ignored_voltage_target_before_limit_writes() {
    let d = Tps546::nexus();
    let mut b = Fake::new();
    b.ignore_voltage = true;
    assert_ne!(d.init(&mut b), 0);
    assert!(!b.writes.iter().any(|w| matches!(w, Write::Word(0x40, _))));
    assert!(!b.enabled());
}

// Regression for the physical AP12.4 trace: the regulator is in REL=1
// and rejects INTERLEAVE writes, but the normal initialization must succeed.
#[test]
fn nexus_ap124_relative_mode_with_read_only_interleave_starts() {
    for interleave in [0x0020, 0x0f20] {
        let d = Tps546::nexus();
        let mut b = Fake::new();
        b.regs[cmd::VOUT_MODE as usize] = 0x97;
        b.regs[cmd::INTERLEAVE as usize] = interleave;
        assert_eq!(d.init(&mut b), 0);
        assert!(!b.enabled());
        assert_eq!(b.regs[cmd::INTERLEAVE as usize], interleave);
        assert!(!b.writes.iter().any(|w| matches!(w, Write::Word(0x37, _))));
        assert!(d.set_vout(&mut b, 2.35));
        assert!(b.enabled());
    }
}

#[test]
fn nexus_wrong_interleave_does_not_enable_output() {
    for interleave in [0x0010, 0x0021, 0x0030, 0xffff] {
        let d = Tps546::nexus();
        let mut b = Fake::new();
        b.regs[cmd::INTERLEAVE as usize] = interleave;
        assert_ne!(d.init(&mut b), 0);
        assert!(!d.set_vout(&mut b, 2.35));
        assert!(!b.enabled());
        assert!(!b.attempted_enable());
        assert!(!b.writes.iter().any(|w| matches!(w, Write::Word(0x37, _))));
    }
}
