//! The account a delivery's quota is billed to (ADR-0161 D20): a principal's label, or the
//! webhook account of a verb owner. The two never meet as strings until the quota-key and storage
//! boundary, so no later path can treat a webhook account as a principal.

/// The key prefix of a webhook account in the quota ledger and the guest-log and in-flight keys. It
/// starts with a control character, which every identity path refuses in a subject, so no principal
/// label equals a webhook key.
pub(crate) const WEBHOOK_KEY_PREFIX: &str = "\u{1}webhook\u{1}";

/// Who pays for a call tree.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum CostAccount {
    /// A principal's own label.
    Principal(String),
    /// The webhook account of the owner with this subject.
    Webhook(String),
}

impl CostAccount {
    pub(crate) fn principal(label: &str) -> Self {
        Self::Principal(label.to_string())
    }

    pub(crate) fn webhook(owner: &str) -> Self {
        Self::Webhook(owner.to_string())
    }

    /// The ledger and bucket key: the label for a principal, the prefix and owner for a webhook account.
    pub(crate) fn quota_key(&self) -> String {
        match self {
            Self::Principal(label) => label.clone(),
            Self::Webhook(owner) => format!("{WEBHOOK_KEY_PREFIX}{owner}"),
        }
    }

    pub(crate) fn is_webhook(&self) -> bool {
        matches!(self, Self::Webhook(_))
    }
}
