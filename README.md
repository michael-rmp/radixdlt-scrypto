# Validator jailing proposal - node changes

This branch only contains the node changes that belong to the
[validator jailing proposal](https://github.com/michael-rmp/radixdlt-scrypto/blob/validator-jailing/radix-engine/book/src/native/consensus_manager/validator_jailing.md)
(branch [`validator-jailing`](https://github.com/michael-rmp/radixdlt-scrypto/tree/validator-jailing)
of this fork). It is not meant to be merged here: the changes belong to
[babylon-node](https://github.com/radixdlt/babylon-node) and are provided as a patch against the
tag `v1.4.0.0`:

* [`babylon-node-flounder.patch`](babylon-node-flounder.patch)

## What the patch changes

No consensus code of the node is changed (proposer selection, voting and the validator set
handling are untouched). After a jailing, the node simply gets the new validator set from the
engine, as after a normal `unregister`.

| Area | Files | Change |
|------|-------|--------|
| Scrypto dependency | `core-rust/Cargo.toml`, `core-rust/Cargo.lock` | the Scrypto crates are taken from the branch `validator-jailing` of this fork instead of the tag `eagle-ray-25e5fff4` |
| Protocol version | `core-rust/state-manager/src/protocol/protocol_config.rs`, `core-rust-bridge/src/main/java/com/radixdlt/protocol/ProtocolConfig.java` | registers the protocol version `flounder` (Rust and Java) |
| Protocol update | `core-rust/state-manager/src/protocol/protocol_updates/definitions/flounder_definition.rs`, `definitions/mod.rs`, `protocol_content_overrides.rs` | the `Flounder` update definition (default generator, as for Eagle Ray) and its content overrides |
| Enactment | `core-rust/state-manager/src/protocol/protocol_configs/testnet_protocol_config.rs` | on test networks, `flounder` is enacted directly after `eagle-ray` |
| Core API | `core-rust/core-api-server/src/core_api/conversions/...`, `core-rust/core-api-server/src/core_api/generated/models/...` | maps the new consensus manager field `Jailing` (substate type `ConsensusManagerFieldJailing`), so that counters and jailed validators can be read |

Notes:
* The enactment on mainnet and stokenet (readiness signals, thresholds) is deliberately not
  included; this is for Radix to decide.
* The Core API model files were written by hand for testing; the OpenAPI schema
  (`core-rust/core-api-server/core-api-schema.yaml`) was not updated. For a real release, the
  schema would be extended and the models generated from it.

## Build

```bash
git clone https://github.com/radixdlt/babylon-node.git
cd babylon-node
git checkout v1.4.0.0
git apply /path/to/babylon-node-flounder.patch
cd core-rust && cargo build
```

The Java part is built as described in the babylon-node documentation.

## Local testnet

With the proposal's parameters (576 epochs, i.e. ~48 hours), jailing cannot be observed in a
practical time on a local network. For the local testnet runs of the proposal, the constants at the
top of `radix-engine/src/blueprints/consensus_manager/jailing.rs` were reduced:

| Constant | Proposal | Local testnet |
|----------|----------|---------------|
| `VALIDATOR_JAILING_EPOCHS_WITHOUT_PROPOSAL` | 576 | 20 |
| `VALIDATOR_JAILING_EXEMPT_STAKE_DIVISOR` | 50 (> 2%) | 2 (> 50%, i.e. effectively no exemption) |
| `VALIDATOR_JAILING_MAX_JAILED_STAKE_DIVISOR` | 10 (10%) | 2 (50%) |
| `VALIDATOR_JAILING_MIN_REGISTERED_VALIDATORS` | 50 | 3 |

To do the same, clone the fork, change these constants, and point the Scrypto dependencies in
`core-rust/Cargo.toml` to the local clone (`path = "..."` instead of `git = "..."`).

The local network used in the proposal consisted of 5 validator nodes with their own genesis, where
`flounder` was enacted at epoch 5. The scripts of these runs are not published; the results are
summarised in the [Testing](https://github.com/michael-rmp/radixdlt-scrypto/blob/validator-jailing/radix-engine/book/src/native/consensus_manager/validator_jailing.md#testing)
section of the proposal.
