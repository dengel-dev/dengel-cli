//! Read-only local inventory and opt-in private Guard comparisons.
//! The manifest digest identifies the visible edits relative to the chosen
//! commit. It is not a Git tree ID, a verified snapshot or spending authority.
use crate::http::Problem;
use ring::digest::{digest, SHA256};
use serde_json::{json, Value};
use std::{
    fs,
    io::{Read, Write},
    path::Path,
    process::{Command, Stdio},
};

const MAX_FILES: usize = 50;
const MAX_BYTES: usize = 1024 * 1024;
const MAX_LIST: u64 = 8 * 1024 * 1024;

#[derive(clap::Subcommand)]
pub enum Action {
    /// Compare local edits with approved Guard checks, or inspect with --dry-run.
    Preflight {
        /// Inspect locally without uploading.
        #[arg(long, conflicts_with = "project")]
        dry_run: bool,
        /// Connected project to compare against.
        #[arg(long)]
        project: Option<String>,
        /// Include this untracked file (repeatable).
        #[arg(long = "include")]
        include: Vec<String>,
        /// Read an existing preflight.
        #[arg(long, conflicts_with = "cancel")]
        run: Option<String>,
        /// Cancel an existing preflight.
        #[arg(long)]
        cancel: Option<String>,
        /// Local base commit or ancestor ref. No fetch is performed.
        #[arg(long, default_value = "HEAD")]
        base: String,
    },
}

fn refuse(message: &'static str) -> Problem {
    Problem::refusal("preflight_refused", message)
}

fn git(args: &[&str]) -> Result<String, Problem> {
    git_input(args, None)
}

fn git_input(args: &[&str], input: Option<Vec<u8>>) -> Result<String, Problem> {
    let data = git_bytes(args, input, MAX_LIST)?;
    String::from_utf8(data).map_err(|_| refuse("non-UTF-8 Git paths are unsupported"))
}

fn git_bytes(args: &[&str], input: Option<Vec<u8>>, limit: u64) -> Result<Vec<u8>, Problem> {
    let mut child = Command::new("git")
        .args(["--no-optional-locks", "-c", "core.fsmonitor=false"])
        // An identical file with stale stat data can still make git diff
        // rewrite the index, even with optional locks disabled.
        .args(["-c", "diff.autoRefreshIndex=false"])
        .args(args)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|_| Problem::operation("git_unavailable", "could not start Git"))?;
    // Drain stdout while streaming file names to avoid filling either pipe.
    let writer = input.map(|bytes| {
        let mut stdin = child.stdin.take().expect("piped stdin");
        std::thread::spawn(move || stdin.write_all(&bytes))
    });
    let mut data = Vec::new();
    let result = child
        .stdout
        .take()
        .unwrap()
        .take(limit + 1)
        .read_to_end(&mut data);
    if result.is_err() || data.len() as u64 > limit {
        let _ = child.kill();
    }
    let status = child.wait();
    if writer.is_some_and(|w| !matches!(w.join(), Ok(Ok(())))) {
        return Err(refuse("Git could not inspect file attributes"));
    }
    if result.is_err() || data.len() as u64 > limit {
        return Err(refuse("Git output unavailable or exceeds the size limit"));
    }
    if !status.is_ok_and(|s| s.success()) {
        return Err(refuse(
            "use a Git working tree and a locally available ancestor as the base",
        ));
    }
    Ok(data)
}

fn sha256(data: &[u8]) -> String {
    hex_digest(digest(&SHA256, data))
}

fn hex_digest(hash: ring::digest::Digest) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(hash.as_ref().len() * 2);
    for b in hash.as_ref() {
        write!(out, "{b:02x}").expect("write to string");
    }
    out
}

fn regular_file(name: &str) -> Result<fs::File, Problem> {
    let path = Path::new(name);
    let changed = || refuse("file changed or is unreadable, retry the dry run");
    for parent in path
        .parent()
        .into_iter()
        .flat_map(Path::ancestors)
        .filter(|p| !p.as_os_str().is_empty())
    {
        if !fs::symlink_metadata(parent)
            .map_err(|_| changed())?
            .is_dir()
        {
            return Err(refuse("symlinked paths are unsupported"));
        }
    }
    if !fs::symlink_metadata(path).map_err(|_| changed())?.is_file() {
        return Err(refuse("only regular text files are supported"));
    }
    fs::File::open(path).map_err(|_| changed())
}

// With diff.autoRefreshIndex disabled, stat-only changes can appear in
// raw diff output. Check raw blob identity before applying edit limits.
// Match the hash algorithm of the existing Git object name.
fn restored(name: &str, old: &str, remaining: &mut u64) -> Result<bool, Problem> {
    let changed = || refuse("file changed or is unreadable, retry the dry run");
    let file = regular_file(name)?;
    let len = file.metadata().map_err(|_| changed())?.len();
    *remaining = remaining
        .checked_sub(len)
        .ok_or_else(|| refuse("modified files exceed the snapshot limit"))?;
    let algorithm = match old.len() {
        40 => &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
        64 => &ring::digest::SHA256,
        _ => return Err(refuse("invalid Git object id")),
    };
    let mut hash = ring::digest::Context::new(algorithm);
    hash.update(format!("blob {len}\0").as_bytes());
    let mut reader = file.take(len + 1);
    let mut buffer = [0; 65536];
    loop {
        let n = reader.read(&mut buffer).map_err(|_| changed())?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
    }
    if reader.limit() != 1 {
        return Err(changed());
    }
    Ok(hex_digest(hash.finish()) == old)
}

fn read_text(name: &str, remaining: usize) -> Result<Vec<u8>, Problem> {
    let changed = || refuse("file changed or is unreadable, retry the dry run");
    let mut bytes = Vec::new();
    regular_file(name)?
        .take(remaining as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| changed())?;
    if bytes.len() > remaining {
        return Err(refuse("changed content exceeds 1 MiB"));
    }
    if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
        return Err(refuse("binary or non-UTF-8 contents are unsupported"));
    }
    Ok(bytes)
}

// A raw Git diff can run an external clean filter even with --no-ext-diff.
// Check tracked paths first, including unmodified paths Git may refresh.
fn validate_index() -> Result<(), Problem> {
    let entries = git(&["ls-files", "-v", "--stage", "-z"])?;
    let mut names = Vec::new();
    let mut count = 0;
    for entry in entries.split_terminator('\0') {
        let (header, name) = entry
            .split_once('\t')
            .ok_or_else(|| refuse("invalid Git index"))?;
        if !header.starts_with("H ") || !header.ends_with(" 0") || header.starts_with("H 160000 ") {
            return Err(refuse(
                "conflicts, submodules, sparse or assume-unchanged entries are unsupported",
            ));
        }
        names.extend_from_slice(name.as_bytes());
        names.push(0);
        count += 1;
    }
    let attrs = git_input(&["check-attr", "-z", "--stdin", "filter"], Some(names))?;
    let mut fields = attrs.split_terminator('\0');
    for _ in 0..count {
        if fields.next().is_none()
            || fields.next() != Some("filter")
            || !matches!(fields.next(), Some("unspecified" | "unset"))
        {
            return Err(refuse(
                "custom Git filters are unsupported for a local dry run",
            ));
        }
    }
    if fields.next().is_some() {
        return Err(refuse("unexpected Git attribute output"));
    }
    Ok(())
}

fn inventory(base: &str) -> Result<Value, Problem> {
    if git(&["rev-parse", "--show-prefix"])? != "\n" {
        return Err(refuse("run Guard Preflight from the repository root"));
    }
    let base = git(&[
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{base}^{{commit}}"),
    ])?;
    let base = base.trim();
    crate::submit::validate_head(base)?;
    git(&["merge-base", "--is-ancestor", base, "HEAD"])?;
    validate_index()?;
    let others = git(&["ls-files", "--others", "--exclude-standard", "-z"])?;
    let excluded: Vec<_> = others.split_terminator('\0').collect();
    let raw = git(&[
        "diff",
        "--raw",
        "--no-color",
        "--no-abbrev",
        "--no-ext-diff",
        "--no-textconv",
        "--find-renames",
        "--ignore-submodules=none",
        "-z",
        base,
        "--",
    ])?;
    let mut records = raw.split_terminator('\0');
    let mut files = Vec::new();
    let mut total = 0;
    let mut scan_remaining = 64 * 1024 * 1024;
    while let Some(header) = records.next() {
        let parts: Vec<_> = header.split_ascii_whitespace().collect();
        let [before, after, old, _, status] = parts.as_slice() else {
            return Err(refuse("unexpected Git diff format"));
        };
        let before = before.trim_start_matches(':');
        let (op, mode) = match (before, *after, *status) {
            ("000000", m @ ("100644" | "100755"), "A") => ("add", m),
            (m @ ("100644" | "100755"), "000000", "D") => ("delete", m),
            (m @ ("100644" | "100755"), n, "M") if m == n => ("modify", m),
            _ => {
                return Err(refuse(
                    "renames, mode changes, symlinks and submodules are unsupported",
                ))
            }
        };
        let name = records.next().ok_or_else(|| refuse("missing Git path"))?;
        if name.chars().any(char::is_control)
            || name.contains('\\')
            || name
                .split('/')
                .any(|p| matches!(p, "" | "." | ".." | ".git"))
        {
            return Err(refuse("unsafe Git path"));
        }
        if op == "modify" && restored(name, old, &mut scan_remaining)? {
            continue;
        }
        if files.len() == MAX_FILES {
            return Err(refuse("more than 50 changed files"));
        }
        let leaf = name.rsplit('/').next().unwrap().to_ascii_lowercase();
        if leaf == ".env"
            || leaf.starts_with(".env.")
            || leaf.ends_with(".pem")
            || leaf.ends_with(".key")
            || matches!(
                leaf.as_str(),
                ".npmrc" | ".netrc" | "id_rsa" | "id_ed25519" | "credentials"
            )
        {
            return Err(refuse("potentially sensitive file in changed paths"));
        }
        let (size, content) = if op == "delete" {
            if !matches!(fs::symlink_metadata(name), Err(e) if e.kind()==std::io::ErrorKind::NotFound)
            {
                return Err(refuse("deleted path still present in the working tree"));
            }
            (0, None)
        } else {
            let bytes = read_text(name, MAX_BYTES - total)?;
            (bytes.len(), Some(sha256(&bytes)))
        };
        total += size;
        files.push(json!({
            "path": name,
            "operation": op,
            "mode": mode,
            "old_blob": old,
            "bytes": size,
            "sha256": content,
        }));
    }
    files.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    let manifest = serde_json::to_vec(&("guard-local-manifest-v1", base, &files)).unwrap();
    Ok(json!({
        "base": base,
        "files": files,
        "bytes": total,
        "excluded_untracked": excluded,
        "manifest_sha256": sha256(&manifest),
        "dry_run": true,
        "uploaded": false,
        "checks_run": 0,
    }))
}

pub fn print(value: &Value) {
    if value.get("data").is_some() {
        println!("Guard Preflight {}", value["data"]["id"]);
        println!("State: {}", value["data"]["state"]);
        if !value["data"]["coverage"].is_null() {
            println!(
                "Coverage: {}",
                serde_json::to_string_pretty(&value["data"]["coverage"]).unwrap()
            );
        }
        return;
    }
    println!("Guard Preflight dry run. No upload or checks performed.");
    println!("Base {}", value["base"].as_str().unwrap());
    for file in value["files"].as_array().unwrap() {
        println!(
            "  {} {} ({} bytes)",
            file["operation"].as_str().unwrap(),
            file["path"],
            file["bytes"]
        );
    }
    for path in value["excluded_untracked"].as_array().unwrap() {
        println!("  excluded untracked {path}");
    }
    println!("Manifest {}", value["manifest_sha256"].as_str().unwrap());
}

// An expired replay may retain only the request ID. Never attribute a
// queued attempt or a completed result to a different snapshot.
fn check_snapshot(data: &Value, request: &Value) -> Result<(), Problem> {
    if matches!(
        data["state"].as_str(),
        Some("queued" | "running" | "completed")
    ) && ["base", "revision", "tree"]
        .iter()
        .any(|&key| data[key] != request[key])
    {
        return Err(Problem::operation(
            "invalid_response",
            "preflight snapshot changed",
        ));
    }
    Ok(())
}

fn coverage_status_code(data: &Value) -> u8 {
    if data["state"] != "completed" {
        return 2;
    }
    let c = &data["coverage"];
    if c["regressions"].as_u64().is_some_and(|n| n > 0) {
        return 1;
    }
    let count = |key| c[key].as_u64();
    let Some(approved) = count("approved") else {
        return 2;
    };
    if (1..=5).contains(&approved)
        && count("attempted") == Some(approved)
        && count("conclusive") == Some(approved)
        && count("passed") == Some(approved)
        && count("regressions") == Some(0)
        && count("baseline_failed") == Some(0)
        && count("inconclusive") == Some(0)
        && c["cases"].as_object().is_some_and(|cases| {
            cases.len() as u64 == approved
                && cases
                    .iter()
                    .all(|(id, result)| valid_hex(id, 64) && result == "passed")
        })
    {
        0
    } else {
        2
    }
}

fn valid_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn safe_path(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('\\')
        && !name.chars().any(char::is_control)
        && !name
            .split('/')
            .any(|p| matches!(p, "" | "." | ".." | ".git"))
        && !{
            let leaf = name.rsplit('/').next().unwrap().to_ascii_lowercase();
            leaf == ".env"
                || leaf.starts_with(".env.")
                || leaf.ends_with(".pem")
                || leaf.ends_with(".key")
                || matches!(
                    leaf.as_str(),
                    ".npmrc" | ".netrc" | "id_rsa" | "id_ed25519" | "credentials"
                )
        }
}

// Recognize only explicit GitHub remotes. Never send credentials embedded in a URL.
fn github_repository(remote: &str) -> Option<String> {
    let path = if let Some(path) = remote.strip_prefix("git@github.com:") {
        path
    } else {
        let url = url::Url::parse(remote).ok()?;
        if url.host_str() != Some("github.com")
            || !matches!(url.scheme(), "https" | "ssh")
            || !url.username().is_empty() && !(url.scheme() == "ssh" && url.username() == "git")
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.port().is_some()
        {
            return None;
        }
        // Keep the parsed URL alive through extraction.
        return repository_path(url.path().trim_start_matches('/'));
    };
    repository_path(path)
}

fn repository_path(path: &str) -> Option<String> {
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    if [owner, repo].iter().any(|s| {
        s.is_empty()
            || !s
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            || matches!(*s, "." | "..")
    }) {
        return None;
    }
    Some(path.to_ascii_lowercase())
}

fn reject_secrets(bytes: &[u8]) -> Result<(), Problem> {
    let text = std::str::from_utf8(bytes).map_err(|_| refuse("non-text content"))?;
    if [
        "github_pat_",
        "ghp_",
        "gho_",
        "ghs_",
        "AKIA",
        "sk-proj-",
        "sk_live_",
        // This suffix covers the generic, RSA, EC and OpenSSH PEM headers.
        "PRIVATE KEY-----",
    ]
    .iter()
    .any(|marker| text.contains(marker))
    {
        return Err(refuse("potential credential in changed content"));
    }
    Ok(())
}

fn tree_digest(files: &std::collections::BTreeMap<String, (bool, Vec<u8>)>) -> String {
    fn field(out: &mut Vec<u8>, bytes: &[u8]) {
        out.extend_from_slice(format!("{:x}:", bytes.len()).as_bytes());
        out.extend_from_slice(bytes);
    }
    let mut bytes = Vec::new();
    field(&mut bytes, b"hypercoder-runner-tree-v1");
    for (path, (executable, content)) in files {
        field(&mut bytes, path.as_bytes());
        field(&mut bytes, if *executable { b"x" } else { b"-" });
        field(&mut bytes, content);
    }
    sha256(&bytes)
}

fn snapshot(base: &str, include: &[String]) -> Result<(Value, String), Problem> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use std::collections::BTreeMap;
    let manifest = inventory(base)?;
    let listing = git(&["ls-tree", "-r", "-z", "--full-tree", base])?;
    let mut files = BTreeMap::new();
    let mut blobs = BTreeMap::new();
    let mut objects = Vec::new();
    let mut request = Vec::new();
    for entry in listing.split_terminator('\0') {
        let (header, path) = entry
            .split_once('\t')
            .ok_or_else(|| refuse("invalid base tree"))?;
        let parts: Vec<_> = header.split_ascii_whitespace().collect();
        let [mode, kind, oid] = parts.as_slice() else {
            return Err(refuse("invalid base tree"));
        };
        if !matches!(*mode, "100644" | "100755") || *kind != "blob" || !valid_hex(oid, base.len()) {
            return Err(refuse("base symlinks and submodules are unsupported"));
        }
        request.extend_from_slice(oid.as_bytes());
        request.push(b'\n');
        objects.push((path.to_owned(), *mode == "100755", (*oid).to_owned()));
    }
    let raw = git_bytes(&["cat-file", "--batch"], Some(request), 64 * 1024 * 1024)?;
    let mut remaining = raw.as_slice();
    for (path, executable, oid) in objects {
        let newline = remaining
            .iter()
            .position(|b| *b == b'\n')
            .ok_or_else(|| refuse("invalid blob response"))?;
        let header = std::str::from_utf8(&remaining[..newline])
            .map_err(|_| refuse("invalid blob response"))?;
        let parts: Vec<_> = header.split_ascii_whitespace().collect();
        let [actual, kind, size] = parts.as_slice() else {
            return Err(refuse("invalid blob response"));
        };
        if *actual != oid || *kind != "blob" {
            return Err(refuse("invalid blob identity"));
        }
        let size: usize = size.parse().map_err(|_| refuse("invalid blob size"))?;
        remaining = &remaining[newline + 1..];
        if size >= remaining.len() || remaining[size] != b'\n' {
            return Err(refuse("invalid blob size"));
        }
        files.insert(path.clone(), (executable, remaining[..size].to_vec()));
        blobs.insert(path, oid);
        remaining = &remaining[size + 1..];
    }
    if !remaining.is_empty() {
        return Err(refuse("unexpected blob response"));
    }
    let mut edits = BTreeMap::new();
    for file in manifest["files"].as_array().unwrap() {
        let path = file["path"].as_str().unwrap();
        if !safe_path(path) || file["mode"] != "100644" {
            return Err(refuse("unsafe path or executable change"));
        }
        let old = blobs.get(path).cloned();
        let content = if file["operation"] == "delete" {
            files.remove(path);
            None
        } else {
            let bytes = read_text(path, MAX_BYTES)?;
            reject_secrets(&bytes)?;
            let encoded = STANDARD.encode(&bytes);
            files.insert(path.to_owned(), (false, bytes));
            Some(encoded)
        };
        edits.insert(
            path.to_owned(),
            json!({"path":path,"old_blob":old,"content":content}),
        );
    }
    let untracked = manifest["excluded_untracked"].as_array().unwrap();
    let mut total: usize = manifest["bytes"].as_u64().unwrap() as usize;
    for path in include {
        if !safe_path(path) || !untracked.iter().any(|p| p == path) || edits.contains_key(path) {
            return Err(refuse(
                "included path must be a unique, unignored untracked file",
            ));
        }
        let bytes = read_text(path, MAX_BYTES - total)?;
        total += bytes.len();
        reject_secrets(&bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if fs::metadata(path)
                .map_err(|_| refuse("file changed"))?
                .permissions()
                .mode()
                & 0o100
                != 0
            {
                return Err(refuse("executable additions are unsupported"));
            }
        }
        files.insert(path.clone(), (false, bytes.clone()));
        edits.insert(
            path.clone(),
            json!({"path":path,"old_blob":null,"content":STANDARD.encode(bytes)}),
        );
    }
    if edits.len() > MAX_FILES {
        return Err(refuse("more than 50 changed files"));
    }
    let tree = tree_digest(&files);
    Ok((
        json!({"edits":edits.into_values().collect::<Vec<_>>(),"tree":tree}),
        tree,
    ))
}

pub fn execute(action: Action) -> Result<(Value, u8, bool), Problem> {
    let dry = matches!(&action, Action::Preflight { dry_run: true, .. });
    execute_inner(action).map_err(|mut error| {
        if !dry {
            error.exit = 3;
        }
        error
    })
}

// A status read includes a live target check. Count that time towards the
// interval, avoid overlapping requests, and back off for long-running jobs.
fn poll_delay(
    elapsed: std::time::Duration,
    previous_read: std::time::Duration,
) -> std::time::Duration {
    use std::time::Duration;
    // Keep the faster cadence through the usual execution and result window.
    if elapsed >= Duration::from_secs(45) {
        return Duration::from_secs(4);
    }
    Duration::from_millis(2500)
        .saturating_sub(previous_read)
        .max(Duration::from_millis(500))
}

fn execute_inner(action: Action) -> Result<(Value, u8, bool), Problem> {
    use crate::http::Gateway;
    use std::time::{Duration, Instant};
    let Action::Preflight {
        dry_run,
        project,
        include,
        run,
        cancel,
        base,
    } = action;
    if dry_run {
        if run.is_some() || cancel.is_some() || !include.is_empty() {
            return Err(Problem::input(
                "dry run cannot read, cancel or upload a run",
            ));
        }
        let first = inventory(&base)?;
        if first != inventory(&base)? {
            return Err(refuse("checkout changed during capture"));
        }
        return Ok((first, 0, false));
    }
    let project = project.ok_or_else(|| Problem::input("provide --project or --dry-run"))?;
    let gateway = Gateway::from_env()?;
    let prefix = ["github", "guard", "projects", &project, "preflights"];
    if let Some(id) = run.as_ref().or(cancel.as_ref()) {
        if !include.is_empty() {
            return Err(Problem::input(
                "cannot include files when reading or cancelling",
            ));
        }
        let value = if cancel.is_some() {
            gateway.post(
                &[
                    prefix[0], prefix[1], prefix[2], prefix[3], prefix[4], id, "cancel",
                ],
                &json!({}),
            )?
        } else {
            gateway.get(
                &[prefix[0], prefix[1], prefix[2], prefix[3], prefix[4], id],
                &[],
            )?
        };
        if value["data"]["id"] != *id {
            return Err(Problem::operation(
                "invalid_response",
                "preflight identity changed",
            ));
        }
        let exit = coverage_status_code(&value["data"]);
        return Ok((value, exit, false));
    }
    let context = gateway.get(
        &[
            "github",
            "guard",
            "projects",
            &project,
            "preflights",
            "context",
        ],
        &[],
    )?;
    let data = &context["data"];
    let base = data["base"]
        .as_str()
        .filter(|s| valid_hex(s, 40))
        .ok_or_else(|| refuse("invalid preflight base"))?;
    let revision = data["revision"]
        .as_str()
        .filter(|s| valid_hex(s, 64))
        .ok_or_else(|| refuse("invalid approval revision"))?;
    let repository = data["repository"]
        .as_str()
        .and_then(repository_path)
        .ok_or_else(|| refuse("invalid connected repository"))?;
    let origin = git(&["remote", "get-url", "origin"])?;
    if github_repository(origin.trim()) != Some(repository.clone()) {
        return Err(refuse(
            "origin does not match the connected GitHub repository",
        ));
    }
    if git(&["merge-base", "--is-ancestor", base, "HEAD"]).is_err() {
        return Err(refuse(
            "target base is not a local ancestor; fetch and refresh the checkout explicitly",
        ));
    }
    let (capture, _) = snapshot(base, &include)?;
    let (again, _) = snapshot(base, &include)?;
    if capture != again {
        return Err(refuse("checkout changed during capture, retry"));
    }
    let mut body = json!({"base":base,"revision":revision,"repository":repository,
        "tree":capture["tree"],"edits":capture["edits"]});
    // A distinct invocation can retry a cancelled or expired snapshot. An
    // HTTP replay of this body still refers to exactly the same submission.
    use ring::rand::{SecureRandom, SystemRandom};
    let mut nonce = [0u8; 32];
    SystemRandom::new().fill(&mut nonce).map_err(|_| {
        Problem::operation("preflight_unavailable", "cannot identify this submission")
    })?;
    let key = sha256(&nonce);
    body["idempotency_key"] = json!(key);
    let mut value = gateway.post(&prefix, &body)?;
    check_snapshot(&value["data"], &body)?;
    let id = value["data"]["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| Problem::operation("invalid_response", "missing preflight ID"))?
        .to_owned();
    let started = Instant::now();
    let deadline = started + Duration::from_secs(240);
    let mut previous_read = Duration::ZERO;
    while matches!(value["data"]["state"].as_str(), Some("queued" | "running")) {
        let delay = poll_delay(started.elapsed(), previous_read);
        if delay >= deadline.saturating_duration_since(Instant::now()) {
            break;
        }
        std::thread::sleep(delay);
        let reading = Instant::now();
        if reading >= deadline {
            break;
        }
        value = gateway.get(
            &[prefix[0], prefix[1], prefix[2], prefix[3], prefix[4], &id],
            &[],
        )?;
        previous_read = reading.elapsed();
        check_snapshot(&value["data"], &body)?;
        if value["data"]["id"] != id {
            return Err(Problem::operation(
                "invalid_response",
                "preflight identity changed",
            ));
        }
    }
    let exit = coverage_status_code(&value["data"]);
    Ok((value, exit, false))
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    #[test]
    fn rejects_all_supported_private_key_headers() {
        for kind in ["", "RSA ", "EC ", "OPENSSH "] {
            let header = ["-----", "BEGIN ", kind, "PRIVATE KEY", "-----"].concat();
            assert!(reject_secrets(header.as_bytes()).is_err());
        }
        assert!(reject_secrets(b"ordinary text").is_ok());
    }

    #[test]
    fn restored_uses_the_native_git_hash() {
        let path = std::env::temp_dir().join(format!(
            "dengel-preflight-hash-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, b"abc").unwrap();
        let path = path.canonicalize().unwrap();
        let name = path.to_str().unwrap();
        let sha1 = hex_digest(digest(
            &ring::digest::SHA1_FOR_LEGACY_USE_ONLY,
            b"blob 3\0abc",
        ));
        let sha256 = hex_digest(digest(&SHA256, b"blob 3\0abc"));
        assert!(restored(name, &sha1, &mut 3).unwrap());
        assert!(restored(name, &sha256, &mut 3).unwrap());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn polling_counts_live_checks_and_backs_off_without_busy_looping() {
        use std::time::Duration;
        let ms = Duration::from_millis;
        assert_eq!(poll_delay(ms(0), ms(0)), ms(2500));
        assert_eq!(poll_delay(ms(5000), ms(1350)), ms(1150));
        assert_eq!(poll_delay(ms(20000), ms(4500)), ms(500));
        assert_eq!(poll_delay(ms(44999), ms(1350)), ms(1150));
        assert_eq!(poll_delay(ms(44999), ms(4500)), ms(500));
        assert_eq!(poll_delay(ms(45000), ms(4500)), ms(4000));
        assert_eq!(poll_delay(ms(45001), ms(0)), ms(4000));
    }

    #[test]
    fn submitted_snapshot_cannot_be_substituted_during_polling() {
        let request =
            json!({"base":"a".repeat(40),"revision":"b".repeat(64),"tree":"c".repeat(64)});
        for status in ["queued", "running", "completed"] {
            let mut data = request.clone();
            data["state"] = json!(status);
            assert!(check_snapshot(&data, &request).is_ok());
            for key in ["tree", "base", "revision"] {
                let mut other = data.clone();
                other[key] = json!("d".repeat(64));
                assert!(check_snapshot(&other, &request).is_err());
                other.as_object_mut().unwrap().remove(key);
                assert!(check_snapshot(&other, &request).is_err());
            }
        }
        assert!(check_snapshot(&json!({"state":"expired"}), &request).is_ok());
    }

    #[test]
    fn coverage_requires_complete_evidence() {
        let first = "a".repeat(64);
        let mut complete = json!({"state":"completed","coverage":{"approved":2,"attempted":2,"conclusive":2,
            "passed":2,"regressions":0,"baseline_failed":0,"inconclusive":0,
            "cases":{(first.clone()):"passed", ("b".repeat(64)):"passed"}}});
        assert_eq!(coverage_status_code(&complete), 0);
        complete["coverage"]["cases"][&first] = json!("unverified");
        assert_eq!(coverage_status_code(&complete), 2);
        complete["coverage"]["cases"]
            .as_object_mut()
            .unwrap()
            .remove(&first);
        assert_eq!(coverage_status_code(&complete), 2);
        assert_eq!(
            coverage_status_code(
                &json!({"state":"completed","coverage":{"approved":2,"regressions":1,"inconclusive":1}})
            ),
            1
        );
        assert_eq!(
            coverage_status_code(
                &json!({"state":"completed","coverage":{"approved":0,"attempted":0,"conclusive":0,"passed":0,"regressions":0,"baseline_failed":0,"inconclusive":0}})
            ),
            2
        );
        assert_eq!(
            coverage_status_code(&json!({"state":"stale","coverage":null})),
            2
        );
    }
}
