//! Source-tree transfer strategies — all in-process over the built-in SSH
//! client, no external `ssh` or `rsync` binaries.
//!
//! Two families:
//!  * delta sync via the remote agent ([`crate::agent`]): rsync's rolling-
//!    checksum algorithm in pure Rust; only changed blocks cross the wire.
//!  * streamed archive (tar over the channel): one stream, no per-file
//!    overhead; the universal fallback when the agent can't run (e.g. the
//!    remote has a different CPU/OS than the local machine).

use std::path::PathBuf;

use anyhow::{Context as _, Result, bail};
use tokio::sync::mpsc;

use crate::agent::{self, Agent, Changed};
use crate::progress::Progress;
use crate::runner::Context;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compressor {
    None,
    Gzip,
    Zstd,
}

impl Compressor {
    /// Local pipeline stage compressing stdin -> stdout ("" for none).
    fn compress_prog(&self) -> &'static str {
        match self {
            Compressor::None => "",
            Compressor::Gzip => "gzip",
            Compressor::Zstd => "zstd",
        }
    }
    /// Remote pipeline stage decompressing stdin -> stdout ("" for none).
    fn decompress_stage(&self) -> &'static str {
        match self {
            Compressor::None => "",
            Compressor::Gzip => "gzip -dc",
            Compressor::Zstd => "zstd -dc",
        }
    }
}

/// How to ship sources to the remote.
pub enum Transfer {
    /// tar stream when the remote has no copy yet, agent delta sync after.
    Auto,
    /// Agent delta sync (the rsync algorithm, built in).
    Delta,
    /// Stream a tar archive (optionally compressed), always full.
    Tar { compressor: Compressor },
}

impl Transfer {
    /// Short name for status display ("tar-gz", "delta", ...).
    pub fn name(&self) -> &'static str {
        match self {
            Transfer::Auto => "auto",
            Transfer::Delta => "delta",
            Transfer::Tar {
                compressor: Compressor::None,
            } => "tar",
            Transfer::Tar {
                compressor: Compressor::Gzip,
            } => "tar-gz",
            Transfer::Tar {
                compressor: Compressor::Zstd,
            } => "tar-zstd",
        }
    }

    pub async fn sync(&self, ctx: &Context) -> Result<()> {
        match self {
            Transfer::Auto => auto_sync(ctx).await,
            Transfer::Delta => delta_sync(ctx).await,
            Transfer::Tar { compressor } => tar_sync(ctx, *compressor).await,
        }
    }
}

/// Delta sync through the remote agent; falls back to a full tar stream
/// when no agent can run there.
async fn delta_sync(ctx: &Context) -> Result<()> {
    if ctx.runner.dry_run {
        ctx.runner.show_line(&format!(
            "sync {} -> {}:{} (delta agent, tar fallback)",
            ctx.project.root.display(),
            ctx.host,
            ctx.remote_dir()
        ));
        return Ok(());
    }
    match ctx.ensure_agent().await? {
        Some(agent_q) => {
            let filter = ctx.filter()?;
            let mut progress = Progress::new("sync", &ctx.runner);
            let mut tries = 0;
            let stats = loop {
                let mut agent = Agent::start(ctx.require_ssh()?, &agent_q).await?;
                match agent.sync(&ctx.project.root, &ctx.remote_dir(), &filter, &mut progress).await {
                    Ok(stats) => {
                        agent.quit().await?;
                        break stats;
                    }
                    // Someone is editing: take it from the top, with the
                    // tree as it is now.
                    Err(e) if e.is::<Changed>() && tries < 5 => {
                        tries += 1;
                        eprintln!("cargo-remote: {e}; syncing again");
                        tokio::time::sleep(std::time::Duration::from_millis(200 << tries)).await;
                    }
                    Err(e) => return Err(e),
                }
            };
            progress.finish(&format!(
                "{} files changed, {} sent ({} full size)",
                stats.files,
                human(stats.sent_bytes),
                human(stats.full_bytes)
            ));
            Ok(())
        }
        None => tar_sync(ctx, Compressor::Gzip).await,
    }
}

/// Cold remote -> single tar-gz stream; warm remote -> delta sync.
async fn auto_sync(ctx: &Context) -> Result<()> {
    if ctx.runner.dry_run {
        ctx.runner.show_line(&format!(
            "auto: probe {}:{}, then delta-sync (warm) or tar-gz stream (cold)",
            ctx.host,
            ctx.remote_dir()
        ));
        return Ok(());
    }
    let probe = format!("test -d {}", ctx.remote_dir_q());
    let (code, _) = ctx.require_ssh()?.exec_capture(&probe).await?;
    if code == 0 {
        if ctx.runner.verbose {
            eprintln!("auto: remote dir exists -> delta sync");
        }
        delta_sync(ctx).await
    } else {
        if ctx.runner.verbose {
            eprintln!("auto: cold remote -> tar-gz stream");
        }
        tar_sync(ctx, Compressor::Gzip).await
    }
}

/// Make the remote directory match by tar: delete what's gone here, then
/// stream everything. What to send and what to leave alone comes from the
/// same filter as the delta sync.
async fn tar_sync(ctx: &Context, compressor: Compressor) -> Result<()> {
    let dir_q = ctx.remote_dir_q();
    let de = compressor.decompress_stage();
    // -o: the files are the remote user's, also when that is root.
    let extract = if de.is_empty() {
        format!("tar -xof - -C {dir_q}")
    } else {
        format!("{de} | tar -xof - -C {dir_q}")
    };
    if ctx.runner.dry_run {
        let comp = compressor.compress_prog();
        let pipe = if comp.is_empty() { String::new() } else { format!(" | {comp} -c") };
        ctx.runner.show_line(&format!(
            "tar -C {} -cf - <files>{pipe}  ==>  ssh-exec {}: mkdir -p {dir_q} && {extract}",
            crate::runner::shell_quote(&ctx.project.root.display().to_string()),
            ctx.host
        ));
        return Ok(());
    }
    let ssh = ctx.require_ssh()?;
    let filter = ctx.filter()?;
    let files = agent::local_files(&ctx.project.root, &filter)?;

    // What is there now, and shouldn't be. Files and directories apart, as
    // they are removed differently.
    let find = format!(
        "mkdir -p {dir_q} && cd {dir_q} && find . -path ./target -prune -o ! -type d -print0 && printf '//\\0' && \
         find . -path ./target -prune -o -type d -print0"
    );
    let (code, out) = ssh.exec_capture(&find).await?;
    anyhow::ensure!(code == 0, "cannot list {} on {} (exit code {code})", ctx.remote_dir(), ctx.host);
    let listed: Vec<&str> = out.split(|b| *b == 0).filter_map(|p| std::str::from_utf8(p).ok()).collect();
    let split = listed.iter().position(|p| *p == "//").unwrap_or(listed.len());
    let (there, dirs) = (&listed[..split], listed.get(split + 1..).unwrap_or(&[]));
    let gone = |paths: &[&str], dirs: bool| -> Vec<String> {
        let here: std::collections::HashSet<&str> = files.iter().filter(|m| m.is_dir() == dirs).map(|m| m.path.as_str()).collect();
        let mut gone: Vec<String> = paths
            .iter()
            .filter_map(|p| p.strip_prefix("./"))
            .filter(|p| !p.is_empty() && !here.contains(p) && !filter.excluded(p))
            .map(|p| format!("./{p}"))
            .collect();
        gone.sort_by_key(|p| std::cmp::Reverse(p.matches('/').count()));
        gone
    };
    for (paths, rm) in [(gone(there, false), "rm -f --"), (gone(dirs, true), "rmdir --")] {
        if paths.is_empty() {
            continue;
        }
        let (tx, rx) = mpsc::channel::<bytes::Bytes>(1);
        let list = paths.iter().flat_map(|p| p.bytes().chain([0])).collect::<Vec<u8>>();
        tokio::spawn(async move { tx.send(list.into()).await });
        // A directory that still holds excluded files stays.
        let tolerate = if rm.starts_with("rmdir") { " 2>/dev/null; true" } else { "" };
        let code = ssh.exec_send(&format!("cd {dir_q} && xargs -0 {rm}{tolerate}"), rx).await?;
        anyhow::ensure!(code == 0, "cannot delete old files on {} (exit code {code})", ctx.host);
    }

    // The list goes through a file: there can be more names than fit on a
    // command line. "./" keeps names starting with a dash from being options.
    let list = TempList::new(files.iter().flat_map(|m| b"./".iter().copied().chain(m.path.bytes()).chain([0])).collect())?;
    let tar_args: Vec<String> = vec![
        "-C".into(),
        ctx.project.root.display().to_string(),
        "--no-recursion".into(),
        "--null".into(),
        "-cf".into(),
        "-".into(),
        "-T".into(),
        list.0.display().to_string(),
    ];
    let (tx, rx) = mpsc::channel::<bytes::Bytes>(8);
    let progress = Progress::new(
        match compressor {
            Compressor::None => "sync (tar)",
            Compressor::Gzip => "sync (tar-gz)",
            Compressor::Zstd => "sync (tar-zstd)",
        },
        &ctx.runner,
    );
    let producer = std::thread::spawn(move || run_tar_pipeline(tar_args, compressor, tx, progress));
    let code = ssh.exec_send(&extract, rx).await?;
    producer
        .join()
        .map_err(|_| anyhow::anyhow!("tar pipeline thread panicked"))??;
    drop(list);
    if code != 0 {
        bail!("tar transfer failed with exit code {code}");
    }
    Ok(())
}

/// A private temporary file holding a list; removed when dropped.
struct TempList(PathBuf);

impl TempList {
    fn new(data: Vec<u8>) -> Result<TempList> {
        use std::io::Write as _;
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let path = std::env::temp_dir().join(format!("cargo-remote-{}-{nanos:x}.list", std::process::id()));
        let mut oo = std::fs::OpenOptions::new();
        oo.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            oo.mode(0o600);
        }
        let mut f = oo.open(&path).with_context(|| format!("create {}", path.display()))?;
        let list = TempList(path);
        f.write_all(&data)?;
        Ok(list)
    }
}

impl Drop for TempList {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Run the local `tar [| compress]` pipeline, streaming bytes into `tx`.
fn run_tar_pipeline(
    tar_args: Vec<String>,
    compressor: Compressor,
    tx: mpsc::Sender<bytes::Bytes>,
    mut progress: Progress,
) -> Result<()> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    let mut tar = Command::new("tar")
        .args(&tar_args)
        // macOS tar: no AppleDouble "._x" files.
        .env("COPYFILE_DISABLE", "1")
        .stdout(Stdio::piped())
        .spawn()
        .context("failed to run tar")?;

    let comp_prog = compressor.compress_prog();
    let compress = !comp_prog.is_empty();
    let (mut reader, child): (Box<dyn Read + Send>, Option<std::process::Child>) =
        if compress {
            let mut c = Command::new(comp_prog)
                .arg("-c")
                .stdin(Stdio::from(tar.stdout.take().expect("piped")))
                .stdout(Stdio::piped())
                .spawn()
                .with_context(|| format!("failed to run {comp_prog}"))?;
            (
                Box::new(c.stdout.take().expect("piped")) as Box<dyn Read + Send>,
                Some(c),
            )
        } else {
            (
                Box::new(tar.stdout.take().expect("piped")) as Box<dyn Read + Send>,
                None,
            )
        };

    let mut total = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        total += n as u64;
        progress.add_wire(n as u64);
        if tx.blocking_send(bytes::Bytes::copy_from_slice(&buf[..n])).is_err() {
            break; // receiver gone (remote failed)
        }
    }
    drop(tx);
    let tar_status = tar.wait()?;
    if let Some(mut c) = child {
        let st = c.wait()?;
        anyhow::ensure!(st.success(), "{comp_prog} failed: {st}");
    }
    // GNU tar's 1 is "a file changed as we read it": it was sent, and the
    // next run sends what it has become.
    anyhow::ensure!(tar_status.success() || tar_status.code() == Some(1), "tar failed: {tar_status}");
    progress.finish(&format!("{} streamed", human(total)));
    Ok(())
}

pub fn human(n: u64) -> String {
    if n >= 1 << 20 {
        format!("{:.1} MiB", n as f64 / (1u64 << 20) as f64)
    } else if n >= 1 << 10 {
        format!("{:.1} KiB", n as f64 / (1u64 << 10) as f64)
    } else {
        format!("{n} B")
    }
}
