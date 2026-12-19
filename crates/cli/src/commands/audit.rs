use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use clap::{Args, ValueEnum};
use proc_macro2::{LineColumn, Span};
use syn::visit::{self, Visit};
use syn::{
    Attribute, BinOp, Block, Expr, FnArg, ImplItemFn, Item, ItemFn, ItemImpl, ItemMod, Local,
    Pat, Signature, Type, Visibility,
};
use walkdir::{self, WalkDir};

use super::output::Output;
use super::CliError;

/// Arguments for `soroban-testkit audit`.
#[derive(Args)]
#[command(after_help = "EXAMPLES:\n    \
    soroban-testkit audit ./src\n    \
    soroban-testkit audit ./src --strict\n    \
    soroban-testkit audit ./src --rule missing-require-auth --rule missing-ttl-bump\n    \
    soroban-testkit audit ./src --exclude-rule unchecked-i128-arithmetic\n    \
    soroban-testkit audit . --exclude target --exclude '**/generated/**'\n    \
    soroban-testkit audit . --include 'contracts/**' --exclude '*_test.rs'\n    \
    soroban-testkit audit ./src --json | jq '.findings'")]
pub struct AuditArgs {
    /// Directory or .rs file to audit; directories are scanned recursively
    /// for .rs files. Pass `-` to read a single source file from stdin
    /// (for editor integrations that audit unsaved buffers)
    #[arg(value_name = "PATH", default_value = ".", verbatim_doc_comment)]
    path: PathBuf,
    /// Exit 1 if any findings are reported, or 2 if a file failed to parse.
    /// Without it, findings are printed and the command still exits 0
    #[arg(long, verbatim_doc_comment)]
    strict: bool,
    /// Print findings as a JSON document (`schema_version` 1) on stdout
    /// instead of text
    #[arg(long, verbatim_doc_comment)]
    json: bool,
    /// Run only this rule (repeatable, or comma-separated). Every rule
    /// named is run; rules not named are skipped. Without --rule, all
    /// rules run
    #[arg(
        long = "rule",
        value_name = "RULE",
        value_enum,
        value_delimiter = ',',
        verbatim_doc_comment
    )]
    rules: Vec<Rule>,
    /// Skip this rule (repeatable, or comma-separated). Applied after
    /// --rule; naming a rule in both is an error
    #[arg(
        long = "exclude-rule",
        value_name = "RULE",
        value_enum,
        value_delimiter = ',',
        verbatim_doc_comment
    )]
    exclude_rules: Vec<Rule>,
    /// Audit only .rs files matching this glob (repeatable, or
    /// comma-separated). Globs match paths relative to PATH with `/`
    /// separators: `*` and `?` stay within one path segment, `**` spans
    /// any number of segments, and a glob without `/` matches a file or
    /// directory name at any depth. A file also matches when one of its
    /// parent directories does. Without --include, every .rs file is
    /// audited
    #[arg(
        long = "include",
        value_name = "GLOB",
        value_delimiter = ',',
        verbatim_doc_comment
    )]
    include: Vec<String>,
    /// Skip .rs files and directories matching this glob (repeatable, or
    /// comma-separated), e.g. generated or vendored code. Same syntax as
    /// --include and applied after it; skipped directories are not read
    #[arg(
        long = "exclude",
        value_name = "GLOB",
        value_delimiter = ',',
        verbatim_doc_comment
    )]
    exclude: Vec<String>,
    /// Display-only path reported for findings when PATH is `-`. Never
    /// opened on the filesystem. Rejected for filesystem input
    #[arg(long = "stdin-name", value_name = "NAME", verbatim_doc_comment)]
    stdin_name: Option<String>,
    /// List built-in audit rules and their IDs, then exit. Reads no
    /// source files and works in an empty directory
    #[arg(long = "list-rules", verbatim_doc_comment)]
    list_rules: bool,
    /// List the .rs files the audit would read, one root-relative path
    /// per line, then exit. Applies --include and --exclude. Reads no
    /// source and reports no findings. Needs a directory PATH, not stdin
    #[arg(long = "list-files", verbatim_doc_comment)]
    list_files: bool,
}

/// The audit rules, by the ID each finding reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, ValueEnum)]
pub enum Rule {
    /// An entry point's Address parameter that is never checked with require_auth
    MissingRequireAuth,
    /// Raw `+ - * /` on an i128 value
    UncheckedI128Arithmetic,
    /// A persistent/temporary storage read with no extend_ttl
    MissingTtlBump,
    /// A persistent/temporary storage get unwrapped directly
    UncheckedStorageUnwrap,
    /// A checked_ arithmetic result discarded as a statement
    UnusedCheckedArithmetic,
    /// A direct `env.events().publish(...)` call, the legacy SDK event API
    LegacyEventPublish,
}

impl Rule {
    const ALL: [Rule; 5] = [
        Rule::MissingRequireAuth,
        Rule::UncheckedI128Arithmetic,
        Rule::MissingTtlBump,
        Rule::UncheckedStorageUnwrap,
        Rule::UnusedCheckedArithmetic,
    ];

    /// Rules outside [`Rule::ALL`]: they run only when named with --rule,
    /// so the default run is the same as before they existed.
    const OPT_IN: [Rule; 1] = [Rule::LegacyEventPublish];

    /// The rule ID used in findings and accepted by --rule/--exclude-rule.
    pub fn id(self) -> &'static str {
        match self {
            Rule::MissingRequireAuth => "missing-require-auth",
            Rule::UncheckedI128Arithmetic => "unchecked-i128-arithmetic",
            Rule::MissingTtlBump => "missing-ttl-bump",
            Rule::UncheckedStorageUnwrap => "unchecked-storage-unwrap",
            Rule::UnusedCheckedArithmetic => "unused-checked-arithmetic",
            Rule::LegacyEventPublish => "legacy-event-publish",
        }
    }

    /// Concise description used by `--list-rules`.
    pub fn description(self) -> &'static str {
        match self {
            Rule::MissingRequireAuth => {
                "An entry point's Address parameter that is never checked with require_auth"
            }
            Rule::UncheckedI128Arithmetic => "Raw `+ - * /` on an i128 value",
            Rule::MissingTtlBump => "A persistent/temporary storage read with no extend_ttl",
            Rule::UncheckedStorageUnwrap => "A persistent/temporary storage get unwrapped directly",
            Rule::UnusedCheckedArithmetic => {
                "A checked_ arithmetic result discarded as a statement"
            }
            Rule::LegacyEventPublish => {
                "A direct `env.events().publish(...)` call, the legacy SDK event API"
            }
        }
    }
}

/// Resolves `--rule` and `--exclude-rule` into the rules to run, in the
/// fixed order of [`Rule::ALL`]. Selecting rules never hides findings of
/// another selected rule: every rule in the result is fully evaluated, and
/// the filter only decides which rules run, not which findings are kept.
///
/// Contradictory flags are usage errors, so the message is returned for
/// [`usage_error`] to report like any other clap argument error (exit 2).
fn selected_rules(include: &[Rule], exclude: &[Rule]) -> Result<Vec<Rule>, String> {
    if let Some(rule) = include.iter().find(|rule| exclude.contains(rule)) {
        return Err(format!(
            "rule `{}` is both selected with --rule and skipped with --exclude-rule; \
             pass it to only one of them",
            rule.id()
        ));
    }
    let rules: Vec<Rule> = Rule::ALL
        .into_iter()
        .chain(Rule::OPT_IN)
        .filter(|rule| {
            if include.is_empty() {
                !Rule::OPT_IN.contains(rule)
            } else {
                include.contains(rule)
            }
        })
        .filter(|rule| !exclude.contains(rule))
        .collect();
    if rules.is_empty() {
        return Err(
            "--exclude-rule skips every rule, so there is nothing to audit; \
                    leave at least one rule enabled"
                .to_string(),
        );
    }
    Ok(rules)
}

/// `--include` / `--exclude` path globs (#142), matched against the same
/// root-relative, `/`-separated paths findings are reported under.
///
/// Syntax, kept deliberately small and dependency-free:
/// - `*` matches any run of characters within one path segment, `?` exactly
///   one character, and `**` as a whole segment any number of segments
///   (including none);
/// - a glob without `/` matches a file or directory name at any depth, like
///   a `.gitignore` entry (`generated`, `*_pb.rs`);
/// - a glob with `/` is anchored at the audited root (`src/gen/**`); a
///   leading `./` or `/` and a trailing `/` are ignored, and `\` is read as
///   `/` so Windows-style globs work;
/// - a path matches when the glob matches it or any of its parent
///   directories, so `--exclude vendor` skips everything under `vendor/`.
///
/// A file is audited when it matches some `--include` glob (or none were
/// given) and no `--exclude` glob.
#[derive(Debug, Default)]
struct PathFilter {
    include: Vec<Vec<String>>,
    exclude: Vec<Vec<String>>,
}

impl PathFilter {
    fn new(include: &[String], exclude: &[String]) -> Result<Self, String> {
        let parse = |flag: &str, globs: &[String]| -> Result<Vec<Vec<String>>, String> {
            globs
                .iter()
                .map(|glob| {
                    let normalized = glob.replace('\\', "/");
                    let trimmed = normalized
                        .trim_start_matches("./")
                        .trim_start_matches('/')
                        .trim_end_matches('/');
                    if trimmed.is_empty() {
                        return Err(format!(
                            "{flag} {} is empty; pass a glob such as `target` or `src/generated/**`",
                            super::quote(glob)
                        ));
                    }
                    let mut segments: Vec<String> = trimmed
                        .split('/')
                        .filter(|segment| !segment.is_empty() && *segment != ".")
                        .map(str::to_string)
                        .collect();
                    if segments.is_empty() {
                        return Err(format!(
                            "{flag} {} normalizes to no path components; pass a glob such as `target` or `src/generated/**`",
                            super::quote(glob)
                        ));
                    }
                    // No `/`: match the name at any depth.
                    if segments.len() == 1 && segments[0] != "**" {
                        segments.insert(0, "**".to_string());
                    }
                    Ok(segments)
                })
                .collect()
        };
        Ok(PathFilter {
            include: parse("--include", include)?,
            exclude: parse("--exclude", exclude)?,
        })
    }

    fn is_active(&self) -> bool {
        !self.include.is_empty() || !self.exclude.is_empty()
    }

    /// Whether `path` (or one of its parent directories) matches an
    /// `--exclude` glob.
    fn excludes(&self, path: &str) -> bool {
        self.exclude
            .iter()
            .any(|glob| matches_path_or_parent(glob, path))
    }

    /// Whether the file at `path` should be audited.
    fn selects(&self, path: &str) -> bool {
        (self.include.is_empty()
            || self
                .include
                .iter()
                .any(|glob| matches_path_or_parent(glob, path)))
            && !self.excludes(path)
    }
}

fn matches_path_or_parent(glob: &[String], path: &str) -> bool {
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    (1..=segments.len()).any(|len| match_segments(glob, &segments[..len]))
}

fn match_segments(glob: &[String], path: &[&str]) -> bool {
    match glob.split_first() {
        None => path.is_empty(),
        Some((first, rest)) if first == "**" => {
            (0..=path.len()).any(|skip| match_segments(rest, &path[skip..]))
        }
        Some((first, rest)) => path.split_first().is_some_and(|(head, tail)| {
            match_segment(first.as_bytes(), head.as_bytes()) && match_segments(rest, tail)
        }),
    }
}

/// `*` and `?` within a single segment. `?` matches one Unicode scalar
/// (its whole UTF-8 sequence), and `*` only stops at character boundaries,
/// so a multibyte filename is never split. Other glob bytes are compared
/// literally; globs are expected to be ASCII.
///
/// Iterative with a single backtrack point (the most recent `*`), so the work
/// is bounded by `glob.len() * name.len()` however many stars the glob has.
/// A recursive matcher re-explores the same suffixes for every star and is
/// exponential on patterns like `*a*a*a*b` against a long run of `a`s (#632).
fn match_segment(glob: &[u8], name: &[u8]) -> bool {
    let (mut g, mut n) = (0, 0);
    // (glob index just after the last `*`, name index where that `*` began)
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        match glob.get(g) {
            Some(b'*') => {
                star = Some((g + 1, n));
                g += 1;
            }
            Some(b'?') => {
                n += utf8_char_len(name[n]).min(name.len() - n);
                g += 1;
            }
            Some(&c) if c == name[n] => {
                g += 1;
                n += 1;
            }
            _ => match star {
                // Let the last `*` absorb one more whole character and retry.
                Some((resume, from)) => {
                    let len = utf8_char_len(name[from]).min(name.len() - from);
                    star = Some((resume, from + len));
                    g = resume;
                    n = from + len;
                }
                None => return false,
            },
        }
    }
    glob[g..].iter().all(|&c| c == b'*')
}

/// Byte length of the UTF-8 sequence that starts with `first`. Continuation
/// or invalid leading bytes count as one byte.
fn utf8_char_len(first: u8) -> usize {
    match first {
        0xF0..=0xF7 => 4,
        0xE0..=0xEF => 3,
        0xC0..=0xDF => 2,
        _ => 1,
    }
}

/// Exits with clap's usage-error format and status 2, as for an unknown
/// flag, honouring --no-color / NO_COLOR like the rest of the CLI.
fn usage_error(message: String) -> ! {
    use clap::CommandFactory;
    let mut command = super::Cli::command();
    if super::output::no_color_requested(std::env::args_os()) {
        command = command.color(clap::ColorChoice::Never);
    }
    command.build();
    command
        .find_subcommand_mut("audit")
        .expect("audit is a subcommand")
        .error(clap::error::ErrorKind::ArgumentConflict, message)
        .exit()
}

/// Version of the `audit --json` document shape. Bump it on any breaking
/// change: a removed or renamed field, or a changed type or meaning.
/// Adding a new field is not breaking and keeps the same version.
const AUDIT_JSON_SCHEMA_VERSION: u32 = 1;

/// The bounded claim every non-quiet `audit` run ends with, including a
/// clean one: an empty result is not a security guarantee.
const DISCLAIMER: &str = "soroban-testkit audit is a linter with three heuristics, not a security \
                          product — a missing finding is not a security guarantee.";

/// A `.rs` file that was not audited because it is not valid Rust syntax
/// (#144). Reported with the parser's position and message instead of being
/// dropped silently, so a clean result never hides an unaudited file.
#[derive(Debug, PartialEq)]
struct Skipped {
    /// Same form as [`Finding::file`].
    file: String,
    /// 1-based line of the parse error.
    line: usize,
    /// 1-based column of the parse error.
    column: usize,
    message: String,
}

/// Exit status for `audit` when its input could not be audited: a PATH that is
/// missing or unreadable, or, with `--strict`, a file that fails to parse. See
/// `EXIT STATUS` in `--help`.
pub const INVALID_INPUT_EXIT_CODE: i32 = 2;

/// How an `audit` run that read its input ended. Invalid input is an error,
/// not a status (see [`run`]).
#[derive(Debug, PartialEq, Eq)]
pub enum AuditStatus {
    /// The scan completed. Findings, if any, do not fail the run unless
    /// `--strict` is passed.
    Pass,
    /// `--strict` was passed and this many findings were reported.
    StrictFindings(usize),
}

#[derive(Debug)]
struct Finding {
    /// See [`finding_path`].
    file: String,
    line: usize,
    /// One-based column of the operator, for arithmetic findings (#638)
    column: Option<usize>,
    rule: &'static str,
    severity: &'static str,
    message: String,
}

/// Static checks over a contract crate. **Not a security product** — a
/// linter with three heuristics, each independently useful and each
/// capable of missing real bugs or flagging non-bugs. The absence of a
/// finding here is never a security guarantee.
///
/// 1. Contract entry points taking an `Address` parameter (including references,
///    fully qualified paths like `soroban_sdk::Address`, and type or import
///    aliases) that never call `require_auth` on that parameter (or a local
///    alias of it) in the function body, or in delegated helper functions. An
///    entry point is a `pub fn` in an `impl` block marked `#[contractimpl]`, or
///    any fn of a `#[contractimpl]` trait impl; free functions and helper `impl`s
///    are not entry points (see [`EntryPoints`]). Intentional open entry points
///    can suppress this rule with `#[allow(soroban_testkit::missing_require_auth)]`
///    (or `#[allow(missing_require_auth)]`).
/// 2. Arithmetic (`+ - * / %`, unary `-`, compound assignment, and raw
///    arithmetic method calls) on an `i128`-typed binding (following references
///    and simple aliases), done outside a `checked_`/`saturating_`/`wrapping_`
///    call. The finding points at the operator's line, so multiline expressions
///    identify the exact arithmetic source location.
/// 3. A `.persistent()`/`.temporary()` storage read with no
///    `.extend_ttl(` call anywhere in the same function.
///
/// Finding paths are relative to the audited `PATH` and `/`-separated (see
/// [`finding_path`]), so the same crate reports the same paths whichever
/// directory the command runs from. `--include`/`--exclude` globs match
/// those same paths (see [`PathFilter`]). Symbolic links below `PATH` are
/// not followed (see [`collect_sources`]). Files that do not parse are
/// listed as skipped, with the parser's position and message.
///
/// A finding's line is the line of its function's `fn` keyword, or of the
/// operator for arithmetic, so a doc comment or attribute above a function
/// never moves the reported line.
pub fn run(args: AuditArgs, out: Output) -> Result<AuditStatus, CliError> {
    if args.list_rules {
        for rule in Rule::ALL.into_iter().chain(Rule::OPT_IN) {
            println!("{}\t{}", rule.id(), rule.description());
        }
        return Ok(AuditStatus::Pass);
    }
    if args.stdin_name.is_some() && args.path != Path::new("-") {
        usage_error(
            "--stdin-name is a display name for stdin input; pass PATH `-` \
             or drop --stdin-name"
                .to_string(),
        );
    }
    if args.list_files && args.path == Path::new("-") {
        usage_error(
            "--list-files lists the files under a directory PATH; it cannot be used \
             with stdin (`-`)"
                .to_string(),
        );
    }
    let rules =
        selected_rules(&args.rules, &args.exclude_rules).unwrap_or_else(|msg| usage_error(msg));
    // Opt-in rules are outside Rule::ALL, so naming one makes the length
    // differ and the run is reported as filtered; the default run is not.
    let all_rules =
        rules.len() == Rule::ALL.len() && Rule::ALL.iter().all(|rule| rules.contains(rule));
    let filter =
        PathFilter::new(&args.include, &args.exclude).unwrap_or_else(|msg| usage_error(msg));
    let mut findings = Vec::new();
    let mut skipped = Vec::new();
    // Inputs read, parsed or not; the JSON and text summaries split them.
    let mut examined = 0usize;

    if args.path == Path::new("-") {
        if filter.is_active() {
            usage_error(
                "--include and --exclude filter the files found under a directory PATH; \
                 they cannot be used when reading from stdin (`-`)"
                    .to_string(),
            );
        }
        let mut src = String::new();
        std::io::stdin()
            .read_to_string(&mut src)
            .map_err(|err| CliError(format!("failed to read stdin: {err}")))?;
        let display = args.stdin_name.as_deref().unwrap_or("<stdin>");
        audit_source(&src, display, &rules, &mut findings, &mut skipped);
        examined += 1;
    } else {
        // WalkDir yields a missing root as an Err entry, which the
        // filter_map below would drop, so a typo'd PATH would otherwise
        // "pass" with no findings.
        std::fs::metadata(&args.path).map_err(|err| {
            CliError(format!(
                "cannot audit {}: {err}; pass a contract crate's source directory, \
                 a .rs file, or `-` for stdin",
                super::quote(args.path.display())
            ))
        })?;
        // An explicitly named file must be Rust source: the directory walk
        // would skip it and report a clean audit of zero files.
        if args.path.is_file() && args.path.extension().is_none_or(|ext| ext != "rs") {
            return Err(CliError(format!(
                "{} is not a Rust source file; pass a .rs file, a directory to scan, or `-` for stdin",
                super::quote(args.path.display())
            )));
        }
        let collection = collect_sources(&args.path, &filter)?;
        for (path, reason) in &collection.skipped {
            out.detail(format!("skipping {} ({reason})", path.display()));
        }
        // A pattern typo would otherwise "pass" with no findings, like a
        // typo'd PATH, so filtering out every .rs file is an error.
        let pruned = collection
            .skipped
            .iter()
            .any(|(_, reason)| *reason == "--exclude");
        if collection.files.is_empty() && pruned && collection.filtered_out == 0 {
            return Err(CliError(format!(
                "every directory under {} was pruned by --exclude, so no .rs file was left to audit; check the exclude patterns",
                super::quote(args.path.display())
            )));
        }
        if collection.files.is_empty() && collection.filtered_out > 0 {
            return Err(CliError(format!(
                "no .rs file under {} matches --include/--exclude ({} filtered out); \
                 check the glob patterns",
                super::quote(args.path.display()),
                collection.filtered_out
            )));
        }
        if args.list_files {
            // Lists what the audit would read, without parsing any of it.
            for (_, display) in &collection.files {
                println!("{display}");
            }
            return Ok(AuditStatus::Pass);
        }
        for (path, display) in &collection.files {
            out.detail(format!("scanning {}", path.display()));
            audit_file(path, display, &rules, &mut findings, &mut skipped)?;
            examined += 1;
        }
    }

    // stdout stays a single JSON document with --json, which lists skipped
    // files in its `skipped` field instead.
    if !args.json {
        for skip in &skipped {
            eprintln!(
                "warning: skipped {}:{}:{}: not valid Rust, so it was not audited: {}",
                skip.file, skip.line, skip.column, skip.message
            );
        }
    }
    // A file that does not parse is not audited. Without --strict it is
    // reported above and the run goes on. With --strict the run is invalid
    // input, because a clean result would hide a file nobody checked.
    if args.strict && !skipped.is_empty() {
        if args.json {
            // The document still lists each skipped file with its position;
            // only the exit status makes the run invalid input.
            println!("{}", render_json(&findings, &skipped, &rules));
        }
        let files: Vec<&str> = skipped.iter().map(|skip| skip.file.as_str()).collect();
        return Err(CliError(format!(
            "{} file(s) failed to parse and were not audited (--strict): {}",
            skipped.len(),
            files.join(", ")
        )));
    }
    let skipped_note = match skipped.len() {
        0 => String::new(),
        1 => " 1 file could not be parsed and was not audited (see the warning above).".to_string(),
        n => {
            format!(" {n} files could not be parsed and were not audited (see the warnings above).")
        }
    };

    // Text mode only: stdout must stay a single JSON document with --json,
    // which reports the rules that ran in its `rules` field instead.
    if !all_rules && !args.json {
        let ids: Vec<&str> = rules.iter().map(|rule| rule.id()).collect();
        out.note(format!("audit: running only {}", ids.join(", ")));
    }

    // Every input read was either parsed and audited, or recorded as skipped.
    let parsed = examined - skipped.len();
    if args.json {
        println!("{}", render_json(&findings, &skipped, parsed, &rules));
    } else if findings.is_empty() {
        out.note(format!(
            "audit: no findings in {parsed} parsed file(s).{skipped_note} {DISCLAIMER}"
        ));
    } else {
        for finding in &findings {
            let column = finding.column.map(|c| format!(":{c}")).unwrap_or_default();
            println!(
                "{}:{}{column}: [{}] {}: {}",
                finding.file, finding.line, finding.severity, finding.rule, finding.message
            );
        }
        out.note(format!(
            "\n{} finding(s) in {parsed} parsed file(s).{skipped_note} {DISCLAIMER}",
            findings.len()
        ));
    }

    if args.strict && !findings.is_empty() {
        return Ok(AuditStatus::StrictFindings(findings.len()));
    }
    Ok(AuditStatus::Pass)
}

/// What a directory walk decided: the `.rs` files to audit, and the paths it
/// passed over with the reason, reported at detail verbosity.
#[derive(Debug, Default)]
struct Collection {
    /// Files to read, with the path their findings are reported under.
    files: Vec<(PathBuf, String)>,
    /// Paths that were not read, and why.
    skipped: Vec<(PathBuf, &'static str)>,
    /// `.rs` files left out by `--include` or `--exclude`.
    filtered_out: usize,
}

/// Walks `root` for the `.rs` files a directory audit reads (#151).
///
/// Symbolic links below `root` are never followed. A linked file or directory
/// inside the tree is listed in [`Collection::skipped`] and not read, so a
/// link cannot loop back into the tree or audit the same source under two
/// paths. `root` itself is followed when it is a link: naming a path is a
/// request to audit what it points at, and skipping it would turn a linked
/// crate into a silent clean audit of zero files.
///
/// Excluded directories are pruned before they are read, and a traversal
/// error stops the walk instead of letting it report a partial audit.
fn collect_sources(root: &Path, filter: &PathFilter) -> Result<Collection, CliError> {
    let mut collection = Collection::default();
    let mut pruned = Vec::new();
    let walker = WalkDir::new(root)
        .follow_root_links(true)
        .into_iter()
        .filter_entry(|entry| {
            // The root itself is always walked, whatever its type.
            if entry.depth() == 0 || !entry.file_type().is_dir() {
                return true;
            }
            let keep = !filter.excludes(&finding_path(root, entry.path()));
            if !keep {
                pruned.push((entry.path().to_path_buf(), "--exclude"));
            }
            keep
        });
    for entry in walker {
        // A traversal error means at least one .rs file may never be
        // examined, so stop instead of reporting a misleading clean audit.
        let entry = entry.map_err(|err| traversal_error(root, &err))?;
        // `path_is_symlink` is also true for a followed root, which is why
        // the root is exempt from this check.
        if entry.depth() > 0 && entry.path_is_symlink() {
            collection
                .skipped
                .push((entry.path().to_path_buf(), "symlink, not followed"));
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        if entry.path().extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let display = finding_path(root, entry.path());
        if !filter.selects(&display) {
            collection.filtered_out += 1;
            collection
                .skipped
                .push((entry.path().to_path_buf(), "--include/--exclude"));
            continue;
        }
        collection.files.push((entry.path().to_path_buf(), display));
    }
    // Directory enumeration order varies by filesystem, so visit files in a
    // stable order by their normalized relative path (#630).
    collection.files.sort_by(|a, b| a.1.cmp(&b.1));
    collection.skipped.append(&mut pruned);
    Ok(collection)
}

/// Renders findings as the `audit --json` document, schema version
/// [`AUDIT_JSON_SCHEMA_VERSION`]:
///
/// ```json
/// {"schema_version":1,"disclaimer":"...","rules":["missing-require-auth","unchecked-i128-arithmetic","missing-ttl-bump"],"skipped":[{"file":"src/gen.rs","line":3,"column":5,"message":"..."}],"parsed_file_count":1,"parse_failed_file_count":1,"finding_count":1,"findings":[{"file":"src/lib.rs","line":7,"column":null,"severity":"warning","rule":"missing-require-auth","message":"..."}]}
/// ```
///
/// `rules` lists the rules that ran (see `--rule`/`--exclude-rule`) and
/// `skipped` the files that could not be parsed (#144); `parsed_file_count`
/// and `parse_failed_file_count` count the files read, by outcome (#637).
/// All were added without a version bump because new fields are not
/// breaking.
fn render_json(
    findings: &[Finding],
    skipped: &[Skipped],
    parsed_files: usize,
    rules: &[Rule],
) -> String {
    let items: Vec<String> = findings
        .iter()
        .map(|finding| {
            format!(
                "{{\"file\":{},\"line\":{},\"column\":{},\"severity\":{},\"rule\":{},\"message\":{}}}",
                json_string(&finding.file),
                finding.line,
                finding.column.map_or("null".to_string(), |column| column.to_string()),
                json_string(finding.severity),
                json_string(finding.rule),
                json_string(&finding.message),
            )
        })
        .collect();
    let rule_ids: Vec<String> = rules.iter().map(|rule| json_string(rule.id())).collect();
    let skipped_items: Vec<String> = skipped
        .iter()
        .map(|skip| {
            format!(
                "{{\"file\":{},\"line\":{},\"column\":{},\"message\":{}}}",
                json_string(&skip.file),
                skip.line,
                skip.column,
                json_string(&skip.message),
            )
        })
        .collect();
    format!(
        "{{\"schema_version\":{AUDIT_JSON_SCHEMA_VERSION},\"disclaimer\":{},\"rules\":[{}],\"skipped\":[{}],\"parsed_file_count\":{parsed_files},\"parse_failed_file_count\":{},\"finding_count\":{},\"findings\":[{}]}}",
        json_string(DISCLAIMER),
        rule_ids.join(","),
        skipped_items.join(","),
        skipped.len(),
        findings.len(),
        items.join(",")
    )
}

/// Quotes and escapes `value` as a JSON string. Hand-rolled so the audit
/// command takes no serialization dependency for one small document.
fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The path a finding in `file` is reported under: relative to the audited
/// `root` with `/` separators, e.g. `src/lib.rs` for `root = "."` or
/// `lib.rs` for `root = "examples/vault/src"`. When `root` is the file
/// itself, its file name is used. Falls back to `file` as given if it is
/// not under `root`.
fn finding_path(root: &Path, file: &Path) -> String {
    let relative = match file.strip_prefix(root) {
        Ok(rel) if rel.as_os_str().is_empty() => file.file_name().map(Path::new).unwrap_or(file),
        Ok(rel) => rel,
        Err(_) => file,
    };
    relative
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn audit_file(
    path: &Path,
    display: &str,
    rules: &[Rule],
    findings: &mut Vec<Finding>,
    skipped: &mut Vec<Skipped>,
) -> Result<(), CliError> {
    let src = std::fs::read_to_string(path).map_err(|err| {
        CliError(format!(
            "failed to read {}: {err}",
            super::quote(path.display())
        ))
    })?;
    audit_source(&src, display, rules, findings, skipped);
    Ok(())
}

/// Turns a `WalkDir` failure into the shared CLI error shape. The audited
/// root is named so the message stays actionable when `walkdir::Error` has
/// no path of its own (for example, some loop and metadata failures).
fn traversal_error(root: &Path, err: &walkdir::Error) -> CliError {
    let path = err.path().unwrap_or(root);
    let cause = match err.io_error() {
        Some(io) => io.to_string(),
        None => err.to_string(),
    };
    format_traversal_error(path, &cause)
}

fn format_traversal_error(path: &Path, cause: &str) -> CliError {
    CliError(format!(
        "cannot audit {}: {cause}; make the directory readable or pass a different PATH",
        super::quote(path.display())
    ))
}

/// Parses `src` (the contents of a single `.rs` file, attributed to
/// `display` in findings) and walks it for audit findings. Only `rules` are
/// evaluated. An empty source has no findings. An unparseable source is not
/// an error — not every `.rs` file under a crate root need parse standalone
/// (generated templates, say), and a stdin editor buffer may be mid-edit —
/// but it is recorded in `skipped` with the parser's position and message,
/// so the caller can report it rather than imply it was audited (#144).
///
/// Each function is audited once, against its own body: nested items (a
/// `fn` or `impl` declared inside a function body) are skipped by every
/// rule's walk and audited separately as functions of their own, so one
/// source expression is never reported twice.
fn audit_source(
    src: &str,
    display: &str,
    rules: &[Rule],
    findings: &mut Vec<Finding>,
    skipped: &mut Vec<Skipped>,
) {
    let file = match syn::parse_file(src) {
        Ok(file) => file,
        Err(err) => {
            let start = err.span().start();
            skipped.push(Skipped {
                file: display.to_string(),
                line: start.line.max(1),
                // proc-macro2 columns are 0-based; editors count from 1.
                column: start.column + 1,
                message: parse_error_message(&err),
            });
            return;
        }
    };

    let mut helpers = HashMap::new();
    let mut address_aliases = HashSet::new();
    let mut i128_aliases = HashSet::new();
    collect_file_items(&file, &mut helpers, &mut address_aliases, &mut i128_aliases);

    let mut visitor = FunctionVisitor {
        path: display.to_string(),
        rules,
        findings,
        contract_impl: None,
        contract_impl_suppressed: false,
        helpers: &helpers,
        address_aliases: &address_aliases,
        i128_aliases: &i128_aliases,
    };
    visitor.visit_file(&file);
}

fn collect_file_items<'a>(
    file: &'a syn::File,
    helpers: &mut HashMap<String, Vec<&'a syn::Block>>,
    address_aliases: &mut HashSet<String>,
    i128_aliases: &mut HashSet<String>,
) {
    for item in &file.items {
        match item {
            Item::Fn(f) => {
                helpers
                    .entry(f.sig.ident.to_string())
                    .or_default()
                    .push(&f.block);
            }
            Item::Impl(i) => {
                for impl_item in &i.items {
                    if let syn::ImplItem::Fn(f) = impl_item {
                        helpers
                            .entry(f.sig.ident.to_string())
                            .or_default()
                            .push(&f.block);
                    }
                }
            }
            _ => {}
        }
    }
    collect_scope_aliases(&file.items, address_aliases, i128_aliases);
}

/// Adds the `use` renames and type aliases declared directly in one scope (the
/// file, or an inline module) to the alias sets that scope inherits (#634).
///
/// A type alias declared in the scope replaces an inherited alias of the same
/// name, so `type Balance = u32;` in a module stops `Balance` from counting as
/// `i128` there.
fn collect_scope_aliases(
    items: &[Item],
    address_aliases: &mut HashSet<String>,
    i128_aliases: &mut HashSet<String>,
) {
    for item in items {
        if let Item::Type(t) = item {
            let name = t.ident.to_string();
            address_aliases.remove(&name);
            i128_aliases.remove(&name);
        }
    }
    for item in items {
        if let Item::Use(u) = item {
            collect_use_tree(&u.tree, false, address_aliases, i128_aliases);
        }
    }

    // Resolve to a fixed point, whatever the declaration order (#633). Each
    // pass only adds names to the sets, and there are finitely many type
    // items, so this terminates; a cycle with no concrete base never gets
    // classified.
    let mut changed = true;
    while changed {
        changed = false;
        for item in items {
            if let Item::Type(t) = item {
                let name = t.ident.to_string();
                if type_is_address(&t.ty, address_aliases) {
                    if address_aliases.insert(name.clone()) {
                        changed = true;
                    }
                }
                if type_is_i128(&t.ty, i128_aliases) {
                    if i128_aliases.insert(name) {
                        changed = true;
                    }
                }
            }
        }
    }
}

fn collect_use_tree(
    tree: &syn::UseTree,
    prefix_ends_in_address: bool,
    address_aliases: &mut HashSet<String>,
    i128_aliases: &mut HashSet<String>,
) {
    match tree {
        syn::UseTree::Path(p) => {
            let is_address = p.ident == "Address";
            collect_use_tree(&p.tree, is_address, address_aliases, i128_aliases);
        }
        syn::UseTree::Name(_) => {}
        syn::UseTree::Rename(r) => {
            if r.ident == "Address" || prefix_ends_in_address {
                address_aliases.insert(r.rename.to_string());
            }
            if r.ident == "i128" {
                i128_aliases.insert(r.rename.to_string());
            }
        }
        syn::UseTree::Group(g) => {
            for item in &g.items {
                collect_use_tree(item, prefix_ends_in_address, address_aliases, i128_aliases);
            }
        }
        syn::UseTree::Glob(_) => {}
    }
}

/// The parser's message, made actionable for tokenizer failures: syn reports
/// an unbalanced delimiter or unterminated literal only as "cannot parse
/// string into token stream", pointing at the offending token.
fn parse_error_message(err: &syn::Error) -> String {
    let message = err.to_string();
    if message == "cannot parse string into token stream" {
        format!(
            "unbalanced delimiter, or an unterminated string, character literal or comment \
             ({message})"
        )
    } else {
        message
    }
}

/// Which functions of an `impl` block are contract entry points (#134).
///
/// Soroban exports the `pub` functions of an `impl` marked `#[contractimpl]`
/// (in any spelling, e.g. `#[soroban_sdk::contractimpl]` or
/// `#[contractimpl(contracttrait)]`), and every function of a
/// `#[contractimpl]` trait impl, whose methods take the trait's visibility.
/// Free functions and methods of other `impl` blocks are ordinary Rust
/// helpers: callers reach them only through an entry point, which is where
/// `require_auth` belongs, so `missing-require-auth` does not apply to them.
/// Macros are not expanded, so entry points generated by a macro are not seen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryPoints {
    /// `#[contractimpl] impl Contract { .. }`: only `pub fn`s.
    PublicFns,
    /// `#[contractimpl] impl Trait for Contract { .. }`: every fn.
    AllFns,
}

fn is_contractimpl(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path()
            .segments
            .last()
            .is_some_and(|seg| seg.ident == "contractimpl")
    })
}

fn has_auth_suppression(attrs: &[Attribute]) -> bool {
    attrs.iter().any(is_auth_suppression_attr)
}

fn is_auth_suppression_attr(attr: &Attribute) -> bool {
    if !attr.path().is_ident("allow") {
        return false;
    }
    let syn::Meta::List(meta_list) = &attr.meta else {
        return false;
    };
    let Ok(nested) = meta_list.parse_args_with(
        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
    ) else {
        return false;
    };
    for meta in nested {
        if let syn::Meta::Path(p) = meta {
            let idents: Vec<_> = p.segments.iter().map(|s| s.ident.to_string()).collect();
            if idents.last().map(|s| s.as_str()) == Some("missing_require_auth") {
                if idents.len() == 1
                    || (idents.len() == 2
                        && matches!(idents[0].as_str(), "soroban_testkit" | "testkit" | "audit"))
                {
                    return true;
                }
            }
        }
    }
    false
}

struct FunctionVisitor<'a> {
    path: String,
    rules: &'a [Rule],
    findings: &'a mut Vec<Finding>,
    /// Set while visiting the items of a `#[contractimpl]` block.
    contract_impl: Option<EntryPoints>,
    contract_impl_suppressed: bool,
    helpers: &'a HashMap<String, Vec<&'a syn::Block>>,
    address_aliases: &'a HashSet<String>,
    i128_aliases: &'a HashSet<String>,
}

impl<'ast> Visit<'ast> for FunctionVisitor<'_> {
    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        let line = fn_line(&node.sig);
        // A free function is never an entry point, even when nested in one.
        let suppressed = has_auth_suppression(&node.attrs);
        self.audit_function(&node.sig, &node.block, line, false, suppressed);
        self.audit_i128_arithmetic(&node.sig, &node.block);
        self.audit_storage_unwraps(&node.block);
        self.audit_unused_checked_arithmetic(&node.sig, &node.block);
        self.audit_legacy_event_publish(&node.block);
        // Continues into nested items, which are audited as their own functions
        visit::visit_item_fn(self, node);
    }

    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        let Some((_, items)) = &node.content else {
            return visit::visit_item_mod(self, node);
        };
        // An inline module sees the aliases of its parent scope plus the ones
        // it declares itself. The sets are local to the module, so a sibling
        // module never inherits them and the parent's sets are left as they
        // were when the module is left (#634).
        let mut address_aliases = self.address_aliases.clone();
        let mut i128_aliases = self.i128_aliases.clone();
        collect_scope_aliases(items, &mut address_aliases, &mut i128_aliases);
        let mut module = FunctionVisitor {
            path: self.path.clone(),
            rules: self.rules,
            findings: &mut *self.findings,
            contract_impl: None,
            contract_impl_suppressed: false,
            helpers: self.helpers,
            address_aliases: &address_aliases,
            i128_aliases: &i128_aliases,
        };
        visit::visit_item_mod(&mut module, node);
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        let outer = self.contract_impl;
        let outer_suppressed = self.contract_impl_suppressed;
        self.contract_impl = is_contractimpl(&node.attrs).then_some(if node.trait_.is_some() {
            EntryPoints::AllFns
        } else {
            EntryPoints::PublicFns
        });
        self.contract_impl_suppressed = has_auth_suppression(&node.attrs);
        visit::visit_item_impl(self, node);
        self.contract_impl = outer;
        self.contract_impl_suppressed = outer_suppressed;
    }

    fn visit_impl_item_fn(&mut self, node: &'ast ImplItemFn) {
        let line = fn_line(&node.sig);
        let entry_point = match self.contract_impl {
            Some(EntryPoints::AllFns) => true,
            Some(EntryPoints::PublicFns) => matches!(node.vis, Visibility::Public(_)),
            None => false,
        };
        let suppressed = self.contract_impl_suppressed || has_auth_suppression(&node.attrs);
        self.audit_function(&node.sig, &node.block, line, entry_point, suppressed);
        self.audit_i128_arithmetic(&node.sig, &node.block);
        self.audit_storage_unwraps(&node.block);
        self.audit_unused_checked_arithmetic(&node.sig, &node.block);
        self.audit_legacy_event_publish(&node.block);
        visit::visit_impl_item_fn(self, node);
    }
}

impl FunctionVisitor<'_> {
    fn runs(&self, rule: Rule) -> bool {
        self.rules.contains(&rule)
    }

    fn audit_function(
        &mut self,
        sig: &Signature,
        body: &syn::Block,
        line: usize,
        entry_point: bool,
        suppressed: bool,
    ) {
        let name = sig.ident.to_string();

        // Rule 1: an entry point's Address parameter that's never checked
        // with require_auth. Helpers are reached through an entry point.
        let address_params = address_typed_params(sig, self.address_aliases);
        if entry_point
            && !suppressed
            && self.runs(Rule::MissingRequireAuth)
            && !address_params.is_empty()
        {
            let mut auth_visitor = RequireAuthVisitor {
                helpers: self.helpers,
                visiting: HashSet::new(),
                tracked_addrs: Some(address_params.iter().cloned().collect()),
                has_require_auth: false,
            };
            auth_visitor.visit_block(body);
            if !auth_visitor.has_require_auth {
                self.push(
                    line,
                    Rule::MissingRequireAuth.id(),
                    "warning",
                    format!(
                        "fn {name} takes Address parameter(s) {address_params:?} but never calls \
                         require_auth on any of them in its body"
                    ),
                );
            }
        }

        // Rule 3: a storage read with no extend_ttl anywhere in the function.
        if !self.runs(Rule::MissingTtlBump) {
            return;
        }
        let mut storage_visitor = StorageAccessVisitor {
            storage_type: None,
            has_extend_ttl: false,
            handles: HashMap::new(),
        };
        storage_visitor.visit_block(body);

        if let Some(storage_type) = storage_visitor.storage_type {
            if !storage_visitor.has_extend_ttl {
                self.push(
                    line,
                    Rule::MissingTtlBump.id(),
                    "warning",
                    format!(
                        "fn {name} reads from {} storage but never calls extend_ttl in its body",
                        storage_type
                    ),
                );
            }
        }
    }

    fn push(&mut self, line: usize, rule: &'static str, severity: &'static str, message: String) {
        self.findings.push(Finding {
            file: self.path.clone(),
            line,
            column: None,
            rule,
            severity,
            message,
        });
    }

    fn audit_i128_arithmetic(&mut self, sig: &Signature, body: &syn::Block) {
        if !self.runs(Rule::UncheckedI128Arithmetic) {
            return;
        }
        let mut i128_bindings: HashSet<String> = HashSet::new();
        for arg in &sig.inputs {
            if let FnArg::Typed(pat_type) = arg {
                if type_is_i128(&pat_type.ty, self.i128_aliases) {
                    extract_pat_idents(&pat_type.pat, &mut i128_bindings);
                }
            }
        }

        let mut visitor = I128ArithmeticVisitor {
            path: self.path.clone(),
            fn_name: sig.ident.to_string(),
            i128_bindings,
            i128_aliases: self.i128_aliases,
            findings: self.findings,
        };
        visitor.visit_block(body);
    }
}

fn address_typed_params(sig: &Signature, aliases: &HashSet<String>) -> Vec<String> {
    sig.inputs
        .iter()
        .filter_map(|arg| match arg {
            FnArg::Typed(pat_type) if type_is_address(&pat_type.ty, aliases) => {
                match &*pat_type.pat {
                    Pat::Ident(ident) => Some(ident.ident.to_string()),
                    _ => Some("<pattern>".to_string()),
                }
            }
            _ => None,
        })
        .collect()
}

fn type_is_address(ty: &Type, aliases: &HashSet<String>) -> bool {
    match ty {
        Type::Reference(r) => type_is_address(&r.elem, aliases),
        Type::Group(g) => type_is_address(&g.elem, aliases),
        Type::Paren(p) => type_is_address(&p.elem, aliases),
        Type::Path(p) => {
            p.path.segments.last().is_some_and(|seg| {
                seg.ident == "Address" || aliases.contains(&seg.ident.to_string())
            })
        }
        _ => false,
    }
}

/// The 1-based line of a function's `fn` keyword (#152). Read from the AST
/// rather than from the item's tokens: those start with any outer attribute
/// or doc comment (`#[doc = ...]`), so a documented function would otherwise
/// be reported at its doc comment instead of its definition.
fn fn_line(sig: &Signature) -> usize {
    sig.fn_token.span.start().line
}

/// The start of an arithmetic operator, which is where arithmetic findings
/// point: its 1-based line, and (#638) its column. Read from the operator's
/// own span (#153), not from a token stream.
fn op_start(op: &BinOp) -> LineColumn {
    let span = match op {
        BinOp::Add(token) => token.spans[0],
        BinOp::Sub(token) => token.spans[0],
        BinOp::Mul(token) => token.spans[0],
        BinOp::Div(token) => token.spans[0],
        BinOp::Rem(token) => token.spans[0],
        BinOp::AddAssign(token) => token.spans[0],
        BinOp::SubAssign(token) => token.spans[0],
        BinOp::MulAssign(token) => token.spans[0],
        BinOp::DivAssign(token) => token.spans[0],
        BinOp::RemAssign(token) => token.spans[0],
        // `is_arithmetic` admits only the operators above.
        _ => Span::call_site(),
    };
    span.start()
}

/// Rule 2 uses a dedicated AST walk (rather than a text search) because
/// "arithmetic on an i128" needs to know which bindings are actually
/// typed `i128`, and a plain string search over the token stream can't
/// tell an `i128` value from the substring appearing anywhere else.
///
/// A finding is reported once per arithmetic *expression*, at that
/// expression's line: `a + b + c` parses as `(a + b) + c`, but it is one
/// source expression and produces one finding. Arithmetic in a separate
/// expression nested inside it (e.g. a call argument) is reported on its own.
struct I128ArithmeticVisitor<'a> {
    path: String,
    fn_name: String,
    i128_bindings: HashSet<String>,
    i128_aliases: &'a HashSet<String>,
    findings: &'a mut Vec<Finding>,
}

impl<'ast> Visit<'ast> for I128ArithmeticVisitor<'_> {
    // Nested functions are audited separately with their own bindings
    fn visit_item(&mut self, _node: &'ast Item) {}

    fn visit_local(&mut self, node: &'ast Local) {
        let mut is_i128 = false;
        if let Pat::Type(pat_type) = &node.pat {
            if type_is_i128(&pat_type.ty, self.i128_aliases) {
                is_i128 = true;
            }
        }
        if !is_i128 {
            if let Some(init) = &node.init {
                if self.touches_i128(&init.expr) {
                    is_i128 = true;
                }
            }
        }
        if is_i128 {
            extract_pat_idents(&node.pat, &mut self.i128_bindings);
        }
        visit::visit_local(self, node);
    }

    fn visit_expr_binary(&mut self, node: &'ast syn::ExprBinary) {
        if !is_arithmetic(&node.op) {
            return visit::visit_expr_binary(self, node);
        }
        let whole = Expr::Binary(node.clone());
        if self.arithmetic_touches_i128(&whole) {
            self.push_arithmetic_finding(op_start(&node.op));
        }
        // The arithmetic operators of this expression are covered by the
        // check above; only its non-arithmetic operands may hold separate
        // expressions (calls, blocks, closures) that need their own check.
        self.visit_arithmetic_operands(&whole);
    }

    fn visit_expr_unary(&mut self, node: &'ast syn::ExprUnary) {
        if !matches!(node.op, syn::UnOp::Neg(_)) || is_int_literal(&node.expr) {
            return visit::visit_expr_unary(self, node);
        }
        let whole = Expr::Unary(node.clone());
        if self.arithmetic_touches_i128(&whole) {
            self.push_arithmetic_finding(unary_op_start(&node.op));
        }
        self.visit_arithmetic_operands(&whole);
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        if !is_unchecked_arithmetic_method(&node.method.to_string()) {
            return visit::visit_expr_method_call(self, node);
        }
        let whole = Expr::MethodCall(node.clone());
        if self.arithmetic_touches_i128(&whole) {
            self.push_arithmetic_finding(node.method.span().start());
        }
        self.visit_arithmetic_operands(&whole);
    }

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        if let Expr::Path(p) = &*node.func {
            if is_unchecked_arithmetic_fn_path(&p.path)
                && node
                    .args
                    .iter()
                    .any(|arg| self.arithmetic_touches_i128(arg))
            {
                self.push_arithmetic_finding(path_start(&p.path));
                for arg in &node.args {
                    self.visit_arithmetic_operands(arg);
                }
                return;
            }
        }
        visit::visit_expr_call(self, node);
    }
}

fn is_arithmetic(op: &BinOp) -> bool {
    matches!(
        op,
        BinOp::Add(_)
            | BinOp::Sub(_)
            | BinOp::Mul(_)
            | BinOp::Div(_)
            | BinOp::Rem(_)
            | BinOp::AddAssign(_)
            | BinOp::SubAssign(_)
            | BinOp::MulAssign(_)
            | BinOp::DivAssign(_)
            | BinOp::RemAssign(_)
    )
}

fn is_compound_assign(op: &BinOp) -> bool {
    matches!(
        op,
        BinOp::AddAssign(_)
            | BinOp::SubAssign(_)
            | BinOp::MulAssign(_)
            | BinOp::DivAssign(_)
            | BinOp::RemAssign(_)
    )
}

fn is_unchecked_arithmetic_method(name: &str) -> bool {
    matches!(
        name,
        "add"
            | "sub"
            | "mul"
            | "div"
            | "rem"
            | "neg"
            | "add_assign"
            | "sub_assign"
            | "mul_assign"
            | "div_assign"
            | "rem_assign"
            | "unchecked_add"
            | "unchecked_sub"
            | "unchecked_mul"
            | "unchecked_div"
            | "unchecked_rem"
            | "unchecked_neg"
            | "strict_add"
            | "strict_sub"
            | "strict_mul"
            | "strict_div"
            | "strict_rem"
            | "strict_neg"
    )
}

fn is_safe_arithmetic_method(name: &str) -> bool {
    name.starts_with("checked_")
        || name.starts_with("saturating_")
        || name.starts_with("wrapping_")
        || name.starts_with("overflowing_")
}

fn is_option_unwrap_method(name: &str) -> bool {
    matches!(
        name,
        "unwrap"
            | "expect"
            | "unwrap_or"
            | "unwrap_or_default"
            | "unwrap_or_else"
            | "ok_or"
            | "ok_or_else"
    )
}

fn is_arithmetic_type_or_trait(name: &str) -> bool {
    matches!(
        name,
        "i128"
            | "Add"
            | "Sub"
            | "Mul"
            | "Div"
            | "Rem"
            | "Neg"
            | "AddAssign"
            | "SubAssign"
            | "MulAssign"
            | "DivAssign"
            | "RemAssign"
    )
}

fn is_unchecked_arithmetic_fn_path(path: &syn::Path) -> bool {
    let len = path.segments.len();
    if len < 2 {
        return false;
    }
    let last = path.segments[len - 1].ident.to_string();
    let prev = path.segments[len - 2].ident.to_string();
    is_unchecked_arithmetic_method(&last) && is_arithmetic_type_or_trait(&prev)
}

fn is_safe_arithmetic_fn_path(path: &syn::Path) -> bool {
    let len = path.segments.len();
    if len < 2 {
        return false;
    }
    let last = path.segments[len - 1].ident.to_string();
    let prev = path.segments[len - 2].ident.to_string();
    is_safe_arithmetic_method(&last) && prev == "i128"
}

fn is_int_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Lit(lit) => matches!(lit.lit, syn::Lit::Int(_)),
        Expr::Paren(p) => is_int_literal(&p.expr),
        Expr::Group(g) => is_int_literal(&g.expr),
        _ => false,
    }
}

fn unary_op_start(op: &syn::UnOp) -> LineColumn {
    match op {
        syn::UnOp::Neg(token) => token.spans[0].start(),
        // Only unary negation reaches this function.
        _ => Span::call_site().start(),
    }
}

fn path_start(path: &syn::Path) -> LineColumn {
    path.segments
        .first()
        .map_or_else(|| Span::call_site().start(), |seg| seg.ident.span().start())
}

impl I128ArithmeticVisitor<'_> {
    fn push_arithmetic_finding(&mut self, start: LineColumn) {
        self.findings.push(Finding {
            file: self.path.clone(),
            line: start.line,
            // proc-macro2 columns are 0-based; findings count from 1.
            column: Some(start.column + 1),
            rule: Rule::UncheckedI128Arithmetic.id(),
            severity: "warning",
            message: format!(
                "fn {} does raw arithmetic on an i128 value; prefer checked_/saturating_/ \
                 wrapping_ variants to avoid silent overflow",
                self.fn_name
            ),
        });
    }

    /// Whether any operand anywhere in this arithmetic expression (looking
    /// through nested arithmetic operators, method forms, and parentheses) is an i128 value.
    fn arithmetic_touches_i128(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Binary(binary) if is_arithmetic(&binary.op) => {
                self.arithmetic_touches_i128(&binary.left)
                    || self.arithmetic_touches_i128(&binary.right)
            }
            Expr::Unary(unary)
                if matches!(unary.op, syn::UnOp::Neg(_)) && !is_int_literal(&unary.expr) =>
            {
                self.arithmetic_touches_i128(&unary.expr)
            }
            Expr::MethodCall(mc)
                if is_unchecked_arithmetic_method(&mc.method.to_string()) =>
            {
                self.arithmetic_touches_i128(&mc.receiver)
                    || mc.args.iter().any(|arg| self.arithmetic_touches_i128(arg))
            }
            Expr::Paren(p) => self.arithmetic_touches_i128(&p.expr),
            Expr::Group(g) => self.arithmetic_touches_i128(&g.expr),
            other => self.touches_i128(other),
        }
    }

    /// Visits the leaf operands of an arithmetic expression, skipping the
    /// arithmetic nodes that belong to the same source expression.
    fn visit_arithmetic_operands(&mut self, expr: &Expr) {
        match expr {
            Expr::Binary(binary) if is_arithmetic(&binary.op) => {
                self.visit_arithmetic_operands(&binary.left);
                self.visit_arithmetic_operands(&binary.right);
            }
            Expr::Unary(unary)
                if matches!(unary.op, syn::UnOp::Neg(_)) && !is_int_literal(&unary.expr) =>
            {
                self.visit_arithmetic_operands(&unary.expr);
            }
            Expr::MethodCall(mc)
                if is_unchecked_arithmetic_method(&mc.method.to_string()) =>
            {
                self.visit_arithmetic_operands(&mc.receiver);
                for arg in &mc.args {
                    self.visit_arithmetic_operands(arg);
                }
            }
            Expr::Paren(p) => self.visit_arithmetic_operands(&p.expr),
            Expr::Group(g) => self.visit_arithmetic_operands(&g.expr),
            other => self.visit_expr(other),
        }
    }

    fn touches_i128(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Path(p) => p
                .path
                .get_ident()
                .is_some_and(|ident| self.i128_bindings.contains(&ident.to_string())),
            Expr::Lit(lit) => matches!(&lit.lit, syn::Lit::Int(i) if i.suffix() == "i128"),
            Expr::Reference(r) => self.touches_i128(&r.expr),
            Expr::Unary(u) if matches!(u.op, syn::UnOp::Deref(_) | syn::UnOp::Neg(_)) => {
                self.touches_i128(&u.expr)
            }
            Expr::Binary(b) if is_arithmetic(&b.op) && !is_compound_assign(&b.op) => {
                self.touches_i128(&b.left) || self.touches_i128(&b.right)
            }
            Expr::Try(t) => self.touches_i128(&t.expr),
            Expr::Cast(c) => type_is_i128(&c.ty, self.i128_aliases),
            Expr::MethodCall(mc) => {
                let method = mc.method.to_string();
                (is_safe_arithmetic_method(&method)
                    || is_unchecked_arithmetic_method(&method)
                    || is_option_unwrap_method(&method))
                    && self.touches_i128(&mc.receiver)
            }
            Expr::Call(call) => {
                if let Expr::Path(p) = &*call.func {
                    (is_safe_arithmetic_fn_path(&p.path)
                        || is_unchecked_arithmetic_fn_path(&p.path))
                        && call.args.iter().any(|arg| self.touches_i128(arg))
                } else {
                    false
                }
            }
            Expr::Paren(p) => self.touches_i128(&p.expr),
            Expr::Group(g) => self.touches_i128(&g.expr),
            _ => false,
        }
    }
}

fn type_is_i128(ty: &Type, aliases: &HashSet<String>) -> bool {
    match ty {
        Type::Reference(r) => type_is_i128(&r.elem, aliases),
        Type::Group(g) => type_is_i128(&g.elem, aliases),
        Type::Paren(p) => type_is_i128(&p.elem, aliases),
        Type::Path(p) => {
            p.path.is_ident("i128")
                || p.path.segments.last().is_some_and(|seg| {
                    seg.ident == "i128" || aliases.contains(&seg.ident.to_string())
                })
        }
        _ => false,
    }
}

fn extract_pat_idents(pat: &Pat, bindings: &mut HashSet<String>) {
    match pat {
        Pat::Ident(ident) => {
            bindings.insert(ident.ident.to_string());
        }
        Pat::Reference(r) => extract_pat_idents(&r.pat, bindings),
        Pat::Type(t) => extract_pat_idents(&t.pat, bindings),
        Pat::Paren(p) => extract_pat_idents(&p.pat, bindings),
        Pat::Tuple(t) => {
            for elem in &t.elems {
                extract_pat_idents(elem, bindings);
            }
        }
        _ => {}
    }
}

/// Removes every identifier bound by `pat` from `bindings`, e.g. when a local
/// shadows a tracked `Address` name with a value that is not one.
fn remove_pat_idents(pat: &Pat, bindings: &mut HashSet<String>) {
    let mut idents = HashSet::new();
    extract_pat_idents(pat, &mut idents);
    for id in idents {
        bindings.remove(&id);
    }
}

/// Visitor that checks if require_auth is called anywhere in the function body
/// or in delegated helper functions.
///
/// `tracked_addrs` is `Some` when checking an entry point: a direct
/// `require_auth` (or `require_auth_for_args`) counts only when its receiver is
/// one of the entry point's `Address` parameters or a local alias of one. It is
/// `None` for helper bodies, where a direct `require_auth` on any receiver
/// counts, as it always has.
struct RequireAuthVisitor<'a> {
    helpers: &'a HashMap<String, Vec<&'a syn::Block>>,
    visiting: HashSet<String>,
    tracked_addrs: Option<HashSet<String>>,
    has_require_auth: bool,
}

impl<'ast> Visit<'ast> for RequireAuthVisitor<'_> {
    // A nested function's require_auth does not authorize the outer function
    fn visit_item(&mut self, _node: &'ast Item) {}

    fn visit_local(&mut self, node: &'ast Local) {
        if self.tracked_addrs.is_some() {
            let binds_tracked = node
                .init
                .as_ref()
                .is_some_and(|init| self.is_tracked_addr(&init.expr));
            if let Some(tracked) = self.tracked_addrs.as_mut() {
                if binds_tracked {
                    extract_pat_idents(&node.pat, tracked);
                } else {
                    remove_pat_idents(&node.pat, tracked);
                }
            }
        }
        visit::visit_local(self, node);
    }

    fn visit_expr(&mut self, node: &'ast Expr) {
        if self.has_require_auth {
            return;
        }
        match node {
            Expr::MethodCall(mc) => {
                if (mc.method == "require_auth" || mc.method == "require_auth_for_args")
                    && self.receiver_is_tracked(&mc.receiver)
                {
                    self.has_require_auth = true;
                    return;
                }
                let method_name = mc.method.to_string();
                if self.check_helper_auth(&method_name) {
                    self.has_require_auth = true;
                    return;
                }
            }
            Expr::Call(call) => {
                if let Expr::Path(p) = &*call.func {
                    if let Some(seg) = p.path.segments.last() {
                        let fn_name = seg.ident.to_string();
                        if self.check_helper_auth(&fn_name) {
                            self.has_require_auth = true;
                            return;
                        }
                    }
                }
            }
            _ => {}
        }
        visit::visit_expr(self, node);
    }
}

impl RequireAuthVisitor<'_> {
    fn receiver_is_tracked(&self, expr: &Expr) -> bool {
        self.tracked_addrs.is_none() || self.is_tracked_addr(expr)
    }

    fn is_tracked_name(&self, name: &str) -> bool {
        self.tracked_addrs
            .as_ref()
            .is_some_and(|tracked| tracked.contains(name))
    }

    fn is_tracked_addr(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Path(p) => p
                .path
                .get_ident()
                .is_some_and(|ident| self.is_tracked_name(&ident.to_string())),
            Expr::Reference(r) => self.is_tracked_addr(&r.expr),
            Expr::Unary(u) if matches!(u.op, syn::UnOp::Deref(_)) => self.is_tracked_addr(&u.expr),
            Expr::Paren(p) => self.is_tracked_addr(&p.expr),
            Expr::Group(g) => self.is_tracked_addr(&g.expr),
            Expr::MethodCall(mc)
                if matches!(mc.method.to_string().as_str(), "clone" | "to_owned") =>
            {
                self.is_tracked_addr(&mc.receiver)
            }
            _ => false,
        }
    }

    fn check_helper_auth(&mut self, name: &str) -> bool {
        if let Some(blocks) = self.helpers.get(name) {
            if self.visiting.insert(name.to_string()) {
                for block in blocks {
                    let mut inner_visitor = RequireAuthVisitor {
                        helpers: self.helpers,
                        visiting: self.visiting.clone(),
                        tracked_addrs: None,
                        has_require_auth: false,
                    };
                    inner_visitor.visit_block(block);
                    if inner_visitor.has_require_auth {
                        self.visiting.remove(name);
                        return true;
                    }
                }
                self.visiting.remove(name);
            }
        }
        false
    }
}

/// Visitor that checks for storage access patterns (.persistent()/.temporary() with .get())
/// and extend_ttl calls. Replaces text heuristics with AST inspection that handles
/// formatting variations transparently.
struct StorageAccessVisitor {
    storage_type: Option<&'static str>,
    has_extend_ttl: bool,
    /// Locals in scope bound to `.persistent()` or `.temporary()`, by name,
    /// with the storage kind they read from (#640)
    handles: HashMap<String, &'static str>,
}

impl<'ast> Visit<'ast> for StorageAccessVisitor {
    // A nested function's storage access is reported for that function only
    fn visit_item(&mut self, _node: &'ast Item) {}

    // A local handle is in scope only until the end of the block declaring it
    fn visit_block(&mut self, node: &'ast Block) {
        let outer = self.handles.clone();
        visit::visit_block(self, node);
        self.handles = outer;
    }

    fn visit_local(&mut self, node: &'ast Local) {
        // The initializer is evaluated before the new binding takes effect
        visit::visit_local(self, node);
        // Any binding of a name, even to an unrelated value, shadows a handle
        let mut bound = HashSet::new();
        extract_pat_idents(&node.pat, &mut bound);
        for name in &bound {
            self.handles.remove(name);
        }
        let kind = node
            .init
            .as_ref()
            .and_then(|init| storage_handle_kind(&init.expr));
        if let (Some(name), Some(kind)) = (single_binding_name(&node.pat), kind) {
            self.handles.insert(name, kind);
        }
    }

    fn visit_expr(&mut self, node: &'ast Expr) {
        if let Expr::MethodCall(mc) = node {
            if mc.method == "extend_ttl" {
                self.has_extend_ttl = true;
            }
            // A `get` on .persistent() or .temporary(), directly or through a handle
            if mc.method == "get" && self.storage_type.is_none() {
                self.storage_type = read_storage_kind(&mc.receiver, &self.handles);
            }
        }
        visit::visit_expr(self, node);
    }
}

/// The storage kind an expression is when it is `.persistent()` or
/// `.temporary()`, looking through parentheses, groups and borrows (#640).
fn storage_handle_kind(expr: &Expr) -> Option<&'static str> {
    match expr {
        Expr::MethodCall(call) if call.method == "persistent" => Some("persistent"),
        Expr::MethodCall(call) if call.method == "temporary" => Some("temporary"),
        Expr::Paren(p) => storage_handle_kind(&p.expr),
        Expr::Group(g) => storage_handle_kind(&g.expr),
        Expr::Reference(r) => storage_handle_kind(&r.expr),
        _ => None,
    }
}

/// The storage kind a `get` receiver reads from: a `.persistent()` or
/// `.temporary()` call, or a local handle bound to one in scope (#640).
fn read_storage_kind(
    receiver: &Expr,
    handles: &HashMap<String, &'static str>,
) -> Option<&'static str> {
    if let Expr::Path(path) = receiver {
        return path
            .path
            .get_ident()
            .and_then(|ident| handles.get(&ident.to_string()).copied());
    }
    storage_handle_kind(receiver)
}

/// The name a `let` binds when its pattern is a single identifier, with or
/// without a type annotation.
fn single_binding_name(pat: &Pat) -> Option<String> {
    match pat {
        Pat::Ident(ident) => Some(ident.ident.to_string()),
        Pat::Type(pat_type) => single_binding_name(&pat_type.pat),
        _ => None,
    }
}

// ---- #641: direct unwrap of a storage get result ----------------------

impl FunctionVisitor<'_> {
    /// Rule 4 (#641): a persistent or temporary storage `get` unwrapped
    /// directly, which panics when the entry is missing. Only that direct
    /// chain is matched. A read stored in a binding first, `unwrap_or*`
    /// fallbacks, and `unwrap` on an Option from anywhere else stay clean.
    fn audit_storage_unwraps(&mut self, body: &syn::Block) {
        if !self.runs(Rule::UncheckedStorageUnwrap) {
            return;
        }
        let mut visitor = StorageUnwrapVisitor {
            path: self.path.clone(),
            findings: self.findings,
        };
        visitor.visit_block(body);
    }
}

/// Visitor for rule 4 (#641). Nested items are skipped, since each function
/// is audited against its own body.
struct StorageUnwrapVisitor<'a> {
    path: String,
    findings: &'a mut Vec<Finding>,
}

impl<'ast> Visit<'ast> for StorageUnwrapVisitor<'_> {
    fn visit_item(&mut self, _node: &'ast Item) {}

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        if node.method == "unwrap" {
            if let Expr::MethodCall(get) = &*node.receiver {
                if get.method == "get" {
                    if let Expr::MethodCall(storage) = &*get.receiver {
                        if storage.method == "persistent" || storage.method == "temporary" {
                            self.findings.push(Finding {
                                file: self.path.clone(),
                                line: node.method.span().start().line,
                                column: None,
                                rule: Rule::UncheckedStorageUnwrap.id(),
                                severity: "warning",
                                message: format!(
                                    "unwraps a {} storage get result directly; a missing entry \
                                     panics, so match on the Option instead",
                                    storage.method
                                ),
                            });
                        }
                    }
                }
            }
        }
        visit::visit_expr_method_call(self, node);
    }
}

// ---- #642: discarded checked arithmetic results ------------------------

impl FunctionVisitor<'_> {
    /// Rule 5 (#642): a checked arithmetic call on a known integer binding,
    /// used as a statement so its Option result is discarded. Known integer
    /// bindings are parameters and `let`s with an integer type (or an alias
    /// of i128), or with an integer literal as their initializer. Other
    /// receivers are not checked.
    fn audit_unused_checked_arithmetic(&mut self, sig: &Signature, body: &syn::Block) {
        if !self.runs(Rule::UnusedCheckedArithmetic) {
            return;
        }
        let mut integer_bindings: HashSet<String> = HashSet::new();
        for arg in &sig.inputs {
            if let FnArg::Typed(pat_type) = arg {
                if type_is_integer(&pat_type.ty, self.i128_aliases) {
                    extract_pat_idents(&pat_type.pat, &mut integer_bindings);
                }
            }
        }

        let mut visitor = UnusedCheckedVisitor {
            path: self.path.clone(),
            fn_name: sig.ident.to_string(),
            integer_bindings,
            i128_aliases: self.i128_aliases,
            findings: self.findings,
        };
        visitor.visit_block(body);
    }
}

/// Visitor for rule 5 (#642). Nested items are skipped, since each function
/// is audited against its own body.
struct UnusedCheckedVisitor<'a> {
    path: String,
    fn_name: String,
    integer_bindings: HashSet<String>,
    i128_aliases: &'a HashSet<String>,
    findings: &'a mut Vec<Finding>,
}

impl<'ast> Visit<'ast> for UnusedCheckedVisitor<'_> {
    fn visit_item(&mut self, _node: &'ast Item) {}

    fn visit_local(&mut self, node: &'ast Local) {
        let mut is_integer = false;
        if let Pat::Type(pat_type) = &node.pat {
            if type_is_integer(&pat_type.ty, self.i128_aliases) {
                is_integer = true;
            }
        }
        if let Some(init) = &node.init {
            if matches!(&*init.expr, Expr::Lit(lit) if matches!(&lit.lit, syn::Lit::Int(_))) {
                is_integer = true;
            }
        }
        if is_integer {
            extract_pat_idents(&node.pat, &mut self.integer_bindings);
        }
        visit::visit_local(self, node);
    }

    fn visit_stmt(&mut self, node: &'ast syn::Stmt) {
        // `expr;` drops the value. A tail expression, `let`, `return` or an
        // operand of another expression keeps it, so only this shape is flagged.
        if let syn::Stmt::Expr(Expr::MethodCall(call), Some(_)) = node {
            let checked = matches!(
                call.method.to_string().as_str(),
                "checked_add"
                    | "checked_sub"
                    | "checked_mul"
                    | "checked_div"
                    | "checked_rem"
                    | "checked_pow"
            );
            let on_integer = match &*call.receiver {
                Expr::Path(p) => p
                    .path
                    .get_ident()
                    .is_some_and(|ident| self.integer_bindings.contains(&ident.to_string())),
                _ => false,
            };
            if checked && on_integer {
                self.findings.push(Finding {
                    file: self.path.clone(),
                    line: call.method.span().start().line,
                    column: None,
                    rule: Rule::UnusedCheckedArithmetic.id(),
                    severity: "warning",
                    message: format!(
                        "fn {} discards the result of {}; an overflow would go unnoticed, \
                         so assign it or match on the Option",
                        self.fn_name, call.method
                    ),
                });
            }
        }
        visit::visit_stmt(self, node);
    }
}

// ---- legacy event publication (opt-in) --------------------------------

impl FunctionVisitor<'_> {
    /// Opt-in rule (`legacy-event-publish`): a direct `env.events().publish(...)`
    /// call, the legacy SDK event API. Only that chain is matched, so typed
    /// events published as `Event::....publish(&env)` and other `publish`
    /// methods stay clean. Runs only when named with --rule.
    fn audit_legacy_event_publish(&mut self, body: &syn::Block) {
        if !self.runs(Rule::LegacyEventPublish) {
            return;
        }
        let mut visitor = LegacyEventPublishVisitor {
            path: self.path.clone(),
            findings: self.findings,
        };
        visitor.visit_block(body);
    }
}

/// Visitor for the opt-in legacy event rule. Nested items are skipped, since
/// each function is audited against its own body.
struct LegacyEventPublishVisitor<'a> {
    path: String,
    findings: &'a mut Vec<Finding>,
}

impl<'ast> Visit<'ast> for LegacyEventPublishVisitor<'_> {
    fn visit_item(&mut self, _node: &'ast Item) {}

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        if node.method == "publish" {
            if let Expr::MethodCall(events) = &*node.receiver {
                let on_env = matches!(
                    &*events.receiver,
                    Expr::Path(path) if path.path.get_ident().is_some_and(|ident| ident.to_string() == "env")
                );
                if events.method == "events" && on_env {
                    self.findings.push(Finding {
                        file: self.path.clone(),
                        line: node.method.span().start().line,
                        column: None,
                        rule: Rule::LegacyEventPublish.id(),
                        severity: "warning",
                        message: "publishes through the legacy env.events().publish(...) API; \
                                  prefer a typed event and its publish(&env) method"
                            .to_string(),
                    });
                }
            }
        }
        visit::visit_expr_method_call(self, node);
    }
}

/// Whether a type is a primitive integer or an alias of i128 (see
/// [`type_is_i128`]). References are looked through, as in the other type
/// checks.
fn type_is_integer(ty: &Type, aliases: &HashSet<String>) -> bool {
    match ty {
        Type::Reference(r) => type_is_integer(&r.elem, aliases),
        Type::Group(g) => type_is_integer(&g.elem, aliases),
        Type::Paren(p) => type_is_integer(&p.elem, aliases),
        Type::Path(p) => {
            type_is_i128(ty, aliases)
                || p.path.segments.last().is_some_and(|seg| {
                    [
                        "i8", "i16", "i32", "i64", "i128", "isize", "u8", "u16", "u32", "u64",
                        "u128", "usize",
                    ]
                    .contains(&seg.ident.to_string().as_str())
                })
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_help_states_the_current_schema_version() {
        // `audit --help` documents `--json` as "(`schema_version` 1)"; bump
        // that text (and the help snapshot) together with the constant.
        assert_eq!(AUDIT_JSON_SCHEMA_VERSION, 1);
    }

    #[test]
    fn json_document_declares_schema_version_and_findings() {
        let findings = vec![Finding {
            file: "src/lib.rs".to_string(),
            line: 7,
            column: None,
            rule: "missing-require-auth",
            severity: "warning",
            message: "fn pay takes Address parameter(s) [\"from\"]".to_string(),
        }];
        let json = render_json(&findings, &[], 0, &Rule::ALL);
        assert!(json.starts_with("{\"schema_version\":1,"), "{json}");
        assert!(json.contains("\"finding_count\":1"), "{json}");
        assert!(json.contains("\"line\":7"), "{json}");
        assert!(json.contains("\"rule\":\"missing-require-auth\""), "{json}");
        assert!(json.contains(r#"[\"from\"]"#), "{json}");
    }

    #[test]
    fn json_document_for_no_findings_is_an_empty_list() {
        let json = render_json(&[], &[], 0, &Rule::ALL);
        assert!(
            json.ends_with(",\"finding_count\":0,\"findings\":[]}"),
            "{json}"
        );
    }

    #[test]
    fn finding_paths_are_relative_to_the_audited_root() {
        let p = |s: &str| PathBuf::from(s);
        assert_eq!(finding_path(&p("."), &p("./src/lib.rs")), "src/lib.rs");
        assert_eq!(
            finding_path(&p("examples/vault/src"), &p("examples/vault/src/lib.rs")),
            "lib.rs"
        );
        assert_eq!(
            finding_path(&p("/abs/crate"), &p("/abs/crate/src/nested/mod.rs")),
            "src/nested/mod.rs"
        );
    }

    #[test]
    fn a_single_file_root_reports_its_file_name() {
        let file = PathBuf::from("crates/cli/src/commands/mod.rs");
        assert_eq!(finding_path(&file, &file), "mod.rs");
    }

    #[test]
    fn a_file_outside_the_root_keeps_its_given_path() {
        assert_eq!(
            finding_path(Path::new("src"), Path::new("other/lib.rs")),
            "other/lib.rs"
        );
    }

    #[test]
    fn json_strings_escape_quotes_backslashes_and_control_characters() {
        let expected = "\"a\\\"b\\\\c\\nd\\u0001\"";
        assert_eq!(json_string("a\"b\\c\nd\u{1}"), expected);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_path_components_are_displayed_with_replacement_characters_without_panicking() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let p = |s: &str| PathBuf::from(s);
        assert_eq!(finding_path(&p("."), &p("./src/lib.rs")), "src/lib.rs");

        let file = PathBuf::from(OsStr::from_bytes(b"./src/\xff/lib-\xfe.rs"));
        assert_eq!(finding_path(&p("."), &file), "src/\u{fffd}/lib-\u{fffd}.rs");
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_file_name_is_audited_under_a_lossy_path_when_collecting() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let tree = TempTree::new("non-utf8");
        let name = OsStr::from_bytes(b"lib-\xff.rs");
        let path = tree.root.join(name);
        std::fs::write(&path, "fn f(a: i128) -> i128 {\n    a + 1i128\n}\n")
            .expect("write non-UTF8 source");

        let collection = collect(&tree.root);
        assert_eq!(displays(&collection), vec!["lib-\u{fffd}.rs"]);

        let (path, display) = &collection.files[0];
        let mut findings = Vec::new();
        let mut skipped = Vec::new();
        audit_file(path, display, &Rule::ALL, &mut findings, &mut skipped)
            .expect("audit non-UTF8 file");
        assert!(skipped.is_empty(), "{skipped:?}");
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(findings[0].file, "lib-\u{fffd}.rs");
    }

    #[test]
    fn globs_that_normalize_to_no_path_components_are_rejected() {
        for glob in [".", "./", "./.", "/.", "././"] {
            let err = PathFilter::new(&[], &[glob.to_string()])
                .err()
                .unwrap_or_else(|| panic!("{glob:?} should be rejected"));
            assert!(err.contains("--exclude"), "{err}");
            assert!(err.contains("normalizes to no path components"), "{err}");
        }
        let err = PathFilter::new(&[".".to_string()], &[])
            .err()
            .expect("dot include is rejected");
        assert!(err.contains("--include"), "{err}");
        assert!(PathFilter::new(&["./src/**".to_string()], &["target".to_string()]).is_ok());
    }

    #[test]
    fn function_line_is_the_fn_keyword_line_when_a_doc_comment_precedes_it() {
        let src = "#[contractimpl]\nimpl Vault {\n    /// Pays `to`.\n    /// Second doc line.\n    #[allow(dead_code)]\n    pub fn pay(\n        env: Env,\n        to: Address,\n    ) {}\n}\n";
        assert_eq!(auth_findings(src), vec![6]);
    }

    #[test]
    fn function_line_ignores_block_and_line_comments_above_multiline_signatures() {
        let src = "/*\n * block\n */\n// line comment\nfn helper() {}\n#[contractimpl]\nimpl Vault {\n    pub fn pay(\n        env: Env,\n        to: Address,\n    ) {}\n}\n";
        assert_eq!(auth_findings(src), vec![8]);
    }

    #[test]
    fn storage_finding_points_at_the_fn_line_when_documented_and_multiline() {
        let src = "/// Reads the balance.\n#[allow(unused)]\nfn balance(\n    env: Env,\n) -> i128 {\n    env.storage().persistent().get(&key)\n}\n";
        assert_eq!(
            rules_of(src, &[Rule::MissingTtlBump]),
            vec![("missing-ttl-bump", 3)]
        );
    }

    #[test]
    fn multiline_function_line_number_is_the_function_definition_line() {
        let src = r#"
        #[contractimpl]
        impl C {
            pub fn pay(
                env: Env,
                to: Address,
            ) {}
        }
        "#;
        assert_eq!(auth_findings(src), vec![4]);
    }

    #[test]
    fn arithmetic_findings_point_at_operator_lines_in_multiline_functions() {
        let src = r#"
fn pay(
    amount: i128,
) {
    let first = amount
        + 1;
    let second = amount
        * 2;
}
"#;
        let mut findings = Vec::new();
        audit_source(src, "test.rs", &Rule::ALL, &mut findings, &mut Vec::new());

        let lines: Vec<_> = findings
            .iter()
            .filter(|finding| finding.rule == "unchecked-i128-arithmetic")
            .map(|finding| finding.line)
            .collect();
        assert_eq!(lines, vec![6, 8], "{findings:?}");
    }

    #[test]
    fn arithmetic_findings_report_the_operator_line_and_column() {
        // Two expressions on one line get distinct columns (0-based 14 and 29).
        let same_line = "fn f(a: i128, b: i128) {\n    let x = a + b; let y = a * b;\n}\n";
        let mut findings = Vec::new();
        audit_source(
            same_line,
            "test.rs",
            &[Rule::UncheckedI128Arithmetic],
            &mut findings,
            &mut Vec::new(),
        );
        let positions: Vec<_> = findings.iter().map(|f| (f.line, f.column)).collect();
        assert_eq!(positions, vec![(2, Some(15)), (2, Some(30))], "{findings:?}");

        // A multiline expression reports the operator's own line and column.
        let multiline = "fn pay(\n    amount: i128,\n) {\n    let first = amount\n        + 1;\n}\n";
        let mut findings = Vec::new();
        audit_source(
            multiline,
            "test.rs",
            &[Rule::UncheckedI128Arithmetic],
            &mut findings,
            &mut Vec::new(),
        );
        let positions: Vec<_> = findings.iter().map(|f| (f.line, f.column)).collect();
        assert_eq!(positions, vec![(5, Some(9))], "{findings:?}");
    }

    #[test]
    fn traversal_errors_name_the_unreadable_path_and_the_io_cause() {
        let message = format_traversal_error(Path::new("src"), "permission denied").0;

        assert!(
            message.starts_with("cannot audit `src`: permission denied"),
            "{message}"
        );
        assert!(message.contains("make the directory readable"), "{message}");
    }

    #[test]
    fn multiline_comment_does_not_affect_function_line_detection() {
        let src = r#"
        /*
         * Multi-line comment
         * spanning multiple lines
         */
        #[contractimpl]
        impl C {
            pub fn documented_function(addr: Address) {
                // body
            }
        }
        "#;
        // The finding is at the `pub fn` line (line 8), not at a comment line.
        assert_eq!(auth_findings(src), vec![8]);
    }

    #[test]
    fn require_auth_detection_ignores_formatting() {
        // Verify that require_auth is detected regardless of whitespace/formatting
        let src = r#"
        #[contractimpl]
        impl C {
            pub fn transfer(to: Address, amount: i128) {
                if amount > 0 {
                    // Various formatting of require_auth calls
                    to.require_auth();
                }
            }
        }
        "#;
        let mut findings = Vec::new();
        audit_source(src, "test.rs", &Rule::ALL, &mut findings, &mut Vec::new());
        // Should NOT report missing-require-auth because require_auth is called
        let missing_auth = findings.iter().any(|f| f.rule == "missing-require-auth");
        assert!(
            !missing_auth,
            "require_auth should be detected despite formatting variations"
        );
    }

    #[test]
    fn storage_access_detection_ignores_formatting() {
        // Verify that .persistent().get() and .temporary().get() are detected
        // regardless of whitespace
        let src = r#"
        fn read_storage() {
            let x = env
                .storage()
                .persistent()
                .get(&key);
        }
        "#;
        let mut findings = Vec::new();
        audit_source(src, "test.rs", &Rule::ALL, &mut findings, &mut Vec::new());
        // Should report missing-ttl-bump because there's no extend_ttl call
        let missing_ttl = findings.iter().any(|f| f.rule == "missing-ttl-bump");
        assert!(
            missing_ttl,
            "storage access should be detected despite formatting variations"
        );
    }

    #[test]
    fn extend_ttl_detection_works_with_various_formatting() {
        let src = r#"
        fn safe_read() {
            let x = env.storage().persistent().get(&key);
            env.storage().persistent().extend_ttl(&key, 100000, 100000);
        }
        "#;
        let mut findings = Vec::new();
        audit_source(src, "test.rs", &Rule::ALL, &mut findings, &mut Vec::new());
        // Should NOT report missing-ttl-bump
        let missing_ttl = findings.iter().any(|f| f.rule == "missing-ttl-bump");
        assert!(
            !missing_ttl,
            "extend_ttl should be detected despite formatting variations"
        );
    }

    fn rules_of(src: &str, rules: &[Rule]) -> Vec<(&'static str, usize)> {
        let mut findings = Vec::new();
        audit_source(src, "test.rs", rules, &mut findings, &mut Vec::new());
        findings.iter().map(|f| (f.rule, f.line)).collect()
    }

    #[test]
    fn chained_i128_arithmetic_is_one_finding_at_its_line() {
        let src = "fn f(a: i128, b: i128, c: i128) -> i128 {\n    let x = 1;\n    (a + b) * c - a / b\n}\n";
        assert_eq!(
            rules_of(src, &Rule::ALL),
            vec![("unchecked-i128-arithmetic", 3)]
        );
    }

    #[test]
    fn arithmetic_inside_a_call_argument_is_a_separate_expression() {
        let src = "fn f(a: i128, b: i128) -> i128 {\n    a + g(\n        b * 2i128,\n    )\n}\n";
        assert_eq!(
            rules_of(src, &Rule::ALL),
            vec![
                ("unchecked-i128-arithmetic", 2),
                ("unchecked-i128-arithmetic", 3),
            ]
        );
    }

    #[test]
    fn non_i128_arithmetic_still_reaches_nested_i128_expressions() {
        let src = "fn f(n: u32, a: i128) -> u32 {\n    n + h(\n        a - 1i128,\n    )\n}\n";
        assert_eq!(
            rules_of(src, &Rule::ALL),
            vec![("unchecked-i128-arithmetic", 3)]
        );
    }

    #[test]
    fn nested_functions_are_audited_once_as_themselves() {
        let src = r#"
#[contractimpl]
impl C {
pub fn outer(env: Env, owner: Address) {
    fn inner(env: Env, owner: Address, a: i128) -> i128 {
        owner.require_auth();
        let v = env.storage().temporary().get(&k);
        a * 2i128
    }
    impl Helper {
        fn method(env: Env) {
            let v = env.storage().persistent().get(&k);
        }
    }
}
}
"#;
        let mut found = rules_of(src, &Rule::ALL);
        found.sort();
        assert_eq!(
            found,
            vec![
                // outer: inner's require_auth does not authorize outer
                ("missing-require-auth", 4),
                // inner: its own storage read and arithmetic, once each
                ("missing-ttl-bump", 5),
                // method in the nested impl block
                ("missing-ttl-bump", 11),
                ("unchecked-i128-arithmetic", 8),
            ]
        );
    }

    #[test]
    fn inline_module_aliases_stay_scoped_to_their_declaring_module() {
        let src = "\
mod wide {
    type Balance = i128;
    pub fn grow(a: Balance, b: Balance) -> Balance {
        a + b
    }
}
mod narrow {
    type Balance = u32;
    pub fn grow(a: Balance, b: Balance) -> Balance {
        a + b
    }
}
";
        assert_eq!(
            rules_of(src, &[Rule::UncheckedI128Arithmetic]),
            vec![("unchecked-i128-arithmetic", 4)]
        );
    }

    #[test]
    fn parent_alias_is_restored_after_an_inline_module_that_shadows_it() {
        let src = "\
type Balance = i128;
mod inner {
    type Balance = u32;
}
pub fn grow(a: Balance, b: Balance) -> Balance {
    a + b
}
";
        assert_eq!(
            rules_of(src, &[Rule::UncheckedI128Arithmetic]),
            vec![("unchecked-i128-arithmetic", 6)]
        );
    }

    #[test]
    fn json_reports_parsed_and_parse_failed_file_counts() {
        let json = render_json(&[], &[], 2, &Rule::ALL);
        assert!(
            json.contains("\"parsed_file_count\":2,\"parse_failed_file_count\":0,\"finding_count\":0,"),
            "{json}"
        );
    }

    #[test]
    fn only_selected_rules_run() {
        let src = "#[contractimpl]\nimpl C {\npub fn f(env: Env, who: Address, a: i128) -> i128 {\n    let v = env.storage().persistent().get(&k);\n    a + 1i128\n}\n}\n";
        assert_eq!(rules_of(src, &Rule::ALL).len(), 3);
        assert_eq!(
            rules_of(src, &[Rule::MissingRequireAuth, Rule::MissingTtlBump]),
            vec![("missing-require-auth", 3), ("missing-ttl-bump", 3)]
        );
        assert_eq!(
            rules_of(src, &[Rule::UncheckedI128Arithmetic]),
            vec![("unchecked-i128-arithmetic", 5)]
        );
    }

    #[test]
    fn rule_selection_resolves_include_then_exclude_in_a_fixed_order() {
        use Rule::*;
        assert_eq!(selected_rules(&[], &[]).unwrap(), Rule::ALL.to_vec());
        assert_eq!(
            selected_rules(&[MissingTtlBump, MissingRequireAuth], &[]).unwrap(),
            vec![MissingRequireAuth, MissingTtlBump]
        );
        assert_eq!(
            selected_rules(&[], &[UncheckedI128Arithmetic]).unwrap(),
            vec![
                MissingRequireAuth,
                MissingTtlBump,
                UncheckedStorageUnwrap,
                UnusedCheckedArithmetic
            ]
        );
        assert_eq!(
            selected_rules(&[MissingTtlBump, MissingTtlBump], &[]).unwrap(),
            vec![MissingTtlBump]
        );
        assert!(selected_rules(&[MissingTtlBump], &[MissingTtlBump])
            .unwrap_err()
            .contains("`missing-ttl-bump` is both selected"));
        assert!(selected_rules(&[], &Rule::ALL)
            .unwrap_err()
            .contains("nothing to audit"));
    }

    #[test]
    fn rule_ids_match_the_cli_value_names() {
        for rule in Rule::ALL {
            let value = rule.to_possible_value().unwrap();
            assert_eq!(value.get_name(), rule.id());
        }
    }

    #[test]
    fn json_lists_the_rules_that_ran() {
        let json = render_json(&[], &[], 0, &[Rule::MissingTtlBump]);
        assert!(json.contains("\"rules\":[\"missing-ttl-bump\"],"), "{json}");
    }

    // ---- #134: auth findings only for contract entry points -------------

    fn auth_findings(src: &str) -> Vec<usize> {
        rules_of(src, &[Rule::MissingRequireAuth])
            .into_iter()
            .map(|(_, line)| line)
            .collect()
    }

    #[test]
    fn free_helper_functions_are_not_entry_points() {
        let src = "fn helper(env: Env, who: Address) -> u32 {\n    1\n}\npub fn also_helper(who: Address) {}\n";
        assert_eq!(auth_findings(src), Vec::<usize>::new());
    }

    #[test]
    fn only_pub_fns_of_a_contractimpl_block_are_entry_points() {
        let src = r#"
#[contractimpl]
impl Vault {
    pub fn withdraw(env: Env, to: Address) {}
    fn private_helper(env: Env, to: Address) {}
    pub(crate) fn crate_helper(to: Address) {}
}
"#;
        assert_eq!(auth_findings(src), vec![4]);
    }

    #[test]
    fn helper_impls_without_contractimpl_are_not_entry_points() {
        let src = "impl Vault {\n    pub fn withdraw(env: Env, to: Address) {}\n}\nimpl Helper for Vault {\n    fn check(to: Address) {}\n}\n";
        assert_eq!(auth_findings(src), Vec::<usize>::new());
    }

    #[test]
    fn every_fn_of_a_contractimpl_trait_impl_is_an_entry_point() {
        let src = "#[contractimpl]\nimpl Token for Vault {\n    fn transfer(env: Env, from: Address) {}\n}\n";
        assert_eq!(auth_findings(src), vec![3]);
    }

    #[test]
    fn contractimpl_is_recognised_in_any_spelling() {
        let qualified =
            "#[soroban_sdk::contractimpl]\nimpl Vault {\n    pub fn pay(to: Address) {}\n}\n";
        let with_args = "#[contractimpl(contracttrait)]\nimpl Token for Vault {\n    fn pay(to: Address) {}\n}\n";
        assert_eq!(auth_findings(qualified), vec![3]);
        assert_eq!(auth_findings(with_args), vec![3]);
    }

    #[test]
    fn helpers_nested_in_an_entry_point_are_not_entry_points() {
        let src = r#"
#[contractimpl]
impl Vault {
    pub fn pay(env: Env, to: Address) {
        to.require_auth();
        fn inner(to: Address) {}
        impl Local {
            pub fn method(to: Address) {}
        }
    }
}
"#;
        assert_eq!(auth_findings(src), Vec::<usize>::new());
    }

    #[test]
    fn entry_points_after_a_nested_helper_impl_are_still_checked() {
        let src = r#"
#[contractimpl]
impl Vault {
    pub fn first(env: Env) {
        impl Local {
            fn helper() {}
        }
    }
    pub fn second(env: Env, to: Address) {}
}
"#;
        assert_eq!(auth_findings(src), vec![9]);
    }

    #[test]
    fn other_rules_still_apply_to_helper_functions() {
        let src = "fn helper(env: Env, a: i128) -> i128 {\n    let v = env.storage().persistent().get(&k);\n    a + 1i128\n}\n";
        let mut found = rules_of(src, &Rule::ALL);
        found.sort();
        assert_eq!(
            found,
            vec![("missing-ttl-bump", 1), ("unchecked-i128-arithmetic", 3)]
        );
    }

    // ---- #142: --include / --exclude globs ------------------------------

    fn filter(include: &[&str], exclude: &[&str]) -> PathFilter {
        let owned = |globs: &[&str]| globs.iter().map(|g| g.to_string()).collect::<Vec<_>>();
        PathFilter::new(&owned(include), &owned(exclude)).unwrap()
    }

    #[test]
    fn no_globs_select_every_file() {
        let f = filter(&[], &[]);
        assert!(!f.is_active());
        assert!(f.selects("src/lib.rs"));
    }

    #[test]
    fn a_bare_name_matches_at_any_depth_like_gitignore() {
        let f = filter(&[], &["generated", "*_pb.rs"]);
        assert!(f.excludes("generated"));
        assert!(!f.selects("generated/types.rs"));
        assert!(!f.selects("src/deep/generated/types.rs"));
        assert!(!f.selects("src/proto/msg_pb.rs"));
        assert!(f.selects("src/lib.rs"));
        assert!(f.selects("src/generated_by_hand.rs"));
    }

    #[test]
    fn a_glob_with_a_slash_is_anchored_at_the_root() {
        let f = filter(&[], &["src/gen/**"]);
        assert!(!f.selects("src/gen/a.rs"));
        assert!(!f.selects("src/gen/nested/b.rs"));
        assert!(f.selects("other/src/gen/a.rs"));
        let star = filter(&[], &["src/*.rs"]);
        assert!(!star.selects("src/lib.rs"));
        assert!(star.selects("src/nested/lib.rs"));
    }

    #[test]
    fn double_star_spans_zero_or_more_segments() {
        let f = filter(&[], &["**/vendor/**"]);
        assert!(!f.selects("vendor/x.rs"));
        assert!(!f.selects("a/b/vendor/c/x.rs"));
        assert!(f.selects("a/vendors/x.rs"));
    }

    #[test]
    fn include_limits_the_audit_and_exclude_wins() {
        let f = filter(&["contracts/**"], &["*_test.rs"]);
        assert!(f.selects("contracts/vault/lib.rs"));
        assert!(!f.selects("scripts/tool.rs"));
        assert!(!f.selects("contracts/vault/lib_test.rs"));
        let dir = filter(&["contracts"], &[]);
        assert!(dir.selects("contracts/vault/lib.rs"));
    }

    #[test]
    fn question_mark_matches_one_character_in_a_segment() {
        let f = filter(&[], &["v?.rs"]);
        assert!(!f.selects("src/v1.rs"));
        assert!(f.selects("src/v10.rs"));
        assert!(f.selects("src/v/.rs"));
    }

    #[test]
    fn leading_dot_slash_trailing_slash_and_backslashes_are_normalised() {
        let f = filter(&[], &["./src\\gen/"]);
        assert!(!f.selects("src/gen/a.rs"));
        assert!(f.selects("src/lib.rs"));
    }

    #[test]
    fn an_empty_glob_is_a_usage_error() {
        let err = PathFilter::new(&[], &["/".to_string()]).unwrap_err();
        assert!(err.contains("--exclude `/` is empty"), "{err}");
    }

    // ---- #144: unparseable files are reported, not dropped --------------

    #[test]
    fn unparseable_source_is_recorded_with_position_and_parser_message() {
        let mut findings = Vec::new();
        let mut skipped = Vec::new();
        audit_source(
            "pub struct Ok;\n\nfn broken( {\n",
            "src/gen.rs",
            &Rule::ALL,
            &mut findings,
            &mut skipped,
        );
        assert!(findings.is_empty());
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        let skip = &skipped[0];
        assert_eq!(skip.file, "src/gen.rs");
        assert_eq!(skip.line, 3, "{skip:?}");
        assert!(skip.column >= 1, "{skip:?}");
        assert!(!skip.message.is_empty(), "{skip:?}");
    }

    #[test]
    fn parse_positions_are_one_based_and_point_at_the_offending_token() {
        let skip = |src: &str| {
            let mut skipped = Vec::new();
            audit_source(src, "x.rs", &Rule::ALL, &mut Vec::new(), &mut skipped);
            skipped.pop().expect("source should be skipped")
        };
        // `let` is not an item: line 2, column 3 (after two spaces).
        let item = skip("fn a() {}\n  let x = ;\n");
        assert_eq!((item.line, item.column), (2, 3), "{item:?}");
        assert!(item.message.starts_with("expected one of"), "{item:?}");
        // The unclosed `{` is the 12th character of line 3.
        let unbalanced = skip("pub struct Ok;\n\nfn broken( {\n");
        assert_eq!(
            (unbalanced.line, unbalanced.column),
            (3, 12),
            "{unbalanced:?}"
        );
        assert!(
            unbalanced.message.starts_with("unbalanced delimiter"),
            "{unbalanced:?}"
        );
    }

    #[test]
    fn empty_and_valid_sources_are_not_skipped() {
        let mut skipped = Vec::new();
        audit_source("", "a.rs", &Rule::ALL, &mut Vec::new(), &mut skipped);
        audit_source(
            "fn ok() {}\n",
            "b.rs",
            &Rule::ALL,
            &mut Vec::new(),
            &mut skipped,
        );
        assert_eq!(skipped, vec![]);
    }

    #[test]
    fn json_lists_skipped_files_before_the_findings() {
        let skipped = vec![Skipped {
            file: "src/gen.rs".to_string(),
            line: 3,
            column: 12,
            message: "expected `)`".to_string(),
        }];
        let json = render_json(&[], &skipped, 0, &Rule::ALL);
        assert!(
            json.contains(
                "\"skipped\":[{\"file\":\"src/gen.rs\",\"line\":3,\"column\":12,\"message\":\"expected `)`\"}],\"finding_count\":0"
            ),
            "{json}"
        );
        assert!(
            json.ends_with(",\"finding_count\":0,\"findings\":[]}"),
            "{json}"
        );
    }

    // ---- #153: auth and TTL checks read the AST, not formatting ----------

    #[test]
    fn require_auth_in_a_comment_or_string_does_not_satisfy_the_check() {
        let src = "#[contractimpl]\nimpl Vault {\n    pub fn pay(env: Env, to: Address) {\n        // to.require_auth();\n        let note = \"to.require_auth()\";\n    }\n}\n";
        assert_eq!(auth_findings(src), vec![3]);
    }

    #[test]
    fn require_auth_is_found_regardless_of_spacing_and_line_breaks() {
        let compact = "#[contractimpl]\nimpl Vault {\n    pub fn pay(env: Env, to: Address) {\n        to.require_auth();\n    }\n}\n";
        let spread = "#[contractimpl]\nimpl Vault {\n    pub fn pay(env: Env, to: Address) {\n        to\n            .require_auth ( ) ;\n    }\n}\n";
        assert_eq!(auth_findings(compact), Vec::<usize>::new());
        assert_eq!(auth_findings(spread), Vec::<usize>::new());
    }

    #[test]
    fn storage_read_is_found_regardless_of_spacing_and_line_breaks() {
        let src = "fn read(env: Env) {\n    let v = env\n        .storage ( )\n        . temporary ( )\n        .get ( &k ) ;\n}\n";
        assert_eq!(
            rules_of(src, &[Rule::MissingTtlBump]),
            vec![("missing-ttl-bump", 1)]
        );
    }

    #[test]
    fn extend_ttl_in_a_comment_does_not_satisfy_the_ttl_check() {
        let src = "fn read(env: Env) {\n    // env.storage().persistent().extend_ttl(&k, 1, 1);\n    let v = env.storage().persistent().get(&k);\n}\n";
        assert_eq!(
            rules_of(src, &[Rule::MissingTtlBump]),
            vec![("missing-ttl-bump", 1)]
        );
    }

    // ---- #640: storage reads through a local handle ---------------------

    #[test]
    fn storage_reads_through_a_local_handle_keep_their_storage_kind() {
        let src = "fn read(env: Env) {\n    let store = env.storage().temporary();\n    let v = store.get(&k);\n}\n";
        let mut findings = Vec::new();
        audit_source(src, "test.rs", &[Rule::MissingTtlBump], &mut findings, &mut Vec::new());
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!((findings[0].line, findings[0].rule), (1, "missing-ttl-bump"));
        assert!(findings[0].message.contains("from temporary storage"), "{findings:?}");
    }

    #[test]
    fn a_handle_shadowed_by_an_unrelated_value_stops_being_tracked() {
        let src = "fn read(env: Env) {\n    let store = env.storage().persistent();\n    let store = Vec::new();\n    let v = store.get(0);\n}\n";
        assert_eq!(
            rules_of(src, &[Rule::MissingTtlBump]),
            Vec::<(&'static str, usize)>::new()
        );
    }

    #[test]
    fn extend_ttl_on_a_local_handle_satisfies_the_ttl_check() {
        let src = "fn read(env: Env) {\n    let store = env.storage().persistent();\n    let v = store.get(&k);\n    store.extend_ttl(&k, 1, 1);\n}\n";
        assert_eq!(
            rules_of(src, &[Rule::MissingTtlBump]),
            Vec::<(&'static str, usize)>::new()
        );
    }

    // ---- #151: symlinks and directory traversal -------------------------

    /// A throwaway directory under the system temp dir, removed on drop.
    struct TempTree {
        root: PathBuf,
    }

    impl TempTree {
        fn new(name: &str) -> Self {
            use std::time::{SystemTime, UNIX_EPOCH};

            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock after epoch")
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "soroban-testkit-audit-{name}-{}-{stamp}",
                std::process::id()
            ));
            std::fs::create_dir_all(&root).expect("create temp audit tree");
            TempTree { root }
        }

        fn write(&self, relative: &str, contents: &str) -> PathBuf {
            let path = self.root.join(relative);
            std::fs::create_dir_all(path.parent().expect("file has a parent"))
                .expect("create parent directories");
            std::fs::write(&path, contents).expect("write temp source");
            path
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn collect(root: &Path) -> Collection {
        collect_sources(root, &PathFilter::default()).expect("collect temp audit tree")
    }

    fn displays(collection: &Collection) -> Vec<&str> {
        collection
            .files
            .iter()
            .map(|(_, display)| display.as_str())
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_directory_inside_the_tree_is_not_followed_when_collecting() {
        let tree = TempTree::new("linked-dir");
        tree.write("src/lib.rs", "fn ok() {}\n");
        tree.write("outside/gen.rs", "fn gen() {}\n");
        std::os::unix::fs::symlink(tree.root.join("outside"), tree.root.join("src/linked"))
            .expect("symlink directory");

        let collection = collect(&tree.root.join("src"));
        assert_eq!(displays(&collection), vec!["lib.rs"]);
        assert_eq!(
            collection.skipped,
            vec![(tree.root.join("src/linked"), "symlink, not followed")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_rust_file_inside_the_tree_is_not_audited_twice() {
        let tree = TempTree::new("linked-file");
        let real = tree.write("src/lib.rs", "fn ok() {}\n");
        std::os::unix::fs::symlink(&real, tree.root.join("src/alias.rs")).expect("symlink file");

        let collection = collect(&tree.root.join("src"));
        assert_eq!(displays(&collection), vec!["lib.rs"]);
        assert_eq!(
            collection.skipped,
            vec![(tree.root.join("src/alias.rs"), "symlink, not followed")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_root_directory_is_followed_when_named_explicitly() {
        let tree = TempTree::new("linked-root-dir");
        tree.write("real/src/lib.rs", "fn ok() {}\n");
        std::os::unix::fs::symlink(tree.root.join("real/src"), tree.root.join("crate"))
            .expect("symlink root directory");

        let collection = collect(&tree.root.join("crate"));
        assert_eq!(displays(&collection), vec!["lib.rs"]);
        assert!(collection.skipped.is_empty(), "{:?}", collection.skipped);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_root_file_is_audited_under_its_own_file_name() {
        let tree = TempTree::new("linked-root-file");
        let real = tree.write("real.rs", "fn ok() {}\n");
        let link = tree.root.join("link.rs");
        std::os::unix::fs::symlink(&real, &link).expect("symlink root file");

        let collection = collect(&link);
        assert_eq!(displays(&collection), vec!["link.rs"]);
    }

    #[test]
    fn excluded_directories_are_pruned_and_listed_when_collecting() {
        let tree = TempTree::new("pruned");
        tree.write("src/lib.rs", "fn ok() {}\n");
        tree.write("target/gen.rs", "fn gen() {}\n");

        let collection =
            collect_sources(&tree.root, &filter(&[], &["target"])).expect("collect temp tree");
        assert_eq!(displays(&collection), vec!["src/lib.rs"]);
        assert_eq!(
            collection.skipped,
            vec![(tree.root.join("target"), "--exclude")]
        );
    }

    // ---- #141: auth rule exemptions -------------------------------------

    #[test]
    fn auth_suppression_allows_intentional_open_entry_points() {
        let src = r#"
#[contractimpl]
impl Contract {
    #[allow(soroban_testkit::missing_require_auth)]
    pub fn open_scoped(who: Address) {}

    #[allow(missing_require_auth)]
    pub fn open_unscoped(who: Address) {}

    #[allow(testkit::missing_require_auth)]
    pub fn open_testkit(who: Address) {}

    #[allow(clippy::too_many_arguments, soroban_testkit::missing_require_auth)]
    pub fn open_combined(who: Address) {}

    pub fn unannotated(who: Address) {}
}

#[allow(soroban_testkit::missing_require_auth)]
#[contractimpl]
impl OpenImpl {
    pub fn init(admin: Address) {}
}
"#;
        assert_eq!(auth_findings(src), vec![16]);
    }

    #[test]
    fn malformed_allow_annotations_do_not_suppress_or_panic() {
        let src = r#"
#[contractimpl]
impl Contract {
    #[allow]
    pub fn bare_allow(who: Address) {}

    #[allow = "missing_require_auth"]
    pub fn name_value_allow(who: Address) {}

    #[allow()]
    pub fn empty_allow(who: Address) {}

    #[allow(123)]
    pub fn literal_allow(who: Address) {}

    #[allow(unused_variables)]
    pub fn unrelated_allow(who: Address) {}

    #[allow(clippy::missing_require_auth)]
    pub fn wrong_scope_allow(who: Address) {}
}
"#;
        assert_eq!(auth_findings(src), vec![5, 8, 11, 14, 17, 20]);
    }

    // ---- #135: authorization checked in helper --------------------------

    #[test]
    fn delegated_helper_direct_check_satisfies_auth_rule() {
        let src = r#"
fn check_caller(caller: &Address) {
    caller.require_auth();
}

impl Contract {
    fn verify_self(&self, user: &Address) {
        user.require_auth_for_args(());
    }

    fn assert_admin(admin: &Address) {
        admin.require_auth();
    }
}

#[contractimpl]
impl Contract {
    pub fn via_free_fn(env: Env, caller: Address) {
        check_caller(&caller);
    }

    pub fn via_self_method(&self, env: Env, user: Address) {
        self.verify_self(&user);
    }

    pub fn via_assoc_fn(env: Env, admin: Address) {
        Self::assert_admin(&admin);
    }
}
"#;
        assert_eq!(auth_findings(src), Vec::<usize>::new());
    }

    #[test]
    fn delegated_helper_indirect_check_satisfies_auth_rule() {
        let src = r#"
fn step_one(user: &Address) {
    step_two(user);
}

fn step_two(user: &Address) {
    user.require_auth();
}

#[contractimpl]
impl Contract {
    pub fn execute(env: Env, user: Address) {
        step_one(&user);
    }
}
"#;
        assert_eq!(auth_findings(src), Vec::<usize>::new());
    }

    #[test]
    fn recursive_helpers_without_require_auth_still_report() {
        let src = r#"
fn ping(a: &Address) {
    pong(a);
}

fn pong(a: &Address) {
    ping(a);
}

#[contractimpl]
impl Contract {
    pub fn execute(env: Env, user: Address) {
        ping(&user);
    }
}
"#;
        assert_eq!(auth_findings(src), vec![12]);
    }

    // ---- #140: arithmetic i128 reference tracking -----------------------

    #[test]
    fn i128_reference_parameters_and_deref_arithmetic_are_detected() {
        let src = r#"
fn add_ref(a: &i128) -> i128 {
    *a + 1
}

fn sub_mut_ref(a: &mut i128) -> i128 {
    *a - 2
}
"#;
        assert_eq!(
            rules_of(src, &[Rule::UncheckedI128Arithmetic]),
            vec![
                ("unchecked-i128-arithmetic", 3),
                ("unchecked-i128-arithmetic", 7),
            ]
        );
    }

    #[test]
    fn i128_simple_aliases_and_reference_bindings_are_detected() {
        let src = r#"
type Balance = i128;

fn aliases(a: i128, b: Balance) -> i128 {
    let alias = a;
    let r = &a;
    let deref_alias = *r;
    let x = alias + 1;
    let y = *r * 2;
    let z = deref_alias - 3;
    b / 2
}
"#;
        assert_eq!(
            rules_of(src, &[Rule::UncheckedI128Arithmetic]),
            vec![
                ("unchecked-i128-arithmetic", 8),
                ("unchecked-i128-arithmetic", 9),
                ("unchecked-i128-arithmetic", 10),
                ("unchecked-i128-arithmetic", 11),
            ]
        );
    }

    #[test]
    fn non_i128_aliases_and_references_are_not_flagged() {
        let src = r#"
fn safe_u128(a: u128) -> u128 {
    let b = a;
    let r = &b;
    *r + 1
}
"#;
        assert_eq!(
            rules_of(src, &[Rule::UncheckedI128Arithmetic]),
            Vec::<(&'static str, usize)>::new()
        );
    }

    // ---- #137: qualified Address parameter detection --------------------

    #[test]
    fn qualified_and_aliased_address_parameters_are_detected() {
        let src = r#"
use soroban_sdk::Address as AccountId;
type UserAddress = soroban_sdk::Address;
type ChainedAddress = UserAddress;

#[contractimpl]
impl Contract {
    pub fn pay_qualified(to: soroban_sdk::Address) {}
    pub fn pay_rooted(to: ::soroban_sdk::Address) {}
    pub fn pay_ref_qualified(to: &soroban_sdk::Address) {}
    pub fn pay_use_alias(to: AccountId) {}
    pub fn pay_ref_use_alias(to: &AccountId) {}
    pub fn pay_type_alias(to: UserAddress) {}
    pub fn pay_chained_alias(to: ChainedAddress) {}
}
"#;
        assert_eq!(auth_findings(src), vec![8, 9, 10, 11, 12, 13, 14]);
    }

    // ---- #641: direct unwrap of a storage get result -------------------

    #[test]
    fn direct_storage_get_unwraps_are_reported_at_the_unwrap_line_only() {
        let direct = "fn f(env: Env) -> i128 {\n    let a = env\n        .storage()\n        .temporary()\n        .get(&K)\n        .unwrap();\n    env.storage().persistent().get::<_, i128>(&K).unwrap()\n}\n";
        assert_eq!(
            rules_of(direct, &[Rule::UncheckedStorageUnwrap]),
            vec![
                ("unchecked-storage-unwrap", 6),
                ("unchecked-storage-unwrap", 7),
            ]
        );

        // Fallbacks, a read held in a binding first, and unrelated Options
        let clean = r#"
fn f(env: Env, map: Map<u32, i128>, opt: Option<i128>) -> i128 {
    let a = env.storage().persistent().get::<_, i128>(&K).unwrap_or(0);
    let b = env.storage().temporary().get::<_, i128>(&K).unwrap_or_default();
    let c = map.get(&1).unwrap();
    let d = opt.unwrap();
    let stored = env.storage().persistent().get::<_, i128>(&K);
    let e = stored.unwrap();
    a + b + c + d + e
}
"#;
        assert_eq!(
            rules_of(clean, &[Rule::UncheckedStorageUnwrap]),
            Vec::<(&'static str, usize)>::new()
        );

        // A nested function's unwrap is reported once, for that function only,
        // and the rule runs only when selected
        let nested = "#[contractimpl]\nimpl C {\npub fn f(env: Env) -> i128 {\n    fn g(env: Env) -> i128 {\n        env.storage().temporary().get(&K).unwrap()\n    }\n    g(env)\n}\n}\n";
        assert_eq!(
            rules_of(nested, &[Rule::UncheckedStorageUnwrap]),
            vec![("unchecked-storage-unwrap", 5)]
        );
        let mut all = rules_of(nested, &Rule::ALL);
        all.sort();
        assert_eq!(
            all,
            vec![("missing-ttl-bump", 4), ("unchecked-storage-unwrap", 5)]
        );
    }

    // ---- #642: discarded checked arithmetic results --------------------

    #[test]
    fn discarded_checked_arithmetic_on_an_integer_binding_is_reported() {
        let src = "type Balance = i128;\nfn f(a: u32, b: Balance) -> Option<u32> {\n    a.checked_add(b);\n    let s = a.checked_add(b);\n    let t: u32 = 7;\n    t.checked_sub(1);\n    let k = 3;\n    k.checked_mul(2);\n    a.checked_add(b).unwrap();\n    b.checked_rem(2);\n    a.checked_add(b)\n}\n";
        let expected = vec![
            ("unused-checked-arithmetic", 3),
            ("unused-checked-arithmetic", 6),
            ("unused-checked-arithmetic", 8),
            ("unused-checked-arithmetic", 10),
        ];
        assert_eq!(rules_of(src, &[Rule::UnusedCheckedArithmetic]), expected);
        // Only this rule can fire on this source, so the full rule set agrees
        assert_eq!(rules_of(src, &Rule::ALL), expected);

        // Receivers that are not known integers are not checked
        let non_integer = "fn g(v: Vec<u32>, x: Foo) {\n    v.checked_add(1);\n    x.checked_sub(1);\n}\n";
        assert_eq!(
            rules_of(non_integer, &[Rule::UnusedCheckedArithmetic]),
            Vec::<(&'static str, usize)>::new()
        );

        // A nested function is audited for its own bindings, once
        let nested = "fn outer(a: u32) {\n    fn inner(b: u32) {\n        b.checked_add(1);\n    }\n    a.checked_add(1);\n}\n";
        let mut found = rules_of(nested, &[Rule::UnusedCheckedArithmetic]);
        found.sort();
        assert_eq!(
            found,
            vec![
                ("unused-checked-arithmetic", 3),
                ("unused-checked-arithmetic", 5),
            ]
        );
    }

    #[test]
    fn i128_remainder_negation_and_compound_assignments_are_flagged() {
        let src = r#"
fn ops(mut a: i128, b: i128) -> i128 {
    let rem = a % b;
    let neg = -a;
    a += b;
    a -= 1;
    a *= 2;
    a /= 3;
    a %= 5;
    let lit_neg = -1i128;
    lit_neg
}
"#;
        assert_eq!(
            rules_of(src, &[Rule::UncheckedI128Arithmetic]),
            vec![
                ("unchecked-i128-arithmetic", 3),
                ("unchecked-i128-arithmetic", 4),
                ("unchecked-i128-arithmetic", 5),
                ("unchecked-i128-arithmetic", 6),
                ("unchecked-i128-arithmetic", 7),
                ("unchecked-i128-arithmetic", 8),
                ("unchecked-i128-arithmetic", 9),
            ]
        );
    }

    #[test]
    fn non_i128_remainder_negation_and_compound_assignments_are_not_flagged() {
        let src = r#"
fn safe_u64(mut a: u64, b: u64, mut c: i64) -> i64 {
    let r = a % b;
    a += b;
    a -= 1;
    a *= 2;
    a /= 3;
    a %= 5;
    c = -c;
    c
}
"#;
        assert_eq!(
            rules_of(src, &[Rule::UncheckedI128Arithmetic]),
            Vec::<(&'static str, usize)>::new()
        );
    }

    #[test]
    fn checked_and_saturating_method_chains_are_not_flagged() {
        let src = r#"
fn safe_chains(a: i128, b: i128, c: i128) -> Option<i128> {
    let x = a.checked_add(b)?.checked_mul(c)?;
    let y = x.saturating_add(1).wrapping_sub(2);
    let z = i128::checked_div(y, 3)?;
    Some(z)
}
"#;
        assert_eq!(
            rules_of(src, &[Rule::UncheckedI128Arithmetic]),
            Vec::<(&'static str, usize)>::new()
        );
    }

    #[test]
    fn unchecked_method_forms_and_mixed_chains_are_flagged() {
        let src = r#"
use core::ops::Add;

fn mixed(a: i128, b: i128, c: i128) -> i128 {
    let m1 = a.add(b).mul(c);
    let m2 = a.unchecked_add(b);
    let m3 = i128::add(a, b);
    let m4 = Add::add(a, b);
    let m5 = a.checked_add(b).unwrap() + 1;
    let m6 = (a + b).checked_mul(c).unwrap();
    let m7 = a.checked_add(b + c).unwrap();
    let m8 = a.saturating_add(b) * 2;
    m1 + m2 + m3 + m4 + m5 + m6 + m7 + m8
}
"#;
        assert_eq!(
            rules_of(src, &[Rule::UncheckedI128Arithmetic]),
            vec![
                ("unchecked-i128-arithmetic", 5),
                ("unchecked-i128-arithmetic", 6),
                ("unchecked-i128-arithmetic", 7),
                ("unchecked-i128-arithmetic", 8),
                ("unchecked-i128-arithmetic", 9),
                ("unchecked-i128-arithmetic", 10),
                ("unchecked-i128-arithmetic", 11),
                ("unchecked-i128-arithmetic", 12),
                ("unchecked-i128-arithmetic", 13),
            ]
        );
    }

    // ---- #136: authorization parameter matching -------------------------

    #[test]
    fn require_auth_on_wrong_address_or_non_param_is_flagged() {
        let src = r#"
#[contractimpl]
impl Contract {
    pub fn wrong_local(env: Env, user: Address) {
        let admin = get_admin(&env);
        admin.require_auth();
    }

    pub fn wrong_field(&self, env: Env, user: Address) {
        self.admin.require_auth();
    }

    pub fn shadowed_param(env: Env, user: Address) {
        let user = get_admin(&env);
        user.require_auth();
    }
}
"#;
        assert_eq!(auth_findings(src), vec![4, 9, 13]);
    }

    #[test]
    fn require_auth_on_tracked_address_parameter_or_alias_passes() {
        let src = r#"
#[contractimpl]
impl Contract {
    pub fn direct(env: Env, user: Address) {
        user.require_auth();
    }

    pub fn via_alias(env: Env, from: Address, to: Address) {
        let signer = from.clone();
        signer.require_auth_for_args(());
    }

    pub fn via_ref(env: Env, owner: &Address) {
        (*owner).require_auth();
    }
}
"#;
        assert_eq!(auth_findings(src), Vec::<usize>::new());
    }

    // ---- legacy-event-publish: opt-in, env.events().publish only ---------

    const LEGACY_EVENT_FIXTURE: &str =
        include_str!("../../tests/fixtures/audit/legacy_event_publish.rs");

    #[test]
    fn legacy_event_publish_runs_only_when_named() {
        assert!(!selected_rules(&[], &[])
            .unwrap()
            .contains(&Rule::LegacyEventPublish));
        assert_eq!(
            selected_rules(&[Rule::LegacyEventPublish], &[]).unwrap(),
            vec![Rule::LegacyEventPublish]
        );
    }

    #[test]
    fn legacy_event_publish_flags_the_direct_env_events_publish_call() {
        assert_eq!(
            rules_of(LEGACY_EVENT_FIXTURE, &[Rule::LegacyEventPublish]),
            vec![("legacy-event-publish", 9)]
        );
    }

    #[test]
    fn legacy_event_publish_is_not_part_of_the_default_run() {
        let found = rules_of(LEGACY_EVENT_FIXTURE, &Rule::ALL);
        assert!(
            found.iter().all(|(rule, _)| *rule != "legacy-event-publish"),
            "{found:?}"
        );
    }

    #[test]
    fn typed_event_publish_and_unrelated_publishers_are_not_legacy_findings() {
        let src = "fn f(env: Env, bus: Bus, other: Other) {\n    Transfer::new(1).publish(&env);\n    bus.publish(1);\n    other.events().publish(2);\n}\n";
        assert!(rules_of(src, &[Rule::LegacyEventPublish]).is_empty());
    }

    // ---- #644: render_json output parsed back with serde_json -------------

    fn parse_json(json: &str) -> serde_json::Value {
        serde_json::from_str(json).unwrap_or_else(|err| panic!("invalid JSON ({err}): {json}"))
    }

    #[test]
    fn json_findings_round_trip_quotes_control_characters_and_non_ascii_paths() {
        let file = "src/\"quoted\"\\dir/naïve 文件\u{1}.rs";
        let message = "says \"hi\"\tand\nsplits, bell \u{7}, accent é, emoji 🦀";
        let findings = vec![Finding {
            file: file.to_string(),
            line: 3,
            column: Some(7),
            rule: "missing-ttl-bump",
            severity: "warning",
            message: message.to_string(),
        }];
        let value = parse_json(&render_json(&findings, &[], 0, &Rule::ALL));
        let finding = &value["findings"][0];
        assert_eq!(finding["file"].as_str(), Some(file));
        assert_eq!(finding["message"].as_str(), Some(message));
        assert_eq!(finding["rule"].as_str(), Some("missing-ttl-bump"));
        assert_eq!(finding["severity"].as_str(), Some("warning"));
    }

    #[test]
    fn json_skipped_records_round_trip_quotes_and_non_ascii_paths() {
        let file = "crates/\"odd\" ü/lib.rs";
        let message = "expected `,`\n\tfound `}` \\ end";
        let skipped = vec![Skipped {
            file: file.to_string(),
            line: 4,
            column: 9,
            message: message.to_string(),
        }];
        let value = parse_json(&render_json(&[], &skipped, 0, &Rule::ALL));
        let record = &value["skipped"][0];
        assert_eq!(record["file"].as_str(), Some(file));
        assert_eq!(record["message"].as_str(), Some(message));
        assert_eq!(record["line"].as_u64(), Some(4));
        assert_eq!(record["column"].as_u64(), Some(9));
    }

    #[test]
    fn json_array_lengths_match_the_reported_counts() {
        let finding = |line| Finding {
            file: "lib.rs".to_string(),
            line,
            column: None,
            rule: "missing-require-auth",
            severity: "warning",
            message: "m".to_string(),
        };
        let findings = vec![finding(1), finding(2)];
        let skipped = vec![Skipped {
            file: "bad.rs".to_string(),
            line: 1,
            column: 1,
            message: "m".to_string(),
        }];
        let value = parse_json(&render_json(
            &findings,
            &skipped,
            0,
            &[Rule::MissingTtlBump, Rule::MissingRequireAuth],
        ));
        assert_eq!(value["findings"].as_array().map(Vec::len), Some(2));
        assert_eq!(value["skipped"].as_array().map(Vec::len), Some(1));
        assert_eq!(value["rules"].as_array().map(Vec::len), Some(2));
        assert_eq!(value["finding_count"].as_u64(), Some(2));
    }

    #[test]
    fn json_numeric_fields_are_numbers_and_null_column_is_null() {
        let findings = vec![
            Finding {
                file: "a.rs".to_string(),
                line: 12,
                column: Some(30),
                rule: "unchecked-i128-arithmetic",
                severity: "warning",
                message: "m".to_string(),
            },
            Finding {
                file: "b.rs".to_string(),
                line: 5,
                column: None,
                rule: "missing-ttl-bump",
                severity: "warning",
                message: "m".to_string(),
            },
        ];
        let value = parse_json(&render_json(&findings, &[], 0, &Rule::ALL));
        assert_eq!(value["schema_version"].as_u64(), Some(1));
        assert_eq!(value["findings"][0]["line"].as_u64(), Some(12));
        assert_eq!(value["findings"][0]["column"].as_u64(), Some(30));
        assert!(value["findings"][1]["column"].is_null());
        assert!(value["findings"][1]["line"].is_u64());
    }

    #[test]
    fn question_mark_matches_one_unicode_scalar() {
        assert!(match_segment(b"?.rs", "é.rs".as_bytes()));
        assert!(match_segment(b"?.rs", "😀.rs".as_bytes()));
        assert!(!match_segment(b"??.rs", "é.rs".as_bytes()));
        assert!(match_segment(b"??.rs", "éé.rs".as_bytes()));
        assert!(match_segment(b"*?.rs", "é.rs".as_bytes()));
        assert!(!match_segment(b"?.rs", ".rs".as_bytes()));
    }

    #[test]
    fn json_empty_collections_are_empty_arrays() {
        let value = parse_json(&render_json(&[], &[], 0, &[]));
        assert_eq!(value["findings"].as_array().map(Vec::len), Some(0));
        assert_eq!(value["skipped"].as_array().map(Vec::len), Some(0));
        assert_eq!(value["rules"].as_array().map(Vec::len), Some(0));
        assert_eq!(value["finding_count"].as_u64(), Some(0));
        assert_eq!(value["disclaimer"].as_str(), Some(DISCLAIMER));
    }

    fn match_segment_reference(glob: &[u8], name: &[u8]) -> bool {
        match glob.split_first() {
            None => name.is_empty(),
            Some((b'*', rest)) => (0..=name.len())
                .filter(|&skip| name.get(skip).is_none_or(|&b| b & 0xC0 != 0x80))
                .any(|skip| match_segment_reference(rest, &name[skip..])),
            Some((b'?', rest)) => match name.first() {
                None => false,
                Some(&first) => {
                    let len = utf8_char_len(first).min(name.len());
                    match_segment_reference(rest, &name[len..])
                }
            },
            Some((c, rest)) => name.first() == Some(c) && match_segment_reference(rest, &name[1..]),
        }
    }

    fn all_strings(alphabet: &[&str], max_len: usize) -> Vec<String> {
        let mut out = vec![String::new()];
        let mut frontier = vec![String::new()];
        for _ in 0..max_len {
            let next: Vec<String> = frontier
                .iter()
                .flat_map(|s| alphabet.iter().map(move |a| format!("{s}{a}")))
                .collect();
            out.extend(next.iter().cloned());
            frontier = next;
        }
        out
    }

    #[test]
    fn segment_matcher_agrees_with_the_reference_on_all_short_inputs() {
        let globs = all_strings(&["a", "*", "?"], 4);
        let names = all_strings(&["a", "b", "é"], 4);
        for glob in &globs {
            for name in &names {
                assert_eq!(
                    match_segment(glob.as_bytes(), name.as_bytes()),
                    match_segment_reference(glob.as_bytes(), name.as_bytes()),
                    "glob {glob:?} against name {name:?}"
                );
            }
        }
    }

    #[test]
    fn segment_matcher_handles_a_long_repeated_star_mismatch() {
        // With forty stars and a final `b` that never appears, the recursive
        // reference would try every split of the 2000-byte name. The
        // single-pass matcher does a bounded amount of work and returns.
        let name = "a".repeat(2000);
        let mismatch = format!("{}b", "*a".repeat(40));
        assert!(!match_segment(mismatch.as_bytes(), name.as_bytes()));
        let match_all = "*a".repeat(40);
        assert!(match_segment(match_all.as_bytes(), name.as_bytes()));
    }

    fn collect_aliases(src: &str) -> (HashSet<String>, HashSet<String>) {
        let file = syn::parse_file(src).expect("test source parses");
        let mut helpers = HashMap::new();
        let mut address_aliases = HashSet::new();
        let mut i128_aliases = HashSet::new();
        collect_file_items(&file, &mut helpers, &mut address_aliases, &mut i128_aliases);
        (address_aliases, i128_aliases)
    }

    #[test]
    fn long_alias_chain_is_recognised_in_either_source_order() {
        let mut lines = vec!["type L0 = i128;\n".to_string()];
        lines.extend((1..=12).map(|i| format!("type L{i} = L{};\n", i - 1)));
        let forward: String = lines.concat();
        let reverse: String = lines.iter().rev().cloned().collect();
        for src in [forward, reverse] {
            let (_, i128_aliases) = collect_aliases(&src);
            for i in 0..=12 {
                assert!(i128_aliases.contains(&format!("L{i}")), "L{i} missing in:\n{src}");
            }
        }
    }

    #[test]
    fn alias_cycle_without_a_concrete_base_is_not_classified() {
        let (address_aliases, i128_aliases) = collect_aliases("type A = B;\ntype B = A;\n");
        assert!(address_aliases.is_empty());
        assert!(i128_aliases.is_empty());
    }
}
