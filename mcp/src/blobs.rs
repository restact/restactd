//! `put_blob` / `get_blob` (M9 task 4, DESIGN.md D26): file-root confinement for the bytes
//! a blob tool reads or writes on the local disk.
//!
//! TEST-FIRST STUB. Only the declarations and the two spec constants exist so the failing
//! tests below compile; every resolver body is `todo!()` until the implementer replaces
//! it. The contract the tests pin is on each function's doc comment.

use std::path::{Path, PathBuf};

/// `VERBSMITH_MAX_BLOB_BYTES`'s default: the largest file `put_blob` sends (25 MiB).
#[allow(dead_code)]
pub(crate) const DEFAULT_MAX_BLOB_BYTES: usize = 25 * 1024 * 1024;

/// The most `get_blob { inline: true }` returns as base64 (64 KiB); larger is refused.
#[allow(dead_code)]
pub(crate) const INLINE_MAX_BYTES: usize = 64 * 1024;

/// Resolve `file` (a path RELATIVE to `root`) for READING by `put_blob`.
///
/// `Ok(path)` only when, after canonicalisation, the target is a regular file whose real
/// path is inside the canonical `root`. Refused (`Err(reason)`): an absolute `file`
/// (even one that points inside the root), any `..` that leaves the root (interior
/// `a/../../x` included), a NUL byte, a trailing slash, the root itself (`""`, `"."`),
/// a symlink anywhere in the path (final component or a directory in the middle) that
/// resolves outside the root, a missing file, and any non-regular file (a directory).
#[allow(dead_code)]
pub(crate) fn resolve_read(root: &Path, file: &str) -> Result<PathBuf, String> {
    let _ = (root, file);
    todo!("task 4 implementation")
}

/// Resolve `file` (relative to `root`) for WRITING by `get_blob`.
///
/// `Ok(path)` is the path to create or replace: its PARENT must already exist, be a
/// directory and canonicalise inside the canonical `root` (this function never creates a
/// directory). Refused (`Err(reason)`): everything `resolve_read` refuses by shape
/// (absolute, escaping `..`, NUL, trailing slash, the root itself, a symlinked directory
/// component that leaves the root), a missing parent, an existing directory at the
/// target, ANY symlink already at the target (even with `overwrite`, and even one that
/// points inside the root: a write must never go through a link), and an existing
/// regular file unless `overwrite`.
#[allow(dead_code)]
pub(crate) fn resolve_write(root: &Path, file: &str, overwrite: bool) -> Result<PathBuf, String> {
    let _ = (root, file, overwrite);
    todo!("task 4 implementation")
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
                "verbsmith-blobs-{}-{}",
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
