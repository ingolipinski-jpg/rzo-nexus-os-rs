//! Nexus fan illumination, compatible with the original argb_* configuration.
//! RGB is optional and never controls the mining or power state.

pub const MAX_LEDS: usize = 12;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub enabled: bool,
    pub effect: u16,
    pub red: u16,
    pub green: u16,
    pub blue: u16,
    pub brightness: u16,
    pub cycle: u16,
    pub led_count: u16,
}
impl Default for Settings {
    fn default() -> Self {
        Self { enabled: true, effect: 2, red: 0, green: 120, blue: 255,
            brightness: 80, cycle: 900, led_count: 6 }
    }
}
impl Settings {
    pub fn from_lookup(get: impl Fn(&[u8], u16) -> u16) -> Self {
        let d = Self::default();
        let bounded = |key: &[u8], default, min, max| {
            let v = get(key, default);
            if (min..=max).contains(&v) { v } else { default }
        };
        Self {
            enabled: bounded(b"argb_en", 1, 0, 1) != 0,
            effect: bounded(b"argb_fx", d.effect, 0, 3),
            red: bounded(b"argb_r", d.red, 0, 255),
            green: bounded(b"argb_g", d.green, 0, 255),
            blue: bounded(b"argb_b", d.blue, 0, 255),
            brightness: bounded(b"argb_bri", d.brightness, 0, 100),
            cycle: bounded(b"argb_cyc", d.cycle, 300, 8000),
            led_count: bounded(b"argb_n", d.led_count, 6, 12),
        }
    }
    pub fn load() -> Self { Self::from_lookup(crate::config::get_u16) }
}
fn wheel(phase: u32) -> [u8; 3] {
    let x = (phase % 256) as u8;
    match (phase % 1536) / 256 {
        0 => [255, x, 0], 1 => [255-x, 255, 0], 2 => [0, 255, x],
        3 => [0, 255-x, 255], 4 => [x, 0, 255], _ => [255, 0, 255-x],
    }
}
/// RGB bytes, including an explicit black tail when the LED count shrinks.
/// Invalid direct caller inputs are bounded; optional effects never affect mining.
pub fn render(s: Settings, ms: u64, celebration: bool) -> [[u8; 3]; MAX_LEDS] {
    let mut out = [[0; 3]; MAX_LEDS];
    if !s.enabled || s.brightness == 0 { return out; }
    let n = usize::from(s.led_count.clamp(6, MAX_LEDS as u16));
    let cycle = u32::from(s.cycle.clamp(300, 8000));
    let t = (ms % u64::from(cycle)) as u32;
    for (i, p) in out[..n].iter_mut().enumerate() {
        let mut c = [s.red.min(255) as u8, s.green.min(255) as u8, s.blue.min(255) as u8];
        let mut level = u32::from(s.brightness.min(100));
        if celebration {
            c = [255, 180, 0];
            if (ms / 180) % 2 != 0 { level = 0; }
        } else {
            match s.effect {
                1 => { let triangle = 200*t/cycle; level = level*triangle.min(200-triangle)/100; }
                2 => c = wheel(t*1536/cycle + i as u32*1536/n as u32),
                3 if i != (t*n as u32/cycle) as usize => level = 0,
                _ => {}
            }
        }
        *p = c.map(|v| ((u32::from(v)*level + 50)/100) as u8);
    }
    out
}

#[cfg(target_os = "espidf")]
mod runtime {
    use super::*;
    use core::ffi::{c_int, c_void};
    use crate::log::log;
    extern "C" {
        fn rzo_argb_init(gpio: c_int) -> c_int;
        fn rzo_argb_send(rgb: *const u8) -> c_int;
        fn rzo_argb_end_task();
    }
    unsafe extern "C" fn task(_: *mut c_void) {
        let gpio = crate::board::nexus_reference::STOCK.rgb_gpio as c_int;
        let status = unsafe { rzo_argb_init(gpio) };
        if status != 0 {
            log!(Error, c"RZO-ARGB", "RMT initialization failed: {status}; mining unchanged");
        } else {
            let mut last = None;
            let mut last_found = None;
            let mut celebrate_until = 0;
            loop {
                let now = (crate::util::cutil::now_us().max(0) as u64)/1000;
                let found = crate::pool::manager::get().map_or(0, |m| m.found_blocks());
                if last_found.is_some_and(|prev| found > prev) { celebrate_until = now + 5000; }
                last_found = Some(found);
                let mut s = Settings::load();
                if crate::power::mgmt::is_shutdown() { s.enabled = false; }
                let pixels = render(s, now, now < celebrate_until);
                if last != Some(pixels) {
                    let e = unsafe { rzo_argb_send(pixels.as_ptr().cast()) };
                    if e != 0 {
                        log!(Error, c"RZO-ARGB", "RMT transmission failed: {e}; mining unchanged");
                        break;
                    }
                    last = Some(pixels);
                }
                crate::idf::task::delay_ms(40);
            }
        }
        // FreeRTOS tasks cannot return. No mining state is changed on an LED error.
        unsafe { rzo_argb_end_task() };
    }
    pub fn start() {
        if crate::board::api::info().device_model.to_bytes() == b"NexusS1_2" {
            if !crate::idf::task::create_internal(task, c"rzo_argb", 4096, 1) {
                log!(Error, c"RZO-ARGB", "No LED task memory; mining unchanged");
            }
        }
    }
}
#[cfg(target_os = "espidf")]
pub use runtime::start;
#[cfg(not(target_os = "espidf"))]
pub fn start() {}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn defaults_and_invalid_legacy_values() {
        assert_eq!(Settings::from_lookup(|_, d| d), Settings::default());
        assert_eq!(Settings::from_lookup(|_, _| u16::MAX), Settings::default());
    }
    #[test]
    fn fixed_color_brightness_and_black_tail() {
        let s = Settings { effect: 0, red: 255, green: 120, blue: 10, brightness: 50, ..Settings::default() };
        let p = render(s, 0, false);
        assert_eq!(p[..6], [[128, 60, 5]; 6]);
        assert_eq!(p[6..], [[0; 3]; 6]);
        let wide = render(Settings { led_count: 12, ..s }, 0, false);
        assert_eq!(wide[11], [128,60,5]);
    }
    #[test]
    fn disabled_and_zero_brightness_clear_all_even_during_celebration() {
        assert_eq!(render(Settings { enabled: false, ..Settings::default() }, 0, true), [[0;3];MAX_LEDS]);
        assert_eq!(render(Settings { brightness: 0, ..Settings::default() }, 0, true), [[0;3];MAX_LEDS]);
    }
    #[test]
    fn breathing_rainbow_and_chase() {
        let s = Settings { effect: 1, brightness: 100, ..Settings::default() };
        assert_eq!(render(s, 0, false)[0], [0;3]);
        assert_eq!(render(s, 450, false)[0], [0,120,255]);
        let rainbow = render(Settings { effect: 2, ..s }, 0, false);
        assert_ne!(rainbow[0], rainbow[1]);
        let chase = render(Settings { effect: 3, ..s }, 450, false);
        assert_eq!(chase[3], [0,120,255]);
        assert_eq!(chase.iter().filter(|p| **p != [0;3]).count(), 1);
    }
    #[test]
    fn celebration_and_return_to_selected_effect() {
        let s = Settings { effect: 0, brightness: 100, ..Settings::default() };
        assert_eq!(render(s, 0, true)[0], [255,180,0]);
        assert_eq!(render(s, 180, true)[0], [0;3]);
        assert_eq!(render(s, 200, false)[0], [0,120,255]);
    }
}
