use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::PathBuf,
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    thread,
};

const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const BASE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn server(
    status: &str,
    headers: &str,
    answer: Value,
) -> (String, thread::JoinHandle<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let response = reply(status, headers, answer);
    let thread = thread::spawn(move || exchange(&listener, &response));
    (base, thread)
}

fn reply(status: &str, headers: &str, answer: Value) -> String {
    format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
        answer.to_string().len()
    )
}

fn exchange(listener: &TcpListener, response: &str) -> (String, Value) {
    let (mut stream, _) = listener.accept().unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(&mut stream);
    let mut head = String::new();
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" || line.is_empty() {
            break;
        }
        let lowercase = line.to_ascii_lowercase();
        if let Some(size) = lowercase.strip_prefix("content-length:") {
            length = size.trim().parse().unwrap();
        }
        head.push_str(&line);
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    stream.write_all(response.as_bytes()).unwrap();
    let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
    (head, body)
}

fn cli() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_dengel"));
    command.env_remove("DENGEL_CLOUDFLARE_ACCESS_TOKEN_FILE");
    command.env_remove("DENGEL_GATEWAY_URL");
    command.env_remove("DENGEL_GATEWAY_TOKEN");
    command
}

#[test]
fn receipt_read_keeps_gateway_sources_and_encodes_search() {
    let answer = json!({
        "api_version": "v1", "surface": "/v1/receipts",
        "sources": { "build": { "status": "ok" }, "git": { "status": "not_supported" }},
        "data": { "receipts": [{ "id": "receipt:sample", "signature": {"key_id":"sample-key"} }] },
    });
    let (url, server) = server("200 OK", "", answer.clone());
    let output = cli()
        .args(["--json", "receipt", "--q", "receipt: a & b"])
        .env("DENGEL_GATEWAY_URL", format!("{url}/v1/"))
        .env("DENGEL_GATEWAY_TOKEN", "sample-workspace-token")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"schema_version": 1, "api_version": "v1", "data": answer})
    );
    let (head, _) = server.join().unwrap();
    assert!(head.starts_with("GET /v1/receipts?q=receipt%3A+a+%26+b "));
    assert!(head
        .to_ascii_lowercase()
        .contains("authorization: bearer sample-workspace-token"));
}

#[test]
fn queue_has_distinct_exit_and_timeline_uses_correct_route() {
    let (url, queue) = server("200 OK", "", json!({"data":{"items":[{"id":"sample"}]}}));
    let output = cli()
        .args(["status", "--waiting"])
        .env("DENGEL_GATEWAY_URL", format!("{url}/v1"))
        .env("DENGEL_GATEWAY_TOKEN", "test")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4));
    assert!(queue
        .join()
        .unwrap()
        .0
        .starts_with("GET /v1/approval-queue "));
    let (url, run) = server("200 OK", "", json!({"data":{"events":[]}}));
    let output = cli()
        .args(["run", "timeline", "build-id"])
        .env("DENGEL_GATEWAY_URL", format!("{url}/v1"))
        .env("DENGEL_GATEWAY_TOKEN", "test")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(run
        .join()
        .unwrap()
        .0
        .starts_with("GET /v1/runs/build-id/timeline "));
}

#[test]
fn inbox_prints_the_exact_review_link_and_never_guesses_an_item() {
    // Exercise the real CLI against a queue with two items of different kinds.
    let rows = json!([
        {"kind":"delivery", "id":"bundle-1", "build_id":"bld-99"},
        {"kind":"proposal", "id":"review-1", "proposal_id":"proposal:one",
         "detail":{"project":{"id":"project-one"}}}
    ]);
    for (id, coverage, exit, expected) in [
        ("review-1", "ok", 0, "review_url"),
        ("missing", "ok", 3, "not_in_inbox"),
        ("missing", "partial", 1, "inbox_unavailable"),
    ] {
        let (url, request) = server(
            "200 OK",
            "",
            json!({"data":{"items":rows}, "sources":{"build":{"status":coverage}}}),
        );
        let output = cli()
            .args(["--json", "inbox", id])
            .env("DENGEL_GATEWAY_URL", format!("{url}/v1"))
            .env("DENGEL_PANEL_URL", format!("{url}/"))
            .env("DENGEL_GATEWAY_TOKEN", "test")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(exit));
        if exit == 0 {
            let json: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(
                json[expected],
                format!("{url}/projects/project-one/changes/proposal:one")
            );
        } else {
            assert!(output.stdout.is_empty());
            let error: Value = serde_json::from_slice(&output.stderr).unwrap();
            assert_eq!(error["code"], expected);
        }
        assert!(request
            .join()
            .unwrap()
            .0
            .starts_with("GET /v1/approval-queue "));
    }
}

#[test]
fn inbox_confirmation_reads_the_browser_result_without_a_write_credential() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let served = thread::spawn(move || {
        let mut reply_data = json!({
            "sources":{"build":{"status":"ok"}},
            "data":{"id":"decision:one","build":"bld-one","build_id":"bld-one",
                "kind":"intent_clarification","answered":null,
                "alternatives":[{"id":"revise","label":"Request a correction"}]}
        });
        for answered in [false, true] {
            if answered {
                reply_data["data"]["answered"] =
                    json!({"choice":"revise","at":"2026-11-14T22:00:00Z"});
            }
            let (request, body) = exchange(&listener, &reply("200 OK", "", reply_data.clone()));
            assert!(request.starts_with("GET /v1/needs-you/decision:one "));
            assert!(body.is_null());
        }
    });
    let output = cli()
        .args([
            "--json",
            "inbox",
            "decision:one",
            "--confirm",
            "--no-browser",
        ])
        .env("DENGEL_GATEWAY_URL", format!("{url}/v1"))
        .env("DENGEL_PANEL_URL", format!("{url}/"))
        .env("DENGEL_GATEWAY_TOKEN", "delegated-test-token")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr)
        .contains(&format!("{url}/runs/bld-one/needs-you/decision:one")));
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"schema_version":1,"status":"recorded","item_id":"decision:one",
            "build_id":"bld-one","choice_id":"revise","choice_label":"Request a correction",
            "recorded_at":"2026-11-14T22:00:00Z"}),
    );
    served.join().unwrap();
}

#[test]
fn spec_create_and_edit_use_the_workspace_draft_and_preserve_conflicts() {
    let fixture = Fixture::new();
    let file = fixture.0.join("spec.md");
    fs::write(&file, "Add a booking page.\n").unwrap();
    for (args, status, method, revision) in [
        (
            vec!["spec", "create"],
            "201 Created",
            "POST /v1/intent-drafts ",
            None,
        ),
        (
            vec!["spec", "edit", "draft-1", "--revision", "2"],
            "409 Conflict",
            "PATCH /v1/intent-drafts/draft-1 ",
            Some(2),
        ),
    ] {
        let (origin, request) = server(
            status,
            "",
            json!({"code":"conflict","data":{"id":"draft-1"}}),
        );
        let output = cli()
            .arg("--json")
            .args(args)
            .arg("--file")
            .arg(&file)
            .args(["--key", "fixture-save"])
            .env("DENGEL_GATEWAY_URL", format!("{origin}/v1"))
            .env("DENGEL_GATEWAY_TOKEN", "fixture-workspace")
            .output()
            .unwrap();
        let (head, body) = request.join().unwrap();
        assert!(head.starts_with(method), "{head}");
        assert_eq!(body["prose"], "Add a booking page.\n");
        assert_eq!(body["idempotency_key"], "fixture-save");
        assert_eq!(
            body.get("expected_revision").and_then(Value::as_u64),
            revision
        );
        if revision.is_some() {
            assert_eq!(output.status.code(), Some(3));
            assert!(output.stdout.is_empty());
        } else {
            assert!(output.status.success());
        }
    }
}

#[test]
fn build_actions_open_the_exact_signed_in_panel_surface() {
    for (action, path) in [
        ("review", "/runs/build-1/plan"),
        ("autopilot", "/runs/build-1/plan#autopilot"),
        ("start", "/runs/build-1#build-status"),
    ] {
        let (origin, request) = server(
            "200 OK",
            "",
            json!({
                "sources":{"build":{"status":"ok"}}, "data":{"run":{"build":"build-1"}}
            }),
        );
        let output = cli()
            .args(["--json", "build", action, "build-1", "--no-browser"])
            .env("DENGEL_GATEWAY_URL", format!("{origin}/v1"))
            .env("DENGEL_PANEL_URL", format!("{origin}/"))
            .env("DENGEL_GATEWAY_TOKEN", "fixture-workspace")
            .output()
            .unwrap();
        assert!(output.status.success());
        let body: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(body["review_url"], format!("{origin}{path}"));
        assert_eq!(body["status"], "continue_in_panel");
        assert!(request
            .join()
            .unwrap()
            .0
            .starts_with("GET /v1/runs/build-1 "));
    }
}

#[test]
fn repository_create_uses_explicit_storage_acknowledgment() {
    let (origin, request) = server("201 Created", "", json!({"data":{"id":"repo-1"}}));
    let output = cli()
        .args([
            "--json",
            "repo",
            "create",
            "--slug",
            "docs",
            "--key",
            "create-docs",
            "--acknowledge-storage",
        ])
        .env("DENGEL_GATEWAY_URL", format!("{origin}/v1"))
        .env("DENGEL_GATEWAY_TOKEN", "fixture-workspace")
        .output()
        .unwrap();
    assert!(output.status.success());
    let (headers, body) = request.join().unwrap();
    assert!(headers.starts_with("POST /v1/git-projects "));
    assert_eq!(
        body,
        json!({"repository_slug":"docs","profile":"eu","idempotency_key":"create-docs","acknowledge_storage":true})
    );
}

#[test]
fn proposal_verify_and_approve_use_the_selected_proposal_and_existing_panel() {
    for (action, fragment) in [("verify", "checks-heading"), ("approve", "pull-request")] {
        let (origin, request) = server(
            "200 OK",
            "",
            json!({
                "data":{"id":"proposal-1"}, "sources":{"build":{"status":"ok"}}
            }),
        );
        let output = cli()
            .args([
                "--json",
                "proposal",
                action,
                "--project",
                "repo-1",
                "proposal-1",
                "--no-browser",
            ])
            .env("DENGEL_GATEWAY_URL", format!("{origin}/v1"))
            .env("DENGEL_PANEL_URL", format!("{origin}/"))
            .env("DENGEL_GATEWAY_TOKEN", "fixture-workspace")
            .output()
            .unwrap();
        assert!(output.status.success());
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            result["review_url"],
            format!("{origin}/projects/repo-1/changes/proposal-1#{fragment}")
        );
        assert!(request
            .join()
            .unwrap()
            .0
            .starts_with("GET /v1/git-projects/repo-1/proposals/proposal-1 "));
    }
}

#[test]
fn guarded_proposal_refusal_preserves_code_without_echoing_body() {
    let (url, server) = server(
        "409 Conflict",
        "",
        json!({
            "code": "checks_not_approved", "message": "raw-response-should-not-be-printed"
        }),
    );
    let output = cli()
        .args([
            "--json",
            "proposal",
            "create",
            "--project",
            "proj",
            "--candidate-ref",
            "refs/heads/candidate/example",
            "--expected-head",
            HEAD,
            "--idempotency-key",
            "sample-key",
        ])
        .env("DENGEL_GATEWAY_URL", format!("{url}/v1"))
        .env("DENGEL_GATEWAY_TOKEN", "test")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let error = serde_json::from_slice::<Value>(&output.stderr).unwrap();
    assert_eq!(error["code"], "checks_not_approved");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("raw-response"));
    let (request, body) = server.join().unwrap();
    assert!(request.starts_with("POST /v1/git-projects/proj/proposals "));
    assert_eq!(body["expected_head"], HEAD);
}

#[test]
fn missing_linear_grant_explains_the_hosted_preview_conflict() {
    let fixture = Fixture::new();
    let spec = fixture.0.join("spec.json");
    fs::write(
        &spec,
        r#"{"linear":"DEMO-1","repository":"example/demo","build_type":"feature"}"#,
    )
    .unwrap();
    let (url, server) = server(
        "409 Conflict",
        "",
        json!({
            "code": "conflict",
            "message": "Connect your Linear account before importing sources.",
            "detail": "private-fixture-detail"
        }),
    );
    let output = cli()
        .args(["--json", "build", "preview", "--body"])
        .arg(&spec)
        .env("DENGEL_GATEWAY_URL", format!("{url}/v1"))
        .env("DENGEL_GATEWAY_TOKEN", "test")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["code"], "conflict");
    assert_eq!(error["status"], 409);
    assert!(error["message"]
        .as_str()
        .unwrap()
        .contains("read-only Linear grant"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("private-fixture-detail"));
    assert!(server
        .join()
        .unwrap()
        .0
        .starts_with("POST /v1/specs/preview "));
}

#[test]
fn credentials_never_follow_redirects() {
    let destination = TcpListener::bind("127.0.0.1:0").unwrap();
    destination.set_nonblocking(true).unwrap();
    let redirect = format!(
        "Location: http://{}/other\r\n",
        destination.local_addr().unwrap()
    );
    let (url, origin) = server("302 Found", &redirect, Value::Null);
    let output = cli()
        .arg("status")
        .env("DENGEL_GATEWAY_URL", format!("{url}/v1"))
        .env("DENGEL_GATEWAY_TOKEN", "test")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    origin.join().unwrap();
    assert!(destination.accept().is_err());
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static ID: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "dengel-cli-test-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(unix)]
fn browser_outcome(
    args: &[&str],
    route: &str,
    fragment: &str,
    before: Value,
    after: Value,
) -> Value {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let browser = fixture.0.join(if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    });
    let log = fixture.0.join("browser-link");
    fs::write(
        &browser,
        "#!/bin/sh\nprintf '%s\\n' \"$1\" > \"$TEST_BROWSER_LOG\"\n",
    )
    .unwrap();
    fs::set_permissions(browser, fs::Permissions::from_mode(0o700)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let service = thread::spawn(move || {
        [before, after].map(|data| {
            exchange(
                &listener,
                &reply(
                    "200 OK",
                    "",
                    json!({
                        "sources":{"build":{"status":"ok"}}, "data":data
                    }),
                ),
            )
        })
    });
    let output = cli()
        .arg("--json")
        .args(args)
        .env("PATH", &fixture.0)
        .env("TEST_BROWSER_LOG", &log)
        .env("DENGEL_GATEWAY_URL", format!("{url}/v1"))
        .env("DENGEL_PANEL_URL", &url)
        .env("DENGEL_GATEWAY_TOKEN", "delegated-fixture-token")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let browser_link = fs::read_to_string(log).unwrap();
    assert!(browser_link.starts_with(&url));
    assert!(browser_link.trim_end().ends_with(fragment));
    for (head, body) in service.join().unwrap() {
        assert!(head.starts_with(&format!("GET {route} ")));
        assert!(head
            .to_ascii_lowercase()
            .contains("authorization: bearer delegated-fixture-token"));
        assert!(body.is_null());
    }
    serde_json::from_slice(&output.stdout).unwrap()
}

#[cfg(unix)]
#[test]
fn guard_reports_a_new_attempt_when_the_projected_quote_disappears() {
    let before = json!({
        "id":"prop-fixture", "digest":"proposal-digest", "candidate_ref":"refs/heads/candidate/fixture",
        "head":HEAD, "base":BASE, "status":"proposed", "quote":{"digest":"quote-digest"},
        "verification":{"attempt":null}
    });
    let mut after = before.clone();
    after["status"] = json!("ready_for_approval");
    after["quote"] = Value::Null;
    after["verdict"] = json!("verified");
    after["verification"] = json!({"attempt":"verify-fixture","checks":[]});
    let result = browser_outcome(
        &["proposal", "verify", "--project", "repo", "prop-fixture"],
        "/v1/git-projects/repo/proposals/prop-fixture",
        "#checks-heading",
        before,
        after,
    );
    assert_eq!(result["attempt"], "verify-fixture");
    assert_eq!(result["verdict"], "verified");
}

#[cfg(unix)]
#[test]
fn autopilot_reports_a_new_authorization_for_the_active_plan_and_quote() {
    let before = json!({"run":{
        "build":"build-fixture","repository":"dengel-git:fixture/repo","target_branch":"main",
        "active_plan_version":null,
        "active_quote_version":null,
        "plans":[{"version":{"build":"build-fixture","version":1},"digest":"plan-digest"}],
        "quotes":[{"version":{"build":"build-fixture","version":1},"plan":{"build":"build-fixture","version":1},"digest":"quote-digest","status":"draft"}]
    }});
    let mut after = before.clone();
    let actor = json!({"kind":"human","id":"owner"});
    after["run"]["active_plan_version"] = json!({"build":"build-fixture","version":1});
    after["run"]["active_quote_version"] = json!({"build":"build-fixture","version":1});
    after["run"]["quotes"][0]["status"] = json!("approved");
    after["run"]["quotes"][0]["approved_by"] = actor.clone();
    after["run"]["landing_authorization"] = json!({
        "base_commit":BASE, "approval":{"actor":actor,"role":"delivery_approver","object_digest":"authorization-digest"}
    });
    let result = browser_outcome(
        &["build", "autopilot", "build-fixture"],
        "/v1/runs/build-fixture",
        "#autopilot",
        before,
        after,
    );
    assert_eq!(result["data"]["status"], "authorized");
    assert_eq!(result["data"]["quote_digest"], "quote-digest");
}

#[test]
fn browser_login_authenticates_build_preview_create_and_quote() {
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let gateway = format!("{endpoint}/v1");
    let service = thread::spawn(move || {
        let login = reply(
            "200 OK",
            "",
            json!({ "token": "delegated-workspace-token" }),
        );
        let build = reply(
            "200 OK",
            "",
            json!({"api_version": "v1", "data": {"fixture": true}}),
        );
        let (head, approval) = exchange(&listener, &login);
        assert!(head.starts_with("POST /api/panel/cli-login "));
        let mut writes = Vec::new();
        for _ in 0..3 {
            let (head, renewal) = exchange(&listener, &login);
            assert!(head.starts_with("POST /api/panel/cli-login "));
            assert_eq!(renewal, approval);
            writes.push(exchange(&listener, &build));
        }
        writes
    });
    let signed_in = || {
        let mut command = cli();
        command
            .env("DENGEL_GATEWAY_URL", &gateway)
            .env("DENGEL_PANEL_URL", &endpoint)
            .env("XDG_CONFIG_HOME", &fixture.0);
        command
    };
    let output = signed_in()
        .args(["login", "--no-browser"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");

    let spec = json!({
        "linear": "DEMO-1", "repository": "example/demo", "build_type": "feature"
    });
    let spec_path = fixture.0.join("spec.json");
    fs::write(&spec_path, spec.to_string()).unwrap();
    let plan = "[intent]\noutcome = \"Update the README\"\n";
    let plan_path = fixture.0.join("plan.toml");
    fs::write(&plan_path, plan).unwrap();
    for args in [
        vec!["preview", "--body", spec_path.to_str().unwrap()],
        vec!["create", "--body", spec_path.to_str().unwrap()],
        vec!["quote", "bld_demo", "--plan", plan_path.to_str().unwrap()],
    ] {
        let output = signed_in()
            .args(["--json", "build"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let output: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(output["data"]["data"]["fixture"], true);
    }

    let writes = service.join().unwrap();
    for ((head, body), (path, expected)) in writes.into_iter().zip([
        ("/v1/specs/preview", spec.clone()),
        ("/v1/specs", spec),
        ("/v1/specs/bld_demo/plan", json!({"plan_toml": plan})),
    ]) {
        assert!(head.starts_with(&format!("POST {path} ")));
        assert!(head
            .to_ascii_lowercase()
            .contains("authorization: bearer delegated-workspace-token"));
        assert_eq!(body, expected);
    }
}

#[cfg(unix)]
#[test]
fn submit_pushes_large_diff_at_the_exact_commit_using_only_project_token() {
    assert_push_fallback("1048577", "fixture@example.test");
}

#[cfg(unix)]
#[test]
fn submit_pushes_small_diff_with_an_author_email_the_write_api_rejects() {
    assert_push_fallback("3", &format!("{}@example.test", "a".repeat(195)));
}

#[cfg(unix)]
fn assert_push_fallback(size: &str, email: &str) {
    use std::os::unix::fs::PermissionsExt;
    let (url, server) = server("201 Created", "", json!({"proposal":{"id":"prop-1"}}));
    let fixture = Fixture::new();
    let git = fixture.0.join("git");
    fs::write(
        &git,
        r#"#!/bin/sh
shift 6
case "$1" in
  remote) printf '%s/repo.git\n' "$TEST_GIT_URL";;
  rev-parse) printf '%s\n' "$TEST_HEAD";;
  ls-remote) printf '%s\trefs/heads/main\n' "$TEST_BASE";;
  merge-base) printf '%s\n' "$TEST_BASE";;
  diff) printf ':000000 100644 %s %s A\000big.txt\000' "$TEST_BASE" "$TEST_HEAD";;
  cat-file)
    case "$2" in
      -e) exit 0;;
      -s) printf '%s\n' "$TEST_SIZE";;
      blob) printf abc;;
      *) exit 1;;
    esac;;
  show)
    case "$3" in
      --format=%B) printf 'Fixture message\n';;
      --format=%an%x00%ae) printf 'Fixture\000%s\n' "$TEST_EMAIL";;
      *) exit 1;;
    esac;;
  credential) cat >/dev/null; printf 'username=dengel\npassword=sample-submit-token\n';;
  push) printf '%s\n' "$@" > "$TEST_GIT_LOG";;
  *) exit 1;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();
    let output = cli()
        .current_dir(&fixture.0)
        .args([
            "--json",
            "submit",
            "--branch",
            "--project",
            "project-id",
            "--agent",
            "example-agent",
            "--session",
            "session-id",
        ])
        .env(
            "PATH",
            format!("{}:{}", fixture.0.display(), std::env::var("PATH").unwrap()),
        )
        .env("TEST_HEAD", HEAD)
        .env("TEST_BASE", BASE)
        .env("TEST_SIZE", size)
        .env("TEST_EMAIL", email)
        .env("TEST_GIT_URL", &url)
        .env("TEST_GIT_LOG", fixture.0.join("git-log"))
        .env("DENGEL_GATEWAY_TOKEN", "unrelated-workspace-token")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let output: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output["transport"], "push");
    let (request, body) = server.join().unwrap();
    assert!(request.starts_with("POST /repo.git/propose?project=project-id "));
    let request = request.to_ascii_lowercase();
    assert!(request.contains("authorization: bearer sample-submit-token"));
    assert!(!request.contains("unrelated-workspace-token"));
    let candidate = format!("refs/heads/candidate/dengel-{HEAD}");
    assert_eq!(body["candidate_ref"], candidate);
    assert_eq!(body["expected_head"], HEAD);
    assert_eq!(body["agent"], "example-agent");
    assert_eq!(body["session"], "session-id");
    let push = fs::read_to_string(fixture.0.join("git-log")).unwrap();
    assert!(push.contains(&format!("--force-with-lease={candidate}:\n")));
    assert!(push.contains(&format!("{HEAD}:{candidate}\n")));
}

#[cfg(unix)]
#[test]
fn stop_hook_recovers_an_existing_candidate_after_main_moves_without_pushing() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let repo = fixture.0.join("repo");
    let bin = fixture.0.join("bin");
    fs::create_dir(&repo).unwrap();
    fs::create_dir(&bin).unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {:?}", output.stderr);
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "--object-format=sha1"]);
    git(&["config", "user.name", "Test Author"]);
    git(&["config", "user.email", "author@example.test"]);
    fs::write(repo.join("old.txt"), "obsolete").unwrap();
    git(&["add", "old.txt"]);
    git(&["commit", "-m", "Base"]);
    let base = git(&["rev-parse", "HEAD"]);
    git(&["rm", "old.txt"]);
    fs::write(repo.join("binary file"), [0, 255, 10]).unwrap();
    git(&["add", "--chmod=+x", "binary file"]);
    git(&["commit", "-m", "Session changes"]);
    let head = git(&["rev-parse", "HEAD"]);
    let tree = git(&["rev-parse", "HEAD^{tree}"]);
    fs::write(repo.join("binary file"), "uncommitted changes").unwrap();
    let remote = fixture.0.join("remote.git");
    let remote = remote.to_str().unwrap();
    git(&["clone", "-q", "--bare", "--no-local", ".", remote]);
    let base_tree = git(&["rev-parse", &format!("{base}^{{tree}}")]);
    let remote_commit = |tree: &str, message: &str| {
        git(&[
            "--git-dir",
            remote,
            "-c",
            "user.name=Server",
            "-c",
            "user.email=server@example.test",
            "commit-tree",
            tree,
            "-p",
            &base,
            "-m",
            message,
        ])
    };
    let remote_main = remote_commit(&base_tree, "Main advanced");
    let written_commit = remote_commit(&tree, "Server candidate");
    let wrong_tree = remote_commit(&base_tree, "Unrelated candidate");
    for (reference, commit) in [
        ("refs/heads/main", &remote_main),
        ("refs/heads/written", &written_commit),
        ("refs/heads/unrelated", &wrong_tree),
    ] {
        git(&["--git-dir", remote, "update-ref", reference, commit]);
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let candidate = format!("refs/heads/candidate/submit/dengel-{head}");
    let written = reply(
        "200 OK",
        "",
        json!({
            "commit": written_commit, "tree": tree, "parent": base, "ref": candidate
        }),
    );
    let proposed = reply("201 Created", "", json!({"proposal":{"id":"prop-hook"}}));
    let unavailable = reply("503 Service Unavailable", "", Value::Null);
    let server = thread::spawn(move || {
        (
            exchange(&listener, &unavailable),
            exchange(&listener, &written),
            exchange(&listener, &proposed),
            exchange(&listener, &proposed),
        )
    });
    fs::write(
        bin.join("git"),
        r#"#!/bin/sh
case "$7" in
  remote) printf '%s/repo.git\n' "$TEST_GIT_URL";;
  ls-remote)
    printf '%s\trefs/heads/main\n' "$TEST_BASE"
    if [ -n "$TEST_WRITTEN" ]; then printf '%s\t%s\n' "$TEST_WRITTEN" "${13}"; fi;;
  credential) cat >/dev/null; printf 'password=sample-submit-token\n';;
  fetch)
    printf '%s\n' "${13}" >> "$TEST_FETCH_LOG"
    PATH="$TEST_REAL_PATH" exec git fetch --no-tags --no-write-fetch-head --refmap= -- "$TEST_REMOTE" "${13}";;
  push) touch "$TEST_GIT_LOG"; exit 1;;
  *) PATH="$TEST_REAL_PATH" exec git "$@";;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o700)).unwrap();
    let real_path = std::env::var("PATH").unwrap();
    let push_log = fixture.0.join("git-log");
    let fetch_log = fixture.0.join("fetch-log");
    let run_hook = |main: &str, known_candidate: &str| {
        let mut child = cli()
            .current_dir(&repo)
            .args([
                "--json",
                "submit",
                "--branch",
                "--project",
                "project-id",
                "--agent",
                "claude-code",
                "--hook-input",
            ])
            .env("PATH", format!("{}:{real_path}", bin.display()))
            .env("TEST_REAL_PATH", &real_path)
            .env("TEST_BASE", main)
            .env("TEST_GIT_URL", &url)
            .env("TEST_WRITTEN", known_candidate)
            .env("TEST_GIT_LOG", &push_log)
            .env("TEST_FETCH_LOG", &fetch_log)
            .env("TEST_REMOTE", remote)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(br#"{"session_id":"claude-session"}"#)
            .unwrap();
        child.wait_with_output().unwrap()
    };
    let first = run_hook(&remote_main, "");
    assert_eq!(first.status.code(), Some(1));
    let error: Value = serde_json::from_slice(&first.stderr).unwrap();
    assert_eq!(error["code"], "endpoint_failed");
    assert!(!push_log.exists());
    let output = run_hook(&remote_main, "");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!push_log.exists());
    let output: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output["transport"], "write");
    assert_eq!(output["candidate_commit"], written_commit);
    // The current remote main is unavailable. The retry only needs the pinned candidate.
    let resumed = run_hook(BASE, &written_commit);
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let wrong = run_hook(BASE, &wrong_tree);
    assert_eq!(wrong.status.code(), Some(3));
    assert_eq!(
        serde_json::from_slice::<Value>(&wrong.stderr).unwrap()["code"],
        "candidate_changed"
    );
    assert!(!push_log.exists());
    assert_eq!(
        fs::read_to_string(&fetch_log).unwrap(),
        format!("{remote_main}\n{written_commit}\n{wrong_tree}\n")
    );
    assert!(!repo.join(".git/FETCH_HEAD").exists());
    let (
        (first_headers, first_write),
        (write_headers, write),
        (propose_headers, propose),
        (resumed_headers, resumed_body),
    ) = server.join().unwrap();
    assert!(first_headers.starts_with("POST /repo.git/write/submit "));
    assert_eq!(first_write, write);
    assert!(write_headers.starts_with("POST /repo.git/write/submit "));
    assert!(write_headers
        .to_ascii_lowercase()
        .contains("authorization: bearer sample-submit-token"));
    assert_eq!(write["ref"], candidate);
    assert_eq!(write["parent"], base);
    assert_eq!(write["expected_old"], Value::Null);
    assert_eq!(write["message"], "Session changes");
    assert_eq!(
        write["author"],
        json!({"name":"Test Author","email":"author@example.test"})
    );
    assert_eq!(write["idempotency_key"], format!("submit-{head}-{base}"));
    assert_eq!(
        write["edits"],
        json!([
            {"op":"write", "path":"binary file", "content_base64":"AP8K", "executable":true},
            {"op":"delete", "path":"old.txt"}
        ])
    );
    assert!(propose_headers.starts_with("POST /repo.git/propose?project=project-id "));
    assert_eq!(propose["candidate_ref"], candidate);
    assert_eq!(propose["expected_head"], written_commit);
    assert_eq!(propose["agent"], "claude-code");
    assert_eq!(propose["session"], "claude-session");
    assert!(resumed_headers.starts_with("POST /repo.git/propose?project=project-id "));
    assert_eq!(resumed_body, propose);
}
