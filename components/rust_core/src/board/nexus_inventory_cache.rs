//! AP11.2: observation-only Nexus inventory cache. Never used for control,
//! startup qualification, fault detection, or deciding whether to mine.
//! No bus transactions or hardware locks are taken by readers of this cache.
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use crate::drivers::emc2302::Tach;
use crate::util::cutil::now_us;

// The ordinary power task samples every two seconds. An old reading is not
// proof of a currently working sensor or rotating fan.
const MAX_SAMPLE_AGE_US: i64 = 10_000_000;
type Sample<T> = Option<(T, i64)>;

#[derive(Clone, Copy, Default)]
struct Cache {
    temperatures: [Sample<f32>; 2],
    tach: [Sample<Tach>; 2],
    regulator_id: Sample<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Snapshot {
    pub temperatures: [Option<f32>; 2],
    pub tach: [Tach; 2],
    // Last actual probe, not a claim that the regulator is reachable now.
    pub regulator_id: Option<bool>,
    pub regulator_id_age_ms: Option<i64>,
}

fn age<T: Copy>(sample: Sample<T>, now: i64) -> Option<i64> {
    let (_, at) = sample?;
    now.checked_sub(at).filter(|v| *v >= 0)
}
fn fresh<T: Copy>(sample: Sample<T>, now: i64) -> Option<T> {
    (age(sample, now)? <= MAX_SAMPLE_AGE_US).then_some(sample?.0)
}
impl Cache {
    fn snapshot(self, now: i64) -> Snapshot {
        let id_age = age(self.regulator_id, now);
        Snapshot {
            temperatures: self.temperatures.map(|v| fresh(v, now).filter(|v| v.is_finite())),
            tach: self.tach.map(|v| fresh(v, now).unwrap_or(Tach::IoError)),
            regulator_id: id_age.and(self.regulator_id.map(|(v, _)| v)),
            regulator_id_age_ms: id_age.map(|v| v / 1000),
        }
    }
}

static CACHE: Mutex<Cache> = Mutex::new(Cache {
    temperatures: [None; 2], tach: [None; 2], regulator_id: None,
});
static ETHERNET_DETECTED: AtomicBool = AtomicBool::new(false);

pub(crate) fn record_temperature(index: usize, value: Option<f32>) {
    if let Ok(mut c) = CACHE.try_lock() {
        if let Some(slot) = c.temperatures.get_mut(index) {
            *slot = value.filter(|v| v.is_finite()).map(|v| (v, now_us()));
        }
    }
}
pub(crate) fn record_tach(index: usize, value: Tach) {
    if let Ok(mut c) = CACHE.try_lock() {
        if let Some(slot) = c.tach.get_mut(index) { *slot = Some((value, now_us())); }
    }
}
pub(crate) fn record_regulator_id(value: bool) {
    if let Ok(mut c) = CACHE.try_lock() { c.regulator_id = Some((value, now_us())); }
}
pub(crate) fn record_ethernet_detected(value: bool) {
    ETHERNET_DETECTED.store(value, Ordering::Release);
}
pub(crate) fn ethernet_detected() -> bool {
    ETHERNET_DETECTED.load(Ordering::Acquire)
}
pub(crate) fn snapshot() -> Snapshot {
    // Copy, then release the short-lived cache mutex before formatting JSON.
    // A concurrent writer never blocks an HTTP request (or vice versa).
    let sample = CACHE.try_lock().map(|c| *c).unwrap_or_default();
    sample.snapshot(now_us())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_and_stale_measurements_are_unknown() {
        let mut c = Cache::default();
        assert_eq!(c.snapshot(0).temperatures, [None; 2]);
        assert_eq!(c.snapshot(0).tach, [Tach::IoError; 2]);
        c.temperatures = [Some((0.0, 100)), Some((-5.0, 100))];
        c.tach = [Some((Tach::NoPulses, 100)), Some((Tach::Rotating(1234), 100))];
        assert_eq!(c.snapshot(100).temperatures, [Some(0.0), Some(-5.0)]);
        assert_eq!(c.snapshot(100).tach, [Tach::NoPulses, Tach::Rotating(1234)]);
        assert_eq!(c.snapshot(99).temperatures, [None; 2]);
        assert_eq!(c.snapshot(100 + MAX_SAMPLE_AGE_US).tach[1], Tach::Rotating(1234));
        let stale = c.snapshot(101 + MAX_SAMPLE_AGE_US);
        assert_eq!(stale.temperatures, [None; 2]);
        assert_eq!(stale.tach, [Tach::IoError; 2]);
    }
    #[test]
    fn failed_readings_and_last_probe_remain_distinct() {
        let mut c = Cache::default();
        c.temperatures = [Some((f32::NAN, 1)), None];
        c.tach = [Some((Tach::Invalid, 1)), Some((Tach::IoError, 1))];
        assert_eq!(c.snapshot(1).temperatures, [None; 2]);
        assert_eq!(c.snapshot(1).tach, [Tach::Invalid, Tach::IoError]);
        assert_eq!(c.snapshot(1).regulator_id, None);
        c.regulator_id = Some((false, 1));
        assert_eq!(c.snapshot(1001).regulator_id, Some(false));
        assert_eq!(c.snapshot(1001).regulator_id_age_ms, Some(1));
        c.regulator_id = Some((true, 1));
        assert_eq!(c.snapshot(20_000_001).regulator_id, Some(true));
        assert_eq!(c.snapshot(20_000_001).regulator_id_age_ms, Some(20_000));
        assert_eq!(c.snapshot(0).regulator_id, None);
    }
}
