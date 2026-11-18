//! ADR-0119 D4 + D7: sealed compiled-component entries.
//!
//! An entry is `HEADER || TAG || ARTIFACT`, where `ARTIFACT` is a
//! `Component::serialize` output and `TAG` is HMAC-SHA256 under the cache key over
//! the label, the engine fingerprint, the SHA-256 of the component bytes and the
//! artifact. [`open`] checks the whole entry in memory, in constant time, and only
//! then hands those SAME bytes to wasmtime's deserializer. The entry code does no file
//! I/O: the host reads and writes entries. The second reviewed `unsafe` site is the
//! inherited-descriptor step in [`inherited_fds`] (ADR-0119 D7).

#[cfg(unix)]
pub mod inherited_fds;

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use std::fmt;
use wasmtime::component::Component;
use wasmtime::Engine;
use zeroize::{Zeroizing, ZeroizeOnDrop};

/// Magic and format version. Any other leading bytes are refused.
const HEADER: &[u8; 8] = b"RACWCC1\n";
/// The HMAC label (ADR-0119 D4).
const LABEL: &[u8] = b"restact-compile-cache-v1";
/// Bumped when the host's use of the compatibility hash changes.
const FORMAT: &[u8] = b"restact-cwasm-fingerprint-1";
const TAG_LEN: usize = 32;

/// Why a key or an entry was refused. Carries no key or entry bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// A key outside 32 to 4096 bytes.
    KeyLength(usize),
    /// Shorter than a header and a tag, or the wrong magic and version.
    Header,
    /// The tag did not verify.
    Tag,
    /// The tag verified but wasmtime refused the artifact.
    Artifact(String),
    /// Wasmtime could not serialize the component being sealed.
    Serialize(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::KeyLength(n) => write!(f, "key is {n} bytes; it must be 32 to 4096"),
            Error::Header => f.write_str("entry header is missing or wrong"),
            Error::Tag => f.write_str("entry tag does not verify"),
            Error::Artifact(e) => write!(f, "artifact refused after a good tag: {e}"),
            Error::Serialize(e) => write!(f, "component could not be serialized: {e}"),
        }
    }
}

impl std::error::Error for Error {}

/// The HMAC key. `Debug` never prints the bytes. Wiped on drop: the raw bytes are a
/// `Zeroizing` buffer, and the keyed MAC state is built from sha2 cores compiled with sha2's
/// `zeroize` feature (see `Cargo.toml`), which clear their state when dropped.
#[derive(Clone)]
pub struct CacheKey {
    bytes: Zeroizing<Vec<u8>>,
    /// The keyed MAC state, cloned for each seal or open.
    mac: Hmac<Sha256>,
}

impl ZeroizeOnDrop for CacheKey {}

// The `ZeroizeOnDrop` claim above is only true while its parts are. Pin them at compile time so
// a reverted field type or a dropped sha2 `zeroize` feature fails the build, not just a review.
const _: fn() = || {
    fn wiped<T: ZeroizeOnDrop>() {}
    wiped::<Zeroizing<Vec<u8>>>();
    // sha2's hash core is where the keyed ipad/opad HMAC state lives; it implements the marker
    // only with sha2's `zeroize` feature.
    wiped::<sha2::block_api::Sha256VarCore>();
    fn bytes_are_zeroizing(k: &CacheKey) -> &Zeroizing<Vec<u8>> {
        &k.bytes
    }
    let _ = bytes_are_zeroizing;
};

impl CacheKey {
    pub const MIN_LEN: usize = 32;
    pub const MAX_LEN: usize = 4096;

    /// A key of 32 to 4096 bytes, used as-is.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
        if !(Self::MIN_LEN..=Self::MAX_LEN).contains(&bytes.len()) {
            return Err(Error::KeyLength(bytes.len()));
        }
        let mac = <Hmac<Sha256> as KeyInit>::new_from_slice(bytes).map_err(|_| Error::KeyLength(bytes.len()))?;
        Ok(Self { bytes: Zeroizing::new(bytes.to_vec()), mac })
    }

    /// The raw bytes, for handing the key to a worker over its stdin (ADR-0119 D3).
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

impl fmt::Debug for CacheKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CacheKey({} bytes, redacted)", self.bytes.len())
    }
}

/// SHA-256 over wasmtime's `precompile_compatibility_hash` and a format constant.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Fingerprint([u8; 32]);

/// A `Hasher` that feeds every write into a SHA-256 instead of folding to 64 bits.
struct Sha256Hasher(Sha256);

impl std::hash::Hasher for Sha256Hasher {
    fn write(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }
    fn finish(&self) -> u64 {
        0
    }
}

impl Fingerprint {
    pub fn of(engine: &Engine) -> Self {
        use std::hash::Hash;
        let mut h = Sha256Hasher(Sha256::new());
        engine.precompile_compatibility_hash().hash(&mut h);
        // Outside wasmtime's hash, yet it changes the artifact.
        h.0.update(engine.get_memory_guaranteed_dense_image_size().to_le_bytes());
        h.0.update(FORMAT);
        Self(h.0.finalize().into())
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// A fingerprint received as bytes, e.g. a compile child's probe answer. It only names an engine
    /// configuration; it opens nothing.
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The first 8 bytes as 16 lowercase hex characters: the entry directory name.
    pub fn prefix(&self) -> String {
        self.0[..8].iter().map(|b| format!("{b:02x}")).collect()
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({})", self.prefix())
    }
}

fn mac_for(key: &CacheKey, fp: &Fingerprint, digest: &[u8; 32], artifact: &[u8]) -> Hmac<Sha256> {
    let mut mac = key.mac.clone();
    mac.update(LABEL);
    mac.update(&fp.0);
    mac.update(digest);
    mac.update(artifact);
    mac
}

/// Seal `component` for the component bytes that hash to `digest`. The artifact is produced here
/// by `Component::serialize`, so the only bytes that can carry a valid tag are wasmtime's own
/// output; [`open`] never hands the deserializer anything else.
pub fn seal(key: &CacheKey, fp: &Fingerprint, digest: &[u8; 32], component: &Component) -> Result<Vec<u8>, Error> {
    let artifact = component.serialize().map_err(|e| Error::Serialize(e.to_string()))?;
    let artifact = artifact.as_slice();
    let tag = mac_for(key, fp, digest, artifact).finalize().into_bytes();
    let mut out = Vec::with_capacity(HEADER.len() + TAG_LEN + artifact.len());
    out.extend_from_slice(HEADER);
    out.extend_from_slice(&tag);
    out.extend_from_slice(artifact);
    Ok(out)
}

/// Re-tag an entry a compile child sealed under the per-compile key `from` with the tag under `to`,
/// in place. The tag is verified first, so only bytes that already carry a valid per-compile tag
/// (`seal`'s output) can ever carry a `to` tag; nothing is written on a refusal.
pub fn reseal(
    from: &CacheKey,
    to: &CacheKey,
    fp: &Fingerprint,
    digest: &[u8; 32],
    entry: &mut [u8],
) -> Result<(), Error> {
    if entry.len() < HEADER.len() + TAG_LEN || &entry[..HEADER.len()] != HEADER {
        return Err(Error::Header);
    }
    let (head, artifact) = entry.split_at_mut(HEADER.len() + TAG_LEN);
    let tag_at = HEADER.len();
    mac_for(from, fp, digest, artifact).verify_slice(&head[tag_at..]).map_err(|_| Error::Tag)?;
    let new = mac_for(to, fp, digest, artifact).finalize().into_bytes();
    head[tag_at..].copy_from_slice(&new);
    Ok(())
}

/// Check `entry` and, only if the tag verifies, load it. Every refusal is an `Err`; nothing is
/// deserialized unless the tag matched.
pub fn open(
    engine: &Engine,
    key: &CacheKey,
    fp: &Fingerprint,
    digest: &[u8; 32],
    entry: &[u8],
) -> Result<Component, Error> {
    if entry.len() < HEADER.len() + TAG_LEN || &entry[..HEADER.len()] != HEADER {
        return Err(Error::Header);
    }
    let tag = &entry[HEADER.len()..HEADER.len() + TAG_LEN];
    let artifact = &entry[HEADER.len() + TAG_LEN..];
    mac_for(key, fp, digest, artifact).verify_slice(tag).map_err(|_| Error::Tag)?;
    deserialize_verified(engine, artifact)
}

/// One of the workspace's two reviewed `unsafe` sites (ADR-0119 D7): the compiled-component loader.
#[allow(unsafe_code)]
fn deserialize_verified(engine: &Engine, artifact: &[u8]) -> Result<Component, Error> {
    // SAFETY: `Component::deserialize` requires bytes produced by a compatible
    // `Component::serialize`. The only caller is `open`, which reaches this line only after
    // `verify_slice` succeeded: the artifact carries a valid HMAC under the host's key, bound to
    // this engine's fingerprint and to the digest of the component it was compiled from. The
    // only functions here that compute such a tag are `seal`, which takes a `Component` and
    // calls `Component::serialize` itself, and `reseal`, which re-tags only an entry whose tag
    // already verified under the per-compile key `seal` used, so no caller can tag other bytes
    // through this crate. A holder of the raw key can forge a tag by hand and is inside the trust
    // boundary (ADR-0119 Residual risk), and so is the compile child, which holds the per-compile
    // key and runs this binary (ADR-0164). wasmtime's own header check still runs inside `deserialize`.
    unsafe { Component::deserialize(engine, artifact) }.map_err(|e| Error::Artifact(e.to_string()))
}
