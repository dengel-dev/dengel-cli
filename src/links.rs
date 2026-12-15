use serde_json::Value;
use url::Url;

/// Return the panel page for an inbox item when the gateway supplied enough
/// identity to address that item. All API values are path segments, never URLs.
pub(super) fn inbox(panel: &Url, row: &Value) -> Option<Url> {
    let kind = row.get("kind")?.as_str()?;
    let id = row.get("id").and_then(Value::as_str);
    let build_id = row.get("build_id").and_then(Value::as_str);
    let proposal_id = row.get("proposal_id").and_then(Value::as_str);

    let segments: Vec<&str> = match kind {
        "needs_you" => vec!["runs", build_id?, "needs-you", id?],
        "delivery" => vec!["runs", build_id?, "delivery"],
        "proposal" => {
            let project = row
                .pointer("/detail/project/id")
                .or_else(|| row.pointer("/detail/project/project_id"))
                .and_then(Value::as_str)?;
            vec!["projects", project, "changes", proposal_id?]
        }
        _ => return None,
    };
    make_link(panel, &segments)
}

/// Return the run overview. It is the panel's canonical detail page for a
/// build and exposes links to the plan, delivery, and decisions as applicable.
fn build(panel: &Url, id: &str) -> Option<Url> {
    make_link(panel, &["runs", id])
}

pub(super) fn spec(panel: &Url, id: &str) -> Option<Url> {
    let mut url = make_link(panel, &["intent", id])?;
    url.set_fragment(Some("intent-editor"));
    Some(url)
}

pub(super) fn review_build(panel: &Url, id: &str) -> Option<Url> {
    make_link(panel, &["runs", id, "plan"])
}

pub(super) fn review_autopilot(panel: &Url, id: &str) -> Option<Url> {
    let mut url = review_build(panel, id)?;
    url.set_fragment(Some("autopilot"));
    Some(url)
}

pub(super) fn start_build(panel: &Url, id: &str) -> Option<Url> {
    let mut url = build(panel, id)?;
    url.set_fragment(Some("build-status"));
    Some(url)
}

/// Follow the specific review when the run summary names the pending action.
pub(super) fn run_action(panel: &Url, id: &str, row: &Value) -> Option<Url> {
    let action = row["current_human_action"].as_str().unwrap_or("");
    if action.starts_with("Approve Build Quote v") || action.starts_with("Approve plan v") {
        review_build(panel, id)
    } else if action == "Approve delivery" || row["receipt"].is_object() {
        make_link(panel, &["runs", id, "delivery"])
    } else {
        build(panel, id)
    }
}

pub(super) fn run_action_label(row: &Value) -> &'static str {
    let action = row["current_human_action"].as_str().unwrap_or("");
    if action.starts_with("Approve Build Quote v") {
        "Review quote"
    } else if action.starts_with("Approve plan v") {
        "Review plan"
    } else if action == "Approve delivery" || row["receipt"].is_object() {
        "Review delivery"
    } else {
        "Open run"
    }
}

pub(super) fn make_link(panel: &Url, segments: &[&str]) -> Option<Url> {
    if !matches!(panel.scheme(), "https" | "http") || panel.host_str().is_none() {
        return None;
    }
    if segments
        .iter()
        .any(|segment| segment.is_empty() || matches!(*segment, "." | ".."))
    {
        return None;
    }

    let mut url = panel.join("/").ok()?;
    url.path_segments_mut()
        .ok()?
        .pop_if_empty()
        .extend(segments.iter().copied());
    Some(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn panel() -> Url {
        Url::parse("https://panel.dengel.dev/some/base").unwrap()
    }

    #[test]
    fn links_needs_you_and_delivery_to_existing_panel_routes() {
        let decision = json!({"kind":"needs_you", "id":"dec/a", "build_id":"bld 1"});
        assert_eq!(
            inbox(&panel(), &decision).unwrap().as_str(),
            "https://panel.dengel.dev/runs/bld%201/needs-you/dec%2Fa"
        );
        let delivery = json!({"kind":"delivery", "build_id":"bld-1"});
        assert_eq!(
            inbox(&panel(), &delivery).unwrap().as_str(),
            "https://panel.dengel.dev/runs/bld-1/delivery"
        );
    }

    #[test]
    fn links_proposals_using_gateway_project_identity() {
        let proposal = json!({
            "kind":"proposal", "proposal_id":"cand/one",
            "detail":{"project":{"project_id":"proj 1"}}
        });
        assert_eq!(
            inbox(&panel(), &proposal).unwrap().as_str(),
            "https://panel.dengel.dev/projects/proj%201/changes/cand%2Fone"
        );
    }

    #[test]
    fn links_a_pending_quote_to_plan_review() {
        let quote = json!({"current_human_action": "Approve Build Quote v2"});
        assert_eq!(
            run_action(&panel(), "bld/a", &quote).unwrap().path(),
            "/runs/bld%2Fa/plan"
        );
    }

    #[test]
    fn links_builds_and_rejects_incomplete_or_non_http_inputs() {
        assert_eq!(
            build(&panel(), "bld/a").unwrap().as_str(),
            "https://panel.dengel.dev/runs/bld%2Fa"
        );
        assert!(inbox(&panel(), &json!({"kind":"delivery"})).is_none());
        assert!(build(&Url::parse("javascript:alert(1)").unwrap(), "id").is_none());
    }
}
