//! Built-in SSH client (russh, pure Rust) — replaces the external `ssh` binary.
//!
//! Resolves hosts via ~/.ssh/config (russh-config), authenticates with
//! ssh-agent first and then identity files, and verifies server keys against
//! known_hosts (unknown keys require interactive confirmation, changed keys
//! are hard errors).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use russh::client::{self, Handle};
use russh::keys::agent::AgentIdentity;
use russh::keys::agent::client::AgentClient;
use russh::keys::known_hosts::{check_known_hosts_path, learn_known_hosts_path};
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key, ssh_key};
use russh::{Channel, ChannelMsg};
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc;

/// A connected, authenticated SSH session.
pub struct Ssh {
    handle: Handle<HostKeyHandler>,
    info: ConnInfo,
}

/// Resolved connection parameters, for status display.
pub struct ConnInfo {
    /// Resolved hostname or IP (after ~/.ssh/config).
    pub host: String,
    pub port: u16,
    pub user: String,
}

/// Channel type used for exec/agent sessions.
pub type ClientChannel = Channel<client::Msg>;

/// Bound on connect/handshake and channel setup.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on silence inside an exec_capture (metadata commands only).
const CAPTURE_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// exec_capture output ceiling (Cargo.lock, find listings, probe output).
const MAX_CAPTURE: usize = 64 * 1024 * 1024;
/// exec_download size ceiling (copied-back binaries).
const MAX_DOWNLOAD: u64 = 4 * 1024 * 1024 * 1024;

/// What check_server_key decided, for error reporting after connect fails.
type Rejection = Arc<Mutex<Option<String>>>;

struct HostKeyHandler {
    host: String,
    port: u16,
    known_hosts: PathBuf,
    strict: bool,
    interactive: bool,
    rejection: Rejection,
}

impl client::Handler for HostKeyHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = match server_public_key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
            PublicKeyOrCertificate::Certificate(_) => {
                *self.rejection.lock().unwrap() =
                    Some("server presented a certificate (unsupported)".into());
                return Ok(false);
            }
        };
        let checked = check_known_hosts_path(&self.host, self.port, &key, &self.known_hosts);
        // Fleet-pinned keys may live only in the system-wide file; consult
        // it before treating the key as unknown.
        let checked = match checked {
            Ok(false) => match check_known_hosts_path(
                &self.host,
                self.port,
                &key,
                std::path::Path::new("/etc/ssh/ssh_known_hosts"),
            ) {
                Ok(true) => return Ok(true),
                _ => Ok(false),
            },
            other => other,
        };
        match checked {
            Ok(true) => Ok(true),
            Ok(false) => self.unknown_key(&key).await,
            Err(russh::keys::Error::KeyChanged { line }) => {
                *self.rejection.lock().unwrap() = Some(format!(
                    "HOST KEY CHANGED for {}:{} (known_hosts line {line}) — possible MITM attack!\n  \
                     Remove the old key from {} if this is expected.",
                    self.host,
                    self.port,
                    self.known_hosts.display()
                ));
                Ok(false)
            }
            Err(_) => {
                // e.g. missing known_hosts file: treat as unknown.
                self.unknown_key(&key).await
            }
        }
    }
}

impl HostKeyHandler {
    async fn unknown_key(&mut self, key: &ssh_key::PublicKey) -> Result<bool, russh::Error> {
        let fp = key.fingerprint(HashAlg::Sha256);
        if self.strict || !self.interactive {
            *self.rejection.lock().unwrap() = Some(format!(
                "unknown host key for {}:{} ({fp}).\n  Run once interactively to accept it, or add it to {}.",
                self.host,
                self.port,
                self.known_hosts.display()
            ));
            return Ok(false);
        }
        eprint!(
            "cargo-remote: unknown host key for {}:{} ({}).\n  Trust it and add to {}? [y/N] ",
            self.host,
            self.port,
            fp,
            self.known_hosts.display()
        );
        let _ = std::io::Write::flush(&mut std::io::stderr());
        let accepted = tokio::task::spawn_blocking(|| {
            let mut line = String::new();
            let _ = std::io::BufRead::read_line(&mut std::io::stdin().lock(), &mut line);
            matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
        })
        .await
        .unwrap_or(false);
        if accepted
            && let Err(e) = learn_known_hosts_path(&self.host, self.port, key, &self.known_hosts)
        {
            eprintln!("cargo-remote: warning: could not record host key: {e}");
        }
        Ok(accepted)
    }
}

/// The server couldn't be reached (this time).
#[derive(Debug)]
struct Unreachable(String);

impl std::fmt::Display for Unreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Unreachable {}

/// Expand a leading `~/` in a path from ssh config.
fn expand_home(p: &std::path::Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix("~/")
        && let Some(home) = std::env::home_dir()
    {
        return home.join(rest);
    }
    p.to_path_buf()
}

impl Ssh {
    /// Resolve `alias` via ~/.ssh/config, connect, verify the host key,
    /// authenticate. When `interactive`, unknown host keys may be confirmed
    /// at a prompt.
    pub async fn connect(alias: &str, interactive: bool) -> Result<Ssh> {
        // Servers refuse or drop a share of connections when many arrive at
        // once (MaxStartups), and networks blink: worth a few tries. What
        // won't change by itself (host key, login, config) isn't retried.
        let mut tries = 0;
        loop {
            match Self::connect_once(alias, interactive).await {
                Err(e) if e.is::<Unreachable>() && tries < 4 => {
                    tries += 1;
                    eprintln!("cargo-remote: {e:#}; trying again ({tries}/4)");
                    tokio::time::sleep(Duration::from_millis(500 << tries)).await;
                }
                res => return res,
            }
        }
    }

    async fn connect_once(alias: &str, interactive: bool) -> Result<Ssh> {
        // Fail closed on config parse errors: silently guessing defaults
        // (wrong hostname/port/user, dropped ProxyCommand/StrictHostKeyChecking)
        // can steer the connection to the wrong machine.
        let cfg = match russh_config::parse_home(alias) {
            Ok(cfg) => cfg,
            Err(russh_config::Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                // No user config file at all — plain defaults are fine.
                russh_config::Config::default(alias)
            }
            Err(e) => anyhow::bail!(
                "{alias}: ~/.ssh/config could not be parsed ({e}); refusing to guess defaults.\n  \
                 Fix the file (leading global options and `Include` are not supported by the \
                 built-in parser yet) or pass a plain hostname with -r."
            ),
        };

        let proxy_none = cfg
            .host_config
            .proxy_command
            .as_deref()
            .map(|p| p.trim().eq_ignore_ascii_case("none"))
            .unwrap_or(false);

        if cfg.host_config.proxy_jump.is_some() && cfg.host_config.proxy_command.is_none() {
            bail!(
                "{alias}: ProxyJump is not supported by the built-in SSH client yet.\n  \
                 Workaround: use an equivalent ProxyCommand (e.g. `ProxyCommand ssh -W %h:%p <jump>`)."
            );
        }

        let hostname = cfg.host().to_string();
        let port = cfg.port();
        let user = cfg.user();
        let known_hosts = cfg
            .host_config
            .user_known_hosts_file
            .as_ref()
            .map(|p| expand_home(p))
            .or_else(|| std::env::home_dir().map(|h| h.join(".ssh/known_hosts")))
            .ok_or_else(|| anyhow!("could not determine home directory"))?;
        // russh-config collapses ask/accept-new into `true`; read the raw
        // value so those (OpenSSH defaults on many distros) still get the
        // interactive TOFU flow instead of a dead end.
        let strict = match crate::sshcfg::strict_host_key_setting(alias).as_deref() {
            Some(v) => v == "yes",
            None => cfg.host_config.strict_host_key_checking.unwrap_or(false),
        };

        let rejection: Rejection = Arc::new(Mutex::new(None));
        let handler = HostKeyHandler {
            host: hostname.clone(),
            port,
            known_hosts,
            strict,
            interactive,
            rejection: rejection.clone(),
        };

        // Offer every default host-key algorithm except SHA-1 `ssh-rsa`
        // (parent of the RSA verify chain; OpenSSH disabled it in 8.8).
        let preferred = russh::Preferred {
            key: std::borrow::Cow::Owned(
                russh::Preferred::DEFAULT
                    .key
                    .iter()
                    .filter(|a| !matches!(a, russh::keys::Algorithm::Rsa { hash: None }))
                    .cloned()
                    .collect(),
            ),
            ..Default::default()
        };

        let config = Arc::new(client::Config {
            nodelay: true,
            keepalive_interval: Some(Duration::from_secs(15)),
            // A peer that stops talking entirely stalls forever otherwise.
            inactivity_timeout: Some(Duration::from_secs(600)),
            preferred,
            ..Default::default()
        });

        // Bound the connect+handshake so a stalling peer fails fast.
        let connect_fut = async {
            if cfg.host_config.proxy_command.is_some() && !proxy_none {
                let stream = cfg
                    .stream()
                    .await
                    .map_err(|e| anyhow!("{alias}: proxy connect failed: {e}"))?;
                client::connect_stream(config, stream, handler)
                    .await
                    .map_err(anyhow::Error::from)
            } else {
                client::connect(config, (hostname.as_str(), port), handler)
                    .await
                    .map_err(anyhow::Error::from)
            }
        };
        let mut handle = match tokio::time::timeout(CONNECT_TIMEOUT, connect_fut).await {
            Err(_) => return Err(Unreachable(format!("{alias}: SSH connect to {hostname}:{port} timed out")).into()),
            Ok(res) => res.map_err(|e| {
                if let Some(reason) = rejection.lock().unwrap().take() {
                    anyhow!("{reason}")
                } else {
                    let text = format!("{e:#}");
                    let failed = format!("{alias}: SSH connect to {hostname}:{port} failed: {text}");
                    // A name that doesn't resolve is a typo, most often.
                    if text.contains("lookup") { anyhow!("{failed}") } else { Unreachable(failed).into() }
                }
            })?,
        };

        if let Err(e) = authenticate(&mut handle, alias, &user, &cfg).await {
            // Dropped in the middle of logging in, rather than turned down.
            return Err(if handle.is_closed() { Unreachable(format!("{e:#}")).into() } else { e });
        }

        Ok(Ssh {
            handle,
            info: ConnInfo {
                host: hostname,
                port,
                user,
            },
        })
    }

    /// Resolved connection parameters (config alias already applied).
    pub fn info(&self) -> &ConnInfo {
        &self.info
    }

    /// Open a session channel running `cmd` (no pty).
    pub async fn open_exec_channel(&self, cmd: &str) -> Result<ClientChannel> {
        let open = self.handle.channel_open_session();
        let ch = tokio::time::timeout(CONNECT_TIMEOUT, open)
            .await
            .map_err(|_| anyhow!("channel open timed out"))?
            .context("open channel")?;
        tokio::time::timeout(CONNECT_TIMEOUT, ch.exec(true, cmd))
            .await
            .map_err(|_| anyhow!("remote exec request timed out"))?
            .context("exec remote command")?;
        Ok(ch)
    }

    /// Run `cmd` with output streamed to our terminal. With `pty`, a
    /// pseudo-terminal is requested (colors, progress bars) and our stdin is
    /// forwarded; without it the remote stdin is closed immediately.
    pub async fn exec_term(&self, cmd: &str, pty: bool) -> Result<u32> {
        let ch = self
            .handle
            .channel_open_session()
            .await
            .context("open channel")?;
        if pty {
            let (cols, rows) = terminal_size::terminal_size()
                .map(|(w, h)| (w.0 as u32, h.0 as u32))
                .unwrap_or((80, 24));
            ch.request_pty(true, "xterm-256color", cols, rows, 0, 0, &[])
                .await
                .context("request pty")?;
        }
        ch.exec(true, cmd).await.context("exec remote command")?;
        // Without a pty stdin stays open, unused: its closing is how the
        // server learns we are gone.
        let (mut rd, wr) = ch.split();
        let mut held = None;
        let stdin_task = if pty {
            // Read stdin on a plain OS thread instead of tokio::io::stdin():
            // the latter uses an uncancellable blocking read that keeps the
            // runtime's blocking pool busy, so the process would hang on
            // shutdown whenever the terminal stdin never sends EOF.
            let (tx, mut rx) = mpsc::channel::<bytes::Bytes>(8);
            std::thread::spawn(move || {
                use std::io::Read as _;
                let mut stdin = std::io::stdin().lock();
                let mut buf = [0u8; 16 * 1024];
                loop {
                    match stdin.read(&mut buf) {
                        Ok(0) => return,
                        Ok(n) => {
                            if tx.blocking_send(bytes::Bytes::copy_from_slice(&buf[..n])).is_err() {
                                return;
                            }
                        }
                        Err(_) => return,
                    }
                }
            });
            Some(tokio::spawn(async move {
                while let Some(b) = rx.recv().await {
                    if wr.data_bytes(b).await.is_err() {
                        return;
                    }
                }
                let _ = wr.eof().await;
            }))
        } else {
            held = Some(wr);
            None
        };

        let mut out = tokio::io::stdout();
        let mut err = tokio::io::stderr();
        let mut code = None;
        let mut signal = None;
        while let Some(msg) = rd.wait().await {
            match msg {
                ChannelMsg::ExitSignal { signal_name, .. } => signal = Some(format!("{signal_name:?}")),
                ChannelMsg::Data { data } => {
                    out.write_all(&data).await?;
                    out.flush().await?;
                }
                ChannelMsg::ExtendedData { data, ext: 1 } => {
                    err.write_all(&data).await?;
                    err.flush().await?;
                }
                ChannelMsg::ExitStatus { exit_status } => code = Some(exit_status),
                ChannelMsg::Close => break,
                _ => {}
            }
        }
        if let Some(t) = stdin_task {
            t.abort();
        }
        drop(held);
        match (code, signal) {
            (Some(c), _) => Ok(c),
            (None, Some(sig)) => {
                eprintln!("cargo-remote: the remote command was killed ({sig})");
                Ok(128)
            }
            (None, None) => bail!("connection to {} lost before the command finished", self.info.host),
        }
    }

    /// Run `cmd`, capturing stdout; remote stderr goes to our stderr.
    /// Captured output is capped (metadata commands only) and a silent
    /// server aborts the wait.
    pub async fn exec_capture(&self, cmd: &str) -> Result<(u32, Vec<u8>)> {
        let mut ch = self.open_exec_channel(cmd).await?;
        ch.eof().await?;
        let mut stdout = Vec::new();
        let mut err = tokio::io::stderr();
        let mut code = None;
        loop {
            let msg = tokio::time::timeout(CAPTURE_IDLE_TIMEOUT, ch.wait()).await;
            match msg {
                Ok(Some(ChannelMsg::Data { data })) => {
                    stdout.extend_from_slice(&data);
                    if stdout.len() > MAX_CAPTURE {
                        bail!("remote output exceeded {} byte capture cap", MAX_CAPTURE);
                    }
                }
                Ok(Some(ChannelMsg::ExtendedData { data, ext: 1 })) => {
                    err.write_all(&data).await?;
                    err.flush().await?;
                }
                Ok(Some(ChannelMsg::ExitStatus { exit_status })) => code = Some(exit_status),
                Ok(Some(ChannelMsg::Close)) => break,
                Ok(None) => break,
                Err(_) => bail!("remote idle: no data for {}s", CAPTURE_IDLE_TIMEOUT.as_secs()),
                _ => {}
            }
        }
        Ok((code.unwrap_or(255), stdout))
    }

    /// Run `cmd` feeding it `input` as stdin; remote stderr goes to our
    /// stderr. Returns the exit code.
    pub async fn exec_send(&self, cmd: &str, mut input: mpsc::Receiver<bytes::Bytes>) -> Result<u32> {
        let mut ch = self.open_exec_channel(cmd).await?;
        let mut open = true;
        let mut code = None;
        let mut err = tokio::io::stderr();
        loop {
            tokio::select! {
                item = input.recv(), if open => match item {
                    Some(b) => ch.data_bytes(b).await.context("send to remote")?,
                    None => {
                        ch.eof().await.context("close remote stdin")?;
                        open = false;
                    }
                },
                msg = ch.wait() => match msg {
                    Some(ChannelMsg::Data { .. }) => {}
                    Some(ChannelMsg::ExtendedData { data, ext: 1 }) => {
                        err.write_all(&data).await?;
                        err.flush().await?;
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => code = Some(exit_status),
                    Some(ChannelMsg::Close) | None => break,
                    _ => {}
                }
            }
        }
        Ok(code.unwrap_or(255))
    }

    /// Run `cmd` and stream its stdout into the local file `dest`
    /// (atomically, via an unguessable temp file, with a size ceiling).
    pub async fn exec_download(&self, cmd: &str, dest: &std::path::Path) -> Result<()> {
        let mut ch = self.open_exec_channel(cmd).await?;
        ch.eof().await?;
        let tmp = dest.with_file_name(format!(
            ".{}.dl-{}-{:x}",
            dest.file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default(),
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let result: Result<()> = async {
            let mut file = tokio::fs::File::create(&tmp)
                .await
                .with_context(|| format!("create {}", tmp.display()))?;
            let mut code = None;
            let mut total = 0u64;
            loop {
                let msg = tokio::time::timeout(CAPTURE_IDLE_TIMEOUT, ch.wait()).await;
                match msg {
                    Ok(Some(ChannelMsg::Data { data })) => {
                        total += data.len() as u64;
                        if total > MAX_DOWNLOAD {
                            bail!("download exceeded {MAX_DOWNLOAD} bytes");
                        }
                        file.write_all(&data).await?;
                    }
                    Ok(Some(ChannelMsg::ExitStatus { exit_status })) => code = Some(exit_status),
                    Ok(Some(ChannelMsg::Close)) => break,
                    Ok(None) => break,
                    Err(_) => bail!("remote idle: no data for {}s", CAPTURE_IDLE_TIMEOUT.as_secs()),
                    _ => {}
                }
            }
            file.flush().await?;
            drop(file);
            if code != Some(0) {
                bail!("remote command failed with code {}", code.unwrap_or(255));
            }
            // Only binary artifacts arrive here: make the result runnable,
            // never world-writable.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))?;
            }
            std::fs::rename(&tmp, dest)?;
            Ok(())
        }
        .await;
        if result.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        result
    }

}

/// Authenticate: ssh-agent identities first, then identity files from the
/// config (or the usual defaults) with an empty passphrase.
/// SHA-1 `ssh-rsa` is disabled in modern OpenSSH; when the server never
/// advertised rsa-sha2 support (`server-sig-algs`), refuse to weaken.
fn check_rsa_policy(alias: &str, alg: ssh_key::Algorithm, rsa_hash: Option<HashAlg>) -> Result<()> {
    if alg.as_str() == "ssh-rsa" && rsa_hash.is_none() {
        bail!(
            "{alias}: server predates rsa-sha2 (RFC 8332) — refusing to sign with SHA-1. \
             Use an ed25519/ecdsa key or upgrade the server."
        );
    }
    Ok(())
}

async fn authenticate(
    handle: &mut Handle<HostKeyHandler>,
    alias: &str,
    user: &str,
    cfg: &russh_config::Config,
) -> Result<()> {
    let rsa_hash = handle.best_supported_rsa_hash().await?.flatten();
    // A key we won't use must not keep the next one from being tried.
    let mut refused = None;

    // 1) ssh-agent.
    if let Ok(mut agent) = AgentClient::connect_env().await
        && let Ok(identities) = agent.request_identities().await
    {
        for id in identities {
            let key = match id {
                AgentIdentity::PublicKey { key, .. } => key,
                AgentIdentity::Certificate { .. } => continue,
            };
            if let Err(e) = check_rsa_policy(alias, key.algorithm(), rsa_hash) {
                refused = Some(e);
                continue;
            }
            if let Ok(res) = handle
                .authenticate_publickey_with(user.to_string(), key, rsa_hash, &mut agent)
                .await
                && res.success()
            {
                return Ok(());
            }
        }
    }

    // 2) identity files.
    let from_cfg: Vec<PathBuf> = cfg
        .host_config
        .identity_file
        .clone()
        .unwrap_or_default()
        .iter()
        .map(|p| expand_home(p))
        .collect();
    let candidates = if from_cfg.is_empty() {
        let mut v = Vec::new();
        if let Some(home) = std::env::home_dir() {
            for name in ["id_ed25519", "id_ecdsa", "id_rsa"] {
                let p = home.join(".ssh").join(name);
                if p.is_file() {
                    v.push(p);
                }
            }
        }
        v
    } else {
        from_cfg
    };

    for path in candidates {
        let Ok(key) = load_secret_key(&path, None) else {
            continue; // missing or passphrase-protected
        };
        if let Err(e) = check_rsa_policy(alias, key.public_key().algorithm(), rsa_hash) {
            refused = Some(e);
            continue;
        }
        if let Ok(res) = handle
            .authenticate_publickey(
                user.to_string(),
                PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash),
            )
            .await
            && res.success()
        {
            return Ok(());
        }
    }

    if let Some(e) = refused {
        return Err(e);
    }
    bail!(
        "{alias}: authentication failed for {user}.\n  \
         No ssh-agent identity or passphrase-less key file worked.\n  \
         Hint: load your key with ssh-add (passphrase prompts are not supported yet)."
    )
}
