//! Which tabs the Agent works in, for the card to mark their rows: a flash when the work begins, as
//! Tickloop flashes a row the Agent uses, then a steady mark until it ends. It never goes on
//! flashing, since a Tick cannot learn whether the user asked Tickloop for less motion.

use std::{collections::HashMap, time::Duration};

use tokio::time::Instant;

/// How long each phase of the flash lasts, as in Tickloop.
const FLASH_PHASE: Duration = Duration::from_millis(400);
/// Strong, soft, strong: the mark is steady after the third phase.
const FLASH_PHASES: u32 = 3;
/// How long a tab stays marked after its last call ended, so calls close together read as one.
const LINGER: Duration = Duration::from_millis(1200);

/// How a tab's row is marked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mark {
    Strong,
    Soft,
}

struct Work {
    since: Instant,
    running: usize,
    /// When the last of its calls ended.
    ended: Instant,
}

impl Work {
    /// When the mark goes; none while a call runs. A call that ends at once still gets its whole
    /// flash.
    fn until(&self) -> Option<Instant> {
        (self.running == 0)
            .then(|| (self.ended + LINGER).max(self.since + FLASH_PHASE * FLASH_PHASES))
    }

    fn is_over(&self, now: Instant) -> bool {
        self.until().is_some_and(|until| until <= now)
    }

    /// The phase of the flash at `now`; none once it is over.
    fn phase(&self, now: Instant) -> Option<u32> {
        (0..FLASH_PHASES).find(|phase| now < self.since + FLASH_PHASE * (phase + 1))
    }
}

/// The work in each tab, by the tab's id.
#[derive(Default)]
pub struct TabWork(HashMap<i64, Work>);

impl TabWork {
    /// A call in `tab` began at `now`.
    pub fn begin(&mut self, tab: i64, now: Instant) {
        self.0.retain(|_, work| !work.is_over(now));
        self.0
            .entry(tab)
            .or_insert(Work {
                since: now,
                running: 0,
                ended: now,
            })
            .running += 1;
    }

    /// A call in `tab` ended at `now`.
    pub fn end(&mut self, tab: i64, now: Instant) {
        if let Some(work) = self.0.get_mut(&tab) {
            work.running = work.running.saturating_sub(1);
            work.ended = now;
        }
    }

    /// The work stopped, or waits for the user: nothing is marked any more.
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// How `tab` is marked at `now`.
    pub fn mark(&self, tab: i64, now: Instant) -> Option<Mark> {
        let work = self.0.get(&tab).filter(|work| !work.is_over(now))?;
        Some(match work.phase(now) {
            Some(phase) if phase % 2 == 0 => Mark::Strong,
            _ => Mark::Soft,
        })
    }

    /// When a mark next changes after `now`.
    pub fn next_change(&self, now: Instant) -> Option<Instant> {
        self.0
            .values()
            .flat_map(|work| {
                let phase_ends = work
                    .phase(now)
                    .map(|phase| work.since + FLASH_PHASE * (phase + 1));
                [phase_ends, work.until()]
            })
            .flatten()
            .filter(|&at| at > now)
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(milliseconds: u64) -> Duration {
        Duration::from_millis(milliseconds)
    }

    #[test]
    fn a_tab_flashes_in_three_phases_then_stays_marked_while_its_call_runs() {
        let mut work = TabWork::default();
        let start = Instant::now();
        work.begin(4, start);
        for (at, mark) in [
            (0, Mark::Strong),
            (399, Mark::Strong),
            (400, Mark::Soft),
            (800, Mark::Strong),
            (1200, Mark::Soft),
            (50_000, Mark::Soft),
        ] {
            assert_eq!(work.mark(4, start + ms(at)), Some(mark), "{at} ms");
        }
        assert_eq!(work.mark(5, start), None);
        assert_eq!(work.next_change(start), Some(start + ms(400)));
        assert_eq!(work.next_change(start + ms(850)), Some(start + ms(1200)));
        // Steady now: nothing to draw until the call ends.
        assert_eq!(work.next_change(start + ms(1200)), None);

        work.end(4, start + ms(5000));
        assert_eq!(work.mark(4, start + ms(6199)), Some(Mark::Soft));
        assert_eq!(work.next_change(start + ms(5000)), Some(start + ms(6200)));
        assert_eq!(work.mark(4, start + ms(6200)), None);
        assert_eq!(work.next_change(start + ms(6200)), None);
    }

    #[test]
    fn a_call_that_ends_at_once_is_seen_and_calls_close_together_read_as_one() {
        let mut work = TabWork::default();
        let start = Instant::now();
        work.begin(4, start);
        work.end(4, start + ms(5));
        assert_eq!(work.mark(4, start + ms(900)), Some(Mark::Strong));
        // The next call comes before the mark went: no second flash.
        work.begin(4, start + ms(1000));
        work.end(4, start + ms(1010));
        assert_eq!(work.mark(4, start + ms(1300)), Some(Mark::Soft));
        assert_eq!(work.mark(4, start + ms(2209)), Some(Mark::Soft));
        assert_eq!(work.mark(4, start + ms(2210)), None);
        // One that comes later flashes again.
        work.begin(4, start + ms(5000));
        assert_eq!(work.mark(4, start + ms(5000)), Some(Mark::Strong));
    }

    #[test]
    fn two_calls_in_one_tab_end_with_the_last_and_a_stop_ends_every_mark() {
        let mut work = TabWork::default();
        let start = Instant::now();
        work.begin(4, start);
        work.begin(4, start);
        work.begin(5, start);
        work.end(4, start + ms(10));
        assert_eq!(work.mark(4, start + ms(60_000)), Some(Mark::Soft));
        work.clear();
        assert_eq!(work.mark(4, start), None);
        assert_eq!(work.mark(5, start), None);
        // The stopped calls' own ends change nothing.
        work.end(4, start + ms(20));
        assert_eq!(work.mark(4, start + ms(20)), None);
    }
}
