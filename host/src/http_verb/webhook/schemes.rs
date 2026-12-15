//! Webhook schemes and the MAC, pure: header parse, timestamp window, key decode, HMAC-SHA256
//! compare. Knows no executor, store or secrets backend (ADR-0161 D17).

use axum::http::HeaderMap;
use base64::Engine;
use zeroize::Zeroizing;

/// Seconds either side of the server's clock a timestamp may sit.
pub const TOLERANCE_SECS: i64 = 300;
/// A key shorter than this is refused, whatever the provider issues.
pub const MIN_KEY_BYTES: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scheme {
    Github,
    Stripe,
    Slack,
    StandardWebhooks,
}

impl Scheme {
    /// Every scheme name this host implements, as discovery's `webhookSchemes` lists them.
    pub const NAMES: [&'static str; 4] = ["github", "stripe", "slack", "standard-webhooks"];

    /// The registry name; `None` for a name this host does not implement.
    pub fn from_name(name: &str) -> Option<Scheme> {
        match name {
            "github" => Some(Scheme::Github),
            "stripe" => Some(Scheme::Stripe),
            "slack" => Some(Scheme::Slack),
            "standard-webhooks" => Some(Scheme::StandardWebhooks),
            _ => None,
        }
    }
}

/// The draft's audit reasons that a scheme or key check produces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    MissingHeader,
    MalformedHeader,
    StaleTimestamp,
    FutureTimestamp,
    Mismatch,
    KeyTooShort,
}

impl Reason {
    /// The audit token, e.g. `stale-timestamp`.
    pub fn as_str(self) -> &'static str {
        match self {
            Reason::MissingHeader => "missing-header",
            Reason::MalformedHeader => "malformed-header",
            Reason::StaleTimestamp => "stale-timestamp",
            Reason::FutureTimestamp => "future-timestamp",
            Reason::Mismatch => "mismatch",
            Reason::KeyTooShort => "key-too-short",
        }
    }
}

/// A delivery's header fields, parsed: the signed content is `prefix` followed by the request
/// content, and the delivery verifies when any candidate equals the computed MAC.
// No `Debug`: the candidates are signatures, which an audit record never carries.
pub struct Parsed {
    pub prefix: Vec<u8>,
    pub candidates: Vec<Vec<u8>>,
    /// The signed timestamp, for a scheme that has one: what the replay identity's retention counts from.
    pub timestamp: Option<u64>,
}

/// The one line of a field: absent is `MissingHeader`; a repeated or non-text field is
/// malformed, so a sender cannot smuggle a second value past the one that was checked.
fn field<'a>(headers: &'a HeaderMap, name: &str) -> Result<&'a str, Reason> {
    let mut it = headers.get_all(name).iter();
    let first = it.next().ok_or(Reason::MissingHeader)?;
    if it.next().is_some() {
        return Err(Reason::MalformedHeader);
    }
    first.to_str().map_err(|_| Reason::MalformedHeader)
}

/// 1 to 19 ASCII digits, signed as received. 19 digits cannot overflow `u64`.
fn timestamp(s: &str) -> Result<u64, Reason> {
    if s.is_empty() || s.len() > 19 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Reason::MalformedHeader);
    }
    s.parse().map_err(|_| Reason::MalformedHeader)
}

fn window(ts: u64, now_secs: i64) -> Result<(), Reason> {
    let (ts, now) = (i128::from(ts), i128::from(now_secs));
    let tol = i128::from(TOLERANCE_SECS);
    if ts > now + tol {
        Err(Reason::FutureTimestamp)
    } else if ts < now - tol {
        Err(Reason::StaleTimestamp)
    } else {
        Ok(())
    }
}

/// `prefix` then exactly 64 lowercase hex digits, decoded. The draft fixes lowercase.
fn prefixed_hex(v: &str, prefix: &str) -> Option<Vec<u8>> {
    let h = v.strip_prefix(prefix)?;
    hex_mac(h)
}

fn hex_mac(h: &str) -> Option<Vec<u8>> {
    let b = h.as_bytes();
    if b.len() != 64 {
        return None;
    }
    let nib = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    b.chunks(2)
        .map(|p| Some(nib(p[0])? << 4 | nib(p[1])?))
        .collect()
}

/// Draft step 4: presence, then form, then the +-300 s window against `now_secs`.
pub fn parse(scheme: Scheme, headers: &HeaderMap, now_secs: i64) -> Result<Parsed, Reason> {
    match scheme {
        Scheme::Github => {
            let v = field(headers, "x-hub-signature-256")?;
            let mac = prefixed_hex(v, "sha256=").ok_or(Reason::MalformedHeader)?;
            Ok(Parsed { prefix: Vec::new(), candidates: vec![mac], timestamp: None })
        }
        Scheme::Slack => {
            // Both fields are checked present before either is read for form.
            let ts_raw = field(headers, "x-slack-request-timestamp");
            let sig_raw = field(headers, "x-slack-signature");
            if matches!(ts_raw, Err(Reason::MissingHeader)) || matches!(sig_raw, Err(Reason::MissingHeader)) {
                return Err(Reason::MissingHeader);
            }
            let (ts_raw, sig_raw) = (ts_raw?, sig_raw?);
            let ts = timestamp(ts_raw)?;
            let mac = prefixed_hex(sig_raw, "v0=").ok_or(Reason::MalformedHeader)?;
            window(ts, now_secs)?;
            Ok(Parsed { prefix: format!("v0:{ts_raw}:").into_bytes(), candidates: vec![mac], timestamp: Some(ts) })
        }
        Scheme::Stripe => {
            let v = field(headers, "stripe-signature")?;
            let mut t: Option<&str> = None;
            let mut candidates = Vec::new();
            let mut v1_seen = false;
            for el in v.split(',') {
                let (k, val) = el.split_once('=').ok_or(Reason::MalformedHeader)?;
                match k {
                    "t" => {
                        if t.replace(val).is_some() {
                            return Err(Reason::MalformedHeader);
                        }
                    }
                    "v1" => {
                        v1_seen = true;
                        // A v1 of a bad form never matches; it is not malformed.
                        candidates.extend(hex_mac(val));
                    }
                    _ => {}
                }
            }
            let t = t.ok_or(Reason::MalformedHeader)?;
            if !v1_seen {
                return Err(Reason::MalformedHeader);
            }
            let ts = timestamp(t)?;
            window(ts, now_secs)?;
            Ok(Parsed { prefix: format!("{t}.").into_bytes(), candidates, timestamp: Some(ts) })
        }
        Scheme::StandardWebhooks => {
            let id = field(headers, "webhook-id");
            let ts_raw = field(headers, "webhook-timestamp");
            let sig = field(headers, "webhook-signature");
            if [&id, &ts_raw, &sig].iter().any(|r| matches!(r, Err(Reason::MissingHeader))) {
                return Err(Reason::MissingHeader);
            }
            let (id, ts_raw, sig) = (id?, ts_raw?, sig?);
            // An empty id names no message, so one message could not be told from another.
            if id.is_empty() {
                return Err(Reason::MalformedHeader);
            }
            let ts = timestamp(ts_raw)?;
            let mut candidates = Vec::new();
            let mut v1_seen = false;
            for entry in sig.split(' ').filter(|e| !e.is_empty()) {
                let Some((ver, s)) = entry.split_once(',') else { continue };
                if ver != "v1" {
                    continue;
                }
                v1_seen = true;
                // Padded base64 of exactly 32 bytes; anything else never matches.
                if let Ok(d) = base64::engine::general_purpose::STANDARD.decode(s) {
                    if d.len() == 32 {
                        candidates.push(d);
                    }
                }
            }
            if !v1_seen {
                return Err(Reason::MalformedHeader);
            }
            window(ts, now_secs)?;
            Ok(Parsed { prefix: format!("{id}.{ts_raw}.").into_bytes(), candidates, timestamp: Some(ts) })
        }
    }
}

/// The key bytes from the reference's stored value; below the 16-byte floor (an undecodable
/// standard-webhooks value included) is `KeyTooShort`. The key never sits in a plain `Vec`, so
/// every path, the refusal included, wipes it on drop (ADR-0161 D17).
pub fn decode_key(scheme: Scheme, stored: &[u8]) -> Result<Zeroizing<Vec<u8>>, Reason> {
    let key = match scheme {
        Scheme::StandardWebhooks => {
            let b64 = stored.strip_prefix(b"whsec_").unwrap_or(stored);
            let mut out = Zeroizing::new(Vec::with_capacity(b64.len() / 4 * 3 + 3));
            base64::engine::general_purpose::STANDARD
                .decode_vec(b64, &mut out)
                .map_err(|_| Reason::KeyTooShort)?;
            out
        }
        _ => Zeroizing::new(stored.to_vec()),
    };
    if key.len() < MIN_KEY_BYTES {
        return Err(Reason::KeyTooShort);
    }
    Ok(key)
}

/// Draft step 6: one HMAC-SHA256 over `parts` concatenated, each candidate compared as decoded
/// bytes in constant time. On a match, the MAC the server computed: the replay identity's input
/// (ADR-0161 D21), never a header field. `Mismatch` when none matches.
pub fn verify(key: &[u8], parts: &[&[u8]], candidates: &[Vec<u8>]) -> Result<[u8; 32], Reason> {
    let k = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    let mut ctx = ring::hmac::Context::with_key(&k);
    for p in parts {
        ctx.update(p);
    }
    let tag = ctx.sign();
    // Each candidate is checked as HMAC(tag, candidate) against HMAC(tag, tag) through
    // `hmac::verify`, whose compare is constant-time over fixed 32-byte values and costs one
    // short MAC per candidate, not one over the body. ring's public slice compare is deprecated.
    let cmp = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, tag.as_ref());
    let want = ring::hmac::sign(&cmp, tag.as_ref());
    let mut ok = false;
    for c in candidates {
        ok |= ring::hmac::verify(&cmp, c, want.as_ref()).is_ok();
    }
    if !ok {
        return Err(Reason::Mismatch);
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(tag.as_ref());
    Ok(out)
}
