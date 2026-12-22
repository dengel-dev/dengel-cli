# Dengel CLI

A standalone command line client for the hosted [Dengel Gateway](https://dengel.dev/docs/api).
It previews and creates builds, requests draft quotes, and reads workspace runs,
proposals, stacks, and signed delivery Receipts.
It can open a proposal for a pushed candidate. With Git installed and a
project submit token, `dengel submit --branch` submits the current commit.
For up to 50 changed files and 1 MiB of new file content, Dengel writes the
candidate on the server. Larger diffs and edits the changeset format cannot
represent use Git push. The JSON result reports `transport` as `write` or
`push`. The command leaves uncommitted changes out.

## Guard Preflight dry run (source build)

From the repository root, use a client built from this source.

```sh
dengel guard preflight --dry-run
dengel --json guard preflight --dry-run --base origin/main
```

The default base is HEAD. An explicit local ancestor includes committed
changes since that point. The inventory reads the final tracked working
files, including staged additions and unstaged edits. Stage new files to
include them. Other untracked paths appear separately and ignored untracked
files stay out. The command performs no fetch, upload or behaviour checks.
Exit zero means the inventory succeeded. A local manifest hash identifies
the base and listed changes only. It cannot authorize a merge.

This local inventory accepts native SHA-1 and SHA-256 repositories with up to 50 changed files
and 1 MiB of replacement UTF-8 text. Run from a full checkout without
submodules, custom Git filters or unresolved conflicts. Unsupported changes
such as symlinks, detected renames and mode changes stop the dry run.
The client rejects some sensitive filenames. It does not scan for secrets.

## Quickstart

The `dengel` client is published under [Apache-2.0](LICENSE).
The [CLI reference](https://dengel.dev/docs/cli) lists the current source
archive, checksum, and macOS and Linux downloads. For a local Git server,
use [Dengel Git](https://git.dengel.dev/dengel/dengel-git).

On macOS or Linux, install the public binary and check that it starts:

```sh
curl -fsSL https://dengel.dev/install.sh | sh -s -- --no-login
export PATH="$HOME/.local/bin:$PATH"
dengel --version
```

With an enabled workspace, connect your terminal and list the workspace runs:

```sh
dengel login
dengel status
```

Check that the browser and terminal show the same approval code and that
the selected workspace is the one you want. On SSH, use
`dengel login --no-browser` and open the printed link on your own device.
An empty run list is expected in a new workspace. Run `dengel logout` to
revoke this terminal's saved login.

## Managed Build

Sign in with `dengel login` and approve your workspace in the browser.
For a Linear issue import, `dengel build preview --body spec.json` and
`dengel build create --body spec.json` require a GitHub repository connected
to the workspace and a request-scoped read-only Linear MCP grant in the spec's
`linear_mcp_token` field. The Dengel login authorizes Gateway requests.
The panel's Linear connection supplies the separate grant to panel requests.
To import an issue with that connection, start the build in the panel.

Use the build ID from the panel and a prepared TOML plan to request a draft
quote from the CLI:

```sh
dengel build quote BUILD_ID --plan plan.toml
```

For an eligible managed Build, a workspace owner named for technical, spending
and delivery approval can review and approve it in an interactive terminal:

```sh
dengel build approve BUILD_ID
dengel build approve IDEA_ID --plan plan.toml
dengel build approve BUILD_ID --email-code
```

The second form prepares a Build and quote from an existing saved idea marked
New project. Sign in with your Dengel email and password or use `--email-code`
on either form to get a single-use code at your verified Dengel email. This
also works for existing Google-linked accounts. Use `--workspace SLUG` if you
belong to multiple workspaces. The command shows the
exact plan, acceptance checks, estimated cost and hard spending cap. Confirm
once to authorize the Build and automatic landing if independent verification
passes. The CLI keeps the sign-in session in memory for the command.

## Draft, review, and start a Build

Save and edit a draft with the existing workspace login:

```sh
dengel spec create --file idea.md --key booking-draft
dengel --json spec list
dengel --json spec show SPEC_ID
dengel spec edit SPEC_ID --file idea.md --revision CURRENT_REVISION --key booking-edit-1
dengel spec review SPEC_ID
```

Use the draft ID and revision returned by Dengel. If the draft changed while
you were editing, read the latest revision before retrying. Reuse a save key
when repeating the same request. The browser draft review takes you through
clarification, repository selection, and plan and price.

For eligible managed builds, start with `dengel build autopilot BUILD_ID`.
The signed-in panel shows the exact scope, target and spending limit. Choose
**Autopilot** and approve to let Dengel run the build, independently verify it,
and merge when all delivery gates pass. Work that needs a choice pauses in
Inbox. Build detail shows when approval and a signed receipt are recorded.

Use `dengel build review BUILD_ID` to approve the exact plan and price
in the signed-in browser. Select **Start later** to approve the price and
start separately with `dengel build start BUILD_ID`. Add `--no-browser`
to print these links over SSH.

In `dengel tui`, press `s` for Specs. Use `n` to create a draft and `e` to
edit the selected draft in your local editor. Dengel uses the executable set
in `VISUAL` or `EDITOR`, with `vi` as the default. After a conflict, press
`x` to save your unsaved text to a private local file. Reopen the current draft
with `e` and reconcile the edits before saving. In Builds, press `a` to review
plan and price, `u` to review Autopilot and follow the recorded outcome, and
`g` to open Start building for the selected build.

## Build and test

This directory is a complete Cargo workspace with a locked dependency graph.
Use a current stable Rust toolchain:

```bash
cargo build --locked --release
cargo test --locked
./target/release/dengel --version
```

For installation and authentication, see the [CLI guide](https://dengel.dev/docs/cli).
The Gateway and managed Git listener enforce membership, token scopes, funding,
verification, and human approval.

See [NOTICE](NOTICE) for copyright and attribution.

## Review an Inbox item from the shell

Run `dengel --json inbox` to list decisions in the active workspace. Like
`dengel status --waiting`, it exits with code 4 when there are items.
Run `dengel inbox ITEM_ID` to print the same exact review URL as the TUI.
It works over SSH, does not open a browser, and records no decision. Open
the link in your browser to review or act with your Dengel account.

Use `dengel inbox ITEM_ID --confirm` or press `a` on a Needs You item in the
TUI to open its review and follow the result. Your existing browser session
reviews and saves the answer. The terminal shows the recorded choice, even
if another reviewer answered first. Over SSH, add `--no-browser` and open
the displayed URL in your browser. With `--json`, the CLI prints the item,
choice and recorded time. It exits with code 4 if the wait expires.

## Watch builds in your terminal

Run `dengel tui` after signing in. Select an item with Up and Down to see
its preview. Use `i` for Inbox, `b` for active builds, and `h` for history.
On a narrow terminal, Enter opens the preview and Esc returns to the list.
Press Enter on a build in the preview to follow it, or `d` for technical
detail. Use `/` to find an item and `?` for keyboard help.

Press `o` to open the selected item in the panel or `y` to copy and show its link.
Over SSH, use `dengel tui --no-browser` to show links without opening a
browser. Approvals are completed in the panel.

## Browse Git and Guard in the terminal

The Git and Guard views use the same workspace login as Build:

- Press `t` for Dengel-hosted and connected GitHub repositories.
- Select a Dengel-hosted repository and press `p` for its proposals and their
  check results, or `c` for its approved checks.
- Press `v` for the workspace's signed delivery receipts.
- Press `o` to open the corresponding panel view, or `y` to copy its link.

From Repositories, press `n` to open the new repository form in the panel.
From Proposals, press `n` to pick a pushed candidate branch, `a` to review its
exact commit, and Enter to create the proposal. The TUI shows a link to the new
proposal. On an existing proposal, press `g` to review and follow Guard
checks, or `a` to approve the merge in the Panel and follow its receipt.

### Git and Guard commands

Use the same `dengel login` to create a private EU repository and read its
clone URL:

```sh
dengel --json repo create --slug handbook --key create-handbook --acknowledge-storage
dengel --json repo create --slug handbook-sha256 --key create-handbook-sha256 --object-format sha256 --acknowledge-storage
dengel --json repo show PROJECT_ID
dengel --json repo checks PROJECT_ID
dengel repo configure-checks PROJECT_ID
```

Repository creation defaults to SHA-1. Use `--object-format sha256` to opt in on a native EU Git profile that supports it. The client reports the selected format in JSON. Match the repository format when importing or pushing Git history.

Configure checks opens the approved-check editor. In the TUI, open Checks
and press `o` to reach the same editor.

Clone with the repository's Git access settings, then push your commit to
`refs/heads/candidate/<name>`. Use `dengel proposal create` to pin that
candidate, or pick it with `n` in the TUI Proposals view.

```sh
dengel proposal verify --project PROJECT_ID PROPOSAL_ID
dengel --json proposal show --project PROJECT_ID PROPOSAL_ID
dengel proposal approve --project PROJECT_ID PROPOSAL_ID
dengel --json proposal receipt --project PROJECT_ID PROPOSAL_ID
```

Verify opens the checks for the selected candidate. Approve opens the
signed-in review and merge confirmation after the required checks pass.
The commands report the persisted result when it becomes available. When
the result is still unknown after the wait, check the Panel review. Use
`--no-browser` to print either link over SSH and return immediately. After a
merge, press `o` on the proposal to open the receipt section.

### Workspace and stacks

Open the setup or administration page for the workspace active in your browser
with `dengel workspace github`, `linear`, `members`, `billing`, `spending-limits`,
or `settings`. Press `w` in the TUI to select these destinations.

Use `dengel stack review --project PROJECT_ID --stack STACK_ID` to open
the exact stack for restacking, checks, or landing. In the TUI, select
a repository, press `l` for Stacks, then press `o` on the selected stack.

### Guard Preflight

From the repository root, inspect local changes without network access using
`dengel guard preflight --dry-run`. To compare against the approved checks
for a connected GitHub project, sign in and run

```sh
dengel --json guard preflight --project PROJECT_ID
dengel --json guard preflight --project PROJECT_ID --include new-file.txt
dengel --json guard preflight --project PROJECT_ID --run RUN_ID
dengel --json guard preflight --project PROJECT_ID --cancel RUN_ID
```

The client requires the current target commit locally and a matching GitHub
origin. It uploads changed text only, including explicitly selected untracked
files. Ignored files are excluded. The client does not fetch, switch branches,
commit or push. It rejects unsupported modes, paths and binary changes.
Review your changes before submitting. Local credential screening is limited
and cannot detect every secret.

The client polls for up to four minutes. Read or cancel a pending run using its
ID. Exit 0 means all approved cases passed, 1 means a confirmed regression,
2 means incomplete coverage or baseline failure, and 3 means a request error.
A passing result applies only to the captured snapshot. Normal PR checks
remain required.
