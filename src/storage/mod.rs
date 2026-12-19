//! Contains functionality for interacting with the storage abstraction

use bitcoin::ScriptBuf;

use crate::error::Error;

pub mod memory;
pub mod model;

/// Most scripts [`Storage::get_newest_scripts`] returns.
pub const NEWEST_SCRIPTS_KEPT: usize = 4;

/// How late a deposit was registered: registry above config, registry by id.
/// `Ord` follows field order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Recency {
    registry: bool,
    id: u64,
}

impl Recency {
    /// The rank of a deposit from `source`.
    pub fn of(source: &model::MonitoredDepositSource) -> Self {
        match source {
            model::MonitoredDepositSource::Registry(id) => Self { registry: true, id: *id },
            model::MonitoredDepositSource::Config(_) => Self { registry: false, id: 0 },
        }
    }
}

/// Interface for spox storage.
pub trait Storage {
    /// Add a monitored deposit. If the script pubkey already exists it's a nop.
    fn add(&self, monitored_deposit: model::MonitoredDeposit) -> Result<(), Error>;

    /// Get a monitored deposit by script pubkey.
    fn get_by_script(&self, script: &ScriptBuf) -> Result<Option<model::MonitoredDeposit>, Error>;

    /// Get the script pubkeys for monitored deposits
    fn get_scripts(&self) -> Result<Vec<ScriptBuf>, Error>;

    /// Up to [`NEWEST_SCRIPTS_KEPT`] monitored scripts, highest [`Recency`]
    /// first, ties by script.
    fn get_newest_scripts(&self) -> Result<Vec<ScriptBuf>, Error>;

    /// The [`Recency`] of `script`, `None` if not monitored.
    fn get_recency(&self, script: &ScriptBuf) -> Result<Option<Recency>, Error>;

    /// Get the last next-address-id from the registry
    fn get_last_next_address_id(&self) -> Result<u64, Error>;

    /// Set the last next-address-id from the registry
    fn set_last_next_address_id(&self, next_address_id: u64) -> Result<(), Error>;
}
