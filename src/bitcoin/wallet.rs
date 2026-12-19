//! Watch-only wallet bookkeeping for monitored scripts.
//!
//! [`WalletView`] tracks which monitored scripts the wallet holds, so a tip
//! imports what main's per-tip listing would, without the listing:
//!
//! - A script is known once listed, imported with per-element success, or
//!   probed present. Other imports are uncertain and probed next tip.
//! - Core drops descriptors only by a whole-file swap and imports follow
//!   registry order, so a wallet file holds a registry prefix. Missing
//!   scripts are probed lowest [`Recency`] first up to the first absent one.
//! - Each tip probes [`SWAP_PROBES_PER_TIP`] scripts: the top canary (highest
//!   known registry id), the newest imports (retries break registry order),
//!   then other canaries.
//! - A listing rebuilds the view at startup, on `-18`, a Core restart, a
//!   probe miss, a spent probe budget, and every [`RESEED_INTERVAL_TIPS`].

use std::collections::BTreeSet;
use std::collections::HashSet;
use std::collections::VecDeque;

use bitcoin::Address;
use bitcoin::Network;
use bitcoin::ScriptBuf;

use crate::bitcoin::descriptor;
use crate::bitcoin::descriptor::ListedDescriptor;
use crate::bitcoin::rpc::BitcoinRpc;
use crate::bitcoin::rpc::CallFailure;
use crate::bitcoin::rpc::ImportOutcome;
use crate::bitcoin::rpc::ImportRequest;
use crate::bitcoin::rpc::RPC_WALLET_ALREADY_LOADED;
use crate::bitcoin::rpc::RPC_WALLET_NOT_FOUND;
use crate::bitcoin::rpc::classify_failure;
use crate::error::Error;
use crate::storage::NEWEST_SCRIPTS_KEPT;
use crate::storage::Recency;

/// Scripts probed each tip to notice a swapped wallet.
pub const SWAP_PROBES_PER_TIP: usize = 2;

/// New scripts per tip at the target workload.
pub const TARGET_NEW_SCRIPTS_PER_TIP: usize = 50;

/// Most probes per tip for uncertain and missing scripts.
pub const MAX_SETTLE_PROBES_PER_TIP: usize = 64;

/// Most tips between listings.
pub const RESEED_INTERVAL_TIPS: u64 = 144;

/// Core restarted when its start-time estimate moves forward by more.
pub const CORE_RESTART_SLACK_SECS: i64 = 30;

/// Most descriptors accepted in one listing.
pub const MAX_WALLET_DESCRIPTORS: usize = 1_000_000;

/// Most probes per tip.
pub const MAX_PROBES_PER_TIP: usize = SWAP_PROBES_PER_TIP + MAX_SETTLE_PROBES_PER_TIP;

/// Checked against Core's `getdescriptorinfo` at every listing.
const CROSS_CHECK_SCRIPT_HEX: &str =
    "51200101010101010101010101010101010101010101010101010101010101010101";

const _: () = assert!(SWAP_PROBES_PER_TIP >= 1);
// Every swap probe can be a canary.
const _: () = assert!(NEWEST_SCRIPTS_KEPT >= SWAP_PROBES_PER_TIP);
// A timed-out tip's scripts fit the next tip's probes.
const _: () = assert!(MAX_SETTLE_PROBES_PER_TIP > TARGET_NEW_SCRIPTS_PER_TIP);
const _: () = assert!(RESEED_INTERVAL_TIPS >= 1);
const _: () = assert!(CORE_RESTART_SLACK_SECS > 0);

/// Why the wallet listing is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeedReason {
    /// The first sync of this process.
    Startup,
    /// A wallet call answered `-18`.
    WalletNotLoaded,
    /// Core restarted.
    CoreRestart,
    /// A recent import is gone.
    RecentMissing,
    /// A canary is gone.
    CanaryMissing,
    /// More uncertain scripts than probes.
    TooManyUncertain,
    /// The probe budget ran out.
    ProbeBudgetSpent,
    /// [`RESEED_INTERVAL_TIPS`] tips since the last listing.
    Interval,
}

/// What one sync did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WalletSyncReport {
    /// The listing reason, if listed.
    pub seeded: Option<SeedReason>,
    /// `getaddressinfo` calls.
    pub probes: usize,
    /// Missing scripts probed present.
    pub already_held: usize,
    /// Scripts sent to `importdescriptors`.
    pub requested: usize,
    /// Scripts imported with per-element success.
    pub imported: usize,
    /// Scripts left uncertain.
    pub uncertain: usize,
}

/// How a script became known, other than a listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Provenance {
    Success,
    Probe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Presence {
    Present,
    Absent,
    WalletNotLoaded,
}

/// The store's monitored scripts at one tip.
pub struct Monitored<'a> {
    /// Every monitored script.
    pub scripts: &'a [ScriptBuf],
    /// The canary candidates, newest first.
    pub newest: &'a [ScriptBuf],
    /// The [`Recency`] of a monitored script.
    pub rank: &'a dyn Fn(&ScriptBuf) -> Result<Recency, Error>,
}

#[derive(Debug, Default)]
struct Settled {
    probes: usize,
    already_held: usize,
    /// The listing due, if any.
    reason: Option<SeedReason>,
    /// Scripts to import, sorted. Empty when a listing is due.
    missing: Vec<ScriptBuf>,
}

/// A checked listing.
#[derive(Debug)]
struct Seed {
    scripts: HashSet<ScriptBuf>,
    network: Network,
}

/// Load the wallet `name`, creating it if missing.
pub fn load_or_create_wallet<B: BitcoinRpc>(bitcoin: &B, name: &str) -> Result<(), Error> {
    let Err(error) = bitcoin.load_wallet(name) else {
        return Ok(());
    };
    match classify_failure(&error) {
        CallFailure::Rpc {
            code: RPC_WALLET_ALREADY_LOADED,
        } => Ok(()),
        CallFailure::Rpc { code: RPC_WALLET_NOT_FOUND } => bitcoin.create_wallet(name),
        _ => Err(error),
    }
}

/// Which monitored scripts the watch wallet holds.
#[derive(Debug)]
pub struct WalletView {
    wallet_name: String,
    /// Scripts known to be held.
    imported: HashSet<ScriptBuf>,
    /// Scripts whose last import did not succeed per element.
    uncertain: BTreeSet<ScriptBuf>,
    /// Newest successful imports still held, newest first.
    recent: VecDeque<ScriptBuf>,
    /// Highest registry ids known held, highest first.
    canaries: Vec<ScriptBuf>,
    seed_due: Option<SeedReason>,
    last_seed_height: u64,
    listed_at_seed: usize,
    added_since_seed: usize,
    core_start_secs: Option<i64>,
    network: Option<Network>,
}

impl WalletView {
    /// A view that lists at its first sync.
    pub fn new(wallet_name: String) -> Self {
        assert!(!wallet_name.trim().is_empty());
        Self {
            wallet_name,
            imported: HashSet::new(),
            uncertain: BTreeSet::new(),
            recent: VecDeque::with_capacity(SWAP_PROBES_PER_TIP),
            canaries: Vec::with_capacity(SWAP_PROBES_PER_TIP),
            seed_due: Some(SeedReason::Startup),
            last_seed_height: 0,
            listed_at_seed: 0,
            added_since_seed: 0,
            core_start_secs: None,
            network: None,
        }
    }

    fn mark_wallet_not_loaded(&mut self) {
        self.seed_due.get_or_insert(SeedReason::WalletNotLoaded);
    }

    /// Import every monitored script the wallet lacks, listing only when a
    /// check calls for it. A failed first read imports nothing, as in main.
    pub fn sync<B: BitcoinRpc>(
        &mut self,
        bitcoin: &B,
        monitored: &Monitored<'_>,
        tip_height: u64,
        now_secs: u64,
        floor_unix_secs: u64,
    ) -> Result<WalletSyncReport, Error> {
        assert!(monitored.newest.len() <= NEWEST_SCRIPTS_KEPT);
        assert!(monitored.newest.len() <= monitored.scripts.len());
        let mut report = WalletSyncReport::default();

        let core_start_secs = core_start_estimate_secs(bitcoin, now_secs)?;
        if core_restarted(self.core_start_secs, core_start_secs) {
            self.seed_due.get_or_insert(SeedReason::CoreRestart);
        }
        self.core_start_secs = Some(core_start_secs);
        if let Some(reason) = self.scheduled_seed_reason(tip_height) {
            self.seed_due.get_or_insert(reason);
        }

        if self.seed_due.is_none() {
            let (probes, reason) = self.probe_swaps(bitcoin)?;
            report.probes += probes;
            self.seed_due = reason;
        }

        let mut missing = Vec::new();
        if self.seed_due.is_none() {
            let settled = self.settle(bitcoin, monitored)?;
            report.probes += settled.probes;
            report.already_held = settled.already_held;
            assert!(settled.reason.is_none() || settled.missing.is_empty());
            self.seed_due = settled.reason;
            missing = settled.missing;
        }
        assert!(report.probes <= MAX_PROBES_PER_TIP);

        if let Some(reason) = self.seed_due {
            let seed = read_seed(bitcoin, &self.wallet_name, self.network)?;
            self.apply_seed(seed, tip_height, reason);
            report.seeded = Some(reason);
            missing = missing_scripts(monitored.scripts, &self.imported);
        }
        assert!(self.seed_due.is_none());
        assert!(
            self.uncertain.is_empty(),
            "uncertain scripts are settled before importing"
        );
        assert!(missing.iter().all(|script| !self.imported.contains(script)));

        report.requested = missing.len();
        let result = if missing.is_empty() {
            Ok(report)
        } else {
            let requests = import_requests(&missing, floor_unix_secs);
            let result = bitcoin.import_descriptors(&requests);
            self.apply_import_result(&missing, result, report)
        };
        // Refresh also when the import failed.
        self.refresh_canaries(monitored.newest);
        result
    }

    /// Probe the uncertain scripts, then the missing ones lowest [`Recency`]
    /// first up to the first absent one, within [`MAX_SETTLE_PROBES_PER_TIP`].
    fn settle<B: BitcoinRpc>(
        &mut self,
        bitcoin: &B,
        monitored: &Monitored<'_>,
    ) -> Result<Settled, Error> {
        let uncertain: Vec<ScriptBuf> = self.uncertain.iter().cloned().collect();
        assert!(uncertain.len() <= MAX_SETTLE_PROBES_PER_TIP);
        let answers = probe_until_wallet_not_loaded(bitcoin, self.network, &uncertain)?;
        let mut settled = Settled {
            probes: answers.len(),
            ..Settled::default()
        };
        // Absent now: imported, and no evidence about scripts above.
        let mut absent: BTreeSet<ScriptBuf> = BTreeSet::new();
        for (script, presence) in uncertain.iter().zip(&answers) {
            match presence {
                Presence::Present => self.settle_present(script),
                Presence::Absent => {
                    assert!(self.uncertain.remove(script));
                    absent.insert(script.clone());
                }
                Presence::WalletNotLoaded => {
                    settled.reason = Some(SeedReason::WalletNotLoaded);
                    return Ok(settled);
                }
            }
        }
        assert!(self.uncertain.is_empty());

        let mut missing = missing_scripts(monitored.scripts, &self.imported);
        let unknown = unknown_by_rank(&missing, &absent, monitored.rank)?;
        let budget = MAX_SETTLE_PROBES_PER_TIP - settled.probes;
        let probed = &unknown[..unknown.len().min(budget)];
        let answers = probe_until_not_present(bitcoin, self.network, probed)?;
        settled.probes += answers.len();
        for (script, presence) in probed.iter().zip(&answers) {
            if *presence == Presence::Present {
                self.insert_imported(script.clone(), Provenance::Probe);
                settled.already_held += 1;
            }
        }
        settled.reason = match answers.last() {
            Some(Presence::WalletNotLoaded) => Some(SeedReason::WalletNotLoaded),
            Some(Presence::Absent) => None,
            _ if settled.already_held == unknown.len() => None,
            _ => Some(SeedReason::ProbeBudgetSpent),
        };
        if settled.already_held > 0 {
            tracing::info!(
                already_held = settled.already_held,
                "the watch wallet holds missing scripts this view never saw, not importing them"
            );
        }
        if settled.reason.is_none() {
            missing.retain(|script| !self.imported.contains(script));
            settled.missing = missing;
        }
        assert!(settled.probes <= MAX_SETTLE_PROBES_PER_TIP);
        assert!(settled.already_held <= unknown.len());
        Ok(settled)
    }

    /// A listing due by tip count or uncertain count.
    fn scheduled_seed_reason(&self, tip_height: u64) -> Option<SeedReason> {
        if tip_height.saturating_sub(self.last_seed_height) >= RESEED_INTERVAL_TIPS {
            return Some(SeedReason::Interval);
        }
        if self.uncertain.len() > MAX_SETTLE_PROBES_PER_TIP {
            return Some(SeedReason::TooManyUncertain);
        }
        None
    }

    /// Swap probes and the reason a miss gives: top canary, recent imports,
    /// other canaries.
    fn swap_probes(&self) -> Vec<(ScriptBuf, SeedReason)> {
        let (top, rest) = self.canaries.split_at(self.canaries.len().min(1));
        let ordered = top
            .iter()
            .map(|script| (script, SeedReason::CanaryMissing))
            .chain(
                self.recent
                    .iter()
                    .map(|script| (script, SeedReason::RecentMissing)),
            )
            .chain(
                rest.iter()
                    .map(|script| (script, SeedReason::CanaryMissing)),
            );
        let mut probes: Vec<(ScriptBuf, SeedReason)> = Vec::with_capacity(SWAP_PROBES_PER_TIP);
        for (script, reason) in ordered {
            if probes.len() == SWAP_PROBES_PER_TIP {
                break;
            }
            if probes.iter().all(|(probed, _)| probed != script) {
                probes.push((script.clone(), reason));
            }
        }
        assert!(probes.len() <= self.canaries.len() + self.recent.len());
        probes
    }

    /// Probe the swap probes up to the first miss. Returns the probes made and
    /// the listing due.
    fn probe_swaps<B: BitcoinRpc>(
        &self,
        bitcoin: &B,
    ) -> Result<(usize, Option<SeedReason>), Error> {
        self.assert_swap_probes();
        let probes = self.swap_probes();
        assert!(probes.len() <= SWAP_PROBES_PER_TIP);
        let scripts: Vec<ScriptBuf> = probes.iter().map(|(script, _)| script.clone()).collect();
        let answers = probe_until_not_present(bitcoin, self.network, &scripts)?;
        assert!(answers.len() <= probes.len());
        let reason = match answers.last() {
            None | Some(Presence::Present) => None,
            Some(Presence::WalletNotLoaded) => Some(SeedReason::WalletNotLoaded),
            Some(Presence::Absent) => {
                let (script, reason) = &probes[answers.len() - 1];
                tracing::warn!(
                    ?reason,
                    %script,
                    "a probed script is no longer in the watch wallet, reading its listing"
                );
                Some(*reason)
            }
        };
        Ok((answers.len(), reason))
    }

    /// Canaries: the newest known-held scripts, then the previous ones. An
    /// unimported script never displaces one.
    fn refresh_canaries(&mut self, newest: &[ScriptBuf]) {
        let mut canaries: Vec<ScriptBuf> = Vec::with_capacity(SWAP_PROBES_PER_TIP);
        for script in newest.iter().chain(&self.canaries) {
            if canaries.len() == SWAP_PROBES_PER_TIP {
                break;
            }
            if self.imported.contains(script) && !canaries.contains(script) {
                canaries.push(script.clone());
            }
        }
        self.canaries = canaries;
        self.assert_swap_probes();
    }

    fn assert_swap_probes(&self) {
        assert!(self.recent.len() <= SWAP_PROBES_PER_TIP);
        assert!(self.canaries.len() <= SWAP_PROBES_PER_TIP);
        for script in self.recent.iter().chain(&self.canaries) {
            assert!(
                self.imported.contains(script),
                "a swap probe is in the view"
            );
        }
    }

    /// Replace the view with a listing.
    fn apply_seed(&mut self, seed: Seed, tip_height: u64, reason: SeedReason) {
        assert!(seed.scripts.len() <= MAX_WALLET_DESCRIPTORS);
        if let Some(network) = self.network {
            assert_eq!(network, seed.network, "read_seed refuses a changed network");
        }
        // As in main, a listed uncertain script counts as held.
        self.listed_at_seed = seed.scripts.len();
        self.imported = seed.scripts;
        self.uncertain.clear();
        // Keep confirmed probes, to notice a later swap.
        let imported = &self.imported;
        self.recent.retain(|script| imported.contains(script));
        self.canaries.retain(|script| imported.contains(script));
        self.added_since_seed = 0;
        self.network = Some(seed.network);
        self.last_seed_height = tip_height;
        self.seed_due = None;
        self.assert_swap_probes();
        tracing::info!(
            listed = self.listed_at_seed,
            tip_height,
            ?reason,
            "read watch wallet listing"
        );
    }

    fn apply_import_result(
        &mut self,
        sent: &[ScriptBuf],
        result: Result<Vec<ImportOutcome>, Error>,
        mut report: WalletSyncReport,
    ) -> Result<WalletSyncReport, Error> {
        let outcomes = match result {
            Ok(outcomes) if outcomes.len() == sent.len() => outcomes,
            Ok(outcomes) => {
                self.mark_uncertain(sent);
                return Err(Error::ImportOutcomeCount {
                    requested: sent.len(),
                    answered: outcomes.len(),
                });
            }
            Err(error) => {
                self.mark_uncertain(sent);
                let not_loaded = CallFailure::Rpc { code: RPC_WALLET_NOT_FOUND };
                if classify_failure(&error) == not_loaded {
                    self.mark_wallet_not_loaded();
                }
                return Err(error);
            }
        };

        for (script, outcome) in sent.iter().zip(outcomes) {
            if outcome.success {
                self.insert_imported(script.clone(), Provenance::Success);
                report.imported += 1;
            } else {
                tracing::warn!(
                    code = ?outcome.error_code,
                    message = ?outcome.error_message,
                    "descriptor import failed, its presence is checked next tip"
                );
                self.mark_uncertain(std::slice::from_ref(script));
                report.uncertain += 1;
            }
        }
        assert_eq!(report.imported + report.uncertain, sent.len());
        tracing::info!(
            imported = report.imported,
            uncertain = report.uncertain,
            "imported descriptors"
        );
        Ok(report)
    }

    fn settle_present(&mut self, script: &ScriptBuf) {
        assert!(self.uncertain.remove(script));
        self.insert_imported(script.clone(), Provenance::Probe);
    }

    fn mark_uncertain(&mut self, scripts: &[ScriptBuf]) {
        for script in scripts {
            assert!(
                !self.imported.contains(script),
                "imports are sent only for missing scripts"
            );
            self.uncertain.insert(script.clone());
        }
    }

    fn insert_imported(&mut self, script: ScriptBuf, provenance: Provenance) {
        assert!(!self.uncertain.contains(&script));
        assert!(
            self.imported.insert(script.clone()),
            "a script is imported once per listing"
        );
        self.added_since_seed += 1;
        assert!(self.imported.len() <= self.listed_at_seed + self.added_since_seed);
        if provenance == Provenance::Success {
            self.recent.push_front(script);
            self.recent.truncate(SWAP_PROBES_PER_TIP);
        }
        assert!(self.recent.len() <= SWAP_PROBES_PER_TIP);
    }
}

/// Core's start time in the caller's clock: `now - uptime`.
fn core_start_estimate_secs<B: BitcoinRpc>(bitcoin: &B, now_secs: u64) -> Result<i64, Error> {
    let uptime_secs = bitcoin.uptime_secs()?;
    let now_secs = i64::try_from(now_secs).expect("the monotonic clock fits in i64 seconds");
    // A low estimate from a nonsense uptime never reads as a restart.
    let uptime_secs = i64::try_from(uptime_secs).unwrap_or(i64::MAX);
    Ok(now_secs.saturating_sub(uptime_secs))
}

/// Whether Core restarted between two start-time estimates.
fn core_restarted(previous_secs: Option<i64>, current_secs: i64) -> bool {
    previous_secs
        .is_some_and(|previous| current_secs > previous.saturating_add(CORE_RESTART_SLACK_SECS))
}

/// Probe `scripts` in order up to the first one not present.
fn probe_until_not_present<B: BitcoinRpc>(
    bitcoin: &B,
    network: Option<Network>,
    scripts: &[ScriptBuf],
) -> Result<Vec<Presence>, Error> {
    let mut answers = Vec::with_capacity(scripts.len());
    for script in scripts {
        let presence = probe(bitcoin, network, script)?;
        answers.push(presence);
        if presence != Presence::Present {
            break;
        }
    }
    assert!(answers.len() <= scripts.len());
    Ok(answers)
}

/// Probe `scripts` in order until the wallet is not loaded.
fn probe_until_wallet_not_loaded<B: BitcoinRpc>(
    bitcoin: &B,
    network: Option<Network>,
    scripts: &[ScriptBuf],
) -> Result<Vec<Presence>, Error> {
    let mut answers = Vec::with_capacity(scripts.len());
    for script in scripts {
        let presence = probe(bitcoin, network, script)?;
        answers.push(presence);
        if presence == Presence::WalletNotLoaded {
            break;
        }
    }
    assert!(answers.len() <= scripts.len());
    Ok(answers)
}

/// Whether the wallet holds a descriptor for `script`.
fn probe<B: BitcoinRpc>(
    bitcoin: &B,
    network: Option<Network>,
    script: &ScriptBuf,
) -> Result<Presence, Error> {
    let network = network.expect("probes run only after a listing, which reads the network");
    assert!(script.is_p2tr(), "only spox's own P2TR imports are probed");
    let address = Address::from_script(script, network).expect("a P2TR script has an address");
    match bitcoin.get_address_is_mine(&address.to_string()) {
        Ok(true) => Ok(Presence::Present),
        Ok(false) => Ok(Presence::Absent),
        Err(error) => match classify_failure(&error) {
            CallFailure::Rpc { code: RPC_WALLET_NOT_FOUND } => Ok(Presence::WalletNotLoaded),
            _ => Err(error),
        },
    }
}

/// Load the wallet, read its network and listing, check every checksum.
fn read_seed<B: BitcoinRpc>(
    bitcoin: &B,
    wallet_name: &str,
    expected_network: Option<Network>,
) -> Result<Seed, Error> {
    load_or_create_wallet(bitcoin, wallet_name)?;

    let chain = bitcoin.get_chain_name()?;
    let network =
        Network::from_core_arg(&chain).map_err(|_| Error::UnknownBitcoinChain(chain.clone()))?;
    if let Some(expected) = expected_network
        && expected != network
    {
        return Err(Error::BitcoinNetworkChanged {
            before: expected,
            after: network,
        });
    }

    cross_check_checksum(bitcoin)?;

    let listed = bitcoin.list_descriptors()?;
    if listed.len() > MAX_WALLET_DESCRIPTORS {
        return Err(Error::WalletListingTooLarge(listed.len()));
    }
    let scripts = scripts_from_listing(&listed)?;
    assert!(scripts.len() <= listed.len());
    Ok(Seed { scripts, network })
}

/// Core's checksum for a fixed script must equal the local one.
fn cross_check_checksum<B: BitcoinRpc>(bitcoin: &B) -> Result<(), Error> {
    let script = ScriptBuf::from_hex(CROSS_CHECK_SCRIPT_HEX).expect("the constant is hex");
    let local = descriptor::raw_p2tr_descriptor(&script);
    let core = bitcoin.get_descriptor_info(&descriptor::raw_body(&script))?;
    if core != local {
        tracing::error!(%local, %core, "bitcoin core computes a different descriptor checksum");
        return Err(Error::DescriptorChecksumMismatch { local, core });
    }
    Ok(())
}

/// The raw scripts of a listing, every checksum checked.
fn scripts_from_listing(listed: &[String]) -> Result<HashSet<ScriptBuf>, Error> {
    let mut scripts = HashSet::with_capacity(listed.len());
    let mut other = 0usize;
    for entry in listed {
        match descriptor::parse_listed(entry) {
            Ok(ListedDescriptor::Raw(script)) => {
                scripts.insert(script);
            }
            Ok(ListedDescriptor::Other) => other += 1,
            Err(source) => {
                tracing::error!(descriptor = %entry, %source, "cannot read a listed descriptor");
                return Err(Error::ListedDescriptor {
                    descriptor: entry.clone(),
                    source,
                });
            }
        }
    }
    if other > 0 {
        tracing::warn!(
            other,
            "the watch wallet holds descriptors spox did not import"
        );
    }
    assert!(scripts.len() + other <= listed.len());
    Ok(scripts)
}

/// Monitored scripts not known held, sorted and deduplicated.
fn missing_scripts(monitored: &[ScriptBuf], imported: &HashSet<ScriptBuf>) -> Vec<ScriptBuf> {
    let mut missing: Vec<ScriptBuf> = monitored
        .iter()
        .filter(|script| !imported.contains(*script))
        .cloned()
        .collect();
    missing.sort_unstable();
    missing.dedup();
    assert!(missing.len() <= monitored.len());
    missing
}

/// Missing scripts not found absent this tip, lowest [`Recency`] first.
fn unknown_by_rank(
    missing: &[ScriptBuf],
    absent: &BTreeSet<ScriptBuf>,
    rank: &dyn Fn(&ScriptBuf) -> Result<Recency, Error>,
) -> Result<Vec<ScriptBuf>, Error> {
    let mut ranked: Vec<(Recency, ScriptBuf)> = Vec::with_capacity(missing.len());
    for script in missing.iter().filter(|script| !absent.contains(*script)) {
        ranked.push((rank(script)?, script.clone()));
    }
    ranked.sort_unstable();
    let unknown: Vec<ScriptBuf> = ranked.into_iter().map(|(_, script)| script).collect();
    assert!(unknown.len() <= missing.len());
    Ok(unknown)
}

/// One request per script, all at main's floor timestamp.
fn import_requests(scripts: &[ScriptBuf], floor_unix_secs: u64) -> Vec<ImportRequest> {
    let requests: Vec<ImportRequest> = scripts
        .iter()
        .map(|script| ImportRequest {
            descriptor: descriptor::raw_p2tr_descriptor(script),
            timestamp_unix_secs: floor_unix_secs,
        })
        .collect();
    assert_eq!(requests.len(), scripts.len());
    requests
}
