//! Configuration errors
use config::ConfigError;

/// Configuration error variants
#[derive(Debug, thiserror::Error)]
pub enum SpoxConfigError {
    /// An error returned for duration parameters that must be positive
    #[error("duration for {0} must be nonzero")]
    ZeroDurationForbidden(&'static str),

    /// Missing required Stacks config
    #[error("missing required stacks config")]
    MissingStacksConfig,

    /// Empty Bitcoin wallet name
    #[error("empty bitcoin wallet name")]
    EmptyBitcoinWalletName,

    /// This happens when a `[deposit.<alias>]` stanza sets neither or both
    /// of the v1 field (`signers_xonly`) and the v2 fields
    /// (`signer_public_keys` and `signatures_required`), or only one of
    /// the v2 fields.
    #[error(
        "a deposit must set either signers_xonly, or both signer_public_keys and signatures_required"
    )]
    InvalidDepositSigners,

    /// This happens when the `signer_public_keys` of a v2 deposit contain
    /// the same public key more than once.
    #[error("duplicate signer public key in signer_public_keys: {0}")]
    DuplicateSignerPublicKey(secp256k1::PublicKey),

    /// This happens when the `signer_public_keys` and
    /// `signatures_required` of a v2 deposit do not make a valid signer
    /// key set, like when there are too many keys or the threshold is zero
    /// or larger than the number of keys.
    #[error("invalid v2 signer key set; {0}")]
    InvalidSignerKeySet(#[source] sbtc::error::Error),

    /// An error returned during parsing and building the configuration object
    #[error("cannot parse and build configuration: {0}")]
    ConfigError(#[from] ConfigError),
}
