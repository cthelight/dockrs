//! File browsing/editing inside a stack's directory.
//!
//! All paths are relative to the stack directory and resolved safely:
//! only plain relative components are accepted and the final path must
//! canonicalize to somewhere inside the (canonicalized) stack directory,
//! so `..` and symlink escapes are rejected.
//!
//! File names that are not valid UTF-8 cannot be represented in the JSON
//! API: they are listed with U+FFFD substitution (and can therefore not be
//! fetched back by path). Renaming or removing them takes a shell.

use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use serde::Serialize;

/// Largest file the editor will load or save.
pub const MAX_EDIT_BYTES: u64 = 1024 * 1024;
/// Bytes sniffed when deciding text vs. binary for listing.
const SNIFF_BYTES: usize = 8192;
/// Files up to this size get the full UTF-8 + NUL check before being
/// overwritten; beyond it, work is bounded by falling back to the sniff.
/// A file without a NUL byte in its first 8 MiB is text for any practical
/// purpose, and unbounded reads would let one huge file stall the server.
const TEXT_CHECK_LIMIT: u64 = 8 * 1024 * 1024;
/// Save temp files older than this are considered orphaned (a crashed
/// server mid-save) and swept; live saves finish in milliseconds.
const ORPHAN_TMP_AGE_SECS: u64 = 60;
/// Cap on the target-name suffix of a save temp file, so the temp name
/// stays within NAME_MAX (255) even for deeply nested targets.
const TMP_NAME_TAIL: usize = 48;
/// Prefix of save temp files; also the sweep pattern for orphans.
const TMP_PREFIX: &str = ".dockrs-tmp-";
/// Largest page a single directory listing may return. One page bounds the
/// per-entry work (stat + text sniff) a request can trigger, so the server
/// stays responsive even on a pathological directory; anything past a page
/// is reached by paginating (`offset`), not by truncating the listing.
pub const MAX_LIST_PAGE: usize = 2000;

/* ----- marker errors -----
 * Wrapped in `anyhow::Error` so the API layer can map failures to precise
 * HTTP statuses instead of guessing: anything downcastable to one of these
 * markers is a client-side outcome; everything else is an unexpected I/O
 * failure and becomes a 500. */

/// No such file in the stack directory. → 404
#[derive(Debug)]
pub struct FileNotFound(pub String);

/// Malformed request: bad or escaping path, or content that cannot be saved.
/// → 400
#[derive(Debug)]
pub struct BadRequest(pub String);

/// The resource's current state blocks the operation (e.g. a binary file the
/// editor refuses to overwrite). → 409
#[derive(Debug)]
pub struct Conflict(pub String);

/// The file changed on disk since the client loaded it. → 409
#[derive(Debug)]
pub struct MtimeConflict(pub String);

impl std::fmt::Display for FileNotFound {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for FileNotFound {}

impl std::fmt::Display for BadRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for BadRequest {}

impl std::fmt::Display for Conflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Conflict {}

impl std::fmt::Display for MtimeConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for MtimeConflict {}

/// File mtime in milliseconds since the UNIX epoch (0 if unavailable).
/// Milliseconds, not nanoseconds, so the value survives a JSON round-trip
/// through JavaScript without losing precision.
pub(crate) fn mtime_ms(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Serialize)]
pub struct FileEntry {
    /// Slash-separated path relative to the stack directory.
    pub path: String,
    /// Directories are listed too (the UI draws them as tree nodes, empty
    /// ones included); for those, size and is_text are meaningless.
    pub is_dir: bool,
    pub size: u64,
    pub is_text: bool,
}

/// Result of reading a file for the editor.
#[derive(Debug)]
pub enum FileRead {
    /// `mtime_ms` is the file's modification time, so the client can send it
    /// back on save for optimistic locking.
    Text {
        content: String,
        size: u64,
        mtime_ms: u64,
    },
    /// Exists but does not look like text (NUL bytes / invalid UTF-8).
    Binary {
        size: u64,
    },
    TooLarge {
        size: u64,
    },
}

/// Result of [`list_dir`]: one page of a single directory's entries, plus
/// how many listable entries the directory holds in total. `files.len() <
/// total` means the page is partial: the next page starts at `offset +
/// files.len()` (the client's "show more"). `truncated` is that comparison,
/// spelled out for the JSON API.
#[derive(Debug)]
pub struct FileList {
    pub files: Vec<FileEntry>,
    /// Every listable entry in the directory (same filter as the page),
    /// not just the ones on this page.
    pub total: usize,
    pub truncated: bool,
}

/// Lists one directory inside `stack_dir`: its immediate entries as a page
/// of at most `limit`, starting at entry `offset`, sorted directories-first
/// then by name — the order the tree renders in, and a stable basis for
/// offset pagination. `rel_dir` is the directory's stack-relative path;
/// empty (or `.`) means the stack root itself.
///
/// Hidden entries are skipped except `.env` / `.env.*` files, which compose
/// reads for interpolation and users need to edit. Binary files are flagged,
/// not omitted. Directories are listed too — the UI shows them as tree nodes.
/// The whole directory is counted (cheap: names and kinds only, no stat or
/// sniff beyond the returned page), so a huge directory paginates instead of
/// being cut short.
pub fn list_dir(stack_dir: &Path, rel_dir: &str, offset: usize, limit: usize) -> Result<FileList> {
    let root = stack_dir
        .canonicalize()
        .with_context(|| format!("stack directory {}", stack_dir.display()))?;
    let dir = resolve_dir(&root, rel_dir)?;
    let shown = rel_dir.trim();
    if !dir.is_dir() {
        let what = if shown.is_empty() {
            stack_dir.display().to_string()
        } else {
            shown.to_string()
        };
        return Err(BadRequest(format!("`{what}` is not a directory")).into());
    }
    let entries =
        fs::read_dir(&dir).with_context(|| format!("failed to read {}", dir.display()))?;
    // Names and kinds only for the whole directory; the page's metadata and
    // text sniffing happen after slicing, so a huge directory costs one
    // readdir here, not thousands of stats.
    let mut visible: Vec<(String, std::fs::DirEntry, bool)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        // Skip hidden entries, except dotenv files (compose reads `.env` for
        // interpolation and the editor offers an `env` highlighting mode).
        let is_dotenv = name == ".env" || name.starts_with(".env.");
        if name.starts_with('.') && !is_dotenv {
            continue;
        }
        // Symlinks are not listed: `file_type` does not follow them, so
        // neither a symlinked file nor a symlinked directory appears (and no
        // symlink loop can hang the walk).
        let is_dir = match entry.file_type() {
            Ok(t) if t.is_dir() => true,
            Ok(t) if t.is_file() => false,
            _ => continue,
        };
        visible.push((name, entry, is_dir));
    }
    // Directories first, then alphabetical — see the doc comment.
    visible.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    let total = visible.len();
    let mut files = Vec::new();
    for (_name, entry, is_dir) in visible.into_iter().skip(offset).take(limit) {
        let path = entry.path();
        let size = if is_dir {
            0
        } else {
            entry.metadata().map(|m| m.len()).unwrap_or(0)
        };
        files.push(FileEntry {
            path: rel_path(&root, &path),
            is_dir,
            size,
            is_text: !is_dir && sniff_text(&path),
        });
    }
    let truncated = offset.saturating_add(files.len()) < total;
    Ok(FileList {
        files,
        total,
        truncated,
    })
}

/// Resolves a stack-relative directory path inside the canonicalized stack
/// directory, rejecting traversal and symlink escapes exactly like
/// [`safe_join`] — except that empty (or `.`) is allowed and means the stack
/// root itself.
fn resolve_dir(root: &Path, rel_dir: &str) -> Result<PathBuf> {
    let rel_dir = rel_dir.trim();
    if rel_dir.is_empty() || rel_dir == "." {
        return Ok(root.to_path_buf());
    }
    let p = Path::new(rel_dir);
    if p.is_absolute() {
        return Err(BadRequest("absolute paths are not allowed".into()).into());
    }
    for c in p.components() {
        if !matches!(c, Component::Normal(_)) {
            return Err(BadRequest(format!("invalid path `{rel_dir}`")).into());
        }
    }
    // canonicalize resolves symlinks, so the prefix check below also
    // rejects symlinks pointing outside the stack directory.
    let canon = match root.join(p).canonicalize() {
        Ok(c) => c,
        Err(_) => {
            return Err(FileNotFound(format!("`{rel_dir}` not found in this stack")).into());
        }
    };
    if !canon.starts_with(root) {
        return Err(BadRequest(format!("`{rel_dir}` escapes the stack directory")).into());
    }
    Ok(canon)
}

fn rel_path(root: &Path, p: &Path) -> String {
    p.strip_prefix(root)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Heuristic: text if the first bytes contain no NUL (classic `file`(1) check).
fn sniff_text(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; SNIFF_BYTES];
    match f.read(&mut buf) {
        Ok(0) => true, // empty file
        Ok(n) => !buf[..n].contains(&0),
        Err(_) => false,
    }
}

/// Stricter check used before overwriting: the whole file (up to
/// [`TEXT_CHECK_LIMIT`]) must be valid UTF-8 without NUL bytes. The 8 KiB
/// [`sniff_text`] heuristic alone would miss binary content past the
/// sniff window.
fn looks_text(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if meta.len() > TEXT_CHECK_LIMIT {
        return sniff_text(path);
    }
    let Ok(f) = fs::File::open(path) else {
        return false;
    };
    // Cap the read so a file that grew past the limit (racing with another
    // writer) can't pull an unbounded amount into memory.
    let mut bytes = Vec::new();
    if f.take(TEXT_CHECK_LIMIT + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return false;
    }
    if bytes.len() as u64 > TEXT_CHECK_LIMIT {
        return sniff_text(path);
    }
    String::from_utf8(bytes)
        .map(|s| !s.contains('\0'))
        .unwrap_or(false)
}

/// Resolves `rel_path` inside `stack_dir`, rejecting traversal and symlink
/// escapes. The file must already exist.
fn safe_join(stack_dir: &Path, rel_path_str: &str) -> Result<PathBuf> {
    let p = Path::new(rel_path_str);
    if p.as_os_str().is_empty() {
        return Err(BadRequest("empty path".into()).into());
    }
    if p.is_absolute() {
        return Err(BadRequest("absolute paths are not allowed".into()).into());
    }
    for c in p.components() {
        if !matches!(c, Component::Normal(_)) {
            return Err(BadRequest(format!("invalid path `{rel_path_str}`")).into());
        }
    }
    let root = stack_dir
        .canonicalize()
        .with_context(|| format!("stack directory {}", stack_dir.display()))?;
    // canonicalize resolves symlinks, so the prefix check below also
    // rejects symlinks pointing outside the stack directory.
    let canon = match stack_dir.join(p).canonicalize() {
        Ok(c) => c,
        Err(_) => {
            return Err(FileNotFound(format!("`{rel_path_str}` not found in this stack")).into());
        }
    };
    if !canon.starts_with(&root) {
        return Err(BadRequest(format!("`{rel_path_str}` escapes the stack directory")).into());
    }
    Ok(canon)
}

pub fn read_file(stack_dir: &Path, rel_path_str: &str) -> Result<FileRead> {
    let path = safe_join(stack_dir, rel_path_str)?;
    let meta = fs::metadata(&path).with_context(|| format!("failed to stat `{rel_path_str}`"))?;
    if !meta.is_file() {
        return Err(BadRequest(format!("`{rel_path_str}` is not a file")).into());
    }
    if meta.len() > MAX_EDIT_BYTES {
        return Ok(FileRead::TooLarge { size: meta.len() });
    }
    let bytes = fs::read(&path).with_context(|| format!("failed to read `{rel_path_str}`"))?;
    match String::from_utf8(bytes) {
        Ok(content) if !content.contains('\0') => Ok(FileRead::Text {
            content,
            size: meta.len(),
            mtime_ms: mtime_ms(&meta),
        }),
        _ => Ok(FileRead::Binary { size: meta.len() }),
    }
}

/// Best-effort removal of save temp files orphaned by a crashed or
/// interrupted save (see [`TMP_PREFIX`]). Only files older than
/// [`ORPHAN_TMP_AGE_SECS`] are removed — a live save finishes in
/// milliseconds, so anything younger may belong to a concurrent save.
fn sweep_orphan_temps(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let Some(cutoff) = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(ORPHAN_TMP_AGE_SECS))
    else {
        return;
    };
    for entry in entries.flatten() {
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .map(|t| t < cutoff)
            .unwrap_or(false);
        if !stale {
            continue;
        }
        let is_tmp = entry.file_name().to_string_lossy().starts_with(TMP_PREFIX);
        if is_tmp {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Saves `content` to `rel_path` atomically (temp file + fsync + rename +
/// directory fsync), preserving the original file's permissions. Refuses to
/// clobber binary files. The fsync before the rename means the new bytes are
/// on disk before the target's name points at them, and the directory fsync
/// after it makes the rename itself durable — together, a crash can never
/// leave a truncated target behind (the rename either survived and the new
/// content is there, or it didn't and the old content is).
///
/// If `expect_mtime_ms` is `Some`, the save fails with [`MtimeConflict`] when
/// the file's mtime differs — optimistic locking so a concurrent edit isn't
/// silently overwritten. The check runs a second time after the temp file
/// is complete and immediately before the rename, shrinking the lost-update
/// window from the whole save to its last instants; the race itself can't
/// be closed without a lock the rename would still bypass. `None` skips the
/// check. Returns `(size, mtime_ms)` so the client can refresh its baseline
/// after saving.
///
/// Known limitation of the locking: mtime is compared in *milliseconds*
/// (see [`mtime_ms`]), so two saves within the same millisecond are
/// indistinguishable and the second one would not see a conflict. A
/// single-user editing tool makes that window academic.
pub fn write_file(
    stack_dir: &Path,
    rel_path_str: &str,
    content: &str,
    expect_mtime_ms: Option<u64>,
) -> Result<(u64, u64)> {
    if content.len() as u64 > MAX_EDIT_BYTES {
        return Err(BadRequest(format!(
            "content exceeds the {} KiB editor limit",
            MAX_EDIT_BYTES / 1024
        ))
        .into());
    }
    if content.contains('\0') {
        return Err(BadRequest("content contains NUL bytes".into()).into());
    }
    let path = safe_join(stack_dir, rel_path_str)?;
    let before = fs::metadata(&path).with_context(|| format!("failed to stat `{rel_path_str}`"))?;
    if let Some(expected) = expect_mtime_ms {
        let actual = mtime_ms(&before);
        if actual != expected {
            return Err(MtimeConflict(format!(
                "`{rel_path_str}` changed on disk since it was loaded — reload before saving"
            ))
            .into());
        }
    }
    if !looks_text(&path) {
        return Err(Conflict(format!(
            "refusing to overwrite `{rel_path_str}` — it does not look like a text file"
        ))
        .into());
    }
    let dir = path
        .parent()
        .ok_or_else(|| anyhow!("`{rel_path_str}` has no parent directory"))?;
    // Best-effort cleanup of temps left behind by interrupted saves.
    sweep_orphan_temps(dir);
    // Bounded temp name: pid + nanosecond nonce is unique per save; the
    // truncated target tail is only a debugging aid, and capping it keeps
    // the name within NAME_MAX (255) even for deeply nested targets —
    // unbounded, `fs::write` would fail with ENAMETOOLONG.
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tail: String = rel_path_str
        .replace('/', "-")
        .chars()
        .take(TMP_NAME_TAIL)
        .collect();
    let tmp = dir.join(format!(
        "{TMP_PREFIX}{}-{}.{}",
        std::process::id(),
        nonce,
        tail
    ));
    let mut f =
        fs::File::create(&tmp).with_context(|| format!("failed to write `{rel_path_str}`"))?;
    f.write_all(content.as_bytes())
        .with_context(|| format!("failed to write `{rel_path_str}`"))?;
    // Durability: the bytes must be on disk before the rename makes them
    // visible under the target's name — a crash in between would otherwise
    // leave a truncated (or empty) compose file behind.
    f.sync_all()
        .with_context(|| format!("failed to sync `{rel_path_str}`"))?;
    drop(f);
    if let Ok(m) = fs::metadata(&path) {
        let _ = fs::set_permissions(&tmp, m.permissions());
    }
    // Narrow the lost-update window: re-check the mtime after the temp
    // file is complete and immediately before the rename clobbers the
    // target. A target deleted in the meantime is not a conflict — the
    // rename simply recreates it.
    if let Some(expected) = expect_mtime_ms
        && let Ok(now) = fs::metadata(&path)
        && mtime_ms(&now) != expected
    {
        let _ = fs::remove_file(&tmp);
        return Err(MtimeConflict(format!(
            "`{rel_path_str}` changed on disk since it was loaded — reload before saving"
        ))
        .into());
    }
    if let Err(e) = fs::rename(&tmp, &path) {
        let _ = fs::remove_file(&tmp);
        return Err(anyhow::Error::new(e).context(format!("failed to save `{rel_path_str}`")));
    }
    // Make the rename durable: without syncing the directory, a power loss
    // can roll the rename back (the file reverts to its old content — not
    // truncated, but not saved either). Best-effort: some platforms refuse
    // to open a directory for syncing, and the save itself succeeded.
    if let Ok(dir_f) = fs::File::open(dir) {
        let _ = dir_f.sync_all();
    }
    let after = fs::metadata(&path).with_context(|| format!("failed to stat `{rel_path_str}`"))?;
    Ok((content.len() as u64, mtime_ms(&after)))
}

/// Result of [`create_entry`]: the normalized path of the created entry
/// (slash-separated, relative to the stack directory) and its kind.
#[derive(Debug)]
pub struct CreatedEntry {
    pub path: String,
    pub is_dir: bool,
}

/// Validates a relative entry path and flattens it to owned components:
/// rejects empty paths, absolute paths, and anything with a non-`Normal`
/// component (`..`, a leading `/` or `.`) — the same rule [`safe_join`]
/// enforces. Interior `.` and repeated slashes are normalized away by
/// `Path`, exactly as in [`safe_join`], so `a/./b` reads as `a/b`.
fn checked_components(name: &str) -> Result<Vec<String>> {
    let p = Path::new(name);
    if p.is_absolute() {
        return Err(BadRequest("absolute paths are not allowed".into()).into());
    }
    let mut comps = Vec::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => comps.push(s.to_string_lossy().into_owned()),
            // RootDir, CurDir, ParentDir: traversal or nonsense.
            _ => return Err(BadRequest(format!("invalid path `{name}`")).into()),
        }
    }
    if comps.is_empty() {
        return Err(BadRequest("empty path".into()).into());
    }
    Ok(comps)
}

/// Resolves the parent directory of the last component of `comps` under
/// `root`, creating missing levels as needed. Each existing level must be
/// a real directory: a symlink is refused even when it points back inside
/// the stack, matching [`safe_join`]'s no-symlinks rule.
fn creating_parent(root: &Path, comps: &[String]) -> Result<PathBuf> {
    let mut cur = root.to_path_buf();
    for part in &comps[..comps.len() - 1] {
        cur = cur.join(part);
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.is_dir() => {}
            Ok(_) => {
                return Err(BadRequest(format!("`{part}` exists and is not a directory")).into());
            }
            Err(_) => {
                fs::create_dir(&cur)
                    .with_context(|| format!("failed to create directory `{part}`"))?;
            }
        }
    }
    Ok(cur)
}

/// Like [`creating_parent`], but for operations on an entry that must
/// already exist: every parent level must exist and be a real directory
/// (no symlinks). A missing or wrong-type level means the entry itself
/// does not exist, so the whole path is a [`FileNotFound`].
fn existing_parent(root: &Path, comps: &[String], name: &str) -> Result<PathBuf> {
    let mut cur = root.to_path_buf();
    for part in &comps[..comps.len() - 1] {
        cur = cur.join(part);
        match fs::symlink_metadata(&cur) {
            Ok(m) if m.is_dir() => {}
            _ => {
                return Err(FileNotFound(format!("`{name}` not found in this stack")).into());
            }
        }
    }
    Ok(cur)
}

/// Creates a new empty file — or a directory, when `name` ends in `/` —
/// inside `stack_dir`, making parent directories as needed.
///
/// Safety follows [`safe_join`]: only plain relative components are
/// accepted (no `..`, no absolute paths), and every existing intermediate
/// directory is checked to be a real directory rather than a symlink, so
/// creation can never follow a link out of the stack directory. An entry
/// already at the target path (a symlink included — creating through it
/// would follow the link) is a [`Conflict`], never overwritten.
pub fn create_entry(stack_dir: &Path, name: &str) -> Result<CreatedEntry> {
    // A trailing slash means "make a directory"; repeated slashes carry
    // the same intent ("a/b//" is still "a/b/").
    let is_dir = name.ends_with('/');
    let comps = checked_components(name)?;
    let root = stack_dir
        .canonicalize()
        .with_context(|| format!("stack directory {}", stack_dir.display()))?;
    let parent = creating_parent(&root, &comps)?;

    let target = parent.join(&comps[comps.len() - 1]);
    // symlink_metadata, not metadata: a symlink at the target counts as
    // existing — creating "through" it would follow the link.
    if fs::symlink_metadata(&target).is_ok() {
        return Err(Conflict(format!("`{name}` already exists in this stack")).into());
    }
    if is_dir {
        fs::create_dir(&target).with_context(|| format!("failed to create directory `{name}`"))?;
    } else {
        // create_new fails rather than truncating, so a race with another
        // creator can't clobber the winner's file.
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .with_context(|| format!("failed to create `{name}`"))?;
    }
    Ok(CreatedEntry {
        path: comps.join("/"),
        is_dir,
    })
}

/// Result of [`rename_entry`]: the old and new normalized paths
/// (slash-separated, relative to the stack directory) and the entry's kind.
#[derive(Debug)]
pub struct RenamedEntry {
    pub from: String,
    pub to: String,
    pub is_dir: bool,
}

/// Renames (or moves) an entry inside `stack_dir`; missing parent
/// directories of the target are created, so `app.conf` can move into a
/// new `conf.d/` in one step. Directories move with their contents.
///
/// Safety follows [`safe_join`]: only plain relative components on either
/// side, and every existing intermediate directory must be a real
/// directory rather than a symlink. The source must exist and must not
/// itself be a symlink; an entry already at the target (a symlink
/// included) is a [`Conflict`] — rename never overwrites.
pub fn rename_entry(stack_dir: &Path, from: &str, to: &str) -> Result<RenamedEntry> {
    let from_comps = checked_components(from)?;
    let to_comps = checked_components(to)?;
    let root = stack_dir
        .canonicalize()
        .with_context(|| format!("stack directory {}", stack_dir.display()))?;

    let src_parent = existing_parent(&root, &from_comps, from)?;
    let src = src_parent.join(&from_comps[from_comps.len() - 1]);
    // symlink_metadata, not metadata: a symlink source is refused rather
    // than moved — the no-symlinks rule keeps the model simple, and the
    // file list never shows one anyway.
    let src_meta = fs::symlink_metadata(&src).map_err(|_| {
        anyhow::Error::new(FileNotFound(format!("`{from}` not found in this stack")))
    })?;
    if src_meta.file_type().is_symlink() {
        return Err(BadRequest(format!("`{from}` is a symlink")).into());
    }
    let is_dir = src_meta.is_dir();

    let dst_parent = creating_parent(&root, &to_comps)?;
    let dst = dst_parent.join(&to_comps[to_comps.len() - 1]);
    // Moving a directory under itself would fail at the OS level with an
    // opaque EINVAL; refuse it up front with a clear message. Component-
    // wise starts_with, so "a" → "ab" is not caught by this.
    if is_dir && dst.starts_with(&src) {
        return Err(BadRequest(format!("`{from}` cannot be moved into itself")).into());
    }
    // Check-then-act: `fs::rename` overwrites an existing target, so the
    // never-overwrite guarantee is this check plus the (tiny) window after
    // it. std exposes no RENAME_NOREPLACE; closing the window would need
    // libc, which isn't worth it for a racer that already needs write
    // access to the stack directory.
    if fs::symlink_metadata(&dst).is_ok() {
        return Err(Conflict(format!("`{to}` already exists in this stack")).into());
    }
    fs::rename(&src, &dst).with_context(|| format!("failed to rename `{from}` to `{to}`"))?;
    Ok(RenamedEntry {
        from: from_comps.join("/"),
        to: to_comps.join("/"),
        is_dir,
    })
}

/// Deletes an entry — a file, or a directory that is empty — from
/// `stack_dir`.
///
/// Safety follows [`safe_join`]: only plain relative components, and no
/// symlinks at any level, the entry itself included (unlinking a link is
/// safe, but the rule keeps the model uniform). A non-empty directory is
/// a [`Conflict`]: recursive deletion is never offered, so one slip can't
/// take a stack's data with it.
pub fn delete_entry(stack_dir: &Path, name: &str) -> Result<()> {
    let comps = checked_components(name)?;
    let root = stack_dir
        .canonicalize()
        .with_context(|| format!("stack directory {}", stack_dir.display()))?;
    let parent = existing_parent(&root, &comps, name)?;
    let target = parent.join(&comps[comps.len() - 1]);
    let meta = fs::symlink_metadata(&target).map_err(|_| {
        anyhow::Error::new(FileNotFound(format!("`{name}` not found in this stack")))
    })?;
    if meta.file_type().is_symlink() {
        return Err(BadRequest(format!("`{name}` is a symlink")).into());
    }
    if meta.is_dir() {
        match fs::remove_dir(&target) {
            Ok(()) => Ok(()),
            // remove_dir fails on a non-empty directory: that is the
            // refusal, mapped to a precise status — the contents stay.
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => {
                Err(Conflict(format!("`{name}` is not empty — delete its files first")).into())
            }
            Err(e) => Err(anyhow::Error::new(e).context(format!("failed to delete `{name}`"))),
        }
    } else if meta.is_file() {
        fs::remove_file(&target).with_context(|| format!("failed to delete `{name}`"))?;
        Ok(())
    } else {
        Err(BadRequest(format!("`{name}` is not a file or directory")).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let p =
            std::env::temp_dir().join(format!("dockrs-files-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn lists_directory_entries_with_text_flags() {
        let dir = tmpdir("list");
        fs::write(dir.join("compose.yml"), "services:\n").unwrap();
        fs::write(dir.join(".env"), "FOO=1\n").unwrap();
        fs::write(dir.join(".env.local"), "FOO=2\n").unwrap();
        fs::create_dir_all(dir.join("conf/deep/nested")).unwrap();
        fs::write(dir.join("conf/app.conf"), "a = 1\n").unwrap();
        fs::write(dir.join("blob.bin"), [0u8, 1, 2, 0, 3]).unwrap();
        fs::write(dir.join(".hidden"), "x").unwrap();
        fs::write(dir.join(".gitignore"), "x").unwrap();

        // The root page: directories first, then files alphabetically.
        // `.env`/`.env.local` are listed; `.hidden`/`.gitignore` are not.
        // Deeper entries belong to their own directory's listing.
        let listing = list_dir(&dir, "", 0, MAX_LIST_PAGE).unwrap();
        assert!(!listing.truncated, "a small directory is a complete page");
        assert_eq!(listing.total, 5);
        let paths: Vec<&str> = listing.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths,
            ["conf", ".env", ".env.local", "blob.bin", "compose.yml"]
        );
        assert!(listing.files[0].is_dir);
        assert!(!listing.files[1].is_dir && listing.files[1].is_text);
        assert!(!listing.files[3].is_text, "blob.bin is flagged binary");
        assert!(listing.files[4].is_text);

        // One level down: same shape, paths stay stack-relative.
        let listing = list_dir(&dir, "conf", 0, MAX_LIST_PAGE).unwrap();
        assert!(!listing.truncated);
        let paths: Vec<&str> = listing.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["conf/deep", "conf/app.conf"]);
        assert!(listing.files[0].is_dir);
        assert!(listing.files[1].is_text);

        // Traversal, escapes, and non-directories are rejected; a missing
        // directory is a 404-style error, never an empty listing.
        for bad in ["../escape", "conf/../../escape", "/absolute"] {
            let e = list_dir(&dir, bad, 0, MAX_LIST_PAGE).unwrap_err();
            assert!(
                e.downcast_ref::<BadRequest>().is_some(),
                "`{bad}` must be a bad request, got {e:?}"
            );
        }
        let e = list_dir(&dir, "compose.yml", 0, MAX_LIST_PAGE).unwrap_err();
        assert!(
            e.downcast_ref::<BadRequest>().is_some(),
            "a file is not a directory"
        );
        let e = list_dir(&dir, "nope", 0, MAX_LIST_PAGE).unwrap_err();
        assert!(
            e.downcast_ref::<FileNotFound>().is_some(),
            "missing dir is 404"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A directory too big for one page paginates: every listable entry is
    /// counted, the pages are contiguous slices of the directories-first
    /// order, and the client can tell a partial page from a complete one.
    #[test]
    fn lists_paginate_large_directories() {
        let dir = tmpdir("list-page");
        for n in ["a.txt", "b.txt", "c.txt", "d.txt", "e.txt"] {
            fs::write(dir.join(n), "x").unwrap();
        }
        fs::create_dir_all(dir.join("zdir")).unwrap();
        let order =
            |l: &FileList| -> Vec<String> { l.files.iter().map(|f| f.path.clone()).collect() };

        // Pages of two over {zdir, a..e}: the directory leads, then the
        // files in name order, and only the last page says it's complete.
        let p1 = list_dir(&dir, "", 0, 2).unwrap();
        assert_eq!(order(&p1), ["zdir", "a.txt"]);
        assert_eq!(p1.total, 6);
        assert!(p1.truncated);
        let p2 = list_dir(&dir, "", 2, 2).unwrap();
        assert_eq!(order(&p2), ["b.txt", "c.txt"]);
        assert!(p2.truncated);
        let p3 = list_dir(&dir, "", 4, 2).unwrap();
        assert_eq!(order(&p3), ["d.txt", "e.txt"]);
        assert!(!p3.truncated, "the last page fills exactly");

        // Exactly one full page with nothing left over is complete.
        let full = list_dir(&dir, "", 0, 6).unwrap();
        assert_eq!(full.files.len(), 6);
        assert!(!full.truncated);
        assert_eq!(full.total, 6);

        // Past the end there is nothing left to show — empty, not truncated.
        let past = list_dir(&dir, "", 6, 2).unwrap();
        assert!(past.files.is_empty());
        assert_eq!(past.total, 6);
        assert!(!past.truncated);

        // An empty directory is a complete (empty) listing.
        fs::create_dir_all(dir.join("empty")).unwrap();
        let empty = list_dir(&dir, "empty", 0, MAX_LIST_PAGE).unwrap();
        assert!(empty.files.is_empty());
        assert_eq!(empty.total, 0);
        assert!(!empty.truncated);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_detects_binary_and_text() {
        let dir = tmpdir("read");
        fs::write(dir.join("ok.yml"), "key: value\n").unwrap();
        fs::write(dir.join("bad.bin"), [0u8, 65, 0]).unwrap();

        match read_file(&dir, "ok.yml").unwrap() {
            FileRead::Text { content, .. } => assert_eq!(content, "key: value\n"),
            other => panic!("expected text, got {other:?}"),
        }
        assert!(matches!(
            read_file(&dir, "bad.bin").unwrap(),
            FileRead::Binary { .. }
        ));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_traversal_and_escapes() {
        let dir = tmpdir("safe");
        fs::write(dir.join("f.txt"), "x").unwrap();
        assert!(safe_join(&dir, "../evil").is_err());
        assert!(safe_join(&dir, "..").is_err());
        assert!(safe_join(&dir, "/etc/passwd").is_err());
        assert!(safe_join(&dir, "a/../../b").is_err());

        // symlink pointing outside the stack dir
        let outside = tmpdir("safe-outside");
        fs::write(outside.join("secret.txt"), "s").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.join("secret.txt"), dir.join("link.txt")).unwrap();
        #[cfg(unix)]
        assert!(safe_join(&dir, "link.txt").is_err());

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn write_is_atomic_and_preserves_content() {
        let dir = tmpdir("write");
        fs::write(dir.join("f.yml"), "old: 1\n").unwrap();
        let (n, _mtime) = write_file(&dir, "f.yml", "new: 2\n", None).unwrap();
        assert_eq!(n, 7);
        assert_eq!(fs::read_to_string(dir.join("f.yml")).unwrap(), "new: 2\n");
        // no temp files left behind
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with(TMP_PREFIX))
            .collect();
        assert!(leftovers.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_handles_long_target_names() {
        let dir = tmpdir("longname");
        fs::create_dir_all(dir.join("sub")).unwrap();
        // A ~250-char component: the old unbounded temp name (prefix + pid
        // + nanos + full relative path) would exceed NAME_MAX and fail with
        // ENAMETOOLONG; the bounded tail keeps the temp name short. The
        // target must already exist (write_file overwrites), so seed it.
        let rel = format!("sub/{}.yml", "n".repeat(250));
        fs::write(dir.join(&rel), "old: 1\n").unwrap();
        write_file(&dir, &rel, "ok: 1\n", None).unwrap();
        assert_eq!(fs::read_to_string(dir.join(&rel)).unwrap(), "ok: 1\n");
        let leftovers: Vec<_> = fs::read_dir(dir.join("sub"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with(TMP_PREFIX))
            .collect();
        assert!(leftovers.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sweep_removes_only_orphan_temps() {
        let dir = tmpdir("sweep");
        fs::write(dir.join("f.yml"), "v: 1\n").unwrap();
        // An orphan from a "crash" a while ago, and a young temp that a
        // concurrent save might still own.
        let orphan = dir.join(format!("{TMP_PREFIX}1-1.old"));
        let fresh = dir.join(format!("{TMP_PREFIX}2-2.new"));
        fs::write(&orphan, "x").unwrap();
        fs::write(&fresh, "x").unwrap();
        let file = fs::OpenOptions::new().write(true).open(&orphan).unwrap();
        file.set_modified(
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000),
        )
        .unwrap();
        drop(file);

        write_file(&dir, "f.yml", "v: 2\n", None).unwrap();
        assert!(!orphan.exists(), "old orphan should be swept");
        assert!(fresh.exists(), "young temp belongs to a live save");
        fs::remove_file(&fresh).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_refuses_binary_past_the_sniff_window() {
        let dir = tmpdir("deepbin");
        // 9 KiB of text with a NUL past the 8 KiB sniff window: the listing
        // heuristic calls it text, but the overwrite check must not.
        let mut bytes = vec![b'a'; 9 * 1024];
        bytes[9 * 1024 - 1] = 0;
        fs::write(dir.join("b.bin"), &bytes).unwrap();
        assert!(sniff_text(&dir.join("b.bin")), "listing heuristic passes");
        let e = write_file(&dir, "b.bin", "text", None).unwrap_err();
        assert!(e.downcast_ref::<Conflict>().is_some(), "got: {e}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_allows_overwriting_large_text_files() {
        let dir = tmpdir("bigtext");
        // Larger than the editor's load limit but well under the full-check
        // cap: plain text, so overwriting stays allowed.
        fs::write(dir.join("big.yml"), "key: value\n".repeat(200 * 1024)).unwrap();
        write_file(&dir, "big.yml", "small\n", None).unwrap();
        assert_eq!(fs::read_to_string(dir.join("big.yml")).unwrap(), "small\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_refuses_binary_targets() {
        let dir = tmpdir("wbin");
        fs::write(dir.join("b.bin"), [0u8, 1]).unwrap();
        assert!(write_file(&dir, "b.bin", "text", None).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_refuses_non_utf8_without_nul() {
        // Invalid UTF-8 but no NUL bytes: the 8KB sniff alone would pass it.
        let dir = tmpdir("wbin2");
        fs::write(dir.join("b2.bin"), [0xff, 0xfe, 0xfd, 0xa0]).unwrap();
        assert!(write_file(&dir, "b2.bin", "text", None).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_checks_mtime_when_requested() {
        let dir = tmpdir("mtime");
        fs::write(dir.join("f.yml"), "v: 1\n").unwrap();
        let FileRead::Text { mtime_ms, .. } = read_file(&dir, "f.yml").unwrap() else {
            panic!("expected text");
        };

        // Matching mtime → save succeeds and reports the new mtime.
        let (size, new_mtime) = write_file(&dir, "f.yml", "v: 2\n", Some(mtime_ms)).unwrap();
        assert_eq!(size, 5);
        assert!(new_mtime > 0);

        // Stale mtime → MtimeConflict, and the file is left untouched.
        let e = write_file(&dir, "f.yml", "v: 3\n", Some(mtime_ms.wrapping_sub(1))).unwrap_err();
        assert!(e.downcast_ref::<MtimeConflict>().is_some(), "got: {e}");
        assert_eq!(fs::read_to_string(dir.join("f.yml")).unwrap(), "v: 2\n");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn errors_carry_typed_markers() {
        let dir = tmpdir("typed");
        fs::write(dir.join("f.txt"), "x").unwrap();
        fs::write(dir.join("b.bin"), [0u8, 1]).unwrap();

        // missing file → FileNotFound
        let e = read_file(&dir, "nope.txt").unwrap_err();
        assert!(e.downcast_ref::<FileNotFound>().is_some(), "got: {e}");
        // malformed / escaping paths → BadRequest
        assert!(
            safe_join(&dir, "../evil")
                .unwrap_err()
                .downcast_ref::<BadRequest>()
                .is_some()
        );
        assert!(
            safe_join(&dir, "/etc/passwd")
                .unwrap_err()
                .downcast_ref::<BadRequest>()
                .is_some()
        );
        assert!(
            write_file(&dir, "f.txt", "a\0b", None)
                .unwrap_err()
                .downcast_ref::<BadRequest>()
                .is_some()
        );
        // binary target → Conflict
        let e = write_file(&dir, "b.bin", "text", None).unwrap_err();
        assert!(e.downcast_ref::<Conflict>().is_some(), "got: {e}");
        // unrelated failures stay untyped (→ 500)
        let e = read_file(&dir.join("nonexistent-stack"), "f.txt").unwrap_err();
        assert!(e.downcast_ref::<FileNotFound>().is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_makes_files_dirs_and_parents() {
        let dir = tmpdir("create");
        // A plain name makes an empty file.
        let e = create_entry(&dir, "notes.txt").unwrap();
        assert_eq!(e.path, "notes.txt");
        assert!(!e.is_dir);
        assert_eq!(fs::metadata(dir.join("notes.txt")).unwrap().len(), 0);
        // A trailing slash makes a directory; the reported path is
        // normalized (no trailing slash).
        let e = create_entry(&dir, "conf.d/").unwrap();
        assert_eq!(e.path, "conf.d");
        assert!(e.is_dir);
        assert!(dir.join("conf.d").is_dir());
        // Missing parents are created as needed.
        let e = create_entry(&dir, "a/b/c.txt").unwrap();
        assert_eq!(e.path, "a/b/c.txt");
        assert!(dir.join("a/b").is_dir() && dir.join("a/b/c.txt").is_file());
        // Repeated trailing slashes carry the same intent.
        create_entry(&dir, "x//").unwrap();
        assert!(dir.join("x").is_dir());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_rejects_unsafe_names() {
        let dir = tmpdir("create-unsafe");
        // (`a/./b` is deliberately absent: Rust's Path — like safe_join's
        // component check — normalizes interior `.` away, so it is safe.)
        for bad in [
            "",
            "/",
            "///",
            "../evil",
            "a/../b",
            "/etc/passwd",
            ".",
            "./x",
        ] {
            let e = create_entry(&dir, bad).unwrap_err();
            assert!(e.downcast_ref::<BadRequest>().is_some(), "`{bad}` → {e}");
        }
        // Nothing was created — the rejections happen before any I/O.
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_refuses_existing_entries() {
        let dir = tmpdir("create-exists");
        fs::write(dir.join("f.txt"), "x").unwrap();
        fs::create_dir(dir.join("d")).unwrap();
        // The same name as a file, as a directory target, and with the
        // directory's trailing slash are all conflicts.
        for name in ["f.txt", "d", "d/"] {
            let e = create_entry(&dir, name).unwrap_err();
            assert!(e.downcast_ref::<Conflict>().is_some(), "`{name}` → {e}");
        }
        // The existing entries are untouched.
        assert_eq!(fs::read_to_string(dir.join("f.txt")).unwrap(), "x");
        assert!(dir.join("d").is_dir());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_refuses_symlinks_and_file_parents() {
        let dir = tmpdir("create-links");
        let outside = tmpdir("create-links-out");
        #[cfg(unix)]
        {
            // A symlinked directory pointing outside: creating "through"
            // it must be refused, not followed.
            std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();
            let e = create_entry(&dir, "link/inside.txt").unwrap_err();
            assert!(e.downcast_ref::<BadRequest>().is_some(), "got: {e}");
            assert!(!outside.join("inside.txt").exists());
            // A symlink as the final component counts as existing.
            std::os::unix::fs::symlink(outside.join("secret.txt"), dir.join("l2.txt")).unwrap();
            let e = create_entry(&dir, "l2.txt").unwrap_err();
            assert!(e.downcast_ref::<Conflict>().is_some(), "got: {e}");
        }
        // A file where a parent directory is needed.
        fs::write(dir.join("f.txt"), "x").unwrap();
        let e = create_entry(&dir, "f.txt/child").unwrap_err();
        assert!(e.downcast_ref::<BadRequest>().is_some(), "got: {e}");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn rename_moves_files_dirs_and_creates_parents() {
        let dir = tmpdir("rename");
        fs::write(dir.join("a.txt"), "x").unwrap();
        // A plain rename within the directory; the reported paths are
        // normalized.
        let r = rename_entry(&dir, "a.txt", "b.txt").unwrap();
        assert_eq!(r.from, "a.txt");
        assert_eq!(r.to, "b.txt");
        assert!(!r.is_dir);
        assert!(!dir.join("a.txt").exists());
        assert_eq!(fs::read_to_string(dir.join("b.txt")).unwrap(), "x");
        // Missing parents of the target are created; a directory (with
        // its contents) moves across directories in one step.
        fs::create_dir(dir.join("old")).unwrap();
        fs::write(dir.join("old/inner.txt"), "y").unwrap();
        let r = rename_entry(&dir, "old", "deep/new/old").unwrap();
        assert!(r.is_dir);
        assert_eq!(r.to, "deep/new/old");
        assert_eq!(
            fs::read_to_string(dir.join("deep/new/old/inner.txt")).unwrap(),
            "y"
        );
        assert!(!dir.join("old").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_rejects_unsafe_paths_and_overwrites() {
        let dir = tmpdir("rename-bad");
        fs::write(dir.join("a.txt"), "x").unwrap();
        fs::write(dir.join("keep.txt"), "k").unwrap();
        for (from, to) in [
            ("", "x"),
            ("a.txt", ""),
            ("../evil", "x"),
            ("a.txt", "../evil"),
            ("/etc/passwd", "x"),
            ("a.txt", "/tmp/x"),
        ] {
            let e = rename_entry(&dir, from, to).unwrap_err();
            assert!(
                e.downcast_ref::<BadRequest>().is_some(),
                "`{from}` → `{to}` → {e}"
            );
        }
        // The target existing is a conflict, a missing source a 404 —
        // neither touches the disk.
        let e = rename_entry(&dir, "a.txt", "keep.txt").unwrap_err();
        assert!(e.downcast_ref::<Conflict>().is_some(), "got: {e}");
        let e = rename_entry(&dir, "nope.txt", "x").unwrap_err();
        assert!(e.downcast_ref::<FileNotFound>().is_some(), "got: {e}");
        assert_eq!(fs::read_to_string(dir.join("a.txt")).unwrap(), "x");
        assert_eq!(fs::read_to_string(dir.join("keep.txt")).unwrap(), "k");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_refuses_symlinks_and_self_moves() {
        let dir = tmpdir("rename-links");
        let outside = tmpdir("rename-links-out");
        #[cfg(unix)]
        {
            // A symlink source is refused, not moved.
            std::os::unix::fs::symlink(outside.join("f.txt"), dir.join("link.txt")).unwrap();
            let e = rename_entry(&dir, "link.txt", "moved.txt").unwrap_err();
            assert!(e.downcast_ref::<BadRequest>().is_some(), "got: {e}");
            // A symlinked parent directory blocks the source path.
            std::os::unix::fs::symlink(&outside, dir.join("dirlink")).unwrap();
            let e = rename_entry(&dir, "dirlink/inside.txt", "x").unwrap_err();
            assert!(e.downcast_ref::<FileNotFound>().is_some(), "got: {e}");
            // A symlink at the target counts as existing: conflict.
            std::os::unix::fs::symlink(outside.join("f.txt"), dir.join("taken.txt")).unwrap();
            fs::write(dir.join("a.txt"), "x").unwrap();
            let e = rename_entry(&dir, "a.txt", "taken.txt").unwrap_err();
            assert!(e.downcast_ref::<Conflict>().is_some(), "got: {e}");
            assert!(dir.join("a.txt").is_file());
        }
        // Moving a directory under itself is refused, not an OS-level EINVAL.
        fs::create_dir(dir.join("d")).unwrap();
        fs::write(dir.join("d/inner.txt"), "y").unwrap();
        let e = rename_entry(&dir, "d", "d/inner").unwrap_err();
        assert!(e.downcast_ref::<BadRequest>().is_some(), "got: {e}");
        assert_eq!(fs::read_to_string(dir.join("d/inner.txt")).unwrap(), "y");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }

    #[test]
    fn delete_removes_files_and_empty_dirs() {
        let dir = tmpdir("delete");
        fs::write(dir.join("f.txt"), "x").unwrap();
        fs::create_dir(dir.join("empty")).unwrap();
        fs::create_dir_all(dir.join("full")).unwrap();
        fs::write(dir.join("full/inner.txt"), "y").unwrap();
        delete_entry(&dir, "f.txt").unwrap();
        assert!(!dir.join("f.txt").exists());
        delete_entry(&dir, "empty").unwrap();
        assert!(!dir.join("empty").exists());
        // A non-empty directory is refused, never wiped: the contents
        // stay until they are deleted one by one.
        let e = delete_entry(&dir, "full").unwrap_err();
        assert!(e.downcast_ref::<Conflict>().is_some(), "got: {e}");
        assert!(dir.join("full/inner.txt").is_file());
        delete_entry(&dir, "full/inner.txt").unwrap();
        delete_entry(&dir, "full").unwrap();
        assert!(!dir.join("full").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_rejects_unsafe_names_and_missing() {
        let dir = tmpdir("delete-bad");
        fs::write(dir.join("f.txt"), "x").unwrap();
        // Traversal and absolute paths are 400s; missing entries (and a
        // file standing in for a parent directory) are 404s.
        for (bad, want_not_found) in [
            ("", false),
            ("/", false),
            ("../evil", false),
            ("/etc/passwd", false),
            ("nope.txt", true),
            ("f.txt/child", true),
        ] {
            let e = delete_entry(&dir, bad).unwrap_err();
            let is_nf = e.downcast_ref::<FileNotFound>().is_some();
            assert_eq!(is_nf, want_not_found, "`{bad}` → {e}");
            assert!(
                is_nf || e.downcast_ref::<BadRequest>().is_some(),
                "`{bad}` → {e}"
            );
        }
        // A symlink source is refused even though unlinking it would be
        // safe: the no-symlinks rule stays uniform.
        let outside = tmpdir("delete-bad-out");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.join("secret.txt"), dir.join("link.txt")).unwrap();
            let e = delete_entry(&dir, "link.txt").unwrap_err();
            assert!(e.downcast_ref::<BadRequest>().is_some(), "got: {e}");
            assert!(dir.join("link.txt").symlink_metadata().is_ok());
        }
        assert_eq!(fs::read_to_string(dir.join("f.txt")).unwrap(), "x");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&outside);
    }
}
