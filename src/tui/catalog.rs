use serde_json::{json, Value};
use std::hash::{DefaultHasher, Hash, Hasher};
use url::Url;

use super::field;
use crate::{
    git_project,
    http::{Gateway, Problem},
    links,
    setup::WorkspacePage,
    submit,
};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum Catalog {
    Repositories,
    Proposals,
    Candidates,
    Checks,
    Receipts,
    Stacks,
    Workspace,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Project {
    pub id: String,
    pub name: String,
}

pub(super) struct Candidate {
    pub reference: String,
    pub head: String,
}

impl Candidate {
    pub fn from_row(row: &Value) -> Option<Self> {
        let reference = row["name"].as_str()?;
        let head = row["commit"].as_str()?;
        let branch = reference.strip_prefix("refs/heads/candidate/")?;
        if branch.is_empty() || branch.chars().any(char::is_control) {
            return None;
        }
        submit::validate_head(head).ok()?;
        Some(Self {
            reference: reference.into(),
            head: head.into(),
        })
    }

    pub fn propose(
        &self,
        gateway: &Gateway,
        project: &Project,
        panel: &Url,
    ) -> Result<Url, Problem> {
        let mut hasher = DefaultHasher::new();
        project.id.hash(&mut hasher);
        self.reference.hash(&mut hasher);
        let result = gateway.post(
            &["git-projects", &project.id, "proposals"],
            &json!({
                "candidate_ref": self.reference,
                "expected_head": self.head,
                "idempotency_key": format!("tui-proposal-{}-{:016x}", self.head, hasher.finish())
            }),
        )?;
        let proposal = &result["data"]["proposal"];
        let id = proposal.as_str().or_else(|| proposal["id"].as_str());
        id.and_then(|id| git_project::proposal_link(panel, &project.id, id, None))
            .ok_or_else(|| {
                Problem::operation(
                    "proposal_unconfirmed",
                    "Dengel did not confirm the proposal. Refresh Proposals before retrying.",
                )
            })
    }
}

impl Catalog {
    pub(super) fn workspace() -> Value {
        workspace_rows()
    }

    pub fn project(row: &Value) -> Option<Project> {
        if row["source"] == "github" || row["repository_state"] == "not_created" {
            return None;
        }
        Some(Project {
            id: row["id"].as_str()?.to_owned(),
            name: field(row, "name", "Repository"),
        })
    }

    pub fn load(self, gateway: &Gateway, project: Option<&Project>) -> Result<Value, Problem> {
        let mut envelope = match self {
            Self::Repositories => return repositories(gateway),
            Self::Receipts => gateway.get(&["receipts"], &[])?,
            Self::Workspace => return Ok(Self::workspace()),
            Self::Stacks | Self::Proposals | Self::Checks | Self::Candidates => {
                let Some(project) = project else {
                    return Ok(json!({"data":{"items":[]},"sources":{"build":{"status":"ok"}}}));
                };
                let resource = match self {
                    Self::Stacks => "stacks",
                    Self::Proposals => "proposals",
                    Self::Checks => "checks",
                    _ => "refs",
                };
                gateway.get(&["git-projects", &project.id, resource], &[])?
            }
        };
        let data = envelope["data"].take();
        envelope["data"] = match self {
            Self::Proposals if data.is_array() => json!({"items": data}),
            Self::Stacks => stacks_rows(&data),
            Self::Checks => approved_checks(data),
            Self::Candidates => {
                let items: Vec<Value> = data["refs"].as_array().into_iter().flatten().filter_map(|row| {
                    let candidate = Candidate::from_row(row)?;
                    Some(json!({"id": candidate.reference, "name": candidate.reference, "commit": candidate.head}))
                }).collect();
                json!({"items":items, "truncated":data["truncated"]})
            }
            Self::Receipts => json!({"items": data["receipts"]}),
            _ => data,
        };
        Ok(envelope)
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Repositories => "Repositories",
            Self::Proposals => "Proposals",
            Self::Candidates => "Candidate branches",
            Self::Checks => "Checks",
            Self::Receipts => "Signed receipts",
            Self::Stacks => "Proposal stacks",
            Self::Workspace => "Workspace setup",
        }
    }

    pub fn empty(self, project: Option<&Project>) -> &'static str {
        match self {
            Self::Proposals | Self::Checks | Self::Stacks if project.is_none() => {
                "Press t and select a Dengel-hosted repository first."
            }
            Self::Workspace => "No workspace destinations are available.",
            Self::Repositories => "No repositories in this workspace.",
            Self::Proposals => "No proposals for this repository.",
            Self::Candidates => {
                "No candidate branches. Push to refs/heads/candidate/<name> to propose a change."
            }
            Self::Stacks => "No proposal stacks for this repository.",
            Self::Checks => "No approved checks for this repository.",
            Self::Receipts => "No signed delivery receipts in this workspace.",
        }
    }

    pub fn label(self, row: &Value) -> [String; 2] {
        match self {
            Self::Repositories => [
                field(row, "name", "Repository"),
                repository_status(row).into(),
            ],
            Self::Proposals => [
                field(row, "candidate_ref", "Proposal")
                    .trim_start_matches("refs/heads/")
                    .to_owned(),
                proposal_status(row).into(),
            ],
            Self::Checks => [field(row, "command", "Check"), requirement(row).into()],
            Self::Candidates => [
                field(row, "name", "Candidate")
                    .trim_start_matches("refs/heads/")
                    .to_owned(),
                format!(
                    "Commit {}",
                    field(row, "commit", "")
                        .chars()
                        .take(12)
                        .collect::<String>()
                ),
            ],
            Self::Receipts => [
                format!(
                    "Merged into {}",
                    field(row, "target_branch", "unknown branch")
                ),
                format!(
                    "{} · {}",
                    landed_at(row),
                    field(row, "canonical_commit", "No commit")
                        .chars()
                        .take(8)
                        .collect::<String>()
                ),
            ],
            Self::Stacks => [
                field(row, "id", "Stack"),
                format!(
                    "{} proposals · v{} · {}",
                    row["proposals"].as_array().map_or(0, Vec::len),
                    row["version"].as_u64().unwrap_or(0),
                    row["trunk_ref"].as_str().unwrap_or("trunk unavailable")
                ),
            ],
            Self::Workspace => [
                field(row, "name", "Workspace setup"),
                "Open in panel".into(),
            ],
        }
    }

    pub fn preview(self, row: &Value, data: &Value) -> String {
        let [title, status] = self.label(row);
        let detail = match self {
            Self::Repositories if row["source"] == "github" => format!(
                "Default branch: {}\n\nProposals and checks are available for Dengel-hosted repositories.",
                field(row, "default_branch", "Not recorded")
            ),
            Self::Repositories => {
                let mut text = field(row, "clone_url", "Clone URL unavailable");
                if Self::project(row).is_some() {
                    text.push_str("\n\np Proposals   c Checks");
                }
                text
            }
            Self::Proposals => {
                let mut lines = Vec::new();
                if let Some(intent) = row["intent"]["text"].as_str() {
                    lines.push(super::clean(intent).chars().take(220).collect());
                }
                if let Some(files) = row["changed_files"].as_array() {
                    lines.push(format!("Files changed: {}", files.len()));
                }
                if let Some(checks) = row["verification"]["checks"].as_array().filter(|checks| !checks.is_empty()) {
                    lines.push("Check results".to_owned());
                    for check in checks.iter().take(5) {
                        lines.push(format!(
                            "{}  {}",
                            check_status(check),
                            field(check, "command", "Check")
                        ));
                    }
                    if checks.len() > 5 {
                        lines.push(format!("{} more checks in the panel", checks.len() - 5));
                    }
                }
                if let Some(receipt) = row["receipt"]["id"].as_str() {
                    lines.push(format!("Signed receipt · {}", super::clean(receipt)));
                }
                lines.join("\n")
            }
            Self::Candidates => "a Propose this exact commit for review".to_owned(),
            Self::Checks => {
                let mut lines = Vec::new();
                if let Some(version) = data["version"].as_u64() {
                    lines.push(format!("Approved check set v{version}"));
                }
                if let Some(seconds) = row["expected_seconds"].as_u64() {
                    lines.push(format!("Expected runtime: {seconds}s"));
                }
                lines.push("p Proposals for check results".into());
                lines.join("\n")
            }
            Self::Receipts => format!(
                "Commit: {}\nReceipt: {}\nSigning key: {}",
                field(row, "canonical_commit", "Not recorded"),
                field(row, "id", "Not recorded"),
                row["signature"]["key_id"].as_str().map_or_else(
                    || "Not recorded".to_owned(),
                    super::clean
                )
            ),
            Self::Stacks => format!(
                "Stack: {}\nTrunk: {}\nVersion: {}\nProposals: {}\nConflicts: {}",
                field(row, "id", "Not recorded"),
                field(row, "trunk_ref", "Not recorded"),
                row["version"].as_u64().unwrap_or(0),
                row["proposals"].as_array().map_or(0, Vec::len),
                row["conflicts"].as_array().map_or(0, Vec::len)
            ),
            Self::Workspace => "Workspace administration opens in the signed-in panel.".into(),
        };
        format!("{title}\n{status}\n\n{detail}")
    }

    pub fn new_repository(panel: &Url) -> Option<Url> {
        let mut url = links::make_link(panel, &["intent"])?;
        url.query_pairs_mut().append_pair("start", "git");
        Some(url)
    }

    pub fn link(self, panel: &Url, project: Option<&Project>, row: &Value) -> Option<Url> {
        match self {
            Self::Repositories if row.is_null() || row["source"] == "github" => {
                links::make_link(panel, &["repositories"])
            }
            Self::Repositories => {
                links::make_link(panel, &["projects", row["id"].as_str()?, "code"])
            }
            Self::Proposals => {
                let id = &project?.id;
                match row["id"].as_str() {
                    Some(proposal) => git_project::proposal_link(
                        panel,
                        id,
                        proposal,
                        row["receipt"]["id"].is_string().then_some("receipt"),
                    ),
                    None => links::make_link(panel, &["projects", id, "changes"]),
                }
            }
            Self::Checks => git_project::checks_link(panel, &project?.id),
            Self::Candidates => {
                let mut url = links::make_link(panel, &["projects", &project?.id, "code"])?;
                url.set_fragment(Some("candidates-heading"));
                Some(url)
            }
            Self::Receipts => {
                if let Some(build) = row["build_id"].as_str().or_else(|| row["build"].as_str()) {
                    return links::make_link(panel, &["runs", build, "delivery"]);
                }
                links::make_link(panel, &["receipts"])
            }
            Self::Stacks => links::make_link(
                panel,
                &["projects", &project?.id, "stacks", row["id"].as_str()?],
            ),
            Self::Workspace => workspace_page(row["id"].as_str()?)?.url(panel),
        }
    }
}

fn workspace_rows() -> Value {
    let items: Vec<Value> = WorkspacePage::ALL
        .into_iter()
        .map(|page| json!({"id": workspace_id(page), "name": page.title()}))
        .collect();
    json!({"data":{"items":items},"sources":{"build":{"status":"ok"}}})
}

fn stacks_rows(data: &Value) -> Value {
    let items: Vec<Value> = data["stacks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["id"].as_str().is_some())
        .cloned()
        .collect();
    json!({"items":items})
}

fn workspace_id(page: WorkspacePage) -> &'static str {
    match page {
        WorkspacePage::Members => "members",
        WorkspacePage::Github => "github",
        WorkspacePage::Linear => "linear",
        WorkspacePage::Billing => "billing",
        WorkspacePage::SpendingLimits => "spending-limits",
        WorkspacePage::Settings => "settings",
    }
}

fn workspace_page(id: &str) -> Option<WorkspacePage> {
    WorkspacePage::ALL
        .into_iter()
        .find(|page| workspace_id(*page) == id)
}

fn repositories(gateway: &Gateway) -> Result<Value, Problem> {
    let (hosted, connected) = std::thread::scope(|scope| {
        let hosted = scope.spawn(|| gateway.get(&["git-projects"], &[]));
        let connected = gateway.get(&["repositories"], &[]);
        (hosted.join().expect("repository request worker"), connected)
    });
    repository_rows(hosted, connected)
}

fn repository_rows(
    hosted: Result<Value, Problem>,
    connected: Result<Value, Problem>,
) -> Result<Value, Problem> {
    let mut rows = Vec::new();
    let mut sources = 0;
    let mut failure = None;
    for (result, pointer) in [(hosted, "/data/items"), (connected, "/data")] {
        let value = match result {
            Err(error) if error.status == Some(401) => return Err(error),
            Err(error) => {
                failure = Some(error);
                continue;
            }
            Ok(value) => value,
        };
        let Some(items) = value.pointer(pointer).and_then(Value::as_array) else {
            continue;
        };
        if value["sources"]["build"]["status"] != "ok" {
            continue;
        }
        if pointer == "/data" {
            rows.extend(items.iter().filter_map(|row| {
                let name = row["id"].as_str().filter(|_| row["source"] == "github")?;
                Some(json!({
                    "id": format!("github:{name}"),
                    "name": name,
                    "source": "github",
                    "default_branch": row["default_branch"]
                }))
            }));
        } else {
            rows.extend(items.iter().cloned());
        }
        sources += 1;
    }
    if sources == 0 {
        return Err(failure.unwrap_or_else(|| {
            Problem::operation("repositories_unavailable", "could not read repositories")
        }));
    }
    let status = if sources == 2 { "ok" } else { "partial" };
    Ok(json!({"sources":{"build":{"status":status}}, "data":{"items":rows}}))
}

fn approved_checks(mut contract: Value) -> Value {
    let mut checks = contract["checks"]
        .take()
        .as_array()
        .cloned()
        .unwrap_or_default();
    if let Some(external) = contract["required_external"].as_array() {
        checks.extend(external.iter().filter_map(Value::as_str).map(|name| {
            json!({"id":format!("external:{name}"), "command":name, "required":true, "external":true})
        }));
    }
    json!({"items":checks, "version":contract["version"]})
}

fn repository_status(row: &Value) -> &'static str {
    if row["source"] == "github" {
        return "Connected GitHub repository";
    }
    match row["repository_state"].as_str() {
        Some("not_created") => "Dengel Git · Setup pending",
        Some("initialized") => "Dengel Git · Initialized",
        Some("has_code") => "Dengel Git · Has code",
        _ => "Dengel Git",
    }
}

fn proposal_status(row: &Value) -> &'static str {
    match row["status"].as_str() {
        Some("proposed") => "Waiting for checks",
        Some("verifying") => "Checks running",
        Some("verified") => "Checks passed",
        Some("failed") => "A check failed",
        Some("inconclusive") => "Checks inconclusive",
        Some("ready_for_approval") => "Ready to approve",
        Some("stale_base") => "Main has moved",
        Some("candidate_changed") => "Branch changed",
        Some("needs_evidence") => "Needs passing checks",
        Some("landed") => "Merged",
        Some("superseded") => "Replaced",
        Some("rejected") => "Rejected",
        _ => "Status unavailable",
    }
}

fn check_status(row: &Value) -> &'static str {
    match row["status"].as_str() {
        Some("pass" | "passed") => "Passed",
        Some("fail" | "failed") => "Failed",
        Some("running") => "Running",
        Some("pending") => "Pending",
        Some("not_run") => "Skipped",
        Some("inconclusive") => "Inconclusive",
        _ => "No result recorded",
    }
}

fn requirement(row: &Value) -> &'static str {
    if row["external"] == true {
        return "Required external check";
    }
    match row["required"].as_bool() {
        Some(true) => "Required",
        Some(false) => "Optional",
        None => "Requirement unavailable",
    }
}

fn landed_at(row: &Value) -> String {
    match row["landed_at"]
        .as_str()
        .and_then(|value| value.split_once('T'))
    {
        Some((date, time)) if time.ends_with('Z') => format!(
            "{} {} UTC",
            super::clean(date),
            super::clean(time.split(['.', 'Z']).next().unwrap_or(time))
        ),
        _ => field(row, "landed_at", "Date unavailable"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pushed_candidate_refs_with_full_commit_ids_can_be_proposed() {
        let head = "ab".repeat(20);
        let row = json!({"name":"refs/heads/candidate/change", "commit":head});
        let candidate = Candidate::from_row(&row).unwrap();
        assert_eq!(candidate.reference, "refs/heads/candidate/change");
        assert_eq!(candidate.head, head);
        assert!(Candidate::from_row(&json!({"name":"refs/heads/main", "commit":head})).is_none());
        assert!(Candidate::from_row(
            &json!({"name":"refs/heads/candidate/change", "commit":"abcd"})
        )
        .is_none());
    }

    #[test]
    fn stacks_keep_stable_ids_and_link_to_the_exact_panel_stack() {
        let data = json!({"stacks":[
            {"id":"release-set","version":3,"trunk_ref":"refs/heads/main","proposals":[{},{}]},
            {"version":4}
        ]});
        let rows = stacks_rows(&data);
        assert_eq!(rows["items"].as_array().unwrap().len(), 1);
        let row = &rows["items"][0];
        assert_eq!(row["id"], "release-set");
        assert!(Catalog::label(Catalog::Stacks, row)[1].contains("2 proposals"));
        let panel = Url::parse("https://panel.dengel.dev").unwrap();
        let project = Project {
            id: "repo-1".into(),
            name: "Repo".into(),
        };
        let url = Catalog::Stacks.link(&panel, Some(&project), row).unwrap();
        assert_eq!(url.path(), "/projects/repo-1/stacks/release-set");
    }

    #[test]
    fn workspace_catalogue_is_static_and_links_to_setup_destinations() {
        let catalogue = workspace_rows();
        let rows = catalogue["data"]["items"].as_array().unwrap();
        assert_eq!(rows.len(), WorkspacePage::ALL.len());
        let panel = Url::parse("https://panel.dengel.dev").unwrap();
        let links: Vec<_> = rows
            .iter()
            .map(|row| Catalog::Workspace.link(&panel, None, row).unwrap())
            .collect();
        assert!(links.iter().any(|url| url.path() == "/members"));
        assert!(links
            .iter()
            .any(|url| url.path() == "/repositories" && url.fragment() == Some("connect-github")));
        assert!(links
            .iter()
            .any(|url| url.path() == "/settings" && url.fragment() == Some("linear-title")));
    }

    #[test]
    fn repository_catalogue_preserves_available_rows_and_reports_missing_source() {
        let hosted = json!({"sources":{"build":{"status":"ok"}}, "data":{"items":[
            {"id":"p1","name":"Hosted","repository_state":"has_code"}
        ]}});
        let connected = json!({"sources":{"build":{"status":"ok"}}, "data":[
            {"id":"team/repo","source":"github","default_branch":"trunk"}
        ]});
        let result = repository_rows(Ok(hosted.clone()), Ok(connected)).unwrap();
        let rows = result["data"]["items"].as_array().unwrap();
        assert_eq!(rows[1]["id"], "github:team/repo");
        assert_eq!(rows[1]["default_branch"], "trunk");
        assert_eq!(Catalog::project(&rows[0]).unwrap().id, "p1");
        assert!(Catalog::project(&rows[1]).is_none());

        let partial = repository_rows(
            Ok(hosted),
            Ok(json!({
                "sources":{"build":{"status":"unavailable"}}, "data":null
            })),
        )
        .unwrap();
        assert_eq!(partial["sources"]["build"]["status"], "partial");
        assert_eq!(partial["data"]["items"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn checks_link_to_repository_and_proposal_links_preserve_identity() {
        let panel = Url::parse("https://panel.dengel.dev").unwrap();
        let project = Project {
            id: "repo one".into(),
            name: "My repository".into(),
        };
        let proposal = json!({"id":"change/a"});
        assert_eq!(
            Catalog::Proposals
                .link(&panel, Some(&project), &proposal)
                .unwrap()
                .path(),
            "/projects/repo%20one/changes/change%2Fa"
        );
        let checks = Catalog::Checks
            .link(&panel, Some(&project), &Value::Null)
            .unwrap();
        assert_eq!(checks.path(), "/projects/repo%20one/code");
        assert_eq!(checks.fragment(), Some("checks-heading"));
        let data = approved_checks(json!({"version":2,"required_external":["ci/build"]}));
        assert_eq!(data["version"], 2);
        assert_eq!(requirement(&data["items"][0]), "Required external check");
    }
}
