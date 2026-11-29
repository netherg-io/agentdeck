//! Golden-file test: the Rust `agentdeck route` output must match the committed
//! snapshots in `tests/golden/route/` (captured once from the legacy Node
//! `route.mjs`; `UPDATE_GOLDEN=1` rewrites them from the Rust output).
//! No real API calls, no real key file, no Node needed.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn workspace_root() -> PathBuf {
    let mut d = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    d.pop();
    d.pop();
    d
}

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden/route")
        .join(format!("{name}.json"))
}

/// Canonicalize run-specific drift so goldens compare equal across runs:
/// wall-clock drift between fixture setup and the run leaks into
/// `resets in Xh` / `resetsInHours`. JSON outputs are re-serialized with
/// sorted keys; text outputs keep their bytes.
fn canon_output(bytes: &[u8]) -> Vec<u8> {
    let s = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_ref();
    while let Some(i) = rest.find("resets in ") {
        let head = &rest[..i + "resets in ".len()];
        let tail = &rest[i + "resets in ".len()..];
        let num_end = tail
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(tail.len());
        if num_end > 0 && tail[num_end..].starts_with('h') {
            out.push_str(head);
            out.push_str("Rh");
            rest = &tail[num_end + 1..];
        } else {
            out.push_str(head);
            rest = tail;
        }
    }
    out.push_str(rest);
    match serde_json::from_str::<serde_json::Value>(&out) {
        Ok(mut v) => {
            fn zero_resets(v: &mut serde_json::Value) {
                match v {
                    serde_json::Value::Object(o) => {
                        for (k, val) in o.iter_mut() {
                            if k == "resetsInHours" {
                                *val = serde_json::json!(0);
                            } else {
                                zero_resets(val);
                            }
                        }
                    }
                    serde_json::Value::Array(a) => a.iter_mut().for_each(zero_resets),
                    _ => {}
                }
            }
            zero_resets(&mut v);
            serde_json::to_vec(&v).unwrap()
        }
        Err(_) => out.into_bytes(),
    }
}

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new(pool: &[(&str, &str)]) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "agentdeck-route-golden-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        for rel in [
            ".t3/userdata",
            ".local/state/ai-usage",
            ".local/state/model-route",
            "rt-rust",
        ] {
            std::fs::create_dir_all(dir.join(rel)).unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.join("rt-rust"), std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        std::fs::copy(
            workspace_root().join("crates/agentdeck/tests/fixtures/catalog.fixture.json"),
            dir.join(".local/state/model-route/catalog.json"),
        )
        .unwrap();
        std::fs::write(dir.join(".t3/userdata/settings.json"), "{}").unwrap();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64() as i64;
        let usage = serde_json::json!({"accounts": [
            {"provider": "claude", "id": "claude-main", "plan": "Max 5x", "status": "ok", "updated_at": now, "balances": [],
             "windows": [
                {"key": "weekly_all", "label": "Week", "remaining_percent": 60, "duration_mins": 10080, "resets_at": now + 6 * 86400 + 1800},
                {"key": "session", "label": "5h", "remaining_percent": 20, "duration_mins": 300, "resets_at": now + 2 * 3600}]},
            {"provider": "codex", "id": "codex-main", "plan": "Pro 5x", "status": "ok", "updated_at": now, "balances": [],
             "windows": [{"key": "weekly", "label": "Week", "remaining_percent": 80, "duration_mins": 10080, "resets_at": now + 3 * 86400}]},
            {"provider": "openrouter", "status": "ok", "updated_at": now, "balances": [{"total": "10.00"}], "windows": []},
        ]});
        std::fs::write(
            dir.join(".local/state/ai-usage/state.json"),
            serde_json::to_string(&usage).unwrap(),
        )
        .unwrap();
        let pool_json: Vec<_> = pool
            .iter()
            .map(|(p, m)| serde_json::json!({"providerInstanceId": p, "model": m, "enabled": true}))
            .collect();
        let router = serde_json::json!({"version": 1, "pool": pool_json,
            "accounts": {
                "claude": {"instances": ["claudeAgent"], "usageProvider": "claude", "usageId": "claude-main"},
                "codex": {"instances": ["codex", "codex_second"], "usageProvider": "codex", "usageId": "codex-main"},
                "openrouter": {"instances": ["opencode"], "usageProvider": "openrouter"}},
            "usageStatePath": dir.join(".local/state/ai-usage/state.json")});
        std::fs::write(
            dir.join("router.json"),
            serde_json::to_string(&router).unwrap(),
        )
        .unwrap();
        Self { dir }
    }

    fn env(&self, runtime: &str) -> Vec<(String, String)> {
        vec![
            ("HOME".into(), self.dir.to_string_lossy().into_owned()),
            (
                "XDG_STATE_HOME".into(),
                self.dir.join(".local/state").to_string_lossy().into_owned(),
            ),
            (
                "XDG_RUNTIME_DIR".into(),
                self.dir.join(runtime).to_string_lossy().into_owned(),
            ),
            (
                "MODEL_ROUTE_ROUTER_JSON".into(),
                self.dir.join("router.json").to_string_lossy().into_owned(),
            ),
            ("JEV_OPENROUTER_API_KEY".into(), "test".into()),
        ]
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn level(score: f64, fit: f64) -> serde_json::Value {
    serde_json::json!({"score": score, "confidence": 0.9,
        "probabilities": {"0": 0, "1": 1.0 - fit, "2": fit - 0.2, "3": 0.2}})
}

fn write_mock(fx: &Fixture, answers: &serde_json::Value) -> PathBuf {
    let p = fx.dir.join("mock.json");
    std::fs::write(&p, serde_json::to_string(answers).unwrap()).unwrap();
    p
}

fn run_rust(
    fx: &Fixture,
    args: &[&str],
    mock: &Path,
    stdin: Option<&str>,
) -> (i32, Vec<u8>, Vec<u8>) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentdeck"));
    cmd.arg("route")
        .args(args)
        .current_dir(&fx.dir)
        .envs(fx.env("rt-rust"))
        .env_remove("AGENTDECK_T3_DIR");
    cmd.env("AGENTDECK_ROUTE_MOCK_JEV", mock);
    if stdin.is_some() {
        cmd.stdin(Stdio::piped());
    }
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn agentdeck");
    if let Some(input) = stdin {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().expect("agentdeck output");
    (out.status.code().unwrap_or(-1), out.stdout, out.stderr)
}

/// Map Rust output back to the legacy Node shape for `UPDATE_GOLDEN=1`:
/// drop the additive-only default-rules line (`--check`) or the Rust-only
/// `userRules`, `quotaEstimate`, and `exclusionReason` fields (JSON), then canonicalize.
fn to_golden_shape(args: &[&str], rout: &[u8]) -> Vec<u8> {
    if args.contains(&"--check") {
        let actual = std::str::from_utf8(rout).unwrap();
        let line = "user rules (source: default): no-review: gemini-.*argon; denied: (none)\n";
        return canon_output(actual.replacen(line, "", 1).as_bytes());
    }
    let mut v: serde_json::Value = serde_json::from_slice(rout).unwrap();
    v.as_object_mut().unwrap().remove("userRules");
    v.as_object_mut().unwrap().remove("jevChannel");
    for entry in v["ranking"].as_array_mut().unwrap() {
        entry.as_object_mut().unwrap().remove("quotaEstimate");
        entry.as_object_mut().unwrap().remove("exclusionReason");
    }
    canon_output(&serde_json::to_vec(&v).unwrap())
}

fn check_case(
    name: &str,
    fx: &Fixture,
    args: &[&str],
    jev: &serde_json::Value,
    stdin: Option<&str>,
) {
    let mock = write_mock(fx, jev);
    let (rc, raw_out, rerr) = run_rust(fx, args, &mock, stdin);
    let rout = canon_output(&raw_out);
    let path = golden_path(name);
    if std::env::var("UPDATE_GOLDEN").is_ok() {
        let golden = serde_json::json!({"exit": rc, "stdout": String::from_utf8(to_golden_shape(args, &rout)).unwrap()});
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string_pretty(&golden).unwrap() + "\n").unwrap();
    }
    // The golden was captured once from the legacy Node router; the golden
    // file is the contract and Node is no longer needed.
    if !path.exists() {
        panic!(
            "{name}: missing golden {}; regenerate with UPDATE_GOLDEN=1",
            path.display()
        );
    }
    let golden: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let nc = golden["exit"].as_i64().unwrap() as i32;
    let nout = golden["stdout"].as_str().unwrap().as_bytes().to_vec();
    assert_eq!(
        nc,
        rc,
        "{name}: exit codes differ (golden {nc}, rust {rc}): {}",
        String::from_utf8_lossy(&rerr)
    );
    if nout == rout {
        return;
    }
    if args.contains(&"--check") {
        let actual = std::str::from_utf8(&rout).unwrap();
        let line = "user rules (source: default): no-review: gemini-.*argon; denied: (none)\n";
        assert!(actual.contains(line), "{name}: missing default rules");
        assert_eq!(
            actual.replacen(line, "", 1).as_bytes(),
            nout,
            "{name}: non-additive output differs"
        );
        return;
    }
    // Strip additive diagnostics, then compare with the Node snapshot and
    // validate the Rust quota provenance.
    let strip = |bytes: &[u8]| -> Option<serde_json::Value> {
        let mut v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        v.as_object_mut()?.remove("userRules");
        v.as_object_mut()?.remove("jevChannel");
        let ranking = v.get_mut("ranking")?.as_array_mut()?;
        for entry in ranking.iter_mut() {
            entry.as_object_mut()?.remove("quotaEstimate");
            entry.as_object_mut()?.remove("exclusionReason");
        }
        Some(v)
    };
    if let (Some(n), Some(r)) = (strip(&nout), strip(&rout)) {
        assert_eq!(n, r, "{name}: non-additive output differs");
        let rust_v: serde_json::Value = serde_json::from_slice(&rout).unwrap();
        assert_eq!(
            rust_v["jevChannel"], "primary",
            "{name}: unexpected jevChannel"
        );
        assert_eq!(
            rust_v["userRules"],
            serde_json::json!({
                "source": "default", "noReviewModels": ["gemini-.*argon"], "denyModels": []
            }),
            "{name}: unexpected default user rules"
        );
        let entries = rust_v["ranking"].as_array().unwrap();
        assert!(!entries.is_empty(), "{name}: empty ranking");
        for entry in entries {
            let q = &entry["quotaEstimate"];
            assert!(
                ["measured", "estimate", "unknown"].contains(&q["basis"].as_str().unwrap_or("")),
                "{name}: bad quotaEstimate basis: {q}"
            );
            assert!(q["detail"].is_string(), "{name}: bad detail: {q}");
            assert!(
                q["loadUnknown"].is_boolean(),
                "{name}: bad loadUnknown: {q}"
            );
            assert!(q["windows"].is_array(), "{name}: bad windows: {q}");
            assert!(q["balancesUsd"].is_array(), "{name}: bad balancesUsd: {q}");
        }
        return;
    }
    if nout != rout {
        let dir = std::env::temp_dir().join(format!("route-golden-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("golden.json"), &nout).unwrap();
        std::fs::write(dir.join("rust.json"), &rout).unwrap();
    }
    assert_eq!(
        nout,
        rout,
        "{name}: stdout differs; see {}",
        std::env::temp_dir()
            .join(format!("route-golden-{name}"))
            .display()
    );
}

const OPUS: (&str, &str) = ("claudeAgent", "claude-opus-5-5");
const HAIKU: (&str, &str) = ("claudeAgent", "claude-haiku-5-5");
const SOL: (&str, &str) = ("codex", "gpt-6.1-sol");
const OAI_OPUS: (&str, &str) = ("opencode", "anthropic/claude-opus-5-5");
const HAIKU45: (&str, &str) = ("claudeAgent", "claude-haiku-4-5");

fn answers_for(
    pairs: &[(&str, serde_json::Value)],
    size: f64,
    difficulty: f64,
) -> serde_json::Value {
    let mut answers = serde_json::Map::new();
    answers.insert(
        "size".into(),
        serde_json::json!({"score": size, "confidence": 0.9}),
    );
    answers.insert(
        "difficulty".into(),
        serde_json::json!({"score": difficulty, "confidence": 0.9}),
    );
    for (key, v) in pairs {
        answers.insert(key.to_string(), v.clone());
    }
    serde_json::json!({"answers": answers})
}

#[test]
fn route_matches_golden() {
    let full_pool = [OPUS, HAIKU, SOL, OAI_OPUS, HAIKU45];
    let keys: Vec<String> = full_pool
        .iter()
        .map(|(p, m)| {
            format!("{p}/{m}")
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '_'
                    }
                })
                .collect()
        })
        .collect();

    // Effort mapping per descriptor, difficulties 0..3 (winner content unchecked here).
    for (i, diff) in [0.0, 1.0, 2.0, 3.0].iter().enumerate() {
        let fx = Fixture::new(&full_pool);
        let jev = answers_for(
            &keys
                .iter()
                .map(|k| (k.as_str(), level(2.4, 0.95)))
                .collect::<Vec<_>>(),
            1.0,
            *diff,
        );
        check_case(
            &format!("effort-d{i}"),
            &fx,
            &["--source", "claudeAgent", "Do the task"],
            &jev,
            None,
        );
    }

    // Eligibility threshold: rounded fit 0.700 is still below 0.7.
    {
        let fx = Fixture::new(&[OPUS, HAIKU]);
        let jev = answers_for(
            &[
                ("claudeagent_claude_opus_5_5", level(2.409, 0.95)),
                ("claudeagent_claude_haiku_5_5", level(2.4, 0.6996)),
            ],
            0.0,
            0.0,
        );
        check_case(
            "fit-threshold",
            &fx,
            &["--source", "claudeAgent", "Fix the typo"],
            &jev,
            None,
        );
    }

    // Shared-quota penalty: a small quality edge does not spend shared quota.
    {
        let fx = Fixture::new(&[OPUS, SOL]);
        let jev = answers_for(
            &[
                ("claudeagent_claude_opus_5_5", level(2.9, 0.95)),
                ("codex_gpt_6_1_sol", level(2.4, 0.95)),
            ],
            0.0,
            0.0,
        );
        check_case(
            "shared-quota",
            &fx,
            &["--source", "claudeAgent", "Fix the typo"],
            &jev,
            None,
        );
    }

    // Cheap-model bonus at size 0, halved for hard tasks at difficulty 2.
    for (name, diff) in ["cheap-bonus", "hard-halving"].iter().zip([0.0, 2.0]) {
        let fx = Fixture::new(&[OPUS, HAIKU]);
        let jev = answers_for(
            &[
                ("claudeagent_claude_opus_5_5", level(2.4, 0.95)),
                ("claudeagent_claude_haiku_5_5", level(2.4, 0.95)),
            ],
            0.0,
            diff,
        );
        check_case(
            name,
            &fx,
            &["--source", "claudeAgent", "Fix the typo"],
            &jev,
            None,
        );
    }

    // Blocked sizes: an exhausted account cannot take the task.
    {
        let fx = Fixture::new(&[OPUS, SOL]);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64() as i64;
        let usage = serde_json::json!({"accounts": [
            {"provider": "claude", "id": "claude-main", "plan": "Max 5x", "status": "ok", "updated_at": now, "balances": [],
             "windows": [
                {"key": "weekly_all", "label": "Week", "remaining_percent": 0.05, "duration_mins": 10080, "resets_at": now + 30 * 3600},
                {"key": "session", "label": "5h", "remaining_percent": 0, "duration_mins": 300, "resets_at": now + 3600}]},
            {"provider": "codex", "id": "codex-main", "plan": "Pro 5x", "status": "ok", "updated_at": now, "balances": [],
             "windows": [{"key": "weekly", "label": "Week", "remaining_percent": 80, "duration_mins": 10080, "resets_at": now + 3 * 86400}]},
        ]});
        std::fs::write(
            fx.dir.join(".local/state/ai-usage/state.json"),
            serde_json::to_string(&usage).unwrap(),
        )
        .unwrap();
        let jev = answers_for(
            &[
                ("claudeagent_claude_opus_5_5", level(2.9, 0.95)),
                ("codex_gpt_6_1_sol", level(2.4, 0.95)),
            ],
            0.0,
            0.0,
        );
        check_case(
            "blocked",
            &fx,
            &["--source", "claudeAgent", "Fix the typo"],
            &jev,
            None,
        );
    }

    // Target validation: winner allowed, near-equal denied, unknown favorite denied.
    {
        let fx = Fixture::new(&[OPUS, HAIKU]);
        let jev = answers_for(
            &[
                ("claudeagent_claude_opus_5_5", level(2.4, 0.95)),
                ("claudeagent_claude_haiku_5_5", level(2.4, 0.95)),
            ],
            0.0,
            0.0,
        );
        check_case(
            "validate-winner",
            &fx,
            &[
                "--source",
                "claudeAgent",
                "--validate-target",
                "claudeAgent",
                "claude-haiku-5-5",
                "Fix the typo",
            ],
            &jev,
            None,
        );
        check_case(
            "validate-gap",
            &fx,
            &[
                "--source",
                "claudeAgent",
                "--validate-target",
                "claudeAgent",
                "claude-opus-5-5",
                "Fix the typo",
            ],
            &jev,
            None,
        );
        check_case(
            "validate-unknown",
            &fx,
            &[
                "--source",
                "claudeAgent",
                "--validate-target",
                "claudeAgent",
                "claude-sonnet-5-5",
                "Fix the typo",
            ],
            &jev,
            None,
        );
    }

    // Unknown source routes without protection; low size confidence warns.
    {
        let fx = Fixture::new(&[OPUS, HAIKU]);
        let jev = answers_for(
            &[
                ("claudeagent_claude_opus_5_5", level(2.4, 0.95)),
                ("claudeagent_claude_haiku_5_5", level(2.4, 0.95)),
            ],
            0.0,
            0.0,
        );
        check_case(
            "unknown-source",
            &fx,
            &["--source", "some_new_instance", "Fix the typo"],
            &jev,
            None,
        );
        let mut low = jev.clone();
        low["answers"]["size"] = serde_json::json!({"score": 0, "confidence": 0.3});
        check_case(
            "low-confidence",
            &fx,
            &["--source", "claudeAgent", "Fix the typo"],
            &low,
            None,
        );
    }

    // Task from stdin; --check text output.
    {
        let fx = Fixture::new(&[OPUS, HAIKU]);
        let jev = answers_for(
            &[
                ("claudeagent_claude_opus_5_5", level(2.4, 0.95)),
                ("claudeagent_claude_haiku_5_5", level(2.4, 0.95)),
            ],
            0.0,
            0.0,
        );
        check_case(
            "stdin-task",
            &fx,
            &["--source", "claudeAgent", "-"],
            &jev,
            Some("Fix the typo from stdin"),
        );
    }
    {
        let fx = Fixture::new(&[OPUS, HAIKU]);
        let jev = serde_json::json!({});
        check_case(
            "check",
            &fx,
            &["--source", "claudeAgent", "--check"],
            &jev,
            None,
        );
    }

    // Missing router JSON fails closed; bad Jev fails (legacy Node asserted
    // the same exit codes and the shared "router JSON unusable" message).
    {
        let fx = Fixture::new(&[OPUS]);
        let missing = fx.dir.join("no-such-router.json");
        let mock = write_mock(&fx, &serde_json::json!({}));
        let rust = Command::new(env!("CARGO_BIN_EXE_agentdeck"))
            .args(["route", "--source", "claudeAgent", "task"])
            .current_dir(&fx.dir)
            .envs(fx.env("rt-rust"))
            .env("MODEL_ROUTE_ROUTER_JSON", &missing)
            .output()
            .unwrap();
        assert_eq!(rust.status.code(), Some(1));
        assert!(rust.stdout.is_empty());
        // Fail-closed with the shared message; only the trailing OS error
        // text is platform-specific.
        assert!(
            String::from_utf8_lossy(&rust.stderr).contains("router JSON unusable"),
            "stderr: {:?}",
            rust.stderr
        );
        let _ = mock;
    }
    {
        let fx = Fixture::new(&[OPUS, HAIKU]);
        let bad = answers_for(
            &[
                ("claudeagent_claude_opus_5_5", level(9.0, 0.95)),
                ("claudeagent_claude_haiku_5_5", level(2.4, 0.95)),
            ],
            0.0,
            0.0,
        );
        let mock = write_mock(&fx, &bad);
        let (rc, rout, _) = run_rust(
            &fx,
            &["--source", "claudeAgent", "Fix the typo"],
            &mock,
            None,
        );
        assert_eq!(rc, 1);
        assert!(rout.is_empty());
    }
}

/// `--effort` replaces the JEV difficulty only for the reasoning level.
#[test]
fn effort_flag_overrides_the_reasoning_level() {
    let pool = [OPUS, SOL];
    let keys = ["claudeagent_claude_opus_5_5", "codex_gpt_6_1_sol"];
    let target = |diff: f64, flags: &[&str]| {
        let fx = Fixture::new(&pool);
        let jev = answers_for(
            &keys
                .iter()
                .map(|k| (*k, level(2.4, 0.95)))
                .collect::<Vec<_>>(),
            1.0,
            diff,
        );
        let mock = write_mock(&fx, &jev);
        let mut args = vec!["--source", "claudeAgent"];
        args.extend_from_slice(flags);
        args.push("Do the task");
        let (code, out, _) = run_rust(&fx, &args, &mock, None);
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap_or_default();
        (code, v["target"].clone())
    };
    let (_, base_low) = target(0.0, &[]);
    let (_, base_high) = target(2.0, &[]);
    assert_ne!(base_low, base_high, "fixture must distinguish levels");
    assert_eq!(target(0.0, &["--effort", "xhigh"]).1, base_high);
    assert_eq!(target(3.0, &["--effort", "medium"]).1, base_low);
    assert_eq!(target(0.0, &["--effort", "bogus"]).0, 2);
}

/// Jev answer cache through the actual CLI (ported from the legacy Node
/// `jev-cache.test.mjs`): miss then hit, validation reuses the cached
/// answers, quota is re-read on a hit, corrupt entries refetch, private
/// cache permissions.
#[test]
fn jev_cache_contract() {
    use std::os::unix::fs::PermissionsExt;
    let pool = [OPUS, SOL];
    let fx = Fixture::new(&pool);
    let prefers_opus = answers_for(
        &[
            ("claudeagent_claude_opus_5_5", level(2.9, 0.95)),
            ("codex_gpt_6_1_sol", level(2.0, 0.95)),
        ],
        0.0,
        0.0,
    );
    let mock = write_mock(&fx, &prefers_opus);
    let task = [
        "--source",
        "claudeAgent",
        "Implement the feature in parser.c",
    ];
    let run = |args: &[&str]| {
        let (code, out, err) = run_rust(&fx, args, &mock, None);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        serde_json::from_slice::<serde_json::Value>(&out).unwrap()
    };
    let out = run(&task);
    assert_eq!(out["jevCache"], "miss");
    assert_eq!(out["target"]["model"], "claude-opus-5-5");
    let cache_dir = fx.dir.join("rt-rust/model-route-jev-cache");
    let files: Vec<_> = std::fs::read_dir(&cache_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.ends_with(".json"))
        .collect();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].len(), 64 + ".json".len());
    assert_eq!(
        std::fs::metadata(cache_dir.join(&files[0]))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(&cache_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    // A fresh sample would prefer Sol; validation reuses the cached answers.
    let out = run(&[
        "--source",
        "claudeAgent",
        "--validate-target",
        "claudeAgent",
        "claude-opus-5-5",
        "Implement the feature in parser.c",
    ]);
    assert_eq!(out["jevCache"], "hit");
    assert_eq!(out["validation"]["allowed"], true);
    // Quota is re-read on a hit: an exhausted winner is blocked, still
    // without a new Jev request (same single cache file).
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64() as i64;
    let usage = serde_json::json!({"accounts": [
        {"provider": "claude", "id": "claude-main", "plan": "Max 5x", "status": "ok", "updated_at": now, "balances": [],
         "windows": [{"key": "weekly_all", "label": "Week", "remaining_percent": 0.05, "duration_mins": 10080, "resets_at": now + 30 * 3600},
            {"key": "session", "label": "5h", "remaining_percent": 0, "duration_mins": 300, "resets_at": now + 3600}]},
        {"provider": "codex", "id": "codex-main", "plan": "Pro 5x", "status": "ok", "updated_at": now, "balances": [],
         "windows": [{"key": "weekly", "label": "Week", "remaining_percent": 80, "duration_mins": 10080, "resets_at": now + 3 * 86400}]},
    ]});
    std::fs::write(
        fx.dir.join(".local/state/ai-usage/state.json"),
        serde_json::to_string(&usage).unwrap(),
    )
    .unwrap();
    let out = run(&[
        "--source",
        "claudeAgent",
        "--validate-target",
        "claudeAgent",
        "claude-opus-5-5",
        "Implement the feature in parser.c",
    ]);
    assert_eq!(out["jevCache"], "hit");
    assert_eq!(out["validation"]["allowed"], false);
    assert_eq!(out["target"]["model"], "gpt-6.1-sol");
    // Corrupt cache entries refetch instead of failing.
    std::fs::write(cache_dir.join(&files[0]), "{").unwrap();
    let out = run(&task);
    assert_eq!(out["jevCache"], "miss");
    assert_eq!(out["target"]["model"], "gpt-6.1-sol");
}

/// `--check` over cached quota states (ported from the legacy Node
/// `policy.test.mjs` CLI tail): stale/error snapshots report cached quota
/// and gate sizes; unknown quota allows all sizes.
#[test]
fn check_reports_cached_quota_states() {
    let fx = Fixture::new(&[OPUS]);
    let run_check = |usage: serde_json::Value| {
        std::fs::write(
            fx.dir.join(".local/state/ai-usage/state.json"),
            serde_json::to_string(&usage).unwrap(),
        )
        .unwrap();
        let mock = write_mock(&fx, &serde_json::json!({}));
        let (code, out, _) = run_rust(&fx, &["--check"], &mock, None);
        assert_eq!(code, 0);
        String::from_utf8(out).unwrap()
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64() as i64;
    let cached = |status: &str| {
        serde_json::json!({"accounts": [{
            "provider": "claude", "id": "claude-main", "plan": "Max 5x",
            "status": status, "error": "quota HTTP 429", "updated_at": now - 2400,
            "balances": [], "windows": [
                {"key": "weekly_all", "label": "Week", "remaining_percent": 0.05,
                 "duration_mins": 10080, "resets_at": now + 30 * 3600}]}]})
    };
    for status in ["ok", "stale", "error"] {
        let output = run_check(cached(status));
        assert!(output.contains("allowed sizes: none"), "{status}: {output}");
        if status != "ok" {
            assert!(output.contains("cached quota"), "{status}: {output}");
        }
    }
    let mut unknown = cached("ok");
    unknown["accounts"][0]["windows"] = serde_json::json!([]);
    unknown["accounts"][0]["balances"] = serde_json::json!([]);
    let output = run_check(unknown);
    assert!(output.contains("quota unknown"), "{output}");
    assert!(output.contains("allowed sizes: 0,1,2,3"), "{output}");
}

/// `--catalog` install contract (ported from the legacy Node
/// `policy.test.mjs` CLI tail): providers are saved with private
/// permissions; bad input fails without touching the file.
#[test]
fn catalog_save_contract() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fixture::new(&[OPUS]);
    let catalog_path = fx.dir.join(".local/state/model-route/catalog.json");
    let fixture: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(
            workspace_root().join("crates/agentdeck/tests/fixtures/catalog.fixture.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let mock = write_mock(&fx, &serde_json::json!({}));
    let run = |stdin: &str| run_rust(&fx, &["--catalog"], &mock, Some(stdin));
    let (code, _, _) = run(&serde_json::to_string(&fixture).unwrap());
    assert_eq!(code, 0);
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&catalog_path).unwrap()).unwrap();
    assert_eq!(saved["providers"], fixture["providers"]);
    assert_eq!(
        std::fs::metadata(&catalog_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let before = std::fs::read(&catalog_path).unwrap();
    let (code, _, _) = run("{}");
    assert_ne!(code, 0);
    assert_eq!(std::fs::read(&catalog_path).unwrap(), before);
}

#[test]
fn t3_cache_overlay_resolves_new_models() {
    use serde_json::{Value, json};

    let fx = Fixture::new(&[("codex", "gpt-6.2-sol")]);
    let args = [
        "--source",
        "codex",
        "--validate-target",
        "codex",
        "gpt-6.2-sol",
        "Fix the typo",
    ];
    let mock = write_mock(
        &fx,
        &answers_for(&[("codex_gpt_6_2_sol", level(2.4, 0.95))], 0.0, 1.0),
    );
    let run = || {
        let (code, out, err) = run_rust(&fx, &args, &mock, None);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        serde_json::from_slice::<Value>(&out).unwrap()
    };
    assert_eq!(run()["validation"]["allowed"], false);

    let t3 = fx.dir.join(".t3");
    let settings = json!({"providerInstances": {"codex": {"driver": "codex", "enabled": true}}});
    std::fs::write(t3.join("userdata/settings.json"), settings.to_string()).unwrap();
    std::fs::create_dir(t3.join("caches")).unwrap();
    let file = t3.join("caches/codex.json");
    let mut cache = json!({
        "instanceId": "codex_second", "driver": "codex", "enabled": true, "status": "ready",
        "models": [{"slug": "gpt-6.2-sol", "capabilities": {"optionDescriptors": [
            {"id": "reasoningEffort", "type": "select", "options": [{"id": "medium"}, {"id": "high"}]}
        ]}}]
    });
    std::fs::write(&file, cache.to_string()).unwrap();
    assert_eq!(run()["validation"]["allowed"], false);

    cache["instanceId"] = json!("codex");
    std::fs::write(&file, cache.to_string()).unwrap();
    let route = run();
    assert_eq!(route["validation"]["allowed"], true, "{route}");
    assert_eq!(
        route["requestedTarget"]["options"]["reasoningEffort"],
        "high"
    );

    let imported = fx.dir.join(".local/state/model-route/catalog.json");
    std::fs::remove_file(imported).unwrap();
    assert_eq!(
        run()["requestedTarget"]["options"]["reasoningEffort"],
        "high"
    );
}

#[test]
fn t3_reader_output_drives_router_quota_gates() {
    use agentdeck_usage::providers::t3::{T3Source, fetch_from_root};
    use serde_json::json;

    const NOW: i64 = 1_794_569_047;
    let cases = [
        (
            "codex",
            "codex",
            "codex",
            "gpt-6.1-sol",
            json!([{"id":"primary", "kind":"monthly", "label":"Monthly", "windowDurationMins":43200, "usedPercent":95}]),
            Some(43_200),
        ),
        (
            "opencode-go",
            "opencode",
            "opencode",
            "opencode-go/glm-5",
            json!([{"id":"go_monthly", "kind":"monthly", "label":"Monthly", "usedPercent":95}]),
            Some(43_200),
        ),
        (
            "antigravity",
            "antigravity",
            "antigravity",
            "gemini-4-hydrogen-high",
            json!([
                {"id":"claude-quota", "kind":"other", "label":"Claude Quota", "usedPercent":20},
                {"id":"gemini-quota", "kind":"other", "label":"Gemini Quota", "usedPercent":99.5},
                {"id":"gpt-quota", "kind":"other", "label":"GPT Quota", "usedPercent":15}
            ]),
            None,
        ),
    ];
    let allowed_sizes = |output: &str| {
        output
            .lines()
            .find_map(|line| line.trim().strip_prefix("allowed sizes: "))
            .expect("router reports allowed sizes")
            .to_owned()
    };
    for (provider, instance, driver, model, windows, duration) in cases {
        let fx = Fixture::new(&[(instance, model)]);
        let t3 = fx.dir.join(".t3");
        std::fs::create_dir_all(t3.join("caches")).unwrap();
        std::fs::write(
            t3.join("userdata/settings.json"),
            json!({"providerInstances": {instance: {"driver":driver, "enabled":true}}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            agentdeck_core::t3::cache_file(&t3, instance),
            json!({"status":"ready", "auth":{"status":"authenticated", "label":"ChatGPT Free Subscription"},
                "usageLimits":{"checkedAt":"2026-11-13T11:24:07Z", "windows":windows}}).to_string(),
        ).unwrap();
        let account = fetch_from_root(
            &t3,
            T3Source {
                id: "fixture-source",
                name: "Fixture",
                provider,
                instance: Some(instance),
                explicit_plan: None,
            },
            900,
            NOW,
        );
        assert_eq!(account.status, "ok", "{provider}: {:?}", account.error);
        assert_eq!(
            account.windows.len(),
            if duration.is_some() { 1 } else { 3 }
        );
        for window in &account.windows {
            assert_eq!(window.duration_mins, duration, "{provider}: {}", window.key);
            assert_eq!(window.scope, None);
        }
        let state = json!({"accounts":[account]});
        let state_path = fx.dir.join(".local/state/ai-usage/state.json");
        std::fs::write(&state_path, state.to_string()).unwrap();
        std::fs::write(fx.dir.join("router.json"), json!({
            "version":1, "pool":[{"providerInstanceId":instance, "model":model, "enabled":true}],
            "accounts":{"fixture":{"instances":[instance], "usageProvider":provider, "usageId":"fixture-source"}},
            "usageStatePath":state_path,
        }).to_string()).unwrap();
        std::fs::write(
            fx.dir.join(".local/state/model-route/catalog.json"),
            json!({
                "providers":[{"providerInstanceId":instance, "driverKind":driver, "models":[{"id":model, "options":[]}]}]
            })
            .to_string(),
        )
        .unwrap();
        let mock = write_mock(&fx, &json!({}));
        let (code, stdout, stderr) = run_rust(&fx, &["--check"], &mock, None);
        let stdout = String::from_utf8(stdout).unwrap();
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&stderr));
        assert!(stdout.contains(&format!("{instance}/{model}")), "{stdout}");
        assert!(!stdout.contains("no ai-usage account"), "{stdout}");
        assert!(stdout.contains("allowed sizes:"), "{stdout}");
        if duration.is_some() {
            let mut wrong_duration = state;
            wrong_duration["accounts"][0]["windows"][0]["duration_mins"] = json!(null);
            std::fs::write(&state_path, wrong_duration.to_string()).unwrap();
            let (code, wrong, _) = run_rust(&fx, &["--check"], &mock, None);
            assert_eq!(code, 0);
            assert_ne!(
                allowed_sizes(&stdout),
                allowed_sizes(&String::from_utf8(wrong).unwrap()),
                "{provider}: monthly duration must affect routing"
            );
        } else {
            assert_eq!(allowed_sizes(&stdout), "none", "{stdout}");
            let mut healthy = state;
            healthy["accounts"][0]["windows"][1]["remaining_percent"] = json!(80);
            std::fs::write(&state_path, healthy.to_string()).unwrap();
            let (code, stdout, _) = run_rust(&fx, &["--check"], &mock, None);
            assert_eq!(code, 0);
            assert_eq!(
                allowed_sizes(&String::from_utf8(stdout).unwrap()),
                "0,1,2,3"
            );
        }
    }
}

#[test]
fn recent_quota_failure_blocks_instance_until_reset() {
    let fx = Fixture::new(&[SOL, OPUS]);
    let db = rusqlite::Connection::open(fx.dir.join(".t3/userdata/statev2.sqlite")).unwrap();
    db.execute_batch("CREATE TABLE orchestration_v2_projection_subagents (
        subagent_id TEXT, provider_instance_id TEXT, status TEXT, completed_at TEXT,
        updated_at TEXT, payload_json TEXT);
        INSERT INTO orchestration_v2_projection_subagents VALUES ('failed-child', 'codex', 'failed',
        strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'),
        '{\"result\":\"You have reached your quota for this period. Your limit will reset in 3 hours, 22 seconds.\"}');").unwrap();
    let jev = answers_for(
        &[
            ("codex_gpt_6_1_sol", level(2.9, 0.95)),
            ("claudeagent_claude_opus_5_5", level(2.4, 0.95)),
        ],
        1.0,
        1.0,
    );
    let mock = write_mock(&fx, &jev);
    let run = || {
        let (code, out, err) = run_rust(
            &fx,
            &["--source", "claudeAgent", "Implement the parser"],
            &mock,
            None,
        );
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        serde_json::from_slice::<serde_json::Value>(&out).unwrap()
    };
    let before = std::fs::read(fx.dir.join(".t3/userdata/statev2.sqlite")).unwrap();
    let limited = run();
    assert_eq!(limited["target"]["model"], OPUS.1);
    let blocked = limited["ranking"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["provider"] == SOL.0)
        .unwrap();
    assert_eq!(blocked["eligible"], false);
    assert!(
        blocked["policyBan"]
            .as_str()
            .unwrap()
            .contains("recent quota failure")
    );
    assert_eq!(
        std::fs::read(fx.dir.join(".t3/userdata/statev2.sqlite")).unwrap(),
        before
    );
    db.execute_batch("UPDATE orchestration_v2_projection_subagents SET completed_at = strftime('%Y-%m-%dT%H:%M:%fZ','now','-4 hours')").unwrap();
    assert_eq!(run()["target"]["model"], SOL.1);
}

#[test]
fn repeated_provider_errors_exclude_for_a_cooldown() {
    let fx = Fixture::new(&[SOL, OPUS]);
    let db = rusqlite::Connection::open(fx.dir.join(".t3/userdata/statev2.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE orchestration_v2_projection_subagents (
        subagent_id TEXT, provider_instance_id TEXT, status TEXT, completed_at TEXT,
        updated_at TEXT, payload_json TEXT);",
    )
    .unwrap();
    let mock = write_mock(
        &fx,
        &answers_for(
            &[
                ("codex_gpt_6_1_sol", level(2.7, 0.95)),
                ("claudeagent_claude_opus_5_5", level(2.6, 0.95)),
            ],
            1.0,
            1.0,
        ),
    );
    let run = || {
        let (code, out, err) = run_rust(
            &fx,
            &["--source", "unknown", "Implement the parser"],
            &mock,
            None,
        );
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        serde_json::from_slice::<serde_json::Value>(&out).unwrap()
    };
    assert_eq!(run()["target"]["model"], SOL.1);
    for id in ["first", "second"] {
        db.execute(
            "INSERT INTO orchestration_v2_projection_subagents VALUES (?1, 'codex', 'failed',
            strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'),
            '{\"result\":\"Provider stopped this turn because of an error.\"}')",
            [id],
        )
        .unwrap();
    }
    let degraded = run();
    assert_eq!(degraded["target"]["model"], OPUS.1);
    let failed = degraded["ranking"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["provider"] == SOL.0)
        .unwrap();
    // Two errors in a row just now: excluded for the cooldown, not only ranked lower.
    assert_eq!(failed["eligible"], false);
    assert_eq!(failed["failurePenalty"], 0.1);
    assert!(
        failed["policyBan"]
            .as_str()
            .is_some_and(|b| b.starts_with("recent provider errors")),
        "{failed}"
    );
}

#[test]
fn sudden_quota_reset_clears_stale_quota_failure() {
    let fx = Fixture::new(&[SOL, OPUS]);
    let state_path = fx.dir.join(".local/state/ai-usage/state.json");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64() as i64;
    let write_codex_usage = |updated_at: i64, status: &str, remaining: f64| {
        let usage = serde_json::json!({"accounts": [
            {"provider": "claude", "id": "claude-main", "plan": "Max 5x", "status": "ok", "updated_at": now, "balances": [],
             "windows": [
                {"key": "weekly_all", "label": "Week", "remaining_percent": 60, "duration_mins": 10080, "resets_at": now + 6 * 86400},
                {"key": "session", "label": "5h", "remaining_percent": 20, "duration_mins": 300, "resets_at": now + 2 * 3600}]},
            {"provider": "codex", "id": "codex-main", "plan": "Pro 5x", "status": status, "updated_at": updated_at, "balances": [],
             "windows": [{"key": "weekly", "label": "Week", "remaining_percent": remaining, "duration_mins": 10080, "resets_at": now + 3 * 86400}]},
        ]});
        std::fs::write(&state_path, serde_json::to_string(&usage).unwrap()).unwrap();
    };
    let db = rusqlite::Connection::open(fx.dir.join(".t3/userdata/statev2.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TABLE orchestration_v2_projection_subagents (
        subagent_id TEXT, provider_instance_id TEXT, status TEXT, completed_at TEXT,
        updated_at TEXT, payload_json TEXT);
        INSERT INTO orchestration_v2_projection_subagents VALUES ('quota-old', 'codex', 'failed',
        strftime('%Y-%m-%dT%H:%M:%fZ','now','-15 hours'), strftime('%Y-%m-%dT%H:%M:%fZ','now','-15 hours'),
        '{\"model\":\"gpt-6.1-sol\",\"result\":\"You have reached your quota for this period. Resets in 99h33m49s.\"}');",
    )
    .unwrap();
    let jev = answers_for(
        &[
            ("codex_gpt_6_1_sol", level(2.9, 0.95)),
            ("claudeagent_claude_opus_5_5", level(2.4, 0.95)),
        ],
        1.0,
        1.0,
    );
    let mock = write_mock(&fx, &jev);
    let run = || {
        let (code, out, err) = run_rust(
            &fx,
            &["--source", "claudeAgent", "Implement the parser"],
            &mock,
            None,
        );
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        serde_json::from_slice::<serde_json::Value>(&out).unwrap()
    };

    // 1. Sudden quota reset: live poll 15h after failure reports 100% remaining -> unblocked.
    write_codex_usage(now, "ok", 100.0);
    let reset = run();
    assert_eq!(reset["target"]["model"], SOL.1, "{reset}");
    let sol_row = reset["ranking"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["provider"] == SOL.0)
        .unwrap();
    assert_eq!(sol_row["eligible"], true, "{sol_row}");
    assert!(sol_row["policyBan"].is_null(), "{sol_row}");

    // 2. Stale pre-failure cache (updated_at before failure) must NOT clear the block.
    write_codex_usage(now - 16 * 3600, "ok", 100.0);
    let stale = run();
    assert_eq!(stale["target"]["model"], OPUS.1, "{stale}");

    // 3. Fresh cache with non-ok status must NOT clear the block.
    write_codex_usage(now, "error", 100.0);
    let cached_err = run();
    assert_eq!(cached_err["target"]["model"], OPUS.1, "{cached_err}");

    // 4. Fresh cache still reporting exhausted (<10%) quota must NOT clear the block.
    write_codex_usage(now, "ok", 1.5);
    let still_empty = run();
    assert_eq!(still_empty["target"]["model"], OPUS.1, "{still_empty}");

    // 5. Two consecutive quota failures 5 min ago stay blocked for the 15-min anti-loop settle window
    //    even if a lagging provider API still reports 100%.
    db.execute_batch(
        "DELETE FROM orchestration_v2_projection_subagents;
        INSERT INTO orchestration_v2_projection_subagents VALUES
        ('q1', 'codex', 'failed', strftime('%Y-%m-%dT%H:%M:%fZ','now','-8 minutes'), strftime('%Y-%m-%dT%H:%M:%fZ','now','-8 minutes'),
         '{\"model\":\"gpt-6.1-sol\",\"result\":\"You have reached your quota for this period. Resets in 4h.\"}'),
        ('q2', 'codex', 'failed', strftime('%Y-%m-%dT%H:%M:%fZ','now','-5 minutes'), strftime('%Y-%m-%dT%H:%M:%fZ','now','-5 minutes'),
         '{\"model\":\"gpt-6.1-sol\",\"result\":\"You have reached your quota for this period. Resets in 4h.\"}');",
    )
    .unwrap();
    write_codex_usage(now, "ok", 100.0);
    let repeated = run();
    assert_eq!(repeated["target"]["model"], OPUS.1, "{repeated}");

    // Once the 15-min repeat settle window passes and live quota is still 100%, unblock again.
    db.execute_batch(
        "UPDATE orchestration_v2_projection_subagents SET
         completed_at = strftime('%Y-%m-%dT%H:%M:%fZ','now','-20 minutes'),
         updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now','-20 minutes');",
    )
    .unwrap();
    let recovered = run();
    assert_eq!(recovered["target"]["model"], SOL.1, "{recovered}");
}

/// Jev's `review` answer, not task keywords, decides whether the no-review
/// rule applies: fixing review findings may use Argon, a real audit may not.
#[test]
fn jev_review_answer_overrides_keywords_for_no_review_models() {
    let fx = Fixture::new(&[OPUS, SOL]);
    let validation = |review: Option<f64>, task: &str| {
        let mut jev = answers_for(
            &[
                ("claudeagent_claude_opus_5_5", level(2.4, 0.95)),
                ("codex_gpt_6_1_sol", level(2.4, 0.95)),
            ],
            1.0,
            1.0,
        );
        if let Some(score) = review {
            jev["answers"]["review"] = serde_json::json!({"score": score, "confidence": 0.9});
        }
        let mock = write_mock(&fx, &jev);
        let (code, out, err) = run_rust(
            &fx,
            &[
                "--source",
                "claudeAgent",
                "--validate-target",
                "antigravity",
                "gemini-4-argon-high",
                task,
            ],
            &mock,
            None,
        );
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
        v["validation"]["reason"].as_str().unwrap_or("").to_owned()
    };
    let ban = "never for audits or reviews";
    // Keyword says review, Jev says it is implementation: not banned.
    assert!(!validation(Some(0.0), "Fix the findings from the code review in a.rs").contains(ban));
    // No keyword, Jev says audit: banned.
    assert!(validation(Some(3.0), "Look over the router for gaps and report").contains(ban));
    // Jev gave no review answer: keyword fallback.
    assert!(validation(None, "Review the diff of the router").contains(ban));
}

#[test]
fn review_gets_no_cheap_model_bonus() {
    let fx = Fixture::new(&[OPUS, HAIKU]);
    let run = |extra: &[&str], review: Option<f64>, task: &str| {
        let mut jev = answers_for(
            &[
                ("claudeagent_claude_opus_5_5", level(2.5, 0.95)),
                ("claudeagent_claude_haiku_5_5", level(2.4, 0.95)),
            ],
            1.0,
            1.0,
        );
        if let Some(score) = review {
            jev["answers"]["review"] = serde_json::json!({"score": score, "confidence": 0.9});
        }
        let mock = write_mock(&fx, &jev);
        let mut args = vec!["--source", "claudeAgent"];
        args.extend_from_slice(extra);
        args.push(task);
        let (code, out, err) = run_rust(&fx, &args, &mock, None);
        assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
        serde_json::from_slice::<serde_json::Value>(&out).unwrap()
    };
    let haiku_bonus = |v: &serde_json::Value| {
        v["ranking"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["model"] == HAIKU.1)
            .unwrap()["cheapModelBonus"]
            .as_f64()
            .unwrap()
    };

    // Non-review: Haiku gets the cheap-model bonus and beats Opus's small lead.
    let impl_v = run(&[], Some(0.0), "Fix the typo");
    assert_eq!(impl_v["target"]["model"], HAIKU.1, "{impl_v}");
    assert!(haiku_bonus(&impl_v) > 0.0, "{impl_v}");

    // Review via Jev score, keyword fallback, or explicit --review: bonus is 0 and Opus wins.
    for (extra, review, task) in [
        (&[][..], Some(3.0), "Check the parser for gaps"),
        (&[][..], None, "Review the diff of the router"),
        (&["--review"][..], Some(0.0), "Check the parser for gaps"),
    ] {
        let v = run(extra, review, task);
        assert_eq!(v["target"]["model"], OPUS.1, "{v}");
        assert_eq!(haiku_bonus(&v), 0.0, "{v}");
    }
}

#[test]
fn exclude_marker_bans_instance_and_reuses_jev_cache() {
    let fx = Fixture::new(&[SOL, OPUS]);
    let jev = answers_for(
        &[
            ("codex_gpt_6_1_sol", level(2.9, 0.95)),
            ("claudeagent_claude_opus_5_5", level(2.4, 0.95)),
        ],
        1.0,
        1.0,
    );
    let mock = write_mock(&fx, &jev);
    let (code, out, err) = run_rust(
        &fx,
        &["--source", "claudeAgent", "--exclude", "codex", "-"],
        &mock,
        Some("Review PR #185"),
    );
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
    let cli: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(cli["target"]["providerInstanceId"], OPUS.0, "{cli}");
    assert_eq!(cli["jevCache"], "miss");

    // Inline marker produces the same exclusion and hits the Jev cache.
    let (code, out, err) = run_rust(
        &fx,
        &[
            "--source",
            "claudeAgent",
            "--validate-target",
            SOL.0,
            SOL.1,
            "-",
        ],
        &mock,
        Some("[route:exclude=codex] Review PR #185"),
    );
    assert_eq!(code, 0, "{}", String::from_utf8_lossy(&err));
    let marked: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(marked["jevCache"], "hit", "{marked}");
    assert_eq!(marked["target"]["providerInstanceId"], OPUS.0, "{marked}");
    assert_eq!(marked["validation"]["allowed"], false, "{marked}");
    assert_eq!(
        marked["validation"]["reason"], "excluded for this route",
        "{marked}"
    );
}
