# Validator Jailing

> **Status: proposal.** This chapter specifies a proposed change, introduced by the `Flounder`
> protocol update. The implementation is meant as a starting point for discussion. It deliberately
> changes as little as possible: everything lives in the consensus manager package of the engine.
> The node's consensus code (proposer selection, voting) is untouched.
>
> The proposal is based on `develop` at commit `a62393f716` (September 2026); `develop` has moved on
> since.

Validator jailing automatically unregisters validators which have not made a single successful
proposal for a long time. The owner can bring the validator back at any time by calling
`register`.

## Motivation

A validator which goes offline and stays offline:
* keeps its place in the active validator set (at most 100 validators), so it blocks a working
  validator from entering the set,
* keeps counting towards the 2/3 stake quorum, so many such validators put liveness at risk,
* causes a round timeout every time it is chosen as leader, which slows down the network,
* gives its stakers no clear signal (apart from missing emissions) that they should move their
  stake.

Today, only the owner can unregister a validator. If the owner is gone, the validator stays in the
set for as long as its stake keeps it there.

## Rules

All rules are applied at each epoch change, for the validators of the concluded epoch's active
set, based on the proposal statistics the consensus manager already keeps.

### Counting

For each validator, a counter of consecutive "lost" epochs is kept:

| Concluded epoch of the validator                  | Counter                    |
|---------------------------------------------------|----------------------------|
| at least 1 successful proposal                    | reset to 0                 |
| 0 successful, at least 1 missed proposal ("lost") | +1                         |
| no proposal assigned at all                       | unchanged                  |
| validator holds more than 2% of the active set's stake | reset to 0 (exempt, see [open questions](#open-questions)) |

Only validators of the concluded epoch's active set have a counter. A validator which drops out of
the active set loses its counter.

### Jailing

A validator whose counter reaches **576** (about 48 hours at the 5 minute target epoch duration)
becomes a jailing candidate. Jailing means:
* the validator is **unregistered**, so it leaves the active set with this very epoch change
  (jailing happens after the emissions of the concluded epoch are applied, and before the next
  validator set is selected),
* there is **no other penalty**: no slashing, the stake stays with the validator, and stakers can
  unstake as usual.

### Safeguards

Candidates are jailed one by one, in ascending order of stake, as long as both limits hold:
* the combined stake of all jailed validators stays at most **10%** of the total stake (the active
  set's stake plus the stake of all jailed validators),
* at least **50** registered validators remain.

Once a limit is reached, no further candidate is jailed in this epoch, and an event lists the
skipped candidates. They stay candidates and are reconsidered at the next epoch change.

The stake of jailed validators is tracked in the consensus manager. At each epoch change, the stake
of up to 10 jailed validators is refreshed (round-robin), so that unstaking from jailed validators
frees up the 10% limit over time, while the cost of an epoch change stays bounded. Jailed
validators without any stake left are dropped from the list.

The jailing logic is **fail-open**: on any unexpected condition (e.g. an arithmetic overflow),
jailing is skipped for the epoch. It never makes the epoch change fail.

### Recovery

The owner calls `register` (with the owner badge), as for any unregistered validator:
* on a jailed validator, this registers it again and removes it from the jailed list,
* on a registered validator, this resets its counter (so an owner who knows about a planned
  maintenance can prevent jailing).

Unregistering a validator (by its owner) does not touch the jailing state. A candidate which is no
longer registered is not jailed and does not count towards the limits.

## Events

* `ValidatorJailedEvent` (emitted by the validator): `epoch` (the concluded epoch) and
  `epochs_without_proposal` (the counter). As jailing unregisters the validator, an
  `UnregisterValidatorEvent` is emitted as well.
* `ValidatorJailingLimitReachedEvent` (emitted by the consensus manager): `epoch` and
  `skipped_validators` (the addresses of the skipped candidates, in ascending order of stake).

## Parameters

| Parameter                                   | Value      | Reasoning |
|---------------------------------------------|------------|-----------|
| Epochs without a successful proposal        | 576 (~48 h) | long enough for an owner to notice and fix an outage (e.g. over a weekend), see below |
| Exempt stake share                          | > 2%       | see [open questions](#open-questions) |
| Maximum jailed stake                        | 10%        | limits the impact of a bug or a network-wide problem, far from the 1/3 fault tolerance |
| Minimum registered validators               | 50         | never shrinks a small network any further |
| Jailed stake refreshes per epoch            | 10         | bounds the cost of an epoch change |

### Shadow run on historical mainnet data

The rules were replayed over the proposal statistics of historical mainnet epochs (from the
Gateway API), with a threshold of 576 epochs:

| Period                                                  | Jailed | Came back later¹ | Max. jailed stake | Limits reached |
|---------------------------------------------------------|--------|------------------|-------------------|----------------|
| 2026-09-13 to 2026-12-23 (~100 days, all epochs)        | 26     | 8 (after 2 to 88 days) | 3.14% | never |
| 16 sample weeks, 2023-09 to 2026-08                     | 31     | -²               | 1.10%             | never |

¹ Made a proposal again after it would have been jailed (in reality, this would have needed a
`register`). ² Not observable within a one week sample.

With a threshold of 288 epochs (~24 h), 5 of the validators jailed in the ~100 days would have come
back within a day, i.e. they had only a short outage. With 576 epochs, none came back within 2
days. The 2% exemption and the minimum number of registered validators never applied.

## Implementation

* State: a new field `Jailing` of the consensus manager (`ValidatorJailingSubstate`) with the
  counters, the jailed validators with their last known stake, and the refresh cursor.
* A new method `jail` of the validator, only callable by the consensus manager
  (`OuterObjectOnly`).
* A new native code `ConsensusManagerCode3` for the exports whose behaviour changes (`create`,
  `next_round`, `register`, `jail`), selected by the minor version
  `ConsensusManagerV1MinorVersion::One`. All other exports stay on their current code, so the
  ledger history replays unchanged.
* The `Flounder` protocol update adds the new code, schemas, blueprint definitions, auth config and
  the initial (empty) `Jailing` field.
* Node: only the registration of the new protocol update (and the Core API mapping of the new
  field). The consensus code of the node is not changed; after a jailing the node simply gets the
  new validator set, as after a normal `unregister`.

The rules are implemented in `radix-engine/src/blueprints/consensus_manager/jailing.rs`, tested by
unit tests there and by the integration tests in
`radix-engine-tests/tests/system/validator_jailing.rs`.

## Reviewing the change

The branch changes about 600 files, but only 29 of them are written by hand (about 2,350 lines).
All others are generated. The hand-written files, in a suggested reading order:

| File | Content |
|------|---------|
| [`radix-engine/src/blueprints/consensus_manager/jailing.rs`](../../../../../radix-engine/src/blueprints/consensus_manager/jailing.rs) | the rules (pure functions), the jailing state, applying the rules at an epoch change, unit tests |
| [`radix-engine/src/blueprints/consensus_manager/consensus_manager.rs`](../../../../../radix-engine/src/blueprints/consensus_manager/consensus_manager.rs) | new `Jailing` field, `epoch_change` calls the jailing, event in the blueprint definition |
| [`radix-engine/src/blueprints/consensus_manager/validator.rs`](../../../../../radix-engine/src/blueprints/consensus_manager/validator.rs) | new `jail` method, `register` clears the jailing state, blueprint definition |
| [`radix-engine/src/blueprints/consensus_manager/package.rs`](../../../../../radix-engine/src/blueprints/consensus_manager/package.rs) | `ConsensusManagerV1MinorVersion`, the new native code (`ConsensusManagerJailingNativeCode`) |
| [`radix-engine/src/updates/flounder.rs`](../../../../../radix-engine/src/updates/flounder.rs) | the `Flounder` protocol update (state updates of the consensus manager package) |
| [`radix-engine/src/blueprints/consensus_manager/events/consensus_manager.rs`](../../../../../radix-engine/src/blueprints/consensus_manager/events/consensus_manager.rs), [`radix-engine/src/blueprints/consensus_manager/events/validator.rs`](../../../../../radix-engine/src/blueprints/consensus_manager/events/validator.rs) | the two new events |
| [`radix-engine-interface/src/blueprints/consensus_manager/invocations.rs`](../../../../../radix-engine-interface/src/blueprints/consensus_manager/invocations.rs) | `jail` input/output types |
| [`radix-engine-interface/src/blueprints/package/substates.rs`](../../../../../radix-engine-interface/src/blueprints/package/substates.rs) | `NativeCodeId::ConsensusManagerCode3` |
| [`radix-engine/src/blueprints/models/native_blueprint_state_macro.rs`](../../../../../radix-engine/src/blueprints/models/native_blueprint_state_macro.rs) | the `since_minor_version` field attribute |
| [`radix-engine-tests/tests/system/validator_jailing.rs`](../../../../../radix-engine-tests/tests/system/validator_jailing.rs) | the integration tests (an executable version of this specification) |

The remaining hand-written files only register the new items: the protocol version
([`protocol_updates.rs`](../../../../../radix-engine/src/updates/protocol_updates.rs),
[`protocol_builder.rs`](../../../../../radix-engine/src/updates/protocol_builder.rs),
[`updates/mod.rs`](../../../../../radix-engine/src/updates/mod.rs) and the generated
`protocol_update_status_substate_flounder_schema.bin`), the native code
([`native_vm.rs`](../../../../../radix-engine/src/vm/native_vm.rs)), the package definitions
([`native_schema.rs`](../../../../../radix-engine/src/blueprints/native_schema.rs),
[`bootstrap.rs`](../../../../../radix-engine/src/system/bootstrap.rs),
[`native_blueprint_call_validator.rs`](../../../../../radix-engine/src/utils/native_blueprint_call_validator.rs)),
the typed events ([`typed_native_events.rs`](../../../../../radix-substate-store-queries/src/typed_native_events.rs)),
the static resource movements of the manifest
([`effect.rs`](../../../../../radix-transactions/src/manifest/static_resource_movements/effect.rs),
[`typed_invocation.rs`](../../../../../radix-transactions/src/manifest/static_resource_movements/typed_invocation.rs)),
the cost of `jail` ([`native_function_base_costs.csv`](../../../../../radix-engine/assets/native_function_base_costs.csv)),
and the tests ([`system/mod.rs`](../../../../../radix-engine-tests/tests/system/mod.rs),
[`typed_substate_layout.rs`](../../../../../radix-engine-tests/tests/system/typed_substate_layout.rs)).

Generated files (do not review line by line):
* `radix-transaction-scenarios/generated-examples/flounder/` (538 files),
  `radix-transaction-scenarios/generated-protocol-updates/flounder/` and
  `radix-engine-tests/assets/metering/flounder/`: all scenarios, receipts and costs are generated
  again for the new latest protocol version.
* `radix-transaction-scenarios/generated-*/eagle-ray/` (17 files): only the header text changes
  from "allowed to change" to "should never change", because Eagle Ray is no longer the latest
  version. **All Eagle Ray hashes are unchanged**, as are all files of earlier versions.

They are generated with:

```bash
cargo test -p radix-transaction-scenarios --lib -- runners::dumper::test::update_all_generated_protocol_update_receipts --exact --ignored
cargo test -p radix-transaction-scenarios --lib -- runners::dumper::test::update_all_generated_scenarios --exact --ignored
cargo test -p radix-engine-tests --test application_folder -- application::metering::update_expected_costs --exact --ignored
```

## Testing

### Automated tests

```bash
# Unit tests of the rules (11 tests, seconds)
cargo test -p radix-engine --lib jailing

# Integration tests with a simulated ledger of 52 to 100 validators (19 tests, ~15 min)
cargo test -p radix-engine-tests --test system_folder -- system::validator_jailing
```

The integration tests cover:
* the rules: counting, reset by a successful proposal, epochs without assigned proposals, the 2%
  exemption (including a validator falling below it), jailing after the threshold,
* the safeguards: both limits (including the limit event with the skipped validators), the stake
  refresh of jailed validators (round-robin, and after unstaking),
* recovery: `register` resets the counter and releases a jailed validator,
* edge cases: a candidate unregistering itself in the jailing epoch, `jail` cannot be called from a
  transaction, the maximum number of jailings in one epoch (100 validators, 50 jailed),
* the protocol update: no jailing before it, enabling it on an existing ledger, and a consensus
  manager created after it.

Results on the branch:
* the full workspace test suite passes (about 4,900 tests), except `fuzz_multi_pool` (which also
  fails on the base commit) and some compiler tests which only fail when a custom
  `CARGO_TARGET_DIR` is set (they pass without it),
* the generated files of all earlier protocol versions are unchanged (see above), i.e. the ledger
  history replays with the same results.

### Local testnet

The proposal was also run on a local network of 5 nodes (babylon-node `v1.4.0.0` with the node
changes below), with reduced parameters to make the tests practical: 20 epochs instead of 576, no
2% exemption, 50% maximum jailed stake, at least 3 registered validators. `Flounder` was enacted
at epoch 5. The last of three runs passed all 26 checks:
* two validators stop: one of them unregisters itself one epoch before the threshold, the other one
  gets jailed; the self-unregistered validator is not jailed and does not count towards the limits,
* both come back with `register` and are part of the validator set again, without counters,
* `register` on a registered validator resets its counter,
* three validators stop at the same time: two are jailed, the third one is skipped because of the
  minimum number of registered validators, and the limit event names exactly this validator,
* a 60 minute run with all nodes: no counter above 1, no jailing.

To try it yourself, reduce the constants at the top of `jailing.rs`
(`VALIDATOR_JAILING_EPOCHS_WITHOUT_PROPOSAL`, `VALIDATOR_JAILING_EXEMPT_STAKE_DIVISOR`,
`VALIDATOR_JAILING_MAX_JAILED_STAKE_DIVISOR`, `VALIDATOR_JAILING_MIN_REGISTERED_VALIDATORS`).

### Node changes

The node needs only small changes: registering the `flounder` protocol version (Rust and Java), its
enactment on test networks, and the Core API mapping of the new `Jailing` field. They are published
as a patch against babylon-node `v1.4.0.0`, together with build instructions, in the branch
[`validator-jailing-node`](https://github.com/michael-rmp/radixdlt-scrypto/tree/validator-jailing-node)
of the proposal's fork. No consensus code of the node is changed.

## Open questions

* **2% exemption:** validators with a high stake are probably monitored more closely, and an
  attack on a few large validators could otherwise lead to a lot of stake being jailed at once.
  On the other hand, a large validator which is offline for a long time is arguably a bigger
  problem for the network. The 10% limit applies either way, so the exemption could be removed.
* **State layout:** the new field is added to the existing consensus manager state (using a new
  `since_minor_version` attribute of the state declaration macro). The only previous example of
  new state for an existing object (the access controller in Bottlenose) versioned an existing
  field instead. A separate field was chosen because the jailing state only changes at epoch
  changes, while e.g. the `State` field is written every round.
* **Register loophole:** an owner who is active but whose node stays offline can prevent jailing
  by calling `register` regularly.
* **Parked stake:** stake left on jailed validators fills up the 10% limit until it is unstaked.
* **Cost of `jail`:** the native base cost of `jail` in `native_function_base_costs.csv` was copied
  from `unregister` and not measured yet.
* **Native code id:** `ConsensusManagerCode3 = 27` is the next free id at the time of writing and
  must move up if another id is assigned first.
* **Complementary ideas:** e.g. a short "probation" (fewer proposer slots for validators which
  missed all proposals in the last few epochs) would reduce round timeouts quickly, but needs
  changes in the node's proposer selection. It could complement jailing.
