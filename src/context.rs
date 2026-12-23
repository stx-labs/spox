//! Application context

use std::sync::Arc;

use emily_client::apis::configuration::Configuration as EmilyConfig;

use crate::bitcoin::node::BitcoinCoreClient;
use crate::config::Settings;
use crate::error::Error;
use crate::stacks::node::StacksClient;
use crate::stacks::registry::DepositAddressRegistry;
use crate::stacks::wallet::StacksWallet;
use crate::storage::memory::SharedStore;
use crate::storage::memory::Store;

/// Application context
#[derive(Clone)]
pub struct Context {
    bitcoin_client: BitcoinCoreClient,
    emily_config: Arc<EmilyConfig>,
    storage: SharedStore,
    settings: Arc<Settings>,
    registry: Option<Arc<DepositAddressRegistry>>,
    /// The client used to find PoX payout deposits. This is `None` if
    /// `watch_pox_payouts` is disabled.
    pox_payout_client: Option<StacksClient>,
}

impl TryFrom<&Settings> for Context {
    type Error = Error;

    fn try_from(value: &Settings) -> Result<Self, Self::Error> {
        let bitcoin_client = BitcoinCoreClient::from_config(
            &value.bitcoin_rpc_endpoint,
            value.node_wallet.as_ref().map(|w| w.name.as_str()),
            value.bitcoin_rpc_timeout,
        )?;
        let emily_config = EmilyConfig {
            base_path: value
                .emily_endpoint
                .to_string()
                .trim_end_matches('/')
                .to_string(),
            ..Default::default()
        };
        let registry = value
            .registry_contract
            .clone()
            .map(|registry_contract| {
                StacksClient::try_from(value)
                    .map(|client| Arc::new(DepositAddressRegistry::new(registry_contract, client)))
            })
            .transpose()?;
        let pox_payout_client = value
            .watch_pox_payouts
            .then(|| StacksClient::try_from(value))
            .transpose()?;

        Ok(Self {
            bitcoin_client,
            emily_config: Arc::new(emily_config),
            storage: Store::new_shared(),
            settings: Arc::new(value.clone()),
            registry,
            pox_payout_client,
        })
    }
}

impl Context {
    /// Construct a Stacks wallet given the information in the config.
    ///
    /// # Note
    ///
    /// This function reaches out to the stacks node to get the current
    /// chain ID.
    pub async fn wallet(&self) -> Result<StacksWallet, Error> {
        let config = &self.settings;
        let Some(claims) = config.reward_claims.as_ref() else {
            return Err(Error::MissingRewardClaimsConfig);
        };
        let Some(stacks) = config.stacks.as_ref() else {
            return Err(Error::MissingStacksConfig);
        };

        // Let's go and get the current chain id.
        let client = StacksClient::new(stacks.rpc_endpoint.clone(), &stacks.auth_token)?;
        let info = client.get_node_info().await?;
        Ok(StacksWallet::new(claims.private_key, info.chain_id, 0))
    }

    /// Get a reference to the Bitcoin client
    pub fn bitcoin_client(&self) -> &BitcoinCoreClient {
        &self.bitcoin_client
    }

    /// Get a reference to the Emily config
    pub fn emily_config(&self) -> &EmilyConfig {
        &self.emily_config
    }

    /// Get a reference to the storage
    pub fn storage(&self) -> SharedStore {
        self.storage.clone()
    }

    /// Get a reference to the config
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Get a reference to the registry
    pub fn registry(&self) -> Option<&DepositAddressRegistry> {
        self.registry.as_deref()
    }

    /// Get a reference to the client used to find PoX payout deposits, or
    /// `None` if we are not watching for PoX payouts.
    pub fn pox_payout_client(&self) -> Option<&StacksClient> {
        self.pox_payout_client.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Check that we only have a client for PoX payouts when watching for
    /// them is enabled.
    #[test]
    fn pox_payout_client_follows_the_config() {
        crate::testing::clear_env();
        let mut settings = Settings::new_from_default_config().unwrap();

        settings.watch_pox_payouts = false;
        let context = Context::try_from(&settings).unwrap();
        assert!(context.pox_payout_client().is_none());

        settings.watch_pox_payouts = true;
        let context = Context::try_from(&settings).unwrap();
        assert!(context.pox_payout_client().is_some());
    }

    /// Check that an auth token that we cannot send to the Stacks node is
    /// an error at startup when watching for PoX payouts.
    #[test]
    fn pox_payouts_reject_an_invalid_auth_token() {
        crate::testing::clear_env();
        let mut settings = Settings::new_from_default_config().unwrap();
        settings.registry_contract = None;
        settings.watch_pox_payouts = true;
        settings.stacks.as_mut().unwrap().auth_token = "not\na header value".to_string();

        let result = Context::try_from(&settings);

        std::assert_matches!(result.err(), Some(Error::InvalidStacksAuthToken(_)));
    }
}
