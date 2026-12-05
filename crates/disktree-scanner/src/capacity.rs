//! Per-process budget for macOS important-usage capacity queries.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const INTERVAL: Duration = Duration::from_mins(1);
type Uuid = [u8; 16];

#[derive(Clone, Copy)]
pub struct Sample {
    raw: u64,
    purgeable: u64,
}

impl Sample {
    pub fn from_report(
        before: u64,
        after: u64,
        total: u64,
        report: u64,
    ) -> Option<Self> {
        // A restricted process can get zero even on a nonempty disk. A gain
        // during the query, however, can legitimately put raw above report.
        (report >= before.min(after) && report <= total && after <= total)
            .then_some(Self {
                raw: after,
                // Writes during the query can already be reflected in
                // `after` while Foundation still includes those free blocks.
                purgeable: report.saturating_sub(before.max(after)),
            })
    }

    const fn observe(&mut self, raw: u64) -> u64 {
        // A free block may have just been purged. Spend that part of the
        // estimate once, including when a later write consumes the block.
        self.purgeable =
            self.purgeable.saturating_sub(raw.saturating_sub(self.raw));
        self.raw = raw;
        raw.saturating_add(self.purgeable)
    }
}

struct Entry {
    last_query: Instant,
    in_flight: bool,
    invalidated: bool,
    sample: Option<Sample>,
}

pub struct Sampler(Mutex<BTreeMap<Uuid, Entry>>);

impl Sampler {
    pub const fn new() -> Self {
        Self(Mutex::new(BTreeMap::new()))
    }

    pub fn read(
        &self,
        uuid: Uuid,
        raw: u64,
        refresh: bool,
        clock: impl Fn() -> Instant,
        probe: impl FnOnce() -> Option<Sample>,
    ) -> Option<u64> {
        {
            let mut entries = self.0.lock().ok()?;
            let now = clock();
            if let Some(entry) = entries.get_mut(&uuid) {
                let available =
                    entry.sample.as_mut().map(|sample| sample.observe(raw));
                if entry.in_flight
                    || now.duration_since(entry.last_query) < INTERVAL
                {
                    return available;
                }
            }
            if !refresh {
                return None;
            }
            // Forget idle volumes after their budget expires. Readers of
            // this UUID can still see its last estimate during the XPC call.
            entries.retain(|id, e| {
                *id == uuid
                    || e.in_flight
                    || now.duration_since(e.last_query) < INTERVAL
            });
            let entry = entries.entry(uuid).or_insert(Entry {
                last_query: now,
                in_flight: false,
                invalidated: false,
                sample: None,
            });
            entry.last_query = now;
            entry.in_flight = true;
            entry.invalidated = false;
            drop(entries);
        }

        let result = probe();
        let mut entries = self.0.lock().ok()?;
        let entry = entries.get_mut(&uuid)?;
        entry.in_flight = false;
        entry.last_query = clock();
        // Invalidation clears the estimate but preserves the reservation.
        // No second query may start while the first is in flight.
        if entry.invalidated {
            return None;
        }
        entry.sample = result;
        drop(entries);
        result.map(|sample| sample.raw + sample.purgeable)
    }

    pub fn invalidate(&self, uuid: Uuid) {
        if let Ok(mut entries) = self.0.lock()
            && let Some(entry) = entries.get_mut(&uuid)
        {
            entry.sample = None;
            entry.invalidated = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    // Each action changes a mounted disk, advances the clock and reads the
    // meter. UUIDs alternate at the same modeled mount point.
    #[derive(Clone, Copy, Debug)]
    enum Event {
        Write(u64),
        Free(u64),
        Purge(u64),
        Remove,
        Poll,
    }

    #[derive(Clone, Copy)]
    struct Disk {
        raw: u64,
        purgeable: u64,
        // Last visible estimate, advanced by changes to the modeled disk.
        estimate: Option<u64>,
        last_call: Option<u64>,
    }

    const TOTAL: u64 = 1000;

    proptest! {
        #![proptest_config(ProptestConfig {
            failure_persistence: None,
            ..ProptestConfig::default()
        })]
        #[test]
        fn polls_follow_disk_changes_and_a_separate_budget_per_uuid(
            actions in prop::collection::vec((
                0..2_usize,
                prop_oneof![
                    (0..300_u64).prop_map(Event::Write),
                    (0..300_u64).prop_map(Event::Free),
                    (0..300_u64).prop_map(Event::Purge),
                    Just(Event::Remove),
                    Just(Event::Poll),
                ],
                prop_oneof![Just(0), Just(1), Just(59), Just(60)],
                any::<bool>(), any::<bool>(),
            ), 1..80),
        ) {
            let start = Instant::now();
            let mut seconds = 0;
            let cache = Sampler::new();
            let mut disks = [Disk { raw: 100, purgeable: 200, estimate: None, last_call: None }; 2];
            for (mount, event, wait, refresh, supported) in actions {
                seconds += wait;
                let clock = || start + Duration::from_secs(seconds);
                let id = [u8::try_from(mount + 1).unwrap(); 16];
                let disk = &mut disks[mount];
                match event {
                    Event::Write(bytes) => {
                        let written = bytes.min(disk.raw);
                        disk.raw -= written;
                        disk.estimate = disk.estimate.map(|n| n - written);
                    }
                    Event::Free(bytes) => disk.raw += bytes.min(TOTAL - disk.purgeable - disk.raw),
                    Event::Purge(bytes) => {
                        let purged = bytes.min(disk.purgeable);
                        disk.purgeable -= purged;
                        disk.raw += purged;
                    }
                    Event::Remove => {
                        cache.invalidate(id);
                        disk.estimate = None;
                    }
                    Event::Poll => {}
                }
                disk.estimate = disk.estimate.map(|n| n.max(disk.raw));
                let eligible = disk.last_call.is_none_or(|t| seconds - t >= 60);
                let mut calls = 0;
                let observed = cache.read(id, disk.raw, refresh, clock, || {
                    calls += 1;
                    supported.then(|| Sample::from_report(
                        disk.raw, disk.raw, TOTAL, disk.raw + disk.purgeable
                    ).unwrap())
                });
                if refresh && eligible {
                    disk.last_call = Some(seconds);
                    disk.estimate = supported.then_some(disk.raw + disk.purgeable);
                } else if eligible {
                    disk.estimate = None;
                }
                prop_assert_eq!(calls, usize::from(refresh && eligible));
                prop_assert_eq!(observed, disk.estimate);
                if let Some(n) = observed {
                    prop_assert!((disk.raw..=disk.raw + disk.purgeable).contains(&n));
                }
            }
        }

        #[test]
        fn writes_and_frees_during_a_probe_use_its_completion_reading(
            before in 0..=TOTAL, after in 0..=TOTAL, report in 0..=TOTAL+1,
        ) {
            let cache = Sampler::new();
            let now = Instant::now();
            let result = cache.read([1; 16], before, true, || now, || {
                assert_eq!(cache.read([1; 16], after, true, || now, || panic!("duplicate query")), None);
                Sample::from_report(before, after, TOTAL, report)
            });
            let valid = report <= TOTAL && (report >= before || report >= after);
            // Account for writes that may have landed after Foundation
            // sampled the volume. Raw blocks remain available either way.
            let lower_bound = after.max(report.saturating_sub(before.saturating_sub(after)));
            prop_assert_eq!(result, valid.then_some(lower_bound));
        }
    }

    #[test]
    fn concurrent_write_on_disk_without_purgeable_data() {
        let sample = Sample::from_report(100, 20, 200, 100).unwrap();
        assert_eq!(sample.raw + sample.purgeable, 20);
    }

    #[test]
    fn a_purge_then_a_write_cannot_spend_the_purged_bytes_again() {
        let cache = Sampler::new();
        let now = Instant::now();
        let read = |raw| {
            cache.read(
                [1; 16],
                raw,
                true,
                || now,
                || Sample::from_report(10, 10, 100, 30),
            )
        };
        assert_eq!(read(10), Some(30));
        assert_eq!(read(25), Some(30));
        assert_eq!(read(10), Some(15));
    }

    #[test]
    fn removal_during_refresh_discards_the_reply_and_keeps_its_budget() {
        let cache = Sampler::new();
        let start = Instant::now();
        let id = [1; 16];
        let sample = || Sample::from_report(10, 10, 100, 30);
        assert_eq!(cache.read(id, 10, true, || start, sample), Some(30));
        let next = start + INTERVAL;
        let read = |id, seconds| {
            cache.read(
                id,
                9,
                true,
                || next + Duration::from_secs(seconds),
                || panic!("duplicate query"),
            )
        };
        assert_eq!(
            cache.read(
                id,
                9,
                true,
                || next,
                || {
                    assert_eq!(read(id, 0), Some(29));
                    cache.invalidate(id);
                    assert_eq!(read(id, 0), None);
                    // A different filesystem mounted at the same path has its own budget.
                    assert_eq!(
                        cache.read(
                            [2; 16],
                            3,
                            true,
                            || next,
                            || Sample::from_report(3, 3, 50, 40)
                        ),
                        Some(40)
                    );
                    sample()
                }
            ),
            None
        );
        assert_eq!(read(id, 59), None);
        assert_eq!(
            cache.read(
                id,
                20,
                true,
                || next + INTERVAL,
                || Sample::from_report(20, 20, 100, 25)
            ),
            Some(25)
        );
    }
}
