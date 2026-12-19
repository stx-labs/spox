//! The Bitcoin Core calls of the deposit pipeline, implemented by
//! [`BitcoinCoreClient`](crate::bitcoin::node::BitcoinCoreClient).

use bitcoin::Amount;
use bitcoin::BlockHash;
use bitcoin::ScriptBuf;
use bitcoin::Txid;
use bitcoincore_rpc::jsonrpc;

use crate::bitcoin::Utxo;
use crate::error::Error;

/// Core's `RPC_WALLET_NOT_FOUND`: missing or unloaded wallet.
pub const RPC_WALLET_NOT_FOUND: i32 = -18;

/// Core's `RPC_WALLET_ALREADY_LOADED`.
pub const RPC_WALLET_ALREADY_LOADED: i32 = -35;

/// One `listunspent` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnspentEntry {
    /// Transaction id.
    pub txid: Txid,
    /// Output index.
    pub vout: u32,
    /// Output script.
    pub script_pub_key: ScriptBuf,
    /// Output value.
    pub amount: Amount,
    /// Confirmations, at least 1.
    pub confirmations: u32,
}

/// One descriptor to import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportRequest {
    /// With its checksum.
    pub descriptor: String,
    /// Core rescans from the first block whose running-max time is at least
    /// this minus 7,200 s.
    pub timestamp_unix_secs: u64,
}

/// Core's answer for one descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportOutcome {
    /// Added and rescanned.
    pub success: bool,
    /// Core's error code, if any.
    pub error_code: Option<i64>,
    /// For logs only, never for decisions.
    pub error_message: Option<String>,
}

/// How a call failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallFailure {
    /// An RPC error. Whether Core acted depends on the code.
    Rpc {
        /// Core's error code.
        code: i32,
    },
    /// No usable answer. Core may have acted.
    Unknown,
}

/// Classify a failed call by error type and code, never by message.
pub fn classify_failure(error: &Error) -> CallFailure {
    match error {
        Error::BitcoinCoreRpc(bitcoincore_rpc::Error::JsonRpc(jsonrpc::Error::Rpc(rpc))) => {
            CallFailure::Rpc { code: rpc.code }
        }
        _ => CallFailure::Unknown,
    }
}

/// Bitcoin Core calls of the deposit pipeline.
pub trait BitcoinRpc {
    /// Block hash at `height` on the active chain.
    fn get_block_hash(&self, height: u64) -> Result<BlockHash, Error>;

    /// Hex of transaction `txid` in `block_hash`.
    fn get_raw_transaction_hex(&self, txid: &Txid, block_hash: &BlockHash)
    -> Result<String, Error>;

    /// Confirmed unspent outputs of the watch wallet.
    fn list_unspent(&self) -> Result<Vec<UnspentEntry>, Error>;

    /// UTXO-set scan for outputs paying `scripts`.
    fn scan_tx_out_set(&self, scripts: &[ScriptBuf]) -> Result<Vec<Utxo>, Error>;

    /// Whether a `scantxoutset` scan is running.
    fn scan_tx_out_set_scanning(&self) -> Result<bool, Error>;

    /// Load wallet `name`: `-35` if loaded, `-18` if missing.
    fn load_wallet(&self, name: &str) -> Result<(), Error>;

    /// Create watch-only wallet `name`, loaded at startup.
    fn create_wallet(&self, name: &str) -> Result<(), Error>;

    /// Every watch-wallet descriptor, as Core prints it.
    fn list_descriptors(&self) -> Result<Vec<String>, Error>;

    /// `descriptor` with Core's checksum appended.
    fn get_descriptor_info(&self, descriptor: &str) -> Result<String, Error>;

    /// Import `requests`, one outcome each in order. On `Err` Core may still
    /// have added them.
    fn import_descriptors(&self, requests: &[ImportRequest]) -> Result<Vec<ImportOutcome>, Error>;

    /// `getaddressinfo` `ismine` for `address`.
    fn get_address_is_mine(&self, address: &str) -> Result<bool, Error>;

    /// Seconds since Core started.
    fn uptime_secs(&self) -> Result<u64, Error>;

    /// `getblockchaininfo` `chain`: `main`, `test`, `testnet4`, `signet` or
    /// `regtest`.
    fn get_chain_name(&self) -> Result<String, Error>;
}
