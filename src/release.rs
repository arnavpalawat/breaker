//! Version, platform and release-asset helpers. OWNER: release agent.
//! Release assets per version `vX.Y.Z` on github.com/arnavpalawat/breaker:
//!   `breaker-<target>` for each target in TARGETS (`.exe` on Windows), and `checksums.txt`
//!   with lines `<sha256 hex>  breaker-<target>` (shasum format).

use crate::error::Result;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const REPO: &str = "arnavpalawat/breaker";

/// Every target a release ships, as `<os>-<arch>` names used in asset file names.
pub const TARGETS: &[&str] = &[
    "darwin-arm64",
    "darwin-x86_64",
    "linux-arm64",
    "linux-x86_64",
    "windows-x86_64",
];

/// This build's target name (one of TARGETS), from cfg!(target_os/arch).
pub fn current_target() -> &'static str {
    todo!("release agent")
}

/// Downloads `checksums.txt` for `version` from the release (HTTPS, ureq). Error if the
/// release or file doesn't exist; validates every line's shape.
pub fn fetch_checksums(version: &str) -> Result<String> {
    let _ = version;
    todo!("release agent")
}

/// Validates checksums text: one `<64 hex>  breaker-<target>[.exe]` line per target in TARGETS.
pub fn validate_checksums(text: &str) -> Result<()> {
    let _ = text;
    todo!("release agent")
}
