//! Version, platform and release-asset helpers. OWNER: release agent.
//!
//! Release assets per version `vX.Y.Z` on github.com/arnavpalawat/breaker:
//! `breaker-<target>` for each target in [`TARGETS`] (`.exe` on Windows), and `checksums.txt`.
//!
//! # The checksums format
//!
//! `checksums.txt` (the release asset) and `.breaker/bin/checksums` (committed in a repo, read
//! by `assets/launcher.sh` and `install.sh`) are **the same bytes**, so init can write what
//! [`fetch_checksums`] returns verbatim:
//!
//! ```text
//! version 0.1.0
//! <64 lowercase hex>  breaker-darwin-arm64
//! <64 lowercase hex>  breaker-darwin-x86_64
//! <64 lowercase hex>  breaker-linux-arm64
//! <64 lowercase hex>  breaker-linux-x86_64
//! <64 lowercase hex>  breaker-windows-x86_64.exe
//! ```
//!
//! - Line 1 is exactly `version ` followed by `X.Y.Z` (ASCII digits, no leading `v`), with an
//!   optional prerelease suffix `-[0-9A-Za-z.]+` (e.g. `0.2.0-rc.1`).
//! - Then exactly one line per target in [`TARGETS`], in any order, in `shasum -a 256` /
//!   `sha256sum` text-mode format: 64 lowercase hex digits, two spaces, the asset name.
//! - Lines end in `\n` (a final newline is optional). No blank lines, comments, `\r`, tabs or
//!   extra whitespace. Unknown or duplicate asset names are rejected.
//!
//! A repo built against a development binary instead holds the single word `dev` (see
//! scaffold.rs); that is not a valid release checksums file and [`validate_checksums`]
//! rejects it.

use std::io::Read;
use std::time::Duration;

use crate::error::{Error, Result};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const REPO: &str = "arnavpalawat/breaker";

/// Where release assets live: `<base>/v<version>/<asset>`. Overridable with
/// `BREAKER_DOWNLOAD_BASE` (tests, mirrors); the launcher and install.sh honour the same name.
pub const DEFAULT_DOWNLOAD_BASE: &str = "https://github.com/arnavpalawat/breaker/releases/download";

/// Environment variable overriding [`DEFAULT_DOWNLOAD_BASE`].
pub const DOWNLOAD_BASE_ENV: &str = "BREAKER_DOWNLOAD_BASE";

/// Name of the checksums asset on a release.
pub const CHECKSUMS_ASSET: &str = "checksums.txt";

/// Every target a release ships, as `<os>-<arch>` names used in asset file names.
pub const TARGETS: &[&str] = &[
    "darwin-arm64",
    "darwin-x86_64",
    "linux-arm64",
    "linux-x86_64",
    "windows-x86_64",
];

/// Upper bound on a checksums download; the real file is ~450 bytes.
const MAX_CHECKSUMS_BYTES: u64 = 64 * 1024;

/// This build's target name (one of TARGETS), from cfg!(target_os/arch).
///
/// A build for a platform no release ships (e.g. FreeBSD, 32-bit) returns `"unknown"`, which
/// is not in [`TARGETS`]; callers that need a release asset must check [`is_supported`].
pub fn current_target() -> &'static str {
    let os = if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        return "unknown";
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_arch = "x86_64") {
        "x86_64"
    } else {
        return "unknown";
    };
    TARGETS
        .iter()
        .copied()
        .find(|t| t.strip_prefix(os).and_then(|r| r.strip_prefix('-')) == Some(arch))
        .unwrap_or("unknown")
}

/// Whether `target` is one a release ships.
pub fn is_supported(target: &str) -> bool {
    TARGETS.contains(&target)
}

/// The release asset name for `target`: `breaker-<target>`, plus `.exe` for Windows targets.
pub fn asset_name(target: &str) -> String {
    if target.starts_with("windows-") {
        format!("breaker-{target}.exe")
    } else {
        format!("breaker-{target}")
    }
}

/// Whether `v` is a release version: `X.Y.Z` with an optional `-prerelease` of
/// `[0-9A-Za-z.]`. No leading `v`. Safe to put in a URL path or a file path.
pub fn is_valid_version(v: &str) -> bool {
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || p.len() > 9 || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    match pre {
        None => true,
        Some(p) => {
            !p.is_empty()
                && p.len() <= 64
                && !p.starts_with('.')
                && !p.ends_with('.')
                && !p.contains("..")
                && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')
        }
    }
}

/// The base URL release assets are downloaded from, without a trailing slash.
pub fn download_base() -> String {
    let base = std::env::var(DOWNLOAD_BASE_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_DOWNLOAD_BASE.to_string());
    base.trim().trim_end_matches('/').to_string()
}

/// URL of `asset` for `version` under [`download_base`].
fn asset_url(version: &str, asset: &str) -> String {
    format!("{}/v{version}/{asset}", download_base())
}

/// Downloads `checksums.txt` for `version` from the release (HTTPS, ureq). Error if the
/// release or file doesn't exist; validates every line's shape.
///
/// The URL is `<base>/v<version>/checksums.txt` where base is `BREAKER_DOWNLOAD_BASE` or
/// [`DEFAULT_DOWNLOAD_BASE`]. The file's `version` line must equal `version`. The returned
/// text is normalised to end in exactly one `\n`, ready to commit as `.breaker/bin/checksums`.
pub fn fetch_checksums(version: &str) -> Result<String> {
    if !is_valid_version(version) {
        return Err(Error::Usage(format!(
            "invalid breaker version {:?}: expected X.Y.Z",
            truncate(version)
        )));
    }
    let url = asset_url(version, CHECKSUMS_ASSET);
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .redirects(5)
        .user_agent(concat!("breaker/", env!("CARGO_PKG_VERSION")))
        .build();
    let resp = match agent.get(&url).call() {
        Ok(r) => r,
        Err(ureq::Error::Status(404, _)) => {
            return Err(Error::NotFound(format!(
                "breaker release v{version} has no {CHECKSUMS_ASSET} ({url}); check that the version exists"
            )))
        }
        Err(ureq::Error::Status(code, r)) => {
            return Err(Error::Http {
                status: code,
                message: format!("downloading {url}: {}", r.status_text()),
            })
        }
        Err(ureq::Error::Transport(t)) => {
            return Err(Error::Network(format!("downloading {url}: {t}")))
        }
    };
    let mut buf = Vec::new();
    resp.into_reader()
        .take(MAX_CHECKSUMS_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| Error::Network(format!("reading {url}: {e}")))?;
    if buf.len() as u64 > MAX_CHECKSUMS_BYTES {
        return Err(Error::parse(
            CHECKSUMS_ASSET,
            format!("larger than {MAX_CHECKSUMS_BYTES} bytes"),
        ));
    }
    let text =
        String::from_utf8(buf).map_err(|_| Error::parse(CHECKSUMS_ASSET, "not valid UTF-8"))?;
    validate_checksums(&text)?;
    let found = checksums_version(&text)?;
    if found != version {
        return Err(Error::parse(
            CHECKSUMS_ASSET,
            format!("is for version {found}, expected {version}"),
        ));
    }
    let mut out = text.trim_end_matches('\n').to_string();
    out.push('\n');
    Ok(out)
}

/// Validates checksums text: one `<64 hex>  breaker-<target>[.exe]` line per target in TARGETS.
///
/// Strict, per the module docs: a `version X.Y.Z` first line, then exactly one line per
/// target, lowercase hex, two-space separator, no extra lines or whitespace.
pub fn validate_checksums(text: &str) -> Result<()> {
    let err = |m: String| Err(Error::parse("checksums", m));
    if text.is_empty() {
        return err("empty".into());
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    let mut lines = body.split('\n');
    let first = lines.next().unwrap_or("");
    if checksums_version(text).is_err() {
        if first == "dev" {
            return err("is a dev placeholder (`dev`), not a release checksums file".into());
        }
        return err(format!(
            "line 1 must be `version X.Y.Z`, got {:?}",
            truncate(first)
        ));
    }
    let expected: Vec<String> = TARGETS.iter().map(|t| asset_name(t)).collect();
    let mut seen = vec![false; expected.len()];
    for (i, line) in lines.enumerate() {
        let n = i + 2;
        let Some((hash, name)) = line.split_once("  ") else {
            return err(format!(
                "line {n}: expected `<sha256>  <asset>`, got {:?}",
                truncate(line)
            ));
        };
        if hash.len() != 64
            || !hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return err(format!(
                "line {n}: {:?} is not 64 lowercase hex digits",
                truncate(hash)
            ));
        }
        let Some(idx) = expected.iter().position(|e| e == name) else {
            return err(format!("line {n}: unknown asset {:?}", truncate(name)));
        };
        if seen[idx] {
            return err(format!("line {n}: duplicate entry for {name}"));
        }
        seen[idx] = true;
    }
    let missing: Vec<&str> = expected
        .iter()
        .zip(&seen)
        .filter(|(_, s)| !**s)
        .map(|(e, _)| e.as_str())
        .collect();
    if !missing.is_empty() {
        return err(format!("missing entries for {}", missing.join(", ")));
    }
    Ok(())
}

/// The version named on the first line of checksums text (`version X.Y.Z`).
pub fn checksums_version(text: &str) -> Result<&str> {
    let first = text.split('\n').next().unwrap_or("");
    match first.strip_prefix("version ") {
        Some(v) if is_valid_version(v) => Ok(v),
        _ => Err(Error::parse(
            "checksums",
            format!("line 1 must be `version X.Y.Z`, got {:?}", truncate(first)),
        )),
    }
}

/// The SHA-256 hex for `target` in checksums text (which should already be validated).
pub fn checksum_for<'a>(text: &'a str, target: &str) -> Option<&'a str> {
    let want = asset_name(target);
    text.split('\n')
        .skip(1)
        .filter_map(|l| l.split_once("  "))
        .find(|(_, name)| *name == want)
        .map(|(hash, _)| hash)
}

/// Shortens untrusted text for error messages.
fn truncate(s: &str) -> String {
    const MAX: usize = 80;
    if s.chars().count() <= MAX {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(MAX).collect();
        t.push('…');
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    /// Tests that touch BREAKER_DOWNLOAD_BASE run one at a time.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn hex(c: char) -> String {
        std::iter::repeat_n(c, 64).collect()
    }

    fn sample(version: &str) -> String {
        let mut s = format!("version {version}\n");
        for (i, t) in TARGETS.iter().enumerate() {
            let c = char::from_digit(i as u32 + 1, 16).unwrap();
            s.push_str(&format!("{}  {}\n", hex(c), asset_name(t)));
        }
        s
    }

    fn assert_invalid(text: &str, needle: &str) {
        match validate_checksums(text) {
            Ok(()) => panic!("accepted invalid checksums: {text:?}"),
            Err(e) => {
                let m = e.to_string();
                assert!(m.contains(needle), "error {m:?} lacks {needle:?}");
            }
        }
    }

    #[test]
    fn current_target_is_supported_on_release_platforms() {
        let t = current_target();
        if cfg!(any(
            all(target_os = "macos", target_arch = "aarch64"),
            all(target_os = "macos", target_arch = "x86_64"),
            all(target_os = "linux", target_arch = "aarch64"),
            all(target_os = "linux", target_arch = "x86_64"),
            all(target_os = "windows", target_arch = "x86_64"),
        )) {
            assert!(is_supported(t), "{t}");
        } else {
            assert_eq!(t, "unknown");
        }
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!(t, "darwin-arm64");
        }
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            assert_eq!(t, "linux-x86_64");
        }
    }

    #[test]
    fn asset_names() {
        assert_eq!(asset_name("darwin-arm64"), "breaker-darwin-arm64");
        assert_eq!(asset_name("windows-x86_64"), "breaker-windows-x86_64.exe");
        assert!(!is_supported("unknown"));
        assert!(is_supported("linux-arm64"));
    }

    #[test]
    fn versions() {
        for ok in ["0.1.0", "10.200.3000", "1.2.3-rc.1", "1.2.3-beta"] {
            assert!(is_valid_version(ok), "{ok}");
        }
        for bad in [
            "",
            "v1.2.3",
            "1.2",
            "1.2.3.4",
            "1..3",
            "1.2.3-",
            "1.2.3-../x",
            "1.2.3-a/b",
            "1.2.3 ",
            " 1.2.3",
            "1.2.3\n",
            "1.2.x",
            "\u{ff11}.2.3",
            "1.2.3-.a",
            "1.2.3-a.",
            "1.2.3-a..b",
            "1234567890.0.0",
            "../../etc",
        ] {
            assert!(!is_valid_version(bad), "{bad:?}");
        }
        assert!(is_valid_version(VERSION));
    }

    #[test]
    fn valid_checksums_pass_with_or_without_final_newline() {
        let s = sample("0.1.0");
        validate_checksums(&s).unwrap();
        validate_checksums(s.trim_end_matches('\n')).unwrap();
        assert_eq!(checksums_version(&s).unwrap(), "0.1.0");
        assert_eq!(checksum_for(&s, "darwin-arm64"), Some(hex('1').as_str()));
        assert_eq!(checksum_for(&s, "windows-x86_64"), Some(hex('5').as_str()));
        assert_eq!(checksum_for(&s, "unknown"), None);
    }

    #[test]
    fn order_of_target_lines_does_not_matter() {
        let s = sample("1.0.0");
        let mut lines: Vec<&str> = s.lines().collect();
        lines[1..].reverse();
        validate_checksums(&lines.join("\n")).unwrap();
    }

    #[test]
    fn rejects_bad_headers() {
        assert_invalid("", "empty");
        assert_invalid("dev\n", "dev placeholder");
        assert_invalid("dev", "dev placeholder");
        let body: String = sample("0.1.0")
            .lines()
            .skip(1)
            .map(|l| format!("{l}\n"))
            .collect();
        assert_invalid(&body, "line 1");
        assert_invalid(&format!("version v0.1.0\n{body}"), "line 1");
        assert_invalid(&format!("version  0.1.0\n{body}"), "line 1");
        assert_invalid(&format!("Version 0.1.0\n{body}"), "line 1");
        assert_invalid(&format!("version 0.1.0 \n{body}"), "line 1");
        assert_invalid(&format!("\nversion 0.1.0\n{body}"), "line 1");
    }

    #[test]
    fn rejects_bad_lines() {
        let good = sample("0.1.0");
        let replace = |from: &str, to: &str| good.replacen(from, to, 1);
        let h1 = hex('1');
        let sep = format!("{h1}  ");
        // uppercase, short, non-hex
        assert_invalid(&replace(&h1, &hex('A')), "lowercase hex");
        assert_invalid(&replace(&h1, &h1[..63]), "lowercase hex");
        assert_invalid(&replace(&h1, &hex('g')), "lowercase hex");
        // one space, tab, binary-mode marker, three spaces
        assert_invalid(&replace(&sep, &format!("{h1} ")), "line 2");
        assert_invalid(&replace(&sep, &format!("{h1}\t")), "line 2");
        assert_invalid(&replace(&sep, &format!("{h1}  *")), "unknown asset");
        assert_invalid(&replace(&sep, &format!("{h1}   ")), "unknown asset");
        // CRLF
        assert_invalid(&good.replace('\n', "\r\n"), "line 1");
        assert_invalid(
            &replace("breaker-darwin-arm64\n", "breaker-darwin-arm64\r\n"),
            "unknown asset",
        );
        // unknown asset, path traversal, missing .exe, trailing space
        assert_invalid(
            &replace("breaker-darwin-arm64", "breaker-freebsd-x86_64"),
            "unknown asset",
        );
        assert_invalid(
            &replace("breaker-darwin-arm64", "../breaker-darwin-arm64"),
            "unknown asset",
        );
        assert_invalid(
            &replace("breaker-windows-x86_64.exe", "breaker-windows-x86_64"),
            "unknown asset",
        );
        assert_invalid(
            &replace("breaker-linux-arm64\n", "breaker-linux-arm64 \n"),
            "unknown asset",
        );
        // blank line in the middle, extra trailing blank line
        assert_invalid(&replace("0.1.0\n", "0.1.0\n\n"), "line 2");
        assert_invalid(&format!("{good}\n"), "line 7");
        // duplicate and missing
        let dup = format!("{good}{}  breaker-linux-arm64\n", hex('9'));
        assert_invalid(&dup, "duplicate");
        let missing: String = good
            .lines()
            .filter(|l| !l.ends_with("breaker-linux-x86_64"))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_invalid(&missing, "missing entries for breaker-linux-x86_64");
    }

    #[test]
    fn hostile_input_never_panics_and_is_truncated() {
        let long = "x".repeat(10_000);
        let e = validate_checksums(&long).unwrap_err().to_string();
        assert!(e.len() < 300, "{e}");
        for s in [
            "\0",
            "version",
            "version \u{1F600}",
            "  ",
            "\n\n\n",
            "version 1.2.3\n  ",
        ] {
            assert!(validate_checksums(s).is_err(), "{s:?}");
        }
        let multibyte = format!("version 1.2.3\n{}  x", "\u{e9}".repeat(40));
        assert!(validate_checksums(&multibyte).is_err());
    }

    /// Serves `responses` (status line + body) one connection at a time on 127.0.0.1 and
    /// returns the request paths it saw.
    fn serve(
        responses: Vec<(&'static str, String)>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let h = std::thread::spawn(move || {
            let mut paths = Vec::new();
            for (status, body) in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                let _ = reader.read_line(&mut line);
                paths.push(line.split_whitespace().nth(1).unwrap_or("").to_string());
                loop {
                    let mut h = String::new();
                    match reader.read_line(&mut h) {
                        Ok(0) | Err(_) => break,
                        Ok(_) if h == "\r\n" => break,
                        Ok(_) => {}
                    }
                }
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                // The client may hang up early (size limit); that is fine.
                let _ = stream.write_all(resp.as_bytes());
            }
            paths
        });
        (format!("http://{addr}/"), h)
    }

    fn with_base<T>(base: &str, f: impl FnOnce() -> T) -> T {
        let _g = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        std::env::set_var(DOWNLOAD_BASE_ENV, base);
        let out = f();
        std::env::remove_var(DOWNLOAD_BASE_ENV);
        out
    }

    #[test]
    fn download_base_default_and_override() {
        let _g = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        std::env::remove_var(DOWNLOAD_BASE_ENV);
        assert_eq!(download_base(), DEFAULT_DOWNLOAD_BASE);
        assert!(DEFAULT_DOWNLOAD_BASE.starts_with("https://"));
        std::env::set_var(DOWNLOAD_BASE_ENV, "  ");
        assert_eq!(download_base(), DEFAULT_DOWNLOAD_BASE);
        std::env::set_var(DOWNLOAD_BASE_ENV, "http://x/y//");
        assert_eq!(download_base(), "http://x/y");
        assert_eq!(
            asset_url("1.2.3", "checksums.txt"),
            "http://x/y/v1.2.3/checksums.txt"
        );
        std::env::remove_var(DOWNLOAD_BASE_ENV);
    }

    #[test]
    fn fetch_checksums_ok_and_normalised() {
        let body = sample("1.2.3");
        let (base, h) = serve(vec![("200 OK", body.trim_end().to_string())]);
        let got = with_base(&base, || fetch_checksums("1.2.3")).unwrap();
        assert_eq!(got, body);
        assert_eq!(h.join().unwrap(), vec!["/v1.2.3/checksums.txt".to_string()]);
    }

    #[test]
    fn fetch_checksums_errors() {
        let (base, h) = serve(vec![
            ("404 Not Found", "nope".into()),
            ("500 Internal Server Error", "boom".into()),
            ("200 OK", sample("9.9.9")),
            ("200 OK", "dev\n".into()),
            ("200 OK", "x".repeat(MAX_CHECKSUMS_BYTES as usize + 10)),
        ]);
        with_base(&base, || {
            assert!(matches!(fetch_checksums("1.2.3"), Err(Error::NotFound(_))));
            assert!(matches!(
                fetch_checksums("1.2.3"),
                Err(Error::Http { status: 500, .. })
            ));
            let e = fetch_checksums("1.2.3").unwrap_err().to_string();
            assert!(e.contains("9.9.9"), "{e}");
            assert!(matches!(fetch_checksums("1.2.3"), Err(Error::Parse { .. })));
            let e = fetch_checksums("1.2.3").unwrap_err().to_string();
            assert!(e.contains("larger than"), "{e}");
        });
        h.join().unwrap();
    }

    #[test]
    fn fetch_checksums_rejects_bad_versions_before_any_request() {
        // Port 1 refuses connections: a request would fail with Network, not Usage.
        with_base("http://127.0.0.1:1", || {
            for v in ["", "v1.2.3", "../1.2.3", "1.2.3/../../x", "1.2"] {
                assert!(matches!(fetch_checksums(v), Err(Error::Usage(_))), "{v}");
            }
            assert!(matches!(fetch_checksums("1.2.3"), Err(Error::Network(_))));
        });
    }
}
