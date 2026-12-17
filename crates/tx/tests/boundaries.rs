//! The boundary rules of 05 TX-1, checked on every `cargo test`:
//!
//! - `tx_09`: no crate under `crates/domains/` sets the role or the tenant
//!   context in its SQL; only this crate may.
//! - Domain crates never depend on `crates/infra/*` (05 Engineering
//!   principles, dependency inversion; TX-12 item 1), and neither does this
//!   crate.

use std::{
    fs,
    path::{Path, PathBuf},
};

/// Lower-case SQL fragments. `RESET` is matched in its SQL forms only, so a
/// command named `reset_pos_pin` isn't flagged.
const FORBIDDEN_SQL: [&str; 9] = [
    "set role",
    "set local role",
    "set session role",
    "session authorization",
    "reset role",
    "reset all",
    "set_config",
    "app.organization_id",
    "app.user_id",
];

const INFRA_CRATES: [&str; 6] = [
    "scanpay-db",
    "scanpay-mtn-momo",
    "scanpay-provider-sim",
    "scanpay-push",
    "scanpay-sms",
    "scanpay-storage",
];

fn workspace() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn files(dir: &Path, extension: &str, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n != "target") {
                files(&path, extension, out);
            }
        } else if path.extension().is_some_and(|e| e == extension) {
            out.push(path);
        }
    }
}

#[test]
fn tx_09_domain_crates_contain_no_role_or_context_sql() {
    let mut sources = Vec::new();
    files(&workspace().join("crates/domains"), "rs", &mut sources);
    assert!(!sources.is_empty(), "no domain sources found");

    let mut found = Vec::new();
    for path in sources {
        let text = fs::read_to_string(&path).unwrap().to_lowercase();
        for word in FORBIDDEN_SQL {
            if text.contains(word) {
                found.push(format!("{}: {word}", path.display()));
            }
        }
    }
    assert!(
        found.is_empty(),
        "only scanpay-tx may set role or context:\n{}",
        found.join("\n")
    );
}

#[test]
fn domain_crates_and_this_crate_never_depend_on_infra() {
    let mut manifests = Vec::new();
    files(&workspace().join("crates/domains"), "toml", &mut manifests);
    manifests.push(workspace().join("crates/tx/Cargo.toml"));
    assert!(manifests.len() > 1, "no domain manifests found");

    let mut found = Vec::new();
    for path in manifests {
        let text = fs::read_to_string(&path).unwrap();
        for krate in INFRA_CRATES {
            if text.lines().any(|l| l.trim_start().starts_with(krate)) {
                found.push(format!("{}: {krate}", path.display()));
            }
        }
    }
    assert!(
        found.is_empty(),
        "infra dependencies found:\n{}",
        found.join("\n")
    );
}
