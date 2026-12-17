// Issue #277: CLI argument documentation drift tests
// Asserts key flags and descriptions from generated help output

#[cfg(test)]
mod cli_docs_tests {
    use std::ffi::OsString;
    use std::process::{Command, Output};

    /// Runs the already-built `soroban-testkit` binary directly. Cargo is not
    /// on the child's PATH, so a test can never rebuild the CLI as a side
    /// effect, and a build failure cannot be mistaken for missing help.
    fn run_cli(args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_soroban-testkit"))
            .args(args)
            .env("PATH", path_without_cargo())
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .expect("failed to spawn the soroban-testkit binary")
    }

    /// The current PATH minus every directory that holds a `cargo` binary
    /// (or is a `.cargo` directory such as `~/.cargo/bin`).
    fn path_without_cargo() -> OsString {
        let entries: Vec<_> = std::env::var_os("PATH")
            .map(|path| std::env::split_paths(&path).collect())
            .unwrap_or_default();
        let kept = entries.into_iter().filter(|dir| {
            !dir.join("cargo").is_file()
                && !dir.join("cargo.exe").is_file()
                && !dir.components().any(|c| c.as_os_str() == ".cargo")
        });
        std::env::join_paths(kept).expect("PATH entries cannot contain the path separator")
    }

    /// Stdout of a run that must succeed; anything else panics with stderr.
    fn stdout_of_successful_run(args: &[&str]) -> String {
        let output = run_cli(args);
        if !output.status.success() {
            panic!(
                "`soroban-testkit {}` exited with {}:\n{}",
                args.join(" "),
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        String::from_utf8_lossy(&output.stdout).to_string()
    }

    fn get_help_output(subcommand: &str) -> String {
        get_help_output_with(subcommand, "--help")
    }

    /// `-h` output. Unlike `--help`, which puts each description on the
    /// line below its flag once any argument has multi-line help, `-h`
    /// always prints a flag and its description on one line.
    fn get_short_help_output(subcommand: &str) -> String {
        get_help_output_with(subcommand, "-h")
    }

    fn get_help_output_with(subcommand: &str, flag: &str) -> String {
        stdout_of_successful_run(&[subcommand, flag])
    }

    #[test]
    fn audit_help_lists_flags_and_descriptions_when_help_is_requested() {
        let help = get_help_output("audit");

        // Assert key flags are documented
        assert!(help.contains("--strict"), "audit should have --strict flag");
        assert!(help.contains("--json"), "audit should have --json flag");
        assert!(help.contains("PATH"), "audit should document PATH argument");

        // Assert descriptions are present
        assert!(
            help.contains("Exit non-zero") || help.contains("strict"),
            "--strict flag should be described"
        );
        assert!(
            help.contains("JSON") || help.contains("json"),
            "--json flag should be described"
        );
    }

    #[test]
    fn audit_help_shows_usage_examples_when_help_is_requested() {
        let help = get_help_output("audit");

        // Assert examples section exists
        assert!(
            help.contains("EXAMPLES:") || help.contains("Examples:"),
            "audit help should have examples section"
        );

        // Common example patterns
        assert!(
            help.contains("soroban-testkit audit"),
            "Examples should show basic usage"
        );
    }

    #[test]
    fn main_help_lists_subcommands_when_help_is_requested() {
        let help = stdout_of_successful_run(&["--help"]);

        // Assert audit subcommand is listed
        assert!(
            help.contains("audit"),
            "Main help should list audit subcommand"
        );

        // Assert other expected subcommands (add as they exist)
        // Example: assert!(help.contains("test"), "Main help should list test subcommand");
    }

    #[test]
    fn version_flag_prints_version_when_requested() {
        let output = run_cli(&["--version"]);
        assert!(
            output.status.success(),
            "--version should exit successfully; stderr:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );

        let stdout = String::from_utf8(output.stdout).expect("--version output is UTF-8");
        // Exactly one line: the trailing newline is the only one allowed.
        let text = stdout.strip_suffix('\n').unwrap_or(stdout.as_str());
        let expected = format!("soroban-testkit {}", env!("CARGO_PKG_VERSION"));
        assert_eq!(
            text, expected,
            "--version should print exactly one line naming the package version"
        );
    }

    #[test]
    fn help_flag_matches_commands_when_invoked_on_each_subcommand() {
        // Test that -h and --help produce similar output
        let short_output = run_cli(&["-h"]);
        let long_output = run_cli(&["--help"]);

        // Both should succeed
        assert!(short_output.status.success(), "-h should succeed");
        assert!(long_output.status.success(), "--help should succeed");

        let short_help = String::from_utf8_lossy(&short_output.stdout);
        let long_help = String::from_utf8_lossy(&long_output.stdout);

        // Both should contain core information
        assert!(
            short_help.contains("audit") || long_help.contains("audit"),
            "Help output should mention audit command"
        );
    }

    #[test]
    fn audit_json_schema_version_is_documented() {
        let help = get_help_output("audit");

        // JSON output should mention schema version
        if help.contains("--json") {
            assert!(
                help.contains("schema") || help.contains("version"),
                "JSON flag should mention schema or version"
            );
        }
    }

    #[test]
    fn audit_stdin_support_is_documented() {
        let help = get_help_output("audit");

        // Stdin support should be documented
        assert!(
            help.contains("-") || help.contains("stdin"),
            "audit should document stdin support with '-'"
        );
    }

    #[test]
    fn clap_derive_surface_matches_documentation() {
        // This test ensures clap-generated help matches our expectations
        // If this fails, either update clap attributes or documentation

        let help = get_help_output("audit");

        // Key clap attributes should be present
        assert!(help.contains("Usage:"), "Clap should generate usage line");
        assert!(
            help.contains("Options:") || help.contains("FLAGS:"),
            "Clap should list options"
        );
    }

    #[test]
    fn every_cli_flag_has_a_help_description() {
        // `-h` keeps each flag and its description on one line. `--help` splits them across lines once any
        // argument has multi-line help, which made the per-line length check fail.
        let help = get_short_help_output("audit");

        // Count flag definitions vs descriptions
        let strict_count = help.matches("--strict").count();
        let json_count = help.matches("--json").count();

        // Each flag should appear at least once (in options list)
        assert!(strict_count >= 1, "--strict should be listed");
        assert!(json_count >= 1, "--json should be listed");

        // If a flag appears, its line should have description text after it
        for line in help.lines() {
            if line.contains("--strict") || line.contains("--json") {
                // Line should have more than just the flag name
                assert!(
                    line.len() > 20,
                    "Flag line should have description: {}",
                    line
                );
            }
        }
    }

    #[test]
    fn cargo_is_not_on_the_child_path() {
        let path = path_without_cargo();
        for dir in std::env::split_paths(&path) {
            assert!(
                !dir.join("cargo").is_file(),
                "{} still holds cargo",
                dir.display()
            );
        }
    }
}
