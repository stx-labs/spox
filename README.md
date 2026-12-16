# spox

`spox` is a binary that monitors the Bitcoin blockchain for sBTC deposits made to a set of addresses, and when found
informs Emily about them so the sBTC signers can then process them.

[sBTC](https://docs.stacks.co/concepts/sbtc) is a 1:1 BTC-backed asset on the Stacks blockchain: every sBTC token on Stacks corresponds to a real BTC deposit on
Bitcoin.

To mint sBTC, a user submits a Bitcoin transaction whose details the sBTC signers need to verify the deposit.
The transaction commits to those details, which must be relayed via the
[Emily API](https://docs.stacks.co/concepts/sbtc/emily) before the signers can process a deposit.

The `spox` application uses the deposit-transaction data in its configuration file and/or an on-chain registry
to monitor the Bitcoin network for matching transactions and automatically notify Emily when a confirmed deposit appears.

## Building

To build `spox`, run:
```bash
cargo build --bin spox --release --locked
```

The binary will be built in `target/release/spox`.

## Configuration

You can specify which deposits to look for and the endpoints to use in a toml file.
See `src/config/default.toml` for a config starting point.

A Bitcoin node is required to run the binary (monitoring mode), while it is not used for specific CLI commands;
note that the entry in the config is still required (but not used).

A Stacks node is required when using an on-chain registry or by certain subcommands. It can be omitted otherwise.

To monitor the deposit addresses, `spox` can either use the `scantxoutset` RPC or a Bitcoin core watch-only wallet.
- `scantxoutset`: doesn't require managing wallet state on the node but each scan can take a couple of minutes and may
  conflict with other scans already happening.
- watch-only wallet: can take some time to rescan when adding new addresses but after that each query is instantaneous.

The default config uses a wallet; note that you shouldn't create the wallet on the node, `spox` will manage it.
The wallet can then be removed by deleting the wallet directory under Bitcoin Core's `wallets/` folder.

### Get the v1 signers' aggregate public key

When configuring a v1 deposit, set `signers_xonly` to the sBTC signers' x-only aggregate public key.
This key changes over time after sBTC key rotations. To fetch the current key, fill the `stacks` stanza with the Stacks
endpoint and deployer address (for Stacks mainnet, see https://github.com/stacks-sbtc/sbtc/blob/58669393deadfa2b786c34f7a575cdc3fcb58d0a/docker/mainnet/sbtc-signer/signer-config.toml.in#L109).

Then you can run:
```bash
./spox -c <config file> get-signers-xonly-key
```
to get the latest key from the sBTC registry smart contract. The config file will be searched for in the current working
directory, but it's also possible to specify an absolute path.

### v1 and v2 deposits

A deposit with `signers_xonly` uses a v1 deposit script, which is locked by the signers' aggregate key.

For a configured v2 deposit, replace `signers_xonly` with
`signer_public_keys`, the signers' compressed public keys as listed in the
sBTC registry's `get-current-signer-set` result, and `signatures_required`,
the threshold from `get-current-signer-data` in that registry. `spox` derives the signing keys
from these public keys and uses them to lock the deposit script. See
`src/config/default.toml` for an example. An environment override for
`signer_public_keys` accepts comma-separated public keys.

Check both values against the current registry before giving out a v2 address.
If either is wrong, the signers cannot sweep the deposit and the depositor
must wait for `lock_time` to reclaim it.

Both versions use `recipient` and `max_fee` from the deposit config. A v1
script encodes these values directly; a v2 script commits to their hash, so
`spox` also includes them in the request to Emily.

The on-chain address registry supports only v1 deposits, since it does not
store the recipient and max fee needed to submit a v2 deposit to Emily.

### Get a deposit address

Once you have configured a deposit, you can run:
```bash
./spox -c <config file> get-deposit-address
```
to get the bitcoin address for each configured deposit.

### Using an on-chain registry

In addition to listing deposits in the config file, `spox` can watch v1 deposit addresses
registered in an on-chain smart contract (see [contracts/contracts/registry.clar](contracts/contracts/registry.clar)).

Set `registry_contract` in the config to the qualified contract identifier
(e.g. `ST2SBXRBJJTH7GV5J93HJ62W2NRRQ46XYBK92Y039.registry`) and fill in the `stacks` stanza.
`spox` will poll the registry and monitor any addresses it finds there alongside the ones defined under `[deposit.*]`.

To inspect the Bitcoin address for a given registry entry:
```bash
./spox -c <config file> get-registry-address <address id> -n <network>
```

### Watching PoX payouts

In PoX-5, Stacks miners pay a single sBTC deposit address each reward cycle, which is part of the cycle's reward set.
Set `watch_pox_payouts = true` and fill in the `stacks` stanza to have `spox` watch for these payouts too. The Stacks
node must know about PoX-5, since `spox` reads the PoX-5 and `sbtc-registry` contracts from it at startup. If it
cannot, `spox` logs an error and does not watch for PoX payouts.

On every Bitcoin block, `spox` gets the current reward cycle from the Stacks node's `/v2/pox` endpoint. For the current
and previous reward cycles, it finds the Stacks block that the node built on when it computed the cycle's reward set,
and rebuilds the deposit from the `sbtc-registry` contract as of that block. Reward sets computed in epoch 4.0 use a
deposit locked by the signers' aggregate key, and ones computed from epoch 4.1 on use the signer set. Nothing is kept
between runs, so a restart picks up both reward cycles again from the Stacks node.

## Run `spox`

Once the configuration is completed, you can run `spox`:
```bash
./spox -c <config file>
```
The binary will monitor the Bitcoin blockchain for payments made to the monitored addresses, and when a new payment is
confirmed, it will notify Emily about it so that the sBTC signers can process it.

## Demo

The demo uses the sBTC devenv.

Install the node dependencies:
```bash
pnpm install --frozen-lockfile
```

To get the devenv ready, use:
```bash
# From sBTC repo
make devenv-up
# Wait for devenv bootstrap, then fund the sBTC signers
cargo run -p signer --bin demo-cli donation
```

Now you need to specify the monitored deposit addresses either in the configuration file or via the on-chain registry.

### Configured deposits

The commands below fetch and overwrite the devenv aggregate key; as an alternative,
edit the config with the value returned from `get-signers-xonly-key`.

Get the deposit address from the config:
```bash
SPOX_DEPOSIT__DEMO__SIGNERS_XONLY=$(RUST_LOG=info cargo run -- -c src/config/default.toml get-signers-xonly-key) RUST_LOG=debug cargo run -- -c src/config/default.toml get-deposit-address -n regtest
```
It will output something like `demo: bcrt1pny4nsp7vsrj7nmgy3mu0dq3cxpzxr4ez7eyzkpupmum7mq4h94asm7t0dx`.

Send a payment to the deposit address above:
```bash
# From sBTC codebase
cargo run -p signer --bin demo-cli fund-btc --recipient <deposit address>
```

Start `spox` (this can happen before or after the above payment):
```bash
SPOX_DEPOSIT__DEMO__SIGNERS_XONLY=$(RUST_LOG=info cargo run -- -c src/config/default.toml get-signers-xonly-key) RUST_LOG=debug cargo run -- -c src/config/default.toml
```

This will look for deposits made to the signers pubkey with the devenv default values.
Once the tx is confirmed it should appear on Emily, assuming it didn't expire in the meantime,
and be processed by the signers, assuming the amount is not too low to be ignored.

### On-chain registry

Deploy the smart contract (will deploy at `ST2SBXRBJJTH7GV5J93HJ62W2NRRQ46XYBK92Y039.registry`)
```bash
(cd tests && pnpm exec tsx registry/registry.ts deploy)
```

Run spox (the registry is specified in the configuration file):
```bash
cargo run -- -c tests/registry/spox.toml
```

Now register an address on the registry either manually or via the web app.

#### Manual registration

Register an address on the registry:
```bash
# Get the signers xonly key via (in sBTC codebase): `cargo run -p signer --bin demo-cli info`
# Replace `1cbc44709f590f939f52a831546169363e6403e96e1605b2e1996edb99029ffc` with the above
# or generate your deposit and reclaim scripts in any other way
export SPOX_DEMO_SIGNERS_XONLY=1cbc44709f590f939f52a831546169363e6403e96e1605b2e1996edb99029ffc

(cd tests && pnpm exec tsx registry/registry.ts add 1e0000000000001388051ab2bee17296a2786cb248e3230b82ae31721bbe5c7520${SPOX_DEMO_SIGNERS_XONLY}ac 0114b275206c44dfe47941b0271c642c549d9a763afce7c6b0495c72f1a32c2f09898ea3dfac)
```
After a bit, `spox` should log about the new address.

Get the Bitcoin address for the registered address:
```bash
cargo run -- -c tests/registry/spox.toml get-registry-address 0 -n regtest
```

#### Web app

In `webapp/` there is a simple web app to interact with the registry. See [webapp/README.md](webapp/README.md) for more details.

Run the web app:
```bash
(cd webapp && pnpm dev)
```

Fund your wallet, e.g. (from sBTC codebase):
```bash
# Change the address to the wallet you will use with the web app
cargo run -p signer --bin demo-cli fund-stx --recipient ST2FQWJMF9CGPW34ZWK8FEPNK072NEV1VKRNBBMJ9
```

Use the web app at http://localhost:3001 to create and register your address.
After a bit, `spox` should log about the new address.

#### Complete the deposit

Finally, send a payment to the above address (e.g.):
```bash
# From sBTC codebase
cargo run -p signer --bin demo-cli fund-btc --recipient bcrt1p3q78wuc2pvxrcal3dgwld94fd45khf08m3fekwk8p4s2tw68p8cqsn3nqy
```
After a bit `spox` should notice the payment to the deposit address and it will notify Emily;
then the sBTC signers will fulfill it.

### Staking

See [tests/README.md](tests/README.md)
