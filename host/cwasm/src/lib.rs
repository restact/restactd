//! ADR-0119 D4 + D7: sealed compiled-component entries.
//!
//! An entry is `HEADER || TAG || LEN || CENSUS || ARTIFACT`, where `ARTIFACT` is a
//! `Component::serialize` output, `CENSUS` is the host's cost census of it (`LEN` is its length, two bytes
//! little endian) and `TAG` is HMAC-SHA256 under the cache key over `HEADER`, a versioned label, the engine fingerprint, the
//! SHA-256 of the component bytes, `LEN`, the census and the artifact (ADR-0168). [`open`] checks the whole
//! entry in memory, in constant time, lets the host admit the census, and only then hands those SAME artifact
//! bytes to wasmtime's deserializer. The crate does no file
//! I/O: the host reads and writes entries. The second reviewed `unsafe` site is the
//! inherited-descriptor step in [`inherited_fds`] (ADR-0119 D7).

#[cfg(unix)]
pub mod inherited_fds;

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use std::fmt;
use wasmtime::component::Component;
use wasmtime::Engine;
use zeroize::{ZeroizeOnDrop, Zeroizing};

/// Magic and format version. Any other leading bytes are refused.
const HEADER: &[u8; 8] = b"RACWCC2\n";
/// The HMAC label (ADR-0119 D4).
const LABEL: &[u8] = b"restact-compile-cache-v2";
/// Bumped when the entry format or the host's use of the compatibility hash changes. It feeds the fingerprint, so a
/// new value gives entries a new directory and two host versions on one cache root never reject each other's.
const FORMAT: &[u8] = b"restact-cwasm-fingerprint-2";
const TAG_LEN: usize = 32;
/// The census field's length prefix.
const LEN_LEN: usize = 2;
/// The census field is never longer than this; the host's entry-size checks add it to the artifact cap.
const MAX_CENSUS_LEN: usize = 1024;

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
    /// The host's census closure refused: no entry is produced on a seal, nothing is deserialized on an open.
    Refused(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::KeyLength(n) => write!(f, "key is {n} bytes; it must be 32 to 4096"),
            Error::Header => f.write_str("entry header is missing or wrong"),
            Error::Tag => f.write_str("entry tag does not verify"),
            Error::Artifact(e) => write!(f, "artifact refused after a good tag: {e}"),
            Error::Serialize(e) => write!(f, "component could not be serialized: {e}"),
            Error::Refused(e) => write!(f, "refused: {e}"),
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

fn mac_for(
    key: &CacheKey,
    fp: &Fingerprint,
    digest: &[u8; 32],
    len: [u8; LEN_LEN],
    census: &[u8],
    artifact: &[u8],
) -> Hmac<Sha256> {
    let mut mac = key.mac.clone();
    mac.update(HEADER);
    mac.update(LABEL);
    mac.update(&fp.0);
    mac.update(digest);
    mac.update(&len);
    mac.update(census);
    mac.update(artifact);
    mac
}

/// The three parts of an entry's body after the header and tag.
struct Body<'a> {
    len: [u8; LEN_LEN],
    census: &'a [u8],
    artifact: &'a [u8],
}

fn split(entry: &[u8]) -> Result<(&[u8], Body<'_>), Error> {
    let fixed = HEADER.len() + TAG_LEN + LEN_LEN;
    if entry.len() < fixed || &entry[..HEADER.len()] != HEADER {
        return Err(Error::Header);
    }
    let tag = &entry[HEADER.len()..HEADER.len() + TAG_LEN];
    let len = [entry[HEADER.len() + TAG_LEN], entry[HEADER.len() + TAG_LEN + 1]];
    let census_len = u16::from_le_bytes(len) as usize;
    // open enforces the bound itself; a longer field cannot belong to an entry this crate sealed.
    if census_len > MAX_CENSUS_LEN {
        return Err(Error::Tag);
    }
    let end = fixed + census_len;
    // A length running past the entry cannot carry a valid tag; report it as one.
    let (census, artifact) = entry[fixed..].split_at_checked(end - fixed).ok_or(Error::Tag)?;
    Ok((tag, Body { len, census, artifact }))
}

/// The census length `entry` declares, for a diagnostic line; `None` when it does not parse as an entry's frame.
pub fn census_len(entry: &[u8]) -> Option<usize> {
    split(entry).ok().map(|(_, body)| body.census.len())
}

/// Seal `component` for the component bytes that hash to `digest`. The artifact is produced here
/// by `Component::serialize`, so the only bytes that can carry a valid tag are wasmtime's own
/// output; [`open`] never hands the deserializer anything else. `census` receives that artifact and
/// returns the host's census of it, sealed beside it; its refusal (`Error::Refused`) produces no entry.
pub fn seal<E: fmt::Display>(
    key: &CacheKey,
    fp: &Fingerprint,
    digest: &[u8; 32],
    component: &Component,
    census: impl FnOnce(&[u8]) -> Result<Vec<u8>, E>,
) -> Result<Vec<u8>, Error> {
    let artifact = component.serialize().map_err(|e| Error::Serialize(e.to_string()))?;
    let artifact = artifact.as_slice();
    let census = census(artifact).map_err(|e| Error::Refused(e.to_string()))?;
    if census.len() > MAX_CENSUS_LEN {
        return Err(Error::Refused(format!("census of {} bytes is over {MAX_CENSUS_LEN}", census.len())));
    }
    let len = (census.len() as u16).to_le_bytes();
    let tag = mac_for(key, fp, digest, len, &census, artifact).finalize().into_bytes();
    let mut out = Vec::with_capacity(HEADER.len() + TAG_LEN + LEN_LEN + census.len() + artifact.len());
    out.extend_from_slice(HEADER);
    out.extend_from_slice(&tag);
    out.extend_from_slice(&len);
    out.extend_from_slice(&census);
    out.extend_from_slice(artifact);
    Ok(out)
}

/// Re-tag an entry sealed under `from` with the tag under `to`, in place. Two callers use it: the server,
/// moving a compile child's per-compile key to the cache key, and moving the cache key to a worker's
/// per-boot key. The tag is verified first, so only bytes that already carry a valid `from` tag
/// (`seal`'s output, or an entry the server already trusts) can ever carry a `to` tag; nothing is
/// written on a refusal, and nothing is deserialized.
pub fn reseal(
    from: &CacheKey,
    to: &CacheKey,
    fp: &Fingerprint,
    digest: &[u8; 32],
    entry: &mut [u8],
) -> Result<(), Error> {
    let (tag, body) = split(entry)?;
    mac_for(from, fp, digest, body.len, body.census, body.artifact).verify_slice(tag).map_err(|_| Error::Tag)?;
    let new = mac_for(to, fp, digest, body.len, body.census, body.artifact).finalize().into_bytes();
    entry[HEADER.len()..HEADER.len() + TAG_LEN].copy_from_slice(&new);
    Ok(())
}

/// Check `entry` and, only if the tag verifies, let `admit` see the census and the artifact's length,
/// then load the artifact. Every refusal is an `Err`; nothing is deserialized unless the tag matched
/// and `admit` accepted. Returns the component with its verified census.
pub fn open<E: fmt::Display>(
    engine: &Engine,
    key: &CacheKey,
    fp: &Fingerprint,
    digest: &[u8; 32],
    entry: &[u8],
    admit: impl FnOnce(&[u8], usize) -> Result<(), E>,
) -> Result<(Component, Vec<u8>), Error> {
    let (tag, body) = split(entry)?;
    mac_for(key, fp, digest, body.len, body.census, body.artifact).verify_slice(tag).map_err(|_| Error::Tag)?;
    admit(body.census, body.artifact.len()).map_err(|e| Error::Refused(e.to_string()))?;
    let component = deserialize_verified(engine, body.artifact)?;
    Ok((component, body.census.to_vec()))
}

/// One of the workspace's two reviewed `unsafe` sites (ADR-0119 D7): the compiled-component loader.
#[allow(unsafe_code)]
fn deserialize_verified(engine: &Engine, artifact: &[u8]) -> Result<Component, Error> {
    // SAFETY: `Component::deserialize` requires bytes produced by a compatible
    // `Component::serialize`. The only caller is `open`, which reaches this line only after
    // `verify_slice` succeeded: the artifact carries a valid HMAC under the host's key, bound to
    // this engine's fingerprint and to the digest of the component it was compiled from, with the
    // format header and a versioned label under the same tag, so an entry tagged in another format
    // cannot verify as this one by a rewritten header. The only functions here that compute such a
    // tag are `seal`, which takes a `Component` and calls `Component::serialize` itself, and `reseal`, which re-tags only an entry whose tag
    // already verified under the key it moves from (the per-compile key `seal` used, or the cache key), so no
    // caller can tag other bytes through this crate. A holder of the raw key can forge a tag by hand and is
    // inside the trust boundary (ADR-0119 Residual risk), and so is the compile child, which holds the
    // per-compile key and runs this binary (ADR-0164). A worker holds only the per-boot key the server
    // re-tags its entries under, never the cache key, so a confined worker can forge an entry only for itself (ADR-0180). wasmtime's own header check still runs inside `deserialize`.
    unsafe { Component::deserialize(engine, artifact) }.map_err(|e| Error::Artifact(e.to_string()))
}
