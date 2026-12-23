//! A module with structs that interact with the Stacks API.

use std::borrow::Cow;
use std::time::Duration;

use bitcoin::PublicKey;
use bitcoin::XOnlyPublicKey;
use blockstack_lib::burnchains::Txid;
use blockstack_lib::chainstate::nakamoto::NakamotoBlockHeader;
use blockstack_lib::chainstate::stacks::StacksTransaction;
use blockstack_lib::chainstate::stacks::boot::POX_5_NAME;
use blockstack_lib::codec::StacksMessageCodec as _;
use clarity::types::chainstate::BlockHeaderHash;
use clarity::types::chainstate::ConsensusHash;
use clarity::types::chainstate::StacksAddress;
use clarity::types::chainstate::StacksBlockId;
use clarity::vm::ClarityName;
use clarity::vm::ContractName;
use clarity::vm::Value;
use clarity::vm::types::BuffData;
use clarity::vm::types::QualifiedContractIdentifier;
use clarity::vm::types::SequenceData;
use clarity::vm::types::StandardPrincipalData;
use reqwest::header::AUTHORIZATION;
use reqwest::header::CONTENT_LENGTH;
use reqwest::header::CONTENT_TYPE;
use reqwest::header::HeaderMap;
use reqwest::header::HeaderValue;
use serde::Deserialize;
use serde::Deserializer;
use url::Url;

use crate::config::Settings;
use crate::config::serialization::contract_deserializer;
use crate::config::serialization::contract_deserializer_option;
use crate::error::Error;
use crate::stacks::clarity::ClarityTuple;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// The response from a GET /v2/data_var/<contract-principal>/<contract-name>/<var-name> request.
#[derive(Debug, Deserialize)]
pub struct DataVarResponse {
    /// The value of the data variable.
    #[serde(deserialize_with = "clarity_value_deserializer")]
    pub data: Value,
}

/// The request body for a POST /v3/contracts/fast-call-read/<contract-principal>/<contract-name>/<fn-name> request.
#[derive(Debug, serde::Serialize)]
pub struct CallReadRequest {
    /// The simulated address of the sender.
    pub sender: String,
    /// The arguments to the function in index-order.
    pub arguments: Vec<String>,
}

/// The response from a POST /v3/contracts/fast-call-read/<contract-principal>/<contract-name>/<fn-name>
/// and POST /v2/contracts/call-read/<contract-principal>/<contract-name>/<fn-name> requests.
///
/// There is an okay field here too, that we omit.
/// https://github.com/stacks-network/stacks-core/blob/4.0.1/stackslib/src/net/api/callreadonly.rs#L52-L61
#[derive(Debug, Deserialize)]
pub struct CallReadResponse {
    /// Hex-encoded Clarity value. Present when [`Self::okay`] is true.
    #[serde(default)]
    pub result: Option<String>,
    /// VM error string. Present when [`Self::okay`] is false.
    #[serde(default)]
    pub cause: Option<String>,
}

impl CallReadResponse {
    /// Convert a call-read JSON body into a Clarity value.
    ///
    /// You can only get cause or result in the response body, not both.
    /// https://github.com/stacks-network/stacks-core/blob/4.0.1/stackslib/src/net/api/fastcallreadonly.rs#L276-L302
    fn into_value(self) -> Result<Value, Error> {
        let Some(hex) = self.result else {
            return Err(Error::ReadOnlyCallFailed(self.cause));
        };
        Value::try_deserialize_hex_untyped(&hex)
            .map_err(|error| Error::ClarityValueDeserialization(Box::new(error)))
    }
}

/// JSON body returned by GET /v2/accounts/<principal>.
#[derive(Debug, Deserialize)]
struct AccountEntryResponse {
    /// Hex-encoded total balance in micro-STX, including locked funds.
    balance: String,
    /// Hex-encoded amount locked (stacked) in micro-STX.
    locked: String,
    /// Stacks block height at which the locked micro-STX unlock.
    unlock_height: u64,
    /// Next nonce for the account.
    nonce: u64,
}

/// Account info for a Stacks address.
///
/// The actual return type can be found here:
/// https://github.com/stacks-network/stacks-core/blob/4.0.1/stackslib/src/net/api/getaccount.rs#L34-L46
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountInfo {
    /// The total balance of the account in micro-STX, including locked funds.
    pub balance: u128,
    /// The amount locked (stacked) in micro-STX.
    pub locked: u128,
    /// The height of the stacks block where the locked micro-STX unlock.
    pub unlock_height: u64,
    /// The next nonce for the account.
    pub nonce: u64,
}

/// The details of a rejected transaction
///
/// The fields match the JSON fields returned from a Stacks node and are
/// defined in:
/// https://github.com/stacks-network/stacks-core/blob/4.0.1/docs/rpc-endpoints.md
#[derive(Debug, Deserialize)]
pub struct TxRejection {
    /// The error message. It should always be the string "transaction
    /// rejection".
    pub error: String,
    /// The reason code for the rejection.
    pub reason: String,
    /// More details about the reason for the rejection.
    pub reason_data: Option<serde_json::Value>,
    /// The transaction ID of the rejected transaction.
    pub txid: Txid,
}

impl std::fmt::Display for TxRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "transaction rejected from the mempool: {}", self.reason)
    }
}

impl std::error::Error for TxRejection {}

/// The response from a POST /v2/transactions request.
///
/// The stacks node returns three types of responses, either:
/// 1. A 200 status hex encoded txid in the response body (on acceptance)
/// 2. A 400 status with a JSON object body (on rejection),
/// 3. A 400/500 status string message about some other error (such as
///    using an unsupported address mode).
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum SubmitTxResponse {
    /// The transaction ID for the submitted transaction.
    Acceptance(Txid),
    /// The response when the transaction is rejected from the node.
    Rejection(TxRejection),
}

/// Subset of the response from `GET /v2/info`.
///
/// Despite the field name, `network_id` is the Stacks chain id used in
/// transactions. This is a slimmed down version of the response containing
/// only the fields we need, the full response can be seen in:
/// https://github.com/stacks-network/stacks-core/blob/4.0.1/stackslib/src/net/api/getinfo.rs#L53-L85
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct NodeInfo {
    /// Stacks chain id reported by the node.
    #[serde(rename = "network_id")]
    pub chain_id: u32,
    /// Block header hash of the tip of the canonical Stacks chain.
    pub stacks_tip: BlockHeaderHash,
    /// Consensus hash of the tip of the canonical Stacks chain.
    pub stacks_tip_consensus_hash: ConsensusHash,
}

impl NodeInfo {
    /// Create a new [`StacksBlockId`] from the node info.
    pub fn chain_tip(&self) -> StacksBlockId {
        StacksBlockId::new(&self.stacks_tip_consensus_hash, &self.stacks_tip)
    }
}

/// Subset of the response from `GET /v2/pox`.
///
/// This is a slimmed down version of the response containing only the
/// fields we need, the full response can be seen in:
/// <https://github.com/stacks-network/stacks-core/blob/4.1.1/stackslib/src/net/api/getpoxinfo.rs#L108-L153>
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PoxInfo {
    /// The current reward cycle.
    pub current_cycle: PoxCurrentCycle,
    /// The Stacks epochs known to the node, with their bitcoin block start
    /// heights.
    pub epochs: Vec<PoxEpoch>,
    /// The sBTC registry contract that the node reads when computing the
    /// sBTC deposit address of a PoX-5 reward set. This is `None` for nodes
    /// that predate PoX-5.
    #[serde(default, deserialize_with = "contract_deserializer_option")]
    pub pox_5_sbtc_registry_contract: Option<QualifiedContractIdentifier>,
    /// The PoX contracts known to the node, with the first reward cycle
    /// that each one is used for.
    #[serde(default)]
    pub contract_versions: Vec<PoxContract>,
}

impl PoxInfo {
    /// Return the PoX-5 boot contract, or `None` if the node does not know
    /// about PoX-5.
    pub fn pox_5_contract(&self) -> Option<&PoxContract> {
        self.contract_versions
            .iter()
            .find(|version| version.contract.name.as_str() == POX_5_NAME)
    }
}

/// A PoX contract in the response from `GET /v2/pox`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PoxContract {
    /// The PoX contract. For PoX-5, it is also the recipient of the sBTC
    /// that is minted from PoX payouts.
    #[serde(rename = "contract_id", deserialize_with = "contract_deserializer")]
    pub contract: QualifiedContractIdentifier,
    /// The first reward cycle that uses this contract.
    #[serde(rename = "first_reward_cycle_id")]
    pub first_reward_cycle: RewardCycle,
}

/// A PoX reward cycle number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(transparent)]
pub struct RewardCycle(u64);

impl RewardCycle {
    /// Create a new reward cycle from its number.
    pub fn new(reward_cycle: u64) -> Self {
        Self(reward_cycle)
    }

    /// Return the previous reward cycle, or `None` for reward cycle 0.
    pub fn previous(self) -> Option<Self> {
        self.0.checked_sub(1).map(Self)
    }
}

impl std::fmt::Display for RewardCycle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// The current reward cycle in the response from `GET /v2/pox`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PoxCurrentCycle {
    /// The reward cycle number.
    pub id: RewardCycle,
}

/// A Stacks epoch in the response from `GET /v2/pox`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct PoxEpoch {
    /// The epoch identifier, like `"Epoch40"`. This is a string rather
    /// than a `StacksEpochId` so that we can parse epochs that our version
    /// of stackslib does not know about.
    pub epoch_id: String,
    /// The bitcoin block height where this epoch starts.
    pub start_height: u64,
}

/// Subset of the response from
/// `GET /v3/stacker_set_calculation_block/<reward-cycle>`.
///
/// This identifies the Stacks block that computed the reward set of a
/// reward cycle. The full response can be seen in:
/// <https://github.com/stacks-network/stacks-core/blob/4.1.1/stackslib/src/net/api/getstackersetcalculationblock.rs#L45-L66>
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RewardSetCalculationBlock {
    /// The ID of the block.
    pub block_id: StacksBlockId,
    /// The height of the bitcoin block whose sortition started the block's
    /// tenure.
    #[serde(rename = "burn_block_height")]
    pub bitcoin_block_height: u64,
}

/// The signer data in the `sbtc-registry` contract, as returned by its
/// `get-current-signer-data` read-only function.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignerSetInfo {
    /// The raw 33-byte value of the `current-aggregate-pubkey` data var.
    ///
    /// Before v2 signing this is the compressed aggregate public key of
    /// the signers. After a v2 key rotation it is `0xFF` followed by a
    /// bitcoin block hash, so it is not a public key at all.
    pub aggregate_key: Vec<u8>,
    /// The compressed public keys of the signers.
    pub signer_public_keys: Vec<PublicKey>,
    /// The number of signer signatures needed to spend a v2 deposit.
    pub signatures_required: u16,
}

impl TryFrom<Value> for SignerSetInfo {
    type Error = Error;

    fn try_from(value: Value) -> Result<Self, Self::Error> {
        let mut tuple = ClarityTuple::try_from(value)?;

        let signer_public_keys = tuple
            .remove_list("current-signer-set")?
            .into_iter()
            .map(|value| match value {
                Value::Sequence(SequenceData::Buffer(BuffData { data })) => {
                    PublicKey::from_slice(&data).map_err(Error::InvalidPublicKey)
                }
                _ => Err(Error::InvalidStacksResponse(
                    "expected a buffer in the signer set",
                )),
            })
            .collect::<Result<Vec<_>, _>>()?;

        // SAFETY: signatures_required is capped at 128 in the smart
        // contract, so this cast is safe.
        Ok(SignerSetInfo {
            aggregate_key: tuple.remove_buff("current-aggregate-pubkey")?,
            signer_public_keys,
            signatures_required: tuple.remove_uint("current-signature-threshold")? as u16,
        })
    }
}

/// Helper function for converting a hexadecimal string into an integer.
fn parse_hex_u128(hex: &str) -> Result<u128, Error> {
    let hex_str = hex.trim_start_matches("0x");
    u128::from_str_radix(hex_str, 16).map_err(Error::ParseHexInt)
}

impl TryFrom<AccountEntryResponse> for AccountInfo {
    type Error = Error;

    fn try_from(value: AccountEntryResponse) -> Result<Self, Self::Error> {
        Ok(AccountInfo {
            balance: parse_hex_u128(&value.balance)?,
            locked: parse_hex_u128(&value.locked)?,
            unlock_height: value.unlock_height,
            nonce: value.nonce,
        })
    }
}

/// A client for interacting with Stacks nodes and the Stacks API
#[derive(Debug, Clone)]
pub struct StacksClient {
    /// The base url for the Stacks node's RPC API.
    pub endpoint: Url,
    /// The client used to make the request.
    pub client: reqwest::Client,
}

impl StacksClient {
    /// Create a new instance of the Stacks client.
    ///
    /// When `auth_token` is set, it is sent as the raw `Authorization` header
    /// that stacks-core privileged RPC endpoints expect.
    pub fn new(url: Url, auth_token: &str) -> Result<Self, Error> {
        let mut headers = HeaderMap::new();
        if !auth_token.is_empty() {
            let val = HeaderValue::from_str(auth_token).map_err(Error::InvalidStacksAuthToken)?;
            headers.insert(AUTHORIZATION, val);
        }

        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .default_headers(headers)
            .build()?;

        Ok(Self { endpoint: url, client })
    }

    /// Retrieve the latest value of a data variable from the specified contract.
    ///
    /// This is done by making a
    /// `GET /v2/data_var/<contract-principal>/<contract-name>/<var-name>`
    /// request. In the request we specify that the proof should not be included
    /// in the response.
    #[tracing::instrument(skip_all)]
    pub async fn get_data_var(
        &self,
        contract_principal: &StacksAddress,
        contract_name: &ContractName,
        var_name: &ClarityName,
    ) -> Result<Value, Error> {
        let path = format!("/v2/data_var/{contract_principal}/{contract_name}/{var_name}?proof=0");

        let url = self
            .endpoint
            .join(&path)
            .map_err(|err| Error::PathJoin(err, self.endpoint.clone(), Cow::Owned(path)))?;

        tracing::debug!(
            %contract_principal,
            %contract_name,
            %var_name,
            "fetching contract data variable"
        );

        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(Error::StacksNodeRequest)?;

        response
            .error_for_status()
            .map_err(Error::StacksNodeResponse)?
            .json::<DataVarResponse>()
            .await
            .map_err(Error::UnexpectedStacksResponse)
            .map(|x| x.data)
    }

    /// Calls a read-only public function on a given smart contract.
    #[tracing::instrument(skip_all)]
    pub async fn call_read(
        &self,
        contract_principal: &StandardPrincipalData,
        contract_name: &ContractName,
        fn_name: &ClarityName,
        sender: &StandardPrincipalData,
        arguments: &[Value],
        chain_tip: Option<&StacksBlockId>,
    ) -> Result<Value, Error> {
        let tip = chain_tip
            .map(|tip| tip.to_string())
            .unwrap_or_else(|| "latest".to_string());
        let path = format!(
            "/v3/contracts/fast-call-read/{contract_principal}/{contract_name}/{fn_name}?tip={tip}"
        );

        let url = self
            .endpoint
            .join(&path)
            .map_err(|err| Error::PathJoin(err, self.endpoint.clone(), Cow::Owned(path)))?;

        // Turns out that serializing clarity values to hex can panic. One
        // such case happens when the buff-data is too large, more than one
        // MBs worth. For our uses this should never happen.
        let arguments = arguments
            .iter()
            .map(|value| value.serialize_to_hex().map_err(Box::new))
            .collect::<Result<Vec<String>, _>>()
            .map_err(Error::ClarityValueSerialization)?;

        let body = CallReadRequest {
            sender: sender.to_string(),
            arguments,
        };

        tracing::debug!(
            %contract_principal,
            %contract_name,
            %fn_name,
            "Calling read-only function"
        );

        let response = self
            .client
            .post(url)
            .json(&body)
            .send()
            .await
            .map_err(Error::StacksNodeRequest)?;

        response
            .error_for_status()
            .map_err(Error::StacksNodeResponse)?
            .json::<CallReadResponse>()
            .await
            .map_err(Error::UnexpectedStacksResponse)
            .and_then(CallReadResponse::into_value)
    }

    /// Get the latest account info for the given address.
    ///
    /// This is done by making a `GET /v2/accounts/<principal>` request. In
    /// the request we specify that the nonce and balance proofs should not
    /// be included in the response.
    #[tracing::instrument(skip_all)]
    pub async fn get_account(&self, address: &StacksAddress) -> Result<AccountInfo, Error> {
        let path = format!("/v2/accounts/{address}?proof=0");
        let url = self
            .endpoint
            .join(&path)
            .map_err(|err| Error::PathJoin(err, self.endpoint.clone(), Cow::Owned(path)))?;

        tracing::debug!(%address, "fetching the latest account information");

        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(Error::StacksNodeRequest)?;

        response
            .error_for_status()
            .map_err(Error::StacksNodeResponse)?
            .json::<AccountEntryResponse>()
            .await
            .map_err(Error::UnexpectedStacksResponse)
            .and_then(AccountInfo::try_from)
    }

    /// Get node info from `GET /v2/info`.
    ///
    /// Used to discover the chain id (`network_id`) for wallet and transaction
    /// construction whenever a stacks RPC endpoint is configured.
    #[tracing::instrument(skip_all)]
    pub async fn get_node_info(&self) -> Result<NodeInfo, Error> {
        let path = "/v2/info";
        let url = self
            .endpoint
            .join(path)
            .map_err(|err| Error::PathJoin(err, self.endpoint.clone(), Cow::Borrowed(path)))?;

        tracing::debug!("fetching stacks node info");

        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(Error::StacksNodeRequest)?;

        response
            .error_for_status()
            .map_err(Error::StacksNodeResponse)?
            .json::<NodeInfo>()
            .await
            .map_err(Error::UnexpectedStacksResponse)
    }

    /// Submit a transaction to a Stacks node.
    ///
    /// This is done by making a POST /v2/transactions request to a Stacks
    /// node. That endpoint supports two different content-types in the
    /// request body: JSON, and an octet-stream. This function always sends
    /// the raw transaction bytes as an octet-stream.
    #[tracing::instrument(skip_all)]
    pub async fn submit_tx(&self, tx: &StacksTransaction) -> Result<SubmitTxResponse, Error> {
        let path = "/v2/transactions";
        let url = self
            .endpoint
            .join(path)
            .map_err(|err| Error::PathJoin(err, self.endpoint.clone(), Cow::Borrowed(path)))?;

        tracing::debug!(txid = %tx.txid(), "submitting transaction to the stacks node");
        let body = tx.serialize_to_vec();

        let response: reqwest::Response = self
            .client
            .post(url)
            .timeout(REQUEST_TIMEOUT)
            .header(CONTENT_TYPE, "application/octet-stream")
            .header(CONTENT_LENGTH, body.len())
            .body(body)
            .send()
            .await
            .map_err(Error::StacksNodeRequest)?;

        response
            .json()
            .await
            .map_err(Error::UnexpectedStacksResponse)
    }

    /// Get PoX information from `GET /v2/pox`.
    #[tracing::instrument(skip_all)]
    pub async fn get_pox_info(&self) -> Result<PoxInfo, Error> {
        let path = "/v2/pox";
        let url = self
            .endpoint
            .join(path)
            .map_err(|err| Error::PathJoin(err, self.endpoint.clone(), Cow::Borrowed(path)))?;

        tracing::debug!("fetching pox info");

        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(Error::StacksNodeRequest)?;

        response
            .error_for_status()
            .map_err(Error::StacksNodeResponse)?
            .json::<PoxInfo>()
            .await
            .map_err(Error::UnexpectedStacksResponse)
    }

    /// Get the Stacks block that computed the reward set of the given
    /// reward cycle, in the canonical Stacks chain, using
    /// `GET /v3/stacker_set_calculation_block/<reward-cycle>`.
    ///
    /// This endpoint was added in Stacks Core 4.1.1. It fails if the reward
    /// set has not been computed yet.
    #[tracing::instrument(skip_all, fields(%reward_cycle))]
    pub async fn get_reward_set_calculation_block(
        &self,
        reward_cycle: RewardCycle,
    ) -> Result<RewardSetCalculationBlock, Error> {
        let path = format!("/v3/stacker_set_calculation_block/{reward_cycle}");
        let url = self
            .endpoint
            .join(&path)
            .map_err(|err| Error::PathJoin(err, self.endpoint.clone(), Cow::Owned(path)))?;

        tracing::debug!("fetching the block that computed the reward set");

        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(Error::StacksNodeRequest)?;

        response
            .error_for_status()
            .map_err(Error::StacksNodeResponse)?
            .json::<RewardSetCalculationBlock>()
            .await
            .map_err(Error::UnexpectedStacksResponse)
    }

    /// Get the header of the given Nakamoto block, using
    /// `GET /v3/blocks/<block-id>`.
    ///
    /// The node returns the whole block, but we only decode its header,
    /// since hard forks change the encoding of transactions more often than
    /// the encoding of headers.
    #[tracing::instrument(skip_all, fields(%block_id))]
    pub async fn get_block_header(
        &self,
        block_id: &StacksBlockId,
    ) -> Result<NakamotoBlockHeader, Error> {
        let path = format!("/v3/blocks/{block_id}");
        let url = self
            .endpoint
            .join(&path)
            .map_err(|err| Error::PathJoin(err, self.endpoint.clone(), Cow::Owned(path)))?;

        tracing::debug!("fetching the stacks block");

        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(Error::StacksNodeRequest)?;

        let bytes = response
            .error_for_status()
            .map_err(Error::StacksNodeResponse)?
            .bytes()
            .await
            .map_err(Error::UnexpectedStacksResponse)?;

        // A block is its header followed by its transactions, so this
        // reads the header and leaves the transaction bytes unread.
        NakamotoBlockHeader::consensus_deserialize(&mut bytes.as_ref())
            .map_err(|error| Error::DecodeNakamotoBlockHeader(error, block_id.clone()))
    }

    /// Get the signer data in the given `sbtc-registry` contract, as of
    /// the given Stacks block.
    #[tracing::instrument(skip_all, fields(%chain_tip))]
    pub async fn get_sbtc_signer_data(
        &self,
        sbtc_registry: &QualifiedContractIdentifier,
        chain_tip: &StacksBlockId,
    ) -> Result<SignerSetInfo, Error> {
        let value = self
            .call_read(
                &sbtc_registry.issuer,
                &sbtc_registry.name,
                &ClarityName::from_literal("get-current-signer-data"),
                &sbtc_registry.issuer,
                &[],
                Some(chain_tip),
            )
            .await?;

        SignerSetInfo::try_from(value)
    }

    /// Retrieve the current signers' aggregate key from the `sbtc-registry`
    /// contract.
    pub async fn get_current_signers_aggregate_key(
        &self,
        sbtc_deployer: &StacksAddress,
    ) -> Result<Option<XOnlyPublicKey>, Error> {
        let value = self
            .get_data_var(
                sbtc_deployer,
                &ContractName::from_literal("sbtc-registry"),
                &ClarityName::from_literal("current-aggregate-pubkey"),
            )
            .await?;

        extract_aggregate_key(value)
    }
}

impl TryFrom<&Settings> for StacksClient {
    type Error = Error;

    fn try_from(value: &Settings) -> Result<Self, Self::Error> {
        let stacks_config = value
            .stacks
            .as_ref()
            .ok_or_else(|| Error::MissingStacksConfig)?;

        let auth_token = &stacks_config.auth_token;
        StacksClient::new(stacks_config.rpc_endpoint.clone(), auth_token)
    }
}

/// A deserializer for Clarity's [`Value`] type that deserializes a hex-encoded
/// string which was serialized using Clarity's consensus serialization format.
fn clarity_value_deserializer<'de, D>(deserializer: D) -> Result<Value, D::Error>
where
    D: Deserializer<'de>,
{
    Value::try_deserialize_hex_untyped(&String::deserialize(deserializer)?)
        .map_err(serde::de::Error::custom)
}

/// Extract a aggregate key from a Clarity value.
///
/// In the sbtc-registry smart contract, the aggregate key is stored in the
/// `current-aggregate-pubkey` data var and is initialized to the 0x00
/// byte, allowing use to distinguish between the initial value and an
/// actual public key in that case. Ok(None) is returned if the value is
/// the initial value.
fn extract_aggregate_key(value: Value) -> Result<Option<XOnlyPublicKey>, Error> {
    match value {
        Value::Sequence(SequenceData::Buffer(BuffData { data })) => {
            // The initial value of the data var is all zeros
            if data.as_slice() == [0u8] {
                Ok(None)
            } else {
                PublicKey::from_slice(&data)
                    .map(|key| Some(XOnlyPublicKey::from(key)))
                    .map_err(Error::InvalidPublicKey)
            }
        }
        _ => Err(Error::InvalidStacksResponse(
            "expected a buffer but got something else",
        )),
    }
}

#[cfg(test)]
mod tests {
    use bitcoin::NetworkKind;
    use bitcoin::PrivateKey;
    use bitcoin::secp256k1::SECP256K1;
    use clarity::types::Address;
    use clarity::vm::types::BuffData;
    use clarity::vm::types::SequenceData;
    use test_case::test_case;

    use super::*;

    /// Helper method for generating a list of public keys.
    fn generate_pubkeys(count: u16) -> Vec<PublicKey> {
        (0..count)
            .map(|_| {
                PublicKey::from_private_key(SECP256K1, &PrivateKey::generate(NetworkKind::Test))
            })
            .collect()
    }

    #[test]
    fn call_read_response_deserializes_empty_page() {
        let raw = r#"{"okay":true,"result":"0x070c00000002046e6578740904726f77730b00000000"}"#;
        let value = serde_json::from_str::<CallReadResponse>(raw)
            .unwrap()
            .into_value()
            .unwrap();

        let expected = Value::okay(Value::Tuple(
            clarity::vm::types::TupleData::from_data(vec![
                (ClarityName::from_literal("next"), Value::none()),
                (
                    ClarityName::from_literal("rows"),
                    Value::cons_list_unsanitized(Vec::new()).unwrap(),
                ),
            ])
            .unwrap(),
        ))
        .unwrap();

        assert_eq!(value, expected);
    }

    #[test]
    fn call_read_response_cost_exceeded_is_an_error() {
        let raw = r#"{"okay":false,"cause":"RuntimeCheck(CostBalanceExceeded(ExecutionCost { write_length: 0, write_count: 0, read_length: 206311, read_count: 7, runtime: 210725 }, ExecutionCost { write_length: 0, write_count: 0, read_length: 200000, read_count: 100, runtime: 1000000000 }))"}"#;
        let err = serde_json::from_str::<CallReadResponse>(raw)
            .unwrap()
            .into_value()
            .unwrap_err();

        match err {
            Error::ReadOnlyCallFailed(cause) => {
                assert!(cause.is_some_and(|cause| cause.contains("CostBalanceExceeded")));
            }
            other => panic!("unexpected error: {other:?}"),
        }
    }

    #[test_case(false; "some")]
    #[test_case(true; "none")]
    #[tokio::test]
    async fn get_current_signers_aggregate_key_works(return_none: bool) {
        let aggregate_key = generate_pubkeys(1)[0];

        let (data, expected) = if return_none {
            // 0x00 is the initial value of the signers' aggregate key in
            // the sbtc-registry contract, and
            // get_current_signers_aggregate_key should return None when we
            // receive it.
            (vec![0], None)
        } else {
            (
                aggregate_key.inner.serialize().to_vec(),
                Some(aggregate_key.into()),
            )
        };
        let aggregate_key_clarity = Value::Sequence(SequenceData::Buffer(BuffData { data }));

        // The format of the response JSON is `{"data": "0x<serialized-value>"}` (excluding the proof).
        let raw_json_response = format!(
            r#"{{"data":"0x{}"}}"#,
            Value::serialize_to_hex(&aggregate_key_clarity).expect("failed to serialize value")
        );

        // Setup our mock server
        let mut stacks_node_server = mockito::Server::new_async().await;
        let mock = stacks_node_server
            .mock("GET", "/v2/data_var/ST1PQHQKV0RJXZFY1DGX8MNSNYVE3VGZJSRTPGZGM/sbtc-registry/current-aggregate-pubkey?proof=0")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(&raw_json_response)
            .expect(1)
            .create();

        // Setup our Stacks client
        let client_url = url::Url::parse(stacks_node_server.url().as_str()).unwrap();
        let client = StacksClient::new(client_url, "").unwrap();

        let sbtc_deployer =
            StacksAddress::from_string("ST1PQHQKV0RJXZFY1DGX8MNSNYVE3VGZJSRTPGZGM").unwrap();

        // Make the request to the mock server
        let resp = client
            .get_current_signers_aggregate_key(&sbtc_deployer)
            .await
            .unwrap();

        // Assert that the response is what we expect
        assert_eq!(resp, expected);
        mock.assert();
    }

    #[test_case("0x1A3B5C7D9E", 112665066910; "uppercase-112665066910")]
    #[test_case("0x1a3b5c7d9e", 112665066910; "lowercase-112665066910")]
    #[test_case("1a3b5c7d9e", 112665066910; "no-prefix-lowercase-112665066910")]
    #[test_case("0xF0", 240; "uppercase-240")]
    #[test_case("f0", 240; "no-prefix-lowercase-240")]
    fn parsing_integers(hex: &str, expected: u128) {
        let actual = parse_hex_u128(hex).unwrap();
        assert_eq!(actual, expected);
    }

    #[test_case(""; "empty-string")]
    #[test_case("0x"; "almost-empty-string")]
    #[test_case("ZZZ"; "invalid hex")]
    fn parsing_integers_bad_input(hex: &str) {
        assert!(parse_hex_u128(hex).is_err());
    }

    #[tokio::test]
    async fn get_account_happy_path() {
        let address =
            StacksAddress::from_string("ST1PQHQKV0RJXZFY1DGX8MNSNYVE3VGZJSRTPGZGM").unwrap();

        let raw_json_response = r#"{
            "balance": "0x64",
            "locked": "0x0a",
            "unlock_height": 100,
            "nonce": 7
        }"#;

        let mut stacks_node_server = mockito::Server::new_async().await;
        let path = format!("/v2/accounts/{address}?proof=0");
        let mock = stacks_node_server
            .mock("GET", path.as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(raw_json_response)
            .expect(1)
            .create();

        let client_url = url::Url::parse(stacks_node_server.url().as_str()).unwrap();
        let client = StacksClient::new(client_url, "").unwrap();

        let account = client.get_account(&address).await.unwrap();
        assert_eq!(
            account,
            AccountInfo {
                balance: 100,
                locked: 10,
                unlock_height: 100,
                nonce: 7,
            }
        );
        mock.assert();
    }

    /// Check that we can parse the response from
    /// `GET /v3/stacker_set_calculation_block/<reward-cycle>`. The body is
    /// the example from the Stacks Core docs [1].
    ///
    /// [1]: <https://github.com/stacks-network/stacks-core/blob/4.1.1/docs/rpc/components/examples/get-stacker-set-calculation-block.example.json>
    #[tokio::test]
    async fn get_reward_set_calculation_block_works() {
        let block_id = "2d7d4a4a1f1b1d1f6c1d3f0f6a3b0c1e9a2f4d5c6b7a8e9f0a1b2c3d4e5f6a7b";
        let body = serde_json::json!({
            "reward_cycle": 22,
            "block_id": block_id,
            "block_hash": "7c1e9a2f4d5c6b7a8e9f0a1b2c3d4e5f6a7b2d7d4a4a1f1b1d1f6c1d3f0f6a3b",
            "consensus_hash": "4c5a49be0e34dc603b66f090fd07d28a2f76a2ad",
            "block_height": 1234,
            "burn_block_hash": "000000000000000000013d6c3b1f5a1e0c2b4d6f8a9c7e5d3b1f0a2c4e6d8b0a",
            "burn_block_height": 2196,
        });

        let mut stacks_node_server = mockito::Server::new_async().await;
        let mock = stacks_node_server
            .mock("GET", "/v3/stacker_set_calculation_block/22")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body.to_string())
            .expect(1)
            .create_async()
            .await;

        let client_url = url::Url::parse(stacks_node_server.url().as_str()).unwrap();
        let client = StacksClient::new(client_url, "").unwrap();

        let calculation_block = client
            .get_reward_set_calculation_block(RewardCycle::new(22))
            .await
            .unwrap();

        let expected = RewardSetCalculationBlock {
            block_id: StacksBlockId::from_hex(block_id).unwrap(),
            bitcoin_block_height: 2196,
        };
        assert_eq!(calculation_block, expected);
        mock.assert_async().await;
    }

    /// Check that we only decode the header of the block returned by
    /// `GET /v3/blocks/<block-id>`. The bytes after the header are not
    /// valid transactions, as could happen after a hard fork that changes
    /// the transaction encoding, and we should not care.
    #[tokio::test]
    async fn get_block_header_ignores_the_transactions() {
        let header = NakamotoBlockHeader {
            chain_length: 10,
            parent_block_id: StacksBlockId([2; 32]),
            ..NakamotoBlockHeader::empty()
        };
        let mut body = header.serialize_to_vec();
        body.extend_from_slice(&[0xFF; 64]);

        let mut stacks_node_server = mockito::Server::new_async().await;
        let path = format!("/v3/blocks/{}", header.block_id());
        let mock = stacks_node_server
            .mock("GET", path.as_str())
            .with_status(200)
            .with_header("content-type", "application/octet-stream")
            .with_body(body)
            .expect(1)
            .create_async()
            .await;

        let client_url = url::Url::parse(stacks_node_server.url().as_str()).unwrap();
        let client = StacksClient::new(client_url, "").unwrap();

        let block_header = client.get_block_header(&header.block_id()).await.unwrap();
        assert_eq!(block_header, header);
        mock.assert_async().await;
    }

    #[tokio::test]
    async fn get_node_info_returns_network_id() {
        // Minimal /v2/info body; serde ignores unknown fields.
        let raw_json_response = r#"{
            "peer_version": 4207599117,
            "pox_consensus": "dfe87cfd31c1a67fa8b989c83b79aa476e616758",
            "burn_block_height": 859080,
            "stable_pox_consensus": "c37cfa14d83c0e8dd87b8060adaf326dd60826d1",
            "stable_burn_block_height": 859073,
            "server_version": "stacks-node 0.0.1",
            "network_id": 2147483648,
            "parent_network_id": 3652501241,
            "stacks_tip_height": 123,
            "stacks_tip": "b5f9aa4423ffa7abb585fc00e2783c40225597ec112ee618db86ae23dbbbe88c",
            "stacks_tip_consensus_hash": "dfe87cfd31c1a67fa8b989c83b79aa476e616758",
            "genesis_chainstate_hash": "74237aa196aa178594804234417b84c7b4473cff69045cb7c5abf34e580ea427",
            "unanchored_tip": null,
            "unanchored_seq": null,
            "tenure_height": 100,
            "exit_at_block_height": null,
            "is_fully_synced": true
        }"#;

        let mut stacks_node_server = mockito::Server::new_async().await;
        let mock = stacks_node_server
            .mock("GET", "/v2/info")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(raw_json_response)
            .expect(1)
            .create();

        let client_url = url::Url::parse(stacks_node_server.url().as_str()).unwrap();
        let client = StacksClient::new(client_url, "").unwrap();

        let info = client.get_node_info().await.unwrap();
        assert_eq!(info.chain_id, blockstack_lib::core::CHAIN_ID_TESTNET);
        assert_eq!(
            info.stacks_tip,
            BlockHeaderHash::from_hex(
                "b5f9aa4423ffa7abb585fc00e2783c40225597ec112ee618db86ae23dbbbe88c"
            )
            .unwrap()
        );
        assert_eq!(
            info.stacks_tip_consensus_hash,
            ConsensusHash::from_hex("dfe87cfd31c1a67fa8b989c83b79aa476e616758").unwrap()
        );
        mock.assert();
    }

    #[tokio::test]
    async fn auth_token_is_sent_as_authorization_header() {
        let raw_json_response = r#"{
            "network_id": 2147483648,
            "stacks_tip": "b5f9aa4423ffa7abb585fc00e2783c40225597ec112ee618db86ae23dbbbe88c",
            "stacks_tip_consensus_hash": "dfe87cfd31c1a67fa8b989c83b79aa476e616758"
        }"#;

        let mut stacks_node_server = mockito::Server::new_async().await;
        let mock = stacks_node_server
            .mock("GET", "/v2/info")
            .match_header("authorization", "s3cret")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(raw_json_response)
            .expect(1)
            .create();

        let client_url = url::Url::parse(stacks_node_server.url().as_str()).unwrap();
        let client = StacksClient::new(client_url, "s3cret").unwrap();

        client.get_node_info().await.unwrap();
        mock.assert();
    }

    #[tokio::test]
    async fn missing_auth_token_omits_authorization_header() {
        let raw_json_response = r#"{
            "network_id": 2147483648,
            "stacks_tip": "b5f9aa4423ffa7abb585fc00e2783c40225597ec112ee618db86ae23dbbbe88c",
            "stacks_tip_consensus_hash": "dfe87cfd31c1a67fa8b989c83b79aa476e616758"
        }"#;

        let mut stacks_node_server = mockito::Server::new_async().await;
        let mock = stacks_node_server
            .mock("GET", "/v2/info")
            .match_header("authorization", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(raw_json_response)
            .expect(1)
            .create();

        let client_url = url::Url::parse(stacks_node_server.url().as_str()).unwrap();
        let client = StacksClient::new(client_url, "").unwrap();

        client.get_node_info().await.unwrap();
        mock.assert();
    }

    /// Return the `get-current-signer-data` tuple with the given signer
    /// set entries and signature threshold.
    fn signer_data_value(signer_set: Vec<Value>, signature_threshold: u128) -> Value {
        let tuple = clarity::vm::types::TupleData::from_data(vec![
            (
                ClarityName::from_literal("current-signer-set"),
                Value::cons_list_unsanitized(signer_set).unwrap(),
            ),
            (
                ClarityName::from_literal("current-aggregate-pubkey"),
                Value::buff_from(vec![0xFF; 33]).unwrap(),
            ),
            (
                ClarityName::from_literal("current-signature-threshold"),
                Value::UInt(signature_threshold),
            ),
        ])
        .unwrap();
        Value::Tuple(tuple)
    }

    /// Check that we parse the signer data from the `sbtc-registry`, and
    /// keep the aggregate key bytes as they are even when they are not a
    /// public key.
    #[test]
    fn signer_set_info_parses_the_signer_data() {
        let public_keys = generate_pubkeys(2);
        let signer_set = public_keys
            .iter()
            .map(|key| Value::buff_from(key.to_bytes()).unwrap())
            .collect();
        let value = signer_data_value(signer_set, u128::from(u16::MAX));

        let signer_data = SignerSetInfo::try_from(value).unwrap();

        assert_eq!(signer_data.signer_public_keys, public_keys);
        assert_eq!(signer_data.signatures_required, u16::MAX);
        assert_eq!(signer_data.aggregate_key, vec![0xFF; 33]);
    }

    /// Check that we reject a signer set with an entry that is not a
    /// buffer.
    #[test]
    fn signer_set_info_rejects_a_non_buffer_signer() {
        let value = signer_data_value(vec![Value::UInt(1)], 1);

        let result = SignerSetInfo::try_from(value);

        std::assert_matches!(result, Err(Error::InvalidStacksResponse(_)));
    }

    /// Check that a `GET /v2/pox` response from a node that predates
    /// PoX-5, which may leave out the PoX-5 fields or send an empty
    /// registry contract, has no PoX-5 contract or sBTC registry.
    #[test_case(None; "no pox-5 fields")]
    #[test_case(Some(""); "empty registry contract")]
    fn pox_info_without_pox_5(registry_contract: Option<&str>) {
        let mut body = serde_json::json!({
            "current_cycle": { "id": 5 },
            "epochs": [{ "epoch_id": "Epoch33", "start_height": 0 }],
        });
        if let Some(registry_contract) = registry_contract {
            body["pox_5_sbtc_registry_contract"] = registry_contract.into();
            body["contract_versions"] = serde_json::json!([{
                "contract_id": "SP000000000000000000002Q6VF78.pox-4",
                "activation_burnchain_block_height": 0,
                "first_reward_cycle_id": 0,
            }]);
        }

        let pox_info: PoxInfo = serde_json::from_value(body).unwrap();

        assert_eq!(pox_info.current_cycle.id, RewardCycle::new(5));
        assert_eq!(pox_info.pox_5_sbtc_registry_contract, None);
        assert_eq!(pox_info.pox_5_contract(), None);
    }

    /// Check that we find the PoX-5 contract among the PoX contracts in a
    /// `GET /v2/pox` response, along with the sBTC registry contract.
    #[test]
    fn pox_info_with_pox_5() {
        let body = serde_json::json!({
            "current_cycle": { "id": 5 },
            "epochs": [{ "epoch_id": "Epoch40", "start_height": 0 }],
            "pox_5_sbtc_registry_contract": "SP000000000000000000002Q6VF78.sbtc-registry",
            "contract_versions": [
                {
                    "contract_id": "SP000000000000000000002Q6VF78.pox-4",
                    "activation_burnchain_block_height": 0,
                    "first_reward_cycle_id": 0,
                },
                {
                    "contract_id": "SP000000000000000000002Q6VF78.pox-5",
                    "activation_burnchain_block_height": 41,
                    "first_reward_cycle_id": 5,
                },
            ],
        });

        let pox_info: PoxInfo = serde_json::from_value(body).unwrap();

        let pox_5 = pox_info.pox_5_contract().unwrap();
        assert_eq!(pox_5.contract.name.as_str(), POX_5_NAME);
        assert_eq!(pox_5.first_reward_cycle, RewardCycle::new(5));
        let registry = pox_info.pox_5_sbtc_registry_contract.unwrap();
        assert_eq!(registry.name.as_str(), "sbtc-registry");
    }
}
