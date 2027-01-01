//! The run's report, in Markdown.

use std::time::Duration;

use crate::stats::OpSummary;

/// What the report says about the run itself.
pub struct RunFacts {
    /// What the terminals did: `retail` or `restaurant`.
    pub flow: &'static str,
    /// When the measured phase started, UTC, as RFC 3339.
    pub started_at: String,
    /// Scheme and host only.
    pub target: String,
    pub terminals: u32,
    pub cycles: u32,
    pub interval: Duration,
    /// The measured phase, setup excluded.
    pub elapsed: Duration,
}

pub fn render(facts: &RunFacts, summaries: &[OpSummary]) -> String {
    // Set-up and clean-up have their rows, but aren't the measured phase.
    let measured = || summaries.iter().filter(|s| !s.op.starts_with("setup."));
    let requests: usize = measured().map(|s| s.count).sum();
    let failed: usize = measured().map(|s| s.errors).sum();
    let seconds = facts.elapsed.as_secs_f64();
    let rate = if seconds > 0.0 {
        requests as f64 / seconds
    } else {
        0.0
    };
    let ms = |d: Option<Duration>| match d {
        Some(d) => format!("{:.1}", d.as_secs_f64() * 1_000.0),
        None => "–".to_owned(),
    };
    let mut out = String::from("# API latency baseline (05 §6)\n\n");
    out.push_str(&format!("- Started: {}\n", facts.started_at));
    out.push_str(&format!("- Target: {}\n", facts.target));
    out.push_str(&format!("- Flow: {}\n", facts.flow));
    out.push_str(&format!(
        "- Load: {} terminals, {} cycles each, one cycle every {} ms\n",
        facts.terminals,
        facts.cycles,
        facts.interval.as_millis()
    ));
    out.push_str(&format!(
        "- Measured phase: {seconds:.1} s, {requests} requests ({rate:.1} a second), {failed} failed\n\n"
    ));
    out.push_str(
        "Latency is from sending the request to receiving the whole response, \
         successful requests only.\n\n",
    );
    out.push_str("| Operation | Requests | Failed | p50 ms | p95 ms | p99 ms | Max ms |\n");
    out.push_str("| --- | ---: | ---: | ---: | ---: | ---: | ---: |\n");
    for s in summaries {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} |\n",
            s.op,
            s.count,
            s.errors,
            ms(s.p50),
            ms(s.p95),
            ms(s.p99),
            ms(s.max)
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_has_the_run_and_one_row_per_operation() {
        let facts = RunFacts {
            flow: "restaurant",
            started_at: "2026-12-19T10:00:00Z".to_owned(),
            target: "http://127.0.0.1:3100".to_owned(),
            terminals: 4,
            cycles: 25,
            interval: Duration::from_secs(2),
            elapsed: Duration::from_secs(50),
        };
        let summaries = [
            OpSummary {
                op: "sale.create",
                count: 100,
                errors: 0,
                p50: Some(Duration::from_micros(4_250)),
                p95: Some(Duration::from_millis(9)),
                p99: Some(Duration::from_millis(12)),
                max: Some(Duration::from_millis(30)),
            },
            OpSummary {
                op: "sales.list",
                count: 2,
                errors: 2,
                p50: None,
                p95: None,
                p99: None,
                max: None,
            },
            OpSummary {
                op: "setup.till_create",
                count: 7,
                errors: 1,
                p50: None,
                p95: None,
                p99: None,
                max: None,
            },
        ];
        let report = render(&facts, &summaries);
        for line in [
            "- Started: 2026-12-19T10:00:00Z",
            "- Target: http://127.0.0.1:3100",
            "- Flow: restaurant",
            "- Load: 4 terminals, 25 cycles each, one cycle every 2000 ms",
            "- Measured phase: 50.0 s, 102 requests (2.0 a second), 2 failed",
            "| Operation | Requests | Failed | p50 ms | p95 ms | p99 ms | Max ms |",
            "| sale.create | 100 | 0 | 4.2 | 9.0 | 12.0 | 30.0 |",
            "| sales.list | 2 | 2 | – | – | – | – |",
            "| setup.till_create | 7 | 1 | – | – | – | – |",
        ] {
            assert!(report.lines().any(|l| l == line), "{line:?} in\n{report}");
        }
    }
}
