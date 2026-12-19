//! A load generator for the 05 §6 baseline: signs in, sets up one till and
//! terminal per simulated cashier, runs paced cash sales, and writes the
//! latency of each operation to a Markdown report. Its pace is checked
//! against the accepted request limits, so it measures latency, not the
//! limiter. Not a deployed binary; see `docs/engineering/performance-baseline.md`.

use std::process::ExitCode;

use scanpay_telemetry::Service;

mod config;
mod report;
mod run;
mod stats;

const SERVICE: Service = Service {
    name: "scanpay-loadgen",
    version: env!("CARGO_PKG_VERSION"),
};

fn main() -> ExitCode {
    let (config, telemetry) = match scanpay_telemetry::start(SERVICE, config::LoadConfig::from_env)
    {
        Ok(started) => started,
        Err(code) => return code,
    };
    scanpay_telemetry::run(telemetry, run::run(config))
}
