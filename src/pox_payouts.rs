//! Watching for the PoX payouts that Stacks miners send to the sBTC
//! deposit address of each PoX-5 reward cycle.
//!
//! In PoX-5, the reward set of each reward cycle has a single sBTC deposit
//! address, and Stacks miners pay it with their block commits during the
//! reward cycle. Stacks Core computes the reward set of reward cycle `N`
//! in the prepare phase at the end of reward cycle `N - 1`, and builds the
//! sBTC deposit address from the signer data in the `sbtc-registry`
//! contract at that point [1-2].
//!
//! [1]: <https://github.com/stacks-network/stacks-core/blob/4.1.1/stackslib/src/chainstate/nakamoto/signer_set.rs#L1061-L1181>
//! [2]: <https://github.com/stacks-network/stacks-core/blob/4.1.1/stackslib/src/chainstate/nakamoto/signer_set.rs#L772-L805>

use std::collections::BTreeMap;

use bitcoin::PublicKey;
use bitcoin::ScriptBuf;
use bitcoin::XOnlyPublicKey;
use bitcoin::opcodes::all::OP_RETURN;
use blockstack_lib::core::POX_5_SBTC_DEPOSIT_MAX_FEE_SATS;
use clarity::vm::types::PrincipalData;
use clarity::vm::types::QualifiedContractIdentifier;
use sbtc::SignerKeySet;
use sbtc::deposits::DepositScriptInputs;
use sbtc::deposits::DepositScriptInputsV2;
use sbtc::deposits::DepositScriptVersion;
use sbtc::deposits::ReclaimScriptInputs;

use crate::error::Error;
use crate::stacks::node::PoxContract;
use crate::stacks::node::PoxEpoch;
use crate::stacks::node::PoxInfo;
use crate::stacks::node::RewardCycle;
use crate::stacks::node::SignerSetInfo;
use crate::stacks::node::StacksClient;
use crate::storage::Storage as _;
use crate::storage::memory::SharedStore;
use crate::storage::model::MonitoredDeposit;
use crate::storage::model::MonitoredDepositSource;
use crate::storage::model::VersionedDepositScriptInputs;
use crate::storage::model::as_principal_data;

/// The relative lock time, in bitcoin blocks, of the reclaim script of
/// PoX-5 payout deposits. Stacks Core uses `u16::MAX` [1].
///
/// [1]: <https://github.com/stacks-network/stacks-core/blob/4.1.1/stackslib/src/chainstate/stacks/sbtc.rs#L115-L137>
const POX_5_RECLAIM_LOCK_TIME: u32 = 0xFFFF;

/// The epoch from which the reward sets that Stacks Core computes use a v2
/// deposit script locked by the signer set, instead of a v1 deposit script
/// locked by the signers' aggregate key.
const V2_PAYOUT_EPOCH_ID: &str = "Epoch41";

/// Return the deposit script version of the PoX-5 payout deposit of a
/// reward set that Stacks Core computed at the given bitcoin block height.
///
/// Stacks Core picks the version from the epoch of the block that computes
/// the reward set [1]: v1 in epoch 4.0, and v2 from epoch 4.1 on. So the
/// reward cycle in which epoch 4.1 activates usually still uses v1.
///
/// [1]: <https://github.com/stacks-network/stacks-core/blob/4.1.1/stackslib/src/chainstate/nakamoto/signer_set.rs#L772-L777>
fn payout_deposit_version(epochs: &[PoxEpoch], bitcoin_block_height: u64) -> DepositScriptVersion {
    let is_v2 = epochs.iter().any(|epoch| {
        epoch.epoch_id == V2_PAYOUT_EPOCH_ID && epoch.start_height <= bitcoin_block_height
    });

    if is_v2 {
        DepositScriptVersion::V2
    } else {
        DepositScriptVersion::V1
    }
}

/// Rebuild the PoX-5 payout deposit of a reward cycle from the signer data
/// that Stacks Core read from the `sbtc-registry` contract when it
/// computed the reward set. The recipient, max fee, and reclaim script are
/// the ones that Stacks Core uses [1].
///
/// [1]: <https://github.com/stacks-network/stacks-core/blob/4.1.1/stackslib/src/chainstate/nakamoto/signer_set.rs#L772-L805>
fn pox_payout_deposit(
    reward_cycle: RewardCycle,
    pox_5_contract: &QualifiedContractIdentifier,
    version: DepositScriptVersion,
    signer_data: SignerSetInfo,
) -> Result<MonitoredDeposit, Error> {
    let recipient = PrincipalData::Contract(pox_5_contract.clone());
    let recipient = as_principal_data(&recipient)?;
    let max_fee = POX_5_SBTC_DEPOSIT_MAX_FEE_SATS;

    let deposit_script_inputs = match version {
        DepositScriptVersion::V1 => {
            let aggregate_key = PublicKey::from_slice(&signer_data.aggregate_key)
                .map_err(Error::InvalidPublicKey)?;
            VersionedDepositScriptInputs::V1(DepositScriptInputs {
                signers_public_key: XOnlyPublicKey::from(aggregate_key),
                recipient,
                max_fee,
            })
        }
        DepositScriptVersion::V2 => {
            let public_keys = signer_data
                .signer_public_keys
                .iter()
                .map(|public_key| public_key.inner);
            VersionedDepositScriptInputs::V2(DepositScriptInputsV2 {
                signer_key_set: SignerKeySet::derive(public_keys, signer_data.signatures_required)?,
                recipient,
                max_fee,
            })
        }
    };

    // The payouts can never be reclaimed.
    let reclaim_script = ScriptBuf::builder().push_opcode(OP_RETURN).into_script();

    Ok(MonitoredDeposit {
        source: MonitoredDepositSource::RewardCycle(reward_cycle),
        deposit_script_inputs,
        reclaim_script_inputs: ReclaimScriptInputs::try_new(
            POX_5_RECLAIM_LOCK_TIME,
            reclaim_script,
        )?,
    })
}

/// Watches for the PoX payouts of the current and previous reward cycles.
///
/// The sBTC signers ignore deposits confirmed more than their context
/// window, 1000 bitcoin blocks by default [1], before the chain tip. On
/// mainnet and testnet a reward cycle is longer than that, so older
/// reward cycles have no payouts that the signers would sweep.
///
/// [1]: <https://github.com/stacks-sbtc/sbtc/blob/f805f63a1eb5baaead7ab7071b4a8232862b9496/signer/src/config/default.toml#L204>
#[derive(Debug, Clone)]
pub struct PoxPayoutWatcher {
    /// The client used to query the Stacks node.
    client: StacksClient,
    /// The PoX-5 boot contract, with the first reward cycle that uses it.
    pox_5: PoxContract,
    /// The `sbtc-registry` contract that the Stacks node reads when it
    /// computes the sBTC deposit address of a PoX-5 reward set.
    sbtc_registry: QualifiedContractIdentifier,
    /// The payout deposits that we last rebuilt for the reward cycles that
    /// we are watching.
    resolved: BTreeMap<RewardCycle, MonitoredDeposit>,
}

impl PoxPayoutWatcher {
    /// Create a new watcher that queries the given Stacks node. This fails
    /// if the node does not know about PoX-5.
    pub fn new(client: StacksClient, pox_info: &PoxInfo) -> Result<Self, Error> {
        let pox_5 = pox_info.pox_5_contract().cloned();
        let sbtc_registry = pox_info.pox_5_sbtc_registry_contract.clone();
        let Some((pox_5, sbtc_registry)) = pox_5.zip(sbtc_registry) else {
            return Err(Error::StacksNodeWithoutPox5);
        };

        Ok(Self {
            client,
            pox_5,
            sbtc_registry,
            resolved: BTreeMap::new(),
        })
    }

    /// Update the monitored PoX payout deposits in the store to the ones
    /// of the current and previous reward cycles.
    #[tracing::instrument(skip_all)]
    pub async fn update(&mut self, store: &SharedStore) -> Result<(), Error> {
        let pox_info = self.client.get_pox_info().await?;
        let current_cycle = pox_info.current_cycle.id;
        let reward_cycles: Vec<RewardCycle> = [current_cycle.previous(), Some(current_cycle)]
            .into_iter()
            .flatten()
            .collect();

        for reward_cycle in reward_cycles.iter() {
            self.update_reward_cycle(&pox_info, *reward_cycle).await;
        }

        self.resolved
            .retain(|reward_cycle, _| reward_cycles.contains(reward_cycle));

        let monitored_deposits = self.resolved.values().cloned().collect();
        store.set_reward_cycle_deposits(monitored_deposits)
    }

    /// Rebuild the PoX payout deposit of the given reward cycle, unless
    /// the reward cycle predates PoX-5.
    ///
    /// We rebuild it on every bitcoin block, since a reorg can change the
    /// block that computed the reward set. If rebuilding fails, we log it
    /// and keep watching the deposit that we last rebuilt.
    #[tracing::instrument(skip_all, fields(%reward_cycle))]
    async fn update_reward_cycle(&mut self, pox_info: &PoxInfo, reward_cycle: RewardCycle) {
        // We're not in PoX-5 yet, so no need to watch for anything.
        if self.pox_5.first_reward_cycle > reward_cycle {
            return;
        }

        match self.find_payout_deposit(pox_info, reward_cycle).await {
            Ok(monitored_deposit) => {
                tracing::info!(
                    script_pubkey = %monitored_deposit.to_script_pubkey(),
                    "watching for PoX payouts of the reward cycle"
                );
                self.resolved.insert(reward_cycle, monitored_deposit);
            }
            Err(error) => {
                tracing::warn!(%error, "could not rebuild the PoX payout deposit");
            }
        }
    }

    /// Rebuild the PoX payout deposit of the given reward cycle.
    ///
    /// Stacks Core computes the reward set at the start of a block, before
    /// the block's own transactions. So we read the `sbtc-registry`
    /// contract as of the parent of the block that computed it.
    async fn find_payout_deposit(
        &self,
        pox_info: &PoxInfo,
        reward_cycle: RewardCycle,
    ) -> Result<MonitoredDeposit, Error> {
        let calculation_block = self
            .client
            .get_reward_set_calculation_block(reward_cycle)
            .await?;

        // The calculation block's metadata does not include its parent, so
        // we get that from the block's header.
        let block_header = self
            .client
            .get_block_header(&calculation_block.block_id)
            .await?;
        let signer_data = self
            .client
            .get_sbtc_signer_data(&self.sbtc_registry, &block_header.parent_block_id)
            .await?;
        let version =
            payout_deposit_version(&pox_info.epochs, calculation_block.bitcoin_block_height);

        pox_payout_deposit(reward_cycle, &self.pox_5.contract, version, signer_data)
    }
}

#[cfg(test)]
mod tests {
    use bitcoin::Amount;
    use bitcoin::OutPoint;
    use bitcoin::Transaction;
    use bitcoin::TxIn;
    use bitcoin::TxOut;
    use bitcoin::opcodes::all::OP_PUSHNUM_1;
    use blockstack_lib::chainstate::nakamoto::NakamotoBlockHeader;
    use blockstack_lib::chainstate::stacks::boot::POX_5_NAME;
    use blockstack_lib::chainstate::stacks::sbtc::sbtc_pox5_deposit_taproot_output_key;
    use blockstack_lib::codec::StacksMessageCodec as _;
    use blockstack_lib::util_lib::boot::boot_code_id;
    use clarity::types::chainstate::StacksBlockId;
    use clarity::vm::ClarityName;
    use clarity::vm::Value;
    use clarity::vm::types::TupleData;
    use sbtc::deposits::CreateDepositRequest;
    use secp256k1::SECP256K1;
    use secp256k1::SecretKey;
    use test_case::test_case;

    use super::*;
    use crate::storage::memory::Store;

    /// The sbtc-registry contract that our mocked stacks node reports.
    const SBTC_REGISTRY: &str = "SN3R84XZYA63QS28932XQF3G1J8R9PC3W76P9CSQS.sbtc-registry";

    /// Return a deterministic compressed public key for tests.
    fn public_key(seed: u8) -> PublicKey {
        let secret_key = SecretKey::from_slice(&[seed; 32]).unwrap();
        PublicKey::new(secret_key.public_key(SECP256K1))
    }

    /// Return signer data with the given aggregate key and signer set.
    fn signer_data(
        aggregate_key: PublicKey,
        signer_public_keys: Vec<PublicKey>,
        signatures_required: u16,
    ) -> SignerSetInfo {
        SignerSetInfo {
            aggregate_key: aggregate_key.to_bytes(),
            signer_public_keys,
            signatures_required,
        }
    }

    /// Return the scriptPubKey of the sBTC address that Stacks Core puts
    /// in a PoX-5 reward set when the sbtc-registry has the given
    /// aggregate key.
    fn stacks_core_v1_script_pubkey(
        aggregate_key: PublicKey,
        pox_5_contract: &QualifiedContractIdentifier,
    ) -> ScriptBuf {
        let recipient = PrincipalData::Contract(pox_5_contract.clone());
        let aggregate_key: [u8; 33] = aggregate_key.to_bytes().try_into().unwrap();
        let output_key = sbtc_pox5_deposit_taproot_output_key(
            &aggregate_key,
            &recipient,
            POX_5_SBTC_DEPOSIT_MAX_FEE_SATS,
        )
        .unwrap();
        ScriptBuf::builder()
            .push_opcode(OP_PUSHNUM_1)
            .push_slice(output_key)
            .into_script()
    }

    /// Check that we pick the v2 deposit script from the start of epoch
    /// 4.1 on, and the v1 deposit script otherwise.
    #[test_case(&[], 100, DepositScriptVersion::V1; "no epochs")]
    #[test_case(&[("Epoch40", 50)], 100, DepositScriptVersion::V1; "epoch 4.0")]
    #[test_case(&[("Epoch40", 50), ("Epoch41", 101)], 100, DepositScriptVersion::V1; "just before epoch 4.1")]
    #[test_case(&[("Epoch40", 50), ("Epoch41", 100)], 100, DepositScriptVersion::V2; "first block of epoch 4.1")]
    #[test_case(&[("Epoch41", 100), ("Epoch42", 150)], 200, DepositScriptVersion::V2; "after epoch 4.1")]
    fn payout_deposit_version_follows_epoch(
        epochs: &[(&str, u64)],
        bitcoin_block_height: u64,
        expected: DepositScriptVersion,
    ) {
        let epochs: Vec<PoxEpoch> = epochs
            .iter()
            .map(|(epoch_id, start_height)| PoxEpoch {
                epoch_id: epoch_id.to_string(),
                start_height: *start_height,
            })
            .collect();

        assert_eq!(
            payout_deposit_version(&epochs, bitcoin_block_height),
            expected
        );
    }

    /// Check that the v1 PoX payout deposit that we rebuild has exactly
    /// the address that Stacks Core puts in the reward set.
    #[test_case(true; "mainnet")]
    #[test_case(false; "testnet")]
    fn v1_pox_payout_deposit_matches_stacks_core(is_mainnet: bool) {
        let pox_5_contract = boot_code_id(POX_5_NAME, is_mainnet);
        let aggregate_key = public_key(1);
        let signer_data = signer_data(aggregate_key, vec![public_key(2), public_key(3)], 2);

        let monitored_deposit = pox_payout_deposit(
            RewardCycle::new(7),
            &pox_5_contract,
            DepositScriptVersion::V1,
            signer_data,
        )
        .unwrap();

        let expected_script_pubkey = stacks_core_v1_script_pubkey(aggregate_key, &pox_5_contract);
        assert_eq!(monitored_deposit.to_script_pubkey(), expected_script_pubkey);
        assert_eq!(
            monitored_deposit.source,
            MonitoredDepositSource::RewardCycle(RewardCycle::new(7))
        );
    }

    /// Check that the v2 PoX payout deposit that we rebuild uses the key
    /// set derived from the registry's signer set, and passes the same
    /// validation that Emily and the signers run on deposits.
    #[test]
    fn v2_pox_payout_deposit_is_a_valid_v2_deposit() {
        let pox_5_contract = boot_code_id(POX_5_NAME, false);
        let signer_public_keys = vec![public_key(2), public_key(3), public_key(4)];
        // A v2 rotation leaves a 0xFF-tagged block hash in the aggregate
        // key field, and v2 deposits should not care about it.
        let signer_data = SignerSetInfo {
            aggregate_key: [0xFF; 33].to_vec(),
            signer_public_keys: signer_public_keys.clone(),
            signatures_required: 2,
        };

        let monitored_deposit = pox_payout_deposit(
            RewardCycle::new(7),
            &pox_5_contract,
            DepositScriptVersion::V2,
            signer_data,
        )
        .unwrap();

        let VersionedDepositScriptInputs::V2(inputs) = &monitored_deposit.deposit_script_inputs
        else {
            panic!("expected a v2 deposit");
        };
        let keys = signer_public_keys.iter().map(|key| key.inner);
        assert_eq!(
            inputs.signer_key_set,
            SignerKeySet::derive(keys, 2).unwrap()
        );

        let tx = Transaction {
            version: bitcoin::transaction::Version::TWO,
            lock_time: bitcoin::absolute::LockTime::ZERO,
            input: vec![TxIn::default()],
            output: vec![TxOut {
                value: Amount::from_sat(1_000_000),
                script_pubkey: monitored_deposit.to_script_pubkey(),
            }],
        };
        let request = CreateDepositRequest {
            outpoint: OutPoint::new(tx.compute_txid(), 0),
            reclaim_script: monitored_deposit.reclaim_script_inputs.reclaim_script(),
            deposit_script: monitored_deposit.deposit_script_inputs.deposit_script(),
            recipient: Some(inputs.recipient.clone()),
            max_fee: Some(inputs.max_fee),
        };

        let deposit_info = request.validate_tx(&tx, false).unwrap();

        let recipient: PrincipalData = as_principal_data(&deposit_info.recipient).unwrap();
        assert_eq!(deposit_info.version(), DepositScriptVersion::V2);
        assert_eq!(recipient, PrincipalData::Contract(pox_5_contract));
        assert_eq!(deposit_info.max_fee, POX_5_SBTC_DEPOSIT_MAX_FEE_SATS);
    }

    /// Check that we refuse to build a v1 deposit from a v2-tagged
    /// aggregate key, which is what the registry holds after a v2 key
    /// rotation.
    #[test]
    fn v1_deposit_from_v2_tagged_aggregate_key_is_rejected() {
        let pox_5_contract = boot_code_id(POX_5_NAME, false);
        let v2_tagged = SignerSetInfo {
            aggregate_key: [0xFF; 33].to_vec(),
            signer_public_keys: vec![public_key(2)],
            signatures_required: 1,
        };

        let result = pox_payout_deposit(
            RewardCycle::new(7),
            &pox_5_contract,
            DepositScriptVersion::V1,
            v2_tagged,
        );

        std::assert_matches!(result, Err(Error::InvalidPublicKey(_)));
    }

    /// Return the JSON body of a `GET /v2/pox` response where the given
    /// reward cycle is the current one, and reward cycle 5 is the first to
    /// use PoX-5.
    fn pox_info_body(current_cycle: u64) -> String {
        let pox_5_contract = boot_code_id(POX_5_NAME, false);
        serde_json::json!({
            "current_cycle": { "id": current_cycle },
            "epochs": [{ "epoch_id": "Epoch40", "start_height": 0 }],
            "pox_5_sbtc_registry_contract": SBTC_REGISTRY,
            "contract_versions": [
                {
                    "contract_id": boot_code_id("pox-4", false).to_string(),
                    "activation_burnchain_block_height": 0,
                    "first_reward_cycle_id": 0,
                },
                {
                    "contract_id": pox_5_contract.to_string(),
                    "activation_burnchain_block_height": 41,
                    "first_reward_cycle_id": 5,
                },
            ],
        })
        .to_string()
    }

    /// Return the header of a block that computed a reward set. The seed
    /// makes the block and its parent unique.
    fn calculation_block_header(seed: u8) -> NakamotoBlockHeader {
        NakamotoBlockHeader {
            chain_length: 100,
            parent_block_id: StacksBlockId([seed; 32]),
            ..NakamotoBlockHeader::empty()
        }
    }

    /// Return the path of the request for the block that computed the
    /// reward set of the given reward cycle.
    fn calculation_block_path(reward_cycle: u8) -> String {
        format!("/v3/stacker_set_calculation_block/{reward_cycle}")
    }

    /// Return the JSON body of a response with the given block as the one
    /// that computed the reward set of the given reward cycle. The block's
    /// tenure starts at bitcoin block `10 * reward_cycle - 2`.
    fn calculation_block_body(reward_cycle: u8, header: &NakamotoBlockHeader) -> String {
        serde_json::json!({
            "reward_cycle": reward_cycle,
            "block_id": header.block_id().to_hex(),
            "block_hash": header.block_hash().to_hex(),
            "consensus_hash": header.consensus_hash.to_hex(),
            "block_height": header.chain_length,
            "burn_block_hash": "00".repeat(32),
            "burn_block_height": 10 * u64::from(reward_cycle) - 2,
        })
        .to_string()
    }

    /// Mock the block that computed the reward set of the given reward
    /// cycle, and the `sbtc-registry` signer data as of its parent, with
    /// the given aggregate key. Each request is expected `hits` times.
    ///
    /// There is no mock for the signer data as of the block itself.
    async fn mock_calculation_block(
        server: &mut mockito::ServerGuard,
        reward_cycle: u8,
        seed: u8,
        aggregate_key: PublicKey,
        hits: usize,
    ) -> Vec<mockito::Mock> {
        let header = calculation_block_header(seed);
        let calculation_path = calculation_block_path(reward_cycle);
        let block_path = format!("/v3/blocks/{}", header.block_id());
        let registry = QualifiedContractIdentifier::parse(SBTC_REGISTRY).unwrap();
        let signer_data_path = format!(
            "/v3/contracts/fast-call-read/{}/{}/get-current-signer-data?tip={}",
            registry.issuer, registry.name, header.parent_block_id,
        );

        vec![
            server
                .mock("GET", calculation_path.as_str())
                .with_body(calculation_block_body(reward_cycle, &header))
                .expect(hits)
                .create_async()
                .await,
            server
                .mock("GET", block_path.as_str())
                .with_body(header.serialize_to_vec())
                .expect(hits)
                .create_async()
                .await,
            server
                .mock("POST", signer_data_path.as_str())
                .with_body(signer_data_body(aggregate_key))
                .expect(hits)
                .create_async()
                .await,
        ]
    }

    /// Return the JSON body of a fast-call-read of
    /// `get-current-signer-data` returning the given aggregate key.
    fn signer_data_body(aggregate_key: PublicKey) -> String {
        let signer_set =
            Value::cons_list_unsanitized(vec![Value::buff_from(public_key(2).to_bytes()).unwrap()])
                .unwrap();
        let tuple = TupleData::from_data(vec![
            (ClarityName::from_literal("current-signer-set"), signer_set),
            (
                ClarityName::from_literal("current-aggregate-pubkey"),
                Value::buff_from(aggregate_key.to_bytes()).unwrap(),
            ),
            (
                ClarityName::from_literal("current-signer-principal"),
                Value::Principal(PrincipalData::parse(SBTC_REGISTRY).unwrap()),
            ),
            (
                ClarityName::from_literal("current-signature-threshold"),
                Value::UInt(1),
            ),
        ])
        .unwrap();
        let hex = Value::Tuple(tuple).serialize_to_hex().unwrap();
        format!(r#"{{"okay": true, "result": "0x{hex}"}}"#)
    }

    /// Check that the watcher rebuilds the payout deposit of the current
    /// reward cycle and puts it in the store, and that it does not look for
    /// the previous reward cycle's deposit, since that cycle predates
    /// PoX-5.
    #[tokio::test]
    async fn watcher_rebuilds_the_current_reward_cycle_deposit() {
        let pox_5_contract = boot_code_id(POX_5_NAME, false);
        let aggregate_key = public_key(1);
        let mut server = mockito::Server::new_async().await;

        let pox_mock = server
            .mock("GET", "/v2/pox")
            .with_body(pox_info_body(5))
            .expect(1)
            .create_async()
            .await;
        let previous_cycle_mock = server
            .mock("GET", calculation_block_path(4).as_str())
            .expect(0)
            .create_async()
            .await;
        let mocks = mock_calculation_block(&mut server, 5, 1, aggregate_key, 1).await;

        let client = StacksClient::new(server.url().parse().unwrap(), "").unwrap();
        let pox_info: PoxInfo = serde_json::from_str(&pox_info_body(5)).unwrap();
        let mut watcher = PoxPayoutWatcher::new(client, &pox_info).unwrap();
        let store = Store::new_shared();

        // Hey look, there is nothing here yet.
        assert!(store.get_scripts().unwrap().is_empty());

        watcher.update(&store).await.unwrap();

        let expected_script_pubkey = stacks_core_v1_script_pubkey(aggregate_key, &pox_5_contract);
        assert_eq!(
            store.get_scripts().unwrap(),
            vec![expected_script_pubkey.clone()]
        );
        let monitored_deposit = store
            .get_by_script(&expected_script_pubkey)
            .unwrap()
            .unwrap();
        assert_eq!(
            monitored_deposit.source,
            MonitoredDepositSource::RewardCycle(RewardCycle::new(5))
        );

        pox_mock.assert_async().await;
        previous_cycle_mock.assert_async().await;
        for mock in mocks {
            mock.assert_async().await;
        }
    }

    /// Check that when we cannot get the calculation block, the watcher
    /// watches nothing, and tries again on the next update.
    #[tokio::test]
    async fn watcher_retries_when_the_calculation_block_is_missing() {
        let pox_5_contract = boot_code_id(POX_5_NAME, false);
        let aggregate_key = public_key(1);
        let mut server = mockito::Server::new_async().await;

        let pox_mock = server
            .mock("GET", "/v2/pox")
            .with_body(pox_info_body(5))
            .expect(2)
            .create_async()
            .await;
        let header = calculation_block_header(1);
        let calculation_mock = server
            .mock("GET", calculation_block_path(5).as_str())
            .with_body(calculation_block_body(5, &header))
            .expect(1)
            .create_async()
            .await;
        let block_mock = server
            .mock("GET", format!("/v3/blocks/{}", header.block_id()).as_str())
            .with_status(404)
            .expect(1)
            .create_async()
            .await;

        let client = StacksClient::new(server.url().parse().unwrap(), "").unwrap();
        let pox_info: PoxInfo = serde_json::from_str(&pox_info_body(5)).unwrap();
        let mut watcher = PoxPayoutWatcher::new(client, &pox_info).unwrap();
        let store = Store::new_shared();

        // The error is logged and the reward cycle is left unwatched.
        watcher.update(&store).await.unwrap();
        assert!(store.get_scripts().unwrap().is_empty());
        for mock in [calculation_mock, block_mock] {
            mock.assert_async().await;
            mock.remove_async().await;
        }

        // The node now returns the block, so the next update uses it.
        let mocks = mock_calculation_block(&mut server, 5, 1, aggregate_key, 1).await;
        watcher.update(&store).await.unwrap();

        let script_pubkey = stacks_core_v1_script_pubkey(aggregate_key, &pox_5_contract);
        assert_eq!(store.get_scripts().unwrap(), vec![script_pubkey]);
        pox_mock.assert_async().await;
        for mock in mocks {
            mock.assert_async().await;
        }
    }

    /// Check that when the current reward cycle moves on, the watcher
    /// stops watching the reward cycle that is now two cycles old, and
    /// watches the previous and the new one.
    #[tokio::test]
    async fn watcher_moves_on_with_the_reward_cycle() {
        let pox_5_contract = boot_code_id(POX_5_NAME, false);
        let mut server = mockito::Server::new_async().await;

        let mut mocks = Vec::new();
        // Reward cycle 6 is rebuilt on both updates.
        for (reward_cycle, hits) in [(5, 1), (6, 2), (7, 1)] {
            let aggregate_key = public_key(reward_cycle);
            let seed = reward_cycle;
            mocks.extend(
                mock_calculation_block(&mut server, reward_cycle, seed, aggregate_key, hits).await,
            );
        }
        let script_pubkey =
            |reward_cycle| stacks_core_v1_script_pubkey(public_key(reward_cycle), &pox_5_contract);

        // In reward cycle 6, we watch reward cycles 5 and 6.
        let pox_mock = server
            .mock("GET", "/v2/pox")
            .with_body(pox_info_body(6))
            .expect(1)
            .create_async()
            .await;
        let client = StacksClient::new(server.url().parse().unwrap(), "").unwrap();
        let pox_info: PoxInfo = serde_json::from_str(&pox_info_body(5)).unwrap();
        let mut watcher = PoxPayoutWatcher::new(client, &pox_info).unwrap();
        let store = Store::new_shared();
        watcher.update(&store).await.unwrap();
        pox_mock.assert_async().await;
        pox_mock.remove_async().await;

        let mut scripts = store.get_scripts().unwrap();
        scripts.sort();
        let mut expected = vec![script_pubkey(5), script_pubkey(6)];
        expected.sort();
        assert_eq!(scripts, expected);

        // In reward cycle 7, we drop reward cycle 5 and add 7.
        let pox_mock = server
            .mock("GET", "/v2/pox")
            .with_body(pox_info_body(7))
            .expect(1)
            .create_async()
            .await;
        watcher.update(&store).await.unwrap();
        pox_mock.assert_async().await;

        let mut scripts = store.get_scripts().unwrap();
        scripts.sort();
        let mut expected = vec![script_pubkey(6), script_pubkey(7)];
        expected.sort();
        assert_eq!(scripts, expected);
        let reward_cycles: Vec<RewardCycle> = watcher.resolved.keys().copied().collect();
        assert_eq!(reward_cycles, [RewardCycle::new(6), RewardCycle::new(7)]);

        for mock in mocks {
            mock.assert_async().await;
        }
    }

    /// Check that the watcher follows a reorg of the block that computed
    /// the reward set, and keeps watching the deposit that it last rebuilt
    /// when rebuilding fails.
    #[tokio::test]
    async fn watcher_follows_reorgs_of_the_calculation_block() {
        let pox_5_contract = boot_code_id(POX_5_NAME, false);
        let mut server = mockito::Server::new_async().await;

        let pox_mock = server
            .mock("GET", "/v2/pox")
            .with_body(pox_info_body(5))
            .expect(3)
            .create_async()
            .await;
        let client = StacksClient::new(server.url().parse().unwrap(), "").unwrap();
        let pox_info: PoxInfo = serde_json::from_str(&pox_info_body(5)).unwrap();
        let mut watcher = PoxPayoutWatcher::new(client, &pox_info).unwrap();
        let store = Store::new_shared();

        let mocks = mock_calculation_block(&mut server, 5, 1, public_key(1), 1).await;
        watcher.update(&store).await.unwrap();

        let forked_script_pubkey = stacks_core_v1_script_pubkey(public_key(1), &pox_5_contract);
        assert_eq!(
            store.get_scripts().unwrap(),
            vec![forked_script_pubkey.clone()]
        );
        for mock in mocks {
            mock.assert_async().await;
            mock.remove_async().await;
        }

        // After a reorg, the canonical chain may not have computed the
        // reward set yet, and the node returns a 400. We keep the deposit
        // that we have.
        let failing_mock = server
            .mock("GET", calculation_block_path(5).as_str())
            .with_status(400)
            .expect(1)
            .create_async()
            .await;
        watcher.update(&store).await.unwrap();

        assert_eq!(store.get_scripts().unwrap(), vec![forked_script_pubkey]);
        failing_mock.assert_async().await;
        failing_mock.remove_async().await;

        // A different block computed the reward set, on top of a different
        // signer set, so we replace the deposit.
        let mocks = mock_calculation_block(&mut server, 5, 2, public_key(2), 1).await;
        watcher.update(&store).await.unwrap();

        let script_pubkey = stacks_core_v1_script_pubkey(public_key(2), &pox_5_contract);
        assert_eq!(store.get_scripts().unwrap(), vec![script_pubkey]);
        for mock in mocks {
            mock.assert_async().await;
        }
        pox_mock.assert_async().await;
    }

    /// Check that the watcher picks the deposit script version from the
    /// epoch of the block that computed each reward set, not from the
    /// current epoch.
    #[tokio::test]
    async fn watcher_uses_the_epoch_of_the_calculation_block() {
        let pox_5_contract = boot_code_id(POX_5_NAME, false);
        let mut server = mockito::Server::new_async().await;

        let mut mocks = Vec::new();
        for reward_cycle in [5, 6] {
            let aggregate_key = public_key(reward_cycle);
            let seed = reward_cycle;
            mocks.extend(
                mock_calculation_block(&mut server, reward_cycle, seed, aggregate_key, 1).await,
            );
        }

        let mut body: serde_json::Value = serde_json::from_str(&pox_info_body(6)).unwrap();
        body["epochs"] = serde_json::json!([
            { "epoch_id": "Epoch40", "start_height": 0 },
            { "epoch_id": V2_PAYOUT_EPOCH_ID, "start_height": 55 },
        ]);
        let pox_info: PoxInfo = serde_json::from_value(body.clone()).unwrap();
        let pox_mock = server
            .mock("GET", "/v2/pox")
            .with_body(body.to_string())
            .expect(1)
            .create_async()
            .await;

        let client = StacksClient::new(server.url().parse().unwrap(), "").unwrap();
        let mut watcher = PoxPayoutWatcher::new(client, &pox_info).unwrap();
        let store = Store::new_shared();
        watcher.update(&store).await.unwrap();

        // The signer data that `signer_data_body` returns for reward
        // cycle 6, which we rebuild by hand as a v2 deposit.
        let cycle_6_signer_data = SignerSetInfo {
            aggregate_key: public_key(6).to_bytes(),
            signer_public_keys: vec![public_key(2)],
            signatures_required: 1,
        };
        let cycle_6_deposit = pox_payout_deposit(
            RewardCycle::new(6),
            &pox_5_contract,
            DepositScriptVersion::V2,
            cycle_6_signer_data,
        )
        .unwrap();

        let cycle_5_script = stacks_core_v1_script_pubkey(public_key(5), &pox_5_contract);
        let cycle_5 = store.get_by_script(&cycle_5_script).unwrap().unwrap();
        let cycle_6_script = cycle_6_deposit.to_script_pubkey();
        let cycle_6 = store.get_by_script(&cycle_6_script).unwrap().unwrap();
        std::assert_matches!(
            cycle_5.deposit_script_inputs,
            VersionedDepositScriptInputs::V1(_)
        );
        assert_eq!(cycle_6, cycle_6_deposit);
        assert_eq!(store.get_scripts().unwrap().len(), 2);

        pox_mock.assert_async().await;
        for mock in mocks {
            mock.assert_async().await;
        }
    }

    /// Check that we refuse to create a watcher when the stacks node does
    /// not report the PoX-5 contract or the sBTC registry contract, which
    /// means it predates PoX-5.
    #[test_case("contract_versions", serde_json::json!([]); "no pox-5 contract")]
    #[test_case("pox_5_sbtc_registry_contract", serde_json::json!(""); "no sbtc registry")]
    fn watcher_requires_a_pox_5_node(field: &str, value: serde_json::Value) {
        let mut body: serde_json::Value = serde_json::from_str(&pox_info_body(5)).unwrap();
        body[field] = value;
        let pox_info: PoxInfo = serde_json::from_value(body).unwrap();
        let client = StacksClient::new("http://localhost:20443".parse().unwrap(), "").unwrap();

        let result = PoxPayoutWatcher::new(client, &pox_info);

        std::assert_matches!(result, Err(Error::StacksNodeWithoutPox5));
    }
}
