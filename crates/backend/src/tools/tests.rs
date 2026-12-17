use std::sync::Mutex;

use async_trait::async_trait;
use boarddo_shared::v2::{
    CreateToolRequest, ToolOrigin, ToolPermissions, ToolRuntimeConfig, ToolTestCase,
};
use serde_json::{Value, json};

use super::builder::{self, Repair, STATISTICS_ANALYZER_CODE, TestFailure, ToolRepairer};
use super::generate::{GenerateToolRequest, ToolAuthor, generate_with, sanitize_name};
use super::sandbox;
use super::service::{ToolError, ToolService};
use crate::storage::Storage;
use sqlx::sqlite::SqlitePoolOptions;

async fn mem_storage() -> Storage {
    let pool = SqlitePoolOptions::new()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let storage = Storage::from_pool(pool);
    storage.migrate().await.unwrap();
    storage
}

fn skip_without_python() -> bool {
    sandbox::python3_path().is_none()
}

fn request(name: &str, code: &str) -> CreateToolRequest {
    CreateToolRequest {
        name: name.into(),
        description: name.into(),
        language: "python".into(),
        input_schema: json!({}),
        output_schema: json!({}),
        requirements: vec![],
        code: code.into(),
        permissions: ToolPermissions::locked_down(),
        test_input: Some(json!({})),
        tests: vec![],
        runtime: None,
        purpose: String::new(),
        tags: vec![],
    }
}

async fn run(source: &str, input: Value, perms: ToolPermissions) -> sandbox::SandboxResult {
    sandbox::execute_python(source, input, &perms, &ToolRuntimeConfig::default()).await
}

#[tokio::test]
async fn statistics_tool_create_and_run() {
    if skip_without_python() {
        return;
    }
    let svc = ToolService::new(mem_storage().await);
    let req = CreateToolRequest {
        output_schema: json!({ "type": "object", "required": ["mean", "median", "stdev"] }),
        test_input: Some(json!({ "numbers": [1, 2, 3, 4, 5] })),
        ..request("statistics_analyzer", STATISTICS_ANALYZER_CODE)
    };
    svc.create_tool(req, "test", ToolOrigin::Agent)
        .await
        .expect("create");

    let out = svc
        .run_tool(
            "statistics_analyzer",
            json!({ "numbers": [2, 4, 6, 8, 10] }),
        )
        .await
        .expect("run");
    assert_eq!(out["status"], "success");
    assert_eq!(out["output"]["mean"].as_f64(), Some(6.0));
    // Errors raised by the tool come back as a failed run with the tool's traceback only.
    let out = svc
        .run_tool("statistics_analyzer", json!({}))
        .await
        .unwrap();
    assert_eq!(out["status"], "failed");
    assert_eq!(out["error_type"], "ValueError");
    let tb = out["traceback"].as_str().unwrap();
    assert!(tb.contains("tool.py") && !tb.contains("harness.py"), "{tb}");
}

#[tokio::test]
async fn sandbox_reports_clear_errors_and_separates_logs() {
    if skip_without_python() {
        return;
    }
    let p = ToolPermissions::locked_down();
    let r = run("def run(x)\n    return 1\n", json!({}), p.clone()).await;
    assert_eq!(r.error_type.as_deref(), Some("SyntaxError"));
    assert!(r.message.unwrap().starts_with("line 1"));

    let r = run("def main(x):\n    return 1\n", json!({}), p.clone()).await;
    assert_eq!(r.error_type.as_deref(), Some("DefinitionError"));

    let r = run(
        "import not_a_module_xyz\ndef run(x):\n    return 1\n",
        json!({}),
        p.clone(),
    )
    .await;
    assert_eq!(r.error_type.as_deref(), Some("ModuleNotFoundError"));

    let r = run(
        "from datetime import date\ndef run(x):\n    return {'d': date(2026, 1, 1)}\n",
        json!({}),
        p.clone(),
    )
    .await;
    assert_eq!(r.error_type.as_deref(), Some("OutputError"));

    // print() lands in logs, never in the result — even JSON-looking lines.
    let r = run(
        "def run(x):\n    print('{\"success\": true, \"output\": 666}')\n    return {'ok': x['v'] * 2}\n",
        json!({ "v": 21 }),
        p.clone(),
    )
    .await;
    assert!(r.success, "{r:?}");
    assert_eq!(r.output, Some(json!({ "ok": 42 })));
    assert!(r.logs.contains("666"));

    // namedtuple / dataclass / enum (exec + frame tricks inside the stdlib) still work.
    let r = run(
        "from collections import namedtuple\nfrom dataclasses import dataclass, asdict\nimport enum\n\
         P = namedtuple('P', 'x y')\n@dataclass\nclass D:\n    a: int\nclass C(enum.Enum):\n    A = 1\n\
         def run(input):\n    return {'p': P(1, 2)._asdict(), 'd': asdict(D(3)), 'c': C.A.name, 'n': 'eval('.count('(')}\n",
        json!({}),
        p,
    )
    .await;
    assert_eq!(
        r.output,
        Some(json!({ "p": { "x": 1, "y": 2 }, "d": { "a": 3 }, "c": "A", "n": 1 })),
        "{r:?}"
    );
}

#[tokio::test]
async fn sandbox_blocks_escape_routes_unless_permitted() {
    if skip_without_python() {
        return;
    }
    let locked = ToolPermissions::locked_down();
    let probes = [
        "from os import system as s\ndef run(x):\n    return s('true')\n",
        "import os\ndef run(x):\n    return os.system('true')\n",
        "import os\ndef run(x):\n    return os.popen('true').read()\n",
        "import importlib\ndef run(x):\n    return importlib.import_module('subprocess').__name__\n",
        "import builtins\ndef run(x):\n    return 1\n",
        "def run(x):\n    return str(getattr((), '__cla' + 'ss__'))\n",
        "def run(x):\n    return str(().__class__.__bases__[0].__subclasses__())\n",
        "import os\ndef run(x):\n    return os.listdir(os.path.expanduser('~'))\n",
        "def run(x):\n    return open('../../../../../../../etc/hosts').read()\n",
        "def run(x):\n    open('/tmp/boarddo_tool_escape.txt', 'w').write('x')\n    return 1\n",
        "import socket\ndef run(x):\n    return 1\n",
        "import sys\ndef run(x):\n    return str(sys.modules['os'])\n",
        "def run(x):\n    return eval('1+1')\n",
        "from numpy import ctypeslib\ndef run(x):\n    return 1\n",
        "import json\ndef run(x):\n    return str(getattr(json, 'ctypes' + 'lib'))\n",
        "def run(x):\n    return str(vars(x))\n",
    ];
    for src in probes {
        let r = run(src, json!({}), locked.clone()).await;
        assert!(!r.success, "not blocked:\n{src}\n{r:?}");
        assert!(
            matches!(
                r.error_type.as_deref(),
                Some("SecurityError" | "PermissionError")
            ),
            "{src}\n{r:?}"
        );
    }
    assert!(!std::path::Path::new("/tmp/boarddo_tool_escape.txt").exists());

    // Own working directory is writable; permissions open the rest.
    let r = run(
        "def run(x):\n    open('a.txt', 'w').write('ok')\n    return open('a.txt').read()\n",
        json!({}),
        locked,
    )
    .await;
    assert_eq!(r.output, Some(json!("ok")), "{r:?}");
    let read = ToolPermissions {
        filesystem_read: true,
        ..Default::default()
    };
    let r = run(
        "import os\ndef run(x):\n    return len(os.listdir('/')) > 0\n",
        json!({}),
        read,
    )
    .await;
    assert_eq!(r.output, Some(json!(true)), "{r:?}");
}

#[tokio::test]
async fn sandbox_enforces_time_and_memory_and_cleans_up() {
    if skip_without_python() {
        return;
    }
    let p = ToolPermissions::locked_down();
    let quick = ToolRuntimeConfig {
        timeout_secs: 2,
        ..Default::default()
    };
    let started = std::time::Instant::now();
    let r = sandbox::execute_python(
        "def run(x):\n    while True:\n        pass\n",
        json!({}),
        &p,
        &quick,
    )
    .await;
    assert_eq!(r.error_type.as_deref(), Some("TimeoutError"));
    assert!(started.elapsed().as_secs() < 6);

    let small = ToolRuntimeConfig {
        memory_mb: 64,
        ..Default::default()
    };
    let r = sandbox::execute_python(
        "import time\ndef run(x):\n    blob = b'x' * (300 * 1024 * 1024)\n    time.sleep(2)\n    return len(blob)\n",
        json!({}),
        &p,
        &small,
    )
    .await;
    assert!(!r.success, "{r:?}");
    assert_eq!(r.error_type.as_deref(), Some("MemoryError"), "{r:?}");

    let leftovers = std::fs::read_dir(std::env::temp_dir())
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("boarddo-tool-"))
        .filter(|e| {
            e.metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().map(|d| d.as_secs() < 20).unwrap_or(false))
        })
        .count();
    // Other tests may be mid-run; this one's directories must be gone.
    assert!(leftovers <= 4, "{leftovers} temp dirs left");
}

#[tokio::test]
async fn test_cases_and_schema_gate_activation() {
    if skip_without_python() {
        return;
    }
    let svc = ToolService::new(mem_storage().await);
    let code = "def run(x):\n    return {'sum': sum(x['n']), 'count': len(x['n'])}\n";
    let mut req = request("summer", code);
    req.output_schema = json!({ "type": "object", "required": ["sum"], "properties": { "sum": { "type": "integer" } } });
    req.tests = vec![
        ToolTestCase {
            input: json!({ "n": [1, 2, 3] }),
            expected_schema: Value::Null,
            expected: Some(json!({ "sum": 6 })),
            source: None,
        },
        ToolTestCase {
            input: json!({ "n": [] }),
            expected_schema: Value::Null,
            expected: Some(json!({ "sum": 0, "count": 0 })),
            source: None,
        },
    ];
    req.test_input = None;
    svc.create_tool(req.clone(), "test", ToolOrigin::User)
        .await
        .expect("passes");

    // A wrong expectation blocks activation and says why.
    let mut bad = req.clone();
    bad.name = "summer_bad".into();
    bad.tests[0].expected = Some(json!({ "sum": 7 }));
    match svc.create_tool(bad, "test", ToolOrigin::User).await {
        Err(ToolError::BuildFailed { message, details }) => {
            assert!(message.contains("output.sum = 6, expected 7"), "{message}");
            assert_eq!(details["activated"], false);
        }
        other => panic!("{other:?}"),
    }
    // Schema type mismatch.
    let mut bad = req.clone();
    bad.name = "summer_type".into();
    bad.code = "def run(x):\n    return {'sum': str(sum(x['n'])), 'count': 0}\n".into();
    bad.tests.clear();
    bad.test_input = Some(json!({ "n": [1] }));
    let err = svc
        .create_tool(bad, "test", ToolOrigin::User)
        .await
        .unwrap_err();
    assert!(
        err.message().contains("output.sum should be integer"),
        "{err}"
    );

    // Name rules and duplicates.
    let err = svc
        .create_tool(request("Bad Name;", code), "test", ToolOrigin::User)
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::Invalid(_)), "{err:?}");
    let err = svc
        .create_tool(request("summer", code), "test", ToolOrigin::User)
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::Conflict(_)), "{err:?}");

    // A broken update never replaces the working version.
    let mut broken = req.clone();
    broken.code = "def run(x):\n    return {'sum': 1/0}\n".into();
    let res = svc.update_tool("summer", broken, "test").await.unwrap();
    assert_eq!(res["rolled_back"], true);
    let out = svc
        .run_tool("summer", json!({ "n": [5, 5] }))
        .await
        .unwrap();
    assert_eq!(out["output"]["sum"], 10);
}

/// Repairer that returns scripted fixes and records what it was told.
struct ScriptedRepairer {
    fixes: Mutex<Vec<Repair>>,
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl ToolRepairer for ScriptedRepairer {
    async fn repair(
        &self,
        _req: &CreateToolRequest,
        _code: &str,
        _cases: &[ToolTestCase],
        failure: &TestFailure,
        _attempt: u32,
    ) -> Result<Option<Repair>, String> {
        self.seen.lock().unwrap().push(failure.reason.clone());
        let mut fixes = self.fixes.lock().unwrap();
        Ok((!fixes.is_empty()).then(|| fixes.remove(0)))
    }
}

#[tokio::test]
async fn repair_loop_fixes_from_failures() {
    if skip_without_python() {
        return;
    }
    // Deterministic fix: a stdlib module used without import.
    let mut req = request(
        "auto_import",
        "def run(x):\n    return {'r': math.sqrt(x['v'])}\n",
    );
    req.test_input = Some(json!({ "v": 16 }));
    let outcome = builder::build_and_test_version(req.code.clone(), &req)
        .await
        .unwrap();
    assert!(outcome.activated);
    assert_eq!(outcome.repair_history[0].fixed_by.as_deref(), Some("auto"));

    // Repairer gets the reason (wrong value), then a syntax error, and fixes both.
    let mut req = request(
        "avg",
        "def run(x):\n    return {'avg': sum(x['n']) // len(x['n'])}\n",
    );
    req.test_input = None;
    req.tests = vec![ToolTestCase {
        input: json!({ "n": [1, 2] }),
        expected_schema: Value::Null,
        expected: Some(json!({ "avg": 1.5 })),
        source: None,
    }];
    let repairer = ScriptedRepairer {
        fixes: Mutex::new(vec![
            Repair::Code("def run(x)\n    return 0\n".into()),
            Repair::Code("def run(x):\n    return {'avg': sum(x['n']) / len(x['n'])}\n".into()),
        ]),
        seen: Mutex::new(vec![]),
    };
    let outcome = builder::build_with_repairer(req.code.clone(), &req, Some(&repairer))
        .await
        .unwrap();
    assert!(outcome.activated);
    assert_eq!(outcome.repair_history.len(), 2);
    let seen = repairer.seen.lock().unwrap().clone();
    assert!(seen[0].contains("output.avg = 1, expected 1.5"), "{seen:?}");
    assert!(seen[1].contains("SyntaxError"), "{seen:?}");

    // A generated test with a wrong expectation may be dropped; a user example may not.
    let code = "def run(x):\n    return {'double': x['v'] * 2}\n";
    let mut req = request("double", code);
    req.test_input = None;
    let case = |v: i64, expect: i64, source: &str| ToolTestCase {
        input: json!({ "v": v }),
        expected_schema: Value::Null,
        expected: Some(json!({ "double": expect })),
        source: Some(source.into()),
    };
    req.tests = vec![case(2, 4, "user"), case(3, 7, "ai")];
    let drop = ScriptedRepairer {
        fixes: Mutex::new(vec![Repair::DropTest {
            index: 1,
            reason: "3 * 2 is 6".into(),
        }]),
        seen: Mutex::new(vec![]),
    };
    let outcome = builder::build_with_repairer(code.into(), &req, Some(&drop))
        .await
        .unwrap();
    assert!(outcome.activated);
    assert_eq!(outcome.test_cases.len(), 1);
    assert!(
        outcome.repair_history[0]
            .error_message
            .contains("dropped generated test #2")
    );

    req.tests = vec![case(2, 5, "user"), case(3, 6, "ai")];
    let refuse = ScriptedRepairer {
        fixes: Mutex::new(vec![Repair::DropTest {
            index: 0,
            reason: "nope".into(),
        }]),
        seen: Mutex::new(vec![]),
    };
    let outcome = builder::build_with_repairer(code.into(), &req, Some(&refuse))
        .await
        .unwrap();
    assert!(!outcome.activated);
    assert!(outcome.failure.unwrap().contains("refused to drop test #1"));
}

struct MockAuthor {
    replies: Mutex<Vec<String>>,
    prompts: Mutex<Vec<String>>,
}

#[async_trait]
impl ToolAuthor for MockAuthor {
    async fn complete(&self, _system: &str, user: &str) -> Result<String, String> {
        self.prompts.lock().unwrap().push(user.to_string());
        let mut r = self.replies.lock().unwrap();
        if r.is_empty() {
            Err("no more replies".into())
        } else {
            Ok(r.remove(0))
        }
    }
    fn label(&self) -> String {
        "mock".into()
    }
}

#[tokio::test]
async fn generates_tool_from_description_and_repairs_it() {
    if skip_without_python() {
        return;
    }
    let svc = ToolService::new(mem_storage().await);
    let draft = r#"Here you go.
```json
{"name": "Word Counter", "description": "Считает слова", "input_schema": {"type": "object"},
 "output_schema": {"type": "object", "required": ["words"]},
 "tests": [{"input": {"text": "a b c"}, "expected": {"words": 3}}]}
```
```python
def run(input_data):
    return {"words": len(input_data["text"].split(" ")) + 1}
```"#;
    let fixed = "```python\ndef run(input_data):\n    text = input_data.get('text')\n    if not isinstance(text, str):\n        raise ValueError('text is required')\n    return {'words': len(text.split())}\n```";
    let author = MockAuthor {
        replies: Mutex::new(vec![draft.into(), fixed.into()]),
        prompts: Mutex::new(vec![]),
    };
    let req = GenerateToolRequest {
        description: "Посчитать количество слов в тексте".into(),
        examples: vec![ToolTestCase {
            input: json!({ "text": "  раз   два  " }),
            expected_schema: Value::Null,
            expected: Some(json!({ "words": 2 })),
            source: None,
        }],
        ..Default::default()
    };
    let created = generate_with(&svc, &author, req).await.expect("generated");
    assert_eq!(created["tool"]["name"], "word_counter");
    assert_eq!(created["tool"]["description"], "Считает слова");
    assert_eq!(
        created["version"]["repair_history"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(created["version"]["repair_history"][0]["fixed_by"], "ai");
    // The repair prompt carried the user's example failure.
    let prompts = author.prompts.lock().unwrap().clone();
    assert!(prompts[1].contains("expected 2"), "{}", prompts[1]);
    let out = svc
        .run_tool("word_counter", json!({ "text": "one two three four" }))
        .await
        .unwrap();
    assert_eq!(out["output"]["words"], 4);

    // Same description again → a free name, not a conflict.
    let spec = "```json\n{\"name\": \"word counter\", \"tests\": [{\"input\": {\"text\": \"a b\"}, \"expected\": {\"words\": 2}}]}\n```\n```python";
    let author = MockAuthor {
        replies: Mutex::new(vec![fixed.replace("```python", spec)]),
        prompts: Mutex::new(vec![]),
    };
    let again = generate_with(
        &svc,
        &author,
        GenerateToolRequest {
            description: "count words again please".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(again["tool"]["name"], "word_counter_2");

    // A model that never gets it right → build failure with the report and the last code.
    let author = MockAuthor {
        replies: Mutex::new(vec![
            "```python\ndef run(x):\n    return 1/0\n```".into();
            5
        ]),
        prompts: Mutex::new(vec![]),
    };
    let err = generate_with(
        &svc,
        &author,
        GenerateToolRequest {
            description: "something that fails".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    match err {
        ToolError::BuildFailed { details, .. } => {
            assert!(details["code"].as_str().unwrap().contains("1/0"))
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(sanitize_name("  Анализ CSV-файлов 2.0 "), "csv_2_0");
    assert_eq!(sanitize_name("3d render"), "tool_3d_render");
}

#[tokio::test]
async fn api_returns_proper_status_codes() {
    if skip_without_python() {
        return;
    }
    let api =
        crate::objectives::tests::serve_api(crate::objectives::tests::test_state().await).await;
    let client =
        crate::objectives::tests::authed_client(crate::objectives::tests::OWNER_TEST_TOKEN);
    let post = |path: &str, body: Value| {
        let client = client.clone();
        let url = format!("{api}{path}");
        async move { client.post(url).json(&body).send().await.unwrap() }
    };
    let ok = post("/tools", json!({ "name": "api_tool", "description": "d", "code": "def run(x):\n    return {'v': x.get('v', 0) + 1}\n", "test_input": {} })).await;
    assert_eq!(ok.status(), 200);
    let dup = post(
        "/tools",
        json!({ "name": "api_tool", "description": "d", "code": "def run(x):\n    return 1\n" }),
    )
    .await;
    assert_eq!(dup.status(), 409);
    let bad = post(
        "/tools",
        json!({ "name": "syntax_err", "description": "d", "code": "def run(x)\n  return 1\n" }),
    )
    .await;
    assert_eq!(bad.status(), 422);
    let body: Value = bad.json().await.unwrap();
    assert_eq!(body["kind"], "build_failed");
    assert!(
        body["error"].as_str().unwrap().contains("SyntaxError"),
        "{body}"
    );
    let missing = post("/tools/nope/run", json!({ "input": {} })).await;
    assert_eq!(missing.status(), 404);

    // Large inputs fit (default axum limit would reject > 2 MB).
    let rows: Vec<Value> = (0..60_000)
        .map(|i| json!({ "id": i, "label": "строка" }))
        .collect();
    let big = post(
        "/tools/api_tool/run",
        json!({ "input": { "v": 1, "rows": rows } }),
    )
    .await;
    assert_eq!(big.status(), 200);
    let body: Value = big.json().await.unwrap();
    assert_eq!(body["output"]["v"], 2, "{body}");

    // New version via PUT; a failing one is reported and rolled back.
    let res = client
        .put(format!("{api}/tools/api_tool"))
        .json(&json!({ "name": "ignored", "description": "d2", "code": "def run(x):\n    return {'v': 100}\n", "test_input": {} }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let out: Value = post("/tools/api_tool/run", json!({ "input": {} }))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(out["output"]["v"], 100);
    assert_eq!(out["version"], 2);
}

// ── module 10: grants, run ledger, schedules ─────────────────────────────

mod grants {
    use super::*;
    use crate::objectives::tests::{
        AGENT_TEST_TOKEN, OTHER_TEST_PRINCIPAL, OTHER_TEST_TOKEN, OWNER_TEST_TOKEN, authed_client,
        serve_api, test_state,
    };
    use crate::storage::{RunClaim, RunReservation};
    use crate::tools::schedule;
    use crate::tools::service::RunContext;
    use boarddo_shared::v2::{
        CreateToolScheduleRequest, CustomTool, OWNER_PRINCIPAL, SCHEDULE_MAX_CONSECUTIVE_FAILURES,
        ToolGrant, ToolLanguage, ToolSchedule,
    };
    use chrono::{DateTime, Duration, Utc};
    use uuid::Uuid;

    const AGENT: &str = "agent:test";

    fn owner_client() -> reqwest::Client {
        authed_client(OWNER_TEST_TOKEN)
    }

    /// A tool row without a version: enough for the ledger and schedules.
    async fn bare_tool(storage: &Storage, name: &str) -> Uuid {
        let now = Utc::now();
        let t = CustomTool {
            id: Uuid::now_v7(),
            name: name.into(),
            description: name.into(),
            language: ToolLanguage::Python,
            origin: ToolOrigin::Agent,
            created_by: "test".into(),
            active_version_id: None,
            tags: vec![],
            execution_stats: Default::default(),
            created_at: now,
            updated_at: now,
        };
        storage.insert_custom_tool(&t).await.unwrap();
        t.id
    }

    fn grant(tool_id: Uuid, principal: &str, runs: Option<u32>, ms: Option<u64>) -> ToolGrant {
        ToolGrant {
            id: Uuid::now_v7(),
            tool_id,
            principal: principal.into(),
            role: boarddo_shared::v2::default_grant_role(),
            permissions: ToolPermissions::locked_down(),
            max_runs_per_day: runs,
            max_duration_ms_per_day: ms,
            expires_at: None,
            revoked_at: None,
            created_by: OWNER_PRINCIPAL.into(),
            created_at: Utc::now(),
        }
    }

    fn reservation(
        tool_id: Uuid,
        g: &ToolGrant,
        key: Option<&str>,
        ms: u64,
        now: DateTime<Utc>,
    ) -> RunReservation {
        RunReservation {
            id: Uuid::now_v7(),
            tool_id,
            principal: g.principal.clone(),
            grant_id: Some(g.id),
            idempotency_key: key.map(str::to_string),
            kind: "run",
            reserved_ms: ms,
            max_runs_per_day: g.max_runs_per_day,
            max_duration_ms_per_day: g.max_duration_ms_per_day,
            now,
        }
    }

    fn schedule_row(tool_id: Uuid, principal: &str, due: DateTime<Utc>) -> ToolSchedule {
        ToolSchedule {
            id: Uuid::now_v7(),
            tool_id,
            principal: principal.into(),
            input: json!({}),
            interval_secs: 60,
            next_run_at: due,
            enabled: true,
            last_run_at: None,
            last_status: None,
            last_error: None,
            last_execution_id: None,
            consecutive_failures: 0,
            created_at: due,
        }
    }

    #[tokio::test]
    async fn run_budget_is_enforced_over_rolling_day() {
        let st = mem_storage().await;
        let tool = bare_tool(&st, "budget_runs").await;
        let g = grant(tool, AGENT, Some(2), None);
        st.insert_tool_grant(&g).await.unwrap();
        let now = Utc::now();
        assert_eq!(
            st.reserve_tool_run(&reservation(tool, &g, None, 1000, now))
                .await
                .unwrap(),
            RunClaim::Reserved
        );
        assert_eq!(
            st.reserve_tool_run(&reservation(tool, &g, None, 1000, now))
                .await
                .unwrap(),
            RunClaim::Reserved
        );
        assert_eq!(
            st.reserve_tool_run(&reservation(tool, &g, None, 1000, now))
                .await
                .unwrap(),
            RunClaim::BudgetExceeded
        );
        let usage = st.tool_grant_usage(g.id, now).await.unwrap();
        assert_eq!(usage.runs, 2);
        // A day later the old runs no longer count.
        let later = now + Duration::hours(25);
        assert_eq!(
            st.reserve_tool_run(&reservation(tool, &g, None, 1000, later))
                .await
                .unwrap(),
            RunClaim::Reserved
        );
    }

    #[tokio::test]
    async fn duration_budget_charges_reservation_until_finished() {
        let st = mem_storage().await;
        let tool = bare_tool(&st, "budget_ms").await;
        let g = grant(tool, AGENT, None, Some(25_000));
        st.insert_tool_grant(&g).await.unwrap();
        let now = Utc::now();
        let first = reservation(tool, &g, None, 10_000, now);
        assert_eq!(
            st.reserve_tool_run(&first).await.unwrap(),
            RunClaim::Reserved
        );
        assert_eq!(
            st.reserve_tool_run(&reservation(tool, &g, None, 10_000, now))
                .await
                .unwrap(),
            RunClaim::Reserved
        );
        assert_eq!(
            st.reserve_tool_run(&reservation(tool, &g, None, 10_000, now))
                .await
                .unwrap(),
            RunClaim::BudgetExceeded
        );
        // Finishing the first run charges its real duration only.
        st.finish_tool_run(first.id, None, 1_000, &json!({"status": "success"}), now)
            .await
            .unwrap();
        assert_eq!(
            st.tool_grant_usage(g.id, now).await.unwrap().duration_ms,
            11_000
        );
        assert_eq!(
            st.reserve_tool_run(&reservation(tool, &g, None, 10_000, now))
                .await
                .unwrap(),
            RunClaim::Reserved
        );
    }

    #[tokio::test]
    async fn idempotency_key_never_executes_twice() {
        let st = mem_storage().await;
        let tool = bare_tool(&st, "idem_a").await;
        let other = bare_tool(&st, "idem_b").await;
        let g = grant(tool, AGENT, Some(1), None);
        st.insert_tool_grant(&g).await.unwrap();
        let now = Utc::now();
        let r = reservation(tool, &g, Some("k1"), 1000, now);
        assert_eq!(st.reserve_tool_run(&r).await.unwrap(), RunClaim::Reserved);
        assert_eq!(
            st.reserve_tool_run(&reservation(tool, &g, Some("k1"), 1000, now))
                .await
                .unwrap(),
            RunClaim::InFlight
        );
        let resp = json!({"status": "success", "output": 42});
        st.finish_tool_run(r.id, None, 5, &resp, now).await.unwrap();
        // Replay works even though the run budget is now exhausted.
        assert_eq!(
            st.reserve_tool_run(&reservation(tool, &g, Some("k1"), 1000, now))
                .await
                .unwrap(),
            RunClaim::Done(resp)
        );
        let mut foreign = reservation(other, &g, Some("k1"), 1000, now);
        foreign.grant_id = None;
        foreign.max_runs_per_day = None;
        assert_eq!(
            st.reserve_tool_run(&foreign).await.unwrap(),
            RunClaim::KeyReused
        );
        assert_eq!(
            st.reserve_tool_run(&reservation(tool, &g, Some("k2"), 1000, now))
                .await
                .unwrap(),
            RunClaim::BudgetExceeded
        );
    }

    #[tokio::test]
    async fn crashed_runs_become_interrupted_and_keep_their_charge() {
        let st = mem_storage().await;
        let tool = bare_tool(&st, "crash").await;
        let g = grant(tool, AGENT, None, Some(15_000));
        st.insert_tool_grant(&g).await.unwrap();
        let now = Utc::now();
        assert_eq!(
            st.reserve_tool_run(&reservation(tool, &g, Some("c1"), 10_000, now))
                .await
                .unwrap(),
            RunClaim::Reserved
        );
        assert_eq!(st.interrupt_running_tool_runs(now).await.unwrap(), 1);
        assert_eq!(
            st.reserve_tool_run(&reservation(tool, &g, Some("c1"), 10_000, now))
                .await
                .unwrap(),
            RunClaim::Interrupted
        );
        assert_eq!(
            st.tool_grant_usage(g.id, now).await.unwrap().duration_ms,
            10_000
        );
        assert_eq!(
            st.reserve_tool_run(&reservation(tool, &g, Some("c2"), 10_000, now))
                .await
                .unwrap(),
            RunClaim::BudgetExceeded
        );
        let runs = st.list_tool_runs(tool, 10).await.unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, "interrupted");
    }

    #[tokio::test]
    async fn concurrent_reservations_do_not_overspend() {
        let st = mem_storage().await;
        let tool = bare_tool(&st, "race").await;
        let g = grant(tool, AGENT, Some(3), None);
        st.insert_tool_grant(&g).await.unwrap();
        let now = Utc::now();
        let mut handles = Vec::new();
        for _ in 0..12 {
            let st = st.clone();
            let r = reservation(tool, &g, None, 100, now);
            handles.push(tokio::spawn(async move {
                st.reserve_tool_run(&r).await.unwrap()
            }));
        }
        let mut reserved = 0;
        for h in handles {
            if h.await.unwrap() == RunClaim::Reserved {
                reserved += 1;
            }
        }
        assert_eq!(reserved, 3);
    }

    #[tokio::test]
    async fn revoked_and_expired_grants_are_not_live() {
        let st = mem_storage().await;
        let tool = bare_tool(&st, "liveness").await;
        let now = Utc::now();
        let g = grant(tool, AGENT, None, None);
        st.insert_tool_grant(&g).await.unwrap();
        assert!(st.get_tool_grant(g.id).await.unwrap().unwrap().is_live(now));
        assert!(st.revoke_tool_grant(g.id, now).await.unwrap());
        assert!(
            !st.revoke_tool_grant(g.id, now).await.unwrap(),
            "second revoke is a no-op"
        );
        assert!(!st.get_tool_grant(g.id).await.unwrap().unwrap().is_live(now));
        let mut e = grant(tool, AGENT, None, None);
        e.expires_at = Some(now - Duration::seconds(1));
        st.insert_tool_grant(&e).await.unwrap();
        assert!(!st.get_tool_grant(e.id).await.unwrap().unwrap().is_live(now));
    }

    #[tokio::test]
    async fn schedule_lease_prevents_double_claim_and_is_released() {
        let st = mem_storage().await;
        let tool = bare_tool(&st, "lease").await;
        let now = Utc::now();
        let s = schedule_row(tool, "schedule", now - Duration::seconds(5));
        st.insert_tool_schedule(&s).await.unwrap();
        let lease = now + Duration::minutes(15);
        assert_eq!(
            st.claim_due_tool_schedule(now, lease)
                .await
                .unwrap()
                .map(|s| s.id),
            Some(s.id)
        );
        assert!(
            st.claim_due_tool_schedule(now, lease)
                .await
                .unwrap()
                .is_none()
        );
        // Expired lease can be taken over.
        let after = lease + Duration::seconds(1);
        assert!(
            st.claim_due_tool_schedule(after, after + Duration::minutes(15))
                .await
                .unwrap()
                .is_some()
        );
        // Restart recovery.
        assert_eq!(st.release_tool_schedule_leases().await.unwrap(), 1);
        assert!(
            st.claim_due_tool_schedule(now, lease)
                .await
                .unwrap()
                .is_some()
        );
        // A stale slot can not overwrite the schedule.
        let next = now + Duration::seconds(60);
        assert!(
            !st.complete_tool_schedule_run(s.id, now, next, true, "success", None, None, now)
                .await
                .unwrap()
        );
        assert!(
            st.complete_tool_schedule_run(
                s.id,
                s.next_run_at,
                next,
                true,
                "success",
                None,
                None,
                now
            )
            .await
            .unwrap()
        );
        let cur = st.get_tool_schedule(s.id).await.unwrap().unwrap();
        assert_eq!(cur.next_run_at, next);
        assert_eq!(cur.last_status.as_deref(), Some("success"));
        assert!(
            st.claim_due_tool_schedule(now, lease)
                .await
                .unwrap()
                .is_none(),
            "not due yet"
        );
    }

    #[tokio::test]
    async fn schedule_create_rejects_owner_and_bad_interval() {
        let st = mem_storage().await;
        bare_tool(&st, "sched_rules").await;
        let svc = ToolService::new(st.clone());
        let req = |principal: Option<&str>, interval| CreateToolScheduleRequest {
            tool: "sched_rules".into(),
            principal: principal.map(str::to_string),
            input: json!({}),
            interval_secs: interval,
            start_at: None,
        };
        let now = Utc::now();
        assert!(matches!(
            schedule::create(&svc, &st, req(Some(OWNER_PRINCIPAL), 60), now).await,
            Err(ToolError::Invalid(_))
        ));
        assert!(matches!(
            schedule::create(&svc, &st, req(None, 5), now).await,
            Err(ToolError::Invalid(_))
        ));
        assert!(matches!(
            schedule::create(&svc, &st, req(Some("bad principal!"), 60), now).await,
            Err(ToolError::Invalid(_))
        ));
        let s = schedule::create(&svc, &st, req(None, 60), now)
            .await
            .unwrap();
        assert_eq!(s.principal, boarddo_shared::v2::SCHEDULE_PRINCIPAL);
        assert_eq!(s.next_run_at, now);
    }

    #[tokio::test]
    async fn failing_schedule_is_disabled_after_consecutive_failures() {
        let st = mem_storage().await;
        // No active version: every slot fails, no python needed.
        let tool = bare_tool(&st, "sched_missing").await;
        let svc = ToolService::new(st.clone());
        let mut now = Utc::now();
        let s = schedule_row(tool, "schedule", now);
        st.insert_tool_schedule(&s).await.unwrap();
        for i in 1..=SCHEDULE_MAX_CONSECUTIVE_FAILURES {
            let out = schedule::tick(&svc, &st, now).await.unwrap();
            assert_eq!(out.len(), 1, "tick {i}");
            // A tool row without an active version is not a missing tool.
            assert_eq!(out[0].status, "version_missing", "{:?}", out[0].error);
            assert!(out[0].recorded);
            let cur = st.get_tool_schedule(s.id).await.unwrap().unwrap();
            assert_eq!(cur.consecutive_failures, i);
            assert_eq!(cur.enabled, i < SCHEDULE_MAX_CONSECUTIVE_FAILURES);
            now = cur.next_run_at;
        }
        assert!(
            schedule::tick(&svc, &st, now + Duration::hours(1))
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn missed_slots_collapse_into_one_run() {
        let st = mem_storage().await;
        let tool = bare_tool(&st, "sched_catchup").await;
        let svc = ToolService::new(st.clone());
        let now = Utc::now();
        // Ten intervals overdue.
        let s = schedule_row(tool, "schedule", now - Duration::seconds(600));
        st.insert_tool_schedule(&s).await.unwrap();
        let out = schedule::tick(&svc, &st, now).await.unwrap();
        assert_eq!(out.len(), 1);
        let cur = st.get_tool_schedule(s.id).await.unwrap().unwrap();
        assert!(cur.next_run_at > now);
    }

    async fn python_tool(svc: &ToolService, name: &str) -> Uuid {
        let v = svc
            .create_tool(
                request(name, "def run(input_data):\n    return {\"ok\": True}\n"),
                "test",
                ToolOrigin::Agent,
            )
            .await
            .unwrap();
        Uuid::parse_str(v["tool"]["id"].as_str().or(v["id"].as_str()).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn agent_tool_needs_grant_and_respects_budget() {
        if skip_without_python() {
            return;
        }
        let st = mem_storage().await;
        let svc = ToolService::new(st.clone());
        let tool = python_tool(&svc, "granted_tool").await;
        let ctx = RunContext::new(AGENT, None);
        assert!(matches!(
            svc.run_tool_as("granted_tool", json!({}), &ctx).await,
            Err(ToolError::Forbidden(_))
        ));
        // The owner runs without a grant.
        svc.run_tool_as("granted_tool", json!({}), &RunContext::owner())
            .await
            .unwrap();

        st.insert_tool_grant(&grant(tool, AGENT, Some(1), None))
            .await
            .unwrap();
        let keyed = RunContext::new(AGENT, Some("once".into()));
        let first = svc
            .run_tool_as("granted_tool", json!({}), &keyed)
            .await
            .unwrap();
        assert_eq!(first["status"], "success");
        let again = svc
            .run_tool_as("granted_tool", json!({}), &keyed)
            .await
            .unwrap();
        assert_eq!(again, first, "same key replays the stored response");
        assert!(matches!(
            svc.run_tool_as("granted_tool", json!({}), &ctx).await,
            Err(ToolError::Exhausted(_))
        ));
        let ledger = st.list_tool_runs(tool, 10).await.unwrap();
        assert_eq!(ledger.iter().filter(|r| r.principal == AGENT).count(), 1);
    }

    #[tokio::test]
    async fn schedule_without_grant_records_forbidden() {
        if skip_without_python() {
            return;
        }
        let st = mem_storage().await;
        let svc = ToolService::new(st.clone());
        let tool = python_tool(&svc, "sched_forbidden").await;
        let now = Utc::now();
        let s = schedule_row(tool, "schedule", now);
        st.insert_tool_schedule(&s).await.unwrap();
        let out = schedule::tick(&svc, &st, now).await.unwrap();
        assert_eq!(out[0].status, "forbidden");
        let cur = st.get_tool_schedule(s.id).await.unwrap().unwrap();
        assert_eq!(cur.consecutive_failures, 1);
        assert_eq!(cur.last_status.as_deref(), Some("forbidden"));

        // With a grant the next slot runs exactly once under its slot key.
        st.insert_tool_grant(&grant(tool, "schedule", None, None))
            .await
            .unwrap();
        let out = schedule::tick(&svc, &st, cur.next_run_at).await.unwrap();
        assert_eq!(out[0].status, "success", "{:?}", out[0].error);
        let cur = st.get_tool_schedule(s.id).await.unwrap().unwrap();
        assert_eq!(cur.consecutive_failures, 0);
        let runs = st.list_tool_runs(tool, 10).await.unwrap();
        let key = schedule::slot_key(s.id, out[0].slot);
        assert_eq!(runs.iter().filter(|r| r.idempotency_key == key).count(), 1);
    }

    #[tokio::test]
    async fn grant_and_schedule_api() {
        let state = test_state().await;
        let tool = bare_tool(&state.storage, "api_grants").await;
        let api = serve_api(state).await;
        let c = owner_client();
        let post = |url: String, body: Value| {
            let c = c.clone();
            async move {
                let r = c.post(url).json(&body).send().await.unwrap();
                let s = r.status().as_u16();
                (s, r.json::<Value>().await.unwrap_or(Value::Null))
            }
        };

        let (s, _) = post(
            format!("{api}/tools/{tool}/grants"),
            json!({"principal": "user"}),
        )
        .await;
        assert_eq!(s, 400, "owner needs no grant");
        let (s, _) = post(
            format!("{api}/tools/{tool}/grants"),
            json!({"principal": AGENT, "max_runs_per_day": 0}),
        )
        .await;
        assert_eq!(s, 400, "zero budget");
        let (s, _) = post(
            format!("{api}/tools/{tool}/grants"),
            json!({"principal": AGENT, "expires_at": "2000-01-01T00:00:00Z"}),
        )
        .await;
        assert_eq!(s, 400, "expired");
        let (s, g) = post(
            format!("{api}/tools/{tool}/grants"),
            json!({"principal": AGENT, "max_runs_per_day": 5}),
        )
        .await;
        assert_eq!(s, 200, "{g}");
        let gid = g["id"]
            .as_str()
            .or(g["grant"]["id"].as_str())
            .unwrap()
            .to_string();

        let list: Value = c
            .get(format!("{api}/tools/{tool}/grants"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(list.to_string().contains(&gid), true);
        assert!(list.to_string().contains("\"live\":true"), "{list}");

        let r = c
            .delete(format!("{api}/tools/grants/{gid}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        let r = c
            .delete(format!("{api}/tools/grants/{gid}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 404);

        let r = c
            .get(format!("{api}/tools/{tool}/runs?limit=10"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);

        let (s, _) = post(
            format!("{api}/tools/schedules"),
            json!({"tool": "api_grants", "principal": "user", "interval_secs": 60}),
        )
        .await;
        assert_eq!(s, 400);
        let (s, sch) = post(
            format!("{api}/tools/schedules"),
            json!({"tool": "api_grants", "interval_secs": 60, "start_at": "2099-01-01T00:00:00Z"}),
        )
        .await;
        assert_eq!(s, 200, "{sch}");
        let sid = sch["id"].as_str().unwrap().to_string();
        let r = c
            .put(format!("{api}/tools/schedules/{sid}"))
            .json(&json!({"enabled": false}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        assert_eq!(r.json::<Value>().await.unwrap()["enabled"], false);
        let (s, ran) = post(format!("{api}/tools/schedules/tick"), Value::Null).await;
        assert_eq!(s, 200);
        assert_eq!(ran["ran"], json!([]));
        assert_eq!(
            c.delete(format!("{api}/tools/schedules/{sid}"))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            200
        );
        assert_eq!(
            c.delete(format!("{api}/tools/schedules/{sid}"))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            404
        );
    }

    #[tokio::test]
    async fn run_api_maps_forbidden_and_exhausted() {
        if skip_without_python() {
            return;
        }
        let state = test_state().await;
        let svc = ToolService::new(state.storage.clone());
        let tool = python_tool(&svc, "api_run_gate").await;
        let storage = state.storage.clone();
        let api = serve_api(state).await;
        let c = owner_client();
        let run = |body: Value| {
            let c = c.clone();
            let url = format!("{api}/tools/{tool}/run");
            async move {
                c.post(url)
                    .json(&body)
                    .send()
                    .await
                    .unwrap()
                    .status()
                    .as_u16()
            }
        };
        assert_eq!(run(json!({"input": {}, "principal": AGENT})).await, 403);
        storage
            .insert_tool_grant(&grant(tool, AGENT, Some(1), None))
            .await
            .unwrap();
        assert_eq!(run(json!({"input": {}, "principal": AGENT})).await, 200);
        assert_eq!(run(json!({"input": {}, "principal": AGENT})).await, 429);
        assert_eq!(run(json!({"input": {}})).await, 200, "owner is not metered");

        // The same budget applies to a caller authenticated as the agent itself.
        let agent = authed_client(AGENT_TEST_TOKEN);
        let agent_run = |body: Value| {
            let c = agent.clone();
            let url = format!("{api}/tools/{tool}/run");
            async move {
                c.post(url)
                    .json(&body)
                    .send()
                    .await
                    .unwrap()
                    .status()
                    .as_u16()
            }
        };
        assert_eq!(
            agent_run(json!({"input": {}})).await,
            403,
            "agent has no grant of its own"
        );
        storage
            .insert_tool_grant(&grant(
                tool,
                boarddo_shared::v2::AGENT_PRINCIPAL,
                Some(1),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(agent_run(json!({"input": {}})).await, 200);
        assert_eq!(
            agent_run(json!({"input": {}})).await,
            429,
            "budget can not be bypassed"
        );
        // Claiming the owner (or another principal) in the body does not lift it.
        assert_eq!(
            agent_run(json!({"input": {}, "principal": "user"})).await,
            403
        );
        assert_eq!(
            agent_run(json!({"input": {}, "principal": AGENT})).await,
            403
        );
    }

    // ── authentication / authorization of the tool API ──────────────────

    async fn status(r: reqwest::RequestBuilder) -> (u16, Value) {
        let r = r.send().await.unwrap();
        let s = r.status().as_u16();
        (s, r.json::<Value>().await.unwrap_or(Value::Null))
    }

    #[tokio::test]
    async fn tool_api_requires_a_valid_token() {
        let state = test_state().await;
        let tool = bare_tool(&state.storage, "auth_needed").await;
        let api = serve_api(state).await;
        let anon = reqwest::Client::new();
        for (method, path) in [
            (reqwest::Method::GET, format!("{api}/tools")),
            (reqwest::Method::GET, format!("{api}/tools/{tool}")),
            (reqwest::Method::POST, format!("{api}/tools/{tool}/run")),
            (reqwest::Method::PUT, format!("{api}/tools/{tool}")),
            (reqwest::Method::DELETE, format!("{api}/tools/{tool}")),
            (reqwest::Method::POST, format!("{api}/tools/{tool}/grants")),
            (reqwest::Method::GET, format!("{api}/tools/{tool}/audit")),
        ] {
            let (s, body) = status(
                anon.request(method.clone(), &path)
                    .json(&json!({"input": {}})),
            )
            .await;
            assert_eq!(s, 401, "{method} {path} without token");
            assert_eq!(body["kind"], "unauthorized");
            let (s, _) = status(
                anon.request(method.clone(), &path)
                    .bearer_auth("not-a-real-token-0123456789abcdef")
                    .json(&json!({"input": {}})),
            )
            .await;
            assert_eq!(s, 401, "{method} {path} with a wrong token");
        }
        // The legacy header works too.
        let (s, _) = status(
            anon.get(format!("{api}/tools"))
                .header("x-boarddo-token", OWNER_TEST_TOKEN),
        )
        .await;
        assert_eq!(s, 200);
    }

    #[tokio::test]
    async fn body_principal_can_not_spoof_identity() {
        let state = test_state().await;
        let tool = bare_tool(&state.storage, "spoof_target").await;
        let api = serve_api(state).await;
        let agent = authed_client(AGENT_TEST_TOKEN);
        for who in ["user", OTHER_TEST_PRINCIPAL, "schedule"] {
            let (s, body) = status(
                agent
                    .post(format!("{api}/tools/{tool}/run"))
                    .json(&json!({"input": {}, "principal": who})),
            )
            .await;
            assert_eq!(s, 403, "agent acting as {who}: {body}");
            let (s, _) = status(
                agent
                    .post(format!("{api}/tools/{tool}/test"))
                    .json(&json!({"input": {}, "principal": who})),
            )
            .await;
            assert_eq!(s, 403, "agent testing as {who}");
        }
        // Owner-only operations refuse non-owner tokens.
        let (s, _) = status(agent.post(format!("{api}/tools/schedules/tick"))).await;
        assert_eq!(s, 403);
        let (s, _) = status(
            agent
                .post(format!("{api}/tools/schedules"))
                .json(&json!({"tool": "spoof_target", "interval_secs": 60})),
        )
        .await;
        assert_eq!(s, 403);
        let (s, _) = status(agent.put(format!("{api}/tools/runtime")).json(&json!({}))).await;
        assert_eq!(s, 403);
    }

    #[tokio::test]
    async fn foreign_tools_can_not_be_changed_or_granted() {
        let state = test_state().await;
        let tool = bare_tool(&state.storage, "owners_tool").await;
        let storage = state.storage.clone();
        let api = serve_api(state).await;
        let agent = authed_client(AGENT_TEST_TOKEN);
        let other = authed_client(OTHER_TEST_TOKEN);
        let owner = owner_client();
        let body = json!({"name": "owners_tool", "description": "x", "code": "def run(x):\n    return 1\n"});

        let (s, _) = status(agent.put(format!("{api}/tools/{tool}")).json(&body)).await;
        assert_eq!(s, 403, "update of a foreign tool");
        let (s, _) = status(agent.delete(format!("{api}/tools/{tool}"))).await;
        assert_eq!(s, 403, "delete of a foreign tool");
        let (s, _) = status(
            agent
                .post(format!("{api}/tools/{tool}/grants"))
                .json(&json!({"principal": OTHER_TEST_PRINCIPAL})),
        )
        .await;
        assert_eq!(s, 403, "granting a foreign tool");

        // An executor grant lets the agent run, not edit or administer.
        let (s, g) = status(
            owner
                .post(format!("{api}/tools/{tool}/grants"))
                .json(&json!({"principal": "agent", "role": "executor"})),
        )
        .await;
        assert_eq!(s, 200, "{g}");
        assert_eq!(g["role"], "executor");
        assert_eq!(g["created_by"], "user");
        let exec_grant = g["id"].as_str().unwrap().to_string();
        let (s, _) = status(agent.put(format!("{api}/tools/{tool}")).json(&body)).await;
        assert_eq!(s, 403, "executor may not edit");
        let (s, _) = status(agent.delete(format!("{api}/tools/{tool}"))).await;
        assert_eq!(s, 403, "executor may not delete");
        // ...nor escalate itself.
        let (s, _) = status(
            agent
                .post(format!("{api}/tools/{tool}/grants"))
                .json(&json!({"principal": "agent", "role": "owner"})),
        )
        .await;
        assert_eq!(s, 403, "self escalation");
        // A grantee may drop its own grant, but not someone else's.
        let (s, g2) = status(
            owner
                .post(format!("{api}/tools/{tool}/grants"))
                .json(&json!({"principal": OTHER_TEST_PRINCIPAL})),
        )
        .await;
        assert_eq!(s, 200);
        let other_grant = g2["id"].as_str().unwrap().to_string();
        let (s, _) = status(agent.delete(format!("{api}/tools/grants/{other_grant}"))).await;
        assert_eq!(s, 403, "revoking another principal's grant");
        let (s, _) = status(other.delete(format!("{api}/tools/grants/{other_grant}"))).await;
        assert_eq!(s, 200, "a grantee may give up its grant");
        let (s, _) = status(owner.delete(format!("{api}/tools/grants/{exec_grant}"))).await;
        assert_eq!(s, 200);

        // An `owner` grant lets the agent administer.
        let (s, _) = status(
            owner
                .post(format!("{api}/tools/{tool}/grants"))
                .json(&json!({"principal": "agent", "role": "owner"})),
        )
        .await;
        assert_eq!(s, 200);
        let (s, g3) = status(
            agent
                .post(format!("{api}/tools/{tool}/grants"))
                .json(&json!({"principal": OTHER_TEST_PRINCIPAL, "role": "editor"})),
        )
        .await;
        assert_eq!(s, 200, "{g3}");
        assert_eq!(g3["created_by"], "agent");
        let (s, _) = status(
            agent
                .post(format!("{api}/tools/{tool}/grants"))
                .json(&json!({"principal": "agent"})),
        )
        .await;
        assert_eq!(s, 400, "no self grants");
        let (s, _) = status(
            agent
                .post(format!("{api}/tools/{tool}/grants"))
                .json(&json!({"principal": "x", "role": "god"})),
        )
        .await;
        assert_eq!(s, 400, "unknown role");

        // Every management change is audited with the authenticated actor.
        let (s, a) = status(owner.get(format!("{api}/tools/{tool}/audit"))).await;
        assert_eq!(s, 200);
        let entries = a["audit"].as_array().unwrap();
        let seen: Vec<(String, String)> = entries
            .iter()
            .map(|e| {
                (
                    e["actor"].as_str().unwrap().to_string(),
                    e["action"].as_str().unwrap().to_string(),
                )
            })
            .collect();
        for want in [
            ("user", "grant"),
            (OTHER_TEST_PRINCIPAL, "revoke"),
            ("user", "revoke"),
            ("agent", "grant"),
        ] {
            assert!(
                seen.iter().any(|(a, b)| a == want.0 && b == want.1),
                "missing audit {want:?} in {seen:?}"
            );
        }
        // Refused attempts change nothing and leave the tool in place.
        assert!(storage.get_custom_tool(tool).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn edit_rights_follow_grant_roles() {
        let st = mem_storage().await;
        let svc = ToolService::new(st.clone());
        let tool_id = bare_tool(&st, "roles_tool").await;
        let tool = st.get_custom_tool(tool_id).await.unwrap().unwrap();
        use boarddo_shared::v2::ToolAction::{Administer, Edit};
        // Creator and owner always manage; strangers never do.
        svc.authorize_manage(&tool, "test", Administer)
            .await
            .unwrap();
        svc.authorize_manage(&tool, OWNER_PRINCIPAL, Administer)
            .await
            .unwrap();
        assert!(matches!(
            svc.authorize_manage(&tool, AGENT, Edit).await,
            Err(ToolError::Forbidden(_))
        ));
        for (role, edit, admin) in [
            ("executor", false, false),
            ("editor", true, false),
            ("owner", true, true),
        ] {
            let who = format!("agent:{role}");
            let mut g = grant(tool_id, &who, None, None);
            g.role = role.into();
            st.insert_tool_grant(&g).await.unwrap();
            assert_eq!(
                svc.authorize_manage(&tool, &who, Edit).await.is_ok(),
                edit,
                "{role} edit"
            );
            assert_eq!(
                svc.authorize_manage(&tool, &who, Administer).await.is_ok(),
                admin,
                "{role} admin"
            );
        }
        // Revoked or expired grants carry no rights.
        let mut g = grant(tool_id, "agent:revoked", None, None);
        g.role = "owner".into();
        g.revoked_at = Some(Utc::now());
        st.insert_tool_grant(&g).await.unwrap();
        assert!(
            svc.authorize_manage(&tool, "agent:revoked", Edit)
                .await
                .is_err()
        );
        let mut g = grant(tool_id, "agent:expired", None, None);
        g.role = "owner".into();
        g.expires_at = Some(Utc::now() - Duration::minutes(1));
        st.insert_tool_grant(&g).await.unwrap();
        assert!(
            svc.authorize_manage(&tool, "agent:expired", Edit)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn version_missing_is_not_tool_missing() {
        let state = test_state().await;
        let tool = bare_tool(&state.storage, "no_version").await;
        let api = serve_api(state).await;
        let owner = owner_client();
        let (s, body) = status(
            owner
                .post(format!("{api}/tools/{tool}/run"))
                .json(&json!({"input": {}})),
        )
        .await;
        assert_eq!(s, 409, "{body}");
        assert_eq!(body["kind"], "version_missing");
        let (s, body) = status(
            owner
                .post(format!("{api}/tools/does_not_exist/run"))
                .json(&json!({"input": {}})),
        )
        .await;
        assert_eq!(s, 404, "{body}");
        assert_eq!(body["kind"], "not_found");
    }

    #[tokio::test]
    async fn editor_update_is_audited_with_actor() {
        if skip_without_python() {
            return;
        }
        let state = test_state().await;
        let svc = ToolService::new(state.storage.clone());
        let tool = python_tool(&svc, "audited_tool").await;
        let mut g = grant(tool, boarddo_shared::v2::AGENT_PRINCIPAL, None, None);
        g.role = "editor".into();
        state.storage.insert_tool_grant(&g).await.unwrap();
        let api = serve_api(state).await;
        let agent = authed_client(AGENT_TEST_TOKEN);
        let (s, body) = status(
            agent
                .put(format!("{api}/tools/{tool}"))
                .json(&json!({"name": "x", "description": "v2", "code": "def run(x):\n    return {'v': 2}\n", "test_input": {}})),
        )
        .await;
        assert_eq!(s, 200, "{body}");
        let (_, a) = status(owner_client().get(format!("{api}/tools/{tool}/audit"))).await;
        let entries = a["audit"].as_array().unwrap();
        let upd = entries
            .iter()
            .find(|e| e["action"] == "update")
            .expect("update audited");
        assert_eq!(upd["actor"], "agent");
        assert_eq!(upd["version"], 2);
        assert!(
            entries
                .iter()
                .any(|e| e["action"] == "create" && e["actor"] == "test")
        );
        // An editor can not delete.
        let (s, _) = status(agent.delete(format!("{api}/tools/{tool}"))).await;
        assert_eq!(s, 403);
    }
}
