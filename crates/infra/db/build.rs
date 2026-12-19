// `sqlx::migrate!` embeds `migrations/` at compile time. Without this, adding
// a migration does not rebuild the crate, and the binaries would ship without
// it (sqlx documents this build script for the purpose).
fn main() {
    println!("cargo:rerun-if-changed=../../../migrations");
}
