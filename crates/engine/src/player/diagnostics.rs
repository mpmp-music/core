use std::time::{Duration, Instant};

const REPORT_INTERVAL: Duration = Duration::from_secs(1);
// Some devices deliver callbacks late all the time without running dry. A few
// lines show that; more would push everything else out of the bounded log.
const LATE_BURST: u32 = 10;
const LATE_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct CallbackCounts {
    pub underruns: u64,
    pub late_callbacks: u64,
}

impl CallbackCounts {
    fn since(self, earlier: Self) -> Self {
        Self {
            underruns: self.underruns - earlier.underruns,
            late_callbacks: self.late_callbacks - earlier.late_callbacks,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TimingStatus {
    Active,
    Quiet,
    StreamClosed,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct TimingReport {
    pub status: TimingStatus,
    pub delta: CallbackCounts,
    pub total: CallbackCounts,
}

struct Episode {
    baseline: CallbackCounts,
    last_activity: Instant,
}

/// One episode lasts until the counters have been quiet for a second.
#[derive(Default)]
pub(super) struct CallbackDiagnostics {
    observed: CallbackCounts,
    reported: CallbackCounts,
    last_report: Option<Instant>,
    episode: Option<Episode>,
    late_reports: u32,
    last_late_report: Option<Instant>,
}

impl CallbackDiagnostics {
    /// Admits a report without a new underrun. The counts of a refused one
    /// stay in the delta of the next.
    fn admit_late(&mut self, now: Instant) -> bool {
        if self.late_reports >= LATE_BURST
            && self
                .last_late_report
                .is_some_and(|last| now.duration_since(last) < LATE_INTERVAL)
        {
            return false;
        }
        self.late_reports = self.late_reports.saturating_add(1);
        self.last_late_report = Some(now);
        true
    }

    pub fn poll(
        &mut self,
        now: Instant,
        counts: CallbackCounts,
        closed: bool,
    ) -> Option<TimingReport> {
        if counts != self.observed {
            let episode = self.episode.get_or_insert(Episode {
                baseline: self.observed,
                last_activity: now,
            });
            episode.last_activity = now;
            self.observed = counts;
        }
        let episode = self.episode.as_ref()?;
        if !closed
            && self
                .last_report
                .is_some_and(|last| now.duration_since(last) < REPORT_INTERVAL)
        {
            return None;
        }
        let status = if closed {
            TimingStatus::StreamClosed
        } else if now.duration_since(episode.last_activity) >= REPORT_INTERVAL {
            TimingStatus::Quiet
        } else if counts != self.reported {
            TimingStatus::Active
        } else {
            return None;
        };
        let earlier = if status == TimingStatus::Active {
            self.reported
        } else {
            episode.baseline
        };
        let total = counts.since(episode.baseline);
        if !closed && counts.underruns == earlier.underruns && !self.admit_late(now) {
            if status == TimingStatus::Quiet {
                self.episode = None;
            }
            return None;
        }
        let report = TimingReport {
            status,
            delta: counts.since(self.reported),
            total,
        };
        self.reported = counts;
        self.last_report = Some(now);
        if status != TimingStatus::Active {
            self.episode = None;
        }
        Some(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(underruns: u64, late_callbacks: u64) -> CallbackCounts {
        CallbackCounts {
            underruns,
            late_callbacks,
        }
    }

    #[test]
    fn normal_callbacks_produce_no_report() {
        let mut diag = CallbackDiagnostics::default();
        let start = Instant::now();
        assert_eq!(diag.poll(start, counts(0, 0), false), None);
        assert_eq!(
            diag.poll(start + REPORT_INTERVAL, counts(0, 0), false),
            None
        );
        assert_eq!(
            diag.poll(start + REPORT_INTERVAL * 2, counts(0, 0), true),
            None
        );
    }

    #[test]
    fn timing_reports_aggregate_both_counts_and_respect_the_interval() {
        let mut diag = CallbackDiagnostics::default();
        let start = Instant::now();
        assert_eq!(
            diag.poll(start, counts(2, 0), false).unwrap().status,
            TimingStatus::Active
        );
        assert_eq!(
            diag.poll(start + Duration::from_millis(999), counts(3, 5), false),
            None
        );
        let second = start + REPORT_INTERVAL;
        assert_eq!(
            diag.poll(second, counts(3, 6), false),
            Some(TimingReport {
                status: TimingStatus::Active,
                delta: counts(1, 6),
                total: counts(3, 6),
            })
        );
        let last_activity = second + Duration::from_millis(100);
        assert_eq!(diag.poll(last_activity, counts(4, 6), false), None);
        assert_eq!(
            diag.poll(second + REPORT_INTERVAL, counts(4, 6), false)
                .unwrap()
                .delta,
            counts(1, 0)
        );
        let quiet = second + REPORT_INTERVAL * 2;
        assert_eq!(
            diag.poll(quiet, counts(4, 6), false),
            Some(TimingReport {
                status: TimingStatus::Quiet,
                delta: counts(0, 0),
                total: counts(4, 6),
            })
        );
        assert_eq!(
            diag.poll(quiet + REPORT_INTERVAL, counts(4, 6), false),
            None
        );
        assert_eq!(
            diag.poll(quiet + REPORT_INTERVAL * 2, counts(4, 6), true),
            None
        );
    }

    #[test]
    fn new_episode_obeys_the_rate_limit_and_closing_reports_its_tail() {
        let mut diag = CallbackDiagnostics::default();
        let start = Instant::now();
        diag.poll(start, counts(0, 1), false).unwrap();
        let quiet = start + REPORT_INTERVAL;
        assert_eq!(
            diag.poll(quiet, counts(0, 1), false).unwrap().status,
            TimingStatus::Quiet
        );
        let next = quiet + Duration::from_millis(10);
        assert_eq!(diag.poll(next, counts(1, 1), false), None);
        assert_eq!(
            diag.poll(next, counts(1, 2), true),
            Some(TimingReport {
                status: TimingStatus::StreamClosed,
                delta: counts(1, 1),
                total: counts(1, 1),
            })
        );
    }
    #[test]
    fn constant_late_callbacks_do_not_flood_but_underruns_still_report() {
        let mut diag = CallbackDiagnostics::default();
        let start = Instant::now();
        let mut lines = 0;
        for second in 0..600 {
            let now = start + REPORT_INTERVAL * second;
            lines += u32::from(
                diag.poll(now, counts(0, u64::from(second) + 1), false)
                    .is_some(),
            );
        }
        assert!((LATE_BURST..=LATE_BURST + 20).contains(&lines), "{lines}");
        let report = diag
            .poll(start + REPORT_INTERVAL * 600, counts(1, 601), false)
            .unwrap();
        assert_eq!(report.delta.underruns, 1);
        assert_eq!(report.total, counts(1, 601));
    }
}
