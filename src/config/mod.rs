//! sPoX Configuration
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use bitcoin::ScriptBuf;
use bitcoin::XOnlyPublicKey;
use bitcoincore_rpc_json::Timestamp;
use clarity::types::chainstate::StacksAddress;
use clarity::vm::types::PrincipalData;
use clarity::vm::types::QualifiedContractIdentifier;
use config::Config;
use config::Environment;
use config::File;
use sbtc::SignerKeySet;
use secp256k1::PublicKey;
use secp256k1::SecretKey;
use serde::Deserialize;
use url::Url;

use crate::config::error::SpoxConfigError;
use crate::config::serialization::contract_deserializer;
use crate::config::serialization::contract_deserializer_option;
use crate::config::serialization::duration_seconds_deserializer;
use crate::config::serialization::principal_deserializer;
use crate::config::serialization::public_keys_deserializer_option;
use crate::config::serialization::script_deserializer;
use crate::config::serialization::stacks_address_deserializer;
use crate::config::serialization::url_deserializer;
use crate::config::serialization::xonly_deserializer_option;

pub mod error;
pub mod serialization;

/// Config environment variables prefix
pub const CONFIG_PREFIX: &str = "SPOX";

/// A monitored deposit config.
///
/// We deserialize this from a [`RawMonitoredDepositConfig`] so that each
/// `[deposit.<alias>]` stanza is validated as either a v1 or a v2 deposit
/// when the config is loaded.
#[derive(Deserialize, Clone, Debug)]
#[serde(try_from = "RawMonitoredDepositConfig")]
pub struct MonitoredDepositConfig {
    /// The sBTC signers' keys that lock the deposit. This also determines
    /// the version of the deposit script.
    pub signers: DepositSigners,
    /// The deposit recipient
    pub recipient: PrincipalData,
    /// The deposit max fee
    pub max_fee: u64,
    /// The reclaim lock time
    pub lock_time: u32,
    /// The free portion of the reclaim script (after the `<lockTime> OP_CSV` prefix)
    pub reclaim_script: ScriptBuf,
}

/// The sBTC signers' keys that lock a monitored deposit.
#[derive(Clone, Debug)]
pub enum DepositSigners {
    /// The deposit uses a v1 deposit script.
    V1 {
        /// The signers' x-only aggregate public key.
        signers_xonly: XOnlyPublicKey,
    },
    /// The deposit uses a v2 deposit script.
    V2 {
        /// The signers' signing keys and signature threshold. The signing
        /// keys are derived from the signer public keys in the config.
        signer_key_set: SignerKeySet,
    },
}

/// A `[deposit.<alias>]` stanza as written in the config.
///
/// A v1 deposit sets `signers_xonly`, while a v2 deposit sets both
/// `signer_public_keys` and `signatures_required`. We deserialize into
/// this flat struct instead of an untagged enum because untagged enums
/// lose the `config` crate's string-to-integer coercion, which would break
/// numeric environment variable overrides.
#[derive(Deserialize)]
struct RawMonitoredDepositConfig {
    /// The signers' x-only aggregate public key, for v1 deposits.
    #[serde(default, deserialize_with = "xonly_deserializer_option")]
    signers_xonly: Option<XOnlyPublicKey>,
    /// The signers' configured public keys, for v2 deposits. These are the
    /// compressed public keys in the sBTC registry's signer set, not the
    /// derived signing keys.
    #[serde(default, deserialize_with = "public_keys_deserializer_option")]
    signer_public_keys: Option<Vec<PublicKey>>,
    /// The number of signatures required to spend the deposit, for v2
    /// deposits.
    signatures_required: Option<u16>,
    /// The deposit recipient
    #[serde(deserialize_with = "principal_deserializer")]
    recipient: PrincipalData,
    /// The deposit max fee
    max_fee: u64,
    /// The reclaim lock time
    lock_time: u32,
    /// The free portion of the reclaim script (after the `<lockTime> OP_CSV` prefix)
    #[serde(deserialize_with = "script_deserializer")]
    reclaim_script: ScriptBuf,
}

impl TryFrom<RawMonitoredDepositConfig> for MonitoredDepositConfig {
    type Error = SpoxConfigError;

    fn try_from(value: RawMonitoredDepositConfig) -> Result<Self, Self::Error> {
        let signer_fields = (
            value.signers_xonly,
            value.signer_public_keys,
            value.signatures_required,
        );
        let signers = match signer_fields {
            (Some(signers_xonly), None, None) => DepositSigners::V1 { signers_xonly },
            (None, Some(public_keys), Some(signatures_required)) => {
                let signer_key_set = derive_signer_key_set(public_keys, signatures_required)?;
                DepositSigners::V2 { signer_key_set }
            }
            _ => return Err(SpoxConfigError::InvalidDepositSigners),
        };

        Ok(Self {
            signers,
            recipient: value.recipient,
            max_fee: value.max_fee,
            lock_time: value.lock_time,
            reclaim_script: value.reclaim_script,
        })
    }
}

/// Derive the v2 signer key set from the signers' configured public keys.
///
/// # Notes
///
/// [`SignerKeySet::derive`] collects the keys into a set, so it silently
/// drops duplicates. We reject duplicates here instead, since a duplicated
/// key in the config is a mistake that would quietly change the meaning
/// of `signatures_required`.
fn derive_signer_key_set(
    public_keys: Vec<PublicKey>,
    signatures_required: u16,
) -> Result<SignerKeySet, SpoxConfigError> {
    let mut unique_keys = BTreeSet::new();
    for public_key in &public_keys {
        if !unique_keys.insert(public_key) {
            return Err(SpoxConfigError::DuplicateSignerPublicKey(*public_key));
        }
    }

    SignerKeySet::derive(public_keys, signatures_required)
        .map_err(SpoxConfigError::InvalidSignerKeySet)
}

/// Top-level configuration
#[derive(Deserialize, Clone, Debug)]
pub struct Settings {
    /// Bitcoin RPC endpoint
    #[serde(deserialize_with = "url_deserializer")]
    pub bitcoin_rpc_endpoint: Url,
    /// Bitcoin RPC timeout
    #[serde(deserialize_with = "duration_seconds_deserializer")]
    pub bitcoin_rpc_timeout: std::time::Duration,
    /// Emily API endpoint
    #[serde(deserialize_with = "url_deserializer")]
    pub emily_endpoint: Url,
    /// How often looking for new deposit transactions
    #[serde(deserialize_with = "duration_seconds_deserializer")]
    pub polling_interval: std::time::Duration,
    /// Monitored deposits
    #[serde(default)]
    pub deposit: HashMap<String, MonitoredDepositConfig>,
    /// Registry smart contract address
    #[serde(default, deserialize_with = "contract_deserializer_option")]
    pub registry_contract: Option<QualifiedContractIdentifier>,
    /// Whether to watch for the PoX payouts that Stacks miners send to the
    /// sBTC deposit address in the PoX-5 reward sets of the current and
    /// previous reward cycles, and inform Emily about them. Requires
    /// [`Settings::stacks`] as well.
    #[serde(default)]
    pub watch_pox_payouts: bool,
    /// Reward-claim registry config.
    ///
    /// Presence of this stanza enables the reward-claim process. Requires
    /// [`Settings::stacks`] as well.
    pub reward_claims: Option<RewardClaimsConfig>,
    /// Stacks config, used for CLI commands, registry reads, and reward claims.
    pub stacks: Option<StacksConfig>,
    /// Bitcoin core wallet config
    pub node_wallet: Option<BitcoinCoreWalletConfig>,
}

/// Stacks related config.
#[derive(Deserialize, Clone, Debug)]
pub struct StacksConfig {
    /// Stacks rpc endpoint
    #[serde(deserialize_with = "url_deserializer")]
    pub rpc_endpoint: Url,
    /// Token sent as the `Authorization` header for stacks-core privileged
    /// RPC.
    pub auth_token: String,
    /// The address of the deployer of the sBTC smart contracts.
    #[serde(deserialize_with = "stacks_address_deserializer")]
    pub sbtc_deployer: StacksAddress,
}

/// Config for signing and submitting reward-claim transactions.
///
/// When this stanza is present, `[stacks]` must also be configured.
#[derive(Deserialize, Clone, Debug)]
pub struct RewardClaimsConfig {
    /// Fully-qualified reward-claims smart contract identifier.
    #[serde(deserialize_with = "contract_deserializer")]
    pub claims_contract: QualifiedContractIdentifier,
    /// The private key used to sign contract call transactions to the
    /// rewards-claim registry.
    pub private_key: SecretKey,
}

/// Bitcoin core wallet config.
#[derive(Deserialize, Clone, Debug)]
pub struct BitcoinCoreWalletConfig {
    /// Bitcoin core wallet name, managed by spox
    pub name: String,
    /// Timestamp used for rescans when importing new descriptors.
    ///
    /// Non-negative values are UNIX timestamps (in seconds); `0` scans from
    /// genesis.
    /// Negative values can be used to specify offsets from current UNIX
    /// timestamp (e.g., `-3600` to use `now - 1 hour`).
    pub rescan_timestamp: i64,
}

impl Settings {
    /// Initializing the global config first with default values and then with
    /// provided/overwritten environment variables. The explicit separator with
    /// double underscores is needed to correctly parse the nested config structure.
    ///
    /// The environment variables are prefixed with `SPOX_` and the nested
    /// fields are separated with double underscores.
    pub fn new(config_path: Option<impl AsRef<Path>>) -> Result<Self, SpoxConfigError> {
        let env = Environment::with_prefix(CONFIG_PREFIX)
            .prefix_separator("_")
            .separator("__");

        let mut cfg_builder = Config::builder();

        cfg_builder = cfg_builder.set_default("polling_interval", 30)?;
        cfg_builder = cfg_builder.set_default("bitcoin_rpc_timeout", 60 * 5)?;

        if let Some(path) = config_path {
            cfg_builder = cfg_builder.add_source(File::from(path.as_ref()));
        }
        cfg_builder = cfg_builder.add_source(env);

        let cfg = cfg_builder.build()?;

        let settings: Settings = cfg.try_deserialize()?;

        settings.validate()?;

        Ok(settings)
    }

    /// Perform validation on the configuration.
    fn validate(&self) -> Result<(), SpoxConfigError> {
        if self.polling_interval.is_zero() {
            return Err(SpoxConfigError::ZeroDurationForbidden("polling_interval"));
        }
        if self.bitcoin_rpc_timeout.is_zero() {
            return Err(SpoxConfigError::ZeroDurationForbidden(
                "bitcoin_rpc_timeout",
            ));
        }

        if self.registry_contract.is_some() && self.stacks.is_none() {
            return Err(SpoxConfigError::MissingStacksConfig);
        }

        if self.watch_pox_payouts && self.stacks.is_none() {
            return Err(SpoxConfigError::MissingStacksConfig);
        }

        if self.reward_claims.is_some() && self.stacks.is_none() {
            return Err(SpoxConfigError::MissingStacksConfig);
        }

        if let Some(ref wallet) = self.node_wallet
            && wallet.name.trim().is_empty()
        {
            return Err(SpoxConfigError::EmptyBitcoinWalletName);
        }

        Ok(())
    }
}

impl BitcoinCoreWalletConfig {
    /// Get the rescan timestamp to be used when importing descriptors:
    /// non-negative values of `rescan_timestamp` are treated as UNIX timestamps,
    /// negative values are treated as offsets from the current UNIX timestamp.
    pub fn get_rescan_timestamp(&self) -> Result<Timestamp, crate::error::Error> {
        if self.rescan_timestamp >= 0 {
            return Ok(Timestamp::Time(self.rescan_timestamp as u64));
        }

        let Ok(current_timestamp) = SystemTime::now().duration_since(UNIX_EPOCH) else {
            return Err(crate::error::Error::UnexpectedLocalTimestamp);
        };

        let current_timestamp = current_timestamp.as_secs();
        Ok(Timestamp::Time(
            current_timestamp.saturating_add_signed(self.rescan_timestamp),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use config::ConfigError;
    use config::FileFormat;
    use test_case::test_case;

    use super::*;
    use crate::testing::clear_env;
    use crate::testing::set_var;
    use crate::testing::signer_public_key;

    /// Helper function to quickly create a URL from a string in tests.
    fn parse_url(s: &str) -> url::Url {
        s.parse().unwrap()
    }

    /// This test checks that the default configuration values are loaded
    /// correctly from the default.toml file. The Stacks settings are excluded
    /// as they are covered by the [`default_config_toml_loads_with_environment`]
    /// test.
    // !! NOTE: This test needs to be updated if the default values in the
    // !! default.toml file are changed.
    #[test]
    fn default_config_toml_loads() {
        clear_env();

        let settings = Settings::new_from_default_config()
            .expect("Failed create settings from default config");

        assert_eq!(settings.emily_endpoint, parse_url("http://127.0.0.1:3031"));
        assert_eq!(
            settings.bitcoin_rpc_endpoint,
            parse_url("http://devnet:devnet@127.0.0.1:18443")
        );
        assert_eq!(settings.polling_interval, Duration::from_secs(30));
        assert_eq!(settings.bitcoin_rpc_timeout, Duration::from_mins(5));
        assert!(settings.registry_contract.is_none());
        assert!(settings.reward_claims.is_none());
        let stacks = settings.stacks.as_ref().unwrap();
        assert_eq!(stacks.rpc_endpoint, parse_url("http://127.0.0.1:20443"));
        assert_eq!(stacks.auth_token, "12345");

        // The demo deposit in the default config is a v1 deposit.
        let demo = settings.deposit.get("demo").unwrap();
        std::assert_matches!(demo.signers, DepositSigners::V1 { .. });
    }

    #[test]
    fn default_config_toml_loads_with_environment() {
        clear_env();

        set_var("SPOX_POLLING_INTERVAL", "31");

        let settings = Settings::new_from_default_config().unwrap();

        assert_eq!(settings.polling_interval, Duration::from_secs(31));
    }

    #[test_case("bitcoin_rpc_endpoint"; "bitcoin_rpc_endpoint")]
    #[test_case("emily_endpoint"; "emily_endpoint")]
    fn parsing_url_error(field: &str) {
        clear_env();

        set_var(format!("SPOX_{}", field.to_uppercase()), "not a url");

        std::assert_matches!(
            Settings::new_from_default_config(),
            Err(SpoxConfigError::ConfigError(_))
        );
    }

    #[test_case("polling_interval"; "polling interval")]
    #[test_case("bitcoin_rpc_timeout"; "bitcoin rpc timeout")]
    fn zero_values_for_nonzero_fields_fail_in_config(field: &str) {
        clear_env();

        set_var(format!("SPOX_{}", field.to_uppercase()), "0");

        Settings::new_from_default_config().expect_err("value for must be non zero");
    }

    #[test]
    fn parsing_registry_contract() {
        clear_env();

        let registry = "ST2SBXRBJJTH7GV5J93HJ62W2NRRQ46XYBK92Y039.registry";
        set_var("SPOX_REGISTRY_CONTRACT", registry);

        let settings = Settings::new_from_default_config().unwrap();

        assert_eq!(settings.registry_contract.unwrap().to_string(), registry);
    }

    #[test_case("not an address"; "not an address")]
    #[test_case("ST2SBXRBJJTH7GV5J93HJ62W2NRRQ46XYBK92Y039"; "not a contract")]
    fn parsing_registry_contract_fails(registry: &str) {
        clear_env();

        set_var("SPOX_REGISTRY_CONTRACT", registry);

        std::assert_matches!(
            Settings::new_from_default_config(),
            Err(SpoxConfigError::ConfigError(_))
        );
    }

    #[test_case(4933574768; "year 2126")]
    #[test_case(100; "100")]
    #[test_case(0; "0")]
    fn non_negative_timestamp(timestamp: u64) {
        clear_env();

        set_var("SPOX_NODE_WALLET__RESCAN_TIMESTAMP", timestamp.to_string());
        let config = Settings::new_from_default_config().unwrap();

        assert_eq!(
            config.node_wallet.unwrap().get_rescan_timestamp().unwrap(),
            Timestamp::Time(timestamp)
        );
    }

    #[test]
    fn negative_timestamp() {
        clear_env();

        set_var("SPOX_NODE_WALLET__RESCAN_TIMESTAMP", "-100");
        let config = Settings::new_from_default_config().unwrap();

        let Timestamp::Time(config_timestamp) =
            config.node_wallet.unwrap().get_rescan_timestamp().unwrap()
        else {
            panic!("wrong timestamp")
        };

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
            .saturating_sub(100);
        assert!(timestamp.abs_diff(config_timestamp) <= 2);
    }

    #[test]
    fn empty_wallet_name() {
        clear_env();

        set_var("SPOX_NODE_WALLET__NAME", "");

        std::assert_matches!(
            Settings::new_from_default_config(),
            Err(SpoxConfigError::EmptyBitcoinWalletName)
        );
    }

    /// Check that watching for PoX payouts is off unless it is enabled,
    /// and that it can be enabled with an environment variable.
    #[test]
    fn watch_pox_payouts_defaults_to_false() {
        clear_env();

        let settings = Settings::new_from_default_config().unwrap();
        assert!(!settings.watch_pox_payouts);

        set_var("SPOX_WATCH_POX_PAYOUTS", "true");
        let settings = Settings::new_from_default_config().unwrap();
        assert!(settings.watch_pox_payouts);
    }

    /// Check that watching for PoX payouts requires the stacks config,
    /// since we get the reward sets from a stacks node.
    #[test]
    fn watch_pox_payouts_requires_stacks_config() {
        clear_env();

        let mut settings = Settings::new_from_default_config().unwrap();
        settings.stacks = None;
        settings.watch_pox_payouts = false;
        settings.validate().unwrap();

        settings.watch_pox_payouts = true;
        std::assert_matches!(
            settings.validate(),
            Err(SpoxConfigError::MissingStacksConfig)
        );
    }

    #[test]
    fn reward_claims_requires_stacks_config() {
        clear_env();

        // Provide a complete [reward_claims] via env but clear stacks by using a
        // minimal config path is hard; instead set reward_claims fields and
        // rely on default.toml still having [stacks]. Use validate directly.
        let mut settings = Settings::new_from_default_config().unwrap();
        settings.stacks = None;
        settings.reward_claims = Some(RewardClaimsConfig {
            claims_contract: QualifiedContractIdentifier::parse(
                "ST2SBXRBJJTH7GV5J93HJ62W2NRRQ46XYBK92Y039.reward-claims",
            )
            .unwrap(),
            private_key: SecretKey::from_slice(&[0xa0; 32]).unwrap(),
        });

        std::assert_matches!(
            settings.validate(),
            Err(SpoxConfigError::MissingStacksConfig)
        );
    }

    #[test]
    fn reward_claims_stanza_loads() {
        clear_env();

        set_var(
            "SPOX_REWARD_CLAIMS__CLAIMS_CONTRACT",
            "ST2SBXRBJJTH7GV5J93HJ62W2NRRQ46XYBK92Y039.reward-claims",
        );

        set_var(
            "SPOX_REWARD_CLAIMS__PRIVATE_KEY",
            "0000000000000000000000000000000000000000000000000000000000000001",
        );

        let settings = Settings::new_from_default_config().unwrap();
        let claims = settings.reward_claims.unwrap();
        assert_eq!(
            claims.claims_contract.to_string(),
            "ST2SBXRBJJTH7GV5J93HJ62W2NRRQ46XYBK92Y039.reward-claims"
        );
        assert!(settings.stacks.is_some());
    }

    /// The fields of a `[deposit.<alias>]` stanza that don't depend on the
    /// deposit script version.
    const DEPOSIT_COMMON_FIELDS: &str = r#"
        recipient = "ST2FQWJMF9CGPW34ZWK8FEPNK072NEV1VKRNBBMJ9"
        max_fee = 5000
        lock_time = 100
        reclaim_script = "7551"
    "#;

    /// Deserialize a single `[deposit.<alias>]` stanza from TOML, going
    /// through the same serde path as the full config.
    fn parse_deposit_config(toml: &str) -> Result<MonitoredDepositConfig, ConfigError> {
        let toml = format!("{toml}\n{DEPOSIT_COMMON_FIELDS}");
        Config::builder()
            .add_source(File::from_str(&toml, FileFormat::Toml))
            .build()?
            .try_deserialize()
    }

    /// Return a raw deposit config with the given signer fields, and valid
    /// values for everything else.
    fn raw_deposit_config(
        signers_xonly: Option<XOnlyPublicKey>,
        signer_public_keys: Option<Vec<PublicKey>>,
        signatures_required: Option<u16>,
    ) -> RawMonitoredDepositConfig {
        RawMonitoredDepositConfig {
            signers_xonly,
            signer_public_keys,
            signatures_required,
            recipient: PrincipalData::parse("ST2FQWJMF9CGPW34ZWK8FEPNK072NEV1VKRNBBMJ9").unwrap(),
            max_fee: 5000,
            lock_time: 100,
            reclaim_script: ScriptBuf::from_hex("7551").unwrap(),
        }
    }

    /// Check that a deposit stanza with `signers_xonly` loads as a v1
    /// deposit, so existing configs keep working.
    #[test]
    fn v1_deposit_stanza_loads() {
        let signers_xonly = signer_public_key(1).x_only_public_key().0;
        let toml = format!(r#"signers_xonly = "{signers_xonly}""#);

        let config = parse_deposit_config(&toml).unwrap();

        let DepositSigners::V1 { signers_xonly: actual } = config.signers else {
            panic!("expected a v1 deposit, got {:?}", config.signers);
        };
        assert_eq!(actual, signers_xonly);
        assert_eq!(config.max_fee, 5000);
        assert_eq!(config.lock_time, 100);
    }

    /// Check that a deposit stanza with `signer_public_keys` and
    /// `signatures_required` loads as a v2 deposit, and that the key set
    /// uses the derived signing keys rather than the configured keys.
    #[test]
    fn v2_deposit_stanza_loads() {
        let public_keys = [
            signer_public_key(1),
            signer_public_key(2),
            signer_public_key(3),
        ];
        let toml = format!(
            r#"
            signer_public_keys = ["{}", "{}", "{}"]
            signatures_required = 2
            "#,
            public_keys[0], public_keys[1], public_keys[2],
        );

        let config = parse_deposit_config(&toml).unwrap();

        let DepositSigners::V2 { signer_key_set } = config.signers else {
            panic!("expected a v2 deposit, got {:?}", config.signers);
        };
        let expected_key_set = SignerKeySet::derive(public_keys, 2).unwrap();
        assert_eq!(signer_key_set, expected_key_set);

        // The derived signing keys are not the configured keys.
        let configured_xonly_keys: BTreeSet<XOnlyPublicKey> = public_keys
            .iter()
            .map(|key| key.x_only_public_key().0)
            .collect();
        assert!(
            signer_key_set
                .public_keys()
                .is_disjoint(&configured_xonly_keys)
        );
        assert_eq!(config.max_fee, 5000);
        assert_eq!(config.lock_time, 100);
    }

    /// A comma-separated environment override loads the same v2 key set
    /// as the TOML list.
    #[test]
    fn v2_signer_keys_load_from_environment() {
        let public_keys = [signer_public_key(1), signer_public_key(2)];
        let env_key = "V2_KEYS_TEST_SIGNER_PUBLIC_KEYS";
        set_var(env_key, format!("{}, {}", public_keys[0], public_keys[1]));
        let toml = format!("signatures_required = 2\n{DEPOSIT_COMMON_FIELDS}");
        let config: MonitoredDepositConfig = Config::builder()
            .add_source(File::from_str(&toml, FileFormat::Toml))
            .add_source(Environment::with_prefix("V2_KEYS_TEST").prefix_separator("_"))
            .build()
            .unwrap()
            .try_deserialize()
            .unwrap();
        unsafe { std::env::remove_var(env_key) };

        let DepositSigners::V2 { signer_key_set } = config.signers else {
            panic!("expected a v2 deposit");
        };
        assert_eq!(
            signer_key_set,
            SignerKeySet::derive(public_keys, 2).unwrap()
        );
    }

    /// Check that an invalid set of signer fields in a deposit stanza
    /// fails to load the config, and that it fails because of our
    /// validation.
    #[test]
    fn invalid_deposit_stanza_fails_to_load() {
        let public_key = signer_public_key(1);
        let toml = format!(
            r#"
            signers_xonly = "{}"
            signer_public_keys = ["{public_key}"]
            signatures_required = 1
            "#,
            public_key.x_only_public_key().0,
        );

        let error = parse_deposit_config(&toml).unwrap_err();

        let expected_message = SpoxConfigError::InvalidDepositSigners.to_string();
        assert!(error.to_string().contains(&expected_message), "{error}");
    }

    /// Check that we reject every combination of signer fields other than
    /// exactly the v1 field or exactly both v2 fields.
    #[test_case(true, true, true; "v1 and v2 fields")]
    #[test_case(true, true, false; "v1 field and v2 keys")]
    #[test_case(true, false, true; "v1 field and v2 threshold")]
    #[test_case(false, true, false; "v2 keys without threshold")]
    #[test_case(false, false, true; "v2 threshold without keys")]
    #[test_case(false, false, false; "no signer fields")]
    fn mismatched_deposit_signer_fields_are_rejected(
        has_signers_xonly: bool,
        has_signer_public_keys: bool,
        has_signatures_required: bool,
    ) {
        let public_key = signer_public_key(1);
        let raw = raw_deposit_config(
            has_signers_xonly.then(|| public_key.x_only_public_key().0),
            has_signer_public_keys.then(|| vec![public_key]),
            has_signatures_required.then_some(1),
        );

        let result = MonitoredDepositConfig::try_from(raw);

        std::assert_matches!(result, Err(SpoxConfigError::InvalidDepositSigners));
    }

    /// Check that we reject a v2 deposit that lists the same signer public
    /// key twice, even though the remaining keys would satisfy the
    /// threshold after deduplication.
    #[test]
    fn duplicate_signer_public_keys_are_rejected() {
        let duplicate = signer_public_key(1);
        let public_keys = vec![duplicate, signer_public_key(2), duplicate];

        // Without our check, these keys would quietly become a 2-of-2.
        SignerKeySet::derive(public_keys.clone(), 2).unwrap();

        let raw = raw_deposit_config(None, Some(public_keys), Some(2));
        let result = MonitoredDepositConfig::try_from(raw);

        std::assert_matches!(
            result,
            Err(SpoxConfigError::DuplicateSignerPublicKey(key)) if key == duplicate
        );
    }

    /// Check both sides of the bounds on the v2 signer key set: the
    /// threshold is between 1 and the number of keys, and there are at
    /// most `sbtc::MAX_SIGNERS` keys.
    #[test_case(3, 0, false; "zero threshold")]
    #[test_case(3, 1, true; "threshold of one")]
    #[test_case(3, 3, true; "threshold equal to key count")]
    #[test_case(3, 4, false; "threshold above key count")]
    #[test_case(0, 1, false; "no keys")]
    #[test_case(sbtc::MAX_SIGNERS as u8, 1, true; "max signers")]
    #[test_case(sbtc::MAX_SIGNERS as u8 + 1, 1, false; "too many signers")]
    fn v2_signer_key_set_bounds(key_count: u8, signatures_required: u16, is_valid: bool) {
        // Seeds start at 1 because the all-zero secret key is invalid.
        let public_keys: Vec<PublicKey> = (1..=key_count).map(signer_public_key).collect();
        let raw = raw_deposit_config(None, Some(public_keys), Some(signatures_required));

        let result = MonitoredDepositConfig::try_from(raw);

        if is_valid {
            let config = result.unwrap();
            std::assert_matches!(config.signers, DepositSigners::V2 { .. });
        } else {
            std::assert_matches!(result, Err(SpoxConfigError::InvalidSignerKeySet(_)));
        }
    }
}
