//! `GET /api/v2/system` and `GET /api/v2/identify` (port of
//! `v2/handler_v2_system.cpp` and `v2/handler_v2_identify.cpp`).

use core::ffi::c_int;
use std::ffi::CString;

use crate::config::sdkconfig as k;
use crate::http::json::Obj;
use crate::http::reply::{cfg_flag, cfg_str, send_doc, set_json};
use crate::http::sources::{CAP_INTERNAL, CAP_SPIRAM};
use crate::idf::httpd::Request;
use crate::idf::EspErr;
use crate::util::ajson::Json;

/// `v2_system_t`: the values of `GET /api/v2/system`.
#[derive(Clone, Debug, Default)]
pub struct V2System {
    pub device_model: Option<CString>,
    pub asic_model: Option<CString>,
    pub version: Option<CString>,
    pub uptime_seconds: i64,
    pub mining_state: crate::mining::pause::State,
    pub last_reset_reason: Option<CString>,
    pub hostname: Option<CString>,
    pub ssid: Option<CString>,
    pub mac_addr: Option<CString>,
    pub ip_addr: Option<CString>,
    pub wifi_status: Option<CString>,
    pub wifi_rssi: c_int,
    pub free_heap: u64,
    pub free_heap_int: u64,
}

/// `GET /api/v2/system`
pub fn v2_system(s: &V2System) -> Json {
    let mut d = Obj::new();
    d.cstr("deviceModel", s.device_model.as_deref())
        .cstr("asicModel", s.asic_model.as_deref())
        .cstr("version", s.version.as_deref())
        .int("uptimeSeconds", s.uptime_seconds)
        .cstr("miningState", Some(s.mining_state.name()))
        .cstr("lastResetReason", s.last_reset_reason.as_deref());
    let mut net = Obj::new();
    net.cstr("hostname", s.hostname.as_deref())
        .cstr("ssid", s.ssid.as_deref())
        .cstr("macAddr", s.mac_addr.as_deref())
        .cstr("ipAddr", s.ip_addr.as_deref())
        .cstr("wifiStatus", s.wifi_status.as_deref())
        .int("wifiRSSI", s.wifi_rssi as i64);
    d.obj("network", net);
    let mut mem = Obj::new();
    mem.uint("freeHeap", s.free_heap)
        .uint("freeHeapInt", s.free_heap_int);
    d.obj("memory", mem);
    d.into()
}

/// `v2_identify_t`: the values of `GET /api/v2/identify`.
#[derive(Clone, Debug, Default)]
pub struct V2Identify {
    pub device_model: Option<CString>,
    pub default_theme: Option<CString>,
    pub otp: bool,
    pub ap_active: bool,
    pub core_dump_download: bool,
    pub can_enabled: bool,
}

/// `GET /api/v2/identify`
pub fn v2_identify(s: &V2Identify) -> Json {
    let mut d = Obj::new();
    d.cstr("deviceModel", s.device_model.as_deref())
        .cstr("defaultTheme", s.default_theme.as_deref())
        .bool("otp", s.otp)
        .bool("apActive", s.ap_active)
        .bool("coreDumpDownload", s.core_dump_download);
    let mut can = Obj::new();
    can.bool("enabled", s.can_enabled);
    d.obj("can", can);
    d.into()
}

fn board_info() -> crate::board::api::Info {
    crate::board::api::info()
}

pub(crate) fn identify(req: &mut Request) -> EspErr {
    set_json(req);
    let b = board_info();
    let v = V2Identify {
        device_model: Some(b.device_model.into()),
        default_theme: Some(b.default_theme.into()),
        otp: cfg_flag(b"otp_enabled", 0),
        ap_active: crate::net::netmgr::ap_active(),
        core_dump_download: k::ESP_COREDUMP_ENABLE_TO_FLASH,
        can_enabled: cfg_flag(b"can_enabled", 0),
    };
    send_doc(req, v2_identify(&v))
}

/// Only the Nexus has this additional inventory. Sensor observations come
/// from existing board/driver reads, not from this HTTP request. The result
/// has no effect on boot, power control, or mining authorization.
#[derive(Debug)]
struct NexusInventory {
    flash_bytes: Option<u32>,
    psram_bytes: Option<usize>,
    expected_asics: i32,
    detected_asics: i32,
    asic_initialized: bool,
    tps546_id_confirmed: Option<bool>,
    tps546_id_sample_age_ms: Option<i64>,
    temperatures: [Option<f32>; 2],
    tach: [crate::drivers::emc2302::Tach; 2],
    ethernet_detected: bool,
    ethernet_link: bool,
    ethernet_ip: bool,
    wifi_ip: bool,
}

fn nexus_inventory_json(s: &NexusInventory) -> Obj {
    use crate::drivers::emc2302::Tach;
    use crate::http::json::{float, int};
    let mut d = Obj::new();
    d.cstr("processor", Some(c"ESP32-S3")) // target, not a chip-ID probe
        .set("flashBytes", s.flash_bytes.map_or(Json::Null, |v| int(v as i64)))
        .set("psramBytes", s.psram_bytes.map_or(Json::Null, |v| int(v as i64)))
        .int("expectedAsics", s.expected_asics as i64)
        .int("detectedAsics", s.detected_asics as i64)
        .bool("asicInitialized", s.asic_initialized)
        .set("tps546IdConfirmed", s.tps546_id_confirmed.map_or(Json::Null, Json::Bool))
        .set("tps546IdSampleAgeMs", s.tps546_id_sample_age_ms.map_or(Json::Null, int));
    d.arr("temperatures", s.temperatures.iter().map(|t| t.map_or(Json::Null, float)).collect());
    d.arr("fans", s.tach.iter().map(|tach| {
        let mut f = Obj::new();
        let (state, rpm) = match *tach {
            Tach::Rotating(n) => (c"rotating", int(n as i64)),
            Tach::NoPulses => (c"no_tach_pulses", int(0)),
            Tach::Invalid => (c"invalid_reading", Json::Null),
            Tach::IoError => (c"unreadable", Json::Null),
        };
        f.cstr("status", Some(state)).set("rpm", rpm);
        f.into()
    }).collect());
    d.bool("ethernetDetected", s.ethernet_detected)
        .bool("ethernetLink", s.ethernet_link)
        .bool("ethernetHasIp", s.ethernet_ip)
        .bool("wifiHasIp", s.wifi_ip);
    d
}

#[cfg(target_os = "espidf")]
fn nexus_inventory() -> Option<NexusInventory> {
    use crate::board::nexus_inventory_cache as cache;
    use crate::idf::{raw, ESP_OK};
    crate::board::get()?;
    let b = board_info();
    let sample = cache::snapshot();
    let ethernet_detected = cache::ethernet_detected();
    let mut flash = 0u32;
    // SAFETY: null selects the IDF default flash chip; flash is writable.
    let flash_bytes = (unsafe { raw::esp_flash_get_size(core::ptr::null_mut(), &mut flash) } == ESP_OK && flash != 0).then_some(flash);
    // SAFETY: ordinary IDF size query, no pointer arguments.
    let psram = unsafe { raw::esp_psram_get_size() };
    Some(NexusInventory {
        flash_bytes, psram_bytes: (psram != 0).then_some(psram),
        expected_asics: b.asic_count, detected_asics: b.chips_detected,
        asic_initialized: b.initialized,
        tps546_id_confirmed: sample.regulator_id,
        tps546_id_sample_age_ms: sample.regulator_id_age_ms,
        temperatures: sample.temperatures, tach: sample.tach, ethernet_detected,
        ethernet_link: crate::drivers::w5500::link_up(),
        ethernet_ip: crate::drivers::w5500::has_ip(),
        wifi_ip: crate::net::netmgr::api::netmgr_wifi_has_ip(),
    })
}

#[cfg(not(target_os = "espidf"))]
fn nexus_inventory() -> Option<NexusInventory> { None }

pub(crate) fn system(req: &mut Request) -> EspErr {
    set_json(req);
    let b = board_info();
    let hostname = cfg_str(b"hostname", k::LWIP_LOCAL_HOSTNAME);
    let ssid = cfg_str(b"wifissid", k::ESP_WIFI_SSID);
    let version = std::ffi::CString::new(crate::net::mdns::fw_version()).unwrap_or_default();
    let ip = crate::system::ip();
    let wifi_status = crate::system::wifi_status();
    let v = V2System {
        device_model: Some(b.device_model.into()),
        asic_model: Some(b.asic_model.into()),
        version: Some(version),
        uptime_seconds: (crate::util::cutil::now_us() - crate::system::start_us()) / 1_000_000,
        mining_state: crate::mining::pause::state(),
        last_reset_reason: Some(crate::system::reset_reason().into()),
        hostname: Some(hostname),
        ssid: Some(ssid),
        mac_addr: Some(crate::net::network::mac_addr().into()),
        ip_addr: Some(ip),
        wifi_status: Some(wifi_status),
        wifi_rssi: crate::net::network::wifi_rssi(),
        free_heap: crate::idf::task::free_heap(CAP_SPIRAM) as u64,
        free_heap_int: crate::idf::task::free_heap(CAP_INTERNAL) as u64,
    };
    let mut doc = v2_system(&v);
    if b.device_model.to_bytes() == b"NexusS1_2" {
        if let (Json::Obj(fields), Some(h)) = (&mut doc, nexus_inventory()) {
            fields.push((b"hardware".to_vec(), nexus_inventory_json(&h).into()));
        }
    }
    send_doc(req, doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drivers::emc2302::Tach;

    #[test]
    fn hardware_json_preserves_unknown_and_valid_zero() {
        let s = NexusInventory {
            flash_bytes: Some(16 * 1024 * 1024), psram_bytes: None,
            expected_asics: 2, detected_asics: 0, asic_initialized: false,
            tps546_id_confirmed: Some(false), tps546_id_sample_age_ms: Some(20), temperatures: [Some(0.0), None],
            tach: [Tach::NoPulses, Tach::IoError], ethernet_detected: true,
            ethernet_link: false, ethernet_ip: false, wifi_ip: true,
        };
        let j: Json = nexus_inventory_json(&s).into();
        let text = String::from_utf8(j.serialize()).unwrap();
        assert!(text.contains("\"psramBytes\":null"));
        assert!(text.contains("\"tps546IdConfirmed\":false"));
        assert!(text.contains("\"tps546IdSampleAgeMs\":20"));
        assert!(text.contains("\"temperatures\":[0,null]"));
        assert!(text.contains("\"status\":\"no_tach_pulses\",\"rpm\":0"));
        assert!(text.contains("\"status\":\"unreadable\",\"rpm\":null"));
    }
}
