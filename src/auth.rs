//! Codex credential resolution, interactive login, and secret redaction.
use std::{
    env, fmt, fs,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::{Client, header, redirect::Policy};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{ChildStdin, ChildStdout, Command},
    time::timeout,
};

use crate::{options::executable, process::isolate_process_group};

pub const ENV_ACCESS_TOKEN: &str = "FREEFALL_ACCESS_TOKEN";
pub const ENV_ACCOUNT_ID: &str = "FREEFALL_ACCOUNT_ID";

const APP_SERVER_TIMEOUT: Duration = Duration::from_secs(5);
const CLIENT_VERSION: &str = "26.1213.1002518";
const USER_AGENT: &str = "Skydive/1.0 (macOS) SkydiveEvents/1";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthSource {
    Env,
    AuthFile(PathBuf),
    CodexAppServer,
}

impl fmt::Display for AuthSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Env => write!(f, "env ({ENV_ACCESS_TOKEN})"),
            Self::AuthFile(path) => write!(f, "auth.json ({})", path.display()),
            Self::CodexAppServer => write!(f, "codex app-server"),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    access_token: String,
    account_id: Option<String>,
    source: AuthSource,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("access_token", &"<redacted>")
            .field("account_id", &self.account_id)
            .field("source", &self.source)
            .finish()
    }
}

impl Credentials {
    pub fn new(
        access_token: impl Into<String>,
        account_id: Option<String>,
        source: AuthSource,
    ) -> Self {
        Self {
            access_token: access_token.into(),
            account_id,
            source,
        }
    }

    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    pub fn account_id(&self) -> Option<&str> {
        self.account_id.as_deref()
    }

    pub fn source(&self) -> &AuthSource {
        &self.source
    }

    /// Replace any occurrence of the bearer access token with `<redacted>`.
    pub fn redact(&self, text: &str) -> String {
        let token = self.access_token.trim();
        if token.is_empty() {
            return text.to_owned();
        }
        text.replace(token, "<redacted>")
    }

    /// Build a strict HTTPS-only, non-redirecting HTTP client with credential headers.
    pub fn client(&self) -> Result<Client> {
        let token = self.access_token.trim();
        ensure!(!token.is_empty(), "Empty access token");
        let mut auth = header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| anyhow!("Access token contains invalid HTTP header characters"))?;
        auth.set_sensitive(true);
        let mut headers = header::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, auth);
        if let Some(account_id) = self.account_id.as_deref().filter(|id| !id.is_empty()) {
            let value = header::HeaderValue::from_str(account_id)
                .map_err(|_| anyhow!("Account ID contains invalid HTTP header characters"))?;
            headers.insert("chatgpt-account-id", value);
        }
        headers.insert(
            "oai-client-version",
            header::HeaderValue::from_static(CLIENT_VERSION),
        );
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json"),
        );
        Client::builder()
            .https_only(true)
            .default_headers(headers)
            .user_agent(USER_AGENT)
            .redirect(Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| anyhow!("{}", self.redact(&e.to_string())))
    }
}

#[derive(Deserialize)]
struct AuthFile {
    tokens: AuthTokens,
}

#[derive(Deserialize)]
struct AuthTokens {
    access_token: String,
    account_id: String,
}

struct ResolveEnv {
    access_token: Option<String>,
    account_id: Option<String>,
    codex_home: Option<PathBuf>,
    home: Option<PathBuf>,
    codex_bin: Option<PathBuf>,
    app_server_timeout: Duration,
}

impl ResolveEnv {
    fn from_process() -> Self {
        Self {
            access_token: env::var(ENV_ACCESS_TOKEN).ok(),
            account_id: env::var(ENV_ACCOUNT_ID).ok(),
            codex_home: env::var_os("CODEX_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            home: env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .or_else(|| env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
                .map(PathBuf::from),
            codex_bin: executable("codex"),
            app_server_timeout: APP_SERVER_TIMEOUT,
        }
    }
}

fn auth_json_path(codex_home: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    codex_home
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("auth.json"))
        .or_else(|| {
            home.filter(|p| !p.as_os_str().is_empty())
                .map(|h| h.join(".codex").join("auth.json"))
        })
}

fn parse_auth_json(contents: &str, path: &Path, source: AuthSource) -> Result<Credentials> {
    let AuthFile { tokens } = serde_json::from_str(contents).with_context(|| {
        format!(
            "Missing or invalid ChatGPT login in Codex auth.json ({})",
            path.display()
        )
    })?;
    let access_token = tokens.access_token.trim();
    let account_id = tokens.account_id.trim();
    ensure!(
        !access_token.is_empty() && !account_id.is_empty(),
        "Incomplete Codex account in {}",
        path.display()
    );
    Ok(Credentials::new(
        access_token.to_owned(),
        Some(account_id.to_owned()),
        source,
    ))
}

/// Resolve Codex credentials using the documented cascade:
/// 1. `FREEFALL_ACCESS_TOKEN` (with optional `FREEFALL_ACCOUNT_ID`)
/// 2. `$CODEX_HOME/auth.json` or `~/.codex/auth.json`
/// 3. `codex app-server --stdio` JSON-RPC (`initialize` -> `account/read`) fallback
pub async fn resolve() -> Result<Credentials> {
    resolve_with(&ResolveEnv::from_process()).await
}

async fn resolve_with(env: &ResolveEnv) -> Result<Credentials> {
    if let Some(raw_token) = &env.access_token {
        let token = raw_token.trim();
        ensure!(!token.is_empty(), "{ENV_ACCESS_TOKEN} is set but empty");
        let account_id = env
            .account_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        return Ok(Credentials::new(token, account_id, AuthSource::Env));
    }

    let primary_path = auth_json_path(env.codex_home.as_deref(), env.home.as_deref());
    let file_err = match &primary_path {
        Some(path) => match fs::read_to_string(path) {
            Ok(contents) => {
                return parse_auth_json(&contents, path, AuthSource::AuthFile(path.clone()));
            }
            Err(err) => format!("{}: {err}", path.display()),
        },
        None => "HOME and CODEX_HOME are unset".to_owned(),
    };

    if let Some(codex) = &env.codex_bin {
        match resolve_via_app_server(codex, primary_path.as_deref(), env.app_server_timeout).await {
            Ok(creds) => return Ok(creds),
            Err(app_err) => {
                bail!(
                    "Cannot load Codex credentials ({file_err}; codex app-server fallback failed: {app_err:#}). Run `freefall --login` or `codex login`, or set {ENV_ACCESS_TOKEN}."
                );
            }
        }
    }

    bail!(
        "Cannot open Codex auth.json ({file_err}) and `codex` was not found on PATH. Run `freefall --login` or `codex login`, or set {ENV_ACCESS_TOKEN}."
    )
}

async fn send_rpc(stdin: &mut ChildStdin, payload: &Value) -> Result<()> {
    stdin
        .write_all(format!("{payload}\n").as_bytes())
        .await
        .context("Writing JSON-RPC request to codex app-server")?;
    stdin
        .flush()
        .await
        .context("Flushing JSON-RPC request to codex app-server")
}

async fn read_rpc_response(
    lines: &mut Lines<BufReader<ChildStdout>>,
    expected_id: u64,
) -> Result<Value> {
    while let Some(line) = lines
        .next_line()
        .await
        .context("Reading JSON-RPC response from codex app-server")?
    {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if message.get("id").and_then(Value::as_u64) != Some(expected_id) {
            continue;
        }
        if let Some(err) = message.get("error").filter(|v| !v.is_null()) {
            let detail = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown JSON-RPC error");
            bail!("codex app-server error: {detail}");
        }
        return message
            .get("result")
            .cloned()
            .context("codex app-server response missing result");
    }
    bail!("codex app-server closed stdout before responding")
}

fn first_non_empty_str(candidates: &[Option<&str>]) -> Option<String> {
    candidates
        .iter()
        .flatten()
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .map(str::to_owned)
}

fn extract_app_server_credentials(
    result: &Value,
    server_codex_home: Option<&Path>,
    primary_path: Option<&Path>,
) -> Result<Credentials> {
    let access_token = first_non_empty_str(&[
        result
            .pointer("/tokens/access_token")
            .and_then(Value::as_str),
        result
            .pointer("/tokens/accessToken")
            .and_then(Value::as_str),
        result.get("accessToken").and_then(Value::as_str),
        result.get("access_token").and_then(Value::as_str),
        result
            .pointer("/account/accessToken")
            .and_then(Value::as_str),
        result
            .pointer("/account/access_token")
            .and_then(Value::as_str),
    ]);
    let account_id = first_non_empty_str(&[
        result.pointer("/tokens/account_id").and_then(Value::as_str),
        result.pointer("/tokens/accountId").and_then(Value::as_str),
        result.get("accountId").and_then(Value::as_str),
        result.get("account_id").and_then(Value::as_str),
        result.get("chatgptAccountId").and_then(Value::as_str),
        result.pointer("/account/accountId").and_then(Value::as_str),
        result
            .pointer("/account/account_id")
            .and_then(Value::as_str),
        result
            .pointer("/account/chatgptAccountId")
            .and_then(Value::as_str),
        result
            .pointer("/workspaceRouting/chatgptAccountId")
            .and_then(Value::as_str),
    ]);
    if let Some(token) = access_token {
        return Ok(Credentials::new(
            token,
            account_id,
            AuthSource::CodexAppServer,
        ));
    }

    if let Some(codex_home) = server_codex_home {
        let candidate = codex_home.join("auth.json");
        if (primary_path != Some(candidate.as_path()) || candidate.is_file())
            && let Ok(contents) = fs::read_to_string(&candidate)
        {
            return parse_auth_json(&contents, &candidate, AuthSource::CodexAppServer);
        }
    }

    match result.get("account") {
        None | Some(Value::Null) => bail!("no signed-in Codex account"),
        Some(account) => match account.get("type").and_then(Value::as_str) {
            Some("chatgpt") => bail!(
                "ChatGPT account is signed in via Codex, but no bearer token or auth.json was exposed"
            ),
            Some(kind) => bail!("Codex account type '{kind}' is not a ChatGPT login"),
            None => bail!("codex app-server did not return usable credentials"),
        },
    }
}

async fn app_server_exchange(
    stdin: &mut ChildStdin,
    lines: &mut Lines<BufReader<ChildStdout>>,
    primary_path: Option<&Path>,
) -> Result<Credentials> {
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": {
                "name": "freefall",
                "version": env!("CARGO_PKG_VERSION"),
            }
        }
    });
    send_rpc(stdin, &initialize).await?;
    let init_result = read_rpc_response(lines, 1).await?;
    let server_codex_home = init_result
        .get("codexHome")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let initialized = json!({
        "jsonrpc": "2.0",
        "method": "initialized",
        "params": {}
    });
    send_rpc(stdin, &initialized).await?;

    let account_read = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "account/read",
        "params": {
            "refreshToken": false
        }
    });
    send_rpc(stdin, &account_read).await?;
    let account_result = read_rpc_response(lines, 2).await?;
    extract_app_server_credentials(&account_result, server_codex_home.as_deref(), primary_path)
}

async fn resolve_via_app_server(
    codex: &Path,
    primary_path: Option<&Path>,
    limit: Duration,
) -> Result<Credentials> {
    let mut cmd = Command::new(codex);
    cmd.args(["app-server", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    isolate_process_group(&mut cmd);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("Starting {}", codex.display()))?;
    let mut stdin = child
        .stdin
        .take()
        .context("Missing codex app-server stdin")?;
    let stdout = child
        .stdout
        .take()
        .context("Missing codex app-server stdout")?;
    let mut lines = BufReader::new(stdout).lines();

    let outcome = timeout(
        limit,
        app_server_exchange(&mut stdin, &mut lines, primary_path),
    )
    .await;

    drop(stdin);
    drop(lines);
    let _ = child.kill().await;
    let _ = child.wait().await;

    match outcome {
        Ok(result) => result,
        Err(_) => bail!("timed out after {:.1}s", limit.as_secs_f64()),
    }
}

/// Run interactive `codex login` and verify that credentials can subsequently be loaded.
pub async fn login() -> Result<()> {
    let codex = executable("codex").context(
        "Cannot run login: `codex` was not found on PATH. Install Codex CLI and run `codex login`, or set FREEFALL_ACCESS_TOKEN.",
    )?;
    println!("=== freefall Login ===");
    println!("Running `codex login` ({})...", codex.display());
    let status = Command::new(&codex)
        .arg("login")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .status()
        .await
        .with_context(|| format!("Starting {}", codex.display()))?;
    ensure!(status.success(), "codex login exited with {status}");

    println!("Verifying Codex credentials...");
    let creds = resolve()
        .await
        .context("`codex login` succeeded, but freefall could not load credentials")?;
    println!("Login verified.");
    println!("  auth source : {}", creds.source());
    if let Some(account_id) = creds.account_id() {
        println!("  account id  : {account_id}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    fn write_fixture(path: &Path, content: &str) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
        Ok(())
    }

    #[cfg(unix)]
    fn write_executable_script(dir: &Path, name: &str, script: &str) -> Result<PathBuf> {
        let path = dir.join(name);
        fs::write(&path, script)?;
        let mut perms = fs::metadata(&path)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms)?;
        Ok(path)
    }

    #[tokio::test]
    async fn env_override_takes_priority_over_auth_json() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let auth_path = dir.path().join("auth.json");
        write_fixture(
            &auth_path,
            r#"{"tokens":{"access_token":"file-token","account_id":"file-acct"}}"#,
        )?;

        let with_account = resolve_with(&ResolveEnv {
            access_token: Some("  env-secret-token  ".into()),
            account_id: Some(" env-acct-123 ".into()),
            codex_home: Some(dir.path().to_path_buf()),
            home: None,
            codex_bin: None,
            app_server_timeout: Duration::from_secs(1),
        })
        .await?;
        assert_eq!(with_account.access_token(), "env-secret-token");
        assert_eq!(with_account.account_id(), Some("env-acct-123"));
        assert_eq!(with_account.source(), &AuthSource::Env);

        let without_account = resolve_with(&ResolveEnv {
            access_token: Some("env-only-token".into()),
            account_id: Some("   ".into()),
            codex_home: Some(dir.path().to_path_buf()),
            home: None,
            codex_bin: None,
            app_server_timeout: Duration::from_secs(1),
        })
        .await?;
        assert_eq!(without_account.access_token(), "env-only-token");
        assert_eq!(without_account.account_id(), None);
        assert_eq!(without_account.source(), &AuthSource::Env);
        assert!(without_account.client().is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn empty_env_token_is_rejected_without_falling_back() -> Result<()> {
        let dir = tempfile::tempdir()?;
        write_fixture(
            &dir.path().join("auth.json"),
            r#"{"tokens":{"access_token":"file-token","account_id":"file-acct"}}"#,
        )?;

        let err = resolve_with(&ResolveEnv {
            access_token: Some("   ".into()),
            account_id: None,
            codex_home: Some(dir.path().to_path_buf()),
            home: None,
            codex_bin: None,
            app_server_timeout: Duration::from_secs(1),
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains(ENV_ACCESS_TOKEN));
        Ok(())
    }

    #[tokio::test]
    async fn auth_json_resolution_prefers_codex_home_over_home() -> Result<()> {
        let codex_home = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        let codex_auth = codex_home.path().join("auth.json");
        let home_auth = home.path().join(".codex").join("auth.json");
        write_fixture(
            &codex_auth,
            r#"{"tokens":{"access_token":"codex-home-tok","account_id":"acct-codex-home"}}"#,
        )?;
        write_fixture(
            &home_auth,
            r#"{"tokens":{"access_token":"home-tok","account_id":"acct-home"}}"#,
        )?;

        let from_codex_home = resolve_with(&ResolveEnv {
            access_token: None,
            account_id: None,
            codex_home: Some(codex_home.path().to_path_buf()),
            home: Some(home.path().to_path_buf()),
            codex_bin: None,
            app_server_timeout: Duration::from_secs(1),
        })
        .await?;
        assert_eq!(from_codex_home.access_token(), "codex-home-tok");
        assert_eq!(from_codex_home.account_id(), Some("acct-codex-home"));
        assert_eq!(
            from_codex_home.source(),
            &AuthSource::AuthFile(codex_auth.clone())
        );

        let from_home = resolve_with(&ResolveEnv {
            access_token: None,
            account_id: None,
            codex_home: None,
            home: Some(home.path().to_path_buf()),
            codex_bin: None,
            app_server_timeout: Duration::from_secs(1),
        })
        .await?;
        assert_eq!(from_home.access_token(), "home-tok");
        assert_eq!(from_home.account_id(), Some("acct-home"));
        assert_eq!(from_home.source(), &AuthSource::AuthFile(home_auth));
        Ok(())
    }

    #[tokio::test]
    async fn malformed_or_incomplete_auth_json_errors_cleanly() -> Result<()> {
        for (name, payload) in [
            ("invalid json", "{not valid json"),
            ("missing tokens", r#"{"other": true}"#),
            ("missing account_id", r#"{"tokens":{"access_token":"abc"}}"#),
            (
                "empty access_token",
                r#"{"tokens":{"access_token":"   ","account_id":"acct"}}"#,
            ),
            (
                "empty account_id",
                r#"{"tokens":{"access_token":"tok","account_id":""}}"#,
            ),
        ] {
            let dir = tempfile::tempdir()?;
            write_fixture(&dir.path().join("auth.json"), payload)?;
            let err = resolve_with(&ResolveEnv {
                access_token: None,
                account_id: None,
                codex_home: Some(dir.path().to_path_buf()),
                home: None,
                codex_bin: None,
                app_server_timeout: Duration::from_secs(1),
            })
            .await
            .unwrap_err();
            assert!(
                err.to_string().contains("auth.json")
                    || err.to_string().contains("Incomplete Codex account"),
                "{name}: unexpected error {err:#}"
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fallback_to_codex_app_server_parses_json_rpc_and_ignores_notifications() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let script = write_executable_script(
            dir.path(),
            "codex",
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"id":1,"result":{"codexHome":"/nonexistent/codex"}}'
      printf '%s\n' '{"method":"remoteControl/status/changed","params":{"status":"disabled"}}'
      ;;
    *'"method":"account/read"'*)
      printf '%s\n' '{"id":2,"result":{"tokens":{"access_token":"rpc-secret-tok","account_id":"rpc-acct-42"}}}'
      exit 0
      ;;
  esac
done
"#,
        )?;

        let creds = resolve_with(&ResolveEnv {
            access_token: None,
            account_id: None,
            codex_home: Some(dir.path().join("missing-home")),
            home: None,
            codex_bin: Some(script),
            app_server_timeout: Duration::from_secs(3),
        })
        .await?;
        assert_eq!(creds.access_token(), "rpc-secret-tok");
        assert_eq!(creds.account_id(), Some("rpc-acct-42"));
        assert_eq!(creds.source(), &AuthSource::CodexAppServer);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fallback_to_codex_app_server_can_discover_auth_json_via_codex_home() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let alt_home = dir.path().join("alt-codex-home");
        write_fixture(
            &alt_home.join("auth.json"),
            r#"{"tokens":{"access_token":"discovered-tok","account_id":"discovered-acct"}}"#,
        )?;
        let script = write_executable_script(
            dir.path(),
            "codex",
            &format!(
                r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"id":1,"result":{{"codexHome":"{}"}}}}\n'
      ;;
    *'"method":"account/read"'*)
      printf '%s\n' '{{"id":2,"result":{{"account":{{"type":"chatgpt","email":"a@example.com","planType":"pro"}},"requiresOpenaiAuth":true}}}}'
      exit 0
      ;;
  esac
done
"#,
                alt_home.display()
            ),
        )?;

        let creds = resolve_with(&ResolveEnv {
            access_token: None,
            account_id: None,
            codex_home: Some(dir.path().join("missing-home")),
            home: None,
            codex_bin: Some(script),
            app_server_timeout: Duration::from_secs(3),
        })
        .await?;
        assert_eq!(creds.access_token(), "discovered-tok");
        assert_eq!(creds.account_id(), Some("discovered-acct"));
        assert_eq!(creds.source(), &AuthSource::CodexAppServer);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fallback_to_codex_app_server_times_out_and_tears_down_child() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let script = write_executable_script(dir.path(), "codex", "#!/bin/sh\nsleep 10\n")?;

        let started = std::time::Instant::now();
        let err = resolve_with(&ResolveEnv {
            access_token: None,
            account_id: None,
            codex_home: Some(dir.path().join("missing-home")),
            home: None,
            codex_bin: Some(script),
            app_server_timeout: Duration::from_millis(150),
        })
        .await
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(err.to_string().contains("timed out"), "{err:#}");
        Ok(())
    }

    #[tokio::test]
    async fn missing_auth_and_codex_gives_actionable_hint() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let err = resolve_with(&ResolveEnv {
            access_token: None,
            account_id: None,
            codex_home: Some(dir.path().join("missing")),
            home: None,
            codex_bin: None,
            app_server_timeout: Duration::from_secs(1),
        })
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("freefall --login"), "{msg}");
        assert!(msg.contains("codex login"), "{msg}");
        assert!(msg.contains(ENV_ACCESS_TOKEN), "{msg}");
        Ok(())
    }

    #[test]
    fn credentials_redact_and_debug_hide_secrets_including_edge_cases() {
        let jwt = Credentials::new(
            "eyJhbGciOiJSUzI1NiJ9.super-secret-payload.sig",
            Some("acct_123".into()),
            AuthSource::Env,
        );
        let leaked = "Authorization: Bearer eyJhbGciOiJSUzI1NiJ9.super-secret-payload.sig (copy: eyJhbGciOiJSUzI1NiJ9.super-secret-payload.sig)";
        let redacted = jwt.redact(leaked);
        assert_eq!(
            redacted,
            "Authorization: Bearer <redacted> (copy: <redacted>)"
        );
        assert!(!redacted.contains(jwt.access_token()));

        let debug = format!("{jwt:?}");
        assert!(!debug.contains(jwt.access_token()));
        assert!(debug.contains("<redacted>"));

        // Empty and whitespace-only tokens must be a no-op (never corrupt input text).
        let empty = Credentials::new("", None, AuthSource::Env);
        assert_eq!(
            empty.redact("HTTP 401 Unauthorized"),
            "HTTP 401 Unauthorized"
        );
        let spaces = Credentials::new("   ", None, AuthSource::Env);
        assert_eq!(
            spaces.redact("HTTP 401 Unauthorized"),
            "HTTP 401 Unauthorized"
        );

        // Short and multi-byte UTF-8 tokens redact cleanly without panicking.
        let short = Credentials::new("tok", None, AuthSource::Env);
        assert_eq!(
            short.redact("Bearer tok failed"),
            "Bearer <redacted> failed"
        );
        let single = Credentials::new("x", None, AuthSource::Env);
        assert_eq!(single.redact("key=x"), "key=<redacted>");
        let utf8 = Credentials::new("秘密", None, AuthSource::Env);
        assert_eq!(utf8.redact("token=秘密!"), "token=<redacted>!");

        // Invalid header characters in token must not echo the token in client() errors.
        let invalid = Credentials::new("bad\nsecret-value", None, AuthSource::Env);
        let err = invalid.client().unwrap_err().to_string();
        assert!(!err.contains("secret-value"), "{err}");
    }
}
