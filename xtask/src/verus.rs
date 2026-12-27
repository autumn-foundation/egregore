//! `cargo xtask verus`: verify the Verus proofs in `formal/verus`.
//!
//! `VERUS` names a local `verus` binary. Without it, the task downloads the
//! pinned release and checks its SHA-256. The pin is the one of littleguy and
//! autumn-harvest. The release names the Rust toolchain that it links to, and
//! rustup installs that toolchain.

use std::path::{Path, PathBuf};

use smop::anyhow::ensure;
use smop::{Context, Result, fs, sh};

/// The pinned release. Verus keeps the files of its weekly releases, and only
/// the newest of the rolling ones.
const RELEASE: &str = "0.2026.10.04.426d8b0";

/// The SHA-256 of the zip of [`RELEASE`].
const SHA256: &str = "624018662868563a7bec0dd07be5e4dd0c3d61124b4b55105765884bf2d4d1a0";

/// The crate root that Verus checks, relative to the workspace root.
const CRATE_ROOT: &str = "formal/verus/src/lib.rs";

/// `$VERUS`, or the pinned release, unpacked in `work`.
fn binary(work: &Path) -> Result<PathBuf> {
    if let Some(verus) = std::env::var_os("VERUS").filter(|verus| !verus.is_empty()) {
        return Ok(PathBuf::from(verus));
    }
    let zip = work.join("verus.zip");
    sh::cmd("curl")
        .args(["-fsSL", "--retry", "3", "-o"])
        .arg(&zip)
        .arg(format!(
            "https://github.com/verus-lang/verus/releases/download/release%2F{RELEASE}/verus-{RELEASE}-x86-linux.zip"
        ))
        .echo()
        .run()?;
    let found = smop::hash::sha256_file(&zip)?;
    ensure!(
        found == SHA256,
        "the Verus download has SHA-256 {found}, want {SHA256}"
    );
    sh::cmd("unzip")
        .arg("-q")
        .arg(&zip)
        .arg("-d")
        .arg(work)
        .run()?;
    Ok(work.join("verus-x86-linux/verus"))
}

/// The toolchain in the `version.json` of a release. The field is one line,
/// `"toolchain": "<name> (<note>)"`.
fn toolchain(version_json: &str) -> Option<&str> {
    version_json
        .split_once("\"toolchain\":")?
        .1
        .split('"')
        .nth(1)?
        .split_whitespace()
        .next()
}

/// Whether the log reports at least one proof and no error.
fn proved(log: &str) -> bool {
    log.lines()
        .filter_map(|line| line.strip_prefix("verification results:: "))
        .any(|line| line.ends_with(" verified, 0 errors") && !line.starts_with("0 "))
}

/// Gets Verus, runs it on the proofs and checks its result line.
pub fn check(root: &Path) -> Result<()> {
    let work = fs::temp_dir()?;
    let verus = binary(work.path())?;
    let versions = verus.with_file_name("version.json");
    let text = std::fs::read_to_string(&versions)
        .with_context(|| format!("read {}", versions.display()))?;
    let toolchain = toolchain(&text).context("version.json names no toolchain")?;
    sh::cmd("rustup")
        .args(["toolchain", "install", toolchain, "--profile", "minimal"])
        .echo()
        .run()?;
    // Under `cargo xtask`, rustup sets RUSTUP_TOOLCHAIN to the pin of this
    // repository. Verus must choose its own.
    let output = std::process::Command::new(&verus)
        .arg(root.join(CRATE_ROOT))
        .arg("--crate-type=lib")
        .env_remove("RUSTUP_TOOLCHAIN")
        .output()
        .with_context(|| format!("run {}", verus.display()))?;
    let log = String::from_utf8_lossy(&output.stdout);
    print!("{log}");
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    ensure!(output.status.success(), "verus: {}", output.status);
    ensure!(
        proved(&log),
        "want `verification results:: <n> verified, 0 errors`"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_toolchain_is_the_first_word_of_its_field() {
        let json = "{\n  \"verus\": {\n    \"toolchain\": \"1.98.1-x86_64 (a note)\",\n  }\n}";
        assert_eq!(toolchain(json), Some("1.98.1-x86_64"));
        assert_eq!(toolchain("{}"), None);
    }

    #[test]
    fn only_a_run_with_a_proof_and_no_error_counts() {
        assert!(proved(
            "note\nverification results:: 11 verified, 0 errors\n"
        ));
        assert!(!proved("verification results:: 0 verified, 0 errors\n"));
        assert!(!proved("verification results:: 10 verified, 1 errors\n"));
        assert!(!proved(""));
    }

    #[test]
    fn the_proofs_are_where_the_task_looks() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        assert!(root.join(CRATE_ROOT).is_file());
    }
}
