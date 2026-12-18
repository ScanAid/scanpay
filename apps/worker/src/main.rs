mod dispatch;

use std::process::ExitCode;

use scanpay_config::DbConfig;
use scanpay_telemetry::Service;
use tracing::{error, info};

const SERVICE: Service = Service {
    name: "scanpay-worker",
    version: env!("CARGO_PKG_VERSION"),
};

fn main() -> ExitCode {
    let (db, telemetry) = match scanpay_telemetry::start(SERVICE, DbConfig::from_env) {
        Ok(started) => started,
        Err(code) => return code,
    };
    scanpay_telemetry::run(
        telemetry,
        scanpay_db::with_pool(db, async |pool| {
            let checked = match scanpay_db::check_runtime_role(pool).await {
                Ok(()) => scanpay_db::check_schema(pool).await,
                Err(err) => Err(err),
            };
            if let Err(err) = checked {
                error!(error = %err, "database startup failed");
                return ExitCode::FAILURE;
            }
            let consumers = dispatch::consumers();
            info!(consumers = consumers.len(), "dispatching the outbox");
            dispatch::run(pool, &consumers, shutdown_signal()).await;
            info!("outbox dispatch stopped");
            ExitCode::SUCCESS
        }),
    )
}

/// Resolves on Ctrl-C, or SIGTERM on Unix.
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            error!(error = %err, "cannot listen for Ctrl-C");
            std::future::pending::<()>().await;
        }
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                error!(error = %err, "cannot listen for SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
    info!("shutdown signal received; finishing the event in hand");
}
