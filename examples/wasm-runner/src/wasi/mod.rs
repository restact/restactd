//! The inner verb's WASI: restactd's inert context (`clocks::verb_wasi_ctx`, ADR-0154) reimplemented
//! by hand, because `wasmtime-wasi` needs tokio's multi-thread runtime and sockets, which wasm32 lacks.
//!
//! Nothing here holds authority: no environment, no input, no files, discarded output. Clocks and
//! randomness come from the runner's own imports; a clock wait is the host's wait, so the host's
//! deadline applies to it. The bindings come from the vendored WIT in `wit-wasi/`, which a test pins
//! to the `wasmtime-wasi 52.0.1` sources, so an interface restactd links and this does not cannot
//! slip in unnoticed.
use wasmtime::component::{HasSelf, Linker, ResourceTable};

mod cli;
mod clocks;
mod filesystem;
mod io;
pub mod outer;
mod random;

/// The version the vendored WIT carries. Wasmtime's linker answers an import of a lower 0.2.y with it.
pub const VERSION: &str = "0.2.12";

/// restactd's `WasiLimits` defaults (`host/src/wasi_limits.rs`).
pub const MAX_RANDOM_BYTES: u64 = 64 * 1024;
pub const MAX_HANDLES: usize = 10_000;
pub const MAX_POLL_LIST: usize = 10_000;
pub const MAX_STREAM_WRITE: usize = 64 * 1024;
pub const MAX_BLOCKING_WRITE: usize = 4096;

/// A pollable, laid out as stock's: each is a child of the entry it waits on, so a stream cannot be
/// dropped under its pollable, a clock subscription costs two table entries, and `poll` answers in
/// parent order. `parent` is that entry's table index.
pub enum Pollable {
    /// A stream's: always ready.
    Ready { parent: u32 },
    /// A wait in the host's clock. A zero duration is not ready on its first look, as in stock, and is
    /// ready ever after without asking the host.
    Clock { parent: u32, wait: outer::Pollable, zero: bool, yielded: bool },
}
/// The hidden entry a clock subscription's pollable is the child of.
pub struct Deadline;
pub struct Descriptor;
pub struct DirectoryEntryStream;
pub struct InputStream;
pub struct OutputStream;
pub struct IoError;
pub struct Terminal;

pub(crate) mod bindings {
    wasmtime::component::bindgen!({
        path: "wit-wasi",
        world: "restact:inert-wasi/inner",
        imports: { default: trappable },
        with: {
            "wasi:io/poll.pollable": super::Pollable,
            "wasi:filesystem/types.descriptor": super::Descriptor,
            "wasi:filesystem/types.directory-entry-stream": super::DirectoryEntryStream,
            "wasi:io/streams.input-stream": super::InputStream,
            "wasi:io/streams.output-stream": super::OutputStream,
            "wasi:io/error.error": super::IoError,
            "wasi:cli/terminal-input.terminal-input": super::Terminal,
            "wasi:cli/terminal-output.terminal-output": super::Terminal,
        },
    });
}

/// The store data the inner WASI's traits are implemented on.
pub struct InertWasi {
    pub(crate) table: ResourceTable,
}

impl InertWasi {
    #[cfg_attr(feature = "compiler", allow(dead_code))]
    pub fn new() -> Self {
        let mut table = ResourceTable::new();
        table.set_max_capacity(MAX_HANDLES);
        Self { table }
    }
}

impl InertWasi {
    pub(crate) fn subscribe_stream<T: 'static>(
        &mut self,
        stream: &wasmtime::component::Resource<T>,
    ) -> wasmtime::Result<wasmtime::component::Resource<Pollable>> {
        Ok(self.table.push_child(Pollable::Ready { parent: stream.rep() }, stream)?)
    }

    pub(crate) fn subscribe_clock(&mut self, ns: u64) -> wasmtime::Result<wasmtime::component::Resource<Pollable>> {
        let wait = outer::subscribe_duration(ns)?;
        let parent = self.table.push(Deadline)?;
        let pollable = Pollable::Clock { parent: parent.rep(), wait, zero: ns == 0, yielded: false };
        Ok(self.table.push_child(pollable, &parent)?)
    }

    /// One look at a pollable: whether it is ready now.
    pub(crate) fn look(&mut self, r: &wasmtime::component::Resource<Pollable>) -> wasmtime::Result<bool> {
        match self.table.get_mut(r)? {
            Pollable::Ready { .. } => Ok(true),
            Pollable::Clock { zero: true, yielded, .. } => Ok(std::mem::replace(yielded, true)),
            Pollable::Clock { wait, .. } => outer::ready(wait),
        }
    }
}

pub(crate) fn refused<T>(what: impl std::fmt::Display) -> wasmtime::Result<T> {
    Err(wasmtime::Error::msg(what.to_string()))
}

/// Link every interface restactd links, answered inertly, and hold the three list-taking calls to
/// their caps before their argument is lifted.
pub fn add_to_linker<T: 'static>(linker: &mut Linker<T>, get: fn(&mut T) -> &mut InertWasi) -> wasmtime::Result<()> {
    bindings::Inner::add_to_linker::<T, HasSelf<InertWasi>>(linker, get)?;
    io::shadow_list_calls(linker, get)
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    /// The vendored WIT is `wasmtime-wasi 52.0.1`'s `src/p2/wit/deps`, byte for byte.
    const PINNED: &[(&str, &str, &str)] = &[
        (
            "cli",
            include_str!("../../wit-wasi/deps/cli.wit"),
            "fb6ac5d23fcaf3d231142a3c2f9bb1e9bc1fe5af6f1f329f6b1a5555ce0d3873",
        ),
        (
            "clocks",
            include_str!("../../wit-wasi/deps/clocks.wit"),
            "6ed8aa65bb8cbe224a0b2cbac9fc1b3bd25bdb17eda5ae0d23c983ed31c447cc",
        ),
        (
            "filesystem",
            include_str!("../../wit-wasi/deps/filesystem.wit"),
            "e675f261017bf9b4fa7df5b9701023fe0249ede71021ac1bf978748e62edcda8",
        ),
        (
            "io",
            include_str!("../../wit-wasi/deps/io.wit"),
            "96e206d00076fa0480df32c5bcf255a3fa4862805ac2f6b8537a781cce54f433",
        ),
        (
            "random",
            include_str!("../../wit-wasi/deps/random.wit"),
            "48578c40213d5cab6650980905fa146a0be8c39c4433ee5e7e00637b87dbe08f",
        ),
        (
            "sockets",
            include_str!("../../wit-wasi/deps/sockets.wit"),
            "ad38dbf3b0bbdf34c0f2b608edcbfee04d71b443a63faff1f5e0053c3f84b377",
        ),
    ];

    #[test]
    fn the_vendored_wasi_wit_is_the_pinned_wasmtime_wasi_source() {
        for (name, text, want) in PINNED {
            let got: String = Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
            assert_eq!(&got, want, "wit-wasi/deps/{name}.wit differs from wasmtime-wasi 52.0.1");
        }
    }
}
