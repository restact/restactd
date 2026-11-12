//! The account a delivery's quota is billed to (ADR-0161 D20): a principal's label, or the
//! webhook account of a verb owner. The two never meet as strings until the quota-key and storage
//! boundary, so no later path can treat a webhook account as a principal.

/// The key prefix of a webhook account in the quota ledger and storage.
#[cfg_attr(not(test), allow(dead_code))] // the billing sites use it
pub(crate) const WEBHOOK_KEY_PREFIX: &str = "\u{1}webhook\u{1}";

/// Who pays for a call tree.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))] // the billing sites use it
pub(crate) enum CostAccount {
    /// A principal's own label.
    Principal(String),
    /// The webhook account of the owner with this subject.
    Webhook(String),
}

#[cfg_attr(not(test), allow(dead_code))] // the billing sites use it
impl CostAccount {
    pub(crate) fn principal(_label: &str) -> Self {
        todo!("CostAccount::principal")
    }

    pub(crate) fn webhook(_owner: &str) -> Self {
        todo!("CostAccount::webhook")
    }

    /// The ledger and storage key: the label for a principal, the prefix and owner for a webhook account.
    pub(crate) fn quota_key(&self) -> String {
        todo!("CostAccount::quota_key")
    }

    pub(crate) fn is_webhook(&self) -> bool {
        todo!("CostAccount::is_webhook")
    }
}
