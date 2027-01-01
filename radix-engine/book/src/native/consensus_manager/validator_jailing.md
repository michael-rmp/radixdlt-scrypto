# Validator Jailing

> **Status: proposal.** This chapter specifies a proposed change, introduced by the `Flounder`
> protocol update. The implementation is meant as a starting point for discussion. It deliberately
> changes as little as possible: everything lives in the consensus manager package of the engine.
> The node's consensus code (proposer selection, voting) is untouched.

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
* **Native code id:** `ConsensusManagerCode3 = 27` is the next free id at the time of writing and
  must move up if another id is assigned first.
* **Complementary ideas:** e.g. a short "probation" (fewer proposer slots for validators which
  missed all proposals in the last few epochs) would reduce round timeouts quickly, but needs
  changes in the node's proposer selection. It could complement jailing.
