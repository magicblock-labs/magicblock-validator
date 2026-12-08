use serde::{Deserialize, Serialize};
use serde_with::{DisplayFromStr, serde_as};

/// Uses the SDK's Base58 display and parser instead of the native byte-array serde.
#[serde_as]
#[derive(Deserialize, Serialize)]
#[serde(bound(
    serialize = "T: std::fmt::Display",
    deserialize = "T: std::str::FromStr, T::Err: std::fmt::Display"
))]
pub(crate) struct Base58<T>(#[serde_as(as = "DisplayFromStr")] pub T);
