//! Remote sync agent protocol.
//!
//! The cargo-remote binary is uploaded to the remote once and runs there in
//! `__agent` mode, speaking a small framed protocol over the channel's
//! stdin/stdout. This replaces the external `rsync` binary: file deltas use
//! the rsync algorithm from [`crate::rsync`].
//!
//! Frame: `[u32 LE payload_len][u8 tag][payload]`.
//! Control payloads are JSON; bulk payloads (SIG/PUT/FETCHED) are
//! `[u32 json_len][header json][raw bytes]`.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::progress::Progress;
use crate::rsync;
use crate::ssh::Ssh;

/// Bump when the wire format changes; the client re-uploads the agent then.
pub const PROTOCOL_VERSION: u32 = 3;

/// Full version string printed by `__agent --version` and compared on probe.
pub fn version_string() -> String {
    format!("{}-{}", PROTOCOL_VERSION, env!("CARGO_PKG_VERSION"))
}

/// A short BLAKE2 hash of *this* binary. `__agent --version` reports it so
/// a client installing the agent can verify the installed remote file is
/// exactly the same build, not a planted lookalike that prints the version.
pub fn self_tag() -> Result<String> {
    let exe = std::env::current_exe().context("locate own binary")?;
    let data = std::fs::read(&exe).with_context(|| format!("read {}", exe.display()))?;
    use blake2::Digest;
    let digest = blake2::Blake2b512::digest(&data);
    Ok(digest[..12].iter().map(|b| format!("{b:02x}")).collect())
}

/// What `__agent --version` prints (protocol version + self hash).
pub fn version_line() -> Result<String> {
    Ok(format!("{}+{}", version_string(), self_tag()?))
}

mod tag {
    pub const HELLO: u8 = 1;
    pub const ERROR: u8 = 2;
    pub const SYNC_REQ: u8 = 3;
    pub const LIST: u8 = 4;
    pub const SIG_REQ: u8 = 5;
    pub const SIG: u8 = 6;
    pub const PUT: u8 = 7;
    pub const DELETE: u8 = 8;
    pub const MKDIR: u8 = 9;
    pub const PLAN_DONE: u8 = 10;
    pub const DONE: u8 = 11;
    pub const FETCH_REQ: u8 = 12;
    pub const FETCH_SIG: u8 = 13;
    pub const FETCHED: u8 = 14;
    pub const QUIT: u8 = 15;
    /// A piece of a message too big for one frame; the message's own tag
    /// comes on its last piece (see [`pieces`] and [`Reassembler`]).
    pub const PART: u8 = 16;
}

const KIND_FILE: u8 = 0;
const KIND_DIR: u8 = 1;
const KIND_LINK: u8 = 2;

#[derive(Serialize, Deserialize)]
struct Hello {
    proto: u32,
}

/// One filesystem entry, relative to the synced root.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct FileMeta {
    pub path: String,
    pub len: u64,
    pub mtime: i64,
    pub mode: u32,
    pub kind: u8,
    #[serde(default)]
    pub link: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct SyncReq {
    root: String,
    delete: bool,
    excludes: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct List {
    entries: Vec<FileMeta>,
}

#[derive(Serialize, Deserialize)]
struct Paths {
    paths: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct SigReq {
    paths: Vec<String>,
}

#[derive(Serialize, Deserialize, Default)]
struct SigHdr {
    path: String,
    #[serde(default)]
    block_len: u32,
}

#[derive(Serialize, Deserialize, Default)]
struct FileHdr {
    path: String,
    #[serde(default)]
    mode: u32,
    #[serde(default)]
    mtime: i64,
    #[serde(default)]
    kind: u8,
    #[serde(default)]
    link: Option<String>,
    /// Payload is a delta against the existing file (else full content).
    #[serde(default)]
    delta: bool,
    /// Block size the signature behind `delta` was made with (0 = default).
    #[serde(default)]
    block_len: u32,
    /// For FETCHED: false when the file does not exist on the sender.
    #[serde(default)]
    exists: bool,
    /// Length of the new file — bounds patch() output on delta payloads.
    #[serde(default)]
    len: u64,
}

fn hdr_block_len(h: u32) -> usize {
    if h == 0 { rsync::BLOCK_LEN } else { h as usize }
}

/// Files at or below this size whose metadata matches are content-verified
/// anyway (signature challenge): (len, mtime) alone can be forged by a
/// co-tenant modifying the remote file in place.
const VERIFY_MAX: u64 = 1 << 20;

/// Resolve `rel` under `root`, rejecting anything that would escape it
/// (absolute paths, `..`, Windows prefixes). The wire promise is
/// root-relative paths; this enforces it on the receiving side.
fn resolve_under(root: &Path, rel: &str) -> Result<PathBuf> {
    use std::path::Component;
    let mut out = root.to_path_buf();
    for comp in Path::new(rel).components() {
        match comp {
            Component::Normal(c) => out.push(c),
            Component::CurDir => {}
            _ => anyhow::bail!("refusing path outside the sync root: {rel:?}"),
        }
    }
    Ok(out)
}

/// Basename for a locally-downloaded file from a remote path string:
/// reject separators, Windows traversal, dotfiles of the traversal kind,
/// control characters — the name gets joined into a local directory.
pub(crate) fn checked_basename(rel: &str) -> Result<&str> {
    let name = basename(rel);
    anyhow::ensure!(
        !name.is_empty()
            && !name.contains('\\')
            && !name.bytes().any(|b| b < 0x20 || b == 0x7f)
            && name != "."
            && name != "..",
        "refusing remote file name {rel:?}"
    );
    Ok(name)
}

/// Render remote-supplied text safe for a terminal: control bytes and
/// escape sequences become the replacement character.
pub(crate) fn display_safe(s: &str) -> String {
    s.chars()
        .map(|c| {
            if (c.is_control() && c != '\n' && c != '\t') || c == '\u{7f}' {
                '�'
            } else {
                c
            }
        })
        .collect()
}

/// Read a file for hashing/serving where no walk metadata is available:
/// symlink components are refused (O_NOFOLLOW on unix) so a planted link
/// cannot steer the read outside the tree.
fn read_no_follow(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut oo = std::fs::OpenOptions::new();
    oo.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        oo.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = oo.open(path)?;
    let mut data = Vec::new();
    use std::io::Read as _;
    file.read_to_end(&mut data)?;
    Ok(data)
}

/// Read a file being sent, refusing symlinks swapped in after the walk
/// (O_NOFOLLOW) and verifying it still matches the walked metadata.
fn read_for_send(root: &Path, m: &FileMeta) -> Result<Vec<u8>> {
    let path = root.join(&m.path);
    let mut oo = std::fs::OpenOptions::new();
    oo.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        oo.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = oo.open(&path).with_context(|| format!("open {}", m.path))?;
    let md = file.metadata()?;
    anyhow::ensure!(md.is_file() && md.len() == m.len, "file changed during sync: {}", m.path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        anyhow::ensure!(md.mtime() == m.mtime, "file changed during sync: {}", m.path);
    }
    use std::io::Read as _;
    let mut data = Vec::with_capacity(m.len as usize);
    file.read_to_end(&mut data)?;
    Ok(data)
}

#[derive(Serialize, Deserialize)]
struct Done {
    files: u64,
    bytes: u64,
}

#[derive(Serialize, Deserialize)]
struct FetchReq {
    root: String,
    paths: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct ErrMsg {
    message: String,
}

// ---------------------------------------------------------------------------
// framing helpers
// ---------------------------------------------------------------------------

/// The most one frame on the wire may hold. Writers never send more than
/// [`PART_LEN`] in a frame; this is what a reader accepts from its peer.
const MAX_FRAME: u32 = 64 * 1024 * 1024;

/// How much of a message goes in one frame. A message longer than this is
/// sent as `PART` frames and ends with a frame carrying its own tag, so a
/// file's size is never bounded by a frame's (a debug binary is often over
/// 1 GiB), and the idle timeout is measured between pieces, not across a
/// whole file on a slow link.
const PART_LEN: usize = 8 * 1024 * 1024;

/// The most a reassembled message may hold: a whole file (or its delta) is
/// one message, held in memory. The peer picks the length, so it is bounded.
#[cfg(target_pointer_width = "64")]
const MAX_MESSAGE: usize = 16 * 1024 * 1024 * 1024;
#[cfg(not(target_pointer_width = "64"))]
const MAX_MESSAGE: usize = 1024 * 1024 * 1024;

/// `payload` as the frames that carry it: `PART` frames of `part_len`
/// bytes, then the rest (possibly empty only when the payload is) under
/// `tag`. A payload that fits goes as the single frame it always was.
fn pieces(tag: u8, payload: &[u8], part_len: usize) -> impl Iterator<Item = (u8, &[u8])> {
    let part_len = part_len.max(1);
    // The last piece is never empty unless the payload is: keep 1..=part_len for it.
    let parts = payload.len().saturating_sub(1) / part_len;
    (0..=parts).map(move |i| {
        let start = i * part_len;
        if i == parts { (tag, &payload[start..]) } else { (tag::PART, &payload[start..start + part_len]) }
    })
}

/// Puts a message's frames back together on the reading side.
#[derive(Default)]
struct Reassembler {
    acc: Vec<u8>,
}

impl Reassembler {
    /// Take one frame off the wire. Returns the whole message once its
    /// last frame (any tag but `PART`) is in.
    fn push(&mut self, tag: u8, payload: Vec<u8>) -> Result<Option<(u8, Vec<u8>)>> {
        anyhow::ensure!(
            self.acc.len().checked_add(payload.len()).is_some_and(|n| n <= MAX_MESSAGE),
            "message too large: over {} bytes",
            MAX_MESSAGE
        );
        if tag == tag::PART {
            anyhow::ensure!(!payload.is_empty(), "empty message part");
            if self.acc.is_empty() {
                self.acc = payload;
            } else {
                self.acc.extend_from_slice(&payload);
            }
            return Ok(None);
        }
        if self.acc.is_empty() {
            return Ok(Some((tag, payload)));
        }
        let mut whole = std::mem::take(&mut self.acc);
        whole.extend_from_slice(&payload);
        Ok(Some((tag, whole)))
    }

    /// Whether a message is half-received (the peer went away mid-file).
    fn pending(&self) -> usize {
        self.acc.len()
    }
}

/// Bound on silence mid-protocol (a completed frame resets it).
const FRAME_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

fn pack_hdr<T: Serialize>(hdr: &T, data: &[u8]) -> Result<Vec<u8>> {
    let j = serde_json::to_vec(hdr)?;
    let mut out = Vec::with_capacity(4 + j.len() + data.len());
    out.extend_from_slice(&(j.len() as u32).to_le_bytes());
    out.extend_from_slice(&j);
    out.extend_from_slice(data);
    Ok(out)
}

/// JSON headers are tiny; the u32 length comes from the peer.
const MAX_HDR_JSON: usize = 1 << 20;

fn unpack_hdr<'a, T: serde::de::DeserializeOwned>(payload: &'a [u8]) -> Result<(T, &'a [u8])> {
    anyhow::ensure!(payload.len() >= 4, "short data frame");
    let jlen = u32::from_le_bytes(payload[..4].try_into().expect("4 bytes")) as usize;
    anyhow::ensure!(jlen <= MAX_HDR_JSON, "data frame header too large: {jlen}");
    anyhow::ensure!(payload.len() >= 4 + jlen, "short data frame header");
    let hdr: T = serde_json::from_slice(&payload[4..4 + jlen])?;
    Ok((hdr, &payload[4 + jlen..]))
}

/// Frame I/O over a russh channel (client side).
pub struct ChannelIo {
    ch: crate::ssh::ClientChannel,
    buf: Vec<u8>,
    /// Captured remote stderr (tail), for error messages.
    stderr_tail: Vec<u8>,
    parts: Reassembler,
}

impl ChannelIo {
    pub fn new(ch: crate::ssh::ClientChannel) -> Self {
        ChannelIo {
            ch,
            buf: Vec::new(),
            stderr_tail: Vec::new(),
            parts: Reassembler::default(),
        }
    }

    /// The next whole message (its `PART` frames put back together).
    pub async fn read_frame(&mut self) -> Result<Option<(u8, Vec<u8>)>> {
        loop {
            let Some((tag, payload)) = self.read_raw_frame().await? else {
                anyhow::ensure!(
                    self.parts.pending() == 0,
                    "agent channel closed in the middle of a message ({} bytes in); agent stderr tail: {}",
                    self.parts.pending(),
                    display_safe(&String::from_utf8_lossy(&self.stderr_tail))
                );
                return Ok(None);
            };
            if let Some(msg) = self.parts.push(tag, payload)? {
                return Ok(Some(msg));
            }
        }
    }

    async fn read_raw_frame(&mut self) -> Result<Option<(u8, Vec<u8>)>> {
        loop {
            if self.buf.len() >= 5 {
                let len =
                    u32::from_le_bytes(self.buf[..4].try_into().expect("4 bytes")) as usize;
                anyhow::ensure!(len as u32 <= MAX_FRAME, "frame too large: {len}");
                if self.buf.len() >= 5 + len {
                    let tag = self.buf[4];
                    let payload: Vec<u8> = self.buf[5..5 + len].to_vec();
                    self.buf.drain(..5 + len);
                    return Ok(Some((tag, payload)));
                }
            }
            // A live-but-evasive server may trickle forever; bound the wait.
            let msg = tokio::time::timeout(FRAME_IDLE_TIMEOUT, self.ch.wait()).await;
            match msg {
                Ok(Some(russh::ChannelMsg::Data { data })) => self.buf.extend_from_slice(&data),
                Ok(Some(russh::ChannelMsg::ExtendedData { data, ext: 1 })) => {
                    self.stderr_tail.extend_from_slice(&data);
                    if self.stderr_tail.len() > 64 * 1024 {
                        let cut = self.stderr_tail.len() - 64 * 1024;
                        self.stderr_tail.drain(..cut);
                    }
                }
                Ok(Some(russh::ChannelMsg::Close)) | Ok(None) => {
                    if self.buf.is_empty() {
                        return Ok(None);
                    }
                    bail!(
                        "agent channel closed with {} unprocessed bytes; agent stderr tail: {}",
                        self.buf.len(),
                        display_safe(&String::from_utf8_lossy(&self.stderr_tail))
                    );
                }
                Err(_) => bail!("agent idle: no data for {}s", FRAME_IDLE_TIMEOUT.as_secs()),
                _ => {}
            }
        }
    }

    /// Send a message, in as many frames as it needs.
    pub async fn write_frame(&mut self, tag: u8, payload: &[u8]) -> Result<()> {
        anyhow::ensure!(payload.len() <= MAX_MESSAGE, "message too large: {} bytes", payload.len());
        for (t, piece) in pieces(tag, payload, PART_LEN) {
            let mut v = Vec::with_capacity(5 + piece.len());
            v.extend_from_slice(&(piece.len() as u32).to_le_bytes());
            v.push(t);
            v.extend_from_slice(piece);
            self.ch.data_bytes(v).await?;
        }
        Ok(())
    }

    /// Tail of the agent's stderr, for error messages.
    pub fn stderr_tail(&self) -> String {
        String::from_utf8_lossy(&self.stderr_tail).trim().to_string()
    }

    pub async fn write_json<T: Serialize>(&mut self, tag: u8, v: &T) -> Result<()> {
        self.write_frame(tag, &serde_json::to_vec(v)?).await
    }
}

/// Frame I/O over process stdio (agent side).
struct StdIo {
    r: tokio::io::Stdin,
    w: tokio::io::Stdout,
    parts: Reassembler,
}

impl StdIo {
    /// The next whole message (its `PART` frames put back together).
    async fn read_frame(&mut self) -> Result<Option<(u8, Vec<u8>)>> {
        loop {
            let Some((tag, payload)) = self.read_raw_frame().await? else {
                anyhow::ensure!(self.parts.pending() == 0, "client disconnected in the middle of a message");
                return Ok(None);
            };
            if let Some(msg) = self.parts.push(tag, payload)? {
                return Ok(Some(msg));
            }
        }
    }

    async fn read_raw_frame(&mut self) -> Result<Option<(u8, Vec<u8>)>> {
        use tokio::io::AsyncReadExt;
        let mut lenb = [0u8; 4];
        match self.r.read_exact(&mut lenb).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let len = u32::from_le_bytes(lenb);
        anyhow::ensure!(len <= MAX_FRAME, "frame too large: {len}");
        let mut tag = [0u8; 1];
        self.r.read_exact(&mut tag).await?;
        let mut payload = vec![0u8; len as usize];
        self.r.read_exact(&mut payload).await?;
        Ok(Some((tag[0], payload)))
    }

    /// Send a message, in as many frames as it needs.
    async fn write_frame(&mut self, tag: u8, payload: &[u8]) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        anyhow::ensure!(payload.len() <= MAX_MESSAGE, "message too large: {} bytes", payload.len());
        for (t, piece) in pieces(tag, payload, PART_LEN) {
            let mut head = [0u8; 5];
            head[..4].copy_from_slice(&(piece.len() as u32).to_le_bytes());
            head[4] = t;
            self.w.write_all(&head).await?;
            self.w.write_all(piece).await?;
        }
        self.w.flush().await?;
        Ok(())
    }

    async fn write_json<T: Serialize>(&mut self, tag: u8, v: &T) -> Result<()> {
        self.write_frame(tag, &serde_json::to_vec(v)?).await
    }
}

// ---------------------------------------------------------------------------
// tree walking (shared semantics on both sides)
// ---------------------------------------------------------------------------

/// Root-anchored directory exclusion ("target" matches "target" and
/// "target/x" but not "src/target").
pub fn excluded(rel: &str, excludes: &[String]) -> bool {
    excludes
        .iter()
        .any(|e| rel == e || rel.starts_with(&format!("{e}/")))
}

/// A signature for `file_len` bytes has ceil(len/block_len) records of 32
/// bytes; anything larger is a hostile/corrupt peer inflating memory.
fn check_sig_size(file_len: u64, block_len: usize, sig_bytes: usize) -> Result<()> {
    let blocks = file_len.div_ceil(block_len.max(1) as u64);
    let max = (blocks as usize).saturating_mul(32);
    anyhow::ensure!(
        sig_bytes <= max,
        "oversized signature: {sig_bytes} bytes for a {file_len}-byte file (max {max})"
    );
    Ok(())
}

fn entry_mode(md: &std::fs::Metadata, #[allow(unused)] is_dir: bool) -> u32 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        md.permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        if is_dir { 0o755 } else { 0o644 }
    }
}

/// Recursively list `root` (excluding `excludes`), sorted by path.
/// A missing root yields an empty list.
pub fn walk(root: &Path, excludes: &[String]) -> Result<Vec<FileMeta>> {
    let mut out = Vec::new();
    if root.is_dir() {
        walk_into(root, PathBuf::new().as_path(), excludes, &mut out)?;
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn walk_into(root: &Path, rel: &Path, excludes: &[String], out: &mut Vec<FileMeta>) -> Result<()> {
    for entry in std::fs::read_dir(root.join(rel))? {
        let entry = entry?;
        let child_rel = rel.join(entry.file_name());
        let rel_str = child_rel.to_string_lossy().replace('\\', "/");
        if excluded(&rel_str, excludes) {
            continue;
        }
        let md = entry.metadata()?; // DirEntry::metadata does not follow symlinks
        let ft = md.file_type();
        let mtime = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if ft.is_dir() {
            out.push(FileMeta {
                path: rel_str.clone(),
                len: 0,
                mtime,
                mode: entry_mode(&md, true),
                kind: KIND_DIR,
                link: None,
            });
            walk_into(root, &child_rel, excludes, out)?;
        } else if ft.is_symlink() {
            let target = std::fs::read_link(root.join(&child_rel))
                .map(|t| t.to_string_lossy().into_owned())
                .unwrap_or_default();
            out.push(FileMeta {
                path: rel_str,
                len: 0,
                mtime,
                mode: 0o777,
                kind: KIND_LINK,
                link: Some(target),
            });
        } else if ft.is_file() {
            out.push(FileMeta {
                path: rel_str,
                len: md.len(),
                mtime,
                mode: entry_mode(&md, false),
                kind: KIND_FILE,
                link: None,
            });
        }
    }
    Ok(())
}

fn same_entry(l: &FileMeta, r: &FileMeta) -> bool {
    if l.kind != r.kind {
        return false;
    }
    match l.kind {
        KIND_FILE => l.len == r.len && l.mtime == r.mtime,
        KIND_LINK => l.link == r.link,
        _ => true, // dirs: existence is enough
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn expand_tilde(p: &str) -> PathBuf {
    if p == "~" {
        if let Some(h) = std::env::home_dir() {
            return h;
        }
    } else if let Some(rest) = p.strip_prefix("~/")
        && let Some(h) = std::env::home_dir()
    {
        return h.join(rest);
    }
    PathBuf::from(p)
}

// ---------------------------------------------------------------------------
// client side
// ---------------------------------------------------------------------------

pub struct Agent {
    io: ChannelIo,
}

pub struct SyncStats {
    pub files: usize,
    pub sent_bytes: u64,
    pub full_bytes: u64,
}

impl Agent {
    /// Start the agent on the remote and check the protocol version.
    pub async fn start(ssh: &Ssh, agent_path_q: &str) -> Result<Agent> {
        let ch = ssh.open_exec_channel(&format!("{agent_path_q} __agent")).await?;
        let mut io = ChannelIo::new(ch);
        let hello = io.read_frame().await?;
        let (t, payload) = hello.ok_or_else(|| {
            let tail = display_safe(&io.stderr_tail());
            if tail.is_empty() {
                anyhow::anyhow!("agent exited before HELLO")
            } else {
                anyhow::anyhow!("agent exited before HELLO; remote stderr: {tail}")
            }
        })?;
        if t == tag::ERROR {
            let e: ErrMsg = serde_json::from_slice(&payload)?;
            bail!("remote agent error: {}", display_safe(&e.message));
        }
        anyhow::ensure!(t == tag::HELLO, "agent: expected HELLO, got tag {t}");
        let hello: Hello = serde_json::from_slice(&payload)?;
        anyhow::ensure!(
            hello.proto == PROTOCOL_VERSION,
            "agent protocol mismatch: remote {} vs local {PROTOCOL_VERSION}",
            hello.proto
        );
        Ok(Agent { io })
    }

    pub async fn quit(mut self) -> Result<()> {
        let _ = self.io.write_frame(tag::QUIT, &[]).await;
        Ok(())
    }

    /// Sync `local_root` to `remote_root` on the agent's host, reporting
    /// live status to `progress`.
    pub async fn sync(
        &mut self,
        local_root: &Path,
        remote_root: &str,
        excludes: &[String],
        delete: bool,
        progress: &mut Progress,
    ) -> Result<SyncStats> {
        progress.status("scanning local files...");
        let local = walk(local_root, excludes)?;
        progress.status("fetching remote file list...");
        self.io
            .write_json(
                tag::SYNC_REQ,
                &SyncReq {
                    root: remote_root.to_string(),
                    delete,
                    excludes: excludes.to_vec(),
                },
            )
            .await?;
        let (t, payload) = self.expect(tag::LIST).await?;
        let _ = t;
        let list: List = serde_json::from_slice(&payload)?;

        let remote_map: std::collections::HashMap<&str, &FileMeta> = list
            .entries
            .iter()
            .map(|m| (m.path.as_str(), m))
            .collect();
        let local_map: std::collections::HashMap<&str, &FileMeta> =
            local.iter().map(|m| (m.path.as_str(), m)).collect();

        // Plan.
        let mut mkdirs = Vec::new();
        let mut sends: Vec<&FileMeta> = Vec::new();
        let mut sig_wanted: Vec<String> = Vec::new();
        let mut verify: Vec<&FileMeta> = Vec::new();
        for m in &local {
            match remote_map.get(m.path.as_str()) {
                None => {
                    if m.kind == KIND_DIR {
                        mkdirs.push(m.path.clone());
                    } else {
                        sends.push(m);
                    }
                }
                Some(r) if !same_entry(m, r) => {
                    sends.push(m);
                    if m.kind == KIND_FILE && r.kind == KIND_FILE && r.len > 0 {
                        sig_wanted.push(m.path.clone());
                    }
                }
                Some(_) => {
                    // (len, mtime) alone can be forged in place remotely;
                    // spot-verify small files by content signature.
                    if m.kind == KIND_FILE && m.len > 0 && m.len <= VERIFY_MAX {
                        verify.push(m);
                    }
                }
            }
        }
        let mut deletes: Vec<&FileMeta> = Vec::new();
        if delete {
            for r in &list.entries {
                if !local_map.contains_key(r.path.as_str()) {
                    deletes.push(r);
                }
            }
            // Deepest paths first, directories last so they can be removed.
            deletes.sort_by(|a, b| {
                b.path
                    .matches('/')
                    .count()
                    .cmp(&a.path.matches('/').count())
                    .then(b.path.cmp(&a.path))
            });
        }

        // Execute the plan.
        if !mkdirs.is_empty() {
            self.io
                .write_json(tag::MKDIR, &Paths { paths: mkdirs })
                .await?;
        }
        let verify_paths: Vec<String> = verify.iter().map(|m| m.path.clone()).collect();
        if !sig_wanted.is_empty() || !verify_paths.is_empty() {
            let mut req = sig_wanted.clone();
            req.extend(verify_paths.iter().cloned());
            self.io.write_json(tag::SIG_REQ, &SigReq { paths: req }).await?;
        }

        // Collect signatures (agent answers with exactly one SIG per path).
        // The remote reads and checksums each file, so this can take a
        // while on large trees: report it as its own phase. Each payload is
        // bound-checked against the remote file's listed length so a
        // hostile agent cannot inflate memory.
        let sig_total = sig_wanted.len() + verify_paths.len();
        let mut sigs: std::collections::HashMap<String, (u32, Vec<rsync::BlockSig>)> =
            std::collections::HashMap::new();
        for (i, p) in sig_wanted.iter().enumerate() {
            progress.status(&format!(
                "collecting remote signatures: {}/{sig_total}",
                i + 1,
            ));
            let (t, payload) = self.expect(tag::SIG).await?;
            let _ = t;
            let (hdr, data): (SigHdr, _) = unpack_hdr(&payload)?;
            if !data.is_empty() {
                let listed = remote_map.get(p.as_str()).map(|m| m.len).unwrap_or(0);
                check_sig_size(listed, hdr_block_len(hdr.block_len), data.len())?;
                sigs.insert(
                    hdr.path,
                    (hdr.block_len, rsync::sig_from_bytes(data)?),
                );
            }
        }
        // Content-verify the matched-in-metadata small files; a mismatch
        // means the remote copy was changed without us (resend it fully).
        for (i, m) in verify.iter().enumerate() {
            progress.status(&format!(
                "verifying unchanged files: {}/{sig_total}",
                sig_wanted.len() + i + 1,
            ));
            let (t, payload) = self.expect(tag::SIG).await?;
            let _ = t;
            let (hdr, data): (SigHdr, _) = unpack_hdr(&payload)?;
            anyhow::ensure!(
                hdr.path == m.path,
                "agent answered SIG for {:?} instead of {:?}",
                hdr.path,
                m.path
            );
            let local_data = read_for_send(local_root, m)?;
            let bl = hdr_block_len(hdr.block_len);
            check_sig_size(m.len, bl, data.len())?;
            let mine = rsync::signature(&local_data, bl);
            let remote_sig = rsync::sig_from_bytes(data)?;
            if mine != remote_sig {
                sends.push(m);
            }
        }
        progress.clear_status();

        let total_files = sends.iter().filter(|m| m.kind == KIND_FILE).count() as u64;
        let total_bytes: u64 = sends
            .iter()
            .filter(|m| m.kind == KIND_FILE)
            .map(|m| m.len)
            .sum();
        progress.set_totals(Some(total_bytes), Some(total_files));

        let mut stats = SyncStats {
            files: 0,
            sent_bytes: 0,
            full_bytes: 0,
        };
        for m in &sends {
            let hdr = FileHdr {
                path: m.path.clone(),
                mode: m.mode,
                mtime: m.mtime,
                kind: m.kind,
                link: m.link.clone(),
                delta: false,
                block_len: 0,
                exists: true,
                len: m.len,
            };
            if m.kind != KIND_FILE {
                self.io
                    .write_frame(tag::PUT, &pack_hdr(&hdr, &[])?)
                    .await?;
                continue;
            }
            let data = read_for_send(local_root, m)?;
            stats.files += 1;
            stats.full_bytes += data.len() as u64;
            let payload = match sigs.get(&m.path) {
                Some((bl, sig)) => {
                    let d = rsync::delta(&data, sig, *bl as usize);
                    if d.len() < data.len() {
                        let hdr = FileHdr {
                            delta: true,
                            block_len: *bl,
                            ..hdr
                        };
                        pack_hdr(&hdr, &d)?
                    } else {
                        pack_hdr(&hdr, &data)?
                    }
                }
                None => pack_hdr(&hdr, &data)?,
            };
            stats.sent_bytes += payload.len() as u64;
            self.io.write_frame(tag::PUT, &payload).await?;
            progress.advance(data.len() as u64, payload.len() as u64);
            progress.inc_file();
        }

        if !deletes.is_empty() {
            self.io
                .write_json(
                    tag::DELETE,
                    &Paths {
                        paths: deletes.iter().map(|m| m.path.clone()).collect(),
                    },
                )
                .await?;
        }
        self.io.write_frame(tag::PLAN_DONE, &[]).await?;
        let (_, payload) = self.expect(tag::DONE).await?;
        let done: Done = serde_json::from_slice(&payload)?;
        let _ = done;
        Ok(stats)
    }

    /// Fetch `rel_paths` (relative to `remote_root`) into `dest_dir` (by
    /// basename), using deltas against existing local files, reporting
    /// live status to `progress`.
    /// Returns the basenames written.
    pub async fn fetch(
        &mut self,
        remote_root: &str,
        rel_paths: &[String],
        dest_dir: &Path,
        progress: &mut Progress,
    ) -> Result<Vec<String>> {
        self.io
            .write_json(
                tag::FETCH_REQ,
                &FetchReq {
                    root: remote_root.to_string(),
                    paths: rel_paths.to_vec(),
                },
            )
            .await?;
        // Send one signature per requested file (empty when we have no basis).
        for (i, rel) in rel_paths.iter().enumerate() {
            progress.status(&format!(
                "computing local signatures: {}/{}",
                i + 1,
                rel_paths.len()
            ));
            let local = dest_dir.join(basename(rel));
            let (sig, bl) = match std::fs::read(&local) {
                Ok(old) if !old.is_empty() => {
                    let bl = rsync::block_len_for(old.len() as u64);
                    (rsync::sig_to_bytes(&rsync::signature(&old, bl)), bl)
                }
                _ => (Vec::new(), rsync::BLOCK_LEN),
            };
            let hdr = SigHdr {
                path: rel.clone(),
                block_len: bl as u32,
            };
            self.io
                .write_frame(tag::FETCH_SIG, &pack_hdr(&hdr, &sig)?)
                .await?;
        }
        progress.clear_status();

        let mut written = Vec::new();
        for rel in rel_paths {
            let (_, payload) = self.expect(tag::FETCHED).await?;
            progress.add_wire(payload.len() as u64);
            progress.inc_file();
            let (hdr, data): (FileHdr, _) = unpack_hdr(&payload)?;
            anyhow::ensure!(
                hdr.path == *rel,
                "agent answered fetch for {:?} instead of {rel:?}",
                hdr.path
            );
            if !hdr.exists {
                eprintln!(
                    "cargo-remote: {} vanished on remote, skipped",
                    display_safe(rel)
                );
                continue;
            }
            let name = checked_basename(rel)?;
            let dest = dest_dir.join(name);
            let content = if hdr.delta {
                let old = std::fs::read(&dest).unwrap_or_default();
                let expected = usize::try_from(hdr.len)
                    .map_err(|_| anyhow::anyhow!("file too large for this platform"))?;
                rsync::patch(&old, data, hdr_block_len(hdr.block_len), expected)?
            } else {
                data.to_vec()
            };
            write_file_atomic(&dest, &content, hdr.mode, hdr.mtime)?;
            written.push(name.to_string());
        }
        let (_, payload) = self.expect(tag::DONE).await?;
        let _: Done = serde_json::from_slice(&payload)?;
        Ok(written)
    }

    async fn expect(&mut self, want: u8) -> Result<(u8, Vec<u8>)> {
        let (t, payload) = self
            .io
            .read_frame()
            .await?
            .ok_or_else(|| anyhow::anyhow!("agent closed connection unexpectedly"))?;
        if t == tag::ERROR {
            let e: ErrMsg = serde_json::from_slice(&payload)?;
            bail!("remote agent error: {}", display_safe(&e.message));
        }
        anyhow::ensure!(t == want, "agent: expected tag {want}, got {t}");
        Ok((t, payload))
    }
}

// ---------------------------------------------------------------------------
// agent side (runs on the remote as `cargo-remote __agent`)
// ---------------------------------------------------------------------------

/// Serve the agent protocol on stdin/stdout. Only frames go to stdout.
pub async fn serve() -> Result<()> {
    let mut io = StdIo {
        r: tokio::io::stdin(),
        w: tokio::io::stdout(),
        parts: Reassembler::default(),
    };
    io.write_json(
        tag::HELLO,
        &Hello {
            proto: PROTOCOL_VERSION,
        },
    )
    .await?;
    loop {
        let Some((t, payload)) = io.read_frame().await? else {
            return Ok(());
        };
        let result = match t {
            tag::SYNC_REQ => {
                let req: SyncReq = serde_json::from_slice(&payload)?;
                serve_sync(&mut io, req).await
            }
            tag::FETCH_REQ => {
                let req: FetchReq = serde_json::from_slice(&payload)?;
                serve_fetch(&mut io, req).await
            }
            tag::QUIT => return Ok(()),
            _ => Err(anyhow::anyhow!("unexpected tag {t}")),
        };
        if let Err(e) = result {
            let _ = io
                .write_json(
                    tag::ERROR,
                    &ErrMsg {
                        message: format!("{e:#}"),
                    },
                )
                .await;
            return Err(e);
        }
    }
}

static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Unguessable staging path next to `dest`: a pre-planted symlink under a
/// predictable name is the classic attack, so the name carries pid, a
/// counter, and time — and creation uses O_EXCL.
fn tmp_path_for(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "x".into());
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dest.with_file_name(format!(
        ".{name}.tmp-{}-{seq}-{:x}",
        std::process::id(),
        nanos
    ))
}

/// Write `content` to `dest` atomically, then apply mode (masked to 0777)
/// and mtime (clamped to the past). The temp file is created with O_EXCL
/// and cleaned up on failure.
fn write_file_atomic(dest: &Path, content: &[u8], mode: u32, mtime: i64) -> Result<()> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = tmp_path_for(dest);
    let res = (|| -> Result<()> {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(content)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            f.set_permissions(std::fs::Permissions::from_mode(mode & 0o777))?;
        }
        let now = filetime::FileTime::now();
        let clamped = mtime.clamp(0, now.unix_seconds());
        filetime::set_file_handle_times(&f, None, Some(filetime::FileTime::from_unix_time(clamped, 0)))?;
        drop(f);
        std::fs::rename(&tmp, dest)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

async fn serve_sync(io: &mut StdIo, req: SyncReq) -> Result<()> {
    let root = expand_tilde(&req.root);
    let entries = walk(&root, &req.excludes)?;
    io.write_json(tag::LIST, &List { entries }).await?;

    let mut files = 0u64;
    let mut bytes = 0u64;
    loop {
        let Some((t, payload)) = io.read_frame().await? else {
            bail!("client disconnected mid-sync");
        };
        match t {
            tag::MKDIR => {
                let p: Paths = serde_json::from_slice(&payload)?;
                for d in &p.paths {
                    std::fs::create_dir_all(resolve_under(&root, d)?)?;
                }
            }
            tag::DELETE => {
                let p: Paths = serde_json::from_slice(&payload)?;
                for d in &p.paths {
                    let path = resolve_under(&root, d)?;
                    let md = std::fs::symlink_metadata(&path);
                    match md {
                        Ok(m) if m.is_dir() => {
                            let _ = std::fs::remove_dir(&path);
                        }
                        Ok(_) => {
                            let _ = std::fs::remove_file(&path);
                        }
                        Err(_) => {}
                    }
                }
            }
            tag::SIG_REQ => {
                let r: SigReq = serde_json::from_slice(&payload)?;
                for rel in &r.paths {
                    let path = resolve_under(&root, rel)?;
                    let (sig, bl) = match read_no_follow(&path) {
                        Ok(data) if !data.is_empty() => {
                            let bl = rsync::block_len_for(data.len() as u64);
                            (rsync::sig_to_bytes(&rsync::signature(&data, bl)), bl)
                        }
                        _ => (Vec::new(), rsync::BLOCK_LEN),
                    };
                    let hdr = SigHdr {
                        path: rel.clone(),
                        block_len: bl as u32,
                    };
                    io.write_frame(tag::SIG, &pack_hdr(&hdr, &sig)?).await?;
                }
            }
            tag::PUT => {
                let (hdr, data): (FileHdr, _) = unpack_hdr(&payload)?;
                apply_put(&root, &hdr, data)?;
                if hdr.kind == KIND_FILE {
                    files += 1;
                    bytes += data.len() as u64;
                }
            }
            tag::PLAN_DONE => break,
            _ => bail!("unexpected tag {t} during sync"),
        }
    }
    io.write_json(tag::DONE, &Done { files, bytes }).await?;
    Ok(())
}

fn apply_put(root: &Path, hdr: &FileHdr, data: &[u8]) -> Result<()> {
    let dest = resolve_under(root, &hdr.path)?;
    match hdr.kind {
        KIND_DIR => {
            std::fs::create_dir_all(&dest)?;
        }
        KIND_LINK => {
            let target = hdr.link.clone().unwrap_or_default();
            // Symlink targets obey the same confinement rule as paths:
            // relative, no `..`, no absolute components.
            {
                use std::path::Component;
                for comp in Path::new(&target).components() {
                    anyhow::ensure!(
                        matches!(comp, Component::Normal(_) | Component::CurDir),
                        "symlink target {target:?} escapes the sync root"
                    );
                }
            }
            let _ = std::fs::remove_file(&dest);
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &dest)?;
            #[cfg(not(unix))]
            bail!("symlinks are only supported on unix remotes");
        }
        _ => {
            let content = if hdr.delta {
                let old = std::fs::read(&dest).unwrap_or_default();
                let expected = usize::try_from(hdr.len)
                    .map_err(|_| anyhow::anyhow!("file too large for this platform"))?;
                rsync::patch(&old, data, hdr_block_len(hdr.block_len), expected)?
            } else {
                data.to_vec()
            };
            write_file_atomic(&dest, &content, hdr.mode, hdr.mtime)?;
        }
    }
    Ok(())
}

async fn serve_fetch(io: &mut StdIo, req: FetchReq) -> Result<()> {
    let root = expand_tilde(&req.root);

    // Read one signature per requested path.
    let mut sigs: std::collections::HashMap<String, (u32, Vec<rsync::BlockSig>)> =
        std::collections::HashMap::new();
    for _ in 0..req.paths.len() {
        let Some((t, payload)) = io.read_frame().await? else {
            bail!("client disconnected during fetch");
        };
        anyhow::ensure!(t == tag::FETCH_SIG, "expected FETCH_SIG, got {t}");
        let (hdr, data): (SigHdr, _) = unpack_hdr(&payload)?;
        if !data.is_empty() {
            sigs.insert(hdr.path, (hdr.block_len, rsync::sig_from_bytes(data)?));
        }
    }

    let mut files = 0u64;
    let mut bytes = 0u64;
    for rel in &req.paths {
        let path = resolve_under(&root, rel)?;
        match read_no_follow(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let hdr = FileHdr {
                    path: rel.clone(),
                    exists: false,
                    ..Default::default()
                };
                io.write_frame(tag::FETCHED, &pack_hdr(&hdr, &[])?).await?;
            }
            Err(e) => return Err(e.into()),
            Ok(data) => {
                let md = std::fs::symlink_metadata(&path)?;
                let mtime = md
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                let mut hdr = FileHdr {
                    path: rel.clone(),
                    mode: entry_mode(&md, false),
                    mtime,
                    kind: KIND_FILE,
                    link: None,
                    delta: false,
                    block_len: 0,
                    exists: true,
                    len: data.len() as u64,
                };
                let payload = match sigs.get(rel) {
                    Some((bl, sig)) => {
                        let d = rsync::delta(&data, sig, *bl as usize);
                        if d.len() < data.len() {
                            hdr.delta = true;
                            hdr.block_len = *bl;
                            pack_hdr(&hdr, &d)?
                        } else {
                            pack_hdr(&hdr, &data)?
                        }
                    }
                    None => pack_hdr(&hdr, &data)?,
                };
                bytes += payload.len() as u64;
                files += 1;
                io.write_frame(tag::FETCHED, &payload).await?;
            }
        }
    }
    io.write_json(tag::DONE, &Done { files, bytes }).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(path: &str, len: u64, mtime: i64, kind: u8) -> FileMeta {
        FileMeta {
            path: path.to_string(),
            len,
            mtime,
            mode: 0o644,
            kind,
            link: None,
        }
    }

    #[test]
    fn excludes_are_root_anchored() {
        let ex = vec!["target".to_string(), ".git".to_string()];
        assert!(excluded("target", &ex));
        assert!(excluded("target/foo.rs", &ex));
        assert!(excluded(".git", &ex));
        assert!(!excluded("src/target", &ex));
        assert!(!excluded("src/main.rs", &ex));
    }

    #[test]
    fn walk_lists_files_dirs_and_links() {
        let dir = std::env::temp_dir().join(format!("cargo-remote-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src/deep")).unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("src/main.rs"), b"fn main() {}").unwrap();
        std::fs::write(dir.join("src/deep/x.rs"), b"x").unwrap();
        std::fs::write(dir.join("target/ignored"), b"t").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("src/main.rs", dir.join("link.rs")).unwrap();

        let entries = walk(&dir, &["target".to_string()]).unwrap();
        let paths: Vec<&str> = entries.iter().map(|m| m.path.as_str()).collect();
        assert!(paths.contains(&"src"));
        assert!(paths.contains(&"src/main.rs"));
        assert!(paths.contains(&"src/deep/x.rs"));
        assert!(!paths.contains(&"target"));
        assert!(!paths.contains(&"target/ignored"));
        #[cfg(unix)]
        {
            let link = entries.iter().find(|m| m.path == "link.rs").unwrap();
            assert_eq!(link.kind, KIND_LINK);
            assert_eq!(link.link.as_deref(), Some("src/main.rs"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hdr_pack_unpack_roundtrip() {
        let hdr = FileHdr {
            path: "a/b.rs".into(),
            mode: 0o644,
            mtime: 123,
            kind: KIND_FILE,
            link: None,
            delta: true,
            block_len: 4096,
            exists: true,
            len: 13,
        };
        let payload = pack_hdr(&hdr, b"payload-bytes").unwrap();
        let (got, data): (FileHdr, _) = unpack_hdr(&payload).unwrap();
        assert_eq!(got.path, "a/b.rs");
        assert!(got.delta);
        assert_eq!(data, b"payload-bytes");
    }

    #[test]
    fn a_message_of_any_size_survives_its_frames() {
        for len in [0usize, 1, 9, 10, 11, 20, 21, 95, 100, 101, 1000] {
            let payload: Vec<u8> = (0..len).map(|i| (i * 7 % 251) as u8).collect();
            let frames: Vec<(u8, Vec<u8>)> = pieces(tag::FETCHED, &payload, 10).map(|(t, p)| (t, p.to_vec())).collect();
            // One frame when it fits; every frame but the last is a full PART.
            assert_eq!(frames.len(), len.max(1).div_ceil(10), "{len}");
            assert_eq!(frames.last().unwrap().0, tag::FETCHED);
            for (t, p) in &frames[..frames.len() - 1] {
                assert_eq!((*t, p.len()), (tag::PART, 10), "{len}");
            }
            assert!(len == 0 || !frames.last().unwrap().1.is_empty(), "{len}");
            let mut r = Reassembler::default();
            let mut got = None;
            for (t, p) in frames {
                assert!(got.is_none());
                got = r.push(t, p).unwrap();
            }
            assert_eq!(got, Some((tag::FETCHED, payload)), "{len}");
            assert_eq!(r.pending(), 0);
        }
    }

    #[test]
    fn frames_stay_small_whatever_the_file() {
        // What broke on a 1 GiB debug binary: one frame per file.
        assert!(PART_LEN as u64 <= MAX_FRAME as u64);
        let big = vec![0u8; PART_LEN * 2 + 5];
        assert!(pieces(tag::PUT, &big, PART_LEN).all(|(_, p)| p.len() <= PART_LEN));
        assert_eq!(pieces(tag::PUT, &big, PART_LEN).count(), 3);
    }

    #[test]
    fn a_message_cut_short_or_malformed_is_refused() {
        let mut r = Reassembler::default();
        assert!(r.push(tag::PART, vec![1, 2, 3]).unwrap().is_none());
        assert_eq!(r.pending(), 3);
        assert!(Reassembler::default().push(tag::PART, Vec::new()).is_err());
        // Messages between parts keep their own tags.
        assert_eq!(Reassembler::default().push(tag::DONE, vec![9]).unwrap(), Some((tag::DONE, vec![9])));
    }

    #[test]
    fn sig_size_bound() {
        // 1 MiB file & 32 KiB blocks -> 32 blocks -> 1024 sig bytes max.
        assert!(check_sig_size(1 << 20, 32 * 1024, 1024).is_ok());
        assert!(check_sig_size(1 << 20, 32 * 1024, 1025).is_err());
        assert!(check_sig_size(0, 32 * 1024, 1).is_err());
        // A 1 TiB file with 64 KiB blocks has 2^24 blocks -> 2^29 sig bytes.
        assert!(check_sig_size(1 << 40, 64 * 1024, 1 << 29).is_ok());
        assert!(check_sig_size(1 << 40, 64 * 1024, (1 << 29) + 1).is_err());
    }

    #[test]
    fn same_entry_compare() {
        let a = meta("f", 10, 100, KIND_FILE);
        assert!(same_entry(&a, &meta("f", 10, 100, KIND_FILE)));
        assert!(!same_entry(&a, &meta("f", 11, 100, KIND_FILE)));
        assert!(!same_entry(&a, &meta("f", 10, 101, KIND_FILE)));
        assert!(!same_entry(&a, &meta("f", 10, 100, KIND_DIR)));
    }

    // ---- Phase-2 hardening ---------------------------------------------

    #[test]
    fn resolve_under_accepts_normal_paths() {
        let root = Path::new("/root");
        assert_eq!(resolve_under(root, "a/b/c.rs").unwrap(), root.join("a/b/c.rs"));
        assert_eq!(resolve_under(root, "a/./b").unwrap(), root.join("a/b"));
        assert_eq!(resolve_under(root, "x").unwrap(), root.join("x"));
    }

    #[test]
    fn resolve_under_rejects_escapes() {
        let root = Path::new("/root");
        for bad in [
            "..",
            "../x",
            "a/../../b",
            "/etc/passwd",
            "a/../../../etc/passwd",
            "/",
            "//host/share",
        ] {
            assert!(resolve_under(root, bad).is_err(), "{bad:?}");
        }
        // Backslash is a separator on Windows only; either way it must stay
        // confined to the root.
        #[cfg(windows)]
        assert!(resolve_under(root, "..\\..\\win").is_err());
        #[cfg(unix)]
        assert!(resolve_under(root, "..\\..\\win").unwrap().starts_with(root));
    }

    #[test]
    fn checked_basename_rules() {
        assert_eq!(checked_basename("target/release/app").unwrap(), "app");
        assert_eq!(checked_basename("a.so").unwrap(), "a.so");
        for bad in [
            "..\\..\\x\\evil.exe",
            "..",
            ".",
            "a/b/..",
            "x/\n",
            "target/\u{0}d",
            "",
        ] {
            assert!(checked_basename(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn display_safe_strips_controls() {
        assert_eq!(display_safe("ok text"), "ok text");
        assert_eq!(display_safe("a\nb\tc"), "a\nb\tc");
        let s = display_safe("\u{1b}[2J\u{1b}]52;c;AAA\u{7}\u{7f}hi\r\n");
        assert!(!s.contains('\u{1b}'));
        assert!(!s.contains('\u{7}'));
        assert!(!s.contains('\r'));
        assert!(s.contains("hi"));
    }

    #[test]
    fn write_file_atomic_uses_random_tmp_and_masks_mode() {
        let dir = std::env::temp_dir().join(format!("cr-wfa-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("out.bin");

        write_file_atomic(&dest, b"hello", 0o6755, i64::MAX).unwrap();
        let md = std::fs::metadata(&dest).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // setuid/setgid/sticky masked off
            assert_eq!(md.permissions().mode() & 0o7777, 0o755);
            // future mtime clamped to <= now
            use std::os::unix::fs::MetadataExt;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            assert!(md.mtime() <= now, "mtime {} not clamped", md.mtime());
        }
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello");
        // No stale staging files left.
        let staged: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name())
            .filter(|n| n.to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(staged.is_empty(), "stale tmp files: {staged:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_file_atomic_tmp_names_are_unique() {
        let a = tmp_path_for(Path::new("/d/f"));
        let b = tmp_path_for(Path::new("/d/f"));
        assert_ne!(a, b);
        assert!(a != Path::new("/d/f").with_extension("cargo-remote-part"));
    }

    #[cfg(unix)]
    #[test]
    fn read_for_send_refuses_swapped_symlink() {
        let dir = std::env::temp_dir().join(format!("cr-toctou-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("f");
        std::fs::write(&real, b"content").unwrap();
        let md = std::fs::metadata(&real).unwrap();
        let m = FileMeta {
            path: "f".into(),
            len: 7,
            mtime: md
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64,
            mode: 0o644,
            kind: KIND_FILE,
            link: None,
        };
        // Unchanged: read succeeds.
        assert_eq!(read_for_send(&dir, &m).unwrap(), b"content");
        // Swapped for a symlink pointing outside the tree: refused.
        std::fs::remove_file(&real).unwrap();
        let outside = dir.join(".$$outside$$");
        std::fs::write(&outside, b"secret").unwrap();
        std::os::unix::fs::symlink(&outside, &real).unwrap();
        assert!(read_for_send(&dir, &m).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn apply_put_confines_paths() {
        let dir = std::env::temp_dir().join(format!("cr-put-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.join("root");
        std::fs::create_dir_all(&root).unwrap();
        for bad in ["../../evil", "/tmp/evil-abs", "a/../../evil"] {
            let hdr = FileHdr {
                path: bad.into(),
                mode: 0o644,
                mtime: 0,
                kind: KIND_FILE,
                link: None,
                delta: false,
                block_len: 0,
                exists: true,
                len: 3,
            };
            assert!(apply_put(&root, &hdr, b"abc").is_err(), "{bad}");
        }
        // A symlink pointing outside the root is refused.
        let hdr = FileHdr {
            path: "link".into(),
            mode: 0o777,
            mtime: 0,
            kind: KIND_LINK,
            link: Some("../../etc/passwd".into()),
            delta: false,
            block_len: 0,
            exists: true,
            len: 0,
        };
        assert!(apply_put(&root, &hdr, &[]).is_err());
        let hdr = FileHdr {
            path: "link2".into(),
            mode: 0o777,
            mtime: 0,
            kind: KIND_LINK,
            link: Some("/etc/passwd".into()),
            delta: false,
            block_len: 0,
            exists: true,
            len: 0,
        };
        assert!(apply_put(&root, &hdr, &[]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
