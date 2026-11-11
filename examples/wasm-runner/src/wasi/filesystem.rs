//! `wasi:filesystem`: no preopened directory, so no descriptor can exist. The two interfaces are
//! defined by member name (the set is pinned to the vendored WIT by a test) because every method
//! traps and no state is held.
use wasmtime::component::{Linker, ResourceType, Val};

use super::VERSION;

struct Descriptor;
struct DirectoryEntryStream;

/// Every function of `wasi:filesystem/types`' `descriptor` resource.
pub const DESCRIPTOR_METHODS: &[&str] = &[
    "read-via-stream", "write-via-stream", "append-via-stream", "advise", "sync-data", "get-flags", "get-type",
    "set-size", "set-times", "read", "write", "read-directory", "sync", "create-directory-at", "stat", "stat-at",
    "set-times-at", "link-at", "open-at", "readlink-at", "remove-directory-at", "rename-at", "symlink-at",
    "unlink-file-at", "is-same-object", "metadata-hash", "metadata-hash-at",
];

pub fn add_to_linker<T: 'static>(linker: &mut Linker<T>) -> wasmtime::Result<()> {
    let mut types = linker.instance(&format!("wasi:filesystem/types@{VERSION}"))?;
    types.resource("descriptor", ResourceType::host::<Descriptor>(), |_, _| Ok(()))?;
    types.resource("directory-entry-stream", ResourceType::host::<DirectoryEntryStream>(), |_, _| Ok(()))?;
    for m in DESCRIPTOR_METHODS {
        let full = format!("[method]descriptor.{m}");
        types.func_new(&full.clone(), move |_, _, _, _| Err(wasmtime::Error::msg(format!("{full}: there is no filesystem"))))?;
    }
    types.func_new("[method]directory-entry-stream.read-directory-entry", |_, _, _, _| {
        Err(wasmtime::Error::msg("there is no filesystem"))
    })?;
    // An error value has no filesystem origin here, so it never maps to an error code.
    types.func_new("filesystem-error-code", |_, _, _, results| {
        results[0] = Val::Option(None);
        Ok(())
    })?;
    linker.instance(&format!("wasi:filesystem/preopens@{VERSION}"))?.func_new("get-directories", |_, _, _, results| {
        results[0] = Val::List(Vec::new());
        Ok(())
    })?;
    Ok(())
}
