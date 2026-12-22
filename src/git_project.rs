use crate::{
    http::{Gateway, Problem},
    links, login, spec,
};
use clap::{Subcommand, ValueEnum};
use serde_json::{json, Value};
use std::{
    thread,
    time::{Duration, Instant},
};
use url::Url;

const OUTCOME_WAIT: Duration = Duration::from_secs(240);
const OUTCOME_POLL: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum ObjectFormat {
    Sha1,
    Sha256,
}

impl ObjectFormat {
    fn name(self) -> &'static str {
        match self {
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum Action {
    /// List Dengel-hosted Git repositories in the signed-in workspace.
    List,
    /// Show a repository and its clone URL.
    Show { project: String },
    /// Create a private repository hosted in the EU.
    Create {
        /// Repository handle under the active workspace.
        #[arg(long)]
        slug: String,
        #[arg(long)]
        name: Option<String>,
        /// Native Git object format. Defaults to SHA-1.
        #[arg(long, value_enum)]
        object_format: Option<ObjectFormat>,
        /// Reuse this key when retrying the same creation request.
        #[arg(long)]
        key: String,
        /// Confirm that you understand the workspace's free storage limit.
        #[arg(long, required = true)]
        acknowledge_storage: bool,
    },
    /// Read the project's approved Guard check contract.
    Checks { project: String },
    /// Open the approved-check editor in the signed-in panel.
    ConfigureChecks {
        project: String,
        #[arg(long)]
        no_browser: bool,
    },
}

pub(crate) fn execute(gateway: &Gateway, action: Action) -> Result<(Value, u8, bool), Problem> {
    let value = match action {
        Action::List => gateway.get(&["git-projects"], &[]),
        Action::Show { project } => gateway.get(&["git-projects", &project], &[]),
        Action::Create {
            slug,
            name,
            object_format,
            key,
            acknowledge_storage,
        } => {
            let mut body = json!({
                "repository_slug": slug,
                "profile": "eu",
                "idempotency_key": key,
                "acknowledge_storage": acknowledge_storage,
            });
            if let Some(format) = object_format {
                body["object_format"] = format.name().into();
            }
            if let Some(name) = name {
                body["name"] = name.into();
            }
            gateway.post(&["git-projects"], &body)
        }
        Action::Checks { project } => gateway.get(&["git-projects", &project, "checks"], &[]),
        Action::ConfigureChecks {
            project,
            no_browser,
        } => {
            let record = gateway.get(&["git-projects", &project], &[])?;
            if record["sources"]["build"]["status"] != "ok" || record["data"]["id"] != project {
                return Err(Problem::operation(
                    "repository_unavailable",
                    "Dengel could not confirm this repository",
                ));
            }
            let panel = login::panel(&Gateway::base_from_env()?)?;
            return spec::browser_action(checks_link(&panel, &project), no_browser);
        }
    }?;
    Ok((value, 0, true))
}

pub(crate) fn checks_link(panel: &Url, project: &str) -> Option<Url> {
    let mut url = links::make_link(panel, &["projects", project, "code"])?;
    url.set_fragment(Some("checks-heading"));
    Some(url)
}

pub(crate) fn proposal_link(
    panel: &Url,
    project: &str,
    id: &str,
    section: Option<&str>,
) -> Option<Url> {
    let mut url = links::make_link(panel, &["projects", project, "changes", id])?;
    url.set_fragment(section);
    Some(url)
}

fn proposal(gateway: &Gateway, project: &str, id: &str) -> Result<Value, Problem> {
    let record = gateway.get(&["git-projects", project, "proposals", id], &[])?;
    if record["sources"]["build"]["status"] != "ok" || record["data"]["id"] != id {
        return Err(Problem::operation(
            "proposal_unavailable",
            "Dengel could not confirm this proposal",
        ));
    }
    Ok(record)
}

pub(crate) fn review(
    gateway: &Gateway,
    project: &str,
    id: &str,
    section: &str,
    no_browser: bool,
) -> Result<(Value, u8, bool), Problem> {
    proposal(gateway, project, id)?;
    let panel = login::panel(&Gateway::base_from_env()?)?;
    spec::browser_action(
        proposal_link(&panel, project, id, Some(section)),
        no_browser,
    )
}

/// Open the exact proposal review in the human panel, then read back its
/// persisted outcome using the read-only Gateway route. No decision is sent
/// using the delegated CLI credential.
pub(crate) fn follow_proposal(
    gateway: &Gateway,
    project: &str,
    id: &str,
    section: &str,
    no_browser: bool,
) -> Result<(Value, u8, bool), Problem> {
    if no_browser {
        return review(gateway, project, id, section, true);
    }
    follow_proposal_with(gateway, project, id, section, |url| {
        eprintln!("Review proposal {id} in the panel: {url}");
        let _ = login::open_browser(&url);
    })
}

pub(crate) fn follow_proposal_with(
    gateway: &Gateway,
    project: &str,
    id: &str,
    section: &str,
    present: impl FnOnce(Url),
) -> Result<(Value, u8, bool), Problem> {
    let initial = proposal(gateway, project, id)?["data"].clone();
    let candidate = proposal_identity(&initial)?;
    let checks = section == "checks-heading";
    if let Some(outcome) = proposal_outcome(id, &candidate, &initial, checks, None) {
        return Ok(outcome);
    }
    let panel = login::panel(&Gateway::base_from_env()?)?;
    let url = proposal_link(&panel, project, id, Some(section))
        .ok_or_else(|| Problem::input("invalid panel link"))?;
    present(url);

    let deadline = Instant::now() + OUTCOME_WAIT;
    while Instant::now() < deadline {
        thread::sleep(OUTCOME_POLL);
        let record = match proposal(gateway, project, id) {
            Ok(record) => record,
            Err(error) if transient(&error) => continue,
            Err(error) => return Err(error),
        };
        let data = &record["data"];
        if proposal_identity(data)? != candidate {
            return Err(Problem::refusal(
                "proposal_changed",
                "the proposal candidate or target changed during review",
            ));
        }
        if let Some(outcome) = proposal_outcome(id, &candidate, data, checks, Some(&initial)) {
            return Ok(outcome);
        }
    }
    let mut problem = Problem::refusal(
        "outcome_unconfirmed",
        "no persisted outcome was observed; review the exact proposal in the panel",
    );
    problem.exit = 4;
    Err(problem)
}

#[derive(Debug, PartialEq)]
struct ProposalIdentity(String, String, String, String);

fn proposal_identity(data: &Value) -> Result<ProposalIdentity, Problem> {
    let read = |key: &str| data[key].as_str().map(str::to_owned);
    Ok(ProposalIdentity(
        read("digest").ok_or_else(proposal_unavailable)?,
        read("candidate_ref").ok_or_else(proposal_unavailable)?,
        read("head").ok_or_else(proposal_unavailable)?,
        read("base").ok_or_else(proposal_unavailable)?,
    ))
}

fn proposal_outcome(
    id: &str,
    candidate: &ProposalIdentity,
    data: &Value,
    checks: bool,
    before: Option<&Value>,
) -> Option<(Value, u8, bool)> {
    let status = data["status"].as_str()?;
    let base = json!({
        "schema_version":1, "status":status, "proposal_id":id,
        "candidate_ref":candidate.1, "head":candidate.2, "base":candidate.3
    });
    if data["receipt"]["id"].is_string() && status == "landed" {
        let mut outcome = base;
        outcome["receipt"] = data["receipt"].clone();
        outcome["verdict"] = data["verdict"].clone();
        return Some((outcome, 0, false));
    }
    if matches!(
        status,
        "stale_base" | "candidate_changed" | "rejected" | "superseded"
    ) {
        return Some((base, 3, false));
    }
    if !checks {
        return None;
    }

    let hosted = &data["hosted_checks"];
    let hosted_attempt = &hosted["attempt"];
    if hosted["status"] == "complete"
        && hosted_attempt.is_string()
        && before.is_some_and(|initial| {
            let old = &initial["hosted_checks"];
            old["attempt"] != *hosted_attempt || old["status"] == "running"
        })
    {
        let mut outcome = base;
        outcome["status"] = json!("hosted_checks_complete");
        outcome["attempt"] = hosted_attempt.clone();
        outcome["checks"] = hosted["checks"].clone();
        return Some((outcome, 0, false));
    }

    let attempt = &data["verification"]["attempt"];
    let verdict = data["verdict"].as_str()?;
    let completed = attempt.is_string()
        && status != "verifying"
        && matches!(verdict, "verified" | "failed" | "inconclusive");
    let relevant = before.map_or(verdict == "verified", |initial| {
        attempt != &initial["verification"]["attempt"] || initial["status"] == "verifying"
    });
    if !completed || !relevant {
        return None;
    }
    let mut outcome = base;
    outcome["attempt"] = attempt.clone();
    outcome["verdict"] = json!(verdict);
    outcome["checks"] = data["verification"]["checks"].clone();
    Some((outcome, if verdict == "verified" { 0 } else { 3 }, false))
}

fn proposal_unavailable() -> Problem {
    Problem::operation(
        "proposal_unavailable",
        "Dengel could not confirm the exact proposal",
    )
}

fn transient(error: &Problem) -> bool {
    error.code == "transport_failed"
        || error.status == Some(429)
        || error.status.is_some_and(|s| s >= 500)
}

pub(crate) fn receipt(gateway: &Gateway, project: &str, id: &str) -> Result<Value, Problem> {
    let record = proposal(gateway, project, id)?;
    let receipt = record["data"]["receipt"]["id"].as_str().ok_or_else(|| {
        Problem::refusal(
            "receipt_pending",
            "a signed receipt is available after this proposal merges",
        )
    })?;
    gateway.get(&["receipts", receipt], &[])
}

#[cfg(test)]
mod outcome_tests {
    use super::*;

    #[test]
    fn proposal_identity_pins_candidate_digest_and_target() {
        let data = json!({"digest":"sha256:a","candidate_ref":"refs/heads/candidate/x",
            "head":"abc","base":"def", "quote":null});
        let identity = proposal_identity(&data).unwrap();
        assert_eq!(
            identity,
            ProposalIdentity(
                "sha256:a".into(),
                "refs/heads/candidate/x".into(),
                "abc".into(),
                "def".into()
            )
        );
        let mut changed = data;
        changed["head"] = json!("changed");
        assert_ne!(identity, proposal_identity(&changed).unwrap());
    }

    #[test]
    fn proposal_identity_refuses_incomplete_route_data() {
        assert_eq!(
            proposal_identity(&json!({})).unwrap_err().code,
            "proposal_unavailable"
        );
    }

    #[test]
    fn follows_completed_attempts_without_a_projected_quote() {
        let mut data = json!({
            "digest":"sha256:a", "candidate_ref":"refs/heads/candidate/x",
            "head":"abc", "base":"def", "status":"verifying", "verdict":"verified",
            "quote":null, "verification":{"attempt":"new"}
        });
        let candidate = proposal_identity(&data).unwrap();
        let before = json!({"status":"failed", "verification":{"attempt":"old"}});
        let baseline = Some(&before);
        assert!(proposal_outcome("p", &candidate, &data, true, baseline).is_none());
        data["status"] = json!("ready_for_approval");
        let (result, exit, _) = proposal_outcome("p", &candidate, &data, true, baseline).unwrap();
        assert_eq!(result["attempt"], "new");
        assert_eq!(result["verdict"], "verified");
        assert_eq!(exit, 0);
        data["status"] = json!("landed");
        data["receipt"] = json!({"id":"r"});
        assert_eq!(
            proposal_outcome("p", &candidate, &data, false, None)
                .unwrap()
                .0["receipt"]["id"],
            "r"
        );
    }

    #[test]
    fn follows_the_selected_proposals_hosted_checks_attempt() {
        let candidate = ProposalIdentity("d".into(), "ref".into(), "head".into(), "base".into());
        let current = json!({
            "status":"proposed", "hosted_checks":{"status":"complete","attempt":"run2","checks":[]}
        });
        let before = json!({"hosted_checks":{"status":"running","attempt":"run2"}});
        let (outcome, _, _) =
            proposal_outcome("p", &candidate, &current, true, Some(&before)).unwrap();
        assert_eq!(outcome["status"], "hosted_checks_complete");
        assert_eq!(outcome["attempt"], "run2");
    }
}
