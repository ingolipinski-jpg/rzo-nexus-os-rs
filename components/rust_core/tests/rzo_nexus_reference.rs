//! AP5.4.1: test the actual source module, not a duplicate implementation.
use rust_core::board::nexus_reference::*;

#[test]
fn reference_matches_ap4() {
    assert_eq!(STOCK.asics, 2);
    assert_eq!(STOCK.job_interval_ms, 500);
    assert_eq!(STOCK.factory_frequency_mhz, 800);
    assert_eq!(STOCK.factory_rail_mv, 2350);
    assert_eq!(STOCK.i2c_pins, [44, 43]);
    assert_eq!(STOCK.i2c_hz, 100_000);
    assert_eq!(STOCK.uart_pins, [17, 18]);
    assert_eq!(STOCK.uart_port, 1);
    assert_eq!(STOCK.uart_baud, 115_200);
    assert_eq!(STOCK.uart_buffer_bytes, 2048);
    assert_eq!(STOCK.ethernet_pins, [11, 13, 12, 10, 2]);
    assert_eq!(STOCK.ethernet_spi_hz, 2_000_000);
    assert_eq!(STOCK.gpio_candidates, [21, 1]);
    assert_eq!((STOCK.rgb_gpio, STOCK.rgb_count), (4, 6));
}

#[test]
fn historical_scan_does_not_identify_regulator() {
    assert!(!R113_ACKS.contains(&EXPECTED_PMBUS));
    assert!(R113_ACKS.contains(&UNKNOWN_ACK));
    // No IC_DEVICE_ID block from 0x64 is present in the R113 boot log.
    assert_eq!(classify_id(None), IdObservation::NoResponse);
}

#[test]
fn valid_id_fixtures() {
    for id in KNOWN_IDS {
        let mut raw = [0u8; 7];
        raw[0] = 6;
        raw[1..].copy_from_slice(&id);
        assert_eq!(classify_id(Some(&raw)), IdObservation::KnownId);
    }
}

#[test]
fn wrong_count_or_truncated_payload_is_not_an_id() {
    let mut raw = [0u8; 7];
    raw[0] = 5;
    raw[1..].copy_from_slice(&KNOWN_IDS[0]);
    assert_eq!(classify_id(Some(&raw)), IdObservation::InvalidLength);
    raw[0] = 6;
    assert_eq!(classify_id(Some(&raw[..6])), IdObservation::InvalidLength);
    assert_eq!(classify_id(Some(&[])), IdObservation::InvalidLength);
}

#[test]
fn unrecognized_payload_is_not_a_known_id() {
    assert_eq!(
        classify_id(Some(&[6, 0x54, 0x49, 0x54, 0x6d, 0x24, 0xff])),
        IdObservation::UnknownId
    );
}

#[test]
fn legacy_rail_value_is_not_a_per_domain_voltage() {
    assert_eq!(historical_effective_rail_mv(1350), 2350);
    assert_eq!(historical_effective_rail_mv(2350), 2350);
    assert_eq!(historical_effective_rail_mv(1200), 1200);
    // Passing this conversion is not evidence that a voltage is electrically safe.
}

#[test]
fn historical_regulator_profile_matches_ap4() {
    let r = STOCK_REGULATOR;
    assert_eq!((r.vin_on_v, r.vin_off_v, r.vin_uv_warn_v, r.vin_ov_fault_v), (10.5, 10.0, 10.5, 14.0));
    assert_eq!((r.scale_loop, r.vout_min_v, r.vout_max_v, r.vout_command_v), (0.25, 1.8, 2.6, 2.35));
    assert_eq!((r.iout_warn_a, r.iout_fault_a), (90.0, 100.0));
    assert_eq!((r.on_off_config, r.phase, r.sync_config), (0x18, 0xff, 0xd0));
    assert_eq!((r.stack_config, r.interleave), (0x0001, 0x0020));
    assert_eq!(r.compensation, [0x12, 0x38, 0x82, 0x11, 0x06]);
    assert_eq!((r.switching_khz, r.ot_warn_c, r.ot_fault_c), (650, 105, 145));
}

#[test]
fn peripheral_reference_matches_ap4() {
    assert_eq!(FAN_ADDRESS, 0x2e);
    assert_eq!(TEMP_ADDRESSES, [0x48, 0x49]);
    assert_eq!(FAN_CHANNELS, 2);
    assert_eq!(UART_CANDIDATE_MAX_BAUD, 1_000_000);
}

#[test]
fn known_id_at_unexpected_address_does_not_identify_expected_regulator() {
    let raw = [6, 0x54, 0x49, 0x54, 0x6d, 0x24, 0x41];
    assert_eq!(classify_probe(UNKNOWN_ACK, Some(&raw)), ProbeObservation::UnexpectedAddress);
    assert_eq!(classify_probe(EXPECTED_PMBUS, Some(&raw)), ProbeObservation::ExpectedAddress(IdObservation::KnownId));
    assert_eq!(classify_probe(EXPECTED_PMBUS, None), ProbeObservation::ExpectedAddress(IdObservation::NoResponse));
}

#[test]
fn ap76a_lcd_routes_match_original_gpio_matrix() {
    assert_eq!(LCD_DATA_PINS, [39, 40, 41, 42, 45, 46, 47, 48]);
    assert_eq!((LCD_CS_PIN, LCD_DC_PIN, LCD_WR_PIN), (6, 7, 8));
    assert_eq!(LCD_CONTROL_CANDIDATES, [5, 9, 15, 38]);
    assert_eq!(LCD_OBSERVED_WR_HZ, 6_666_667);
}
