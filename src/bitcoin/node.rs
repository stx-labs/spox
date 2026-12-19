//! Contains client wrappers for bitcoin core

use std::sync::Arc;
use std::time::Duration;

use bitcoin::BlockHash;
use bitcoin::ScriptBuf;
use bitcoin::Txid;
use bitcoincore_rpc::RpcApi;
use bitcoincore_rpc::jsonrpc::serde_json;
use bitcoincore_rpc::jsonrpc::simple_http;
use bitcoincore_rpc_json::GetChainTipsResultStatus;
use bitcoincore_rpc_json::ImportDescriptors;
use bitcoincore_rpc_json::ImportMultiResult;
use bitcoincore_rpc_json::LoadWalletResult;
use bitcoincore_rpc_json::ScanTxOutRequest;
use bitcoincore_rpc_json::Timestamp;
use bitcoincore_rpc_json::Utxo as RpcUtxo;
use url::Url;

use crate::bitcoin::BlockRef;
use crate::bitcoin::Utxo;
use crate::bitcoin::rpc::BitcoinRpc;
use crate::bitcoin::rpc::ImportOutcome;
use crate::bitcoin::rpc::ImportRequest;
use crate::bitcoin::rpc::UnspentEntry;
use crate::error::Error;

impl From<RpcUtxo> for Utxo {
    fn from(value: RpcUtxo) -> Self {
        Utxo {
            txid: value.txid,
            vout: value.vout,
            script_pub_key: value.script_pub_key,
            amount: value.amount,
            block_height: value.height,
        }
    }
}

/// Models the result of "listdescriptors"
#[derive(Clone, Debug, serde::Deserialize)]
pub struct ListDescriptorsResult {
    /// List of descriptors in the wallet
    pub descriptors: Vec<ListDescriptorsInner>,
}

/// Models a descriptor entry in "listdescriptors" return value
#[derive(Clone, Debug, serde::Deserialize)]
pub struct ListDescriptorsInner {
    /// Descriptor string representation
    pub desc: String,
}

/// A client for interacting with bitcoin-core
#[derive(Clone)]
pub struct BitcoinCoreClient {
    /// The underlying bitcoin-core client
    inner: Arc<bitcoincore_rpc::Client>,
}

impl BitcoinCoreClient {
    /// Return a bitcoin-core RPC client from a auth-embedded URL and optional wallet name
    pub fn from_config(url: &Url, wallet: Option<&str>, timeout: Duration) -> Result<Self, Error> {
        let username = url.username().to_string();
        let password = url.password().unwrap_or_default().to_string();
        let endpoint = build_endpoint(url, wallet)?;

        Self::new(endpoint.as_str(), username, password, timeout)
    }

    /// Return a bitcoin-core RPC client. Will error if the URL is an invalid URL.
    pub fn new(
        url: &str,
        username: String,
        password: String,
        timeout: Duration,
    ) -> Result<Self, Error> {
        let transport = simple_http::Builder::new()
            .url(url)
            .map_err(|error| Error::BitcoinCoreRpcClient(error, url.to_string()))?
            .auth(username, Some(password))
            .timeout(timeout)
            .build();

        let client = Arc::new(bitcoincore_rpc::Client::from_jsonrpc(transport.into()));

        Ok(Self { inner: client })
    }

    /// Get the canonical chain tip
    pub fn get_chain_tip(&self) -> Result<BlockRef, Error> {
        let result = self
            .inner
            .get_chain_tips()
            .map_err(Error::BitcoinCoreRpc)?
            .into_iter()
            .find(|tip| tip.status == GetChainTipsResultStatus::Active)
            .ok_or(Error::NoChainTip)?;

        Ok(BlockRef {
            block_hash: result.hash,
            block_height: result.height,
        })
    }
}

impl BitcoinRpc for BitcoinCoreClient {
    fn get_block_hash(&self, height: u64) -> Result<BlockHash, Error> {
        self.inner
            .get_block_hash(height)
            .map_err(Error::BitcoinCoreRpc)
    }

    fn get_raw_transaction_hex(
        &self,
        txid: &Txid,
        block_hash: &BlockHash,
    ) -> Result<String, Error> {
        self.inner
            .get_raw_transaction_hex(txid, Some(block_hash))
            .map_err(Error::BitcoinCoreRpc)
    }

    fn list_unspent(&self) -> Result<Vec<UnspentEntry>, Error> {
        // We don't expect the watched UTXO set to grow so much that returning
        // all the UTXOs here is going to be an issue. If it does, consider
        // switching to filtering the UTXOs by passing `addresses`. Note that we
        // need to specify P2TR addresses, since `listunspent` requires proper
        // addresses and not just raw script descriptors.
        let entries = self
            .inner
            .list_unspent(Some(1), None, None, None, None)
            .map_err(Error::BitcoinCoreRpc)?;
        Ok(entries
            .into_iter()
            .map(|entry| UnspentEntry {
                txid: entry.txid,
                vout: entry.vout,
                script_pub_key: entry.script_pub_key,
                amount: entry.amount,
                confirmations: entry.confirmations,
            })
            .collect())
    }

    fn scan_tx_out_set(&self, scripts: &[ScriptBuf]) -> Result<Vec<Utxo>, Error> {
        let descriptors = scripts
            .iter()
            .map(|script| ScanTxOutRequest::Single(format!("raw({})", script.to_hex_string())))
            .collect::<Vec<_>>();

        let result =
            self.inner
                .scan_tx_out_set_blocking(&descriptors)
                .map_err(|error| match error {
                    bitcoincore_rpc::Error::JsonRpc(bitcoincore_rpc::jsonrpc::Error::Rpc(
                        rpc_error,
                    )) if rpc_error.code == -8 => Error::ScanAlreadyInProgress,
                    e => Error::BitcoinCoreRpc(e),
                })?;

        if result.success != Some(true) {
            return Err(Error::ScanTxOutFailure);
        }

        Ok(result.unspents.into_iter().map(Into::into).collect())
    }

    fn scan_tx_out_set_scanning(&self) -> Result<bool, Error> {
        // scantxoutset status returns null when no scan is running
        self.inner
            .call("scantxoutset", &["status".into()])
            .map_err(Error::BitcoinCoreRpc)
            .map(|res: serde_json::Value| !res.is_null())
    }

    fn load_wallet(&self, name: &str) -> Result<(), Error> {
        self.inner
            .load_wallet(name)
            .map(|_| ())
            .map_err(Error::BitcoinCoreRpc)
    }

    fn create_wallet(&self, name: &str) -> Result<(), Error> {
        // We cannot use `create_wallet` because it's an old version missing some arguments
        let args = [
            name.to_owned().into(),
            true.into(),          // disable_private_keys
            true.into(),          // blank
            "".to_owned().into(), // passphrase
            false.into(),         // avoid_reuse
            true.into(),          // descriptors
            true.into(),          // load_on_startup
        ];

        let result: LoadWalletResult = self
            .inner
            .call("createwallet", &args)
            .map_err(Error::BitcoinCoreRpc)?;
        tracing::info!(wallet = result.name, "created bitcoin wallet");
        Ok(())
    }

    fn list_descriptors(&self) -> Result<Vec<String>, Error> {
        let result: ListDescriptorsResult = self
            .inner
            .call("listdescriptors", &[])
            .map_err(Error::BitcoinCoreRpc)?;
        Ok(result
            .descriptors
            .into_iter()
            .map(|entry| entry.desc)
            .collect())
    }

    fn get_descriptor_info(&self, descriptor: &str) -> Result<String, Error> {
        self.inner
            .get_descriptor_info(descriptor)
            .map(|info| info.descriptor)
            .map_err(Error::BitcoinCoreRpc)
    }

    fn import_descriptors(&self, requests: &[ImportRequest]) -> Result<Vec<ImportOutcome>, Error> {
        // We cannot use `import_descriptors` because it accepts a single descriptor
        let descriptors = requests
            .iter()
            .map(|request| ImportDescriptors {
                descriptor: request.descriptor.clone(),
                timestamp: Timestamp::Time(request.timestamp_unix_secs),
                internal: Some(false),
                active: None,
                range: None,
                next_index: None,
                label: None,
            })
            .map(|request| serde_json::to_value(&request))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| Error::BitcoinCoreRpc(e.into()))?
            .into();

        let results: Vec<ImportMultiResult> = self
            .inner
            .call("importdescriptors", &[descriptors])
            .map_err(Error::BitcoinCoreRpc)?;
        Ok(results
            .into_iter()
            .map(|result| ImportOutcome {
                success: result.success,
                error_code: result.error.as_ref().map(|error| error.code),
                error_message: result.error.map(|error| error.message),
            })
            .collect())
    }

    fn get_address_is_mine(&self, address: &str) -> Result<bool, Error> {
        let result: AddressInfo = self
            .inner
            .call("getaddressinfo", &[address.into()])
            .map_err(Error::BitcoinCoreRpc)?;
        Ok(result.ismine)
    }

    fn uptime_secs(&self) -> Result<u64, Error> {
        self.inner
            .call("uptime", &[])
            .map_err(Error::BitcoinCoreRpc)
    }

    fn get_chain_name(&self) -> Result<String, Error> {
        let result: ChainInfo = self
            .inner
            .call("getblockchaininfo", &[])
            .map_err(Error::BitcoinCoreRpc)?;
        Ok(result.chain)
    }
}

/// The field of `getaddressinfo` spox reads.
#[derive(Debug, serde::Deserialize)]
struct AddressInfo {
    ismine: bool,
}

/// The field of `getblockchaininfo` spox reads.
#[derive(Debug, serde::Deserialize)]
struct ChainInfo {
    chain: String,
}

fn build_endpoint(url: &Url, wallet: Option<&str>) -> Result<Url, Error> {
    let host = url
        .host_str()
        .ok_or(Error::InvalidUrl(url::ParseError::EmptyHost))?;
    let port = url.port().ok_or(Error::PortRequired)?;

    let mut endpoint =
        Url::parse(&format!("{}://{host}:{port}", url.scheme())).map_err(Error::InvalidUrl)?;

    if let Some(name) = wallet {
        endpoint
            .path_segments_mut()
            .expect("URL is parsed from a base URL")
            .extend(["wallet", name]);
    }

    Ok(endpoint)
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    #[test_case(None, "http://devnet:18443/"; "no wallet")]
    #[test_case(Some("spox-watch"), "http://devnet:18443/wallet/spox-watch"; "simple")]
    #[test_case(Some("spox watch"), "http://devnet:18443/wallet/spox%20watch"; "space")]
    #[test_case(Some("a/b"), "http://devnet:18443/wallet/a%2Fb"; "slash")]
    #[test_case(Some("a?b#c"), "http://devnet:18443/wallet/a%3Fb%23c"; "other reserved")]
    fn build_endpoint_percent_encodes_wallet_name(wallet: Option<&str>, expected: &str) {
        let url = Url::parse("http://devnet:devnet@devnet:18443").unwrap();
        let endpoint = build_endpoint(&url, wallet).unwrap();
        assert_eq!(endpoint.as_str(), expected);
    }
}
