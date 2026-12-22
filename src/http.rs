use serde_json::Value;
use std::{env, fs, time::Duration};
use ureq::{Agent, Body};
use url::{Host, Url};

pub const DEFAULT_GATEWAY: &str = "https://api.dengel.dev/v1";

#[derive(Debug)]
pub struct Problem {
    pub code: String,
    pub status: Option<u16>,
    pub message: &'static str,
    pub exit: u8,
}

impl Problem {
    pub fn input(message: &'static str) -> Self {
        Self {
            code: "invalid_input".into(),
            status: None,
            message,
            exit: 1,
        }
    }

    pub fn operation(code: &'static str, message: &'static str) -> Self {
        Self {
            code: code.into(),
            status: None,
            message,
            exit: 1,
        }
    }

    pub fn refusal(code: &'static str, message: &'static str) -> Self {
        Self {
            code: code.into(),
            status: None,
            message,
            exit: 3,
        }
    }
}

pub fn loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(name)) => name == "localhost",
        None => false,
    }
}

pub fn endpoint(raw: &str) -> Result<Url, Problem> {
    let url = Url::parse(raw).map_err(|_| Problem::input("invalid endpoint URL"))?;
    if !(url.scheme() == "https" || url.scheme() == "http" && loopback(&url))
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Problem::input(
            "use an HTTPS endpoint without credentials, a query, or a fragment",
        ));
    }
    Ok(url)
}

fn credential(value: &str) -> Result<&str, Problem> {
    let value = value.trim();
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(Problem::input(
            "credential must be a single non-empty token",
        ));
    }
    Ok(value)
}

pub fn agent() -> Agent {
    Agent::config_builder()
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(45)))
        .build()
        .into()
}

pub fn response(result: Result<ureq::http::Response<Body>, ureq::Error>) -> Result<Value, Problem> {
    let mut response = result.map_err(|_| {
        Problem::operation("transport_failed", "could not reach the Dengel endpoint")
    })?;
    let status = response.status();
    if status.is_redirection() {
        return Err(Problem::operation(
            "redirect_refused",
            "the endpoint redirected the request",
        ));
    }
    // Read bounded JSON. Treat an oversized or malformed success as an operational error.
    let body: Result<Value, _> = response
        .body_mut()
        .with_config()
        .limit(16 * 1024 * 1024)
        .read_json();
    if status.is_success() {
        return body.map_err(|_| {
            Problem::operation(
                "invalid_response",
                "the endpoint did not return readable JSON",
            )
        });
    }
    let body = body.ok();
    let code = body.as_ref().and_then(|body| {
        body["code"]
            .as_str()
            .or_else(|| body["error"]["code"].as_str())
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 80
                    && s.bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            })
            .map(str::to_owned)
    });
    let (fallback, message, exit) = match status.as_u16() {
        401 => (
            "unauthenticated",
            "obtain a fresh credential for this endpoint",
            3,
        ),
        403 => (
            "forbidden",
            "check the credential scope, workspace role, or panel approval requirement",
            3,
        ),
        404 => (
            "not_found",
            "check the resource identifier and active workspace",
            3,
        ),
        409 => ("conflict", "read the latest state before retrying", 3),
        429 => ("rate_limited", "back off before retrying", 3),
        400..=499 => ("request_refused", "the endpoint refused the request", 3),
        _ => (
            "endpoint_failed",
            "the endpoint could not complete the request",
            1,
        ),
    };
    let message = match code.as_deref() {
        Some("conflict") if body.as_ref().is_some_and(|body| {
            body["message"] == "Connect your Linear account before importing sources."
        }) => "Linear imports require a separate read-only Linear grant. Open the Dengel panel to connect Linear and start from your issue.",
        Some("interactive_required") => "a signed-in human must complete this action in the panel",
        Some("checks_not_approved") => {
            "an owner or maintainer must approve repository checks in the panel"
        }
        _ => message,
    };
    Err(Problem {
        code: code.unwrap_or_else(|| fallback.into()),
        status: Some(status.as_u16()),
        message,
        exit,
    })
}

pub struct Gateway {
    base: Url,
    token: String,
    access_token: Option<String>,
    agent: Agent,
}

impl Gateway {
    pub fn base_from_env() -> Result<Url, Problem> {
        let mut base =
            endpoint(&env::var("DENGEL_GATEWAY_URL").unwrap_or_else(|_| DEFAULT_GATEWAY.into()))?;
        if base.path().trim_end_matches('/') != "/v1" {
            return Err(Problem::input("DENGEL_GATEWAY_URL must end in /v1"));
        }
        base.set_path("/v1");
        Ok(base)
    }

    pub fn from_env() -> Result<Self, Problem> {
        let base = Self::base_from_env()?;
        let token = match env::var("DENGEL_GATEWAY_TOKEN") {
            Ok(token) => token,
            Err(env::VarError::NotPresent) => crate::login::token(&base)?,
            Err(_) => {
                return Err(Problem::input(
                    "DENGEL_GATEWAY_TOKEN must be a single token",
                ))
            }
        };
        let token = credential(&token)?.to_owned();
        let access_token = env::var_os("DENGEL_CLOUDFLARE_ACCESS_TOKEN_FILE")
            .map(|path| {
                let contents = fs::read_to_string(path).map_err(|_| {
                    Problem::input("could not read the Cloudflare Access token file")
                })?;
                credential(&contents).map(str::to_owned)
            })
            .transpose()?;
        Ok(Self {
            base,
            token,
            access_token,
            agent: agent(),
        })
    }

    fn url(&self, path: &[&str], query: &[(&str, &str)]) -> Result<Url, Problem> {
        let mut url = self.base.clone();
        for segment in path {
            if segment.is_empty()
                || matches!(*segment, "." | "..")
                || !segment
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
            {
                return Err(Problem::input("invalid resource identifier"));
            }
        }
        url.path_segments_mut()
            .map_err(|_| Problem::input("invalid Gateway URL"))?
            .pop_if_empty()
            .extend(path.iter().copied());
        if !query.is_empty() {
            url.query_pairs_mut().extend_pairs(query.iter().copied());
        }
        Ok(url)
    }

    pub fn get(&self, path: &[&str], query: &[(&str, &str)]) -> Result<Value, Problem> {
        let mut request = self
            .agent
            .get(self.url(path, query)?.as_str())
            .header("Authorization", format!("Bearer {}", self.token));
        if let Some(token) = &self.access_token {
            request = request.header("cf-access-token", token);
        }
        response(request.call())
    }

    pub fn post(&self, path: &[&str], body: &Value) -> Result<Value, Problem> {
        let url = self.url(path, &[])?;
        self.send_json(self.agent.post(url.as_str()), body)
    }

    pub fn patch(&self, path: &[&str], body: &Value) -> Result<Value, Problem> {
        let url = self.url(path, &[])?;
        self.send_json(self.agent.patch(url.as_str()), body)
    }

    fn send_json(
        &self,
        request: ureq::RequestBuilder<ureq::typestate::WithBody>,
        body: &Value,
    ) -> Result<Value, Problem> {
        let mut request = request.header("Authorization", format!("Bearer {}", self.token));
        if let Some(token) = &self.access_token {
            request = request.header("cf-access-token", token);
        }
        response(request.send_json(body))
    }
}
