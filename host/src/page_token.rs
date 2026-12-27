//! Sealed continuation tokens (ADR-0071 A1 to A8, restact#291 and #380).
//!
//! The listing's `nextPageToken` and `object.query`'s cursor are an AEAD seal of the scan
//! position, so a token discloses nothing about the row it resumes after and a client cannot
//! forge one. ChaCha20-Poly1305 (RFC 8439) from `ring`; the same host key also yields `k_tag`,
//! the HMAC key behind object ETags (ADR-0148). The 32-byte key lives in the store
//! (`Store::page_token_key`), created only by the server at boot (`server_key`) and only loaded
//! by an isolation worker (`worker_key`).
//!
//! Token = base64url-no-pad of `version || nonce(12) || ciphertext || tag(16)`. A page that ends after a row
//! it returned is `0x02`, plaintext `rank(1) || u32be(len(order_value)) || order_value || u32be(len(path)) ||
//! path`, zero-padded to a multiple of 64. Under path order the order value IS the path, so that field is left
//! empty. A page that ends at a cap names a row the caller may not read, so it is `0x03`, padded to one length
//! per ordering: `rank(1) || cut(1) || u32be(len(key)) || key || sha256(value)(cut only) || u32be(len(path)) ||
//! path`, where `key` is the sort value cut as [`PageKey`] holds it.
//! The AAD binds the plane, the prefix, the effective ordering (and whether it places rows per caller), the
//! predicate and the subject.
//! A token a caller cannot present for exactly that binding is `PageTokenError::Refused`.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};

use crate::store::{Cursor, PageKey, Store, ORDER_KEY_PREFIX_BYTES};

/// Version 0x01 carried a string order value; 0x02 adds the D4 type rank before it (ADR-0136).
const VERSION: u8 = 0x02;
const VERSION_V1: u8 = 0x01;
const VERSION_CAPPED: u8 = 0x03;
const NONCE_LEN: usize = 12;
/// The plaintext length of a token at a page's cap, in path order and in property order.
pub(crate) const CAPPED_TOKEN_PATH: usize = 1088;
pub(crate) const CAPPED_TOKEN_ORDERED: usize = 2112;
const TAG_LEN: usize = 16;
const BUCKET: usize = 64;

/// Which consumer a token belongs to; a token is valid on one plane only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TokenPlane {
    /// `GET /act`, the MCP facet, `Executor::query_objects`.
    Listing,
    /// `object.query`, `NativeCtx::query`.
    Query,
    /// `GET /secrets`.
    Secrets,
}

/// Where a token resumes.
#[derive(Debug)]
pub(crate) enum Position {
    /// Past a row the caller was given.
    After(Cursor),
    /// Past the last row a page examined, as its key was held.
    Capped(PageKey),
}

impl TokenPlane {
    fn byte(self) -> u8 {
        match self {
            TokenPlane::Listing => 0x01,
            TokenPlane::Query => 0x02,
            TokenPlane::Secrets => 0x03,
        }
    }
}

/// What a token is bound to besides its plane (ADR-0071 A3). Page size and read mask are not.
#[derive(Clone, Copy, Debug)]
pub(crate) struct QueryIdentity<'a> {
    pub prefix: &'a str,
    /// The EFFECTIVE ordering (after the restact#261 fallback to path order).
    pub order_by: Option<&'a str>,
    pub descending: bool,
    pub predicate: Option<(&'a str, &'a str)>,
    /// `Principal.subject`; anonymous is `None`.
    pub subject: Option<&'a str>,
    /// Set when the ordering places each row by what this caller may read on it (a row-dependent column):
    /// the token's position is an effective key, so no static-order token fits it, and it is bound to
    /// [`caller_digest`], since two credentials of one subject can read different rows.
    pub placed: Option<[u8; 32]>,
}

/// Why a token operation failed. The message is fixed per variant (`PrefixRefused` carries the listing's
/// fixed rule text) and says nothing about which check failed or what the caller sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PageTokenError {
    /// The token is not one this server issued for this query and caller.
    Refused,
    /// The random source failed while sealing.
    SealFailed,
    /// The store could not be read while paging. Not a token fault: it rides this error because
    /// every query entry point already returns it, and a page with no rows and no token cannot
    /// be told apart from an empty one.
    StoreUnavailable,
    /// The query would examine more objects than one call may: an ordering that needs every row before
    /// it can place the first. The bound counts rows before the predicate, so only a narrower prefix, or path
    /// order, avoids it.
    ScanBound,
    /// The invocation's wall-clock limit passed while the query ran. Only a verb-tier call carries a
    /// deadline; the host maps this to `timeout`.
    DeadlinePassed,
    /// A query prefix outside the listing grammar (see `object_list::prefix_refusal`). Carries the
    /// rule text, never the (attacker-chosen) prefix; the host maps it to `invalid-input`.
    PrefixRefused(&'static str),
    /// A reset's clear or wipe overlaps the query, or the deployment list is unreadable. Carries the fixed detail; the host
    /// answers `503 unavailable` with `Retry-After`.
    Unready(&'static str),
}

impl From<crate::registry::Unready> for PageTokenError {
    fn from(why: crate::registry::Unready) -> Self {
        Self::Unready(match why {
            crate::registry::Unready::Rebuilding => crate::wasm_exec::RESET_DETAIL,
            crate::registry::Unready::ListUnread => crate::wasm_exec::LIST_FAULT_DETAIL,
        })
    }
}

impl std::fmt::Display for PageTokenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PageTokenError::Refused => {
                f.write_str("page token is not one this server issued for this query and caller")
            }
            PageTokenError::SealFailed => f.write_str("page token could not be sealed"),
            PageTokenError::StoreUnavailable => f.write_str("the object store could not be read"),
            PageTokenError::ScanBound => {
                f.write_str("the query examines more objects than one call may; narrow the prefix, or order by path")
            }
            PageTokenError::DeadlinePassed => f.write_str("the invocation's wall-clock limit passed during the query"),
            PageTokenError::PrefixRefused(why) => f.write_str(why),
            PageTokenError::Unready(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for PageTokenError {}

/// The loaded AEAD key and the derived object-tag MAC key `k_tag` (ADR-0148). Never printed.
pub(crate) struct PageTokenKey {
    /// `None` only if `ring` rejected a 32-byte key, which it does not; then every call fails closed.
    key: Option<LessSafeKey>,
    /// ADR-0148 D2: `HMAC-SHA256(k_host, "restact object-etag v1")`, the object-tag MAC key.
    k_tag: ring::hmac::Key,
}

impl std::fmt::Debug for PageTokenKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PageTokenKey(..)")
    }
}

fn lp(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_be_bytes());
    out.extend_from_slice(b);
}

fn aad(version: u8, plane: TokenPlane, id: &QueryIdentity<'_>) -> Vec<u8> {
    let mut a = Vec::with_capacity(64 + id.prefix.len());
    a.extend_from_slice(b"restact-page-token");
    a.push(version);
    a.push(plane.byte());
    lp(&mut a, id.prefix.as_bytes());
    match id.order_by {
        None => a.push(0x00),
        Some(o) => {
            a.push(0x01);
            lp(&mut a, o.as_bytes());
        }
    }
    a.push(u8::from(id.descending));
    match id.predicate {
        None => a.push(0x00),
        Some((k, v)) => {
            a.push(0x01);
            lp(&mut a, k.as_bytes());
            lp(&mut a, v.as_bytes());
        }
    }
    match id.subject {
        None => a.push(0x00),
        Some(s) => {
            a.push(0x01);
            lp(&mut a, s.as_bytes());
        }
    }
    if let Some(d) = &id.placed {
        a.push(0x01);
        a.extend_from_slice(d);
    }
    a
}

/// A digest of what a read ACL can match on besides the subject: roles, scopes, groups and claims. A `claim:`
/// matcher may name any claim, so all are bound except the registered ones that change on every refresh of
/// the same credential (`exp`, `iat`, `nbf`, `jti`, `auth_time`, `nonce`), which would end a cursor at the
/// first token renewal.
pub(crate) fn caller_digest(p: &crate::auth::Principal) -> [u8; 32] {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut put = |tag: u8, s: &str| {
        ctx.update(&[tag]);
        ctx.update(&(s.len() as u32).to_be_bytes());
        ctx.update(s.as_bytes());
    };
    for (tag, list) in [(1u8, &p.roles), (2, &p.scopes), (3, &p.groups)] {
        let mut v: Vec<&String> = list.iter().collect();
        v.sort_unstable();
        for s in v {
            put(tag, s);
        }
        put(0xff, "");
    }
    for (k, v) in &p.claims {
        if matches!(k.as_str(), "exp" | "iat" | "nbf" | "jti" | "auth_time" | "nonce") {
            continue;
        }
        put(4, k);
        put(5, v);
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(ctx.finish().as_ref());
    out
}

fn padded_len(n: usize) -> usize {
    n.div_ceil(BUCKET).max(1) * BUCKET
}

/// One length for every row a cap can stop at; a path longer than any write admits still pads.
fn capped_len(ordered: bool, content: usize) -> usize {
    let fixed = if ordered { CAPPED_TOKEN_ORDERED } else { CAPPED_TOKEN_PATH };
    fixed.max(padded_len(content))
}

fn capped_plain(ordered: bool, key: &PageKey) -> Vec<u8> {
    let mut plain = vec![key.rank, u8::from(key.digest.is_some())];
    lp(&mut plain, key.value.as_bytes());
    if let Some(digest) = &key.digest {
        plain.extend_from_slice(digest);
    }
    lp(&mut plain, key.path.as_bytes());
    plain.resize(capped_len(ordered, plain.len()), 0);
    plain
}

impl PageTokenKey {
    pub(crate) fn from_bytes(bytes: &[u8; 32]) -> Self {
        let host = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, bytes);
        let k_tag =
            ring::hmac::Key::new(ring::hmac::HMAC_SHA256, ring::hmac::sign(&host, b"restact object-etag v1").as_ref());
        Self { key: UnboundKey::new(&CHACHA20_POLY1305, bytes).ok().map(LessSafeKey::new), k_tag }
    }

    /// ADR-0148 D2: the quoted object tag, `HMAC-SHA256(k_tag, be32(len(path)) || path || canonical)`
    /// in lowercase hex, where `canonical` is the RFC 8785 form of the tag basis.
    pub(crate) fn object_tag(&self, path: &str, canonical: &[u8]) -> String {
        let mut ctx = ring::hmac::Context::with_key(&self.k_tag);
        ctx.update(&(path.len() as u32).to_be_bytes());
        ctx.update(path.as_bytes());
        ctx.update(canonical);
        let mut out = String::with_capacity(66);
        out.push('"');
        for b in ctx.sign().as_ref() {
            out.push_str(&format!("{b:02x}"));
        }
        out.push('"');
        out
    }

    /// Seal `pos` for `plane` and `id`. Under path order the order value is not carried.
    pub(crate) fn seal(
        &self,
        plane: TokenPlane,
        id: &QueryIdentity<'_>,
        pos: &Cursor,
    ) -> Result<String, PageTokenError> {
        let ov: &[u8] = if id.order_by.is_some() { pos.order_value.as_bytes() } else { b"" };
        let mut plain = Vec::with_capacity(padded_len(9 + ov.len() + pos.path.len()) + TAG_LEN);
        plain.push(if id.order_by.is_some() { pos.rank } else { 1 });
        lp(&mut plain, ov);
        lp(&mut plain, pos.path.as_bytes());
        plain.resize(padded_len(plain.len()), 0);
        self.encrypt(VERSION, plane, id, plain)
    }

    /// Seal the key of the row a cap stopped at.
    pub(crate) fn seal_capped(
        &self,
        plane: TokenPlane,
        id: &QueryIdentity<'_>,
        row: &PageKey,
    ) -> Result<String, PageTokenError> {
        self.encrypt(VERSION_CAPPED, plane, id, capped_plain(id.order_by.is_some(), row))
    }

    fn encrypt(
        &self,
        version: u8,
        plane: TokenPlane,
        id: &QueryIdentity<'_>,
        mut plain: Vec<u8>,
    ) -> Result<String, PageTokenError> {
        let key = self.key.as_ref().ok_or(PageTokenError::SealFailed)?;
        let mut nonce = [0u8; NONCE_LEN];
        getrandom::fill(&mut nonce).map_err(|_| PageTokenError::SealFailed)?;
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(aad(version, plane, id)),
            &mut plain,
        )
        .map_err(|_| PageTokenError::SealFailed)?;
        let mut raw = Vec::with_capacity(1 + NONCE_LEN + plain.len());
        raw.push(version);
        raw.extend_from_slice(&nonce);
        raw.extend_from_slice(&plain);
        Ok(URL_SAFE_NO_PAD.encode(raw))
    }

    /// Open a token of a query that ends pages only after returned rows; any failure is `Refused`.
    pub(crate) fn open(
        &self,
        plane: TokenPlane,
        id: &QueryIdentity<'_>,
        token: &str,
    ) -> Result<Cursor, PageTokenError> {
        match self.open_position(plane, id, token)? {
            Position::After(cursor) => Ok(cursor),
            Position::Capped(_) => Err(PageTokenError::Refused),
        }
    }

    /// Open a token presented for `plane` and `id`; any failure is `Refused`.
    pub(crate) fn open_position(
        &self,
        plane: TokenPlane,
        id: &QueryIdentity<'_>,
        token: &str,
    ) -> Result<Position, PageTokenError> {
        let key = self.key.as_ref().ok_or(PageTokenError::Refused)?;
        let raw = URL_SAFE_NO_PAD.decode(token).map_err(|_| PageTokenError::Refused)?;
        if raw.len() < 1 + NONCE_LEN + TAG_LEN || !matches!(raw[0], VERSION | VERSION_V1 | VERSION_CAPPED) {
            return Err(PageTokenError::Refused);
        }
        let mut nonce = [0u8; NONCE_LEN];
        nonce.copy_from_slice(&raw[1..1 + NONCE_LEN]);
        let mut buf = raw[1 + NONCE_LEN..].to_vec();
        let version = raw[0];
        let plain = key
            .open_in_place(Nonce::assume_unique_for_key(nonce), Aad::from(aad(version, plane, id)), &mut buf)
            .map_err(|_| PageTokenError::Refused)?;
        let ordered = id.order_by.is_some();
        let position = match version {
            VERSION_CAPPED => parse_capped(plain, ordered).map(Position::Capped),
            _ => parse(plain, ordered, version == VERSION).map(Position::After),
        };
        position.ok_or(PageTokenError::Refused)
    }

    /// A token of any version over a plaintext a test built.
    #[cfg(test)]
    pub(crate) fn seal_plain(&self, version: u8, plane: TokenPlane, id: &QueryIdentity<'_>, plain: Vec<u8>) -> String {
        self.encrypt(version, plane, id, plain).unwrap_or_default()
    }
}

/// [`parse`] for `0x03`: a flag of 0 or 1, the key no longer than a held one, the padding exact and all zero.
fn parse_capped(p: &[u8], ordered: bool) -> Option<PageKey> {
    let (&rank, &cut) = (p.first()?, p.get(1)?);
    if !(1..=5).contains(&rank) || cut > 1 {
        return None;
    }
    let take = |at: usize| -> Option<(&[u8], usize)> {
        let n = u32::from_be_bytes(p.get(at..at + 4)?.try_into().ok()?) as usize;
        let end = (at + 4).checked_add(n)?;
        Some((p.get(at + 4..end)?, end))
    };
    let (value, mut at) = take(2)?;
    let digest = if cut == 1 {
        let digest: [u8; 32] = p.get(at..at + 32)?.try_into().ok()?;
        at += 32;
        Some(digest)
    } else {
        None
    };
    let (path, end) = take(at)?;
    let path_order_shape = rank == 1 && value.is_empty() && digest.is_none();
    if value.len() > ORDER_KEY_PREFIX_BYTES
        || (!ordered && !path_order_shape)
        || p.len() != capped_len(ordered, end)
        || p[end..].iter().any(|b| *b != 0)
    {
        return None;
    }
    let value = std::str::from_utf8(value).ok()?.to_string();
    let path = std::str::from_utf8(path).ok()?.to_string();
    Some(PageKey { path, rank, value, digest })
}

/// Strictly parse an authenticated plaintext: lengths in range, padding exact and all zero.
fn parse(p: &[u8], has_order: bool, ranked: bool) -> Option<Cursor> {
    let (rank, p) = if ranked {
        let r = *p.first()?;
        if !(1..=5).contains(&r) {
            return None;
        }
        (r, &p[1..])
    } else {
        (1, p)
    };
    let base = usize::from(ranked);
    let take = |at: usize| -> Option<(&[u8], usize)> {
        let n = u32::from_be_bytes(p.get(at..at + 4)?.try_into().ok()?) as usize;
        let end = (at + 4).checked_add(n)?;
        Some((p.get(at + 4..end)?, end))
    };
    let (ov, at) = take(0)?;
    let (path, end) = take(at)?;
    if p.len() + base != padded_len(end + base) || p[end..].iter().any(|b| *b != 0) {
        return None;
    }
    let path = std::str::from_utf8(path).ok()?.to_string();
    if has_order {
        Some(Cursor::with_rank(std::str::from_utf8(ov).ok()?, path, rank))
    } else if ov.is_empty() {
        Some(Cursor::new(path.clone(), path))
    } else {
        None
    }
}

/// The server's key: draw 32 random bytes and insert-if-absent into the store, returning the
/// stored one. Called once at boot (ADR-0071 A4), never on a request path.
pub(crate) fn server_key(store: &dyn Store) -> anyhow::Result<PageTokenKey> {
    let mut fresh = zeroize::Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut fresh[..]).map_err(|e| anyhow::anyhow!("page-token key: random source: {e}"))?;
    let k = store.page_token_key(&fresh).map_err(|e| anyhow::anyhow!("page-token key: {e}"))?;
    Ok(PageTokenKey::from_bytes(&k))
}

/// A key drawn for one process and stored nowhere, for a command that opens a store read-only and
/// mints and checks no page token (`restactd audit ancestry`).
pub(crate) fn ephemeral_key() -> anyhow::Result<PageTokenKey> {
    let mut fresh = zeroize::Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut fresh[..]).map_err(|e| anyhow::anyhow!("page-token key: random source: {e}"))?;
    Ok(PageTokenKey::from_bytes(&fresh))
}

/// The isolation worker's key: load only, never create. Absent is an error.
pub(crate) fn worker_key(store: &dyn Store) -> anyhow::Result<PageTokenKey> {
    match store.load_page_token_key().map_err(|e| anyhow::anyhow!("page-token key: {e}"))? {
        Some(k) => Ok(PageTokenKey::from_bytes(&k)),
        None => Err(anyhow::anyhow!("page-token key absent; the server creates it at boot")),
    }
}

#[cfg(test)]
mod object_tag_kat {
    use super::PageTokenKey;
    use ring::hmac::{sign, Context, Key, HMAC_SHA256};

    /// ADR-0148 D2 known answer: pins the k_tag derivation and the be32 path-length prefix.
    #[test]
    fn object_tag_matches_an_independent_hmac() {
        let k = [7u8; 32];
        let k_tag = sign(&Key::new(HMAC_SHA256, &k), b"restact object-etag v1");
        let mut c = Context::with_key(&Key::new(HMAC_SHA256, k_tag.as_ref()));
        c.update(&5u32.to_be_bytes());
        c.update(b"a/b/c");
        c.update(b"{\"x\":\"1\"}");
        let want = format!("\"{}\"", c.sign().as_ref().iter().map(|b| format!("{b:02x}")).collect::<String>());
        let got = PageTokenKey::from_bytes(&k).object_tag("a/b/c", b"{\"x\":\"1\"}");
        assert_eq!(got, want);
        assert_ne!(
            got,
            PageTokenKey::from_bytes(&k).object_tag("a/b", b"/c{\"x\":\"1\"}"),
            "the length prefix separates path from body"
        );
    }
}
