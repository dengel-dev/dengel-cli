mod decision;
mod git_project;
mod http;
mod links;
mod login;
mod preflight;
mod setup;
mod spec;
mod submit;
mod terminal_build;
mod tui;

use clap::{Parser, Subcommand};
use http::{Gateway, Problem};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    process::ExitCode,
};

#[derive(Parser)]
#[command(name = "dengel", version, about = "Client for the Dengel Gateway")]
struct Cli {
    /// Print a machine-readable JSON response.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Inspect local changes for Guard.
    Guard {
        #[command(subcommand)]
        action: preflight::Action,
    },
    /// Print the client version.
    Version,
    /// Approve a workspace in the browser and save a delegated CLI login.
    Login {
        /// Print the approval link without opening a browser.
        #[arg(long)]
        no_browser: bool,
    },
    /// Revoke the saved CLI login.
    Logout,
    /// Create, edit or review a draft build spec.
    Spec {
        #[command(subcommand)]
        action: spec::Action,
    },
    /// Create, price, review or start a build.
    Build {
        #[command(subcommand)]
        action: BuildAction,
    },
    /// Browse the Inbox and follow builds in an interactive terminal.
    Tui {
        /// Display panel links without launching a browser (useful over SSH).
        #[arg(long)]
        no_browser: bool,
    },
    /// List Inbox decisions, or print an exact panel review link for an item.
    Inbox {
        item: Option<String>,
        /// Open the browser review and wait for the recorded answer.
        #[arg(long, requires = "item")]
        confirm: bool,
        /// Print the review URL without launching a browser.
        #[arg(long, requires = "confirm")]
        no_browser: bool,
    },
    /// List runs or check the approval queue.
    Status {
        #[arg(long)]
        waiting: bool,
    },
    /// List runs, read a run, or read its timeline.
    Run {
        id: Option<String>,
        #[command(subcommand)]
        action: Option<RunAction>,
    },
    /// List, search, or read signed delivery Receipts.
    Receipt {
        #[arg(conflicts_with = "q")]
        id: Option<String>,
        #[arg(long)]
        q: Option<String>,
    },
    /// Create or inspect a repository and its Guard check contract.
    Repo {
        #[command(subcommand)]
        action: git_project::Action,
    },
    /// Read, create, verify or approve proposals for a Git project.
    Proposal {
        #[command(subcommand)]
        action: ProposalAction,
    },
    /// Inspect and review proposal stacks.
    Stack {
        #[command(subcommand)]
        action: StackAction,
    },
    /// Open a setup or administration page for your active Panel workspace.
    Workspace {
        #[arg(value_enum)]
        page: setup::WorkspacePage,
        /// Print the Panel link without opening a browser.
        #[arg(long)]
        no_browser: bool,
    },
    /// Read the Gateway capability inventory.
    Contract,
    /// Submit a committed change and open a proposal with a project submit token.
    Submit {
        /// Submit the current commit. Required to acknowledge this operation.
        #[arg(long, required = true)]
        branch: bool,
        #[arg(long)]
        project: String,
        #[arg(long, default_value = "dengel")]
        remote: String,
        #[arg(long)]
        agent: String,
        #[arg(long)]
        session: Option<String>,
        /// Read the session ID from Claude Code's hook JSON on stdin.
        #[arg(long, conflicts_with = "session")]
        hook_input: bool,
    },
}

#[derive(Subcommand)]
enum BuildAction {
    /// Open the signed-in review for the plan and price.
    Review {
        id: String,
        #[arg(long)]
        no_browser: bool,
    },
    /// Review and approve Autopilot for an eligible build in the signed-in panel.
    Autopilot {
        id: String,
        #[arg(long)]
        no_browser: bool,
    },
    /// Open Start building for this build in the signed-in panel.
    Start {
        id: String,
        #[arg(long)]
        no_browser: bool,
    },
    /// Preview the sources and repository base for a build.
    Preview {
        /// Path to the JSON build spec.
        #[arg(long)]
        body: PathBuf,
    },
    /// Create a build from a JSON spec.
    Create {
        /// Path to the JSON build spec.
        #[arg(long)]
        body: PathBuf,
    },
    /// Review the exact plan and spending cap and approve automatic delivery.
    Approve {
        /// Build ID, or a saved new-project idea ID when using --plan.
        id: String,
        /// Prepare a draft quote from a TOML file for the saved idea.
        #[arg(long)]
        plan: Option<PathBuf>,
        /// Select a workspace by its slug after signing in.
        #[arg(long)]
        workspace: Option<String>,
        /// Sign in with a one-time code sent to your verified Dengel email.
        #[arg(long)]
        email_code: bool,
    },
    /// Submit a prepared TOML plan and request a draft quote.
    Quote {
        /// The build ID shown in the panel.
        id: String,
        /// Path to the TOML plan.
        #[arg(long)]
        plan: PathBuf,
    },
}

fn read_build_spec(path: &Path) -> Result<Value, Problem> {
    let bytes = fs::read(path).map_err(|_| Problem::input("could not read the build spec file"))?;
    let body: Value = serde_json::from_slice(&bytes)
        .map_err(|_| Problem::input("the build spec file must contain a JSON object"))?;
    if !body.is_object() {
        return Err(Problem::input(
            "the build spec file must contain a JSON object",
        ));
    }
    Ok(body)
}

#[derive(Subcommand)]
enum RunAction {
    /// Read ordered activity for one run.
    Timeline { id: String },
}

#[derive(Subcommand)]
enum ProposalAction {
    List {
        #[arg(long)]
        project: String,
    },
    Show {
        #[arg(long)]
        project: String,
        id: String,
    },
    /// Open the quoted Guard checks for this proposal in the signed-in panel.
    Verify {
        #[arg(long)]
        project: String,
        id: String,
        #[arg(long)]
        no_browser: bool,
    },
    /// Open approval and merge for this proposal in the signed-in panel.
    Approve {
        #[arg(long)]
        project: String,
        id: String,
        #[arg(long)]
        no_browser: bool,
    },
    /// Read the signed Git delivery receipt for this proposal.
    Receipt {
        #[arg(long)]
        project: String,
        id: String,
    },
    /// Open a proposal for an existing candidate ref using a Gateway token.
    Create {
        #[arg(long)]
        project: String,
        #[arg(long)]
        candidate_ref: String,
        #[arg(long)]
        expected_head: String,
        #[arg(long)]
        idempotency_key: String,
        #[arg(long)]
        intent: Option<String>,
    },
}

#[derive(Subcommand)]
enum StackAction {
    List {
        #[arg(long)]
        project: String,
    },
    Status {
        #[arg(long)]
        project: String,
        #[arg(long)]
        stack: String,
    },
    /// Open the exact stack to review, run checks, prepare, or land.
    Review {
        #[arg(long)]
        project: String,
        #[arg(long)]
        stack: String,
        /// Print the Panel link without opening a browser.
        #[arg(long)]
        no_browser: bool,
    },
}

fn inbox_link(gateway: &Gateway, id: &str) -> Result<url::Url, Problem> {
    let queue = gateway.get(&["approval-queue"], &[])?;
    let items = queue["data"]["items"]
        .as_array()
        .ok_or_else(|| Problem::operation("inbox_unavailable", "Dengel did not return an Inbox"))?;
    let mut matching = items.iter().filter(|item| item["id"].as_str() == Some(id));
    let Some(item) = matching.next() else {
        return Err(if queue["sources"]["build"]["status"] == "ok" {
            Problem::refusal(
                "not_in_inbox",
                "this item is no longer in your workspace Inbox",
            )
        } else {
            Problem::operation(
                "inbox_unavailable",
                "the Inbox is incomplete; refresh before retrying",
            )
        });
    };
    if matching.next().is_some() {
        return Err(Problem::refusal(
            "ambiguous_item",
            "more than one Inbox item has this ID",
        ));
    }
    let panel = login::panel(&Gateway::base_from_env()?)?;
    links::inbox(&panel, item).ok_or_else(|| {
        Problem::refusal(
            "review_link_unavailable",
            "Dengel has no exact panel link for this item",
        )
    })
}

fn execute(command: Command) -> Result<(Value, u8, bool), Problem> {
    if let Command::Guard { action } = command {
        return preflight::execute(action);
    }
    if let Command::Submit {
        branch: _,
        project,
        remote,
        agent,
        session,
        hook_input,
    } = command
    {
        let session = if hook_input {
            Some(submit::hook_session()?)
        } else {
            session
        };
        return submit::run(&project, &remote, &agent, session.as_deref())
            .map(|value| (value, 0, false));
    }

    if matches!(command, Command::Version) {
        return Ok((json!({ "version": env!("CARGO_PKG_VERSION") }), 0, false));
    }

    match command {
        Command::Login { no_browser } => {
            return login::login(&Gateway::base_from_env()?, no_browser)
                .map(|value| (value, 0, false));
        }
        Command::Logout => {
            return login::logout(&Gateway::base_from_env()?).map(|value| (value, 0, false));
        }
        Command::Workspace { page, no_browser } => return setup::workspace(page, no_browser),
        _ => {}
    }

    if let Command::Build {
        action:
            BuildAction::Approve {
                id,
                plan,
                workspace,
                email_code,
            },
    } = &command
    {
        return terminal_build::approve(id, workspace.as_deref(), plan.as_deref(), *email_code)
            .map(|value| (value, 0, false));
    }

    let gateway = Gateway::from_env()?;
    let waiting = matches!(
        command,
        Command::Status { waiting: true } | Command::Inbox { item: None, .. }
    );
    let value = match command {
        Command::Spec { action } => return spec::execute(&gateway, action),
        Command::Build { action } => match action {
            BuildAction::Review { id, no_browser } => {
                return spec::build_action(&gateway, &id, links::review_build, no_browser)
            }
            BuildAction::Autopilot { id, no_browser } => {
                if !no_browser {
                    return terminal_build::follow_autopilot_with(&gateway, &id, |url| {
                        eprintln!("Review Autopilot in the panel: {url}");
                        let _ = login::open_browser(&url);
                    });
                }
                return spec::build_action(&gateway, &id, links::review_autopilot, no_browser);
            }
            BuildAction::Start { id, no_browser } => {
                return spec::build_action(&gateway, &id, links::start_build, no_browser)
            }
            BuildAction::Approve { .. } => unreachable!(),
            BuildAction::Preview { body } => {
                gateway.post(&["specs", "preview"], &read_build_spec(&body)?)?
            }
            BuildAction::Create { body } => gateway.post(&["specs"], &read_build_spec(&body)?)?,
            BuildAction::Quote { id, plan } => {
                let plan_toml = fs::read_to_string(plan)
                    .map_err(|_| Problem::input("could not read the TOML plan file"))?;
                gateway.post(&["specs", &id, "plan"], &json!({ "plan_toml": plan_toml }))?
            }
        },
        Command::Inbox {
            item: Some(id),
            confirm: true,
            no_browser,
        } => return decision::confirm(gateway, &id, no_browser).map(|value| (value, 0, false)),
        Command::Inbox { item: Some(id), .. } => {
            let url = inbox_link(&gateway, &id)?;
            return Ok((
                json!({ "schema_version": 1, "review_url": url.as_str() }),
                0,
                false,
            ));
        }
        Command::Inbox { item: None, .. } | Command::Status { waiting: true } => {
            gateway.get(&["approval-queue"], &[])?
        }
        Command::Status { waiting: false }
        | Command::Run {
            id: None,
            action: None,
        } => gateway.get(&["runs"], &[])?,
        Command::Run {
            id: Some(id),
            action: None,
        } => gateway.get(&["runs", &id], &[])?,
        Command::Run {
            id: None,
            action: Some(RunAction::Timeline { id }),
        } => gateway.get(&["runs", &id, "timeline"], &[])?,
        Command::Run { .. } => {
            return Err(Problem::input("use run ID or run timeline ID"));
        }
        Command::Receipt { id: Some(id), .. } => gateway.get(&["receipts", &id], &[])?,
        Command::Receipt { q: Some(q), .. } => gateway.get(&["receipts"], &[("q", &q)])?,
        Command::Receipt { .. } => gateway.get(&["receipts"], &[])?,
        Command::Repo { action } => return git_project::execute(&gateway, action),
        Command::Proposal {
            action:
                ProposalAction::Verify {
                    project,
                    id,
                    no_browser,
                },
        } => {
            return git_project::follow_proposal(
                &gateway,
                &project,
                &id,
                "checks-heading",
                no_browser,
            )
        }
        Command::Proposal {
            action:
                ProposalAction::Approve {
                    project,
                    id,
                    no_browser,
                },
        } => {
            return git_project::follow_proposal(
                &gateway,
                &project,
                &id,
                "pull-request",
                no_browser,
            )
        }
        Command::Proposal {
            action: ProposalAction::Receipt { project, id },
        } => git_project::receipt(&gateway, &project, &id)?,
        Command::Proposal {
            action: ProposalAction::List { project },
        } => gateway.get(&["git-projects", &project, "proposals"], &[])?,
        Command::Proposal {
            action: ProposalAction::Show { project, id },
        } => gateway.get(&["git-projects", &project, "proposals", &id], &[])?,
        Command::Proposal {
            action:
                ProposalAction::Create {
                    project,
                    candidate_ref,
                    expected_head,
                    idempotency_key,
                    intent,
                },
        } => {
            submit::validate_head(&expected_head)?;
            if !candidate_ref.starts_with("refs/heads/candidate/") {
                return Err(Problem::input(
                    "candidate ref must start with refs/heads/candidate/",
                ));
            }
            let mut body = json!({
                "candidate_ref": candidate_ref,
                "expected_head": expected_head,
                "idempotency_key": idempotency_key,
            });
            if let Some(intent) = intent {
                body["intent"] = intent.into();
            }
            gateway.post(&["git-projects", &project, "proposals"], &body)?
        }
        Command::Stack {
            action: StackAction::List { project },
        } => gateway.get(&["git-projects", &project, "stacks"], &[])?,
        Command::Stack {
            action: StackAction::Status { project, stack },
        } => gateway.get(&["git-projects", &project, "stacks", &stack], &[])?,
        Command::Stack {
            action:
                StackAction::Review {
                    project,
                    stack,
                    no_browser,
                },
        } => return setup::stack(&gateway, &project, &stack, no_browser),
        Command::Contract => gateway.get(&["contract"], &[])?,
        Command::Version
        | Command::Login { .. }
        | Command::Logout
        | Command::Workspace { .. }
        | Command::Guard { .. }
        | Command::Submit { .. }
        | Command::Tui { .. } => {
            unreachable!()
        }
    };
    let has_items = value["data"]["items"]
        .as_array()
        .is_some_and(|items| !items.is_empty());
    let exit = if waiting && has_items { 4 } else { 0 };
    Ok((value, exit, true))
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let preflight = matches!(cli.command, Command::Guard { .. });
    let version = matches!(cli.command, Command::Version);
    let result = match cli.command {
        Command::Tui { no_browser } => {
            return match if cli.json {
                Err(Problem::input(
                    "use dengel status or dengel run for JSON output",
                ))
            } else {
                tui::run(no_browser)
            } {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => print_error(error, cli.json),
            };
        }
        command => execute(command),
    };
    match result {
        Ok((value, exit, gateway)) => {
            if cli.json {
                let output = if gateway {
                    json!({ "schema_version": 1, "api_version": value["api_version"], "data": value })
                } else {
                    value
                };
                println!(
                    "{}",
                    serde_json::to_string_pretty(&output).expect("JSON value")
                );
            } else if preflight {
                preflight::print(&value);
            } else if version {
                println!("dengel {}", env!("CARGO_PKG_VERSION"));
            } else if gateway {
                if let Some(surface) = value["surface"].as_str() {
                    println!("{surface}");
                }
                // Keep source statuses visible in human output as well.
                println!(
                    "{}",
                    serde_json::to_string_pretty(&value).expect("JSON value")
                );
            } else if let Some(link) = value["review_url"].as_str() {
                println!("{link}");
            } else if let Some(label) = value["choice_label"].as_str() {
                println!("Recorded decision: {}", tui::clean(label));
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&value).expect("JSON value")
                );
            }
            ExitCode::from(exit)
        }
        Err(error) => print_error(error, cli.json),
    }
}

fn print_error(error: Problem, json: bool) -> ExitCode {
    if json {
        eprintln!(
            "{}",
            json!({ "code": error.code, "status": error.status, "message": error.message })
        );
    } else {
        eprintln!("{}: {}", error.code, error.message);
    }
    ExitCode::from(error.exit)
}
