//! In-memory implementation of the Storage trait

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use bitcoin::ScriptBuf;

use crate::error::Error;
use crate::storage::NEWEST_SCRIPTS_KEPT;
use crate::storage::Recency;
use crate::storage::Storage;
use crate::storage::model::MonitoredDeposit;

/// A store wrapped in an Arc<Mutex<...>> for interior mutability
pub type SharedStore = Arc<Mutex<Store>>;

/// In-memory store
#[derive(Debug, Default)]
pub struct Store {
    last_next_address_id: u64,
    monitored: HashMap<ScriptBuf, MonitoredDeposit>,
    /// Newest monitored scripts, kept on insert so reads never scan
    /// `monitored`.
    newest: Vec<(Recency, ScriptBuf)>,
}

impl Store {
    /// Create an empty store wrapped in an Arc<Mutex<...>>
    pub fn new_shared() -> SharedStore {
        Arc::new(Mutex::new(Self::default()))
    }

    /// Insert unless `script` is monitored, keeping `newest` in step.
    fn insert(&mut self, script: ScriptBuf, deposit: MonitoredDeposit) {
        if self.monitored.contains_key(&script) {
            return;
        }
        let recency = Recency::of(&deposit.source);
        let position = self
            .newest
            .iter()
            .position(|(kept, kept_script)| (recency, &script) > (*kept, kept_script))
            .unwrap_or(self.newest.len());
        if position < NEWEST_SCRIPTS_KEPT {
            self.newest.insert(position, (recency, script.clone()));
            self.newest.truncate(NEWEST_SCRIPTS_KEPT);
        }
        assert!(self.monitored.insert(script, deposit).is_none());

        assert!(self.newest.len() <= NEWEST_SCRIPTS_KEPT);
        assert!(self.newest.len() <= self.monitored.len());
        let descending = self
            .newest
            .windows(2)
            .all(|pair| (pair[0].0, &pair[0].1) > (pair[1].0, &pair[1].1));
        assert!(descending, "newest is sorted newest first");
    }
}

/// Storage trait implementation for the in-memory store
impl Storage for SharedStore {
    /// Add a monitored deposit. If the script pubkey already exists it's a nop.
    fn add(&self, monitored_deposit: MonitoredDeposit) -> Result<(), Error> {
        let mut store = self.lock().map_err(|_| Error::PoisonedMutex)?;

        let key = monitored_deposit.to_script_pubkey();
        store.insert(key, monitored_deposit);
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

    fn get_newest_scripts(&self) -> Result<Vec<ScriptBuf>, Error> {
        let store = self.lock().map_err(|_| Error::PoisonedMutex)?;

        let newest: Vec<ScriptBuf> = store
            .newest
            .iter()
            .map(|(_, script)| script.clone())
            .collect();
        assert!(newest.len() <= NEWEST_SCRIPTS_KEPT);
        Ok(newest)
    }

    fn get_recency(&self, script: &ScriptBuf) -> Result<Option<Recency>, Error> {
        let store = self.lock().map_err(|_| Error::PoisonedMutex)?;

        Ok(store
            .monitored
            .get(script)
            .map(|deposit| Recency::of(&deposit.source)))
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
