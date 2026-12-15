use crate::http::{self, Problem};
use ring::{
    digest::{digest, SHA256},
    rand::{SecureRandom, SystemRandom},
};
use serde_json::{json, Value};
use std::{
    env, fs,
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use url::Url;

const PANEL: &str = "https://panel.dengel.dev/";
const REQUEST_LIFETIME: Duration = Duration::from_secs(4 * 60);

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn panel(gateway: &Url) -> Result<Url, Problem> {
    let panel = http::endpoint(&env::var("DENGEL_PANEL_URL").unwrap_or_else(|_| PANEL.into()))?;
    if panel.path() != "/"
        || (panel.as_str() != PANEL
            || gateway.as_str().trim_end_matches('/') != http::DEFAULT_GATEWAY)
            && !(http::loopback(&panel) && http::loopback(gateway))
    {
        return Err(Problem::input(
            "browser login is available for hosted Dengel or a paired local panel and Gateway",
        ));
    }
    Ok(panel)
}

fn credential_path() -> Result<PathBuf, Problem> {
    let directory = env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .filter(|path| path.is_absolute())
        .ok_or_else(|| Problem::input("set an absolute HOME or XDG_CONFIG_HOME"))?;
    Ok(directory.join("dengel/login.json"))
}

fn credential_error() -> Problem {
    Problem::operation(
        "credential_file",
        "could not read or write the private CLI login file",
    )
}

fn read(path: &Path) -> Result<Option<Value>, Problem> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.permissions().mode() & 0o077 == 0 => {
            let bytes = fs::read(path).map_err(|_| credential_error())?;
            serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|_| credential_error())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        _ => Err(credential_error()),
    }
}

fn save(path: &Path, data: &Value, suffix: &str) -> Result<(), Problem> {
    let directory = path.parent().expect("login file has a directory");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)
        .map_err(|_| credential_error())?;
    let temporary = directory.join(format!("login-{suffix}.tmp"));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|_| credential_error())?;
    let result = file
        .write_all(data.to_string().as_bytes())
        .and_then(|_| file.sync_all())
        .and_then(|_| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result.map_err(|_| credential_error())
}

fn exchange(panel: &Url, data: &Value, revoke: bool) -> Result<Option<String>, Problem> {
    let url = panel
        .join("api/panel/cli-login")
        .expect("static exchange path");
    let body = json!({ "verifier": data["verifier"], "deadline": data["deadline"] });
    let agent = http::agent();
    if revoke {
        let response = agent
            .delete(url.as_str())
            .force_send_body()
            .send_json(&body)
            .map_err(|_| Problem::operation("transport_failed", "could not reach the panel"))?;
        if matches!(response.status().as_u16(), 204 | 401) {
            return Ok(None);
        }
        return Err(Problem::operation(
            "logout_failed",
            "the panel could not revoke this login",
        ));
    }
    let response = agent.post(url.as_str()).send_json(&body);
    if response
        .as_ref()
        .is_ok_and(|value| value.status().as_u16() == 202)
    {
        return Ok(None);
    }
    let value = http::response(response)?;
    value["token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .map(|token| Some(token.into()))
        .ok_or_else(|| {
            Problem::operation(
                "invalid_response",
                "the panel did not return a Gateway token",
            )
        })
}

pub fn token(gateway: &Url) -> Result<String, Problem> {
    let data = read(&credential_path()?)?.ok_or_else(|| {
        Problem::input("run dengel login or set DENGEL_GATEWAY_TOKEN for this workspace")
    })?;
    let panel = panel(gateway)?;
    if data["panel"] != panel.as_str() || data["gateway"] != gateway.as_str() {
        return Err(Problem::input(
            "the saved login belongs to a different Dengel endpoint",
        ));
    }
    exchange(&panel, &data, false)
        .map_err(|problem| {
            if problem.status == Some(401) {
                Problem::refusal("login_expired", "run dengel login again")
            } else {
                problem
            }
        })?
        .ok_or_else(|| Problem::refusal("login_expired", "run dengel login again"))
}

pub fn logout(gateway: &Url) -> Result<Value, Problem> {
    let path = credential_path()?;
    if let Some(data) = read(&path)? {
        let panel = panel(gateway)?;
        if data["panel"] != panel.as_str() || data["gateway"] != gateway.as_str() {
            return Err(Problem::input(
                "the saved login belongs to a different Dengel endpoint",
            ));
        }
        exchange(&panel, &data, true)?;
        fs::remove_file(path).map_err(|_| credential_error())?;
    }
    Ok(json!({ "status": "logged_out" }))
}

pub(crate) fn open_browser(url: &Url) -> io::Result<()> {
    let command = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut child = Command::new(command)
        .arg(url.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

pub fn login(gateway: &Url, no_browser: bool) -> Result<Value, Problem> {
    let panel = panel(gateway)?;
    let path = credential_path()?;
    let previous = read(&path)?;
    if previous.as_ref().is_some_and(|saved| {
        saved["panel"] != panel.as_str() || saved["gateway"] != gateway.as_str()
    }) {
        return Err(Problem::input(
            "the saved login belongs to a different Dengel endpoint",
        ));
    }
    let mut random = [0; 32];
    SystemRandom::new().fill(&mut random).map_err(|_| {
        Problem::operation("random_failed", "could not generate a secure login request")
    })?;
    let verifier = hex(&random);
    let deadline = (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        + REQUEST_LIFETIME)
        .as_millis()
        .to_string();
    let challenge = hex(digest(&SHA256, format!("{deadline}:{verifier}").as_bytes()).as_ref());
    let data = json!({
        "verifier": verifier, "deadline": deadline,
        "panel": panel.as_str(), "gateway": gateway.as_str(),
    });

    let mut url = panel.join("cli/authorize").expect("static approval path");
    url.query_pairs_mut()
        .append_pair("challenge", &challenge)
        .append_pair("deadline", &deadline);
    eprintln!("Approve your workspace at {url}");
    eprintln!(
        "Confirm this code in the browser: {}",
        challenge[..8].to_ascii_uppercase()
    );
    if !no_browser {
        let _ = open_browser(&url);
    }

    let started = std::time::Instant::now();
    while started.elapsed() < REQUEST_LIFETIME {
        if exchange(&panel, &data, false)?.is_some() {
            if let Err(error) = save(&path, &data, &challenge[..16]) {
                let _ = exchange(&panel, &data, true);
                return Err(error);
            }
            if let Some(previous) = &previous {
                if exchange(&panel, previous, true).is_err() {
                    eprintln!("Could not revoke the previous login. Signing out of its browser session revokes it.");
                }
            }
            return Ok(json!({ "status": "logged_in" }));
        }
        thread::sleep(Duration::from_secs(5));
    }
    Err(Problem::refusal(
        "login_expired",
        "the approval expired; run dengel login again",
    ))
}
