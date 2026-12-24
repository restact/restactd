//! Pairwise caller identity (ADR-0173): the keyed derivation a verb sees in place of a real subject, the key id
//! that records which key a store's data was written under, and the two operator settings.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use zeroize::Zeroizing;

type HmacSha256 = Hmac<Sha256>;

fn mac(key: &[u8; 32]) -> HmacSha256 {
    // HMAC accepts a key of any length, so this cannot fail for 32 octets.
    HmacSha256::new_from_slice(key).unwrap_or_else(|_| unreachable!("HMAC accepts any key length"))
}

/// The name a verb owned by `owner` sees for `subject`: 43 characters of unpadded base64url (ADR-0173 D2).
/// The owner's length prefix keeps `("ali","cebob")` and `("alice","bob")` apart; the anonymous owner is
/// marked by a leading `0x00` so no real owner string can collide with it.
pub(crate) fn pairwise(key: &[u8; 32], owner: &str, subject: &str) -> String {
    let mut m = mac(key);
    if owner == "anonymous" {
        m.update(&[0u8, 0, 0, 0, 0]);
    } else {
        m.update(&[1u8]);
        m.update(&(owner.len() as u32).to_be_bytes());
        m.update(owner.as_bytes());
    }
    m.update(subject.as_bytes());
    URL_SAFE_NO_PAD.encode(m.finalize().into_bytes())
}

/// The non-secret record of which key a store's data was written under. Its leading `0x02` cannot begin a
/// pairwise message (those begin `0x00` or `0x01`), so it never equals a pairwise output.
pub(crate) fn key_id(key: &[u8; 32]) -> [u8; 32] {
    let mut m = mac(key);
    m.update(b"\x02restact identity key id");
    m.finalize().into_bytes().into()
}

/// What the executor needs to compute a frame's identity (ADR-0173 D4).
pub(crate) struct IdentityConfig {
    /// `None` only when the host discloses real identities and holds no key.
    pub(crate) key: Option<Zeroizing<[u8; 32]>>,
    pub(crate) disclose_real: bool,
    /// Claim names `claim()` may return while not disclosing.
    pub(crate) claims: Vec<String>,
}

impl std::fmt::Debug for IdentityConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdentityConfig")
            .field("key", &self.key.as_ref().map(|_| "[redacted]"))
            .field("disclose_real", &self.disclose_real)
            .field("claims", &self.claims)
            .finish()
    }
}

impl IdentityConfig {
    /// What a verb owned by `owner` reads for `real` (ADR-0173 D1, D4): the real subject when the host
    /// discloses, else the pairwise id. `None` when the host neither holds a key nor discloses, so the
    /// caller fails closed instead of handing out a real value.
    pub(crate) fn visible_subject(&self, owner: &str, real: &str) -> Option<String> {
        if self.disclose_real {
            return Some(real.to_string());
        }
        self.key.as_ref().map(|k| pairwise(k, owner, real))
    }

    /// A test executor standing in for a worker: the key the server stored, loaded and never created. The real
    /// worker gets its config on the wire and never reads the store (ADR-0173 D8).
    #[cfg(test)]
    pub(crate) fn for_worker(store: &dyn crate::store::Store) -> anyhow::Result<Self> {
        let key = store.load_identity_key().map_err(|e| anyhow::anyhow!("identity key: {e}"))?;
        let (disclose_real, claims) = settings_from_env().map_err(anyhow::Error::msg)?;
        Ok(Self { key, disclose_real, claims })
    }

    /// For a test executor: a key stored beside the page-token key, and its id.
    #[cfg(test)]
    pub(crate) fn for_store(store: &dyn crate::store::Store) -> std::io::Result<Self> {
        let mut fresh = Zeroizing::new([0u8; 32]);
        getrandom::fill(&mut fresh[..]).map_err(std::io::Error::other)?;
        let key = store.put_identity_key(&fresh, false)?;
        store.put_identity_key_id(&key_id(&key))?;
        Ok(Self { key: Some(key), disclose_real: false, claims: Vec::new() })
    }
}

/// Both settings from the environment; a non-Unicode value refuses rather than reading as unset.
pub(crate) fn settings_from_env() -> Result<(bool, Vec<String>), String> {
    use crate::boot::env_set;
    let mut vals = std::collections::HashMap::new();
    for k in ["RESTACT_IDENTITY_DISCLOSE_REAL", "RESTACT_IDENTITY_CLAIMS", "RESTACT_OIDC_SUBJECT_CLAIM"] {
        if let Some(v) = env_set(k)? {
            vals.insert(k, v);
        }
    }
    let get = |k: &str| vals.get(k).cloned();
    Ok((disclose_real_from(&get)?, claims_from(&get)?))
}

/// `RESTACT_IDENTITY_DISCLOSE_REAL`: the house boolean switch; unset is off; anything else is refused.
pub(crate) fn disclose_real_from(get: &dyn Fn(&str) -> Option<String>) -> Result<bool, String> {
    get("RESTACT_IDENTITY_DISCLOSE_REAL")
        .map_or(Ok(false), |v| crate::boot::parse_switch("RESTACT_IDENTITY_DISCLOSE_REAL", &v))
}

/// `RESTACT_IDENTITY_CLAIMS`: comma-separated claim names a verb may read while identities are pairwise.
/// Names that would link a caller across owners (`sub`, `act`, `grant`, the configured OIDC subject claim) and
/// empty entries are refused.
pub(crate) fn claims_from(get: &dyn Fn(&str) -> Option<String>) -> Result<Vec<String>, String> {
    let raw = get("RESTACT_IDENTITY_CLAIMS").unwrap_or_default();
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let oidc_subject = get("RESTACT_OIDC_SUBJECT_CLAIM");
    let mut out = Vec::new();
    for name in raw.split(',') {
        if name.is_empty() || name != name.trim() {
            return Err(format!("RESTACT_IDENTITY_CLAIMS={raw:?} holds an empty or malformed entry"));
        }
        if matches!(name, "sub" | "act" | "grant") || oidc_subject.as_deref() == Some(name) {
            return Err(format!("RESTACT_IDENTITY_CLAIMS names {name:?}, which would link one caller across owners"));
        }
        out.push(name.to_string());
    }
    Ok(out)
}

/// What a verb reads of its caller's identity: a per-owner identifier, or the real subject
/// (`RESTACT_IDENTITY_DISCLOSE_REAL`). The store records the mode its data was written under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IdentityMode {
    Pairwise,
    Real,
}

impl IdentityMode {
    /// The mode a host configured to disclose (or not) runs under.
    pub(crate) fn of(disclose_real: bool) -> Self {
        if disclose_real {
            Self::Real
        } else {
            Self::Pairwise
        }
    }

    /// The name the record, the command and the refusals use.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pairwise => "pairwise",
            Self::Real => "real",
        }
    }

    /// A recorded or typed name; one trailing newline is tolerated, nothing else.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        match text.strip_suffix('\n').unwrap_or(text) {
            "pairwise" => Some(Self::Pairwise),
            "real" => Some(Self::Real),
            _ => None,
        }
    }
}

/// The boot resolution of the identity key (ADR-0173 D3): the key a host runs with, and whether this boot
/// created it.
pub(crate) struct BootKey {
    pub(crate) key: Option<Zeroizing<[u8; 32]>>,
    pub(crate) created: bool,
}

/// Decide the key a boot runs with from the store's data, recorded mode, key and key id. A store holding data
/// refuses a boot whose mode differs from the recorded one, before any key row is read; the configured mode is
/// recorded once the boot is accepted.
pub(crate) fn resolve_boot_key(
    store: &dyn crate::store::Store,
    disclose_real: bool,
    fresh: &[u8; 32],
) -> Result<BootKey, String> {
    let want = IdentityMode::of(disclose_real);
    // `holds_data` is read first: a node of this build stores the key before it writes data, so data seen
    // before the key read implies a key. Its failure is the store's, not the key's.
    let data = store.holds_data().map_err(|e| format!("refusing to boot: {e}"))?;
    let recorded = store.identity_mode().map_err(|e| {
        if e.kind() == std::io::ErrorKind::InvalidData {
            // The record is there but unreadable as a mode; only the operator knows which mode the data was written under.
            format!("identity mode: {e}. Stop the server and run `restactd identity-key mode <pairwise|real>` to record the mode this store's data was written under")
        } else {
            format!("identity mode: {e}")
        }
    })?;
    let io = |e: std::io::Error| format!("identity mode: {e}");
    if let (true, Some(was)) = (data, recorded) {
        if was != want {
            return Err(mode_mismatch(was, want));
        }
    }
    let boot = resolve_key_rows(store, data, disclose_real, fresh)?;
    if recorded.is_none() {
        // Insert-if-absent, so two nodes first-booting under different settings cannot both record: the loser
        // refuses and the winner's record stands.
        let won = store.claim_identity_mode(want).map_err(io)?;
        if won != want {
            return Err(mode_claim_lost(won, want));
        }
    } else if recorded != Some(want) {
        store.put_identity_mode(want).map_err(io)?;
    }
    Ok(boot)
}

fn mode_mismatch(was: IdentityMode, want: IdentityMode) -> String {
    format!(
        "identity mode: this store's data was written under the {was} identity mode, but RESTACT_IDENTITY_DISCLOSE_REAL asks for {want}. \
         Set RESTACT_IDENTITY_DISCLOSE_REAL to match (on is real, off is pairwise), or stop the server and run \
         `restactd identity-key mode {want}`, which changes every identifier verbs read.",
        was = was.as_str(),
        want = want.as_str(),
    )
}

/// The store may hold no data, so this does not say anything was written under the winner's mode.
fn mode_claim_lost(won: IdentityMode, want: IdentityMode) -> String {
    format!(
        "identity mode: another node recorded the {won} identity mode first, but RESTACT_IDENTITY_DISCLOSE_REAL asks for {want}. \
         Set RESTACT_IDENTITY_DISCLOSE_REAL to match (on is real, off is pairwise), or stop the servers and run \
         `restactd identity-key mode {want}`.",
        won = won.as_str(),
        want = want.as_str(),
    )
}

fn resolve_key_rows(
    store: &dyn crate::store::Store,
    data: bool,
    disclose_real: bool,
    fresh: &[u8; 32],
) -> Result<BootKey, String> {
    let io = |e: std::io::Error| format!("identity key: {e}");
    // A key file that fails its checks refuses in every row, disclosing or not.
    let loaded = store.load_identity_key().map_err(io)?;
    if !data {
        let key = match &loaded {
            Some(k) => k.clone(),
            None => store.put_identity_key(fresh, false).map_err(io)?,
        };
        store.put_identity_key_id(&key_id(&key)).map_err(io)?;
        let created = loaded.is_none() && *key == *fresh;
        return Ok(BootKey { key: Some(key), created });
    }
    let id = store.identity_key_id().map_err(io)?;
    match (loaded, id) {
        (Some(k), Some(i)) if i == key_id(&k) => Ok(BootKey { key: Some(k), created: false }),
        (Some(k), None) => {
            store.put_identity_key_id(&key_id(&k)).map_err(io)?;
            Ok(BootKey { key: Some(k), created: false })
        }
        (Some(_), Some(_)) => Err("identity key: this store's data was written under a different identity key than the one present. \
            Put the matching key in place. `restactd identity-key create --replace` adopts a new key instead, which changes every \
            identifier verbs have stored."
            .to_string()),
        (None, _) if disclose_real => Ok(BootKey { key: None, created: false }),
        (None, Some(_)) => Err("identity key: this store's data was written under an identity key that is missing. Put it back from a backup \
            (`<data-dir>/identity.key`, or the `host_keys` row `identity`). `restactd identity-key create --replace` makes a new key \
            instead, which changes every identifier verbs have stored."
            .to_string()),
        (None, None) => Err("identity key: this store holds data but has never had an identity key (it was written by a build before pairwise \
            identity). Stop the server and run `restactd identity-key create`, or set RESTACT_IDENTITY_DISCLOSE_REAL=1 to keep giving verbs \
            the real identity."
            .to_string()),
    }
}
