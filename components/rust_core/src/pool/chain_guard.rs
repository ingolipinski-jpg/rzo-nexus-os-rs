//! Which jobs of a pool belong to the chain it mostly mines. Some pools mix
//! in jobs of other chains (Braiins' hashrate market sends Qbit or Bitcoin
//! Cash jobs now and then); a share on such a job can beat that chain's low
//! network difficulty and looked like a found Bitcoin block.
//!
//! The block height in a job's coinbase (BIP 34) only rises on one chain,
//! by one per block. The median of the heights of the pool's last
//! [`WINDOW`] jobs is the height of the chain it mostly mines; a job far
//! from it belongs to another chain. Every job counts into the median, so
//! a few foreign jobs do not move it, and a pool that switches chains for
//! good moves it after half a window. The window starts empty on every
//! connection.

use std::collections::VecDeque;

/// Jobs whose heights make up the median.
pub const WINDOW: usize = 32;
/// Until this many jobs were seen, every job fits.
const WARMUP: usize = 8;
/// A job fits from this many blocks below the median (a reorg)…
const BELOW: u32 = 3;
/// …to this many above it (new blocks within the window).
const ABOVE: u32 = 6;

#[derive(Default)]
pub struct ChainGuard {
    heights: VecDeque<u32>,
    /// the last jobs: (job ID, height, fits)
    jobs: VecDeque<(Vec<u8>, u32, bool)>,
}

impl ChainGuard {
    /// A new connection: start over.
    pub fn reset(&mut self) {
        self.heights.clear();
        self.jobs.clear();
    }

    /// The median of the window, once warmed up.
    pub fn median(&self) -> Option<u32> {
        if self.heights.len() < WARMUP {
            return None;
        }
        let mut h: Vec<u32> = self.heights.iter().copied().collect();
        h.sort_unstable();
        Some(h[h.len() / 2])
    }

    /// A new job at `height`: whether it belongs to the pool's chain. The
    /// verdict is kept for the job's shares.
    pub fn on_job(&mut self, job_id: &[u8], height: u32) -> bool {
        let fits = self.median().map_or(true, |m| {
            height.saturating_add(BELOW) >= m && height <= m.saturating_add(ABOVE)
        });
        self.heights.push_back(height);
        if self.heights.len() > WINDOW {
            self.heights.pop_front();
        }
        self.jobs.push_back((job_id.to_vec(), height, fits));
        if self.jobs.len() > WINDOW {
            self.jobs.pop_front();
        }
        fits
    }

    /// Whether the pool's latest job is another chain's.
    pub fn current_foreign(&self) -> bool {
        self.jobs.back().is_some_and(|&(_, _, fits)| !fits)
    }

    /// The height of `job_id` if it is another chain's; None for a job of
    /// the pool's chain or one not seen (no coinbase decoded).
    pub fn foreign(&self, job_id: &[u8]) -> Option<u32> {
        self.jobs
            .iter()
            .rev()
            .find(|(id, _, _)| id == job_id)
            .and_then(|&(_, h, fits)| (!fits).then_some(h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u32) -> Vec<u8> {
        n.to_string().into_bytes()
    }

    #[test]
    fn learns_the_chain_and_spots_foreign_jobs() {
        let mut g = ChainGuard::default();
        // warming up: everything fits, even a foreign first job
        assert!(g.on_job(&id(0), 930_000));
        for n in 1..10 {
            assert!(g.on_job(&id(n), 978_600));
        }
        assert_eq!(g.median(), Some(978_600));
        // new blocks and a reorg fit, other chains do not
        assert!(g.on_job(&id(10), 978_601));
        assert!(g.on_job(&id(11), 978_606));
        assert!(g.on_job(&id(12), 978_597));
        assert!(!g.on_job(&id(13), 930_123));
        assert!(!g.on_job(&id(14), 12_345));
        assert!(!g.on_job(&id(15), 978_607));
        // the latest job decides whether the pool mines another chain now
        assert!(g.current_foreign());
        assert!(g.on_job(&id(16), 978_602));
        assert!(!g.current_foreign());
        // the verdict stays with the job for its shares
        assert_eq!(g.foreign(&id(13)), Some(930_123));
        assert_eq!(g.foreign(&id(11)), None);
        assert_eq!(g.foreign(b"unknown"), None);
    }

    #[test]
    fn a_few_foreign_jobs_do_not_move_it_a_switch_does() {
        let mut g = ChainGuard::default();
        for n in 0..WINDOW as u32 {
            g.on_job(&id(n), 978_600);
        }
        // one foreign job in every eight: the median stays
        for n in 0..64u32 {
            let foreign = n % 8 == 0;
            let fits = g.on_job(&id(100 + n), if foreign { 930_000 } else { 978_600 });
            assert_eq!(fits, !foreign, "job {n}");
        }
        // the pool mines another chain for good: after half a window it is
        // the pool's chain
        let mut switched = None;
        for n in 0..WINDOW as u32 {
            if g.on_job(&id(200 + n), 930_000) && switched.is_none() {
                switched = Some(n);
            }
        }
        assert!(
            switched.is_some_and(|n| n <= WINDOW as u32 / 2 + 4),
            "{switched:?}"
        );
    }

    #[test]
    fn heights_at_the_top_of_the_range_do_not_overflow() {
        let mut g = ChainGuard::default();
        for n in 0..10 {
            g.on_job(&id(n), u32::MAX - 1);
        }
        assert!(g.on_job(&id(10), u32::MAX));
        assert!(!g.on_job(&id(11), 5));
    }

    #[test]
    fn a_new_connection_starts_over() {
        let mut g = ChainGuard::default();
        for n in 0..20 {
            g.on_job(&id(n), 978_600);
        }
        g.reset();
        assert_eq!(g.median(), None);
        assert!(g.on_job(&id(0), 930_000));
        assert_eq!(g.foreign(&id(0)), None);
    }
}
