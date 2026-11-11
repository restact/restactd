//! The inner verb's WASI: restactd's inert context (`clocks::verb_wasi_ctx`, ADR-0154) reimplemented
//! by hand, because `wasmtime-wasi` needs tokio's multi-thread runtime and sockets, which wasm32 lacks.
//!
//! Nothing here holds authority: no environment, no input, no files, discarded output. Clocks and
//! randomness come from the runner's own imports; a clock wait is the host's wait, so the host's
//! deadline applies to it. The bindings come from the vendored WIT in `wit-wasi/`, which a test pins
//! to the `wasmtime-wasi 50.0.1` sources, so an interface restactd links and this does not cannot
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

/// A pollable: always ready, or a wait in the host's own clock.
pub enum Pollable {
    Ready,
    Clock(outer::Pollable),
}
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

pub(crate) fn refused<T>(what: impl std::fmt::Display) -> wasmtime::Result<T> {
    Err(wasmtime::Error::msg(what.to_string()))
}

/// Link every interface restactd links, answered inertly, and hold the three list-taking calls to
/// their caps before their argument is lifted.
pub fn add_to_linker<T: 'static>(linker: &mut Linker<T>, get: fn(&mut T) -> &mut InertWasi) -> wasmtime::Result<()> {
    bindings::Inner::add_to_linker::<T, HasSelf<InertWasi>>(linker, get)?;
    io::shadow_list_calls(linker, get)?;
    filesystem::add_to_linker(linker)
}

#[cfg(test)]
mod tests {
    use sha2::{Digest, Sha256};

    use super::filesystem::DESCRIPTOR_METHODS;

    /// The vendored WIT is `wasmtime-wasi 50.0.1`'s `src/p2/wit/deps`, byte for byte.
    const PINNED: &[(&str, &str, &str)] = &[
        ("cli", include_str!("../../wit-wasi/deps/cli.wit"), "fb6ac5d23fcaf3d231142a3c2f9bb1e9bc1fe5af6f1f329f6b1a5555ce0d3873"),
        ("clocks", include_str!("../../wit-wasi/deps/clocks.wit"), "6ed8aa65bb8cbe224a0b2cbac9fc1b3bd25bdb17eda5ae0d23c983ed31c447cc"),
        ("filesystem", include_str!("../../wit-wasi/deps/filesystem.wit"), "e675f261017bf9b4fa7df5b9701023fe0249ede71021ac1bf978748e62edcda8"),
        ("io", include_str!("../../wit-wasi/deps/io.wit"), "96e206d00076fa0480df32c5bcf255a3fa4862805ac2f6b8537a781cce54f433"),
        ("random", include_str!("../../wit-wasi/deps/random.wit"), "48578c40213d5cab6650980905fa146a0be8c39c4433ee5e7e00637b87dbe08f"),
        ("sockets", include_str!("../../wit-wasi/deps/sockets.wit"), "ad38dbf3b0bbdf34c0f2b608edcbfee04d71b443a63faff1f5e0053c3f84b377"),
    ];

    #[test]
    fn the_vendored_wasi_wit_is_the_pinned_wasmtime_wasi_source() {
        for (name, text, want) in PINNED {
            let got: String = Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
            assert_eq!(&got, want, "wit-wasi/deps/{name}.wit differs from wasmtime-wasi 50.0.1");
        }
    }

    #[test]
    fn the_filesystem_shim_names_every_function_of_the_vendored_interface() {
        let wit = include_str!("../../wit-wasi/deps/filesystem.wit");
        let (head, rest) = wit.split_once("resource descriptor {").expect("descriptor resource");
        let (body, tail) = rest.split_once("resource directory-entry-stream {").expect("directory-entry-stream resource");
        let funcs = |s: &str| -> Vec<String> {
            s.lines().filter_map(|l| l.trim().split_once(": func(")).map(|(n, _)| n.trim().to_string()).collect()
        };
        let mut want: Vec<String> = funcs(body);
        want.sort();
        let mut have: Vec<String> = DESCRIPTOR_METHODS.iter().map(|s| (*s).to_string()).collect();
        have.sort();
        assert_eq!(have, want, "descriptor methods");
        assert_eq!(funcs(tail.split("interface preopens").next().expect("types tail")), ["read-directory-entry", "filesystem-error-code"]);
        assert_eq!(funcs(head), Vec::<String>::new());
        assert_eq!(funcs(tail.split("interface preopens").nth(1).expect("preopens")), ["get-directories"]);
    }
}
