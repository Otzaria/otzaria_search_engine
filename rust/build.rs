// Records what `native_build_info()` reports about the build: target, profile and pins.
use std::env;
use std::fs;
use std::path::Path;

fn main() {
    let manifest_dir = env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
    let lock_path = Path::new(&manifest_dir).join("Cargo.lock");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", lock_path.display());

    let lock = fs::read_to_string(&lock_path).unwrap_or_default();
    for (package, var) in [
        ("tantivy", "OTZARIA_TANTIVY_REV"),
        ("otzaria-semantic-search", "OTZARIA_SIDECAR_REV"),
    ] {
        let rev = locked_revision(&lock, package).unwrap_or_else(|| "unknown".to_owned());
        println!("cargo:rustc-env={var}={rev}");
    }
    for (from, var) in [
        ("TARGET", "OTZARIA_TARGET"),
        ("PROFILE", "OTZARIA_PROFILE"),
        ("OPT_LEVEL", "OTZARIA_OPT_LEVEL"),
        ("CARGO_CFG_TARGET_FEATURE", "OTZARIA_TARGET_FEATURES"),
    ] {
        println!(
            "cargo:rustc-env={var}={}",
            env::var(from).unwrap_or_default()
        );
    }
}

/// The git revision (or, for a registry package, the version) of `name` in Cargo.lock.
fn locked_revision(lock: &str, name: &str) -> Option<String> {
    let wanted = format!("name = \"{name}\"");
    let mut lines = lock.lines();
    lines.find(|line| *line == wanted)?;
    let mut version = None;
    for line in lines.take_while(|line| !line.is_empty()) {
        if let Some(value) = quoted_value(line, "version") {
            version = Some(value.to_owned());
        } else if let Some(source) = quoted_value(line, "source") {
            if let Some((_, rev)) = source.rsplit_once('#') {
                return Some(rev.to_owned());
            }
        }
    }
    version
}

fn quoted_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.strip_prefix(key)?
        .strip_prefix(" = \"")?
        .strip_suffix('"')
}
