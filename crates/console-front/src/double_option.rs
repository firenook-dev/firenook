//! `#[serde(with = "double_option")]` for a field where absent (`None`), null
//! (`Some(None)`) and a value mean three different things. Pair it with
//! `default` and `skip_serializing_if = "Option::is_none"`, which cover
//! absent.

#![allow(
    clippy::option_option,
    reason = "absent, null and a value mean three different things on the wire"
)]

use serde::{Deserialize, Deserializer, Serialize, Serializer};

#[allow(
    clippy::ref_option,
    reason = "serde's serialize_with hands the field by reference"
)]
pub(crate) fn serialize<T: Serialize, S: Serializer>(
    value: &Option<Option<T>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    value.serialize(serializer)
}

pub(crate) fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::deserialize(deserializer).map(Some)
}
