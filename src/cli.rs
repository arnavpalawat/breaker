//! Argument parsing and dispatch (lexopt). OWNER: cli agent (wave 3).
//! Commands are listed in README "Commands" plus internal ones: `hook <event>`,
//! `githook <name> [args]`, `sync [--quiet]`, `plan publish <PNN>`, `lint`, `version`, `join
//! [--git-hooks]`. Every command is non-interactive. Exit codes: 0 ok, 1 error, 2 usage,
//! 3 conflict (claim lost / push rejected). Errors print `breaker: <message>` to stderr.

/// Runs the CLI with `args` (without argv[0]); returns the process exit code.
pub fn run(args: Vec<std::ffi::OsString>) -> i32 {
    let _ = args;
    todo!("cli agent")
}
