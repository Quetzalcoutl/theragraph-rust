/// Validated, normalized Ethereum address: the ONE rule for what an address is.
///
/// Invariant: always lowercase, always `0x` + 40 hex chars.
/// Construct via [`EthAddress::try_from`] or [`EthAddress::from_str`] (REST path: fold to
/// lowercase first, then check) or [`EthAddress::canonical`] (Kafka path: the input must
/// already be the canonical spelling, a checksummed or `0X` spelling is refused).
/// Both ends of the rule live here; `schema_consts::is_safe_address` and `ValidAddr` sit on
/// top of it. A REST handler parses once at its edge and passes the lowercase `&str` down,
/// so nothing below it re-lowercases a value that is already an `EthAddress`.
/// The shared vectors (`tests/fixtures/address-vectors-v1.json`) pin the rule against the
/// app, the indexer and the bundler.
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct EthAddress(String);

#[derive(Debug, thiserror::Error)]
pub enum AddressError {
    #[error("invalid Ethereum address: expected 0x + 40 hex chars, got {0:?}")]
    Invalid(String),
}

/// Already the canonical spelling: `0x` + exactly 40 lowercase hex digits (ASCII).
///
/// Nothing is folded: a mixed-case or `0X` spelling is NOT canonical. Safe to embed in a
/// Nebula VID or property string (the VID space is FIXED_STRING(64), `user:` + 42 fits).
#[inline]
pub(crate) fn is_canonical(addr: &str) -> bool {
    addr.starts_with("0x")
        && addr.len() == 42
        && addr[2..].bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}

impl EthAddress {
    /// Inner normalized string reference.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Take `raw` as-is: `Some` only when it is already canonical (see [`is_canonical`]).
    /// This is what the Kafka-path `graph_sync` writers have always done.
    pub(crate) fn canonical(raw: &str) -> Option<Self> {
        is_canonical(raw).then(|| Self(raw.to_owned()))
    }
}

impl FromStr for EthAddress {
    type Err = AddressError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::canonical(&s.to_lowercase()).ok_or_else(|| AddressError::Invalid(s.to_owned()))
    }
}

impl TryFrom<&str> for EthAddress {
    type Error = AddressError;
    fn try_from(s: &str) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl TryFrom<String> for EthAddress {
    type Error = AddressError;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.as_str().parse()
    }
}

impl fmt::Display for EthAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for EthAddress {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

#[cfg(test)]
mod tests;
