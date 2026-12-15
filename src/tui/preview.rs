use serde_json::Value;

pub(super) fn inbox_subject(row: &Value) -> String {
    let kind = row["kind"].as_str().unwrap_or("");
    let detail = &row["detail"];
    let subject = match kind {
        "needs_you" => nonempty(row["title"].as_str())
            .or_else(|| nonempty(detail["build_title"].as_str()))
            .unwrap_or("Build decision"),
        "delivery" => nonempty(detail["repository"].as_str())
            .or_else(|| nonempty(row["title"].as_str()))
            .unwrap_or("Delivery"),
        "proposal" => nonempty(detail["project"]["name"].as_str())
            .or_else(|| nonempty(row["title"].as_str()))
            .unwrap_or("Change"),
        _ => nonempty(row["title"].as_str()).unwrap_or("Review item"),
    };
    clipped(subject, 72)
}

pub(super) fn inbox_title(row: &Value) -> &'static str {
    match row["kind"].as_str().unwrap_or("") {
        "needs_you" => match row["detail"]["kind"].as_str().unwrap_or("") {
            "budget_revision" => "Review budget",
            "intent_clarification" => "Answer question",
            "proof_spike_approval" => "Review proof spike",
            "technical_decision" => "Make technical decision",
            "verification_failed_or_inconclusive" => "Review checks",
            "delivery_approval" => "Review delivery",
            _ => "Review decision",
        },
        "delivery" => "Review delivery",
        "proposal" => "Review verified change",
        _ => "Review item",
    }
}

pub(super) fn inbox_preview(row: &Value) -> String {
    let mut parts = vec![format!("{} · {}", inbox_title(row), inbox_subject(row))];
    let kind = row["kind"].as_str().unwrap_or("");
    let detail = &row["detail"];
    let question = nonempty(row["question"].as_str())
        .or_else(|| nonempty(detail["decision_required"].as_str()));
    if let Some(question) = question {
        parts.push(clipped(question, 180));
    }
    match kind {
        "needs_you" => {
            for (key, label) in [
                ("what_happened", "What happened"),
                ("why_stopped", "Why it is waiting"),
            ] {
                if let Some(text) = nonempty(detail[key].as_str()) {
                    parts.push(format!("{label} · {}", clipped(text, 140)));
                }
            }
            if let Some(recommendation) = choice(&row["recommendation"]) {
                parts.push(format!("Suggested · {}", clipped(&recommendation, 120)));
            }
            if let Some(options) = row["alternatives"].as_array() {
                let labels = options
                    .iter()
                    .filter_map(choice)
                    .take(4)
                    .collect::<Vec<_>>();
                if !labels.is_empty() {
                    parts.push(format!("Choices: {}", clipped(&labels.join(" · "), 140)));
                }
            }
        }
        "delivery" => {
            if let Some(target) = detail["target_branch"].as_str() {
                parts.push(format!("Target · {}", clipped(target, 60)));
            }
            if let Some(blocker) = row["blocked_by"].as_array().and_then(|a| a.first()) {
                if let Some(blocker) = compact(blocker) {
                    parts.push(format!("Waiting on: {}", clipped(&blocker, 120)));
                }
            }
            if detail["waiting_for_prior_delivery"] == true {
                parts.push("Waiting for an earlier delivery to this target".into());
            }
        }
        "proposal" => {
            if let Some(class) = nonempty(detail["classification"]["class"].as_str()) {
                parts.push(format!("Change type: {}", clipped(class, 80)));
            }
            if let Some(owner) = row["required_approvers"].as_array().and_then(|a| a.first()) {
                if let Some(owner) = compact(owner) {
                    parts.push(format!("Approval required from: {}", clipped(&owner, 80)));
                }
            }
        }
        _ => {}
    }
    parts.join("\n")
}

pub(super) fn build_state(row: &Value) -> &'static str {
    let disposition = row["disposition"].as_str().unwrap_or("");
    let lifecycle = row["lifecycle"].as_str().unwrap_or("");
    if history(row) {
        match disposition {
            "canceled" => "Canceled",
            "rejected" => "Rejected",
            "superseded" => "Superseded",
            "rollback_recommended" => "Rollback recommended",
            _ => "Closed",
        }
    } else if row["needs_you_count"].as_u64().unwrap_or(0) > 0
        || disposition == "needs_human_judgment"
    {
        "Needs you"
    } else if disposition == "blocked" {
        "Blocked"
    } else if disposition == "repairable" {
        "Needs repair"
    } else if disposition == "ready" || lifecycle == "deliver" {
        "Ready"
    } else if disposition == "working" || lifecycle == "build" || lifecycle == "verify" {
        "In progress"
    } else if disposition == "needs_specification" {
        "Needs definition"
    } else {
        "Active"
    }
}

pub(super) fn build_preview(row: &Value) -> String {
    let run = if row["run"].is_object() {
        &row["run"]
    } else {
        row
    };
    let summary = if row["summary"].is_object() {
        &row["summary"]
    } else {
        row
    };
    let mut lines = Vec::new();
    if let Some(title) =
        nonempty(run["title"].as_str()).or_else(|| nonempty(summary["title"].as_str()))
    {
        lines.push(clipped(title, 100));
    }
    if let Some(repo) =
        nonempty(summary["repository"].as_str()).or_else(|| nonempty(run["repository"].as_str()))
    {
        lines.push(format!("Repository · {}", clipped(repo, 100)));
    }
    lines.push(format!("Status · {}", build_state(summary)));
    if let Some(stage) = nonempty(summary["lifecycle"].as_str()) {
        lines.push(format!("Stage · {}", friendly(stage)));
    }
    if let Some(verdict) =
        nonempty(summary["verdict"].as_str()).or_else(|| nonempty(run["verdict"].as_str()))
    {
        lines.push(format!("Verification · {}", friendly(verdict)));
    }
    if let Some(action) =
        compact(&summary["current_human_action"]).or_else(|| compact(&run["current_human_action"]))
    {
        lines.push(format!("Waiting for · {}", clipped(&action, 140)));
    }
    let spent = summary["spent_eur_cents"].as_u64();
    let cap = summary["cap_eur_cents"].as_u64();
    if spent.is_some() || cap.is_some() {
        let spend = spent.map(credits).unwrap_or_else(|| "unknown".into());
        let cap = cap.map(credits).unwrap_or_else(|| "unknown".into());
        let incomplete = summary["unmeasured_spend"]
            .as_array()
            .is_some_and(|items| !items.is_empty());
        lines.push(format!(
            "Spend · {}{} credits   Budget limit · {} credits",
            if incomplete { "at least " } else { "" },
            spend,
            cap
        ));
    }
    if let Some(updated) = summary["updated_at"].as_str().filter(|at| !at.is_empty()) {
        lines.push(format!(
            "Last change · {}",
            clipped(updated, 16).trim_end_matches('…').replace('T', " ")
        ));
    }
    lines.join("\n")
}

pub(super) fn build_detail(data: &Value) -> String {
    let mut text = build_preview(data);
    let run = &data["run"];
    if run["landing_authorization"].is_object() {
        let status = if run["receipt"].is_object() {
            "Signed delivery receipt recorded"
        } else {
            "Automatic delivery approved"
        };
        text.push_str(&format!("\nAutopilot · {status}"));
    }
    if let Some(step) = nonempty(run["active_node"].as_str()) {
        let label = run["plans"]
            .as_array()
            .and_then(|plans| {
                plans.iter().find(|plan| {
                    !run["active_plan_version"].is_null()
                        && plan["version"] == run["active_plan_version"]
                })
            })
            .and_then(|plan| plan["nodes"].as_array())
            .and_then(|nodes| {
                nodes
                    .iter()
                    .find(|node| node["id"] == step)
                    .and_then(|node| node["title"].as_str())
            })
            .unwrap_or(step);
        text.push_str(&format!("\nCurrent step · {}", clipped(label, 90)));
    }
    let milestones: Vec<_> = run["activity"]
        .as_array()
        .into_iter()
        .flatten()
        .rev()
        .filter_map(|event| {
            let label = match event["name"].as_str()? {
                "run-requested-by" => "Build requested",
                "plan-approved" => "Plan approved",
                "quote-approved" => "Quote approved",
                "verification-verdict" => "Verification finished",
                "needs-you-opened" => "Decision requested",
                "needs-you-answered" => "Decision answered",
                "delivery-approved" => "Delivery approved",
                "receipt-recorded" => "Receipt recorded",
                _ => return None,
            };
            Some(label)
        })
        .take(3)
        .collect();
    if !milestones.is_empty() {
        text.push_str("\n\nRecent milestones");
        for label in milestones {
            text.push_str(&format!("\n  {label}"));
        }
    }
    text
}

pub(super) fn history(row: &Value) -> bool {
    let lifecycle = row["lifecycle"].as_str().unwrap_or("");
    let disposition = row["disposition"].as_str().unwrap_or("");
    lifecycle == "closed" || matches!(disposition, "rejected" | "canceled" | "superseded")
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn choice(value: &Value) -> Option<String> {
    let label = nonempty(value["label"].as_str()).or_else(|| nonempty(value["summary"].as_str()));
    match (label, nonempty(value["consequence"].as_str())) {
        (Some(label), Some(consequence)) => Some(format!("{label} — {consequence}")),
        (Some(label), _) => Some(label.to_owned()),
        _ => compact(value),
    }
}

fn compact(value: &Value) -> Option<String> {
    let text = match value {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Object(map) if map.len() == 1 => {
            let (key, value) = map.iter().next()?;
            format!("{key}: {}", compact(value)?)
        }
        _ => return None,
    };
    let cleaned = super::clean(&text);
    let cleaned = cleaned.trim();
    (!cleaned.is_empty()).then(|| cleaned.to_owned())
}

fn clipped(text: &str, max_chars: usize) -> String {
    let cleaned = super::clean(text);
    let mut chars = cleaned.chars();
    let value: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{value}…")
    } else {
        value
    }
}

fn friendly(value: &str) -> String {
    super::clean(value)
        .split('_')
        .map(capitalize)
        .collect::<Vec<_>>()
        .join(" ")
}

fn capitalize(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn credits(cents: u64) -> String {
    format!("{}.{:01}", cents / 10, cents % 10)
}
