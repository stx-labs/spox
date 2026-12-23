//! Client for the on-chain deposit address registry.

use bitcoin::ScriptBuf;
use bitcoin::opcodes;
use clarity::vm::ClarityName;
use clarity::vm::Value;
use clarity::vm::types::ListData;
use clarity::vm::types::ListTypeData;
use clarity::vm::types::QualifiedContractIdentifier;
use clarity::vm::types::SequenceData;
use clarity::vm::types::TupleData;
use sbtc::deposits::DepositScriptInputs;
use sbtc::deposits::ReclaimScriptInputs;

use crate::error::Error;
use crate::stacks::clarity::ClarityTuple;
use crate::stacks::node::StacksClient;
use crate::storage::model::MonitoredDeposit;
use crate::storage::model::MonitoredDepositSource;
use crate::storage::model::VersionedDepositScriptInputs;

/// Maximum number of registered addresses that can be fetched in a single call
pub const GET_ADDRESSES_MAX_IDS: u32 = 400;

/// A raw deposit address scripts. The scripts may be invalid deposit scripts.
#[derive(Debug, Clone, PartialEq)]
pub struct RawRegisteredDepositScripts {
    /// Deposit script bytes
    pub deposit_script: Vec<u8>,
    /// Reclaim script bytes
    pub reclaim_script: Vec<u8>,
}

/// A raw deposit address from the registry. The input scripts may be invalid.
#[derive(Debug, Clone, PartialEq)]
pub struct RawRegisteredDeposit {
    /// Registered deposit ID
    pub id: u64,
    /// Deposit scripts, if the ID is registered
    pub address: Option<RawRegisteredDepositScripts>,
}

/// Client for querying the on-chain deposit address registry contract.
#[derive(Debug, Clone)]
pub struct DepositAddressRegistry {
    /// The contract identifier of the registry smart contract.
    contract: QualifiedContractIdentifier,
    /// The client used to make the requests.
    client: StacksClient,
}

impl DepositAddressRegistry {
    /// Create a new deposit address registry
    pub fn new(contract: QualifiedContractIdentifier, client: StacksClient) -> Self {
        Self { contract, client }
    }

    /// Get the next address id from the registry
    pub async fn get_next_address_id(&self) -> Result<u64, Error> {
        let result = self
            .client
            .call_read(
                &self.contract.issuer,
                &self.contract.name,
                &ClarityName::from_literal("get-next-address-id"),
                &self.contract.issuer,
                &[],
                None,
            )
            .await?;

        match result {
            Value::UInt(id) => {
                u64::try_from(id).map_err(|_| Error::InvalidStacksResponse("uint is too large"))
            }
            _ => Err(Error::InvalidStacksResponse("did not get a uint")),
        }
    }

    /// Get the registered addresses from the registry for the given IDs
    pub async fn get_addresses(&self, ids: &[u64]) -> Result<Vec<RawRegisteredDeposit>, Error> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        if ids.len() > GET_ADDRESSES_MAX_IDS as usize {
            return Err(Error::TooManyAddressIDs(ids.len(), GET_ADDRESSES_MAX_IDS));
        }

        let list_data: Vec<Value> = ids.iter().map(|v| Value::UInt(*v as u128)).collect();

        let list_type = ListTypeData::new_list(
            clarity::vm::types::TypeSignature::UIntType,
            GET_ADDRESSES_MAX_IDS,
        )
        .map_err(|e| Error::ClarityBadList(Box::new(e)))?;

        let list = Value::list_with_type(
            &clarity::types::StacksEpochId::latest(),
            list_data,
            list_type,
        )
        .map_err(|e| Error::ClarityBadList(Box::new(e)))?;

        let arguments = [list];
        let result = self
            .client
            .call_read(
                &self.contract.issuer,
                &self.contract.name,
                &ClarityName::from_literal("get-addresses"),
                &self.contract.issuer,
                &arguments,
                None,
            )
            .await?;

        let Value::Sequence(SequenceData::List(ListData { data, .. })) = result else {
            return Err(Error::InvalidStacksResponse("did not get a list"));
        };

        data.into_iter()
            .map(RawRegisteredDeposit::try_from)
            .collect()
    }
}

impl TryFrom<Value> for RawRegisteredDepositScripts {
    type Error = Error;
    fn try_from(value: Value) -> Result<Self, Self::Error> {
        let Value::Tuple(TupleData { data_map, .. }) = value else {
            return Err(Error::InvalidStacksResponse("did not get an address tuple"));
        };

        let mut clarity_map = ClarityTuple::new(data_map);

        let deposit_script = clarity_map.remove_buff("deposit-script")?;
        let reclaim_script = clarity_map.remove_buff("reclaim-script")?;
        Ok(RawRegisteredDepositScripts { deposit_script, reclaim_script })
    }
}

impl TryFrom<Value> for RawRegisteredDeposit {
    type Error = Error;
    fn try_from(value: Value) -> Result<Self, Self::Error> {
        let mut clarity_map = ClarityTuple::try_from(value)?;

        let id = clarity_map.remove_uint("id")?;
        let address = clarity_map
            .remove_option("address")?
            .map(RawRegisteredDepositScripts::try_from)
            .transpose()?;

        Ok(RawRegisteredDeposit {
            id: u64::try_from(id).map_err(|_| Error::InvalidStacksResponse("uint is too large"))?,
            address,
        })
    }
}

/// Convert a registry entry into a monitored deposit.
///
/// # Notes
///
/// The registry contract only stores the deposit and reclaim scripts,
/// which is enough for v1 deposit scripts. v2 deposit scripts only commit
/// to a hash of the recipient and max fee, so we cannot recover those
/// values from the scripts alone, and we parse every registry entry as a
/// v1 deposit.
impl TryFrom<RawRegisteredDeposit> for MonitoredDeposit {
    type Error = Error;
    fn try_from(deposit: RawRegisteredDeposit) -> Result<Self, Self::Error> {
        let Some(address) = deposit.address else {
            return Err(Error::MissingAddressScripts);
        };

        let deposit_script = ScriptBuf::from_bytes(address.deposit_script);
        if deposit_script.as_bytes().first() == Some(&opcodes::all::OP_SIZE.to_u8()) {
            return Err(Error::UnsupportedRegistryV2Deposit);
        }
        let deposit_script_inputs =
            VersionedDepositScriptInputs::V1(DepositScriptInputs::parse(&deposit_script)?);
        let reclaim_script_inputs =
            ReclaimScriptInputs::parse(&ScriptBuf::from_bytes(address.reclaim_script))?;

        Ok(MonitoredDeposit {
            source: MonitoredDepositSource::Registry(deposit.id),
            deposit_script_inputs,
            reclaim_script_inputs,
        })
    }
}

#[cfg(test)]
mod tests {
    use bitcoin::NetworkKind;
    use bitcoin::PrivateKey;
    use bitcoin::PublicKey;
    use bitcoin::secp256k1::SECP256K1;
    use bitcoincore_rpc::jsonrpc::serde_json;
    use clarity::types::StacksEpochId;
    use clarity::vm::types::OptionalData;
    use clarity::vm::types::PrincipalData;

    use super::*;

    /// A v2 script in the registry gets an explicit error instead of a
    /// misleading v1 parsing error.
    #[test]
    fn v2_registry_deposit_is_rejected_explicitly() {
        let deposit = RawRegisteredDeposit {
            id: 1,
            address: Some(RawRegisteredDepositScripts {
                deposit_script: vec![opcodes::all::OP_SIZE.to_u8()],
                reclaim_script: vec![],
            }),
        };
        std::assert_matches!(
            MonitoredDeposit::try_from(deposit),
            Err(Error::UnsupportedRegistryV2Deposit)
        );
    }

    impl From<&RawRegisteredDepositScripts> for Value {
        fn from(value: &RawRegisteredDepositScripts) -> Self {
            let tuple_entries = vec![
                (
                    ClarityName::from_literal("deposit-script"),
                    Value::buff_from(value.deposit_script.clone()).unwrap(),
                ),
                (
                    ClarityName::from_literal("reclaim-script"),
                    Value::buff_from(value.reclaim_script.clone()).unwrap(),
                ),
            ];
            Value::Tuple(TupleData::from_data(tuple_entries).unwrap())
        }
    }

    impl From<&RawRegisteredDeposit> for Value {
        fn from(value: &RawRegisteredDeposit) -> Self {
            let address = value
                .address
                .as_ref()
                .map(|scripts| Box::new(scripts.into()));
            let tuple_entries = vec![
                (
                    ClarityName::from_literal("id"),
                    Value::UInt(value.id as u128),
                ),
                (
                    ClarityName::from_literal("address"),
                    Value::Optional(OptionalData { data: address }),
                ),
            ];
            Value::Tuple(TupleData::from_data(tuple_entries).unwrap())
        }
    }

    #[tokio::test]
    async fn get_next_address_id_works() {
        let next_id: u64 = 42;

        let clarity_value = Value::UInt(next_id as u128);
        let raw_json_response = format!(
            r#"{{"okay": true, "result":"0x{}"}}"#,
            clarity_value.serialize_to_hex().unwrap(),
        );

        // Setup our mock server
        let mut stacks_node_server = mockito::Server::new_async().await;
        let mock = stacks_node_server
            .mock("POST", "/v3/contracts/fast-call-read/ST2SBXRBJJTH7GV5J93HJ62W2NRRQ46XYBK92Y039/registry/get-next-address-id?tip=latest")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(&raw_json_response)
            .expect(1)
            .create();

        // Setup our Stacks client
        let client_url = url::Url::parse(stacks_node_server.url().as_str()).unwrap();
        let client = StacksClient::new(client_url, "").unwrap();

        // Setup our registry
        let registry = DepositAddressRegistry::new(
            QualifiedContractIdentifier::parse(
                "ST2SBXRBJJTH7GV5J93HJ62W2NRRQ46XYBK92Y039.registry",
            )
            .unwrap(),
            client.clone(),
        );

        // Make the request to the mock server
        let resp = registry.get_next_address_id().await.unwrap();

        // Assert that the response is what we expect
        assert_eq!(resp, next_id);
        mock.assert();
    }

    #[tokio::test]
    async fn get_addresses_works() {
        let signers_public_key =
            PublicKey::from_private_key(SECP256K1, &PrivateKey::generate(NetworkKind::Test)).into();
        let deposit = MonitoredDeposit {
            source: MonitoredDepositSource::Registry(123),
            deposit_script_inputs: VersionedDepositScriptInputs::V1(DepositScriptInputs {
                signers_public_key,
                recipient: crate::storage::model::as_principal_data(
                    &PrincipalData::parse("ST2FQWJMF9CGPW34ZWK8FEPNK072NEV1VKRNBBMJ9").unwrap(),
                )
                .unwrap(),
                max_fee: 456,
            }),
            reclaim_script_inputs: ReclaimScriptInputs::try_new(
                987,
                ScriptBuf::from_hex("7551").unwrap(), // OP_DROP OP_TRUE
            )
            .unwrap(),
        };

        let raw_deposit_1 = RawRegisteredDeposit {
            id: 123,
            address: Some(RawRegisteredDepositScripts {
                deposit_script: deposit.deposit_script_inputs.deposit_script().to_bytes(),
                reclaim_script: deposit.reclaim_script_inputs.reclaim_script().to_bytes(),
            }),
        };
        let raw_deposit_2 = RawRegisteredDeposit { id: 124, address: None };

        let clarity_deposit_1: Value = (&raw_deposit_1).into();
        let clarity_deposit_2: Value = (&raw_deposit_2).into();

        let list_type = ListTypeData::new_list(
            clarity::vm::types::TypeSignature::TupleType(
                clarity_deposit_1
                    .clone()
                    .expect_tuple()
                    .unwrap()
                    .type_signature,
            ),
            GET_ADDRESSES_MAX_IDS,
        )
        .unwrap();

        let clarity_value = Value::list_with_type(
            &StacksEpochId::latest(),
            vec![clarity_deposit_1, clarity_deposit_2],
            list_type,
        )
        .unwrap();

        let raw_json_response = format!(
            r#"{{"okay": true, "result":"0x{}"}}"#,
            clarity_value.serialize_to_hex().unwrap(),
        );

        let request_ids = vec![raw_deposit_1.id, raw_deposit_2.id];

        // Setup our mock server
        let mut stacks_node_server = mockito::Server::new_async().await;

        let serialized_request_ids = Value::cons_list(
            request_ids
                .iter()
                .map(|v| Value::UInt(*v as u128))
                .collect(),
            &StacksEpochId::latest(),
        )
        .unwrap()
        .serialize_to_hex()
        .unwrap();

        let mock = stacks_node_server
            .mock("POST", "/v3/contracts/fast-call-read/ST2SBXRBJJTH7GV5J93HJ62W2NRRQ46XYBK92Y039/registry/get-addresses?tip=latest")
            .match_body(mockito::Matcher::PartialJson(serde_json::json!({
                "arguments": [serialized_request_ids]
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(&raw_json_response)
            .expect(1)
            .create();

        // Setup our Stacks client
        let client_url = url::Url::parse(stacks_node_server.url().as_str()).unwrap();
        let client = StacksClient::new(client_url, "").unwrap();

        // Setup our registry
        let registry = DepositAddressRegistry::new(
            QualifiedContractIdentifier::parse(
                "ST2SBXRBJJTH7GV5J93HJ62W2NRRQ46XYBK92Y039.registry",
            )
            .unwrap(),
            client.clone(),
        );

        // Make the request to the mock server
        let result = registry.get_addresses(&request_ids).await.unwrap();

        // Assert that the response is what we expect
        assert_eq!(result, vec![raw_deposit_1, raw_deposit_2]);
        let [result_1, result_2] = result.try_into().unwrap();

        assert_eq!(MonitoredDeposit::try_from(result_1).unwrap(), deposit);
        std::assert_matches!(
            MonitoredDeposit::try_from(result_2),
            Err(Error::MissingAddressScripts)
        );

        mock.assert();
    }
}
