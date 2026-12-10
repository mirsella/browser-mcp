// Stamps each build so a running broker restarts for a rebuilt binary with an
// unchanged package version. Reproducible builds pass SOURCE_DATE_EPOCH. The
// stamp changes only when the compiled sources do, not for docs or tests.
fn main() {
    for path in ["src", "Cargo.toml", "Cargo.lock"] {
        println!("cargo:rerun-if-changed={path}");
    }
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    let stamp = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock is after 1970")
                .as_secs()
        });
    println!("cargo:rustc-env=BROWSER_MCP_BUILD={stamp}");
}
