//! serde utility functions.

use std::str::FromStr as _;

use bitcoin::ScriptBuf;
use bitcoin::XOnlyPublicKey;
use bitcoin::secp256k1;
use clarity::types::chainstate::StacksAddress;
use clarity::vm::types::PrincipalData;
use clarity::vm::types::QualifiedContractIdentifier;
use secp256k1::PublicKey;
use serde::Deserialize;
use serde::Deserializer;

/// Parse signer public keys from a TOML list or a comma-separated
/// environment variable.
pub fn public_keys_deserializer_option<'de, D>(des: D) -> Result<Option<Vec<PublicKey>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum PublicKeys {
        List(Vec<PublicKey>),
        CommaSeparated(String),
    }

    let Some(keys) = Option::<PublicKeys>::deserialize(des)? else {
        return Ok(None);
    };
    match keys {
        PublicKeys::List(keys) => Ok(Some(keys)),
        PublicKeys::CommaSeparated(keys) => keys
            .split(',')
            .map(|key| key.trim().parse().map_err(serde::de::Error::custom))
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
    }
}

/// A deserializer for the url::Url type. Does not support deserializing a list,
/// only a single URL.
pub fn url_deserializer<'de, D>(deserializer: D) -> Result<url::Url, D::Error>
where
    D: Deserializer<'de>,
{
    String::deserialize(deserializer)?
        .parse()
        .map_err(serde::de::Error::custom)
}

/// A deserializer for the std::time::Duration type.
/// Serde includes a default deserializer, but it expects a struct.
pub fn duration_seconds_deserializer<'de, D>(
    deserializer: D,
) -> Result<std::time::Duration, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(std::time::Duration::from_secs(
        u64::deserialize(deserializer).map_err(serde::de::Error::custom)?,
    ))
}

/// Parse the string into a StacksAddress.
///
/// The [`StacksAddress`] struct does not implement any string parsing or
/// c32 decoding. However, the [`PrincipalData::parse_standard_principal`]
/// function does the expected c32 decoding and the validation, so we go
/// through that.
pub fn stacks_address_deserializer<'de, D>(des: D) -> Result<StacksAddress, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let literal = <String>::deserialize(des)?;

    PrincipalData::parse_standard_principal(&literal)
        .map(StacksAddress::from)
        .map_err(serde::de::Error::custom)
}

/// Parse the string into a Stacks PrincipalData.
pub fn principal_deserializer<'de, D>(des: D) -> Result<PrincipalData, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let literal = <String>::deserialize(des)?;
    PrincipalData::parse(&literal).map_err(serde::de::Error::custom)
}

/// Parse an optional string into a Stacks QualifiedContractIdentifier.
pub fn contract_deserializer_option<'de, D>(
    des: D,
) -> Result<Option<QualifiedContractIdentifier>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let literal = <Option<String>>::deserialize(des)?.filter(|principal| !principal.is_empty());
    let Some(principal) = literal else {
        return Ok(None);
    };

    QualifiedContractIdentifier::parse(&principal)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

/// Parse the string into a Stacks QualifiedContractIdentifier.
pub fn contract_deserializer<'de, D>(des: D) -> Result<QualifiedContractIdentifier, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let literal = <String>::deserialize(des)?;
    QualifiedContractIdentifier::parse(&literal).map_err(serde::de::Error::custom)
}

/// Parse an optional string into a XOnlyPublicKey
pub fn xonly_deserializer_option<'de, D>(des: D) -> Result<Option<XOnlyPublicKey>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Some(literal) = <Option<String>>::deserialize(des)? else {
        return Ok(None);
    };
    secp256k1::XOnlyPublicKey::from_str(&literal)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

/// Parse the string into a ScriptBuf
pub fn script_deserializer<'de, D>(des: D) -> Result<ScriptBuf, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let literal = <String>::deserialize(des)?;
    ScriptBuf::from_hex(&literal).map_err(serde::de::Error::custom)
}
