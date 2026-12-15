use crate::{
    http::{Gateway, Problem},
    links, login,
};
use clap::Subcommand;
use serde_json::{json, Value};
use std::{fs, path::PathBuf};
use url::Url;

#[derive(Subcommand)]
pub(crate) enum Action {
    /// List draft build specs in this workspace.
    List {
        /// Continue from a cursor returned by the preceding page.
        #[arg(long)]
        cursor: Option<String>,
    },
    /// Show a draft, including its current revision.
    Show { id: String },
    /// Save a new draft from a plain text or Markdown file.
    Create {
        #[arg(long)]
        file: PathBuf,
        /// Reuse the same key when retrying the same save.
        #[arg(long)]
        key: String,
    },
    /// Replace a draft's prose if the revision still matches.
    Edit {
        id: String,
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        revision: u64,
        /// Reuse the same key when retrying the same edit.
        #[arg(long)]
        key: String,
    },
    /// Open the draft to finish defining and pricing the Build.
    Review {
        id: String,
        #[arg(long)]
        no_browser: bool,
    },
}

fn draft_body(file: PathBuf, key: String) -> Result<Value, Problem> {
    let prose = fs::read_to_string(file)
        .map_err(|_| Problem::input("could not read the spec as UTF-8 text"))?;
    draft_text_body(&prose, &key)
}

pub(crate) fn save_new(gateway: &Gateway, prose: &str, key: &str) -> Result<Value, Problem> {
    draft_text_body(prose, key).and_then(|body| gateway.post(&["intent-drafts"], &body))
}

pub(crate) fn draft_text(record: &Value) -> Option<(u64, &str)> {
    let revision = record["revision"].as_u64()?;
    let message = record["messages"].as_array()?.last()?;
    if revision == 0 || message["revision"].as_u64() != Some(revision) {
        return None;
    }
    Some((revision, message["prose"].as_str()?))
}

pub(crate) fn save_edit(
    gateway: &Gateway,
    id: &str,
    revision: u64,
    prose: &str,
    key: &str,
) -> Result<Value, Problem> {
    if revision == 0 {
        return Err(Problem::input("the draft revision must be positive"));
    }
    let mut body = draft_text_body(prose, key)?;
    body["expected_revision"] = json!(revision);
    gateway.patch(&["intent-drafts", id], &body)
}

fn draft_text_body(prose: &str, key: &str) -> Result<Value, Problem> {
    if prose.trim().is_empty() || prose.len() > 16_000 {
        return Err(Problem::input("write 1 to 16,000 bytes of spec text"));
    }
    if key.trim().is_empty() || key.len() > 128 {
        return Err(Problem::input("provide a save key of 1 to 128 bytes"));
    }
    Ok(json!({ "prose": prose, "idempotency_key": key }))
}

pub(crate) fn execute(gateway: &Gateway, action: Action) -> Result<(Value, u8, bool), Problem> {
    let value = match action {
        Action::List { cursor } => {
            let query = cursor.as_deref().map(|cursor| [("cursor", cursor)]);
            gateway.get(
                &["intent-drafts"],
                query.as_ref().map_or(&[], |query| &query[..]),
            )?
        }
        Action::Show { id } => gateway.get(&["intent-drafts", &id], &[])?,
        Action::Create { file, key } => {
            gateway.post(&["intent-drafts"], &draft_body(file, key)?)?
        }
        Action::Edit {
            id,
            file,
            revision,
            key,
        } => {
            if revision == 0 {
                return Err(Problem::input("the draft revision must be positive"));
            }
            let mut body = draft_body(file, key)?;
            body["expected_revision"] = json!(revision);
            gateway.patch(&["intent-drafts", &id], &body)?
        }
        Action::Review { id, no_browser } => {
            let record = gateway.get(&["intent-drafts", &id], &[])?;
            if record["sources"]["build"]["status"] != "ok" || record["data"]["id"] != id {
                return Err(Problem::operation(
                    "spec_unavailable",
                    "Dengel could not confirm this draft",
                ));
            }
            let panel = login::panel(&Gateway::base_from_env()?)?;
            return browser_action(links::spec(&panel, &id), no_browser);
        }
    };
    Ok((value, 0, true))
}

pub(crate) fn build_action(
    gateway: &Gateway,
    id: &str,
    link: fn(&Url, &str) -> Option<Url>,
    no_browser: bool,
) -> Result<(Value, u8, bool), Problem> {
    let record = gateway.get(&["runs", id], &[])?;
    if record["sources"]["build"]["status"] != "ok" || record["data"]["run"]["build"] != id {
        return Err(Problem::operation(
            "build_unavailable",
            "Dengel could not confirm this build",
        ));
    }
    let panel = login::panel(&Gateway::base_from_env()?)?;
    browser_action(link(&panel, id), no_browser)
}

pub(crate) fn browser_action(
    url: Option<Url>,
    no_browser: bool,
) -> Result<(Value, u8, bool), Problem> {
    let url = url.ok_or_else(|| Problem::input("invalid panel link"))?;
    if !no_browser {
        let _ = login::open_browser(&url);
    }
    Ok((
        json!({"schema_version": 1, "status": "continue_in_panel", "review_url": url.as_str()}),
        0,
        false,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_the_latest_text_at_the_current_draft_revision() {
        let mut draft = json!({
            "revision": 2,
            "messages": [{"revision": 1, "prose": "old"}, {"revision": 2, "prose": "new"}]
        });
        assert_eq!(draft_text(&draft), Some((2, "new")));
        draft["revision"] = json!(3);
        assert!(draft_text(&draft).is_none());
    }
}
