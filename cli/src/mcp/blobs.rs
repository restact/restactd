//! `put_blob` / `get_blob` (M9 task 4, DESIGN.md D26): file-root confinement for the bytes
//! a blob tool reads or writes on the local disk, plus the two tool bodies.
//!
//! The resolvers answer on the WHOLE path, never a prefix: the shape is refused first (an
//! absolute path, any `..`, a NUL, a trailing slash, no named component), then every component
//! is looked at on disk. Reads canonicalise and require the real path to sit inside the
//! canonical root (a symlink that stays inside is fine; one that leaves is not). Writes are
//! stricter: no component of the parent chain may be a symlink and the target itself may
//! never be one, so a write never travels through a link, and no directory is ever created.
//!
//! Residual race (stated, not hidden): std has no `openat`, so a directory in the parent
//! chain swapped for a symlink between the check and the write is not excluded by the open
//! itself. The target is created with `O_EXCL|O_NOFOLLOW` in a temp file and the parent is
//! re-verified immediately before the rename, which narrows the window to those two syscalls.

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};

use rmcp::model::{CallToolResult, ContentBlock, JsonObject};
use rmcp::ErrorData as McpError;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::mcp::bridge::BridgeServer;
use crate::mcp::problem::ProblemExt;

use restact::host::{BlobFetch, BlobTooLarge, HostClient, Invocation};

/// `RESTACT_MCP_MAX_BLOB_BYTES`'s default: the largest file `put_blob` sends (25 MiB).
pub(crate) const DEFAULT_MAX_BLOB_BYTES: usize = 25 * 1024 * 1024;

/// The most `get_blob { inline: true }` returns as base64 (64 KiB); larger is refused.
pub(crate) const INLINE_MAX_BYTES: usize = 64 * 1024;

/// The feature token both blob tools need.
const BINARY_VALUES: &str = "binary-values";

/// The relative components of `file`, or the reason its shape is refused.
fn shape(file: &str) -> Result<Vec<&std::ffi::OsStr>, String> {
    if file.contains('\0') {
        return Err("the file path holds a NUL byte".to_string());
    }
    if file.ends_with('/') {
        return Err(format!(
            "the file path {file:?} ends in '/', so it names a directory"
        ));
    }
    let mut parts = Vec::new();
    for component in Path::new(file).components() {
        match component {
            Component::Normal(name) => parts.push(name),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(format!(
                    "the file path {file:?} holds a '..' segment; paths are relative to \
                     RESTACT_MCP_FILE_ROOT and may not climb"
                ))
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "the file path {file:?} is absolute; give a path relative to \
                     RESTACT_MCP_FILE_ROOT"
                ))
            }
        }
    }
    if parts.is_empty() {
        return Err("the file path names the root itself, not a file".to_string());
    }
    Ok(parts)
}

fn canonical_root(root: &Path) -> Result<PathBuf, String> {
    std::fs::canonicalize(root).map_err(|err| {
        format!(
            "RESTACT_MCP_FILE_ROOT ({}) is not usable: {err}",
            root.display()
        )
    })
}

/// Resolve `file` (a path RELATIVE to `root`) for READING by `put_blob`.
///
/// `Ok(path)` only when, after canonicalisation, the target is a regular file whose real
/// path is inside the canonical `root`. Refused (`Err(reason)`): an absolute `file`
/// (even one that points inside the root), any `..` (interior `a/../../x` included), a NUL
/// byte, a trailing slash, the root itself (`""`, `"."`), a symlink anywhere in the path
/// (final component or a directory in the middle) that resolves outside the root, a missing
/// file, and any non-regular file (a directory).
pub(crate) fn resolve_read(root: &Path, file: &str) -> Result<PathBuf, String> {
    let parts = shape(file)?;
    let root = canonical_root(root)?;
    let mut joined = root.clone();
    joined.extend(parts);
    let real = std::fs::canonicalize(&joined)
        .map_err(|err| format!("cannot read {file:?} under RESTACT_MCP_FILE_ROOT: {err}"))?;
    if !real.starts_with(&root) {
        return Err(format!(
            "{file:?} resolves outside RESTACT_MCP_FILE_ROOT (through a symlink)"
        ));
    }
    let meta = std::fs::metadata(&real)
        .map_err(|err| format!("cannot read {file:?} under RESTACT_MCP_FILE_ROOT: {err}"))?;
    if !meta.is_file() {
        return Err(format!("{file:?} is not a regular file"));
    }
    Ok(real)
}

/// Resolve `file` (relative to `root`) for WRITING by `get_blob`.
///
/// `Ok(path)` is the path to create or replace: its PARENT must already exist, be a
/// directory and canonicalise inside the canonical `root` (this function never creates a
/// directory). Refused (`Err(reason)`): everything `resolve_read` refuses by shape, a
/// missing parent, a symlink in any directory component, an existing directory at the
/// target, ANY symlink already at the target (even with `overwrite`, and even one that
/// points inside the root: a write must never go through a link), any other non-regular
/// target, and an existing regular file unless `overwrite`.
pub(crate) fn resolve_write(root: &Path, file: &str, overwrite: bool) -> Result<PathBuf, String> {
    let mut parts = shape(file)?;
    let root = canonical_root(root)?;
    let name = parts
        .pop()
        .ok_or_else(|| "the file path names the root itself, not a file".to_string())?;
    let mut parent = root.clone();
    for dir in parts {
        parent.push(dir);
        match std::fs::symlink_metadata(&parent) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!(
                    "{file:?} passes through a symlinked directory; writes never follow a link"
                ))
            }
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "{file:?} passes through something that is not a directory"
                ))
            }
            Err(_) => {
                return Err(format!(
                    "the directory for {file:?} does not exist under RESTACT_MCP_FILE_ROOT; \
                     get_blob never creates directories"
                ))
            }
        }
    }
    let real_parent = std::fs::canonicalize(&parent)
        .map_err(|err| format!("cannot resolve the directory for {file:?}: {err}"))?;
    if !real_parent.starts_with(&root) {
        return Err(format!("{file:?} resolves outside RESTACT_MCP_FILE_ROOT"));
    }
    let target = real_parent.join(name);
    match std::fs::symlink_metadata(&target) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "{file:?} is a symlink; a write never goes through a link (even with overwrite)"
        )),
        Ok(meta) if meta.is_dir() => Err(format!("{file:?} is a directory")),
        Ok(meta) if !meta.is_file() => Err(format!("{file:?} is not a regular file")),
        Ok(_) if !overwrite => Err(format!(
            "{file:?} already exists; pass overwrite: true to replace it"
        )),
        Ok(_) => Ok(target),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(target),
        Err(err) => Err(format!("cannot inspect {file:?}: {err}")),
    }
}

/// Write `bytes` to `target` (a path `resolve_write` returned): a temp file in the same
/// directory (`O_EXCL|O_NOFOLLOW`, mode 0600 until renamed), then a rename, so an
/// interrupted write never leaves a partial file under the real name. Without `overwrite`
/// the final step is a `hard_link` (which fails on an existing name) rather than a rename,
/// so a file that appeared since the check is never replaced.
fn write_atomically(
    root: &Path,
    target: &Path,
    bytes: &[u8],
    overwrite: bool,
) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| "the target has no parent directory".to_string())?;
    let name = target
        .file_name()
        .ok_or_else(|| "the target has no file name".to_string())?;
    let tmp = parent.join(format!(
        ".{}.restact-mcp-{}.part",
        name.to_string_lossy(),
        std::process::id()
    ));
    let io = |what: &str, err: std::io::Error| format!("{what}: {err}");
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600)
        .open(&tmp)
        .map_err(|err| io("creating the temporary file", err))?;
    let outcome = (|| -> Result<(), String> {
        file.write_all(bytes).map_err(|err| io("writing", err))?;
        file.sync_all().map_err(|err| io("syncing", err))?;
        // Re-verify the directory right before it matters.
        let real_parent = std::fs::canonicalize(parent).map_err(|err| io("resolving", err))?;
        let root = canonical_root(root)?;
        if !real_parent.starts_with(&root) || real_parent != parent {
            return Err("the target directory changed during the write; aborted".to_string());
        }
        if overwrite {
            std::fs::rename(&tmp, target).map_err(|err| io("renaming into place", err))
        } else {
            std::fs::hard_link(&tmp, target)
                .map_err(|err| io("the file appeared during the download; not replaced", err))
        }
    })();
    if outcome.is_err() || !overwrite {
        let _ = std::fs::remove_file(&tmp);
    }
    outcome
}

/// Standard-alphabet, padded base64 (no dependency for 30 lines).
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (u32::from(chunk[0]) << 16)
            | (u32::from(*chunk.get(1).unwrap_or(&0)) << 8)
            | u32::from(*chunk.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[derive(Debug, Deserialize)]
struct PutBlobArgs {
    path: String,
    file: String,
    content_type: String,
}

#[derive(Debug, Deserialize)]
struct GetBlobArgs {
    path: String,
    file: String,
    #[serde(default)]
    overwrite: Option<bool>,
    #[serde(default)]
    inline: Option<bool>,
}

fn tool_error(title: &str, detail: &str) -> CallToolResult {
    let mut result = CallToolResult::structured_error(json!({"title": title, "detail": detail}));
    result.content = vec![ContentBlock::text(detail.to_string())];
    result
}

/// A `content_type` that is a single plausible media type: non-empty, printable ASCII, no
/// whitespace-only or control characters (it becomes a header value).
fn check_content_type(content_type: &str) -> Result<(), String> {
    let ok = !content_type.trim().is_empty()
        && content_type
            .chars()
            .all(|c| c.is_ascii_graphic() || c == ' ')
        && content_type.contains('/');
    // The host merges a JSON-family body into the object's properties instead of storing
    // a blob (`is_json_media_type`: application/json, text/json, any +json), so a "blob
    // upload" of one would silently rewrite properties. Parameters are ignored.
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if ok && (essence == "application/json" || essence == "text/json" || essence.ends_with("+json"))
    {
        return Err(format!(
            "'content_type' ({content_type:?}) is a JSON type: the host would merge the body \
             into the object's properties instead of storing a blob. Use put_object for \
             properties, or a non-JSON type such as application/octet-stream to store the \
             bytes; nothing was sent"
        ));
    }
    if ok {
        Ok(())
    } else {
        Err(format!(
            "'content_type' ({content_type:?}) must be a media type like image/png"
        ))
    }
}

/// Dispatch `put_blob` / `get_blob`. The caller has already refused a closed gate and an
/// `if_match`.
pub(crate) async fn call(
    server: &BridgeServer,
    name: &str,
    arguments: Option<JsonObject>,
    host: &HostClient,
    bearer: Option<&str>,
) -> Result<CallToolResult, McpError> {
    let Some(root) = server.file_root() else {
        return Err(McpError::invalid_params(
            format!("'{name}' is disabled: RESTACT_MCP_FILE_ROOT is not set"),
            None,
        ));
    };
    let doc = match BridgeServer::discover_for_tool(host, bearer).await? {
        Ok(doc) => doc,
        Err(timed_out) => return Ok(timed_out),
    };
    if !doc.service.has_feature(BINARY_VALUES) {
        return Ok(crate::mcp::tools::option_refusal(&format!(
            "'{name}' needs the host's `{BINARY_VALUES}` feature, which this host does not \
             advertise; nothing was sent"
        )));
    }
    let call = host.with_bearer(bearer);
    if name == crate::mcp::admin_tools::PUT_BLOB {
        let args: PutBlobArgs = crate::mcp::forge::deserialize_args(arguments, name)?;
        if let Err(refusal) = crate::mcp::route::check_blob_path(&args.path) {
            return Ok(tool_error("route not addressable", &refusal.to_string()));
        }
        if let Err(why) = check_content_type(&args.content_type) {
            return Ok(tool_error("invalid content type", &why));
        }
        let file = match resolve_read(root, &args.file) {
            Ok(file) => file,
            Err(why) => return Ok(tool_error("file refused", &why)),
        };
        let max = server.max_blob_bytes();
        let bytes = match read_bounded(&file, max) {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(size)) => {
                return Ok(tool_error(
                    "file too large",
                    &format!(
                        "{:?} is {size} bytes, over the local cap of {max} bytes \
                         (RESTACT_MCP_MAX_BLOB_BYTES); nothing was sent",
                        args.file
                    ),
                ))
            }
            Err(why) => return Ok(tool_error("file refused", &why)),
        };
        let size = bytes.len();
        if size == 0 {
            return Ok(tool_error(
                "file refused",
                &format!(
                    "{:?} is empty; the host cannot store an empty binary value; nothing was sent",
                    args.file
                ),
            ));
        }
        return match call.put_blob(&args.path, bytes, &args.content_type).await {
            Ok(Invocation::Ok { status, .. }) => {
                let mut result = CallToolResult::success(vec![ContentBlock::text(format!(
                    "Uploaded {size} bytes to '{}' as {}.",
                    args.path, args.content_type
                ))]);
                result.structured_content = Some(json!({
                    "path": args.path,
                    "bytes": size,
                    "contentType": args.content_type,
                    "status": status,
                }));
                Ok(result)
            }
            Ok(Invocation::Problem(problem)) => Ok(problem.into_tool_error()),
            Err(err) => crate::mcp::tools::host_failure(err),
        };
    }

    let args: GetBlobArgs = crate::mcp::forge::deserialize_args(arguments, name)?;
    if let Err(refusal) = crate::mcp::route::check_blob_path(&args.path) {
        return Ok(tool_error("route not addressable", &refusal.to_string()));
    }
    let inline = args.inline == Some(true);
    let target = if inline {
        None
    } else {
        match resolve_write(root, &args.file, args.overwrite == Some(true)) {
            Ok(target) => Some(target),
            Err(why) => return Ok(tool_error("file refused", &why)),
        }
    };
    let cap = if inline {
        INLINE_MAX_BYTES
    } else {
        server.max_blob_bytes()
    };
    let reply = match call.get_blob_bounded(&args.path, cap).await {
        Ok(BlobFetch::Ok(reply)) => reply,
        Ok(BlobFetch::Problem(problem)) => return Ok(problem.into_tool_error()),
        Err(err) => {
            if err.downcast_ref::<BlobTooLarge>().is_some() {
                let detail = if inline {
                    format!(
                        "the blob is larger than the inline cap of {INLINE_MAX_BYTES} bytes \
                         (64 KiB); fetch it to a file instead (inline: false)"
                    )
                } else {
                    format!(
                        "the blob is larger than {cap} bytes (RESTACT_MCP_MAX_BLOB_BYTES), so it \
                         was not downloaded"
                    )
                };
                return Ok(tool_error("blob too large", &detail));
            }
            return crate::mcp::tools::host_failure(err);
        }
    };
    let mut out = serde_json::Map::new();
    out.insert("bytes".to_string(), json!(reply.bytes.len()));
    out.insert("contentType".to_string(), json!(reply.content_type));
    out.insert("etag".to_string(), json!(reply.etag));
    let summary = match target {
        Some(target) => {
            if let Err(why) =
                write_atomically(root, &target, &reply.bytes, args.overwrite == Some(true))
            {
                return Ok(tool_error("write failed", &why));
            }
            out.insert("file".to_string(), json!(args.file));
            format!("Wrote {} bytes to {:?}.", reply.bytes.len(), args.file)
        }
        None => {
            out.insert("base64".to_string(), json!(base64(&reply.bytes)));
            format!("Returned {} bytes inline as base64.", reply.bytes.len())
        }
    };
    let mut result = CallToolResult::success(vec![ContentBlock::text(summary)]);
    result.structured_content = Some(Value::Object(out));
    Ok(result)
}

/// Read `path` (a regular file `resolve_read` returned) refusing to allocate past `max`:
/// `Ok(Err(size))` when the file is over the cap. Opened `O_NOFOLLOW`, so a symlink swapped in
/// after the check is an error, not a redirect; the length is taken from the OPEN handle.
fn read_bounded(path: &Path, max: usize) -> Result<Result<Vec<u8>, u64>, String> {
    use std::io::Read;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
        .map_err(|err| format!("cannot open the file: {err}"))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("cannot stat the file: {err}"))?;
    if !meta.is_file() {
        return Err("not a regular file".to_string());
    }
    if meta.len() > max as u64 {
        return Ok(Err(meta.len()));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    // `take` guards a file that grows after the stat.
    file.take((max as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| format!("reading the file: {err}"))?;
    if bytes.len() > max {
        return Ok(Err(bytes.len() as u64));
    }
    Ok(Ok(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);

    /// A scratch directory pair: `root` (the confinement root) and `outside` (a sibling
    /// the root must never reach), both removed on drop.
    struct Fs {
        base: PathBuf,
        root: PathBuf,
        outside: PathBuf,
    }

    impl Fs {
        fn new() -> Fs {
            let base = std::env::temp_dir().join(format!(
                "restact-mcp-blobs-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::SeqCst)
            ));
            let root = base.join("root");
            let outside = base.join("outside");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::create_dir_all(&outside).unwrap();
            std::fs::write(root.join("a.png"), b"inside").unwrap();
            std::fs::create_dir_all(root.join("sub")).unwrap();
            std::fs::write(root.join("sub/b.bin"), b"nested").unwrap();
            std::fs::write(outside.join("secret.txt"), b"secret").unwrap();
            Fs {
                base,
                root,
                outside,
            }
        }
    }

    impl Drop for Fs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    fn inside_root(fs: &Fs, resolved: &Path) -> bool {
        let root = std::fs::canonicalize(&fs.root).unwrap();
        // the resolved path may not exist yet (a write target), so check its parent
        let parent = resolved.parent().unwrap();
        std::fs::canonicalize(parent).unwrap().starts_with(root)
    }

    // --- resolve_read ---------------------------------------------------------------

    #[test]
    fn read_resolves_a_file_and_a_nested_file_inside_the_root() {
        let fs = Fs::new();
        for f in ["a.png", "sub/b.bin", "./a.png", "sub//b.bin"] {
            let got = resolve_read(&fs.root, f).unwrap_or_else(|e| panic!("{f}: {e}"));
            assert!(got.is_file(), "{f}: {got:?}");
            assert!(inside_root(&fs, &got), "{f}: {got:?}");
        }
        let a = resolve_read(&fs.root, "a.png").unwrap();
        assert_eq!(std::fs::read(a).unwrap(), b"inside");
    }

    #[test]
    fn read_refuses_dot_dot_that_leaves_the_root() {
        let fs = Fs::new();
        // control: the resolver works at all for this root
        assert!(resolve_read(&fs.root, "a.png").is_ok());
        for f in [
            "../outside/secret.txt",
            "a/../../x",
            "sub/../../outside/secret.txt",
            "sub/../../../etc/passwd",
            "..",
            "../root/a.png", // leaves and re-enters: still a `..` escape by shape
        ] {
            assert!(resolve_read(&fs.root, f).is_err(), "{f} must be refused");
        }
    }

    #[test]
    fn read_refuses_an_absolute_path_even_one_inside_the_root() {
        let fs = Fs::new();
        assert!(resolve_read(&fs.root, "a.png").is_ok());
        let inside = fs.root.join("a.png");
        let outside = fs.outside.join("secret.txt");
        for f in [
            inside.to_str().unwrap(),
            outside.to_str().unwrap(),
            "/etc/passwd",
        ] {
            assert!(resolve_read(&fs.root, f).is_err(), "{f} must be refused");
        }
    }

    #[test]
    fn read_refuses_a_symlink_that_points_outside_the_root() {
        let fs = Fs::new();
        assert!(resolve_read(&fs.root, "a.png").is_ok());
        // a file symlink
        symlink(fs.outside.join("secret.txt"), fs.root.join("leak.txt")).unwrap();
        // a symlinked DIRECTORY in the middle of the path
        symlink(&fs.outside, fs.root.join("portal")).unwrap();
        // a symlink chain that ends outside
        symlink(fs.root.join("leak.txt"), fs.root.join("hop.txt")).unwrap();
        for f in ["leak.txt", "portal/secret.txt", "hop.txt"] {
            assert!(resolve_read(&fs.root, f).is_err(), "{f} must be refused");
        }
    }

    #[test]
    fn read_accepts_a_symlink_that_stays_inside_the_root() {
        let fs = Fs::new();
        symlink(fs.root.join("a.png"), fs.root.join("alias.png")).unwrap();
        let got = resolve_read(&fs.root, "alias.png").unwrap();
        assert_eq!(std::fs::read(got).unwrap(), b"inside");
    }

    #[test]
    fn read_refuses_the_root_itself_and_directories() {
        let fs = Fs::new();
        assert!(resolve_read(&fs.root, "a.png").is_ok());
        for f in ["", ".", "./", "sub", "sub/", "/"] {
            assert!(resolve_read(&fs.root, f).is_err(), "{f:?} must be refused");
        }
    }

    #[test]
    fn read_refuses_a_nul_byte_a_trailing_slash_and_a_missing_file() {
        let fs = Fs::new();
        assert!(resolve_read(&fs.root, "a.png").is_ok());
        for f in [
            "a.png\0",
            "a\0.png",
            "a.png\0/../../x",
            "a.png/",
            "missing.png",
        ] {
            assert!(resolve_read(&fs.root, f).is_err(), "{f:?} must be refused");
        }
    }

    // --- resolve_write --------------------------------------------------------------

    #[test]
    fn write_resolves_a_new_file_in_the_root_and_in_an_existing_subdirectory() {
        let fs = Fs::new();
        for f in ["new.png", "sub/new.bin"] {
            let got = resolve_write(&fs.root, f, false).unwrap_or_else(|e| panic!("{f}: {e}"));
            assert!(!got.exists(), "resolving must not create {f}");
            assert!(inside_root(&fs, &got), "{f}: {got:?}");
            assert!(got.ends_with(f), "{f}: {got:?}");
        }
    }

    #[test]
    fn write_refuses_every_escape_shape_that_read_refuses() {
        let fs = Fs::new();
        assert!(resolve_write(&fs.root, "new.png", false).is_ok());
        let abs_inside = fs.root.join("new.png");
        let abs_out = fs.outside.join("new.png");
        for f in [
            "../outside/new.png",
            "a/../../x",
            "sub/../../outside/new.png",
            "..",
            abs_inside.to_str().unwrap(),
            abs_out.to_str().unwrap(),
            "/tmp/x",
            "new.png\0",
            "new.png/",
            "",
            ".",
            "./",
        ] {
            assert!(
                resolve_write(&fs.root, f, true).is_err(),
                "{f:?} must be refused even with overwrite"
            );
        }
    }

    #[test]
    fn write_refuses_a_symlinked_directory_in_the_middle_of_the_path() {
        let fs = Fs::new();
        assert!(resolve_write(&fs.root, "new.png", false).is_ok());
        symlink(&fs.outside, fs.root.join("portal")).unwrap();
        assert!(resolve_write(&fs.root, "portal/new.png", false).is_err());
        assert!(resolve_write(&fs.root, "portal/new.png", true).is_err());
        assert!(!fs.outside.join("new.png").exists());
    }

    #[test]
    fn write_never_creates_a_parent_directory() {
        let fs = Fs::new();
        assert!(resolve_write(&fs.root, "new.png", false).is_ok());
        assert!(resolve_write(&fs.root, "nope/new.png", false).is_err());
        assert!(resolve_write(&fs.root, "nope/deeper/new.png", true).is_err());
        assert!(!fs.root.join("nope").exists());
    }

    #[test]
    fn write_refuses_an_existing_file_without_overwrite_and_allows_it_with() {
        let fs = Fs::new();
        let err = resolve_write(&fs.root, "a.png", false).unwrap_err();
        assert!(
            err.contains("overwrite"),
            "the refusal must name the option: {err}"
        );
        let got = resolve_write(&fs.root, "a.png", true).unwrap();
        assert!(inside_root(&fs, &got));
        assert_eq!(std::fs::read(fs.root.join("a.png")).unwrap(), b"inside");
    }

    #[test]
    fn write_refuses_to_go_through_a_symlink_already_at_the_target() {
        let fs = Fs::new();
        assert!(resolve_write(&fs.root, "new.png", false).is_ok());
        // dangling or live, outside or inside: a write never follows a link
        symlink(fs.outside.join("secret.txt"), fs.root.join("to-secret")).unwrap();
        symlink(fs.outside.join("not-yet.txt"), fs.root.join("to-dangling")).unwrap();
        symlink(fs.root.join("a.png"), fs.root.join("to-inside")).unwrap();
        for f in ["to-secret", "to-dangling", "to-inside"] {
            for overwrite in [false, true] {
                assert!(
                    resolve_write(&fs.root, f, overwrite).is_err(),
                    "{f} (overwrite={overwrite}) must be refused"
                );
            }
        }
        assert_eq!(
            std::fs::read(fs.outside.join("secret.txt")).unwrap(),
            b"secret"
        );
        assert!(!fs.outside.join("not-yet.txt").exists());
    }

    #[test]
    fn write_refuses_an_existing_directory_as_the_target() {
        let fs = Fs::new();
        assert!(resolve_write(&fs.root, "new.png", false).is_ok());
        assert!(resolve_write(&fs.root, "sub", true).is_err());
    }
}
