//! NexusS1_2 hardware evidence: AP4 historical records and AP7.6a USB-JTAG.
//! No hardware I/O, no approved operating limits, no runtime board selection.
//! Never use these reference values as an authorization to energize hardware.

#[derive(Debug, PartialEq, Eq)]
pub struct Reference {
    pub asics: u8,
    pub job_interval_ms: u16,
    pub factory_frequency_mhz: u16,
    pub factory_rail_mv: u16,
    pub i2c_pins: [u8; 2], // SDA, SCL
    pub i2c_hz: u32,
    pub uart_pins: [u8; 2], // TX, RX
    pub uart_port: u8,
    pub uart_baud: u32,
    pub uart_buffer_bytes: u16,
    pub ethernet_pins: [u8; 5], // MOSI, MISO, SCLK, CS, INT
    pub ethernet_spi_hz: u32,
    pub gpio_candidates: [u8; 2], // LDO, ASIC RESET; not commissioned
    pub rgb_gpio: u8,
    pub rgb_count: u8,
}

pub const STOCK: Reference = Reference {
    asics: 2,
    job_interval_ms: 500,
    factory_frequency_mhz: 800,
    factory_rail_mv: 2350,
    i2c_pins: [44, 43],
    i2c_hz: 100_000,
    uart_pins: [17, 18],
    uart_port: 1,
    uart_baud: 115_200,
    uart_buffer_bytes: 2048,
    ethernet_pins: [11, 13, 12, 10, 2],
    ethernet_spi_hz: 2_000_000,
    gpio_candidates: [21, 1],
    rgb_gpio: 4,
    rgb_count: 6,
};

// AP7.6a, original nexus.v1.0.4.4, API verified before JTAG halt.
// This is an early USB-only snapshot, not an electrical schematic.
pub const LCD_DATA_PINS: [i32; 8] = [39, 40, 41, 42, 45, 46, 47, 48];
pub const LCD_CS_PIN: i32 = 6;
pub const LCD_DC_PIN: i32 = 7;
pub const LCD_WR_PIN: i32 = 8;
// The GPIO outputs 5, 9, 15, 38 were enabled and high in the snapshot.
// Their individual LCD roles are still candidates, not proven net names.
pub const LCD_CONTROL_CANDIDATES: [i32; 4] = [5, 9, 15, 38];
// Source PLL160M / 2 / 12 at the captured instant; not a measured clock.
pub const LCD_OBSERVED_WR_HZ: u32 = 6_666_667;
// Both GPIO 1 and 21 had a high output latch but GPIO output enable clear.
// Keep the AP4 LDO/reset candidates separate from verified peripheral routes.

pub const EXPECTED_PMBUS: u8 = 0x24;
pub const UNKNOWN_ACK: u8 = 0x64;
pub const R113_ACKS: [u8; 4] = [0x2e, 0x48, 0x49, UNKNOWN_ACK];
pub const KNOWN_IDS: [[u8; 6]; 3] = [
    [0x54, 0x49, 0x54, 0x6b, 0x24, 0x41],
    [0x54, 0x49, 0x54, 0x6d, 0x24, 0x41],
    [0x54, 0x49, 0x54, 0x6d, 0x24, 0x62],
];

#[derive(Debug, PartialEq, Eq)]
pub enum IdObservation {
    NoResponse,
    InvalidLength,
    UnknownId,
    KnownId,
}

// Offline fixture: input includes the SMBus count byte, unlike the
// existing Rust smbus_read_block() output. Known ID is not qualification.
pub fn classify_id(raw: Option<&[u8]>) -> IdObservation {
    let Some(raw) = raw else {
        return IdObservation::NoResponse;
    };
    if raw.len() != 7 || raw[0] != 6 {
        return IdObservation::InvalidLength;
    }
    if KNOWN_IDS.iter().any(|id| &id[..] == &raw[1..]) {
        IdObservation::KnownId
    } else {
        IdObservation::UnknownId
    }
}

// Historical configuration compatibility only; NOT an approved setpoint.
// AP4 reference explicitly maps the observed legacy value, not all low values.
pub fn historical_effective_rail_mv(stored_mv: u16) -> u16 {
    if stored_mv == 1350 {
        STOCK.factory_rail_mv
    } else {
        stored_mv
    }
}

// AP4-r114 records these as historical configuration, not qualified limits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HistoricalRegulator {
    pub vin_on_v: f32,
    pub vin_off_v: f32,
    pub vin_uv_warn_v: f32,
    pub vin_ov_fault_v: f32,
    pub scale_loop: f32,
    pub vout_min_v: f32,
    pub vout_max_v: f32,
    pub vout_command_v: f32,
    pub iout_warn_a: f32,
    pub iout_fault_a: f32,
    pub on_off_config: u8,
    pub phase: u8,
    pub sync_config: u8,
    pub stack_config: u16,
    pub interleave: u16,
    pub compensation: [u8; 5],
    pub switching_khz: u16,
    pub ot_warn_c: u16,
    pub ot_fault_c: u16,
}

pub const STOCK_REGULATOR: HistoricalRegulator = HistoricalRegulator {
    vin_on_v: 10.5, vin_off_v: 10.0, vin_uv_warn_v: 10.5,
    vin_ov_fault_v: 14.0, scale_loop: 0.25,
    vout_min_v: 1.8, vout_max_v: 2.6, vout_command_v: 2.35,
    iout_warn_a: 90.0, iout_fault_a: 100.0,
    on_off_config: 0x18, phase: 0xff, sync_config: 0xd0,
    stack_config: 0x0001, interleave: 0x0020,
    compensation: [0x12, 0x38, 0x82, 0x11, 0x06],
    switching_khz: 650, ot_warn_c: 105, ot_fault_c: 145,
};

pub const FAN_ADDRESS: u8 = 0x2e;
pub const TEMP_ADDRESSES: [u8; 2] = [0x48, 0x49];
pub const FAN_CHANNELS: u8 = 2;
pub const UART_CANDIDATE_MAX_BAUD: u32 = 1_000_000;

#[derive(Debug, PartialEq, Eq)]
pub enum ProbeObservation {
    UnexpectedAddress,
    ExpectedAddress(IdObservation),
}

/// Classify a captured observation; performs no transaction.
/// Even a matching device ID is NOT hardware qualification.
pub fn classify_probe(addr: u8, raw: Option<&[u8]>) -> ProbeObservation {
    if addr != EXPECTED_PMBUS {
        return ProbeObservation::UnexpectedAddress;
    }
    ProbeObservation::ExpectedAddress(classify_id(raw))
}
