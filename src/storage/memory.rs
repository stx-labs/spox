//! In-memory implementation of the Storage trait

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::sync::Mutex;

use bitcoin::ScriptBuf;

use crate::error::Error;
use crate::storage::Storage;
use crate::storage::model::MonitoredDeposit;
use crate::storage::model::MonitoredDepositSource;

/// A store wrapped in an Arc<Mutex<...>> for interior mutability
pub type SharedStore = Arc<Mutex<Store>>;

/// In-memory store
#[derive(Debug, Default)]
pub struct Store {
    last_next_address_id: u64,
    monitored: HashMap<ScriptBuf, MonitoredDeposit>,
}

impl Store {
    /// Create an empty store wrapped in an Arc<Mutex<...>>
    pub fn new_shared() -> SharedStore {
        Arc::new(Mutex::new(Self::default()))
    }
}

/// Storage trait implementation for the in-memory store
impl Storage for SharedStore {
    /// Add a monitored deposit. If the script pubkey already exists it's a
    /// nop, unless the existing deposit is from a PoX reward cycle, in
    /// which case the new deposit replaces it. Otherwise, the deposit would
    /// stop being monitored when its reward cycle ages out.
    fn add(&self, monitored_deposit: MonitoredDeposit) -> Result<(), Error> {
        let mut store = self.lock().map_err(|_| Error::PoisonedMutex)?;

        let key = monitored_deposit.to_script_pubkey();
        match store.monitored.entry(key) {
            Entry::Occupied(mut entry) => {
                let is_reward_cycle_deposit =
                    matches!(entry.get().source, MonitoredDepositSource::RewardCycle(_));
                if is_reward_cycle_deposit {
                    entry.insert(monitored_deposit);
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(monitored_deposit);
            }
        }
        Ok(())
    }

    /// Get a monitored deposit by script pubkey.
    fn get_by_script(&self, script: &ScriptBuf) -> Result<Option<MonitoredDeposit>, Error> {
        let store = self.lock().map_err(|_| Error::PoisonedMutex)?;

        Ok(store.monitored.get(script).cloned())
    }

    /// Get the script pubkeys for monitored deposits
    fn get_scripts(&self) -> Result<Vec<ScriptBuf>, Error> {
        let store = self.lock().map_err(|_| Error::PoisonedMutex)?;

        Ok(store.monitored.keys().cloned().collect())
    }

    /// Replace the monitored deposits whose source is a PoX reward cycle
    /// with the given ones.
    fn set_reward_cycle_deposits(
        &self,
        monitored_deposits: Vec<MonitoredDeposit>,
    ) -> Result<(), Error> {
        let mut store = self.lock().map_err(|_| Error::PoisonedMutex)?;

        store.monitored.retain(|_, monitored_deposit| {
            !matches!(
                monitored_deposit.source,
                MonitoredDepositSource::RewardCycle(_)
            )
        });
        for monitored_deposit in monitored_deposits {
            let key = monitored_deposit.to_script_pubkey();
            store.monitored.entry(key).or_insert(monitored_deposit);
        }
        Ok(())
    }

    /// Get the last next-address-id from the registry
    fn get_last_next_address_id(&self) -> Result<u64, Error> {
        let store = self.lock().map_err(|_| Error::PoisonedMutex)?;

        Ok(store.last_next_address_id)
    }

    /// Set the last next-address-id from the registry
    fn set_last_next_address_id(&self, next_address_id: u64) -> Result<(), Error> {
        let mut store = self.lock().map_err(|_| Error::PoisonedMutex)?;

        store.last_next_address_id = next_address_id;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use clarity::vm::types::PrincipalData;
    use sbtc::deposits::DepositScriptInputs;
    use sbtc::deposits::ReclaimScriptInputs;
    use secp256k1::SECP256K1;
    use secp256k1::SecretKey;

    use super::*;
    use crate::stacks::node::RewardCycle;
    use crate::storage::model::VersionedDepositScriptInputs;
    use crate::storage::model::as_principal_data;

    /// Return a v1 monitored deposit from the given source, with a
    /// distinct scriptPubKey for each seed.
    fn monitored_deposit(seed: u8, source: MonitoredDepositSource) -> MonitoredDeposit {
        let secret_key = SecretKey::from_slice(&[seed; 32]).unwrap();
        let recipient = PrincipalData::parse("ST2FQWJMF9CGPW34ZWK8FEPNK072NEV1VKRNBBMJ9").unwrap();
        MonitoredDeposit {
            source,
            deposit_script_inputs: VersionedDepositScriptInputs::V1(DepositScriptInputs {
                signers_public_key: secret_key.x_only_public_key(SECP256K1).0,
                recipient: as_principal_data(&recipient).unwrap(),
                max_fee: 5000,
            }),
            reclaim_script_inputs: ReclaimScriptInputs::try_new(
                100,
                ScriptBuf::from_hex("7551").unwrap(),
            )
            .unwrap(),
        }
    }

    /// Check that setting the reward cycle deposits replaces the previous
    /// reward cycle deposits, and leaves deposits from the config and the
    /// registry alone.
    #[test]
    fn set_reward_cycle_deposits_replaces_only_reward_cycle_deposits() {
        let store = Store::new_shared();
        let config = monitored_deposit(1, MonitoredDepositSource::Config("alice".to_string()));
        let registry = monitored_deposit(2, MonitoredDepositSource::Registry(0));
        let cycle_3 =
            monitored_deposit(3, MonitoredDepositSource::RewardCycle(RewardCycle::new(3)));
        let cycle_4 =
            monitored_deposit(4, MonitoredDepositSource::RewardCycle(RewardCycle::new(4)));
        let cycle_5 =
            monitored_deposit(5, MonitoredDepositSource::RewardCycle(RewardCycle::new(5)));

        store.add(config.clone()).unwrap();
        store.add(registry.clone()).unwrap();
        store
            .set_reward_cycle_deposits(vec![cycle_3.clone(), cycle_4.clone()])
            .unwrap();

        let mut scripts = store.get_scripts().unwrap();
        scripts.sort();
        let mut expected = [&config, &registry, &cycle_3, &cycle_4]
            .map(MonitoredDeposit::to_script_pubkey)
            .to_vec();
        expected.sort();
        assert_eq!(scripts, expected);

        // Moving on a reward cycle drops reward cycle 3 and adds 5.
        store
            .set_reward_cycle_deposits(vec![cycle_4.clone(), cycle_5.clone()])
            .unwrap();

        let mut scripts = store.get_scripts().unwrap();
        scripts.sort();
        let mut expected = [&config, &registry, &cycle_4, &cycle_5]
            .map(MonitoredDeposit::to_script_pubkey)
            .to_vec();
        expected.sort();
        assert_eq!(scripts, expected);
        let cycle_3_script = cycle_3.to_script_pubkey();
        assert_eq!(store.get_by_script(&cycle_3_script).unwrap(), None);
    }

    /// Check that a deposit from the registry or the config replaces a
    /// PoX reward cycle deposit with the same scriptPubKey, so it is still
    /// monitored after the reward cycle ages out, and that a reward cycle
    /// deposit never replaces one from another source.
    #[test]
    fn add_replaces_only_reward_cycle_deposits() {
        let store = Store::new_shared();
        let cycle_3 =
            monitored_deposit(1, MonitoredDepositSource::RewardCycle(RewardCycle::new(3)));
        let registry = monitored_deposit(1, MonitoredDepositSource::Registry(0));
        let script = registry.to_script_pubkey();
        assert_eq!(cycle_3.to_script_pubkey(), script);

        store
            .set_reward_cycle_deposits(vec![cycle_3.clone()])
            .unwrap();
        store.add(registry.clone()).unwrap();
        assert_eq!(
            store.get_by_script(&script).unwrap(),
            Some(registry.clone())
        );

        // The reward cycle ages out, and then comes back.
        store.set_reward_cycle_deposits(Vec::new()).unwrap();
        assert_eq!(
            store.get_by_script(&script).unwrap(),
            Some(registry.clone())
        );
        store.set_reward_cycle_deposits(vec![cycle_3]).unwrap();
        assert_eq!(store.get_by_script(&script).unwrap(), Some(registry));
    }
}
