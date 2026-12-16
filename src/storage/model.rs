//! Data models used in spox.

use bitcoin::ScriptBuf;
use sbtc::deposits::DepositScriptInputs;
use sbtc::deposits::DepositScriptInputsV2;
use sbtc::deposits::ReclaimScriptInputs;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::config::DepositSigners;
use crate::config::MonitoredDepositConfig;
use crate::error::Error;
use crate::stacks::node::RewardCycle;

/// The source for a deposit
#[derive(Debug, Clone, PartialEq)]
pub enum MonitoredDepositSource {
    /// Address is configured in the config file (with this alias)
    Config(String),
    /// Address is registered on the smart contract registry (with this ID)
    Registry(u64),
    /// Address is the sBTC deposit address in the PoX reward set of this
    /// reward cycle, which Stacks miners pay during the reward cycle.
    RewardCycle(RewardCycle),
}

/// The deposit script inputs of a monitored deposit, for each supported
/// deposit script version.
#[derive(Debug, Clone, PartialEq)]
pub enum VersionedDepositScriptInputs {
    /// The inputs of a v1 deposit script. These scripts are locked by the
    /// signers' aggregate key and encode the recipient and max fee in the
    /// script itself.
    V1(DepositScriptInputs),
    /// The inputs of a v2 deposit script. These scripts are locked by the
    /// signers' key set and only commit to a hash of the recipient and max
    /// fee, so Emily needs those values alongside the deposit script.
    V2(DepositScriptInputsV2),
}

impl VersionedDepositScriptInputs {
    /// Construct the deposit script.
    pub fn deposit_script(&self) -> ScriptBuf {
        match self {
            Self::V1(inputs) => inputs.deposit_script(),
            Self::V2(inputs) => inputs.deposit_script(),
        }
    }
}

/// A deposit address to monitor
#[derive(Debug, Clone, PartialEq)]
pub struct MonitoredDeposit {
    /// Monitored deposit source
    pub source: MonitoredDepositSource,
    /// Deposit script inputs
    pub deposit_script_inputs: VersionedDepositScriptInputs,
    /// Reclaim script inputs
    pub reclaim_script_inputs: ReclaimScriptInputs,
}

impl MonitoredDeposit {
    /// Get the scriptPubKey for this deposit address.
    ///
    /// # Notes
    ///
    /// v1 and v2 deposits use different NUMS keys for the taproot
    /// key-spend path, so the same scripts give different scriptPubKeys
    /// depending on the version.
    pub fn to_script_pubkey(&self) -> ScriptBuf {
        let deposit_script = self.deposit_script_inputs.deposit_script();
        let reclaim_script = self.reclaim_script_inputs.reclaim_script();
        match self.deposit_script_inputs {
            VersionedDepositScriptInputs::V1(_) => {
                sbtc::deposits::to_script_pubkey(deposit_script, reclaim_script)
            }
            VersionedDepositScriptInputs::V2(_) => {
                sbtc::deposits::to_v2_script_pubkey(deposit_script, reclaim_script)
            }
        }
    }
}

/// Convert a principal between our version of the clarity crate and the
/// version used by the sbtc crate, in either direction.
pub fn as_principal_data<S, T>(principal: &S) -> Result<T, Error>
where
    S: Serialize,
    T: DeserializeOwned,
{
    let value = serde_json::to_value(principal).map_err(Error::PrincipalDataSerdeJson)?;
    serde_json::from_value(value).map_err(Error::PrincipalDataSerdeJson)
}

impl TryFrom<(&String, &MonitoredDepositConfig)> for MonitoredDeposit {
    type Error = Error;

    fn try_from((alias, deposit): (&String, &MonitoredDepositConfig)) -> Result<Self, Self::Error> {
        let deposit = deposit.clone();
        let recipient = as_principal_data(&deposit.recipient)?;
        let deposit_script_inputs = match deposit.signers {
            DepositSigners::V1 { signers_xonly } => {
                VersionedDepositScriptInputs::V1(DepositScriptInputs {
                    signers_public_key: signers_xonly,
                    recipient,
                    max_fee: deposit.max_fee,
                })
            }
            DepositSigners::V2 { signer_key_set } => {
                VersionedDepositScriptInputs::V2(DepositScriptInputsV2 {
                    signer_key_set,
                    recipient,
                    max_fee: deposit.max_fee,
                })
            }
        };

        Ok(MonitoredDeposit {
            source: MonitoredDepositSource::Config(alias.clone()),
            deposit_script_inputs,
            reclaim_script_inputs: ReclaimScriptInputs::try_new(
                deposit.lock_time,
                deposit.reclaim_script,
            )?,
        })
    }
}
