//! Security floors on the committed `Cargo.lock`.
//!
//! Each floor is the lowest patched version for a security advisory that is
//! reachable from Egregore's own code. A lockfile change that resolves one of
//! these crates below its floor (a downgrade, or a stale lock merged over a
//! fix) fails here, before it can ship. Unreachable advisories are not
//! listed: they ride the scheduled dependency batch instead.
//!
//! The lockfile is read as data with the same parser `eg query manifest-deps`
//! uses; nothing here runs `cargo` or touches the network.

#![allow(missing_docs)]

use std::{fs, path::Path};

/// `(crate, lowest patched version, advisories)`. Why each is reachable:
///
/// `src/github/client.rs` builds a `ureq::Agent`; ureq's default `tls`
/// feature verifies servers with rustls + webpki-roots, and `eg import github`
/// and the `eg serve` GitHub feed send the GitHub token over that connection.
const FLOORS: &[(&str, &str, &str)] = &[
    // Distrusted emSign intermediates accepted during path building.
    ("rustls-webpki", "0.103.16", "RUSTSEC-2026-0382"),
    // Bundled roots include emSign ECC Root CA - G3 (same CVE-2026-111943).
    ("webpki-roots", "1.0.10", "RUSTSEC-2026-0381"),
    // TLS 1.3 handshake messages across key changes (-0285), and key-share
    // prediction downgrade from an unauthenticated ServerHello (-0349).
    ("rustls", "0.23.46", "RUSTSEC-2026-0285, RUSTSEC-2026-0349"),
];

/// Every locked version of `name`. The 0.26 `webpki-roots` compatibility
/// shim is skipped: it carries no trust store of its own and re-exports the
/// separately locked 1.x roots, which is what the floor constrains.
fn locked_versions(lock: &toml_edit::DocumentMut, name: &str) -> Vec<semver::Version> {
    lock.get("package")
        .and_then(toml_edit::Item::as_array_of_tables)
        .into_iter()
        .flatten()
        .filter(|package| package.get("name").and_then(|v| v.as_str()) == Some(name))
        .filter_map(|package| package.get("version").and_then(|v| v.as_str()))
        .filter_map(|version| semver::Version::parse(version).ok())
        .filter(|version| !(name == "webpki-roots" && version.major == 0))
        .collect()
}

fn floor_violations(lock_text: &str) -> Vec<String> {
    let lock = lock_text
        .parse::<toml_edit::DocumentMut>()
        .expect("Cargo.lock should be valid TOML");
    let mut violations = Vec::new();
    for (name, floor, advisory) in FLOORS {
        let floor = semver::Version::parse(floor).expect("floor should be a semver version");
        let versions = locked_versions(&lock, name);
        if versions.is_empty() {
            violations.push(format!("{name}: not in Cargo.lock ({advisory})"));
        }
        for version in versions.into_iter().filter(|version| *version < floor) {
            violations.push(format!("{name} {version} < {floor} ({advisory})"));
        }
    }
    violations
}

#[test]
fn committed_lockfile_meets_every_reachable_advisory_floor() {
    let lock_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.lock");
    let lock_text = fs::read_to_string(&lock_path).expect("Cargo.lock should be committed");
    let violations = floor_violations(&lock_text);
    assert!(
        violations.is_empty(),
        "Cargo.lock resolves a crate below its security floor:\n{}",
        violations.join("\n")
    );
}

#[test]
fn a_lock_below_a_floor_is_reported_with_its_advisory() {
    let lock = r#"
version = 4

[[package]]
name = "rustls"
version = "0.23.46"

[[package]]
name = "rustls-webpki"
version = "0.103.13"

[[package]]
name = "webpki-roots"
version = "0.26.11"

[[package]]
name = "webpki-roots"
version = "1.0.7"
"#;
    assert_eq!(
        floor_violations(lock),
        [
            "rustls-webpki 0.103.13 < 0.103.16 (RUSTSEC-2026-0382)",
            "webpki-roots 1.0.7 < 1.0.10 (RUSTSEC-2026-0381)",
        ]
    );
}

#[test]
fn a_floor_crate_missing_from_the_lock_is_a_violation_not_a_pass() {
    let lock = r#"
version = 4

[[package]]
name = "rustls"
version = "0.23.49"

[[package]]
name = "webpki-roots"
version = "1.0.12"
"#;
    assert_eq!(
        floor_violations(lock),
        ["rustls-webpki: not in Cargo.lock (RUSTSEC-2026-0382)"]
    );
}
