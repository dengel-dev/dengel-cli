use crate::{
    http::{Gateway, Problem},
    links, login,
};
use serde_json::{json, Value};
use std::{
    thread,
    time::{Duration, Instant},
};
use url::Url;

const WAIT: Duration = Duration::from_secs(240);
const POLL: Duration = Duration::from_secs(4);

pub(crate) fn can_follow(row: &Value) -> bool {
    row["kind"] == "needs_you"
        && row["detail"]["kind"] != "delivery_approval"
        && row["build_id"].as_str().is_some()
        && row["id"].as_str().is_some()
}

fn invalid_decision() -> Problem {
    Problem::operation(
        "invalid_decision",
        "Dengel did not return the selected decision",
    )
}

fn read(gateway: &mut Gateway, id: &str, build: Option<&str>) -> Result<Value, Problem> {
    let mut response = gateway.get(&["needs-you", id], &[]);
    if matches!(&response, Err(error) if error.status == Some(401)) {
        *gateway = Gateway::from_env()?;
        response = gateway.get(&["needs-you", id], &[]);
    }
    let response = response?;
    let item = &response["data"];
    if response["sources"]["build"]["status"] != "ok"
        || item["id"] != id
        || item["build_id"].as_str().is_none()
        || item["build_id"] != item["build"]
        || build.is_some_and(|build| item["build_id"] != build)
    {
        return Err(invalid_decision());
    }
    Ok(item.clone())
}

pub(crate) struct Answer {
    pub label: String,
    data: Value,
}

impl Answer {
    fn read(item: &Value) -> Result<Option<Self>, Problem> {
        let answer = item.get("answered").ok_or_else(invalid_decision)?;
        if answer.is_null() {
            return Ok(None);
        }
        let choice = answer["choice"].as_str().ok_or_else(invalid_decision)?;
        let at = answer["at"].as_str().ok_or_else(invalid_decision)?;
        let label = std::iter::once(&item["recommended"])
            .chain(item["alternatives"].as_array().into_iter().flatten())
            .find(|option| option["id"] == choice)
            .and_then(|option| option["label"].as_str())
            .unwrap_or(choice);
        Ok(Some(Self {
            label: label.to_owned(),
            data: json!({"schema_version": 1, "status": "recorded", "item_id": item["id"],
                "build_id": item["build_id"], "choice_id": choice, "choice_label": label,
                "recorded_at": at}),
        }))
    }
}

pub(crate) fn follow(
    mut gateway: Gateway,
    id: &str,
    expected_build: Option<&str>,
    on_link: impl FnOnce(Url),
) -> Result<Answer, Problem> {
    let item = read(&mut gateway, id, expected_build)?;
    if item["kind"] == "delivery_approval" {
        return Err(Problem::refusal(
            "review_in_panel",
            "review the delivery and its evidence in the panel",
        ));
    }
    if let Some(answer) = Answer::read(&item)? {
        return Ok(answer);
    }
    let build = item["build_id"].as_str().ok_or_else(invalid_decision)?;
    let panel = login::panel(&Gateway::base_from_env()?)?;
    let url = links::inbox(
        &panel,
        &json!({"kind":"needs_you", "id":id, "build_id":build}),
    )
    .ok_or_else(invalid_decision)?;
    on_link(url);
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        thread::sleep(POLL);
        match read(&mut gateway, id, Some(build)) {
            Ok(item) => {
                if let Some(answer) = Answer::read(&item)? {
                    return Ok(answer);
                }
            }
            Err(error)
                if error.code == "transport_failed"
                    || error.status == Some(429)
                    || error.status.is_some_and(|status| status >= 500) => {}
            Err(error) => return Err(error),
        }
    }
    let mut problem = Problem::refusal(
        "decision_unconfirmed",
        "no recorded answer was seen; check the decision in the panel",
    );
    problem.exit = 4;
    Err(problem)
}

pub(crate) fn confirm(gateway: Gateway, id: &str, no_browser: bool) -> Result<Value, Problem> {
    let answer = follow(gateway, id, None, |url| {
        eprintln!("Review and save your decision at {url}");
        if !no_browser {
            let _ = login::open_browser(&url);
        }
    })?;
    Ok(answer.data)
}
