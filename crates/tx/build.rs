// The integration tests embed `migrations/` with `sqlx::migrate!`. Without
// this, adding a migration would not rebuild them.
fn main() {
    println!("cargo:rerun-if-changed=../../migrations");
}
