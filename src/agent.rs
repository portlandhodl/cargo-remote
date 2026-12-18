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
//!
//! File contents travel in parts of at most [`PART`] bytes, each a delta or
//! raw, so neither side ever holds a whole file: size is no limit. The last
//! part carries a hash of the whole file, checked before it replaces the old.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::filter::Filter;
use crate::progress::Progress;
use crate::rsync;
use crate::ssh::Ssh;

/// Bump when the wire format changes; the client re-uploads the agent then.
pub const PROTOCOL_VERSION: u32 = 4;

/// This program's own source, to build the agent on a server our binary
/// can't run on (another system or CPU, an older libc).
pub const SOURCE: &[(&str, &str)] = &[
    ("Cargo.toml", include_str!("../Cargo.toml")),
    ("Cargo.lock", include_str!("../Cargo.lock")),
    ("src/agent.rs", include_str!("agent.rs")),
    ("src/cli.rs", include_str!("cli.rs")),
    ("src/config.rs", include_str!("config.rs")),
    ("src/filter.rs", include_str!("filter.rs")),
    ("src/main.rs", include_str!("main.rs")),
    ("src/progress.rs", include_str!("progress.rs")),
    ("src/project.rs", include_str!("project.rs")),
    ("src/rsync.rs", include_str!("rsync.rs")),
    ("src/runner.rs", include_str!("runner.rs")),
    ("src/ssh.rs", include_str!("ssh.rs")),
    ("src/sshcfg.rs", include_str!("sshcfg.rs")),
    ("src/transfer.rs", include_str!("transfer.rs")),
];

/// Short hash of [`SOURCE`]: names the agent built from it.
pub fn source_tag() -> String {
    use blake2::Digest;
    let mut h = blake2::Blake2b512::new();
    for (name, text) in SOURCE {
        h.update(name.as_bytes());
        h.update([0]);
        h.update(text.as_bytes());
        h.update([0]);
    }
    hash_hex(h)[..16].to_string()
}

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

impl FileMeta {
    pub fn is_dir(&self) -> bool {
        self.kind == KIND_DIR
    }
}

#[derive(Serialize, Deserialize)]
struct SyncReq {
    root: String,
    filter: Filter,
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

#[derive(Serialize, Deserialize, Default, Clone)]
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
    /// Length of the whole new file.
    #[serde(default)]
    len: u64,
    /// Bytes of the file this part makes (bounds what a delta may write).
    #[serde(default)]
    part_len: u64,
    /// On the last part: hash of the whole file.
    #[serde(default)]
    hash: Option<String>,
}

/// Most file content in one message; it and its header fit one frame.
const PART: usize = 4 << 20;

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

/// Open a file for reading, refusing a symlink in its place (O_NOFOLLOW on
/// unix) so a planted link cannot steer the read outside the tree.
fn open_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    let mut oo = std::fs::OpenOptions::new();
    oo.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Nonblocking: a FIFO swapped in must not hang us.
        oo.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = oo.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(file)
}

/// The error for a file that was edited while being sent; a run that meets
/// it starts the sync over.
#[derive(Debug)]
pub struct Changed(String);

impl std::fmt::Display for Changed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "file changed during sync: {}", self.0)
    }
}
impl std::error::Error for Changed {}

/// Open a file being sent, refusing symlinks swapped in after the walk and
/// verifying it still matches the walked metadata.
fn open_for_send(root: &Path, m: &FileMeta) -> Result<std::fs::File> {
    let changed = || Changed(m.path.clone());
    let file = match open_no_follow(&root.join(&m.path)) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            return Err(e).with_context(|| format!("cannot read {}", m.path));
        }
        Err(_) => return Err(changed().into()),
    };
    let md = file.metadata()?;
    if md.len() != m.len || mtime_of(&md) != m.mtime {
        return Err(changed().into());
    }
    Ok(file)
}

/// `open_for_send`, read whole (small files).
fn read_for_send(root: &Path, m: &FileMeta) -> Result<Vec<u8>> {
    use std::io::Read as _;
    let mut data = Vec::with_capacity(m.len as usize);
    open_for_send(root, m)?.take(m.len + 1).read_to_end(&mut data)?;
    if data.len() as u64 != m.len {
        return Err(Changed(m.path.clone()).into());
    }
    Ok(data)
}

/// Modification time in whole seconds.
fn mtime_of(md: &std::fs::Metadata) -> i64 {
    filetime::FileTime::from_last_modification_time(md).unix_seconds()
}

fn hash_hex(h: blake2::Blake2b512) -> String {
    use blake2::Digest;
    h.finalize()[..16].iter().map(|b| format!("{b:02x}")).collect()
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
/// sent as `PART` frames and ends with a frame carrying its own tag: the
/// file list of a huge tree, the signature of a huge file. The idle timeout
/// is measured between pieces.
const PART_LEN: usize = 8 * 1024 * 1024;

/// The most a reassembled message may hold: the peer picks the
/// length, so it is bounded. (File contents come in small parts of their own.)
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

/// Messages, over whichever end of the connection this is.
trait FrameIo {
    async fn read_frame(&mut self) -> Result<Option<(u8, Vec<u8>)>>;
    async fn write_frame(&mut self, tag: u8, payload: &[u8]) -> Result<()>;
    async fn write_json<T: Serialize>(&mut self, tag: u8, v: &T) -> Result<()> {
        self.write_frame(tag, &serde_json::to_vec(v)?).await
    }
}

fn frame(tag: u8, payload: &[u8]) -> Result<Vec<u8>> {
    debug_assert!(payload.len() <= PART_LEN);
    let mut v = Vec::with_capacity(5 + payload.len());
    v.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    v.push(tag);
    v.extend_from_slice(payload);
    Ok(v)
}

/// Send a file's content in parts, as deltas where `index` has something to
/// match. `done(content, wire)` hears of each part. Returns the wire bytes.
async fn send_file(
    io: &mut impl FrameIo,
    tag: u8,
    mut file: std::fs::File,
    base: &FileHdr,
    index: Option<&rsync::Index>,
    mut done: impl FnMut(u64, u64),
) -> Result<u64> {
    use blake2::Digest;
    let mut hasher = blake2::Blake2b512::new();
    let mut buf = vec![0u8; PART.min(base.len as usize)];
    let (mut sent, mut wire) = (0u64, 0u64);
    loop {
        let want = (base.len - sent).min(PART as u64) as usize;
        let n = rsync::read_full(&mut file, &mut buf[..want])?;
        if n < want {
            return Err(Changed(base.path.clone()).into());
        }
        let data = &buf[..n];
        hasher.update(data);
        sent += n as u64;
        let last = sent == base.len;
        let mut hdr = FileHdr { part_len: n as u64, ..base.clone() };
        if last {
            hdr.hash = Some(hash_hex(hasher.clone()));
        }
        let delta = index.map(|ix| (ix, rsync::delta_with(data, ix))).filter(|(_, d)| d.len() < n);
        let payload = match &delta {
            Some((ix, d)) => {
                hdr.delta = true;
                hdr.block_len = ix.block_len as u32;
                pack_hdr(&hdr, d)?
            }
            None => pack_hdr(&hdr, data)?,
        };
        io.write_frame(tag, &payload).await?;
        wire += payload.len() as u64;
        done(n as u64, payload.len() as u64);
        if last {
            return Ok(wire);
        }
    }
}

/// A file being received: written beside its destination, which it replaces
/// only once complete and verified. Dropped early, it leaves nothing.
struct Incoming {
    path: String,
    dest: PathBuf,
    tmp: PathBuf,
    file: std::fs::File,
    old: Option<std::fs::File>,
    old_len: u64,
    len: u64,
    written: u64,
    hasher: blake2::Blake2b512,
}

impl Drop for Incoming {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.tmp);
    }
}

/// Passes writes on, hashing them.
struct Hashing<'a>(&'a mut std::fs::File, &'a mut blake2::Blake2b512);

impl std::io::Write for Hashing<'_> {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        use blake2::Digest;
        let n = self.0.write(b)?;
        self.1.update(&b[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl Incoming {
    fn start(dest: PathBuf, hdr: &FileHdr) -> Result<Incoming> {
        use blake2::Digest;
        let tmp = tmp_path_for(&dest);
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .with_context(|| format!("create {}", tmp.display()))?;
        let old = open_no_follow(&dest).ok();
        let old_len = old.as_ref().and_then(|f| f.metadata().ok()).map_or(0, |m| m.len());
        Ok(Incoming { path: hdr.path.clone(), dest, tmp, file, old, old_len, len: hdr.len, written: 0, hasher: blake2::Blake2b512::new() })
    }

    /// Take one part. True when it was the last and the file is in place,
    /// with the mode it came with and `mtime`.
    fn add(&mut self, hdr: &FileHdr, data: &[u8], mtime: filetime::FileTime) -> Result<bool> {
        use std::io::Write as _;
        anyhow::ensure!(hdr.path == self.path && hdr.len == self.len, "parts of {:?} and {:?} interleaved", self.path, hdr.path);
        anyhow::ensure!(
            hdr.part_len <= PART as u64 && self.written + hdr.part_len <= self.len && (hdr.part_len > 0 || self.len == 0),
            "bad part of {:?}",
            self.path
        );
        let mut out = Hashing(&mut self.file, &mut self.hasher);
        if hdr.delta {
            let old = self.old.as_mut().ok_or_else(|| anyhow::anyhow!("delta for {:?}, which has no old copy", self.path))?;
            rsync::patch_into(old, self.old_len, data, hdr_block_len(hdr.block_len), hdr.part_len, &mut out)?;
        } else {
            anyhow::ensure!(data.len() as u64 == hdr.part_len, "short part of {:?}", self.path);
            out.write_all(data).with_context(|| format!("write {}", self.tmp.display()))?;
        }
        self.written += hdr.part_len;
        if self.written < self.len {
            return Ok(false);
        }
        let got = hash_hex(self.hasher.clone());
        anyhow::ensure!(hdr.hash.as_deref() == Some(got.as_str()), "{:?} arrived damaged (checksum mismatch)", self.path);
        finish_file(&self.file, &self.tmp, &self.dest, hdr.mode, mtime)?;
        Ok(true)
    }
}

/// Give a staged file its mode (masked to 0777) and mtime, then its name.
fn finish_file(f: &std::fs::File, tmp: &Path, dest: &Path, #[allow(unused)] mode: u32, mtime: filetime::FileTime) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(mode & 0o777))?;
    }
    filetime::set_file_handle_times(f, None, Some(mtime))?;
    std::fs::rename(tmp, dest).with_context(|| format!("replace {}", dest.display()))?;
    Ok(())
}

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

    /// Tail of the agent's stderr, for error messages.
    pub fn stderr_tail(&self) -> String {
        String::from_utf8_lossy(&self.stderr_tail).trim().to_string()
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
}

impl FrameIo for ChannelIo {
    async fn read_frame(&mut self) -> Result<Option<(u8, Vec<u8>)>> {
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

    async fn write_frame(&mut self, tag: u8, payload: &[u8]) -> Result<()> {
        // A remote that stopped reading must not hang us forever.
        anyhow::ensure!(payload.len() <= MAX_MESSAGE, "message too large: {} bytes", payload.len());
        for (t, piece) in pieces(tag, payload, PART_LEN) {
            tokio::time::timeout(FRAME_IDLE_TIMEOUT, self.ch.data_bytes(frame(t, piece)?))
                .await
                .map_err(|_| anyhow::anyhow!("agent idle: it stopped reading"))??;
        }
        Ok(())
    }
}

/// Frame I/O over process stdio (agent side).
struct StdIo {
    r: tokio::io::Stdin,
    w: tokio::io::Stdout,
    parts: Reassembler,
}

impl StdIo {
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
}

impl FrameIo for StdIo {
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

    async fn write_frame(&mut self, tag: u8, payload: &[u8]) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        anyhow::ensure!(payload.len() <= MAX_MESSAGE, "message too large: {} bytes", payload.len());
        for (t, piece) in pieces(tag, payload, PART_LEN) {
            self.w.write_all(&frame(t, piece)?).await?;
        }
        self.w.flush().await?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// tree walking (shared semantics on both sides)
// ---------------------------------------------------------------------------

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

/// Recursively list `root` (without what `filter` leaves out), sorted by
/// path. A missing root yields an empty list.
pub fn walk(root: &Path, filter: &Filter) -> Result<Vec<FileMeta>> {
    let mut out = Vec::new();
    if root.is_dir() {
        walk_into(root, "", filter, &mut out)?;
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(out)
}

fn walk_into(root: &Path, rel: &str, filter: &Filter, out: &mut Vec<FileMeta>) -> Result<()> {
    let dir = root.join(rel);
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        // Gone since it was listed.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !rel.is_empty() => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("cannot list {} (exclude it if the build doesn't need it)", dir.display())),
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("cannot list {}", dir.display()))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            eprintln!("cargo-remote: warning: skipping {} (its name is not UTF-8)", display_safe(&entry.path().to_string_lossy()));
            continue;
        };
        let path = if rel.is_empty() { name.to_string() } else { format!("{rel}/{name}") };
        if filter.excluded(&path) {
            continue;
        }
        let md = match entry.metadata() { // does not follow symlinks
            Ok(md) => md,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("cannot read {path}")),
        };
        let ft = md.file_type();
        let meta = |len, mode, kind, link| FileMeta { path: path.clone(), len, mtime: mtime_of(&md), mode, kind, link };
        if ft.is_dir() {
            out.push(meta(0, entry_mode(&md, true), KIND_DIR, None));
            walk_into(root, &path, filter, out)?;
        } else if ft.is_symlink() {
            let target = std::fs::read_link(entry.path()).map(|t| t.to_string_lossy().into_owned()).unwrap_or_default();
            out.push(meta(0, 0o777, KIND_LINK, Some(target)));
        } else if ft.is_file() {
            out.push(meta(md.len(), entry_mode(&md, false), KIND_FILE, None));
        }
        // Sockets, pipes and devices have nothing to sync.
    }
    Ok(())
}

/// Whether the symlink at `path` stays inside the synced root: relative,
/// and never climbing above it.
fn link_stays_inside(path: &str, target: &str) -> bool {
    use std::path::Component;
    let mut depth = path.matches('/').count() as i64;
    !target.is_empty()
        && Path::new(target).components().all(|c| {
            match c {
                Component::Normal(_) => depth += 1,
                Component::ParentDir => depth -= 1,
                Component::CurDir => {}
                _ => return false,
            }
            depth >= 0
        })
}

/// The project's files to send, without links that would point somewhere
/// else on the server.
pub fn local_files(root: &Path, filter: &Filter) -> Result<Vec<FileMeta>> {
    let mut all = walk(root, filter)?;
    all.retain(|m| {
        let ok = m.kind != KIND_LINK || link_stays_inside(&m.path, m.link.as_deref().unwrap_or(""));
        if !ok {
            eprintln!(
                "cargo-remote: warning: skipping symlink {} -> {} (it points outside the project)",
                display_safe(&m.path),
                display_safe(m.link.as_deref().unwrap_or(""))
            );
        }
        ok
    });
    Ok(all)
}

fn same_entry(l: &FileMeta, r: &FileMeta) -> bool {
    if l.kind != r.kind {
        return false;
    }
    match l.kind {
        // The executable bit matters (scripts a build runs); umasks don't.
        KIND_FILE => l.len == r.len && l.mtime == r.mtime && (l.mode ^ r.mode) & 0o100 == 0,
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
        filter: &Filter,
        progress: &mut Progress,
    ) -> Result<SyncStats> {
        let res = self.sync_steps(local_root, remote_root, filter, progress).await;
        self.explained(res).await
    }

    /// When the agent gave up, its own last word says more than the write
    /// that failed because of it ("disk full", not "channel closed").
    async fn explained<T>(&mut self, res: Result<T>) -> Result<T> {
        let Err(e) = res else { return res };
        if e.is::<Changed>() || e.to_string().starts_with("remote agent error") {
            return Err(e);
        }
        let last_word = async {
            while let Ok(Some((t, payload))) = self.io.read_frame().await {
                if t == tag::ERROR {
                    return serde_json::from_slice::<ErrMsg>(&payload).ok().map(|m| m.message);
                }
            }
            None
        };
        match tokio::time::timeout(std::time::Duration::from_secs(3), last_word).await {
            Ok(Some(m)) => bail!("remote agent error: {}", display_safe(&m)),
            _ => Err(e),
        }
    }

    async fn sync_steps(
        &mut self,
        local_root: &Path,
        remote_root: &str,
        filter: &Filter,
        progress: &mut Progress,
    ) -> Result<SyncStats> {
        progress.status("scanning local files...");
        let local = local_files(local_root, filter)?;
        progress.status("fetching remote file list...");
        self.io
            .write_json(
                tag::SYNC_REQ,
                &SyncReq {
                    root: remote_root.to_string(),
                    filter: filter.clone(),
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
        let mut deletes: Vec<&FileMeta> =
            list.entries.iter().filter(|r| !local_map.contains_key(r.path.as_str())).collect();
        // Deepest first, so directories are empty by their turn.
        deletes.sort_by_key(|m| std::cmp::Reverse(m.path.matches('/').count()));

        // Execute the plan. Deletions come first: a directory that became a
        // file has to be out of its way, and a full disk gets its room back.
        if !deletes.is_empty() {
            let paths = deletes.iter().map(|m| m.path.clone()).collect();
            self.io.write_json(tag::DELETE, &Paths { paths }).await?;
        }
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
        let mut sigs: std::collections::HashMap<String, rsync::Index> =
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
                let index = rsync::Index::new(rsync::sig_from_bytes(data)?, hdr_block_len(hdr.block_len));
                sigs.insert(hdr.path, index);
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
                exists: true,
                len: m.len,
                ..Default::default()
            };
            if m.kind != KIND_FILE {
                self.io.write_frame(tag::PUT, &pack_hdr(&hdr, &[])?).await?;
                continue;
            }
            let file = open_for_send(local_root, m)?;
            stats.files += 1;
            stats.full_bytes += m.len;
            stats.sent_bytes +=
                send_file(&mut self.io, tag::PUT, file, &hdr, sigs.get(&m.path), |raw, wire| progress.advance(raw, wire)).await?;
            progress.inc_file();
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
        let res = self.fetch_steps(remote_root, rel_paths, dest_dir, progress).await;
        self.explained(res).await
    }

    async fn fetch_steps(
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
            let (sig, bl) = signature_for(&dest_dir.join(checked_basename(rel)?));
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
            let name = checked_basename(rel)?;
            let dest = dest_dir.join(name);
            let mut incoming: Option<Incoming> = None;
            loop {
                let (_, payload) = self.expect(tag::FETCHED).await?;
                progress.add_wire(payload.len() as u64);
                let (hdr, data): (FileHdr, _) = unpack_hdr(&payload)?;
                anyhow::ensure!(
                    hdr.path == *rel,
                    "agent answered fetch for {:?} instead of {rel:?}",
                    hdr.path
                );
                if !hdr.exists {
                    eprintln!("cargo-remote: {} vanished on remote, skipped", display_safe(rel));
                    break;
                }
                let file = match &mut incoming {
                    Some(f) => f,
                    None => incoming.insert(Incoming::start(dest.clone(), &hdr)?),
                };
                if file.add(&hdr, data, not_future(hdr.mtime))? {
                    written.push(name.to_string());
                    break;
                }
            }
            progress.inc_file();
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

/// A mtime from the other machine, never in the future here.
fn not_future(mtime: i64) -> filetime::FileTime {
    let now = filetime::FileTime::now();
    filetime::FileTime::from_unix_time(mtime.clamp(0, now.unix_seconds()), 0)
}

/// The signature of the file at `path` and its block size; empty when there
/// is nothing to make a delta from.
fn signature_for(path: &Path) -> (Vec<u8>, usize) {
    let sig = || -> std::io::Result<(Vec<u8>, usize)> {
        let mut f = open_no_follow(path)?;
        let bl = rsync::block_len_for(f.metadata()?.len());
        Ok((rsync::sig_to_bytes(&rsync::signature_of(&mut f, bl)?), bl))
    };
    sig().unwrap_or((Vec::new(), rsync::BLOCK_LEN))
}

/// When files arrived, by this machine's clock.
///
/// cargo rebuilds what is newer than its last build, so a synced file must
/// be dated by the clock that dates the builds: with the sender's mtime, a
/// laptop running a few seconds slow (or a file restored with an old date)
/// would silently get a stale binary. The sender's mtime is kept here, to
/// tell next time whether the file changed.
#[derive(Serialize, Deserialize, Default)]
struct Arrivals {
    /// path -> (sender's mtime, our mtime: seconds, nanoseconds)
    files: std::collections::HashMap<String, (i64, i64, u32)>,
}

impl Arrivals {
    /// Beside the project directory, not in it.
    fn path_for(root: &Path) -> Option<PathBuf> {
        Some(root.parent()?.join(".cargo-remote/arrivals").join(format!("{}.json", root.file_name()?.to_str()?)))
    }

    fn load(root: &Path) -> Arrivals {
        Self::path_for(root).and_then(|p| std::fs::read(p).ok()).and_then(|d| serde_json::from_slice(&d).ok()).unwrap_or_default()
    }

    fn save(&self, root: &Path) -> Result<()> {
        let Some(path) = Self::path_for(root) else { return Ok(()) };
        std::fs::create_dir_all(path.parent().expect("joined above"))?;
        let tmp = tmp_path_for(&path);
        std::fs::write(&tmp, serde_json::to_vec(self)?)?;
        std::fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Give the entries of `root` their senders' mtimes, where untouched
    /// since they arrived.
    fn restore(&mut self, root: &Path, entries: &mut [FileMeta]) {
        let mut kept = std::collections::HashMap::new();
        for m in entries.iter_mut().filter(|m| m.kind == KIND_FILE) {
            if let Some(a) = self.files.remove(&m.path)
                && let Ok(md) = std::fs::symlink_metadata(root.join(&m.path))
            {
                let t = filetime::FileTime::from_last_modification_time(&md);
                if (t.unix_seconds(), t.nanoseconds()) == (a.1, a.2) {
                    m.mtime = a.0;
                    kept.insert(m.path.clone(), a);
                }
            }
        }
        self.files = kept;
    }
}

/// Make the directories above `rel` real ones: a file or symlink left where
/// one belongs (the project changed) is removed, never followed.
fn real_parents(root: &Path, rel: &str) -> Result<()> {
    let mut dir = root.to_path_buf();
    std::fs::create_dir_all(&dir)?;
    let parts: Vec<&str> = rel.split('/').filter(|c| !c.is_empty() && *c != ".").collect();
    for part in parts.iter().take(parts.len().saturating_sub(1)) {
        dir.push(part);
        real_dir(&dir)?;
    }
    Ok(())
}

fn real_dir(dir: &Path) -> Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(m) if m.is_dir() => return Ok(()),
        Ok(_) => std::fs::remove_file(dir)?,
        Err(_) => {}
    }
    std::fs::create_dir(dir).with_context(|| format!("create {}", dir.display()))
}

async fn serve_sync(io: &mut StdIo, req: SyncReq) -> Result<()> {
    let root = expand_tilde(&req.root);
    let mut entries = walk(&root, &req.filter)?;
    let mut arrivals = Arrivals::load(&root);
    arrivals.restore(&root, &mut entries);
    io.write_json(tag::LIST, &List { entries }).await?;

    let mut files = 0u64;
    let mut bytes = 0u64;
    let mut incoming: Option<Incoming> = None;
    loop {
        let Some((t, payload)) = io.read_frame().await? else {
            // What did arrive needn't be sent again.
            let _ = arrivals.save(&root);
            bail!("client disconnected mid-sync");
        };
        match t {
            tag::MKDIR => {
                let p: Paths = serde_json::from_slice(&payload)?;
                for d in &p.paths {
                    let dir = resolve_under(&root, d)?;
                    real_parents(&root, d)?;
                    real_dir(&dir)?;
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
                    let (sig, bl) = signature_for(&path);
                    let hdr = SigHdr {
                        path: rel.clone(),
                        block_len: bl as u32,
                    };
                    io.write_frame(tag::SIG, &pack_hdr(&hdr, &sig)?).await?;
                }
            }
            tag::PUT => {
                let (hdr, data): (FileHdr, _) = unpack_hdr(&payload)?;
                bytes += data.len() as u64;
                if hdr.kind == KIND_FILE {
                    let now = filetime::FileTime::now();
                    if put_file(&root, &mut incoming, &hdr, data, now)? {
                        arrivals.files.insert(hdr.path, (hdr.mtime, now.unix_seconds(), now.nanoseconds()));
                        files += 1;
                    }
                } else {
                    apply_put(&root, &hdr)?;
                }
            }
            tag::PLAN_DONE => break,
            _ => bail!("unexpected tag {t} during sync"),
        }
    }
    anyhow::ensure!(incoming.is_none(), "sync ended in the middle of a file");
    arrivals.save(&root)?;
    io.write_json(tag::DONE, &Done { files, bytes }).await?;
    Ok(())
}

/// Take one part of a file. True when the file is complete and in place.
fn put_file(root: &Path, incoming: &mut Option<Incoming>, hdr: &FileHdr, data: &[u8], mtime: filetime::FileTime) -> Result<bool> {
    let file = match incoming {
        Some(f) => f,
        None => {
            let dest = resolve_under(root, &hdr.path)?;
            real_parents(root, &hdr.path)?;
            if std::fs::symlink_metadata(&dest).is_ok_and(|m| m.is_dir()) {
                // Emptied by the deletions; anything left was excluded.
                std::fs::remove_dir(&dest).with_context(|| format!("{} is a file now, but a directory with excluded files on the server", hdr.path))?;
            }
            incoming.insert(Incoming::start(dest, hdr)?)
        }
    };
    let done = file.add(hdr, data, mtime)?;
    if done {
        *incoming = None;
    }
    Ok(done)
}

/// Make a directory or a symlink.
fn apply_put(root: &Path, hdr: &FileHdr) -> Result<()> {
    let dest = resolve_under(root, &hdr.path)?;
    real_parents(root, &hdr.path)?;
    match hdr.kind {
        KIND_DIR => real_dir(&dest)?,
        KIND_LINK => {
            let target = hdr.link.clone().unwrap_or_default();
            anyhow::ensure!(link_stays_inside(&hdr.path, &target), "symlink target {target:?} escapes the sync root");
            if std::fs::symlink_metadata(&dest).is_ok_and(|m| m.is_dir()) {
                std::fs::remove_dir(&dest).with_context(|| format!("{} is a symlink now, but a directory with excluded files on the server", hdr.path))?;
            }
            let _ = std::fs::remove_file(&dest);
            #[cfg(unix)]
            std::os::unix::fs::symlink(&target, &dest)?;
            #[cfg(not(unix))]
            bail!("symlinks are only supported on unix remotes");
        }
        k => bail!("unexpected entry kind {k}"),
    }
    Ok(())
}

async fn serve_fetch(io: &mut StdIo, req: FetchReq) -> Result<()> {
    let root = expand_tilde(&req.root);

    // Read one signature per requested path.
    let mut sigs: std::collections::HashMap<String, rsync::Index> =
        std::collections::HashMap::new();
    for _ in 0..req.paths.len() {
        let Some((t, payload)) = io.read_frame().await? else {
            bail!("client disconnected during fetch");
        };
        anyhow::ensure!(t == tag::FETCH_SIG, "expected FETCH_SIG, got {t}");
        let (hdr, data): (SigHdr, _) = unpack_hdr(&payload)?;
        if !data.is_empty() {
            let index = rsync::Index::new(rsync::sig_from_bytes(data)?, hdr_block_len(hdr.block_len));
            sigs.insert(hdr.path, index);
        }
    }

    let mut files = 0u64;
    let mut bytes = 0u64;
    for rel in &req.paths {
        let path = resolve_under(&root, rel)?;
        match open_no_follow(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let hdr = FileHdr {
                    path: rel.clone(),
                    exists: false,
                    ..Default::default()
                };
                io.write_frame(tag::FETCHED, &pack_hdr(&hdr, &[])?).await?;
            }
            Err(e) => return Err(e.into()),
            Ok(file) => {
                let md = file.metadata()?;
                let hdr = FileHdr {
                    path: rel.clone(),
                    mode: entry_mode(&md, false),
                    mtime: mtime_of(&md),
                    kind: KIND_FILE,
                    exists: true,
                    len: md.len(),
                    ..Default::default()
                };
                bytes += send_file(io, tag::FETCHED, file, &hdr, sigs.get(rel), |_, _| {}).await?;
                files += 1;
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

        let entries = walk(&dir, &Filter::new(&["target".to_string()], &[]).unwrap()).unwrap();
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
            ..Default::default()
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

    fn hash_of(data: &[u8]) -> String {
        use blake2::Digest;
        let mut h = blake2::Blake2b512::new();
        h.update(data);
        hash_hex(h)
    }

    fn whole(path: &str, data: &[u8], mode: u32) -> FileHdr {
        FileHdr { path: path.into(), mode, kind: KIND_FILE, exists: true, len: data.len() as u64, part_len: data.len() as u64, hash: Some(hash_of(data)), ..Default::default() }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cr-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn incoming_file_is_masked_checked_and_leaves_nothing_behind() {
        let dir = scratch("in");
        let now = filetime::FileTime::now();
        let mut inc = None;
        assert!(put_file(&dir, &mut inc, &whole("out.bin", b"hello", 0o6755), b"hello", not_future(i64::MAX)).unwrap());
        let md = std::fs::metadata(dir.join("out.bin")).unwrap();
        assert!(mtime_of(&md) <= filetime::FileTime::now().unix_seconds(), "future mtime clamped");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(md.permissions().mode() & 0o7777, 0o755, "setuid masked off");
        }
        // A damaged file never replaces the good one.
        let mut bad = whole("out.bin", b"world", 0o644);
        bad.hash = Some(hash_of(b"other"));
        assert!(put_file(&dir, &mut inc, &bad, b"world", now).is_err());
        drop(inc);
        assert_eq!(std::fs::read(dir.join("out.bin")).unwrap(), b"hello");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "stale staging file");
        // More than announced is refused.
        let mut inc = None;
        assert!(put_file(&dir, &mut inc, &FileHdr { part_len: 6, ..whole("x", b"12345", 0o644) }, b"123456", now).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn files_directories_and_links_can_trade_places() {
        let dir = scratch("swap");
        let root = dir.join("root");
        let outside = dir.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(root.join("was_dir")).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("was_link")).unwrap();
        std::fs::write(root.join("was_file"), "x").unwrap();
        let now = filetime::FileTime::now();
        for p in ["was_dir", "was_link/a", "was_file/b/c"] {
            assert!(put_file(&root, &mut None, &whole(p, b"new", 0o644), b"new", now).unwrap(), "{p}");
            assert_eq!(std::fs::read(root.join(p)).unwrap(), b"new");
        }
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0, "wrote through a symlink");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn links_may_climb_but_not_leave() {
        for (path, to) in [("a/b/l", "../../x"), ("a/l", "../src/x"), ("l", "a/../b"), ("l", "x")] {
            assert!(link_stays_inside(path, to), "{path} -> {to}");
        }
        for (path, to) in [("l", "../x"), ("a/l", "../../x"), ("l", "/etc/passwd"), ("l", ""), ("a/l", "../../a/x")] {
            assert!(!link_stays_inside(path, to), "{path} -> {to}");
        }
    }

    #[test]
    fn arrivals_remember_the_senders_time_until_touched() {
        let root = scratch("arr").join("proj");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("f"), "x").unwrap();
        let t = filetime::FileTime::from_last_modification_time(&std::fs::metadata(root.join("f")).unwrap());
        let mut a = Arrivals::default();
        a.files.insert("f".into(), (1234, t.unix_seconds(), t.nanoseconds()));
        a.save(&root).unwrap();
        let list = || {
            let mut e = walk(&root, &Filter::default()).unwrap();
            Arrivals::load(&root).restore(&root, &mut e);
            e[0].mtime
        };
        assert_eq!(list(), 1234);
        filetime::set_file_mtime(root.join("f"), filetime::FileTime::from_unix_time(99, 0)).unwrap();
        assert_eq!(list(), 99, "changed on the server: its own time shows");
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    /// Two ends in memory.
    struct Pipe(std::collections::VecDeque<(u8, Vec<u8>)>);
    impl FrameIo for Pipe {
        async fn read_frame(&mut self) -> Result<Option<(u8, Vec<u8>)>> {
            Ok(self.0.pop_front())
        }
        async fn write_frame(&mut self, tag: u8, payload: &[u8]) -> Result<()> {
            assert!(payload.len() < PART + 4096, "a frame of {} bytes", payload.len());
            self.0.push_back((tag, payload.to_vec()));
            Ok(())
        }
    }

    #[tokio::test]
    async fn big_files_travel_in_parts_and_as_deltas() {
        let dir = scratch("parts");
        let mut seed = 7u64;
        let mut big: Vec<u8> = (0..PART * 3 + 12345)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect();
        for (round, size) in [(0, 0), (0, 1), (0, PART), (0, big.len()), (1, big.len())] {
            let (src, dst) = (dir.join("src"), dir.join(format!("dst{size}")));
            if round == 1 {
                // An insertion near the front shifts everything after it.
                big.splice(1000..1000, *b"inserted");
            }
            let data = if round == 1 { &big[..] } else { &big[..size] };
            std::fs::write(&src, data).unwrap();
            let (sig, bl) = signature_for(&dst);
            let index = (!sig.is_empty()).then(|| rsync::Index::new(rsync::sig_from_bytes(&sig).unwrap(), bl));
            let mut io = Pipe(Default::default());
            let hdr = FileHdr { hash: None, part_len: 0, ..whole(&format!("dst{size}"), data, 0o644) };
            let wire = send_file(&mut io, tag::PUT, open_no_follow(&src).unwrap(), &hdr, index.as_ref(), |_, _| {}).await.unwrap();
            if round == 1 {
                assert!(wire < 200_000, "delta of {wire} bytes");
            }
            let mut inc = None;
            while let Some((_, p)) = io.read_frame().await.unwrap() {
                let (h, d): (FileHdr, _) = unpack_hdr(&p).unwrap();
                put_file(&dir, &mut inc, &h, d, filetime::FileTime::now()).unwrap();
            }
            assert!(inc.is_none());
            assert!(std::fs::read(&dst).unwrap() == data, "size {size}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tmp_names_are_unique() {
        assert_ne!(tmp_path_for(Path::new("/d/f")), tmp_path_for(Path::new("/d/f")));
    }

    #[test]
    fn the_binary_carries_all_its_source() {
        let mut have: Vec<String> = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src"))
            .unwrap()
            .map(|e| format!("src/{}", e.unwrap().file_name().to_str().unwrap()))
            .collect();
        have.sort();
        let listed: Vec<&str> = SOURCE.iter().map(|(n, _)| *n).filter(|n| n.starts_with("src/")).collect();
        assert_eq!(have, listed);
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
    fn puts_are_confined() {
        let dir = scratch("put");
        let root = dir.join("root");
        std::fs::create_dir_all(&root).unwrap();
        for bad in ["../../evil", "/tmp/evil-abs", "a/../../evil"] {
            assert!(put_file(&root, &mut None, &whole(bad, b"abc", 0o644), b"abc", filetime::FileTime::now()).is_err(), "{bad}");
        }
        for to in ["../../etc/passwd", "/etc/passwd"] {
            let hdr = FileHdr { path: "link".into(), kind: KIND_LINK, link: Some(to.into()), exists: true, ..Default::default() };
            assert!(apply_put(&root, &hdr).is_err(), "{to}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
