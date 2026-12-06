use flutter_rust_bridge_macros::frb;
use serde::Serialize;

use crate::api::search_engine::INDEX_SCHEMA_VERSION;

/// What this native library was built from and how, as JSON.
///
/// `crate_hash` is the precompiled-binary hash the build hook built for (null for a plain
/// `cargo build`). JSON so that new keys never change the generated bindings.
#[frb(sync)]
pub fn native_build_info() -> String {
    serde_json::to_string(&NativeBuildInfo::current()).expect("plain data serializes")
}

#[derive(Serialize)]
struct NativeBuildInfo {
    package_version: &'static str,
    crate_hash: Option<&'static str>,
    features: Vec<&'static str>,
    debug_assertions: bool,
    panic: &'static str,
    profile: &'static str,
    opt_level: &'static str,
    target: &'static str,
    target_features: Vec<&'static str>,
    tantivy_rev: &'static str,
    sidecar_rev: &'static str,
    index_schema_version: u32,
}

impl NativeBuildInfo {
    fn current() -> Self {
        let features = [
            ("flutter-bridge", cfg!(feature = "flutter-bridge")),
            ("sqlite-bundled", cfg!(feature = "sqlite-bundled")),
            ("sqlite-host", cfg!(feature = "sqlite-host")),
            ("semantic", cfg!(feature = "semantic")),
            (
                "semantic-integration",
                cfg!(feature = "semantic-integration"),
            ),
            ("semantic-onnx", cfg!(feature = "semantic-onnx")),
            ("semantic-mock", cfg!(feature = "semantic-mock")),
        ];
        NativeBuildInfo {
            package_version: env!("CARGO_PKG_VERSION"),
            crate_hash: option_env!("OTZARIA_CRATE_HASH").filter(|hash| !hash.is_empty()),
            features: features
                .into_iter()
                .filter_map(|(name, on)| on.then_some(name))
                .collect(),
            debug_assertions: cfg!(debug_assertions),
            panic: if cfg!(panic = "unwind") {
                "unwind"
            } else {
                "abort"
            },
            profile: env!("OTZARIA_PROFILE"),
            opt_level: env!("OTZARIA_OPT_LEVEL"),
            target: env!("OTZARIA_TARGET"),
            target_features: env!("OTZARIA_TARGET_FEATURES")
                .split(',')
                .filter(|feature| !feature.is_empty())
                .collect(),
            tantivy_rev: locked(env!("OTZARIA_TANTIVY_REV")),
            sidecar_rev: locked(env!("OTZARIA_SIDECAR_REV")),
            index_schema_version: INDEX_SCHEMA_VERSION,
        }
    }
}

/// build.rs reads the Cargo.lock beside this manifest. It is the lock in use only when this
/// package is primary; as another workspace's dependency its pins are unknown.
fn locked(rev: &'static str) -> &'static str {
    if option_env!("CARGO_PRIMARY_PACKAGE").is_some() {
        rev
    } else {
        "unknown"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `rev = "…"` a Cargo.toml dependency line pins `name` to.
    fn manifest_rev(manifest: &str, name: &str) -> String {
        let line = manifest
            .lines()
            .rfind(|line| line.starts_with(&format!("{name} = {{")) && line.contains("rev = "))
            .unwrap_or_else(|| panic!("{name} has a git pin in Cargo.toml"));
        let rev = line.split("rev = \"").nth(1).unwrap();
        rev[..rev.find('"').unwrap()].to_owned()
    }

    #[test]
    fn native_build_info_reports_the_pinned_revisions_and_this_build() {
        let manifest = include_str!("../../Cargo.toml");
        let info: serde_json::Value = serde_json::from_str(&native_build_info()).unwrap();

        assert_eq!(info["tantivy_rev"], manifest_rev(manifest, "tantivy"));
        assert_eq!(
            info["sidecar_rev"],
            manifest_rev(manifest, "otzaria-semantic-search")
        );
        assert_eq!(info["package_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(info["index_schema_version"], INDEX_SCHEMA_VERSION);
        assert_eq!(info["debug_assertions"], cfg!(debug_assertions));
        assert_eq!(info["panic"], "unwind", "FRB relies on catch_unwind");
        assert!(info["target"]
            .as_str()
            .unwrap()
            .contains(std::env::consts::ARCH));
        let features: Vec<&str> = info["features"]
            .as_array()
            .unwrap()
            .iter()
            .map(|feature| feature.as_str().unwrap())
            .collect();
        // Exactly one SQLite feature is a compile-time invariant (`sqlite_host.rs`).
        assert_eq!(
            features.contains(&"sqlite-host"),
            !features.contains(&"sqlite-bundled")
        );
        assert_eq!(
            features.contains(&"semantic-mock"),
            cfg!(feature = "semantic-mock")
        );
        match option_env!("OTZARIA_CRATE_HASH").filter(|hash| !hash.is_empty()) {
            Some(hash) => assert_eq!(info["crate_hash"], hash),
            None => assert!(info["crate_hash"].is_null()),
        }
        println!("{info}");
    }
}
