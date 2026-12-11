//! Events: what a market is about and how its outcome is decided.
//!
//! The oracle-mint core knows nothing about any particular kind of event. An
//! [`Event`] has a stable id, a fixed number of mutually exclusive outcomes,
//! a canonical statement of its terms, and a rule that turns some
//! [`Event::Evidence`] into the winning outcome. Everything else (keysets,
//! complete-set issuance, attestations, redemption) is shared.
//!
//! Two kinds of event ship with the crate:
//!
//! - [`Categorical`]: a question with named outcomes that the oracle
//!   declares (a sports result, an election, "did X ship by date Y").
//! - [`crate::difficulty::DifficultyEvent`]: Bitcoin difficulty change over
//!   a span of epochs, settled from block headers. This is the worked
//!   example of an event anyone can re-check from public data.

use std::fmt::Debug;
use std::future::Future;

use cdk_common::nuts::CurrencyUnit;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::Error;

/// Something an oracle-mint can run a market on.
///
/// Implementations must be deterministic: the same event and evidence must
/// always give the same outcome, on every machine, so that anyone holding an
/// [`crate::Attestation`] can re-run [`Event::settle`] and check the oracle.
pub trait Event:
    Clone + Debug + PartialEq + Serialize + DeserializeOwned + Send + Sync + 'static
{
    /// Data the outcome is decided from: block headers, a price print, or
    /// simply the oracle's declared answer.
    type Evidence: Clone + Debug + PartialEq + Serialize + DeserializeOwned + Send + Sync;

    /// Stable, unique identifier, used in Cashu unit names (`{id}_b{i}`).
    /// See [`check_id`] for the allowed characters.
    fn id(&self) -> String;

    /// Number of mutually exclusive outcomes, at least 2.
    fn outcomes(&self) -> usize;

    /// Human-readable label for outcome `i`.
    fn describe(&self, i: usize) -> String;

    /// Canonical, single-line statement of the event and its resolution
    /// rule. It is signed into every attestation, so it must not change once
    /// the market is offered. Must not contain `|` or newlines.
    fn terms(&self) -> String;

    /// Canonical, single-line encoding of `evidence`, signed into the
    /// attestation. Must not contain newlines.
    fn canonical_evidence(evidence: &Self::Evidence) -> String;

    /// The winning outcome given `evidence`.
    fn settle(&self, evidence: &Self::Evidence) -> Result<usize, Error>;

    /// Cashu unit for outcome `i`, e.g. `e486_b2`.
    ///
    /// Each outcome gets its own keyset, so claims are ordinary ecash that
    /// can move peer to peer with any Cashu wallet that supports custom
    /// units.
    fn unit(&self, i: usize) -> CurrencyUnit {
        CurrencyUnit::custom(format!("{}_b{}", self.id(), i))
    }

    /// Units of every outcome, in order. One of each is a complete set.
    fn units(&self) -> Vec<CurrencyUnit> {
        (0..self.outcomes()).map(|i| self.unit(i)).collect()
    }
}

/// Fetches the evidence an event settles on.
///
/// This is how an oracle-mint learns about the world. It is deliberately
/// separate from the mint and from any transport: a feed can read a Bitcoin
/// node, an exchange API, a human operator's input, or messages relayed over
/// any network. Callers can also skip feeds entirely and pass evidence to
/// [`crate::OracleMint::resolve_with`].
pub trait Feed<E: Event> {
    /// Evidence for `event`, or an error if it isn't available (or final)
    /// yet.
    fn evidence(&self, event: &E) -> impl Future<Output = Result<E::Evidence, Error>> + Send;
}

/// Check that an event id is safe to use in unit names and signed messages:
/// 1 to 64 characters from `A-Z a-z 0-9 - . :`.
pub fn check_id(id: &str) -> Result<(), Error> {
    let ok = !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | ':'));
    if ok {
        Ok(())
    } else {
        Err(Error::BadEvent(format!("bad event id {id:?}")))
    }
}

/// A question with named outcomes, resolved by the oracle's declaration.
///
/// The evidence is the declared outcome index, so verifying an attestation
/// checks the oracle's signature and that the index is in range, but not
/// that the answer is true: that is what the oracle's reputation is for.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Categorical {
    /// Stable id, e.g. `wc2026-final`.
    pub id: String,
    /// The question and how it will be judged.
    pub question: String,
    /// Outcome labels, at least two.
    pub labels: Vec<String>,
}

impl Categorical {
    /// A categorical event. Rejects bad ids, fewer than two labels, and
    /// text containing `|` or newlines.
    pub fn new(
        id: impl Into<String>,
        question: impl Into<String>,
        labels: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<Self, Error> {
        let ev = Self {
            id: id.into(),
            question: question.into(),
            labels: labels.into_iter().map(Into::into).collect(),
        };
        check_id(&ev.id)?;
        if ev.labels.len() < 2 {
            return Err(Error::BadEvent("need at least two outcomes".into()));
        }
        let bad = |s: &str| s.contains(['|', '\n', '\r', ',']);
        if bad(&ev.question) || ev.labels.iter().any(|l| bad(l) || l.is_empty()) {
            return Err(Error::BadEvent(
                "question and labels must not contain | , or newlines".into(),
            ));
        }
        Ok(ev)
    }

    /// A YES/NO question: outcome 0 is NO, outcome 1 is YES.
    pub fn yes_no(id: impl Into<String>, question: impl Into<String>) -> Result<Self, Error> {
        Self::new(id, question, ["NO", "YES"])
    }
}

impl Event for Categorical {
    type Evidence = usize;

    fn id(&self) -> String {
        self.id.clone()
    }

    fn outcomes(&self) -> usize {
        self.labels.len()
    }

    fn describe(&self, i: usize) -> String {
        self.labels.get(i).cloned().unwrap_or_default()
    }

    fn terms(&self) -> String {
        format!(
            "categorical;question={};outcomes={}",
            self.question,
            self.labels.join(",")
        )
    }

    fn canonical_evidence(evidence: &usize) -> String {
        format!("declared={evidence}")
    }

    fn settle(&self, evidence: &usize) -> Result<usize, Error> {
        if *evidence >= self.labels.len() {
            return Err(Error::BadOutcome(*evidence));
        }
        Ok(*evidence)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categorical_rules() {
        let ev = Categorical::new("cup-final", "Who wins?", ["A", "B", "Draw"]).unwrap();
        assert_eq!(ev.outcomes(), 3);
        assert_eq!(ev.unit(2).to_string(), "cup-final_b2");
        assert_eq!(ev.settle(&1).unwrap(), 1);
        assert!(ev.settle(&3).is_err());
        assert!(Categorical::new("x", "q", ["only"]).is_err());
        assert!(Categorical::new("bad id", "q", ["a", "b"]).is_err());
        assert!(Categorical::new("x", "a|b", ["a", "b"]).is_err());
        assert!(Categorical::new("x", "q", ["a,b", "c"]).is_err());
    }
}
