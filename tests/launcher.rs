//! Integration tests for assets/launcher.sh: download, verification, caching and dev mode.
//! Everything runs against a fake release directory served as a `file://` URL; no network,
//! and HOME / XDG_CACHE_HOME point into a temp dir.

#[cfg(windows)]
#[test]
fn launcher_tests_skipped_on_windows() {
    println!("note: launcher.sh tests are skipped on Windows (they need a POSIX sh)");
}

/// Regression: the binary embeds assets/launcher.sh verbatim and writes it into repos, so a
/// checkout that converted it to CRLF (Windows `core.autocrlf=true`) would ship a launcher no
/// sh can run. Runs on every platform, so the Windows CI job catches such a checkout.
#[test]
fn shell_assets_have_lf_line_endings() {
    for (name, body) in [
        ("assets/launcher.sh", include_str!("../assets/launcher.sh")),
        ("install.sh", include_str!("../install.sh")),
    ] {
        assert!(
            !body.contains('\r'),
            "{name} contains CR characters; check out with core.autocrlf=false"
        );
        assert!(body.starts_with("#!/bin/sh\n"), "{name} shebang");
    }
}

#[cfg(unix)]
mod unix {
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output, Stdio};

    use breaker::release::{asset_name, current_target, validate_checksums, TARGETS};

    const VERSION: &str = "0.1.0";
    const LAUNCHER: &str = include_str!("../assets/launcher.sh");
    /// Prints each argument in brackets, then the first line of stdin; exits 3 on `fail`.
    const FAKE_BIN: &str = "#!/bin/sh\n\
        echo \"fake breaker\"\n\
        for a; do echo \"[$a]\"; done\n\
        if IFS= read -r line; then echo \"stdin:$line\"; fi\n\
        [ \"${1:-}\" = fail ] && exit 3\n\
        exit 0\n";

    struct Env {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        launcher: PathBuf,
        release: PathBuf,
        cache: PathBuf,
    }

    fn write_exec(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn sha256(path: &Path) -> String {
        for (cmd, args) in [("sha256sum", vec![]), ("shasum", vec!["-a", "256"])] {
            if let Ok(out) = Command::new(cmd).args(&args).arg(path).output() {
                if out.status.success() {
                    let s = String::from_utf8(out.stdout).unwrap();
                    return s.split_whitespace().next().unwrap().to_string();
                }
            }
        }
        panic!("need sha256sum or shasum to run these tests");
    }

    /// A repo with `.breaker/bin/{breaker,checksums}` and a release dir holding the fake
    /// binary under every target's asset name (so the test doesn't depend on uname).
    fn setup() -> Env {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let launcher = root.join("repo/.breaker/bin/breaker");
        write_exec(&launcher, LAUNCHER);
        let release = root.join("release");
        let dir = release.join(format!("v{VERSION}"));
        let mut sums = format!("version {VERSION}\n");
        for t in TARGETS {
            let p = dir.join(asset_name(t));
            write_exec(&p, FAKE_BIN);
            sums.push_str(&format!("{}  {}\n", sha256(&p), asset_name(t)));
        }
        validate_checksums(&sums).expect("test checksums must match the release format");
        fs::write(launcher.with_file_name("checksums"), sums).unwrap();
        let cache = root.join("cache");
        Env {
            _tmp: tmp,
            root,
            launcher,
            release,
            cache,
        }
    }

    impl Env {
        fn cmd(&self, shell: Option<&str>) -> Command {
            let mut c = match shell {
                Some(sh) => {
                    let mut c = Command::new(sh);
                    c.arg(&self.launcher);
                    c
                }
                None => Command::new(&self.launcher),
            };
            self.base_env(&mut c);
            c
        }

        /// A clean environment: no user HOME, cache in the temp dir, releases from file://.
        fn base_env(&self, c: &mut Command) {
            c.env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin")
                .env("HOME", self.root.join("home"))
                .env("XDG_CACHE_HOME", &self.cache)
                .env(
                    "BREAKER_DOWNLOAD_BASE",
                    format!("file://{}", self.release.display()),
                );
        }

        fn run(&self, c: &mut Command, args: &[&str], stdin: &str) -> Output {
            let mut child = c
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(stdin.as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        }

        fn checksums(&self) -> PathBuf {
            self.launcher.with_file_name("checksums")
        }

        /// Every regular file under the cache, relative to it.
        fn cached_files(&self) -> Vec<PathBuf> {
            let mut out = Vec::new();
            let mut stack = vec![self.cache.clone()];
            while let Some(d) = stack.pop() {
                let Ok(rd) = fs::read_dir(&d) else { continue };
                for e in rd {
                    let p = e.unwrap().path();
                    if p.is_dir() {
                        stack.push(p);
                    } else {
                        out.push(p.strip_prefix(&self.cache).unwrap().to_path_buf());
                    }
                }
            }
            out
        }
    }

    fn text(b: &[u8]) -> String {
        String::from_utf8_lossy(b).into_owned()
    }

    fn shells() -> Vec<Option<&'static str>> {
        let mut v = vec![None];
        for sh in ["/bin/sh", "/bin/dash", "/bin/bash"] {
            if Path::new(sh).exists() {
                v.push(Some(sh));
            }
        }
        v
    }

    #[test]
    fn downloads_verifies_execs_then_uses_cache_offline() {
        for shell in shells() {
            let env = setup();
            let out = env.run(&mut env.cmd(shell), &["a", "b c", ""], "hello\n");
            let (so, se) = (text(&out.stdout), text(&out.stderr));
            assert!(out.status.success(), "{shell:?}: {se}");
            assert_eq!(
                so, "fake breaker\n[a]\n[b c]\n[]\nstdin:hello\n",
                "{shell:?}"
            );
            assert!(se.contains("downloading v0.1.0"), "{se}");

            let files = env.cached_files();
            assert_eq!(files.len(), 1, "{files:?}");
            let f = &files[0];
            assert!(f.starts_with(Path::new("breaker").join(VERSION)), "{f:?}");
            let name = f.file_name().unwrap().to_str().unwrap();
            assert!(name.starts_with("breaker-"), "{name}");
            if breaker::release::is_supported(current_target()) {
                assert_eq!(name, asset_name(current_target()));
            }

            // Second run: no release dir at all, served from the cache, no download.
            fs::remove_dir_all(&env.release).unwrap();
            let out = env.run(&mut env.cmd(shell), &["fail"], "");
            assert_eq!(out.status.code(), Some(3), "exit code passes through");
            assert_eq!(text(&out.stdout), "fake breaker\n[fail]\n");
            assert_eq!(text(&out.stderr), "", "cached path is silent");
        }
    }

    /// Rewrites the repo's checksums so this host's entry is the last line and the file has no
    /// final newline (both allowed by validate_checksums). Returns the new contents.
    fn host_entry_last_without_newline(env: &Env) -> String {
        let sums = fs::read_to_string(env.checksums()).unwrap();
        let mut lines: Vec<&str> = sums.lines().collect();
        let host = format!("  {}", asset_name(current_target()));
        let i = lines.iter().position(|l| l.ends_with(&host));
        if let Some(i) = i {
            let l = lines.remove(i);
            lines.push(l);
        }
        let out = lines.join("\n");
        assert!(!out.ends_with('\n'));
        validate_checksums(&out).expect("no final newline is valid");
        fs::write(env.checksums(), &out).unwrap();
        out
    }

    #[test]
    fn accepts_checksums_without_final_newline() {
        // Regression: `while read` dropped an unterminated last line, so a valid file whose
        // last entry was this host's (e.g. windows-x86_64.exe, last in releases) was rejected.
        for shell in shells() {
            let env = setup();
            host_entry_last_without_newline(&env);
            let out = env.run(&mut env.cmd(shell), &["x"], "");
            assert!(out.status.success(), "{shell:?}: {}", text(&out.stderr));
            assert_eq!(text(&out.stdout), "fake breaker\n[x]\n");
        }
        // Dev mode with no newline at all.
        let env = setup();
        fs::write(env.checksums(), "dev").unwrap();
        let fake = env.root.join("dev-bin");
        write_exec(&fake, FAKE_BIN);
        let mut c = env.cmd(None);
        c.env("BREAKER_BIN", &fake);
        let out = env.run(&mut c, &["d"], "");
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(text(&out.stdout), "fake breaker\n[d]\n");
    }

    #[test]
    fn refuses_a_tampered_binary() {
        let env = setup();
        for t in TARGETS {
            let p = env.release.join(format!("v{VERSION}")).join(asset_name(t));
            let mut s = fs::read_to_string(&p).unwrap();
            s.push_str("echo pwned\n");
            fs::write(&p, s).unwrap();
        }
        let out = env.run(&mut env.cmd(None), &[], "");
        assert!(!out.status.success());
        assert_eq!(text(&out.stdout), "", "tampered binary must not run");
        assert!(
            text(&out.stderr).contains("checksum mismatch"),
            "{}",
            text(&out.stderr)
        );
        assert!(env.cached_files().is_empty(), "{:?}", env.cached_files());
    }

    #[test]
    fn fails_fast_when_the_release_is_missing() {
        let env = setup();
        fs::remove_dir_all(&env.release).unwrap();
        let out = env.run(&mut env.cmd(None), &[], "");
        assert!(!out.status.success());
        assert!(
            text(&out.stderr).contains("download failed"),
            "{}",
            text(&out.stderr)
        );
        assert!(env.cached_files().is_empty());
    }

    #[test]
    fn a_wrong_hash_in_the_cache_path_is_not_reused_for_other_checksums() {
        // Cache entries are keyed by version and expected hash, so a repo pinning a
        // different hash never runs a binary verified for another one.
        let env = setup();
        assert!(env.run(&mut env.cmd(None), &[], "").status.success());
        let sums = fs::read_to_string(env.checksums()).unwrap();
        let other: String = sums
            .lines()
            .map(|l| match l.split_once("  ") {
                Some((_, name)) => format!("{}  {name}\n", "0".repeat(64)),
                None => format!("{l}\n"),
            })
            .collect();
        fs::write(env.checksums(), other).unwrap();
        let out = env.run(&mut env.cmd(None), &[], "");
        assert!(!out.status.success());
        assert!(text(&out.stderr).contains("checksum mismatch"));
        assert_eq!(text(&out.stdout), "");
    }

    #[test]
    fn rejects_malformed_checksums() {
        for (body, needle) in [
            ("", "first line"),
            ("garbage\n", "first line"),
            ("version ../../x\n", "bad version"),
            ("version 1.0.0;rm\n", "bad version"),
            ("version \n", "first line"),
            ("version 0.1.0\n", "no valid sha256"),
            (
                "version 0.1.0\nzz  breaker-darwin-arm64\nzz  breaker-darwin-x86_64\nzz  breaker-linux-arm64\nzz  breaker-linux-x86_64\n",
                "no valid sha256",
            ),
        ] {
            let env = setup();
            fs::write(env.checksums(), body).unwrap();
            let out = env.run(&mut env.cmd(None), &[], "");
            assert!(!out.status.success(), "{body:?}");
            assert_eq!(text(&out.stdout), "", "{body:?}");
            let se = text(&out.stderr);
            assert!(se.contains(needle), "{body:?}: {se}");
        }
        let env = setup();
        fs::remove_file(env.checksums()).unwrap();
        let out = env.run(&mut env.cmd(None), &[], "");
        assert!(!out.status.success());
        assert!(text(&out.stderr).contains("cannot read"));
    }

    #[test]
    fn dev_mode_uses_breaker_bin() {
        let env = setup();
        fs::write(env.checksums(), "dev\n").unwrap();
        let bin = env.root.join("devbin/my-breaker");
        write_exec(&bin, FAKE_BIN);
        let mut c = env.cmd(None);
        c.env("BREAKER_BIN", &bin);
        let out = env.run(&mut c, &["x y"], "in\n");
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(text(&out.stdout), "fake breaker\n[x y]\nstdin:in\n");
        assert!(env.cached_files().is_empty());
    }

    #[test]
    fn dev_mode_finds_breaker_on_path_but_never_a_launcher() {
        let env = setup();
        fs::write(env.checksums(), "dev\n").unwrap();
        // Another repo's launcher on PATH must be skipped (it would loop back to us).
        let other = env.root.join("other/.breaker/bin");
        write_exec(&other.join("breaker"), LAUNCHER);
        fs::write(other.join("checksums"), "dev\n").unwrap();
        let launcher_dir = env.launcher.parent().unwrap().to_path_buf();
        let path_base = "/usr/bin:/bin";

        let mut c = env.cmd(None);
        c.env(
            "PATH",
            format!("{}:{}:{path_base}", launcher_dir.display(), other.display()),
        );
        let out = env.run(&mut c, &[], "");
        assert!(!out.status.success());
        assert!(
            text(&out.stderr).contains("BREAKER_BIN"),
            "{}",
            text(&out.stderr)
        );

        let real = env.root.join("realbin");
        write_exec(&real.join("breaker"), FAKE_BIN);
        let mut c = env.cmd(None);
        c.env(
            "PATH",
            format!(
                "{}:{}:{}:{path_base}",
                launcher_dir.display(),
                other.display(),
                real.display()
            ),
        );
        let out = env.run(&mut c, &["ok"], "");
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(text(&out.stdout), "fake breaker\n[ok]\n");
    }

    // ---- install.sh (same release layout, plus checksums.txt) ----

    const INSTALL: &str = include_str!("../install.sh");

    impl Env {
        fn publish_checksums(&self) {
            let sums = fs::read_to_string(self.checksums()).unwrap();
            fs::write(self.release.join(format!("v{VERSION}/checksums.txt")), sums).unwrap();
        }

        /// Runs install.sh the way `curl ... | sh` does: the script on stdin.
        fn install(&self, extra: &[(&str, &str)]) -> Output {
            let mut c = Command::new("/bin/sh");
            c.arg("-s");
            self.base_env(&mut c);
            c.env("BREAKER_PREFIX", self.prefix());
            for (k, v) in extra {
                c.env(k, v);
            }
            self.run(&mut c, &[], INSTALL)
        }

        fn prefix(&self) -> PathBuf {
            self.root.join("prefix/bin")
        }
    }

    #[test]
    fn install_verifies_and_installs_only_the_binary() {
        let env = setup();
        env.publish_checksums();
        let out = env.install(&[("BREAKER_VERSION", "v0.1.0")]);
        let se = text(&out.stderr);
        assert!(out.status.success(), "{se}");
        let dest = env.prefix().join("breaker");
        assert_eq!(fs::read_to_string(&dest).unwrap(), FAKE_BIN);
        assert_eq!(
            fs::metadata(&dest).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(se.contains("not on your PATH"), "{se}");
        assert!(se.contains("export PATH="), "{se}");
        let names: Vec<_> = fs::read_dir(env.prefix())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("breaker")]);
        assert!(!env.root.join("home").exists(), "HOME must be untouched");
        let run = Command::new(&dest).arg("hi").output().unwrap();
        assert_eq!(text(&run.stdout), "fake breaker\n[hi]\n");

        // Already on PATH: no hint.
        let path = format!("{}:/usr/bin:/bin", env.prefix().display());
        let out = env.install(&[("BREAKER_VERSION", "0.1.0"), ("PATH", &path)]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert!(!text(&out.stderr).contains("not on your PATH"));
    }

    #[test]
    fn install_accepts_checksums_without_final_newline() {
        let env = setup();
        let sums = host_entry_last_without_newline(&env);
        fs::write(env.release.join(format!("v{VERSION}/checksums.txt")), sums).unwrap();
        let out = env.install(&[("BREAKER_VERSION", VERSION)]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(
            fs::read_to_string(env.prefix().join("breaker")).unwrap(),
            FAKE_BIN
        );
    }

    #[test]
    fn install_refuses_bad_downloads() {
        // Tampered binary.
        let env = setup();
        env.publish_checksums();
        for t in TARGETS {
            let p = env.release.join(format!("v{VERSION}")).join(asset_name(t));
            fs::write(&p, "#!/bin/sh\necho pwned\n").unwrap();
        }
        let out = env.install(&[("BREAKER_VERSION", VERSION)]);
        assert!(!out.status.success());
        assert!(text(&out.stderr).contains("checksum mismatch"));
        assert!(!env.prefix().join("breaker").exists());

        // checksums.txt for another version.
        let env = setup();
        let sums = fs::read_to_string(env.checksums()).unwrap();
        fs::write(
            env.release.join(format!("v{VERSION}/checksums.txt")),
            sums.replace("version 0.1.0", "version 9.9.9"),
        )
        .unwrap();
        let out = env.install(&[("BREAKER_VERSION", VERSION)]);
        assert!(!out.status.success());
        assert!(text(&out.stderr).contains("not for v0.1.0"));
        assert!(!env.prefix().exists());

        // Missing release, hostile version, and no version with a custom base.
        let env = setup();
        for (version, needle) in [
            ("1.2.3", "cannot download checksums"),
            ("../../x", "invalid version"),
            ("1.0;rm -rf /", "invalid version"),
            ("", "set BREAKER_VERSION"),
        ] {
            let out = env.install(&[("BREAKER_VERSION", version)]);
            assert!(!out.status.success(), "{version}");
            let se = text(&out.stderr);
            assert!(se.contains(needle), "{version}: {se}");
            assert!(!env.prefix().exists());
        }
    }
}
