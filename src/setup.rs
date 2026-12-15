use crate::{
    http::{Gateway, Problem},
    links, login, spec,
};
use clap::ValueEnum;
use serde_json::Value;
use url::Url;

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum WorkspacePage {
    /// Manage workspace membership and invitations.
    Members,
    /// Connect a repository through GitHub.
    Github,
    /// Manage the workspace's Linear connection.
    Linear,
    /// View credits and billing.
    Billing,
    /// Review workspace spending limits.
    SpendingLimits,
    /// Review workspace settings.
    Settings,
}

impl WorkspacePage {
    pub(crate) const ALL: [Self; 6] = [
        Self::Members,
        Self::Github,
        Self::Linear,
        Self::Billing,
        Self::SpendingLimits,
        Self::Settings,
    ];

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Members => "Members and invitations",
            Self::Github => "Connect GitHub",
            Self::Linear => "Connect Linear",
            Self::Billing => "Credits and billing",
            Self::SpendingLimits => "Spending limits",
            Self::Settings => "Settings",
        }
    }

    pub(crate) fn url(self, panel: &Url) -> Option<Url> {
        let (page, fragment) = match self {
            Self::Members => ("members", None),
            Self::Github => ("repositories", Some("connect-github")),
            Self::Linear => ("settings", Some("linear-title")),
            Self::Billing => ("billing", None),
            Self::SpendingLimits => ("billing", Some("limits-title")),
            Self::Settings => ("settings", None),
        };
        let mut url = links::make_link(panel, &[page])?;
        url.set_fragment(fragment);
        Some(url)
    }
}

pub(crate) fn workspace(
    page: WorkspacePage,
    no_browser: bool,
) -> Result<(Value, u8, bool), Problem> {
    let panel = login::panel(&Gateway::base_from_env()?)?;
    spec::browser_action(page.url(&panel), no_browser)
}

fn stack_url(panel: &Url, project: &str, stack: &str, record: &Value) -> Result<Url, Problem> {
    if record["sources"]["build"]["status"] != "ok" || record["data"]["stack"]["id"] != stack {
        return Err(Problem::operation(
            "stack_unavailable",
            "Dengel could not confirm this stack in your workspace",
        ));
    }
    links::make_link(panel, &["projects", project, "stacks", stack])
        .ok_or_else(|| Problem::input("invalid stack review link"))
}

pub(crate) fn stack(
    gateway: &Gateway,
    project: &str,
    stack: &str,
    no_browser: bool,
) -> Result<(Value, u8, bool), Problem> {
    let record = gateway.get(&["git-projects", project, "stacks", stack], &[])?;
    let panel = login::panel(&Gateway::base_from_env()?)?;
    spec::browser_action(
        Some(stack_url(&panel, project, stack, &record)?),
        no_browser,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn workspace_links_reach_the_existing_panel_sections() {
        let panel = Url::parse("https://panel.dengel.dev").unwrap();
        let routes = [
            (WorkspacePage::Members, "/members"),
            (WorkspacePage::Github, "/repositories#connect-github"),
            (WorkspacePage::Linear, "/settings#linear-title"),
            (WorkspacePage::Billing, "/billing"),
            (WorkspacePage::SpendingLimits, "/billing#limits-title"),
            (WorkspacePage::Settings, "/settings"),
        ];
        for (page, expected) in routes {
            assert_eq!(page.url(&panel).unwrap(), panel.join(expected).unwrap());
        }
    }

    #[test]
    fn stack_review_requires_the_requested_stack_and_a_healthy_source() {
        let panel = Url::parse("https://panel.dengel.dev").unwrap();
        let mut record = json!({
            "sources":{"build":{"status":"ok"}},
            "data":{"stack":{"id":"change/set"}}
        });
        assert_eq!(
            stack_url(&panel, "the repo", "change/set", &record)
                .unwrap()
                .path(),
            "/projects/the%20repo/stacks/change%2Fset"
        );
        assert!(stack_url(&panel, "the repo", "another", &record).is_err());
        record["sources"]["build"]["status"] = json!("unavailable");
        assert!(stack_url(&panel, "the repo", "change/set", &record).is_err());
    }
}
