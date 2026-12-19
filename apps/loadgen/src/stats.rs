//! Latency samples and their summary per operation.

use std::{collections::BTreeMap, time::Duration};

/// One request: which operation, how long until its whole body arrived, and
/// whether it got the status the step expects.
#[derive(Debug, Clone, Copy)]
pub struct Sample {
    pub op: &'static str,
    pub elapsed: Duration,
    pub ok: bool,
}

/// One operation's figures. Latencies are over successful requests only;
/// failures are counted, never averaged in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpSummary {
    pub op: &'static str,
    pub count: usize,
    pub errors: usize,
    pub p50: Option<Duration>,
    pub p95: Option<Duration>,
    pub p99: Option<Duration>,
    pub max: Option<Duration>,
}

/// The nearest-rank percentile of `sorted` (ascending, not empty).
fn nearest_rank(sorted: &[Duration], percent: usize) -> Duration {
    let rank = (percent * sorted.len()).div_ceil(100).max(1);
    sorted[rank - 1]
}

/// Every operation's summary, by operation name.
pub fn summarize(samples: &[Sample]) -> Vec<OpSummary> {
    let mut by_op: BTreeMap<&'static str, (usize, Vec<Duration>)> = BTreeMap::new();
    for sample in samples {
        let (errors, latencies) = by_op.entry(sample.op).or_default();
        if sample.ok {
            latencies.push(sample.elapsed);
        } else {
            *errors += 1;
        }
    }
    by_op
        .into_iter()
        .map(|(op, (errors, mut latencies))| {
            latencies.sort_unstable();
            let at = |percent| (!latencies.is_empty()).then(|| nearest_rank(&latencies, percent));
            OpSummary {
                op,
                count: latencies.len() + errors,
                errors,
                p50: at(50),
                p95: at(95),
                p99: at(99),
                max: latencies.last().copied(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn ok(op: &'static str, n: u64) -> Sample {
        Sample {
            op,
            elapsed: ms(n),
            ok: true,
        }
    }

    #[test]
    fn percentiles_are_nearest_rank_over_the_successes() {
        let samples: Vec<Sample> = (1..=100).rev().map(|n| ok("sale.create", n)).collect();
        assert_eq!(
            summarize(&samples),
            vec![OpSummary {
                op: "sale.create",
                count: 100,
                errors: 0,
                p50: Some(ms(50)),
                p95: Some(ms(95)),
                p99: Some(ms(99)),
                max: Some(ms(100)),
            }]
        );
    }

    #[test]
    fn a_single_sample_is_every_percentile() {
        let summary = &summarize(&[ok("receipt.read", 7)])[0];
        assert_eq!(
            (summary.p50, summary.p95, summary.p99, summary.max),
            (Some(ms(7)), Some(ms(7)), Some(ms(7)), Some(ms(7)))
        );
    }

    #[test]
    fn failures_are_counted_but_never_in_the_latencies() {
        let samples = [
            ok("sale.tender", 10),
            Sample {
                op: "sale.tender",
                elapsed: ms(5_000),
                ok: false,
            },
            Sample {
                op: "sales.list",
                elapsed: ms(3),
                ok: false,
            },
        ];
        let summary = summarize(&samples);
        assert_eq!(summary.len(), 2);
        assert_eq!(summary[0].op, "sale.tender");
        assert_eq!((summary[0].count, summary[0].errors), (2, 1));
        assert_eq!(summary[0].max, Some(ms(10)));
        assert_eq!(summary[1].op, "sales.list");
        assert_eq!(
            (summary[1].count, summary[1].errors, summary[1].p50),
            (1, 1, None)
        );
    }
}
