//! Webhook schemes and the MAC, pure: header parse, timestamp window, key decode, HMAC-SHA256
//! compare. Knows no executor, store or secrets backend (ADR-0161 D17).

use axum::http::HeaderMap;
use base64::Engine;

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

/// The closed set of reasons a scheme or key check can refuse (the draft's audit set).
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
#[derive(Debug)]
pub struct Parsed {
    pub prefix: Vec<u8>,
    pub candidates: Vec<Vec<u8>>,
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
            Ok(Parsed { prefix: Vec::new(), candidates: vec![mac] })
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
            Ok(Parsed { prefix: format!("v0:{ts_raw}:").into_bytes(), candidates: vec![mac] })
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
            Ok(Parsed { prefix: format!("{t}.").into_bytes(), candidates })
        }
        Scheme::StandardWebhooks => {
            let id = field(headers, "webhook-id");
            let ts_raw = field(headers, "webhook-timestamp");
            let sig = field(headers, "webhook-signature");
            if [&id, &ts_raw, &sig].iter().any(|r| matches!(r, Err(Reason::MissingHeader))) {
                return Err(Reason::MissingHeader);
            }
            let (id, ts_raw, sig) = (id?, ts_raw?, sig?);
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
            Ok(Parsed { prefix: format!("{id}.{ts_raw}.").into_bytes(), candidates })
        }
    }
}

/// The key bytes from the reference's stored value; below the 16-byte floor (an undecodable
/// standard-webhooks value included) is `KeyTooShort`.
pub fn decode_key(scheme: Scheme, stored: &[u8]) -> Result<Vec<u8>, Reason> {
    let key = match scheme {
        Scheme::StandardWebhooks => {
            let b64 = stored.strip_prefix(b"whsec_").unwrap_or(stored);
            base64::engine::general_purpose::STANDARD
                .decode(b64)
                .map_err(|_| Reason::KeyTooShort)?
        }
        _ => stored.to_vec(),
    };
    if key.len() < MIN_KEY_BYTES {
        return Err(Reason::KeyTooShort);
    }
    Ok(key)
}

/// Draft step 6: one HMAC-SHA256 over `parts` concatenated, each candidate compared as decoded
/// bytes in constant time. `Mismatch` when none matches.
pub fn verify(key: &[u8], parts: &[&[u8]], candidates: &[Vec<u8>]) -> Result<(), Reason> {
    let k = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, key);
    let mut ctx = ring::hmac::Context::with_key(&k);
    for p in parts {
        ctx.update(p);
    }
    let tag = ctx.sign();
    // ring's own slice compare is deprecated, so equality goes through `hmac::verify`: a
    // candidate matches when its MAC under a throwaway key equals the computed tag's.
    let cmp = ring::hmac::Key::new(ring::hmac::HMAC_SHA256, tag.as_ref());
    let want = ring::hmac::sign(&cmp, tag.as_ref());
    // Every candidate is compared; none short-circuits on position.
    let mut ok = false;
    for c in candidates {
        ok |= ring::hmac::verify(&cmp, c, want.as_ref()).is_ok();
    }
    if ok { Ok(()) } else { Err(Reason::Mismatch) }
}
