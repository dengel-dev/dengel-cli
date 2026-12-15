use crate::{
    http::{self, Gateway, Problem},
    links, login,
};
use ratatui::crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    terminal,
};
use serde_json::{json, Value};
use std::{
    fs,
    io::{self, IsTerminal, Write},
    path::Path,
    thread,
    time::{Duration, Instant},
};
use ureq::Agent;
use url::Url;

const OUTCOME_WAIT: Duration = Duration::from_secs(240);
const OUTCOME_POLL: Duration = Duration::from_secs(4);

/// Opens Autopilot in the signed-in browser and reads its persisted
/// authorization from the exact run. The CLI credential is used for GET only.
pub(crate) fn follow_autopilot_with(
    gateway: &Gateway,
    id: &str,
    present: impl FnOnce(Url),
) -> Result<(Value, u8, bool), Problem> {
    let before = read_run(gateway, id)?;
    let identity = AutopilotIdentity::from_run(&before)?;
    let prior_authorization_digest = before["landing_authorization"]["approval"]["object_digest"]
        .as_str()
        .map(str::to_owned);
    let panel = login::panel(&Gateway::base_from_env()?)?;
    let url =
        links::review_autopilot(&panel, id).ok_or_else(|| Problem::input("invalid panel link"))?;
    present(url);

    let deadline = Instant::now() + OUTCOME_WAIT;
    while Instant::now() < deadline {
        thread::sleep(OUTCOME_POLL);
        let run = match read_run(gateway, id) {
            Ok(run) => run,
            Err(error) if transient(&error) => continue,
            Err(error) => return Err(error),
        };
        if AutopilotIdentity::from_run(&run)? != identity {
            return Err(Problem::refusal(
                "autopilot_review_changed",
                "the reviewed plan, quote, repository, or target changed",
            ));
        }
        if let Some(authorization) =
            authorized_after_review(&run, &identity, prior_authorization_digest.as_deref())
        {
            return Ok((authorization, 0, true));
        }
        let quote = exact_quote(&run, &identity).ok_or_else(invalid_run)?;
        if matches!(
            quote["status"].as_str(),
            Some("expired" | "invalidated" | "superseded")
        ) {
            return Ok((
                json!({
                    "schema_version": 1, "status": quote["status"],
                    "build_id": id, "quote_version": identity.quote_version,
                    "quote_digest": identity.quote_digest
                }),
                3,
                true,
            ));
        }
        if run["canceled"] == true || run["deleted"].is_object() {
            return Ok((
                json!({"schema_version":1,"status":"refused_or_cancelled","build_id":id}),
                3,
                true,
            ));
        }
    }
    if let Some(digest) = prior_authorization_digest {
        return Ok((
            json!({
                "schema_version": 1, "status": "authorization_not_updated",
                "build_id": id, "historical_authorization_digest": digest,
                "quote_version": identity.quote_version, "quote_digest": identity.quote_digest
            }),
            4,
            true,
        ));
    }
    let mut problem = Problem::refusal(
        "autopilot_outcome_unconfirmed",
        "no exact Autopilot authorization was observed; check the build in the panel",
    );
    problem.exit = 4;
    Err(problem)
}

#[derive(Debug, PartialEq)]
struct AutopilotIdentity {
    plan_version: Value,
    plan_digest: String,
    quote_version: Value,
    quote_digest: String,
    repository: Value,
    target_branch: String,
}

impl AutopilotIdentity {
    fn from_run(run: &Value) -> Result<Self, Problem> {
        if run["build"].as_str().is_none() || run["repository"].is_null() {
            return Err(invalid_run());
        }
        // Panel review addresses the current draft pair. Active versions
        // are set by approval, so they may be absent when review opens.
        let plan = run["plans"]
            .as_array()
            .and_then(|plans| plans.last())
            .ok_or_else(invalid_run)?;
        let quote = run["quotes"]
            .as_array()
            .and_then(|quotes| quotes.last())
            .ok_or_else(invalid_run)?;
        let plan_version = &plan["version"];
        let quote_version = &quote["version"];
        if plan_version["build"] != run["build"]
            || quote_version["build"] != run["build"]
            || quote["plan"] != *plan_version
        {
            return Err(invalid_run());
        }
        Ok(Self {
            plan_version: plan_version.clone(),
            plan_digest: plan["digest"].as_str().ok_or_else(invalid_run)?.to_owned(),
            quote_version: quote_version.clone(),
            quote_digest: quote["digest"].as_str().ok_or_else(invalid_run)?.to_owned(),
            repository: run["repository"].clone(),
            target_branch: run["target_branch"]
                .as_str()
                .ok_or_else(invalid_run)?
                .to_owned(),
        })
    }
}

fn exact_quote<'a>(run: &'a Value, identity: &AutopilotIdentity) -> Option<&'a Value> {
    run["quotes"].as_array()?.iter().find(|quote| {
        quote["version"] == identity.quote_version && quote["digest"] == identity.quote_digest
    })
}

fn authorized_outcome(run: &Value, identity: &AutopilotIdentity) -> Option<Value> {
    let authorization = run["landing_authorization"].as_object()?;
    let approval = authorization.get("approval")?;
    let quote = exact_quote(run, identity)?;
    let actor = approval["actor"]["id"].as_str()?;
    let auth_digest = approval["object_digest"].as_str()?;
    let base = authorization.get("base_commit")?.as_str()?;
    if approval["role"] != "delivery_approver"
        || approval["actor"]["kind"] != "human"
        || quote["status"] != "approved"
        || quote["approved_by"] != approval["actor"]
        || run["active_plan_version"] != identity.plan_version
        || run["active_quote_version"] != identity.quote_version
        || run["target_branch"] != identity.target_branch
    {
        return None;
    }
    Some(json!({
        "schema_version": 1, "status": "authorized",
        "build_id": run["build"], "repository": identity.repository,
        "target_branch": identity.target_branch, "base_commit": base,
        "plan_version": identity.plan_version, "plan_digest": identity.plan_digest,
        "quote_version": identity.quote_version, "quote_digest": identity.quote_digest,
        "authorization_digest": auth_digest, "approved_by": actor,
        "approved_at": approval["at"], "standing_policy": authorization.get("standing_policy")
    }))
}

fn authorized_after_review(
    run: &Value,
    identity: &AutopilotIdentity,
    prior_digest: Option<&str>,
) -> Option<Value> {
    let current_digest = run["landing_authorization"]["approval"]["object_digest"].as_str()?;
    if Some(current_digest) == prior_digest {
        return None;
    }
    authorized_outcome(run, identity)
}

fn read_run(gateway: &Gateway, id: &str) -> Result<Value, Problem> {
    let record = gateway.get(&["runs", id], &[])?;
    let run = &record["data"]["run"];
    if record["sources"]["build"]["status"] != "ok" || run["build"] != id {
        return Err(invalid_run());
    }
    Ok(run.clone())
}

fn invalid_run() -> Problem {
    Problem::operation(
        "invalid_run",
        "Dengel could not confirm the exact build review",
    )
}

fn transient(error: &Problem) -> bool {
    error.code == "transport_failed"
        || error.status == Some(429)
        || error.status.is_some_and(|status| status >= 500)
}

struct PanelSession<'a> {
    agent: &'a Agent,
    panel: &'a Url,
    cookie: String,
}

impl Drop for PanelSession<'_> {
    fn drop(&mut self) {
        // Best effort if the connection was lost. The cookie is kept in memory.
        let _ = self.post("api/auth/sign-out", &json!({}));
    }
}

impl PanelSession<'_> {
    fn post(&self, path: &str, body: &Value) -> Result<Value, Problem> {
        let url = self.panel.join(path).expect("fixed panel route");
        http::response(
            self.agent
                .post(url.as_str())
                .header("Origin", &self.panel.origin().ascii_serialization())
                .header("Cookie", &self.cookie)
                .send_json(body),
        )
    }

    fn build(&self, id: &str, body: &Value) -> Result<Value, Problem> {
        if id.is_empty()
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        {
            return Err(Problem::input("invalid Build or idea identifier"));
        }
        self.post(&format!("api/panel/terminal-build/{id}"), body)
    }
}

fn terminal_error(_: io::Error) -> Problem {
    Problem::operation("terminal_failed", "could not read from the terminal")
}

fn prompt(message: &str) -> Result<String, Problem> {
    eprint!("{message}");
    io::stderr().flush().map_err(terminal_error)?;
    let mut line = String::new();
    io::stdin().read_line(&mut line).map_err(terminal_error)?;
    Ok(line.trim().to_owned())
}

fn secret(prompt: &str) -> Result<String, Problem> {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = terminal::disable_raw_mode();
            eprintln!();
        }
    }

    eprint!("{prompt}");
    io::stderr().flush().map_err(terminal_error)?;
    terminal::enable_raw_mode().map_err(terminal_error)?;
    let _restore = Restore;
    let mut value = String::new();
    loop {
        let Event::Key(key) = event::read().map_err(terminal_error)? else {
            continue;
        };
        if !matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) {
            continue;
        }
        match key.code {
            KeyCode::Esc | KeyCode::Char('c' | 'd')
                if key.code == KeyCode::Esc || key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                return Err(Problem::refusal("cancelled", "sign-in cancelled"));
            }
            KeyCode::Enter => return Ok(value),
            KeyCode::Backspace => {
                value.pop();
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                value.push(c)
            }
            _ => {}
        }
    }
}

fn credits(cents: u64) -> String {
    format!("{}.{} credits", cents / 10, cents % 10)
}

pub fn approve(
    id: &str,
    workspace: Option<&str>,
    plan: Option<&Path>,
    email_code: bool,
) -> Result<Value, Problem> {
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Err(Problem::input(
            "Build approval requires an interactive terminal",
        ));
    }
    let panel = login::panel(&Gateway::base_from_env()?)?;
    let prepared = plan
        .map(|path| {
            let metadata =
                fs::metadata(path).map_err(|_| Problem::input("could not read the plan file"))?;
            if !metadata.is_file() || metadata.len() > 128 * 1024 {
                return Err(Problem::input(
                    "use a TOML plan file no larger than 128 KiB",
                ));
            }
            fs::read_to_string(path)
                .map_err(|_| Problem::input("could not read the TOML plan file"))
        })
        .transpose()?;
    let agent = http::agent();
    let email = prompt("Dengel email: ")?;
    let post = |path, body| {
        let url = panel.join(path).expect("fixed auth route");
        agent
            .post(url.as_str())
            .header("Origin", &panel.origin().ascii_serialization())
            .send_json(body)
    };
    let response = if email_code {
        http::response(post(
            "api/auth/email-otp/send-verification-otp",
            json!({ "email": email, "type": "sign-in" }),
        ))?;
        let otp = secret("Code from your Dengel email (valid for 5 minutes): ")?;
        post(
            "api/auth/sign-in/email-otp",
            json!({ "email": email, "otp": otp.trim() }),
        )
    } else {
        let password = secret("Dengel password (or rerun with --email-code): ")?;
        post(
            "api/auth/sign-in/email",
            json!({ "email": email, "password": password, "rememberMe": false }),
        )
    };
    let cookie = response.as_ref().ok().and_then(|response| {
        response
            .headers()
            .get_all("set-cookie")
            .iter()
            .find_map(|header| {
                let cookie = header.to_str().ok()?.split(';').next()?;
                let (name, value) = cookie.split_once('=')?;
                (matches!(
                    name,
                    "better-auth.session_token" | "__Secure-better-auth.session_token"
                ) && !value.is_empty())
                .then(|| cookie.to_owned())
            })
    });
    http::response(response)?;
    let session = PanelSession {
        agent: &agent,
        panel: &panel,
        cookie: cookie.ok_or_else(|| {
            Problem::refusal(
                "session_unavailable",
                "sign-in did not return a panel session",
            )
        })?,
    };
    if let Some(workspace) = workspace {
        session.post(
            "api/auth/organization/set-active",
            &json!({ "organizationSlug": workspace }),
        )?;
    }
    let build = match prepared {
        Some(plan_toml) => {
            session.build(id, &json!({ "action": "prepare", "plan_toml": plan_toml }))?
        }
        None => json!({ "build": id }),
    };
    let build = build["build"].as_str().ok_or_else(|| {
        Problem::operation("invalid_response", "the panel did not return a Build ID")
    })?;
    let mut evidence = session.build(build, &json!({ "action": "review" }))?;
    let cap = evidence["quote"]["hard_caps"]["money_eur_cents"].as_u64();
    let likely = evidence["quote"]["p50"]["money_eur_cents"].as_u64();
    let high = evidence["quote"]["p90"]["money_eur_cents"].as_u64();
    let (Some(cap), Some(likely), Some(high)) = (cap, likely, high) else {
        return Err(Problem::operation(
            "invalid_response",
            "the quote amounts could not be checked",
        ));
    };
    let review_token = evidence
        .as_object_mut()
        .and_then(|obj| obj.remove("review_token"))
        .ok_or_else(|| Problem::operation("invalid_response", "the exact review is unavailable"))?;
    let document = serde_json::to_string_pretty(&evidence).expect("JSON evidence");
    // Escape controls even in Unicode text supplied by a plan.
    let printable: String = document
        .chars()
        .flat_map(|c| {
            if c == '\n' || c.is_ascii_graphic() || c == ' ' {
                vec![c]
            } else {
                c.escape_unicode().collect()
            }
        })
        .collect();
    eprintln!("{printable}");
    eprintln!(
        "Estimated cost {}. Higher estimate {}. Hard spending cap {}.",
        credits(likely),
        credits(high),
        credits(cap)
    );
    if high > cap {
        eprintln!("Paid work stops at the hard cap. Finishing may require another decision.");
    }
    eprintln!("This approves the plan and quote, and authorizes automatic merge into main after independent verification if eligible.");
    let expected = format!("approve {build}");
    if prompt(&format!("Type \"{expected}\" to approve: "))? != expected {
        return Err(Problem::refusal("cancelled", "approval cancelled"));
    }
    session.build(
        build,
        &json!({
            "action": "approve",
            "plan_subject": evidence["plan_subject"],
            "quote_subject": evidence["quote_subject"],
            "review_token": review_token
        }),
    )
}

#[cfg(test)]
mod outcome_tests {
    use super::*;

    fn run() -> Value {
        json!({"build":"build-a",
            "active_plan_version":{"build":"build-a","version":2},
            "active_quote_version":{"build":"build-a","version":3},
            "repository":"tenant/repo", "target_branch":"main",
            "plans":[{"version":{"build":"build-a","version":2},"digest":"plan-digest"}],
            "quotes":[{"version":{"build":"build-a","version":3},"plan":{"build":"build-a","version":2},"digest":"quote-digest","status":"approved",
                "approved_by":{"id":"owner-a","kind":"human"}}]})
    }

    #[test]
    fn autopilot_outcome_requires_exact_active_quote_and_authorization() {
        let mut value = run();
        let identity = AutopilotIdentity::from_run(&value).unwrap();
        assert!(authorized_outcome(&value, &identity).is_none());
        value["landing_authorization"] = json!({
            "base_commit":"base-sha",
            "approval":{"role":"delivery_approver","actor":{"id":"owner-a","kind":"human"},
                "object_digest":"authorization-digest","at":"2026-11-15T00:00:00Z"},
            "standing_policy":null
        });
        let result = authorized_outcome(&value, &identity).unwrap();
        assert_eq!(result["status"], "authorized");
        assert_eq!(result["quote_digest"], "quote-digest");
        assert_eq!(result["base_commit"], "base-sha");
        assert!(authorized_after_review(&value, &identity, Some("authorization-digest")).is_none());
        assert!(authorized_after_review(&value, &identity, Some("older-digest")).is_some());

        value["quotes"][0]["digest"] = json!("new-quote");
        assert!(authorized_outcome(&value, &identity).is_none());
    }

    #[test]
    fn autopilot_identity_follows_draft_versions_into_approval() {
        let mut value = run();
        let approved = AutopilotIdentity::from_run(&value).unwrap();
        value["active_plan_version"] = Value::Null;
        value["active_quote_version"] = Value::Null;
        value["quotes"][0]["status"] = json!("draft");
        assert_eq!(AutopilotIdentity::from_run(&value).unwrap(), approved);
        value["quotes"][0]["plan"]["version"] = json!(1);
        assert_eq!(
            AutopilotIdentity::from_run(&value).unwrap_err().code,
            "invalid_run"
        );
    }
}
