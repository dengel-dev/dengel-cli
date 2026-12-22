use crate::http::{agent, endpoint, response, Problem};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::{
    io::{self, Read, Write},
    process::{Command, Stdio},
};
use url::{Host, Url};

const MAX_FILES: usize = 50;
const MAX_BYTES: usize = 1024 * 1024;

pub fn hook_session() -> Result<String, Problem> {
    const MAX_INPUT: u64 = 64 * 1024;
    let mut input = Vec::new();
    io::stdin()
        .take(MAX_INPUT + 1)
        .read_to_end(&mut input)
        .map_err(|_| Problem::input("could not read the hook input"))?;
    if input.len() as u64 > MAX_INPUT {
        return Err(Problem::input("hook input exceeds 64 KiB"));
    }
    let payload: Value = serde_json::from_slice(&input)
        .map_err(|_| Problem::input("hook input must be a JSON object with session_id"))?;
    payload["session_id"]
        .as_str()
        .filter(|id| displayed(id, 200))
        .map(str::to_owned)
        .ok_or_else(|| Problem::input("hook input must contain a valid session_id"))
}

pub fn validate_head(head: &str) -> Result<(), Problem> {
    if matches!(head.len(), 40 | 64)
        && head.bytes().any(|b| b != b'0')
        && head
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        Err(Problem::input("expected a full lowercase Git commit ID"))
    }
}

fn git_bytes(args: &[&str], input: Option<&str>) -> Result<Vec<u8>, Problem> {
    let mut child = Command::new("git")
        .args([
            "-c",
            "credential.useHttpPath=true",
            "-c",
            "credential.interactive=false",
            "-c",
            "http.followRedirects=false",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Problem::operation("git_unavailable", "could not start git"))?;
    if let Some(input) = input {
        let mut stdin = child.stdin.take().expect("piped git stdin");
        if stdin.write_all(input.as_bytes()).is_err() {
            let _ = child.wait();
            return Err(Problem::refusal(
                "git_refused",
                "Git did not accept the request",
            ));
        }
    }
    let output = child
        .wait_with_output()
        .map_err(|_| Problem::operation("git_failed", "could not read the Git result"))?;
    if !output.status.success() {
        return Err(Problem::refusal(
            "git_refused",
            "Git refused the operation; check the checkout, remote, and project credential helper",
        ));
    }
    Ok(output.stdout)
}

fn git(args: &[&str], input: Option<&str>) -> Result<String, Problem> {
    String::from_utf8(git_bytes(args, input)?)
        .map_err(|_| Problem::operation("git_failed", "Git returned an unreadable response"))
}

fn ensure_commit(remote: &str, commit: &str) -> Result<(), Problem> {
    validate_head(commit)?;
    if git(&["cat-file", "-e", &format!("{commit}^{{commit}}")], None).is_err() {
        // Fetch the advertised object without moving local refs or FETCH_HEAD.
        git(
            &[
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                "--refmap=",
                "--",
                remote,
                commit,
            ],
            None,
        )?;
    }
    Ok(())
}

fn resume_candidate(remote: &str, head: &str, candidate: &str) -> Result<(), Problem> {
    ensure_commit(remote, candidate)?;
    let actual = git(&["show", "-s", "--format=%T%n%P", candidate], None)?;
    let expected_tree = git(&["rev-parse", &format!("{head}^{{tree}}")], None)?;
    if let Some((tree, parent)) = actual.trim_end().split_once('\n') {
        if tree == expected_tree.trim()
            && validate_head(parent).is_ok()
            && git(&["merge-base", "--is-ancestor", parent, head], None).is_ok()
        {
            return Ok(());
        }
    }
    Err(Problem::refusal(
        "candidate_changed",
        "the server-side candidate does not match the local commit tree and history",
    ))
}

/// Represent a small committed diff using the managed Git changeset format.
fn changeset(main: &str, head: &str, candidate: &str) -> Option<Value> {
    let parent = git(&["merge-base", main, head], None).ok()?;
    let parent = parent.trim();
    validate_head(parent).ok()?;
    let raw = git_bytes(
        &[
            "diff",
            "--raw",
            "-z",
            "--no-renames",
            "--no-abbrev",
            "--no-ext-diff",
            "--no-color",
            "--no-relative",
            "--ignore-submodules=none",
            parent,
            head,
            "--",
        ],
        None,
    )
    .ok()?;
    let mut fields = raw.strip_suffix(&[0])?.split(|byte| *byte == 0);
    let mut edits = Vec::new();
    let mut remaining = MAX_BYTES;
    while let Some(meta) = fields.next() {
        if edits.len() == MAX_FILES {
            return None;
        }
        let path = std::str::from_utf8(fields.next()?).ok()?;
        if !displayed(path, 4096) || path.split('/').count() > 64 {
            return None;
        }
        let meta = std::str::from_utf8(meta).ok()?.strip_prefix(':')?;
        let parts: Vec<_> = meta.split(' ').collect();
        let [old_mode, new_mode, _, oid, status] = parts[..] else {
            return None;
        };
        let edit = match (status, old_mode, new_mode) {
            ("D", "100644" | "100755", "000000") => json!({"op": "delete", "path": path}),
            ("A" | "M", "000000" | "100644" | "100755", "100644" | "100755") => {
                validate_head(oid).ok()?;
                let size = git(&["cat-file", "-s", oid], None).ok()?;
                let size: usize = size.trim().parse().ok()?;
                remaining = remaining.checked_sub(size)?;
                let content = git_bytes(&["cat-file", "blob", oid], None).ok()?;
                if content.len() != size {
                    return None;
                }
                json!({
                    "op": "write", "path": path,
                    "content_base64": STANDARD.encode(content), "executable": new_mode == "100755",
                })
            }
            _ => return None,
        };
        edits.push((path, edit));
    }
    // The server applies edits in order. Use Git for file/directory swaps.
    if edits.iter().any(|(path, _)| {
        edits.iter().any(|(other, _)| {
            other
                .strip_prefix(path)
                .is_some_and(|suffix| suffix.starts_with('/'))
        })
    }) {
        return None;
    }
    let message = git(&["show", "-s", "--format=%B", head], None).ok()?;
    let message = message.trim_end_matches('\n');
    if message.trim().is_empty()
        || message.len() > 4096
        || message.contains('\0')
        || message.lines().any(|line| {
            line.trim_start()
                .to_ascii_lowercase()
                .starts_with("dengel-")
        })
    {
        return None;
    }
    let author = git(&["show", "-s", "--format=%an%x00%ae", head], None).ok()?;
    let (name, email) = author.trim_end_matches('\n').split_once('\0')?;
    // Match dengel-git's Signature::line limits before choosing the write path.
    if [name, email].iter().any(|field| {
        field.is_empty() || field.len() > 200 || field.contains(['<', '>', '\n', '\0'])
    }) {
        return None;
    }
    edits.sort_unstable_by_key(|(path, _)| *path);
    let edits: Vec<_> = edits.into_iter().map(|(_, edit)| edit).collect();
    Some(json!({
        "parent": parent, "ref": candidate, "expected_old": null, "edits": edits,
        "message": message, "author": {"name": name, "email": email},
        "idempotency_key": format!("submit-{head}-{parent}"),
    }))
}

fn git_endpoint(raw: &str) -> Result<Url, Problem> {
    let url = endpoint(raw)?;
    let allowed = match url.host() {
        Some(Host::Domain("git.dengel.dev" | "localhost")) => true,
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    if !allowed || !url.path().ends_with(".git") {
        return Err(Problem::input(
            "the remote must be a Dengel Git URL from the project's Code page",
        ));
    }
    Ok(url)
}

fn displayed(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

pub fn run(
    project: &str,
    remote: &str,
    app: &str,
    session: Option<&str>,
) -> Result<Value, Problem> {
    if !displayed(project, 128)
        || !displayed(app, 40)
        || session.is_some_and(|s| !displayed(s, 200))
        || remote.is_empty()
        || remote.starts_with('-')
    {
        return Err(Problem::input("invalid project, remote, agent, or session"));
    }
    let fetch = git(&["remote", "get-url", "--", remote], None)?;
    let push = git(&["remote", "get-url", "--push", "--", remote], None)?;
    let raw = fetch.trim();
    let repo = git_endpoint(raw)?;
    if raw != push.trim() {
        return Err(Problem::input(
            "the remote must use the same URL for fetch and push",
        ));
    }

    let head = git(&["rev-parse", "--verify", "HEAD^{commit}"], None)?;
    let head = head.trim();
    validate_head(head)?;
    let push_ref = format!("refs/heads/candidate/dengel-{head}");
    let write_ref = format!("refs/heads/candidate/submit/dengel-{head}");
    let refs = git(
        &[
            "ls-remote",
            "--refs",
            "--",
            remote,
            "refs/heads/main",
            &push_ref,
            &write_ref,
        ],
        None,
    )?;
    let read_ref = |name: &str| {
        refs.lines()
            .filter_map(|line| line.split_once('\t'))
            .find_map(|(sha, reference)| (reference == name).then_some(sha))
    };
    let base = read_ref("refs/heads/main")
        .ok_or_else(|| Problem::refusal("no_main", "the Dengel repository has no main branch"))?;
    validate_head(base)?;
    if base.len() != head.len() {
        return Err(Problem::refusal(
            "object_format_mismatch",
            "local and remote Git object formats differ",
        ));
    }
    if head == base {
        return Ok(json!({ "status": "nothing_to_submit" }));
    }
    let pushed = read_ref(&push_ref);
    if pushed.is_some_and(|current| current != head) {
        return Err(Problem::refusal(
            "candidate_changed",
            "the candidate ref points to a different commit",
        ));
    }

    // Resolve the token for the exact repository before publishing a candidate.
    let credentials = git(&["credential", "fill"], Some(&format!("url={repo}\n\n")))?;
    let token = credentials
        .lines()
        .find_map(|line| line.strip_prefix("password="))
        .filter(|token| !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or_else(|| {
            Problem::input("configure a project submit token in the Git credential helper")
        })?;
    let written = read_ref(&write_ref);
    let client = agent();
    let mut server_commit = None;
    if pushed.is_none() {
        let request = if let Some(commit) = written {
            // The write may have succeeded before a lost reply, a main update,
            // or a credential rotation. Finish the proposal for that commit.
            resume_candidate(remote, head, commit)?;
            server_commit = Some(commit.to_owned());
            None
        } else {
            ensure_commit(remote, base)?;
            changeset(base, head, &write_ref)
        };
        if let Some(request) = request {
            let tree = git(&["rev-parse", &format!("{head}^{{tree}}")], None)?;
            let url = format!("{repo}/write/submit");
            match response(
                client
                    .post(&url)
                    .header("Authorization", format!("Bearer {token}"))
                    .send_json(&request),
            ) {
                Ok(answer) => {
                    let commit = answer["commit"].as_str().unwrap_or_default();
                    if commit.len() != head.len()
                        || validate_head(commit).is_err()
                        || answer["ref"] != write_ref
                        || answer["parent"] != request["parent"]
                        || answer["tree"] != tree.trim()
                    {
                        return Err(Problem::operation(
                            "invalid_response",
                            "the server did not confirm the expected candidate",
                        ));
                    }
                    server_commit = Some(commit.to_owned());
                }
                Err(error) if error.status == Some(403) && error.code == "scope_required" => {}
                // A failed response may follow a successful write. Retry with the same key.
                Err(error) => return Err(error),
            }
        }
    }
    let (candidate, candidate_commit, transport) = if let Some(commit) = server_commit {
        (write_ref, commit, "write")
    } else {
        (push_ref, head.to_owned(), "push")
    };
    if transport == "push" && pushed.is_none() {
        // The empty lease means create only. Send the resolved commit even if HEAD moves.
        let lease = format!("--force-with-lease={candidate}:");
        git(
            &["push", &lease, "--", remote, &format!("{head}:{candidate}")],
            None,
        )?;
    }

    let mut url = repo;
    url.path_segments_mut()
        .map_err(|_| Problem::input("invalid Git URL"))?
        .push("propose");
    url.query_pairs_mut().append_pair("project", project);
    let mut body = json!({
        "candidate_ref": candidate,
        "expected_head": candidate_commit,
        "idempotency_key": format!("dengel-submit-{candidate_commit}"),
        "agent": app,
    });
    if let Some(session) = session {
        body["session"] = session.into();
    }
    let proposal = response(
        client
            .post(url.as_str())
            .header("Authorization", format!("Bearer {token}"))
            .send_json(&body),
    )?;
    Ok(
        json!({ "status": "submitted", "candidate_ref": candidate, "candidate_commit": candidate_commit, "transport": transport, "data": proposal }),
    )
}
