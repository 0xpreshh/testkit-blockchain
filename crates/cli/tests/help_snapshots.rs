//! Help output snapshots (#203): the top-level and every subcommand's
//! `--help` must match the committed text in `tests/snapshots/help/`, so a
//! change to a default, a limitation or a flag shows up as a reviewed diff.
//!
//! After an intentional help change, regenerate the snapshots with:
//!
//! ```sh
//! UPDATE_HELP_SNAPSHOTS=1 cargo test -p soroban-testkit-cli --test help_snapshots
//! ```

use std::path::{Path, PathBuf};
use std::process::Command;

/// Every help screen with a snapshot: (snapshot name, arguments).
const CASES: &[(&str, &[&str])] = &[
    ("soroban-testkit", &["--help"]),
    ("soroban-testkit-short", &["-h"]),
    ("coverage", &["coverage", "--help"]),
    ("coverage-short", &["coverage", "-h"]),
    ("limits", &["limits", "--help"]),
    ("limits-short", &["limits", "-h"]),
    ("audit", &["audit", "--help"]),
    ("audit-short", &["audit", "-h"]),
    ("completions", &["completions", "--help"]),
    ("completions-short", &["completions", "-h"]),
];

fn snapshot_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/snapshots/help")
        .join(format!("{name}.txt"))
}

/// Runs the binary and returns its help text, normalized so the snapshot
/// is the same on every platform: `\n` line endings, and the binary named
/// `soroban-testkit` (not `soroban-testkit.exe`).
fn help(args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_soroban-testkit"))
        .args(args)
        .env("NO_COLOR", "1")
        .output()
        .expect("failed to run soroban-testkit");
    assert!(output.status.success(), "{args:?} exited {}", output.status);
    assert!(output.stderr.is_empty(), "{args:?} wrote to stderr");
    String::from_utf8(output.stdout)
        .expect("help is UTF-8")
        .replace("\r\n", "\n")
        .replace("soroban-testkit.exe", "soroban-testkit")
}

#[test]
fn help_output_matches_snapshots() {
    // Only an explicit "1" opts in; unset, empty and "0" keep comparison active.
    let update = std::env::var("UPDATE_HELP_SNAPSHOTS").as_deref() == Ok("1");
    let mut mismatched = Vec::new();

    for (name, args) in CASES {
        let actual = help(args);
        let path = snapshot_path(name);
        if update {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &actual).unwrap();
            continue;
        }
        let expected = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("missing snapshot {}: {err}", path.display()))
            .replace("\r\n", "\n");
        if actual != expected {
            eprintln!(
                "--- {} (snapshot)\n+++ soroban-testkit {}\n{}",
                path.display(),
                args.join(" "),
                line_diff(&expected, &actual)
            );
            mismatched.push(*name);
        }
    }

    assert!(
        mismatched.is_empty(),
        "help output changed for {mismatched:?}; if intended, rerun with \
         UPDATE_HELP_SNAPSHOTS=1 and commit tests/snapshots/help/"
    );
}

/// A line diff based on the longest common subsequence, so an inserted or
/// deleted option shows as one `+`/`-` line instead of pairing every later
/// line with the wrong one (#649). Only changed lines and two lines of
/// unchanged context around them are printed.
fn line_diff(expected: &str, actual: &str) -> String {
    const CONTEXT: usize = 2;
    let expected: Vec<&str> = expected.lines().collect();
    let actual: Vec<&str> = actual.lines().collect();

    // lcs[i][j] is the LCS length of expected[i..] and actual[j..].
    let mut lcs = vec![vec![0usize; actual.len() + 1]; expected.len() + 1];
    for i in (0..expected.len()).rev() {
        for j in (0..actual.len()).rev() {
            lcs[i][j] = if expected[i] == actual[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }

    let mut ops: Vec<(char, &str)> = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < expected.len() && j < actual.len() {
        if expected[i] == actual[j] {
            ops.push((' ', expected[i]));
            i += 1;
            j += 1;
        } else if lcs[i][j + 1] >= lcs[i + 1][j] {
            ops.push(('+', actual[j]));
            j += 1;
        } else {
            ops.push(('-', expected[i]));
            i += 1;
        }
    }
    ops.extend(expected[i..].iter().map(|line| ('-', *line)));
    ops.extend(actual[j..].iter().map(|line| ('+', *line)));

    let mut keep = vec![false; ops.len()];
    for (k, (op, _)) in ops.iter().enumerate() {
        if *op != ' ' {
            let lo = k.saturating_sub(CONTEXT);
            let hi = (k + CONTEXT).min(ops.len() - 1);
            keep[lo..=hi].fill(true);
        }
    }

    let mut diff = String::new();
    for (k, (op, line)) in ops.iter().enumerate() {
        if keep[k] {
            diff.push_str(&format!("{op}{line}\n"));
        }
    }
    diff
}

/// The subcommand names listed under `Commands:` in the top-level help.
fn listed_subcommands() -> Vec<String> {
    help(&["--help"])
        .lines()
        .skip_while(|line| *line != "Commands:")
        .skip(1)
        .take_while(|line| !line.trim().is_empty())
        .filter_map(|line| line.split_whitespace().next().map(str::to_string))
        .filter(|name| name != "help")
        .collect()
}

#[test]
fn every_listed_subcommand_has_a_help_snapshot() {
    let subcommands = listed_subcommands();
    assert_eq!(subcommands, ["coverage", "limits", "audit", "completions"]);
    for name in &subcommands {
        for flag in ["--help", "-h"] {
            assert!(
                CASES.iter().any(|(_, args)| args == &[name.as_str(), flag]),
                "`{name} {flag}` has no snapshot case"
            );
        }
    }
}

#[test]
fn the_internal_probe_command_stays_hidden() {
    assert!(!help(&["--help"]).contains("__limits-probe"));
}

#[test]
fn help_documents_defaults_and_limitations() {
    let top = help(&["--help"]);
    for needle in ["no network access", "EXIT STATUS:", "NO_COLOR"] {
        assert!(
            top.contains(needle),
            "top-level help lacks {needle:?}:\n{top}"
        );
    }

    let coverage = help(&["coverage", "--help"]);
    for needle in [
        "cargo install cargo-llvm-cov",
        "[default: text]",
        "lcov.info",
        "target/llvm-cov/html",
        "Default: no threshold",
    ] {
        assert!(
            coverage.contains(needle),
            "coverage help lacks {needle:?}:\n{coverage}"
        );
    }

    let limits = help(&["limits", "--help"]);
    for needle in [
        "no\nnetwork",
        "16777216",
        "`Vec<Address>`",
        "authorization is mocked",
        "Ledger reads/writes and transaction size are not measured",
    ] {
        let needle_flat = needle.replace('\n', " ");
        assert!(
            limits.contains(needle) || limits.contains(&needle_flat),
            "limits help lacks {needle_flat:?}:\n{limits}"
        );
    }

    let audit = help(&["audit", "--help"]);
    for needle in [
        "not a security product",
        "[default: .]",
        "require_auth",
        "extend_ttl",
        "exit 0 unless --strict",
        "`schema_version` 1",
    ] {
        assert!(
            audit.contains(needle),
            "audit help lacks {needle:?}:\n{audit}"
        );
    }
    assert!(
        !audit.contains("[`"),
        "rustdoc link syntax leaked into help:\n{audit}"
    );
}

#[test]
fn line_diff_shows_one_insertion_with_context() {
    let expected = "a\nb\nc\nd\ne\nf\ng\n";
    let actual = "a\nb\nc\nX\nd\ne\nf\ng\n";
    assert_eq!(line_diff(expected, actual), " b\n c\n+X\n d\n e\n");
}

#[test]
fn line_diff_keeps_a_deleted_option_and_a_trailing_change_visible() {
    let expected = "a\n  --foo\nb\nc\nlast old\n";
    let actual = "a\nb\nc\nlast new\n";
    let diff = line_diff(expected, actual);
    assert!(diff.contains("-  --foo\n"), "{diff}");
    assert!(diff.contains("-last old\n"), "{diff}");
    assert!(diff.contains("+last new\n"), "{diff}");
    assert!(!diff.contains("+b\n") && !diff.contains("+c\n"), "{diff}");
}
