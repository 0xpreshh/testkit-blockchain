//! Regression coverage for the isolated limits probe process.
use super::*;

#[test]
fn bounds_distinguish_cap_from_a_measured_failure() {
    assert_eq!(boundary_kind(None), "search_cap_reached");
    assert_eq!(boundary_kind(Some(8)), "measured_failure");
    let result = find_ladder_bounds(4, SEARCH_CEILING, |values: &[u32]| {
        Ok(Some(values.iter().map(|_| true).collect()))
    })
    .unwrap();
    assert_eq!(result, Search::Done((Some(SEARCH_CEILING), None)));
}

#[test]
fn json_reports_the_boundary_without_removing_legacy_fields() {
    let args = LimitsArgs {
        contract: "fixture.wasm".into(),
        function: "run".into(),
        ramp: "amount".into(),
        start: 0,
        step: 1,
        stop: None,
        jobs: 1,
        probe_timeout: 120,
        repeat: 1,
        dry_run: false,
        bool_defaults: Vec::new(),
        auth_mode: AuthMode::All,
        json: true,
    };
    let cost = Measured {
        instructions: Spread::of(vec![100]),
        memory_bytes: Spread::of(vec![200]),
    };
    let capped: serde_json::Value = serde_json::from_str(&render_json(
        &args,
        7,
        &cost,
        None,
        None,
        i64::from(SEARCH_CEILING),
        None,
    ))
    .unwrap();
    assert_eq!(capped["schema_version"], 1);
    assert_eq!(capped["last_successful"], 7);
    assert_eq!(capped["boundary"]["kind"], "search_cap_reached");
    assert_eq!(capped["boundary"]["search_ceiling"], SEARCH_CEILING);
    assert!(capped["boundary"]["first_failing"].is_null());

    let measured: serde_json::Value = serde_json::from_str(&render_json(
        &args,
        7,
        &cost,
        Some(8),
        Some("contract_rejected"),
        i64::from(SEARCH_CEILING),
        None,
    ))
    .unwrap();
    assert_eq!(measured["boundary"]["kind"], "measured_failure");
    assert_eq!(measured["boundary"]["first_failing"], 8);
    assert_eq!(measured["boundary"]["failure_outcome"], "contract_rejected");
}

#[test]
fn json_reports_repeat_spread_and_generated_items_for_vec_ramps() {
    let args = LimitsArgs {
        contract: "fixture.wasm".into(),
        function: "batch_payout".into(),
        ramp: "recipients".into(),
        start: 0,
        step: 1,
        stop: None,
        jobs: 1,
        probe_timeout: 120,
        repeat: 3,
        dry_run: false,
        bool_defaults: Vec::new(),
        auth_mode: AuthMode::All,
        json: true,
    };
    let cost = Measured {
        instructions: Spread::of(vec![30, 10, 20]),
        memory_bytes: Spread::of(vec![5, 7, 6]),
    };
    let doc: serde_json::Value = serde_json::from_str(&render_json(
        &args,
        512,
        &cost,
        None,
        None,
        i64::from(MAX_VEC_RAMP_ITEMS),
        Some(512),
    ))
    .unwrap();
    assert_eq!(doc["generated_items"], 512);
    assert_eq!(doc["instructions"], 20, "top-level figure is the median");
    assert_eq!(doc["memory_bytes"], 6);
    assert_eq!(doc["measurements"]["repeats"], 3);
    assert_eq!(doc["measurements"]["instructions"]["min"], 10);
    assert_eq!(doc["measurements"]["instructions"]["max"], 30);
    assert_eq!(doc["measurements"]["memory_bytes"]["median"], 6);
    assert_eq!(doc["boundary"]["search_ceiling"], MAX_VEC_RAMP_ITEMS);

    // An integer ramp has no item count.
    let integer = LimitsArgs {
        ramp: "amount".into(),
        function: "run".into(),
        ..args
    };
    let doc: serde_json::Value = serde_json::from_str(&render_json(
        &integer,
        7,
        &cost,
        None,
        None,
        i64::from(SEARCH_CEILING),
        None,
    ))
    .unwrap();
    assert!(doc["generated_items"].is_null());
}

#[test]
fn zero_timeout_is_rejected_before_accessing_a_contract() {
    let args = LimitsArgs {
        contract: "missing.wasm".into(),
        function: "run".into(),
        ramp: "amount".into(),
        start: 0,
        step: 1,
        stop: None,
        jobs: 1,
        probe_timeout: 0,
        repeat: 1,
        dry_run: false,
        bool_defaults: Vec::new(),
        auth_mode: AuthMode::All,
        json: false,
    };
    let output = super::super::output::Output {
        verbosity: super::super::output::Verbosity::Quiet,
        color: false,
    };
    let error = run(args, output).unwrap_err();
    assert!(error.0.contains("--probe-timeout must be at least 1"));
}

#[cfg(unix)]
fn executable_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o700);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

/// Runs a probe against a script that was just written by `executable_script`,
/// retrying only when the launch fails with `ETXTBSY` ("Text file busy").
///
/// Tests run on parallel threads. If another test forks a child while this
/// script's file is still open for writing, the child briefly inherits that
/// write descriptor and the kernel refuses to execute the script until it
/// closes. The window is tiny, so a short retry is enough. Production probes
/// always run the CLI's own, already-built binary and never see this race.
#[cfg(unix)]
fn run_script_probe(
    executable: &Path,
    args: &LimitsArgs,
    value: i64,
    timeout: Duration,
    verbose: bool,
) -> ProbeResult {
    const ETXTBSY_RETRIES: usize = 50;
    for _ in 0..ETXTBSY_RETRIES {
        let result = run_probe_process(
            executable,
            Path::new("fixture.wasm"),
            args,
            value,
            timeout,
            verbose,
        );
        match &result.outcome {
            ProbeExit::LaunchFailed(message) if message.contains("os error 26") => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => return result,
        }
    }
    run_probe_process(
        executable,
        Path::new("fixture.wasm"),
        args,
        value,
        timeout,
        verbose,
    )
}

#[cfg(unix)]
fn fixture_args() -> LimitsArgs {
    LimitsArgs {
        contract: "fixture.wasm".into(),
        function: "run".into(),
        ramp: "amount".into(),
        start: 0,
        step: 1,
        stop: None,
        jobs: 1,
        probe_timeout: 120,
        repeat: 1,
        dry_run: false,
        bool_defaults: Vec::new(),
        auth_mode: AuthMode::All,
        json: false,
    }
}

#[cfg(unix)]
#[test]
fn subprocess_exit_classification_and_verbose_output() {
    let temp = ProbeScratch::create().unwrap();
    let args = fixture_args();
    for (name, shell, expected) in [
        ("success", "exit 0", ProbeExit::Success),
        (
            "rejection",
            "echo contract-rejected >&2; exit 10",
            ProbeExit::ContractRejected,
        ),
        ("abort", "exit 134", ProbeExit::HostAborted),
        (
            "setup",
            "echo invalid-setup >&2; exit 1",
            ProbeExit::LaunchFailed("probe setup failed; inspect --verbose diagnostics".into()),
        ),
    ] {
        let executable = executable_script(temp.path(), name, shell);
        let verbose = run_script_probe(&executable, &args, 17, Duration::from_secs(5), true);
        assert_eq!(verbose.outcome, expected, "{name}");
        if name == "rejection" {
            assert!(verbose.diagnostic.unwrap().contains("contract-rejected"));
            let quiet =
                run_script_probe(&executable, &args, 17, Duration::from_secs(5), false);
            assert!(quiet.diagnostic.is_none());
        }
    }
    let missing = run_probe_process(
        &temp.path().join("missing"),
        Path::new("fixture.wasm"),
        &args,
        17,
        Duration::from_secs(5),
        false,
    );
    assert!(matches!(missing.outcome, ProbeExit::LaunchFailed(_)));
}

#[cfg(unix)]
#[test]
fn hung_subprocess_times_out_and_is_reaped() {
    let temp = ProbeScratch::create().unwrap();
    let executable = executable_script(temp.path(), "hang", "while :; do :; done");
    let start = Instant::now();
    let result = run_script_probe(
        &executable,
        &fixture_args(),
        19,
        Duration::from_millis(75),
        true,
    );
    assert_eq!(result.outcome, ProbeExit::TimedOut);
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[cfg(unix)]
#[test]
fn verbose_diagnostics_are_bounded() {
    let temp = ProbeScratch::create().unwrap();
    let executable = executable_script(
        temp.path(),
        "noisy",
        "i=0; while [ \"$i\" -lt 3000 ]; do echo 'diagnostic line' >&2; i=$((i + 1)); done; exit 10",
    );
    let result = run_script_probe(
        &executable,
        &fixture_args(),
        3,
        Duration::from_secs(5),
        true,
    );
    assert_eq!(result.outcome, ProbeExit::ContractRejected);
    let stderr = result.diagnostic.unwrap();
    assert!(stderr.len() < MAX_PROBE_STDERR_BYTES + 100);
    assert!(stderr.contains("child stderr truncated at 8192 bytes"));
}

// --- #608: zero-length Vec ramps must not generate a throwaway element ---

fn vec_of(element: ScSpecTypeDef) -> ScSpecTypeDef {
    use soroban_sdk::xdr::ScSpecTypeVec;
    ScSpecTypeDef::Vec(Box::new(ScSpecTypeVec {
        element_type: Box::new(element),
    }))
}

#[test]
fn zero_length_vec_ramp_does_not_consume_a_generated_address() {
    let addresses = vec_of(ScSpecTypeDef::Address);
    let env = Env::default();
    ramp_val(&env, &addresses, 0).unwrap();
    let after_empty = Address::generate(&env);

    let control_env = Env::default();
    let control = Address::generate(&control_env);
    assert_eq!(
        after_empty, control,
        "a zero-length ramp must not generate a throwaway element"
    );
}

#[test]
fn unsupported_vec_elements_are_rejected_even_at_zero_length() {
    use soroban_sdk::xdr::ScSpecTypeMap;
    let map = ScSpecTypeDef::Map(Box::new(ScSpecTypeMap {
        key_type: Box::new(ScSpecTypeDef::Symbol),
        value_type: Box::new(ScSpecTypeDef::U32),
    }));
    let err = ramp_val(&Env::default(), &vec_of(map), 0)
        .expect_err("Map elements cannot be ramped");
    assert!(err.0.contains("`Map<Symbol, u32>`"), "{err}");
}

#[test]
fn vec_ramps_generate_exactly_n_addresses_for_n_items() {
    use soroban_sdk::TryFromVal;
    let addresses = vec_of(ScSpecTypeDef::Address);
    let env = Env::default();
    let val = ramp_val(&env, &addresses, 3).unwrap();
    let items = SVec::<Address>::try_from_val(&env, &val).unwrap();
    assert_eq!(items.len(), 3);
    assert_ne!(items.get(0), items.get(1));
    assert_ne!(items.get(1), items.get(2));
}

// --- #609 / #610 / #611: measurement accounting, isolation, cancellation ---

#[test]
fn parse_measure_response_accepts_two_counts_and_rejects_malformed() {
    assert_eq!(parse_measure_response("12 34\n").unwrap(), (12, 34));
    assert!(parse_measure_response("").is_err());
    assert!(parse_measure_response("12").is_err());
    assert!(parse_measure_response("12 34 56").is_err());
    assert!(parse_measure_response("nope 34").is_err());
}

#[test]
fn cancellation_after_one_sample_stops_later_repeats() {
    CANCELLED.store(false, Ordering::Relaxed);
    let mut calls = 0usize;
    let result = collect_measurements(5, || {
        calls += 1;
        if calls == 1 {
            CANCELLED.store(true, Ordering::Relaxed);
        }
        Ok((calls as u64 * 10, calls as u64 * 2))
    })
    .unwrap();
    assert!(result.is_none(), "incomplete medians must not be final");
    assert_eq!(calls, 1, "no later sample runs after cancellation");
    CANCELLED.store(false, Ordering::Relaxed);
}

#[test]
fn completed_repeats_keep_the_full_summary() {
    CANCELLED.store(false, Ordering::Relaxed);
    let mut calls = 0usize;
    let measured = collect_measurements(5, || {
        calls += 1;
        Ok((calls as u64 * 10, calls as u64 * 2))
    })
    .unwrap()
    .unwrap();
    assert_eq!(calls, 5);
    assert_eq!(measured.instructions.samples, 5);
    assert_eq!(measured.memory_bytes.samples, 5);
    assert_eq!(measured.instructions.median, 30);
    CANCELLED.store(false, Ordering::Relaxed);
}

#[cfg(unix)]
#[test]
fn measurement_abort_is_a_controlled_error_and_leaves_the_parent_alive() {
    let temp = ProbeScratch::create().unwrap();
    let executable = executable_script(temp.path(), "measure-abort", "exit 134");
    let args = fixture_args();
    let result = run_measure_process(
        &executable,
        &temp,
        Path::new("fixture.wasm"),
        &args,
        7,
        Duration::from_secs(5),
    );
    let err = result.expect_err("abort must not return costs");
    assert!(err.0.contains("host_aborted"), "{err}");
}

#[cfg(unix)]
#[test]
fn successful_measurements_return_the_checked_resource_response() {
    let temp = ProbeScratch::create().unwrap();
    let executable = executable_script(temp.path(), "measure-ok", "echo '11 22'");
    let args = fixture_args();
    let (instructions, memory_bytes) = run_measure_process(
        &executable,
        &temp,
        Path::new("fixture.wasm"),
        &args,
        7,
        Duration::from_secs(5),
    )
    .unwrap();
    assert_eq!((instructions, memory_bytes), (11, 22));
}

#[test]
fn probe_values_are_checked_against_public_search_bounds() {
    // Above the scalar ceiling and a negative unsigned value are rejected.
    assert!(validate_probe_value(&ScSpecTypeDef::U32, i64::from(SEARCH_CEILING) + 1).is_err());
    assert!(validate_probe_value(&ScSpecTypeDef::U32, -1).is_err());
    // Exact valid endpoints, including the negative bound for a signed type.
    assert!(validate_probe_value(&ScSpecTypeDef::U32, 0).is_ok());
    assert!(validate_probe_value(&ScSpecTypeDef::U32, i64::from(SEARCH_CEILING)).is_ok());
    assert!(validate_probe_value(&ScSpecTypeDef::I32, -i64::from(SEARCH_CEILING)).is_ok());
    assert!(validate_probe_value(&ScSpecTypeDef::I32, i64::from(SEARCH_CEILING)).is_ok());
}

#[test]
fn stop_is_an_inclusive_directional_bound() {
    // Ascending, step that does not land on stop: never probe past stop.
    let (plan, ceiling) = ramp_plan(0, 3, Some(10), &ScSpecTypeDef::I32).unwrap();
    assert!(plan.value_at(ceiling) <= 10);
    assert!(plan.value_at(ceiling + 1) > 10);
    // Descending likewise.
    let (plan, ceiling) = ramp_plan(0, -3, Some(-10), &ScSpecTypeDef::I32).unwrap();
    assert!(plan.value_at(ceiling) >= -10);
    assert!(plan.value_at(ceiling + 1) < -10);
    // A bound behind the start is rejected.
    assert!(ramp_plan(10, 1, Some(5), &ScSpecTypeDef::I32).is_err());
    assert!(ramp_plan(10, -1, Some(15), &ScSpecTypeDef::I32).is_err());
}

#[test]
fn later_speculative_errors_do_not_replace_a_known_rejection() {
    // Rejection followed by timeout is the same as a single-worker search
    // that stops at the rejection.
    let mut failure_kinds = BTreeMap::new();
    let outcomes = fold_probe_batch(
        [
            (1u32, ProbeResult { outcome: ProbeExit::ContractRejected, diagnostic: None }),
            (2u32, ProbeResult { outcome: ProbeExit::TimedOut, diagnostic: None }),
        ],
        &mut failure_kinds,
        120,
    )
    .unwrap()
    .unwrap();
    assert_eq!(outcomes, vec![false]);
    assert_eq!(failure_kinds.get(&1), Some(&ProbeExit::ContractRejected));
    // A timeout before any decisive outcome remains a hard error.
    let err = fold_probe_batch(
        [
            (1u32, ProbeResult { outcome: ProbeExit::TimedOut, diagnostic: None }),
            (2u32, ProbeResult { outcome: ProbeExit::ContractRejected, diagnostic: None }),
        ],
        &mut BTreeMap::new(),
        120,
    )
    .unwrap_err();
    assert!(err.0.contains("timed out"), "{err}");
}

#[cfg(unix)]
#[test]
fn malformed_measure_response_is_a_controlled_error() {
    let temp = ProbeScratch::create().unwrap();
    let executable = executable_script(temp.path(), "measure-bad", "echo oops");
    let args = fixture_args();
    let err = run_measure_process(
        &executable,
        &temp,
        Path::new("fixture.wasm"),
        &args,
        7,
        Duration::from_secs(5),
    )
    .expect_err("malformed response is refused");
    assert!(err.0.contains("measurement response"), "{err}");
}

#[cfg(unix)]
#[test]
fn concurrent_probes_use_independent_scratch_directories() {
    let host = ProbeScratch::create().unwrap();
    let a = executable_script(
        host.path(),
        "iso-a",
        "echo A > same.txt; sleep 0.15; test \"$(cat same.txt)\" = A",
    );
    let b = executable_script(
        host.path(),
        "iso-b",
        "echo B > same.txt; sleep 0.15; test \"$(cat same.txt)\" = B",
    );
    let args = fixture_args();
    let results = probe_concurrently(&[1u32, 2u32], |which| {
        let exe = if which == 1 { &a } else { &b };
        run_probe_process(exe, Path::new("fixture.wasm"), &args, 1, Duration::from_secs(5), false)
    });
    for result in results {
        assert_eq!(result.unwrap().outcome, ProbeExit::Success);
    }
}

// --- #606 & #607: first-probe failure message direction and cause ---

#[test]
fn descending_first_failure_reports_actual_start_and_direction() {
    let plan = RampPlan { start: 10, step: -2 };
    let msg = format_first_probe_failure(
        "transfer_batch",
        "count",
        plan,
        10,
        Some(&ProbeExit::ContractRejected),
    );
    assert!(msg.contains("descending"), "{msg}");
    assert!(msg.contains("(10)"), "{msg}");
    assert!(msg.contains("count"), "{msg}");
    assert!(!msg.contains("smallest"), "{msg}");
}

#[test]
fn ascending_zero_start_failure_retains_actionable_advice() {
    let plan = RampPlan { start: 0, step: 1 };
    let msg = format_first_probe_failure(
        "transfer_batch",
        "count",
        plan,
        0,
        Some(&ProbeExit::ContractRejected),
    );
    assert!(msg.contains("ascending"), "{msg}");
    assert!(msg.contains("(0)"), "{msg}");
    assert!(msg.contains("--start"), "{msg}");
    assert!(msg.contains("--verbose"), "{msg}");
}

#[test]
fn first_probe_failure_distinguishes_contract_rejection_and_host_abort() {
    let plan = RampPlan { start: 0, step: 1 };
    let rejected = format_first_probe_failure(
        "work",
        "n",
        plan,
        0,
        Some(&ProbeExit::ContractRejected),
    );
    let aborted = format_first_probe_failure(
        "work",
        "n",
        plan,
        0,
        Some(&ProbeExit::HostAborted),
    );
    assert_ne!(rejected, aborted);
    assert!(rejected.contains("contract_rejected"), "{rejected}");
    assert!(aborted.contains("host_aborted"), "{aborted}");
}

// --- #604: structured partial JSON on interrupted search ---

#[test]
fn interrupted_json_emits_partial_result_with_null_measurements() {
    let mut args = fixture_args();
    args.json = true;
    let raw = render_interrupted_json(&args, 12);
    let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
    assert_eq!(parsed["interrupted"], true);
    assert_eq!(parsed["partial"], true);
    assert_eq!(parsed["last_successful"], 12);
    assert!(parsed["instructions"].is_null());
    assert!(parsed["memory_bytes"].is_null());
    assert!(parsed["measurements"].is_null());
    assert_eq!(parsed["boundary"]["kind"], "interrupted");
    assert_eq!(parsed["boundary"]["proven"], false);

    // Cancellation before any success still exits unsuccessfully.
    let err = report_interrupted(&args, None).unwrap_err();
    assert!(err.0.contains("before any successful probe"), "{err}");
}

// --- #605: structured JSON output during dry run ---

#[test]
fn dry_run_json_reports_bool_override_and_vector_length_without_measurements() {
    use soroban_sdk::xdr::{ScSpecFunctionInputV0, ScSpecTypeDef, ScSpecTypeVec};

    let mut args = fixture_args();
    args.json = true;
    args.dry_run = true;
    args.function = "batch".to_string();
    args.ramp = "items".to_string();

    let func = ScSpecFunctionV0 {
        doc: Default::default(),
        name: "batch".try_into().unwrap(),
        inputs: vec![
            ScSpecFunctionInputV0 {
                doc: Default::default(),
                name: "flag".try_into().unwrap(),
                type_: ScSpecTypeDef::Bool,
            },
            ScSpecFunctionInputV0 {
                doc: Default::default(),
                name: "items".try_into().unwrap(),
                type_: ScSpecTypeDef::Vec(Box::new(ScSpecTypeVec {
                    element_type: Box::new(ScSpecTypeDef::U32),
                })),
            },
        ]
        .try_into()
        .unwrap(),
        outputs: Default::default(),
    };

    let mut bool_defaults = BTreeMap::new();
    bool_defaults.insert("flag".to_string(), true);

    let env = soroban_sdk::Env::default();
    let plan = RampPlan { start: 4, step: 1 };
    let preview = build_args(&env, &func, 1, &bool_defaults, plan.start).unwrap();
    let raw = render_dry_run_json(&args, &func, 1, &bool_defaults, plan, &preview);
    let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid json");

    assert_eq!(parsed["dry_run"], true);
    assert_eq!(parsed["function"], "batch");
    assert_eq!(parsed["ramp"], "items");
    assert_eq!(parsed["ramp_value"], 4);
    assert_eq!(parsed["generated_items"], 4);
    assert!(parsed.get("instructions").is_none());
    assert!(parsed.get("memory_bytes").is_none());
    assert!(parsed.get("measurements").is_none());

    let args_arr = parsed["arguments"].as_array().unwrap();
    assert_eq!(args_arr.len(), 2);
    assert_eq!(args_arr[0]["name"], "flag");
    assert_eq!(args_arr[0]["source"], "bool_default");
    assert_eq!(args_arr[0]["bool_override"], true);
    assert_eq!(args_arr[1]["name"], "items");
    assert_eq!(args_arr[1]["source"], "ramp");
    assert_eq!(args_arr[1]["vector_length"], 4);
}

/// Every index a ladder search probes, in order, for a probe that fails at
/// and above `fail_from` (never, when `None`).
fn ladder_probes(
    ceiling: u32,
    jobs: usize,
    fail_from: Option<u32>,
) -> (Search<LadderBounds>, Vec<u32>) {
    let mut seen = Vec::new();
    let result = find_ladder_bounds(jobs, ceiling, |values: &[u32]| {
        seen.extend_from_slice(values);
        Ok(Some(
            values
                .iter()
                .map(|v| fail_from.is_none_or(|limit| *v < limit))
                .collect(),
        ))
    })
    .unwrap();
    (result, seen)
}

fn assert_no_duplicates(seen: &[u32]) {
    let mut sorted = seen.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), seen.len(), "duplicate probe in {seen:?}");
}

// #600: a cap between powers of two is itself probed before the search is
// reported as capped.
#[test]
fn ladder_probes_a_cap_between_powers_of_two() {
    for jobs in [1, 3] {
        let (result, seen) = ladder_probes(10, jobs, None);
        assert_eq!(result, Search::Done((Some(10), None)), "jobs {jobs}");
        assert_eq!(seen, vec![0, 1, 2, 4, 8, 10], "jobs {jobs}");

        let (result, seen) = ladder_probes(10, jobs, Some(10));
        assert_eq!(result, Search::Done((Some(8), Some(10))), "jobs {jobs}");
        assert_eq!(seen.last(), Some(&10), "jobs {jobs}");
        assert_no_duplicates(&seen);
    }
}

// #600: zero, power-of-two and descending plans end without a repeated
// terminal probe.
#[test]
fn ladder_terminal_probe_is_never_duplicated() {
    let (result, seen) = ladder_probes(0, 2, None);
    assert_eq!(result, Search::Done((Some(0), None)));
    assert_eq!(seen, vec![0]);

    let (result, seen) = ladder_probes(8, 2, None);
    assert_eq!(result, Search::Done((Some(8), None)));
    assert_eq!(seen, vec![0, 1, 2, 4, 8]);

    // 100, 90, ..., 0: index 10 is the last reachable value, 0.
    let (plan, ceiling) = ramp_plan(100, -10, Some(0), &ScSpecTypeDef::U32).unwrap();
    assert_eq!(ceiling, 10);
    let (result, seen) = ladder_probes(ceiling, 1, None);
    assert_eq!(result, Search::Done((Some(10), None)));
    assert_eq!(seen, vec![0, 1, 2, 4, 8, 10]);
    assert_no_duplicates(&seen);
    assert_eq!(plan.value_at(10), 0);
}

/// Ladder + refinement + sampling for a probe that succeeds up to
/// `threshold`, the way `run` chains them. Returns the boundary, the
/// sampled anomaly and every sampling batch.
fn search_and_sample(
    threshold: u32,
    ceiling: u32,
    jobs: usize,
    probe: impl Fn(u32) -> bool,
) -> (u32, Option<u32>, Vec<Vec<u32>>) {
    let mut batch = |values: &[u32]| -> Result<Option<Vec<bool>>, CliError> {
        Ok(Some(values.iter().map(|v| probe(*v)).collect()))
    };
    let Search::Done((Some(lo), Some(hi))) = find_ladder_bounds(jobs, ceiling, &mut batch).unwrap()
    else {
        panic!("expected a bracket around {threshold}");
    };
    let Search::Done(best) = refine_boundary(lo, hi, jobs, &mut batch).unwrap() else {
        panic!("refinement cancelled");
    };
    let mut batches = Vec::new();
    let anomaly = sample_monotonicity(best + 1, hi, 3, jobs, |values: &[u32]| {
        batches.push(values.to_vec());
        Ok(Some(values.iter().map(|v| probe(*v)).collect()))
    })
    .unwrap();
    (best, anomaly, batches)
}

// #601: failures above a clean threshold are expected, not anomalous.
#[test]
fn clean_threshold_yields_no_monotonicity_warning() {
    for jobs in [1, 2, 4] {
        let (best, anomaly, _) = search_and_sample(5, 8, jobs, |v| v <= 5);
        assert_eq!(best, 5, "jobs {jobs}");
        assert_eq!(anomaly, None, "jobs {jobs}");
    }
    // Samples sit strictly above the confirmed failure (6) and below 8.
    assert_eq!(
        sample_monotonicity(6, 8, 3, 1, |values: &[u32]| {
            assert_eq!(values, &[7]);
            Ok(Some(vec![false]))
        })
        .unwrap(),
        None
    );
}

// #601: a success sampled above a confirmed failing index is reported.
#[test]
fn success_above_confirmed_failure_is_reported() {
    for jobs in [1, 2] {
        let anomaly = sample_monotonicity(6, 20, 3, jobs, |values: &[u32]| {
            Ok(Some(values.iter().map(|v| *v == 13).collect()))
        })
        .unwrap();
        assert_eq!(anomaly, Some(13), "jobs {jobs}");
    }
}

// #602: sampling never runs more probes at once than --jobs, and the job
// count does not change which points are sampled or the conclusion.
#[test]
fn sampling_honors_the_jobs_cap() {
    let mut conclusions = Vec::new();
    for jobs in [1, 2] {
        let mut batches: Vec<Vec<u32>> = Vec::new();
        let anomaly = sample_monotonicity(0, 16, 3, jobs, |values: &[u32]| {
            batches.push(values.to_vec());
            Ok(Some(values.iter().map(|_| false).collect()))
        })
        .unwrap();
        let widest = batches.iter().map(Vec::len).max().unwrap();
        assert_eq!(widest, jobs, "jobs {jobs}");
        assert_eq!(batches.concat(), vec![4, 8, 12], "jobs {jobs}");
        conclusions.push(anomaly);
    }
    assert_eq!(conclusions, vec![None, None]);
}

// #603: the revalidation warning names the value and stays off the JSON
// stream, which parses as exactly one document in every verbosity.
#[test]
fn revalidation_warning_stays_off_the_json_stream() {
    use crate::commands::output::Verbosity;

    let warning = revalidation_warning("amount", 42);
    assert!(warning.contains("amount = 42"), "{warning}");

    let args = LimitsArgs {
        json: true,
        ..fixture_args()
    };
    let cost = Measured {
        instructions: Spread::of(vec![100]),
        memory_bytes: Spread::of(vec![200]),
    };
    let stdout = render_json(
        &args,
        42,
        &cost,
        Some(43),
        Some("contract_rejected"),
        100,
        None,
    );
    let mut stream = serde_json::Deserializer::from_str(&stdout).into_iter::<serde_json::Value>();
    assert_eq!(stream.next().unwrap().unwrap()["last_successful"], 42);
    assert!(
        stream.next().is_none(),
        "stdout must hold one JSON document"
    );
    assert!(!stdout.contains("warning"));

    // The warning goes to the diagnostic stream in normal and verbose modes
    // and is silenced only by --quiet; stdout keeps just the document.
    for verbosity in [Verbosity::Normal, Verbosity::Verbose, Verbosity::Quiet] {
        let out = Output {
            verbosity,
            color: false,
        };
        let mut stderr = Vec::new();
        out.warn_to(&mut stderr, &warning);
        let stderr = String::from_utf8(stderr).unwrap();
        assert_eq!(
            stderr.contains("amount = 42"),
            verbosity != Verbosity::Quiet,
            "{verbosity:?}"
        );
    }
}
