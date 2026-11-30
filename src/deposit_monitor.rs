//! Module to monitor for pending deposits

use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::str::FromStr as _;

use bitcoin::BlockHash;
use bitcoin::ScriptBuf;
use bitcoin::Txid;
use bitcoin::hex::DisplayHex as _;
use clarity::codec::StacksMessageCodec as _;
use clarity::vm::types::PrincipalData;
use emily_client::apis::deposit_api;
use emily_client::models::CreateDepositRequestBody;
use lru::LruCache;
use tokio::sync::mpsc;

use crate::bitcoin::BlockRef;
use crate::bitcoin::Utxo;
use crate::bitcoin::wallet::import_descriptors;
use crate::config::Settings;
use crate::context::Context;
use crate::error::Error;
use crate::pox_payouts::PoxPayoutWatcher;
use crate::stacks::node::StacksClient;
use crate::stacks::registry::GET_ADDRESSES_MAX_IDS;
use crate::storage::Storage as _;
use crate::storage::model::MonitoredDeposit;
use crate::storage::model::VersionedDepositScriptInputs;
use crate::storage::model::as_principal_data;

/// Deposit monitor
pub struct DepositMonitor {
    context: Context,
    tx_hex_cache: LruCache<(Txid, BlockHash), String>,
    created_deposits: LruCache<(Txid, u32), ()>,
}

// TODO: make cache size configurable
// As for now numbers are chosen to keep cache size around 4MB
const TX_HEX_CACHE_SIZE: NonZeroUsize =
    NonZeroUsize::new(8_000).expect("Cache size must be non-zero");

/// How many created deposits to keep track of. This should keep the max memory
/// usage below 10MB.
const CREATED_DEPOSITS_CACHE_SIZE: NonZeroUsize =
    NonZeroUsize::new(100_000).expect("Cache size must be non-zero");

impl DepositMonitor {
    /// Creates a new `DepositMonitor`
    pub fn new(context: Context) -> Self {
        Self {
            context,
            tx_hex_cache: LruCache::new(TX_HEX_CACHE_SIZE),
            created_deposits: LruCache::new(CREATED_DEPOSITS_CACHE_SIZE),
        }
    }

    /// Process a `Utxo` to get a create deposit request for Emily
    pub fn get_deposit_from_utxo(
        &mut self,
        utxo: &Utxo,
        chain_tip: &BlockRef,
    ) -> Result<CreateDepositRequestBody, Error> {
        let monitored_deposit = self
            .context
            .storage()
            .get_by_script(&utxo.script_pub_key)?
            .ok_or_else(|| Error::MissingMonitoredDeposit(utxo.script_pub_key.clone()))?;

        let unlocking_time =
            utxo.block_height + (monitored_deposit.reclaim_script_inputs.lock_time() as u64);
        if unlocking_time <= chain_tip.block_height {
            return Err(Error::DepositExpired);
        }

        let bitcoin_client = self.context.bitcoin_client();

        let block_hash = bitcoin_client.get_block_hash(utxo.block_height)?;

        let tx_hex = self
            .tx_hex_cache
            .try_get_or_insert((utxo.txid, block_hash), || {
                bitcoin_client.get_raw_transaction_hex(&utxo.txid, &block_hash)
            })?
            .clone();

        create_deposit_request_body(&monitored_deposit, utxo, tx_hex)
    }

    fn get_utxos(
        &self,
        script_pubkeys: &[ScriptBuf],
        chain_tip: &BlockRef,
    ) -> Result<Vec<Utxo>, Error> {
        let bitcoin = self.context.bitcoin_client();
        if self.context.settings().node_wallet.is_none() {
            if bitcoin.scan_tx_out_set_scanning()? {
                tracing::warn!(
                    "scan already in progress, attempting a new one will fail; skipping fetching utxos"
                );
                return Err(Error::ScanAlreadyInProgress);
            }

            // TODO: batch the scan_tx_out_set call
            return bitcoin
                .scan_tx_out_set(script_pubkeys)
                .inspect_err(|error| {
                    if matches!(error, Error::ScanAlreadyInProgress) {
                        tracing::warn!(
                            "scan didn't finish in time, consider increasing the rpc timeout"
                        )
                    }
                });
        }

        let watched_script_pubkeys: HashSet<&ScriptBuf> = script_pubkeys.iter().collect();

        let utxos = bitcoin
            .list_unspent()?
            .into_iter()
            .filter_map(|unspent| {
                if !watched_script_pubkeys.contains(&unspent.script_pub_key) {
                    return None;
                }
                // Note that if a new block is observed between when we fetched
                // the chain tip and the UTXOs, this computation may be off by
                // one block: this is fine, we will fail to find the transaction
                // in the expected block and try again at the next block.
                // 1 confirmation means the UTXO is confirmed on chain tip.
                let block_height = chain_tip
                    .block_height
                    .saturating_sub(unspent.confirmations.saturating_sub(1) as u64);

                Some(Utxo {
                    txid: unspent.txid,
                    vout: unspent.vout,
                    script_pub_key: unspent.script_pub_key,
                    amount: unspent.amount,
                    block_height,
                })
            })
            .collect();

        Ok(utxos)
    }

    /// Check pending deposits confirmed to the monitored addresses
    pub fn get_pending_deposits(
        &mut self,
        chain_tip: &BlockRef,
    ) -> Result<Vec<CreateDepositRequestBody>, Error> {
        let script_pubkeys = self.context.storage().get_scripts()?;
        if script_pubkeys.is_empty() {
            return Ok(Vec::new());
        }
        let utxos = self.get_utxos(&script_pubkeys, chain_tip)?;

        let create_deposits = utxos
            .iter()
            .filter_map(|utxo| {
                // Emily will nop for duplicates, still we try avoiding wasting
                // time for deposits we already created in this session.
                if self.created_deposits.get(&(utxo.txid, utxo.vout)).is_some() {
                    return None;
                }

                self.get_deposit_from_utxo(utxo, chain_tip)
                    .inspect_err(|error| match error {
                        Error::DepositExpired => tracing::info!(
                            %error,
                            txid = %utxo.txid,
                            vout = %utxo.vout,
                            block_height = %utxo.block_height,
                            "deposit is expired; skipping utxo"
                        ),
                        _ => tracing::warn!(
                            %error,
                            txid = %utxo.txid,
                            vout = %utxo.vout,
                            block_height = %utxo.block_height,
                            "failed to get deposit from utxo; skipping utxo"
                        ),
                    })
                    .ok()
            })
            .collect();

        Ok(create_deposits)
    }

    /// Mark a deposit as (locally) created
    pub fn deposit_created(&mut self, bitcoin_txid: &str, bitcoin_tx_output_index: u32) {
        match Txid::from_str(bitcoin_txid) {
            Ok(txid) => {
                self.created_deposits
                    .put((txid, bitcoin_tx_output_index), ());
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    txid = %bitcoin_txid,
                    vout = %bitcoin_tx_output_index,
                    "failed to parse transaction id"
                );
            }
        };
    }
}

/// Construct the request body for creating the deposit in `utxo` in
/// Emily.
///
/// v1 deposit scripts encode the recipient and max fee in the script
/// itself, so we leave those fields unset and Emily ignores them. v2
/// deposit scripts only commit to a hash of those values, so Emily needs
/// them alongside the deposit script. The recipient is hex-encoded using
/// its Stacks consensus serialization.
fn create_deposit_request_body(
    monitored_deposit: &MonitoredDeposit,
    utxo: &Utxo,
    transaction_hex: String,
) -> Result<CreateDepositRequestBody, Error> {
    let (recipient, max_fee) = match &monitored_deposit.deposit_script_inputs {
        VersionedDepositScriptInputs::V1(_) => (None, None),
        VersionedDepositScriptInputs::V2(inputs) => {
            // The sbtc crate uses a different version of the clarity
            // crate, so we convert the recipient to our version before
            // serializing it.
            let recipient: PrincipalData = as_principal_data(&inputs.recipient)?;
            let recipient_hex = recipient.serialize_to_vec().to_lower_hex_string();
            (Some(Some(recipient_hex)), Some(Some(inputs.max_fee)))
        }
    };

    Ok(CreateDepositRequestBody {
        bitcoin_tx_output_index: utxo.vout,
        bitcoin_txid: utxo.txid.to_string(),
        deposit_script: monitored_deposit
            .deposit_script_inputs
            .deposit_script()
            .to_hex_string(),
        max_fee,
        recipient,
        reclaim_script: monitored_deposit
            .reclaim_script_inputs
            .reclaim_script()
            .to_hex_string(),
        transaction_hex,
    })
}

/// The loop for processing monitored deposits whenever a new Bitcoin block
/// is detected.
///
/// If `watch_pox_payouts` is enabled, we also update the monitored PoX
/// payout deposits on every block.
///
/// # Notes
///
/// If we cannot set up watching for PoX payouts, we log an error and keep
/// processing the other monitored deposits. Returning instead would not
/// stop spox while the reward claims process is still running.
pub async fn process_monitored_deposits(mut rx: mpsc::Receiver<BlockRef>, context: Context) {
    let mut deposit_monitor = DepositMonitor::new(context.clone());

    let mut maybe_pox_payout_watcher = None;
    if context.settings().watch_pox_payouts {
        maybe_pox_payout_watcher = new_pox_payout_watcher(context.settings())
            .await
            .inspect_err(|error| {
                tracing::error!(
                    %error,
                    "failed to set up watching for PoX payouts; not watching for them"
                );
            })
            .ok();
    }

    while let Some(chain_tip) = rx.recv().await {
        if let Err(error) = update_from_registry(&context).await {
            tracing::warn!(%error, "error updating from address registry");
        }

        if let Some(pox_payout_watcher) = maybe_pox_payout_watcher.as_mut()
            && let Err(error) = pox_payout_watcher.update(&context.storage()).await
        {
            tracing::warn!(%error, "error updating the PoX payout deposits");
        }

        if let Err(error) = update_wallet(&context) {
            tracing::warn!(%error, "error updating the wallet");
        }

        if let Err(error) =
            fetch_and_create_deposits(&context, &mut deposit_monitor, &chain_tip).await
        {
            tracing::warn!(%error, "error processing pending deposits");
        }
    }
}

/// Create the watcher for PoX payouts that uses the Stacks node in the
/// config.
///
/// This reaches out to the Stacks node, and fails if we cannot create the
/// Stacks client, the node is unreachable, or it does not know about
/// PoX-5.
async fn new_pox_payout_watcher(settings: &Settings) -> Result<PoxPayoutWatcher, Error> {
    let client = StacksClient::try_from(settings)?;
    let pox_info = client.get_pox_info().await?;
    PoxPayoutWatcher::new(client, &pox_info)
}

async fn update_from_registry(context: &Context) -> Result<(), Error> {
    let Some(registry) = context.registry() else {
        return Ok(());
    };
    let store = context.storage();

    let last_next_id = store.get_last_next_address_id()?;
    let registry_next_id = registry.get_next_address_id().await?;

    if last_next_id >= registry_next_id {
        return Ok(());
    }

    // TODO: limit the amount of work per single function invocation
    for start in (last_next_id..registry_next_id).step_by(GET_ADDRESSES_MAX_IDS as usize) {
        let end = start
            .saturating_add(GET_ADDRESSES_MAX_IDS as u64)
            .min(registry_next_id);
        let ids: Vec<u64> = (start..end).collect();
        let deposit_addresses = registry.get_addresses(&ids).await?;

        let deposit_addresses_ids: Vec<u64> = deposit_addresses.iter().map(|v| v.id).collect();
        if ids != deposit_addresses_ids {
            return Err(Error::MismatchingRawAddressIds);
        }

        for raw_deposit_address in deposit_addresses {
            let address_id = raw_deposit_address.id;
            match raw_deposit_address.try_into() {
                Ok(deposit_address) => {
                    store.add(deposit_address)?;
                    tracing::info!(address_id, "added new address from registry");
                }
                Err(Error::MissingAddressScripts) => {
                    tracing::debug!(address_id, "skipping empty address id");
                }
                Err(error) => tracing::warn!(
                    %error,
                    address_id,
                    "cannot parse deposit address"
                ),
            };
            store.set_last_next_address_id(address_id.saturating_add(1))?;
        }
    }

    Ok(())
}

fn update_wallet(context: &Context) -> Result<(), Error> {
    let Some(ref wallet) = context.settings().node_wallet else {
        return Ok(());
    };

    let script_pubkeys = context.storage().get_scripts()?;
    if script_pubkeys.is_empty() {
        return Ok(());
    }

    let timestamp = wallet.get_rescan_timestamp()?;

    import_descriptors(context.bitcoin_client(), &script_pubkeys, timestamp)
}

async fn fetch_and_create_deposits(
    context: &Context,
    deposit_monitor: &mut DepositMonitor,
    chain_tip: &BlockRef,
) -> Result<(), Error> {
    let emily_config = context.emily_config();

    let deposits = deposit_monitor.get_pending_deposits(chain_tip)?;

    tracing::debug!(count = deposits.len(), "fetched pending deposits");
    if deposits.is_empty() {
        return Ok(());
    }

    for deposit in deposits {
        if let Err(error) = deposit_api::create_deposit(emily_config, deposit.clone()).await {
            tracing::warn!(
                %error,
                txid = %deposit.bitcoin_txid,
                vout = %deposit.bitcoin_tx_output_index,
                "cannot create deposit in emily"
            );
        } else {
            tracing::info!(
                txid = %deposit.bitcoin_txid,
                vout = %deposit.bitcoin_tx_output_index,
                "created deposit in emily"
            );
            deposit_monitor.deposit_created(&deposit.bitcoin_txid, deposit.bitcoin_tx_output_index);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use bitcoin::Amount;
    use bitcoin::OutPoint;
    use bitcoin::Transaction;
    use bitcoin::TxIn;
    use bitcoin::TxOut;
    use bitcoin::consensus::encode::serialize_hex;
    use bitcoin::hex::FromHex as _;
    use sbtc::SignerKeySet;
    use sbtc::deposits::CreateDepositRequest;
    use sbtc::deposits::DepositScriptVersion;
    use secp256k1::PublicKey;
    use secp256k1::SECP256K1;
    use secp256k1::SecretKey;
    use test_case::test_case;

    use super::*;
    use crate::config::DepositSigners;
    use crate::config::MonitoredDepositConfig;

    /// Return a deterministic compressed public key for tests.
    fn signer_public_key(seed: u8) -> PublicKey {
        let secret_key = SecretKey::from_slice(&[seed; 32]).unwrap();
        PublicKey::from_secret_key(SECP256K1, &secret_key)
    }

    /// Check that the request body we send to Emily passes the same
    /// validation that Emily and the signers run, for both deposit script
    /// versions, and that only v2 requests carry the recipient and max fee.
    #[test_case(DepositScriptVersion::V1; "v1")]
    #[test_case(DepositScriptVersion::V2; "v2")]
    fn deposit_request_body_passes_sbtc_validation(version: DepositScriptVersion) {
        let signers = match version {
            DepositScriptVersion::V1 => DepositSigners::V1 {
                signers_xonly: signer_public_key(1).x_only_public_key().0,
            },
            DepositScriptVersion::V2 => {
                let public_keys = [
                    signer_public_key(1),
                    signer_public_key(2),
                    signer_public_key(3),
                ];
                DepositSigners::V2 {
                    signer_key_set: SignerKeySet::derive(public_keys, 2).unwrap(),
                }
            }
        };
        let recipient = PrincipalData::parse("ST2FQWJMF9CGPW34ZWK8FEPNK072NEV1VKRNBBMJ9").unwrap();
        let config = MonitoredDepositConfig {
            signers,
            recipient: recipient.clone(),
            max_fee: 5000,
            lock_time: 100,
            reclaim_script: ScriptBuf::from_hex("7551").unwrap(), // OP_DROP OP_TRUE
        };
        let monitored_deposit =
            MonitoredDeposit::try_from((&"alias".to_string(), &config)).unwrap();

        // The input doesn't matter for validation, but a transaction with
        // no inputs has an ambiguous serialization.
        let tx = Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![TxIn::default()],
            output: vec![TxOut {
                value: Amount::from_sat(100_000),
                script_pubkey: monitored_deposit.to_script_pubkey(),
            }],
        };
        let utxo = Utxo {
            txid: tx.compute_txid(),
            vout: 0,
            script_pub_key: monitored_deposit.to_script_pubkey(),
            amount: Amount::from_sat(100_000),
            block_height: 100,
        };

        let body =
            create_deposit_request_body(&monitored_deposit, &utxo, serialize_hex(&tx)).unwrap();

        match version {
            DepositScriptVersion::V1 => {
                assert_eq!(body.recipient, None);
                assert_eq!(body.max_fee, None);
            }
            DepositScriptVersion::V2 => {
                std::assert_matches!(body.recipient, Some(Some(_)));
                assert_eq!(body.max_fee, Some(Some(5000)));
            }
        }

        // Now decode the body the way Emily does: the recipient is the
        // hex-encoded consensus serialization of the principal.
        let maybe_recipient = body.recipient.flatten().map(|recipient_hex| {
            let bytes = Vec::<u8>::from_hex(&recipient_hex).unwrap();
            let recipient = PrincipalData::consensus_deserialize(&mut bytes.as_slice()).unwrap();
            as_principal_data(&recipient).unwrap()
        });
        let request = CreateDepositRequest {
            outpoint: OutPoint::new(
                Txid::from_str(&body.bitcoin_txid).unwrap(),
                body.bitcoin_tx_output_index,
            ),
            reclaim_script: ScriptBuf::from_hex(&body.reclaim_script).unwrap(),
            deposit_script: ScriptBuf::from_hex(&body.deposit_script).unwrap(),
            recipient: maybe_recipient,
            max_fee: body.max_fee.flatten(),
        };

        let deposit_info = request.validate_tx(&tx, false).unwrap();

        let actual_recipient: PrincipalData = as_principal_data(&deposit_info.recipient).unwrap();
        assert_eq!(deposit_info.version(), version);
        assert_eq!(actual_recipient, recipient);
        assert_eq!(deposit_info.max_fee, 5000);
        assert_eq!(deposit_info.outpoint, OutPoint::new(utxo.txid, utxo.vout));
        assert_eq!(deposit_info.amount, 100_000);
    }

    /// Check that an auth token that we cannot send to the Stacks node is
    /// an error when creating the PoX payout watcher.
    #[tokio::test]
    async fn new_pox_payout_watcher_rejects_an_invalid_auth_token() {
        crate::testing::clear_env();
        let mut settings = Settings::new_from_default_config().unwrap();
        settings.stacks.as_mut().unwrap().auth_token = "not\na header value".to_string();

        let result = new_pox_payout_watcher(&settings).await;

        std::assert_matches!(result, Err(Error::InvalidStacksAuthToken(_)));
    }

    /// Check that we create a PoX payout watcher when the Stacks node
    /// knows about PoX-5.
    #[tokio::test]
    async fn new_pox_payout_watcher_reads_pox_5_from_the_node() {
        let mut server = mockito::Server::new_async().await;
        let body = serde_json::json!({
            "first_burnchain_block_height": 0,
            "reward_cycle_length": 10,
            "prepare_phase_block_length": 3,
            "current_cycle": { "id": 5 },
            "epochs": [{ "epoch_id": "Epoch40", "start_height": 0 }],
            "pox_5_sbtc_registry_contract": "ST000000000000000000002AMW42H.sbtc-registry",
            "contract_versions": [{
                "contract_id": "ST000000000000000000002AMW42H.pox-5",
                "activation_burnchain_block_height": 41,
                "first_reward_cycle_id": 5,
            }],
        });
        let pox_mock = server
            .mock("GET", "/v2/pox")
            .with_body(body.to_string())
            .expect(1)
            .create_async()
            .await;

        crate::testing::clear_env();
        let mut settings = Settings::new_from_default_config().unwrap();
        settings.stacks.as_mut().unwrap().rpc_endpoint = server.url().parse().unwrap();

        new_pox_payout_watcher(&settings).await.unwrap();

        pox_mock.assert_async().await;
    }
}
