// Copyright 2026 Randi Apriansyah
// SPDX-License-Identifier: Apache-2.0

//! Browser login (sequence step 3) and the stored credential.
//!
//! The CLI listens on a random loopback port, opens the backend's sign-in page in the browser,
//! and waits for the redirect to `http://127.0.0.1:<port>/callback?code&state`. It checks
//! `state`, then trades the code plus its PKCE verifier for a token (RFC 7636, RFC 8252). The
//! token is saved per backend URL in `credentials.json`, readable only by the user.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use valerie_types::CliTokenRequest;

use crate::client::Client;

/// How long the browser has to complete the sign-in.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MAX_REQUEST_HEAD: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Credential {
    pub token: String,
    pub email: String,
    pub name: String,
    pub expires_at: Timestamp,
}

/// `credentials.json`: one credential per backend URL.
#[derive(Debug, Default, Serialize, Deserialize)]
struct CredentialFile {
    #[serde(default)]
    backends: BTreeMap<String, Credential>,
}

pub struct Credentials {
    path: PathBuf,
}

impl Credentials {
    pub fn new(config_dir: &Path) -> Self {
        Self {
            path: config_dir.join("credentials.json"),
        }
    }

    fn read(&self) -> CredentialFile {
        match std::fs::read_to_string(&self.path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
                eprintln!("warning: ignoring {}: {e}", self.path.display());
                CredentialFile::default()
            }),
            Err(_) => CredentialFile::default(),
        }
    }

    /// Written to a temporary file created with mode 0600, then renamed into place.
    fn write(&self, file: &CredentialFile) -> anyhow::Result<()> {
        let dir = self
            .path
            .parent()
            .context("credentials path has no parent")?;
        std::fs::create_dir_all(dir)?;
        let tmp = self.path.with_extension("json.tmp");
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp)
            .with_context(|| format!("writing {}", tmp.display()))?;
        f.write_all(serde_json::to_string_pretty(file)?.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    /// The unexpired credential for `backend`.
    pub fn get(&self, backend: &str) -> Option<Credential> {
        self.read()
            .backends
            .remove(backend)
            .filter(|c| c.expires_at > Timestamp::now())
    }

    pub fn put(&self, backend: &str, credential: Credential) -> anyhow::Result<()> {
        let mut file = self.read();
        file.backends.insert(backend.to_owned(), credential);
        self.write(&file)
    }

    /// Returns the removed credential, if there was one.
    pub fn remove(&self, backend: &str) -> anyhow::Result<Option<Credential>> {
        let mut file = self.read();
        let removed = file.backends.remove(backend);
        if removed.is_some() {
            self.write(&file)?;
        }
        Ok(removed)
    }
}

fn random_b64() -> String {
    let mut buf = [0u8; 32];
    getrandom::fill(&mut buf).expect("the OS random source works");
    URL_SAFE_NO_PAD.encode(buf)
}

fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Names the token in the backend's `tokens list`.
fn hostname() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is valid for `buf.len()` bytes; gethostname NUL-terminates on success
        // when the name fits, and we stop at the first NUL or the buffer end either way.
        if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0 {
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if let Ok(name) = std::str::from_utf8(&buf[..end])
                && !name.is_empty()
            {
                return name.to_owned();
            }
        }
    }
    "cli".to_owned()
}

fn open_browser(url: &str) {
    if std::env::var_os("VALERIE_NO_BROWSER").is_some_and(|v| !v.is_empty() && v != "0") {
        return;
    }
    let mut cmd = if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else if cfg!(windows) {
        let mut c = std::process::Command::new("cmd");
        c.args(["/C", "start", ""]);
        c
    } else {
        std::process::Command::new("xdg-open")
    };
    let spawned = cmd
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    if spawned.is_err() {
        eprintln!("(couldn't open a browser; open the link above yourself)");
    }
}

/// What a request to the loopback listener asked for.
#[derive(Debug, PartialEq, Eq)]
enum Callback {
    Code {
        code: String,
        state: String,
    },
    /// Anything else (e.g. `/favicon.ico`).
    Other,
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let hex = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < bytes.len() => match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                (Some(hi), Some(lo)) => {
                    out.push(hi << 4 | lo);
                    i += 2;
                }
                _ => out.push(b'%'),
            },
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parses the request line of `head` (`GET /callback?code=…&state=… HTTP/1.1`).
fn parse_callback(head: &str) -> Callback {
    let mut parts = head.lines().next().unwrap_or_default().split(' ');
    let (Some("GET"), Some(target)) = (parts.next(), parts.next()) else {
        return Callback::Other;
    };
    let Some(query) = target.strip_prefix("/callback?") else {
        return Callback::Other;
    };
    let mut code = None;
    let mut state = None;
    for pair in query.split('&') {
        match pair.split_once('=') {
            Some(("code", v)) => code = Some(percent_decode(v)),
            Some(("state", v)) => state = Some(percent_decode(v)),
            _ => {}
        }
    }
    match (code, state) {
        (Some(code), Some(state)) => Callback::Code { code, state },
        _ => Callback::Other,
    }
}

async fn respond(stream: &mut TcpStream, status: &str, message: &str) {
    let body = format!(
        "<!doctype html><html lang=en><meta charset=utf-8><title>valerie</title>\
         <body style=\"font:16px/1.5 system-ui,sans-serif;max-width:26rem;margin:4rem auto;padding:0 1rem\">\
         <p>{message}</p></body></html>"
    );
    let resp = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\n\
         Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\n\
         Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

async fn read_head(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
        if buf.len() >= MAX_REQUEST_HEAD {
            return None;
        }
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut chunk))
            .await
            .ok()?
            .ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    String::from_utf8(buf).ok()
}

/// Waits for the redirect carrying `state`, and returns its code. Requests with another state
/// (a stale tab, or another page probing the port) are answered and ignored.
async fn wait_for_code(listener: &TcpListener, state: &str) -> anyhow::Result<String> {
    loop {
        let (mut stream, _) = listener.accept().await?;
        let Some(head) = read_head(&mut stream).await else {
            continue;
        };
        match parse_callback(&head) {
            Callback::Code { code, state: got } if got == state => {
                respond(
                    &mut stream,
                    "200 OK",
                    "Signed in. You can close this tab and go back to the terminal.",
                )
                .await;
                return Ok(code);
            }
            Callback::Code { .. } => {
                respond(
                    &mut stream,
                    "400 Bad Request",
                    "This sign-in doesn't match the one valerie is waiting for. Run \
                     <code>valerie login</code> again.",
                )
                .await;
            }
            Callback::Other => respond(&mut stream, "404 Not Found", "Not found.").await,
        }
    }
}

/// The browser login. `open` receives the sign-in URL (normally [`open_browser`]).
pub async fn login_with(client: &Client, open: impl FnOnce(&str)) -> anyhow::Result<Credential> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .context("listening on a loopback port for the sign-in redirect")?;
    let port = listener.local_addr()?.port();
    let state = random_b64();
    let verifier = random_b64();
    let url = format!(
        "{}/auth/cli/authorize?port={port}&state={state}&code_challenge={}&code_challenge_method=S256",
        client.base(),
        pkce_challenge(&verifier)
    );
    eprintln!("Sign in to valerie in your browser:\n  {url}");
    open(&url);
    eprintln!("Waiting for the browser (Ctrl-C to cancel)…");

    let code = tokio::select! {
        code = tokio::time::timeout(LOGIN_TIMEOUT, wait_for_code(&listener, &state)) => {
            code.map_err(|_| anyhow::anyhow!("sign-in timed out after {} minutes", LOGIN_TIMEOUT.as_secs() / 60))??
        }
        _ = tokio::signal::ctrl_c() => bail!("sign-in cancelled"),
    };
    let t = client
        .exchange_login_code(&CliTokenRequest {
            code,
            code_verifier: verifier,
            port,
            label: Some(hostname()),
        })
        .await?;
    Ok(Credential {
        token: t.token,
        email: t.email,
        name: t.name,
        expires_at: t.expires_at,
    })
}

/// Logs in through the browser and stores the credential for this backend.
pub async fn login(client: &Client, creds: &Credentials) -> anyhow::Result<Credential> {
    let cred = login_with(client, open_browser).await?;
    creds.put(client.base(), cred.clone())?;
    eprintln!("Signed in as {} ({}).", cred.email, cred.name);
    Ok(cred)
}

/// Where the client's token came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenSource {
    /// `--token` or `VALERIE_API_TOKEN`.
    Explicit,
    Stored,
    None,
}

/// The browser login for an interactive session. The credential is saved when it can be;
/// otherwise the caller keeps it for this run only, and the session goes on either way.
pub async fn sign_in(client: &Client, creds: Option<&Credentials>) -> anyhow::Result<Credential> {
    let cred = login_with(client, open_browser).await?;
    let who = format!("Signed in as {} ({})", cred.email, cred.name);
    match creds.map(|c| c.put(client.base(), cred.clone())) {
        Some(Ok(())) => eprintln!("{who}."),
        Some(Err(e)) => {
            eprintln!("{who}, for this session only: saving the sign-in failed ({e:#}).");
        }
        None => eprintln!("{who}, for this session only: set HOME or XDG_CONFIG_HOME to keep it."),
    }
    Ok(cred)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_matches_rfc7636() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert_eq!(random_b64().len(), 43);
    }

    #[test]
    fn parses_the_callback() {
        assert_eq!(
            parse_callback("GET /callback?code=vlc_a-b&state=s%5F1 HTTP/1.1\r\nHost: x\r\n\r\n"),
            Callback::Code {
                code: "vlc_a-b".into(),
                state: "s_1".into()
            }
        );
        assert_eq!(
            parse_callback("GET /favicon.ico HTTP/1.1\r\n\r\n"),
            Callback::Other
        );
        assert_eq!(
            parse_callback("GET /callback?code=x HTTP/1.1\r\n\r\n"),
            Callback::Other
        );
        assert_eq!(
            parse_callback("POST /callback?code=x&state=y HTTP/1.1\r\n\r\n"),
            Callback::Other
        );
        assert_eq!(parse_callback(""), Callback::Other);
    }

    #[test]
    fn credentials_are_private_per_backend_and_expire() {
        let dir = tempfile::tempdir().unwrap();
        let creds = Credentials::new(&dir.path().join("valerie"));
        let cred = |token: &str, days: i64| Credential {
            token: token.into(),
            email: "a@example.com".into(),
            name: "A".into(),
            expires_at: Timestamp::now() + jiff::SignedDuration::from_hours(24 * days),
        };
        assert_eq!(creds.get("http://a"), None);
        creds.put("http://a", cred("vlr_a", 90)).unwrap();
        creds.put("http://b", cred("vlr_b", -1)).unwrap();
        assert_eq!(creds.get("http://a").unwrap().token, "vlr_a");
        assert_eq!(creds.get("http://b"), None, "expired");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&creds.path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(creds.remove("http://a").unwrap().is_some());
        assert_eq!(creds.get("http://a"), None);
        assert!(creds.remove("http://a").unwrap().is_none());
    }

    /// The loopback side end to end, with a fake browser and a fake token endpoint.
    #[tokio::test]
    async fn login_waits_for_the_matching_state_and_exchanges_the_code() {
        use axum::Json;
        use axum::routing::post;
        use valerie_types::CliTokenResponse;

        let seen = std::sync::Arc::new(std::sync::Mutex::new(None::<CliTokenRequest>));
        let app = axum::Router::new().route(
            "/auth/cli/token",
            post({
                let seen = seen.clone();
                move |Json(req): Json<CliTokenRequest>| async move {
                    *seen.lock().unwrap() = Some(req);
                    Json(CliTokenResponse {
                        token: "vlr_test".into(),
                        email: "a@example.com".into(),
                        name: "A".into(),
                        expires_at: Timestamp::now() + jiff::SignedDuration::from_hours(24 * 90),
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client::new(&base, None).unwrap();

        let browser = |url: &str| {
            let query = url.split_once('?').unwrap().1.to_owned();
            let param = |name: &str| {
                query
                    .split('&')
                    .find_map(|p| p.strip_prefix(&format!("{name}=")))
                    .unwrap()
                    .to_owned()
            };
            let (port, state) = (param("port"), param("state"));
            assert_eq!(param("code_challenge_method"), "S256");
            tokio::spawn(async move {
                let http = reqwest::Client::new();
                let cb = format!("http://127.0.0.1:{port}");
                assert_eq!(
                    http.get(format!("{cb}/favicon.ico"))
                        .send()
                        .await
                        .unwrap()
                        .status(),
                    404
                );
                let stale = http
                    .get(format!("{cb}/callback?code=vlc_evil&state=other"))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(stale.status(), 400);
                let ok = http
                    .get(format!("{cb}/callback?code=vlc_good&state={state}"))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(ok.status(), 200);
            });
        };
        let cred = login_with(&client, browser).await.unwrap();
        assert_eq!(cred.token, "vlr_test");
        let req = seen.lock().unwrap().take().unwrap();
        assert_eq!(req.code, "vlc_good", "the stale callback was ignored");
        assert_eq!(req.code_verifier.len(), 43);
        assert!(req.label.is_some());
    }
}
