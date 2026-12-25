//! Automatic jailing of validators which do not make any successful proposal anymore.
//!
//! Rules (applied at each epoch change, for the validators of the concluded epoch's active set):
//! * An epoch counts as "lost" for a validator if it made no successful proposal, but missed at
//!   least one (`made == 0 && missed > 0`). An epoch without any assigned proposal (`0 / 0`) does
//!   not change the counter. A single successful proposal resets the counter.
//! * A validator holding more than [`VALIDATOR_JAILING_EXEMPT_STAKE_DIVISOR`]-th of the active
//!   set's stake (i.e. more than 2%) is never jailed: its counter is reset on every epoch change.
//! * A validator becomes a jailing candidate once its counter reaches
//!   [`VALIDATOR_JAILING_EPOCHS_WITHOUT_PROPOSAL`] (576 epochs, i.e. ~48 hours).
//! * Candidates are jailed in ascending order of stake, as long as the combined stake of all jailed
//!   validators stays within [`VALIDATOR_JAILING_MAX_JAILED_STAKE_DIVISOR`]-th of the total stake
//!   (i.e. 10%) and at least [`VALIDATOR_JAILING_MIN_REGISTERED_VALIDATORS`] registered validators
//!   remain. Otherwise, a [`ValidatorJailingLimitReachedEvent`] is emitted.
//! * Jailing unregisters the validator (it leaves the active set with this very epoch change).
//! * Calling `register` (with the owner badge) on a jailed validator registers it again; calling it
//!   on a registered validator resets its counter. Both remove all jailing state of the validator.
//!
//! The jailing logic is "fail-open": an unexpected (e.g. arithmetic) problem skips jailing for the
//! epoch instead of failing the epoch change.

use crate::blueprints::consensus_manager::*;
use crate::errors::RuntimeError;
use crate::internal_prelude::*;
use radix_engine_interface::api::*;
use radix_engine_interface::blueprints::consensus_manager::*;
use radix_native_sdk::runtime::Runtime;

// Integer types: counters of epochs and proposals are `u64` (like `Epoch`, `ProposalStatistic` and
// `ValidatorApplyEmissionInput`), numbers of validators are `u32` (like
// `ConsensusManagerConfig::max_validators`).

/// The number of consecutive "lost" epochs after which a validator gets jailed.
/// With the mainnet target epoch duration of 5 minutes, this corresponds to ~48 hours.
pub const VALIDATOR_JAILING_EPOCHS_WITHOUT_PROPOSAL: u64 = 576;

/// Validators with more than `1 / VALIDATOR_JAILING_EXEMPT_STAKE_DIVISOR` of the active validator
/// set's stake (i.e. more than 2%) are never jailed.
pub const VALIDATOR_JAILING_EXEMPT_STAKE_DIVISOR: u64 = 50;

/// The combined stake of all jailed validators must not exceed
/// `1 / VALIDATOR_JAILING_MAX_JAILED_STAKE_DIVISOR` (i.e. 10%) of the combined stake of the active
/// validator set and all jailed validators.
pub const VALIDATOR_JAILING_MAX_JAILED_STAKE_DIVISOR: u64 = 10;

/// No validator gets jailed if fewer than this number of registered validators would remain.
pub const VALIDATOR_JAILING_MIN_REGISTERED_VALIDATORS: u32 = 50;

/// The maximum number of jailed validators whose (last known) stake gets refreshed at each epoch
/// change. This keeps the cost of an epoch change bounded, while still letting unstaking from
/// jailed validators free up the jailed stake limit over time.
pub const VALIDATOR_JAILING_STAKE_REFRESHES_PER_EPOCH: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq, Default, ScryptoSbor)]
pub struct ValidatorJailingSubstate {
    /// The number of consecutive epochs without any successful proposal, for the validators of the
    /// most recently concluded epoch's active set. Only non-zero counters are stored.
    pub epochs_without_proposal: IndexMap<ComponentAddress, u64>,
    /// The currently jailed validators, together with their last known stake.
    pub jailed_validators: IndexMap<ComponentAddress, Decimal>,
    /// The position (within [`Self::jailed_validators`]) of the next jailed validator whose stake
    /// gets refreshed.
    pub stake_refresh_cursor: u32,
}

pub type ConsensusManagerJailingV1 = ValidatorJailingSubstate;

impl ValidatorJailingSubstate {
    /// Removes any jailing state of the given validator (used when its owner calls `register`).
    /// Returns whether anything changed.
    pub fn clear_validator(
        &mut self,
        validator: &ComponentAddress,
        newly_registered: bool,
    ) -> bool {
        let mut changed = self
            .epochs_without_proposal
            .shift_remove(validator)
            .is_some();
        if newly_registered {
            changed |= self.remove_jailed_validators(|address, _| address == validator);
        }
        changed
    }

    /// Removes the jailed validators matching the given predicate, keeping the order of the others.
    /// The [`Self::stake_refresh_cursor`] is adjusted, so that it still points at the same next
    /// entry (or at the entry following it, if that one was removed). Returns whether any entry was
    /// removed.
    pub fn remove_jailed_validators(
        &mut self,
        mut remove: impl FnMut(&ComponentAddress, &Decimal) -> bool,
    ) -> bool {
        let previous_len = self.jailed_validators.len();
        let cursor = self.stake_refresh_cursor as usize;
        let mut index = 0usize;
        let mut removed_before_cursor = 0usize;
        self.jailed_validators.retain(|address, stake| {
            let keep = !remove(address, stake);
            if !keep && index < cursor {
                removed_before_cursor += 1;
            }
            index += 1;
            keep
        });
        let len = self.jailed_validators.len();
        self.stake_refresh_cursor = if len == 0 {
            0
        } else {
            u32::try_from(cursor.saturating_sub(removed_before_cursor) % len).unwrap_or(0)
        };
        len != previous_len
    }
}

/// The outcome of evaluating the jailing rules for a concluded epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JailingPlan {
    /// The updated counters (for all validators of the concluded epoch's active set).
    pub epochs_without_proposal: IndexMap<ComponentAddress, u64>,
    /// The candidates which reached the jailing threshold, in ascending order of stake.
    pub candidates: Vec<(ComponentAddress, Decimal, u64)>,
    /// The combined stake of the concluded epoch's active set.
    pub active_set_stake: Decimal,
}

/// Evaluates the jailing rules. Pure function (no engine access), so that it can be unit-tested.
/// Returns `None` on any unexpected condition, in which case jailing is skipped for the epoch.
pub(crate) fn plan_jailing(
    previous_counters: &IndexMap<ComponentAddress, u64>,
    validator_set: &ActiveValidatorSet,
    statistics: &[ProposalStatistic],
) -> Option<JailingPlan> {
    if validator_set.validators_by_stake_desc.len() != statistics.len() {
        return None;
    }

    let mut active_set_stake = Decimal::ZERO;
    for validator in validator_set.validators_by_stake_desc.values() {
        active_set_stake = active_set_stake.checked_add(validator.stake)?;
    }

    let mut epochs_without_proposal = index_map_new();
    let mut candidates = Vec::new();
    for ((address, validator), statistic) in validator_set
        .validators_by_stake_desc
        .iter()
        .zip(statistics.iter())
    {
        let is_exempt = validator
            .stake
            .checked_mul(VALIDATOR_JAILING_EXEMPT_STAKE_DIVISOR)?
            > active_set_stake;
        let previous = previous_counters.get(address).copied().unwrap_or(0);
        let counter = if is_exempt || statistic.made > 0 {
            0
        } else if statistic.missed > 0 {
            previous.saturating_add(1)
        } else {
            previous
        };
        if counter > 0 {
            epochs_without_proposal.insert(*address, counter);
        }
        if counter >= VALIDATOR_JAILING_EPOCHS_WITHOUT_PROPOSAL {
            candidates.push((*address, validator.stake, counter));
        }
    }
    // The active set is ordered by stake descending - jail the smallest validators first.
    candidates.reverse();

    Some(JailingPlan {
        epochs_without_proposal,
        candidates,
        active_set_stake,
    })
}

/// Jails candidates (via `try_jail`) as long as the jailing limits allow it.
///
/// Only candidates for which `try_jail` returns `true` count towards the limits: a candidate which
/// is no longer registered (e.g. because its owner unregistered it during the concluded epoch) is
/// not jailed, so it neither adds to the jailed stake nor reduces the number of remaining
/// registered validators (it is not part of `registered_validator_count` anyway).
///
/// Returns the jailed candidates (with their stake) and the candidates skipped because of the
/// limits (once a limit is reached, the remaining candidates are not called, so these may include
/// candidates which are no longer registered). On an unexpected (arithmetic) condition, no further
/// candidate is jailed.
pub(crate) fn jail_within_limits<E>(
    candidates: &[(ComponentAddress, Decimal, u64)],
    active_set_stake: Decimal,
    jailed_stake: Decimal,
    registered_validator_count: usize,
    mut try_jail: impl FnMut(&ComponentAddress, u64) -> Result<bool, E>,
) -> Result<(Vec<(ComponentAddress, Decimal)>, Vec<ComponentAddress>), E> {
    let mut jailed = Vec::new();
    let Some(total_stake) = active_set_stake.checked_add(jailed_stake) else {
        return Ok((jailed, Vec::new()));
    };
    let mut jailed_stake = jailed_stake;
    let mut remaining_registered = registered_validator_count;
    for (index, (address, stake, counter)) in candidates.iter().enumerate() {
        let new_jailed_stake = jailed_stake.checked_add(*stake);
        let within_stake_limit = new_jailed_stake
            .and_then(|sum| sum.checked_mul(VALIDATOR_JAILING_MAX_JAILED_STAKE_DIVISOR))
            .is_some_and(|limit_check| limit_check <= total_stake);
        let within_count_limit =
            remaining_registered > VALIDATOR_JAILING_MIN_REGISTERED_VALIDATORS as usize;
        let (Some(new_jailed_stake), true, true) =
            (new_jailed_stake, within_stake_limit, within_count_limit)
        else {
            // Candidates are ordered by ascending stake, so no further candidate fits either.
            let skipped = candidates[index..]
                .iter()
                .map(|(address, _, _)| *address)
                .collect();
            return Ok((jailed, skipped));
        };
        if try_jail(address, *counter)? {
            jailed.push((*address, *stake));
            jailed_stake = new_jailed_stake;
            remaining_registered = remaining_registered.saturating_sub(1);
        }
    }
    Ok((jailed, Vec::new()))
}

impl ConsensusManagerBlueprint {
    /// Applies the jailing rules at an epoch change. Must be called after the emissions of the
    /// concluded epoch were applied, and before the next validator set is selected.
    pub(crate) fn apply_validator_jailing<Y: SystemApi<RuntimeError>>(
        validator_set: &ActiveValidatorSet,
        statistics: &[ProposalStatistic],
        concluded_epoch: Epoch,
        api: &mut Y,
    ) -> Result<(), RuntimeError> {
        let handle = api.actor_open_field(
            ACTOR_STATE_SELF,
            ConsensusManagerField::Jailing.into(),
            LockFlags::MUTABLE,
        )?;
        let mut jailing = api
            .field_read_typed::<ConsensusManagerJailingFieldPayload>(handle)?
            .fully_update_and_into_latest_version();

        Self::refresh_jailed_validator_stakes(&mut jailing, api)?;

        let Some(plan) = plan_jailing(&jailing.epochs_without_proposal, validator_set, statistics)
        else {
            // Fail-open: keep the previous jailing state, do not jail anyone.
            api.field_close(handle)?;
            return Ok(());
        };
        jailing.epochs_without_proposal = plan.epochs_without_proposal;

        if !plan.candidates.is_empty() {
            // `None` on an (unexpected) overflow, in which case nobody is jailed in this epoch.
            let jailed_stake = jailing
                .jailed_validators
                .values()
                .try_fold(Decimal::ZERO, |sum, stake| sum.checked_add(*stake));

            // We only need to know whether more than the minimum number of registered validators
            // remain - so we do not need to read more entries than that from the index.
            let read_limit = (VALIDATOR_JAILING_MIN_REGISTERED_VALIDATORS as usize)
                .saturating_add(plan.candidates.len());
            let registered_validator_count = api
                .actor_sorted_index_scan_typed::<ComponentAddress, ConsensusManagerRegisteredValidatorByStakeEntryPayload>(
                    ACTOR_STATE_SELF,
                    ConsensusManagerCollection::RegisteredValidatorByStakeSortedIndex
                        .collection_index(),
                    u32::try_from(read_limit).unwrap_or(u32::MAX),
                )?
                .len();

            if let Some(jailed_stake) = jailed_stake {
                let (jailed, skipped) = jail_within_limits(
                    &plan.candidates,
                    plan.active_set_stake,
                    jailed_stake,
                    registered_validator_count,
                    |address, counter| {
                        let rtn = api.call_method(
                            address.as_node_id(),
                            VALIDATOR_JAIL_IDENT,
                            scrypto_encode(&ValidatorJailInput {
                                epoch: concluded_epoch,
                                epochs_without_proposal: counter,
                            })
                            .unwrap(),
                        )?;
                        Ok::<_, RuntimeError>(
                            scrypto_decode::<ValidatorJailOutput>(&rtn).unwrap_or(false),
                        )
                    },
                )?;
                for (address, stake) in jailed {
                    jailing.epochs_without_proposal.shift_remove(&address);
                    jailing.jailed_validators.insert(address, stake);
                }
                if !skipped.is_empty() {
                    Runtime::emit_event(
                        api,
                        ValidatorJailingLimitReachedEvent {
                            epoch: concluded_epoch,
                            skipped_validators: skipped,
                        },
                    )?;
                }
            }
        }

        api.field_write_typed(
            handle,
            &ConsensusManagerJailingFieldPayload::from_content_source(jailing),
        )?;
        api.field_close(handle)?;
        Ok(())
    }

    /// Refreshes the last known stake of a bounded number of jailed validators (round-robin), and
    /// drops jailed validators without any stake left (they do not count towards the limit).
    fn refresh_jailed_validator_stakes<Y: SystemApi<RuntimeError>>(
        jailing: &mut ValidatorJailingSubstate,
        api: &mut Y,
    ) -> Result<(), RuntimeError> {
        let count = jailing.jailed_validators.len();
        if count == 0 {
            jailing.stake_refresh_cursor = 0;
            return Ok(());
        }
        let refreshes = count.min(VALIDATOR_JAILING_STAKE_REFRESHES_PER_EPOCH);
        let start = (jailing.stake_refresh_cursor as usize) % count;
        for offset in 0..refreshes {
            let index = (start + offset) % count;
            let Some((address, _)) = jailing.jailed_validators.get_index(index) else {
                continue;
            };
            let address = *address;
            let rtn = api.call_method(
                address.as_node_id(),
                VALIDATOR_TOTAL_STAKE_XRD_AMOUNT_IDENT,
                scrypto_encode(&ValidatorTotalStakeXrdAmountInput {}).unwrap(),
            )?;
            if let Ok(stake) = scrypto_decode::<ValidatorTotalStakeXrdAmountOutput>(&rtn) {
                jailing.jailed_validators.insert(address, stake);
            }
        }
        jailing.stake_refresh_cursor = u32::try_from((start + refreshes) % count).unwrap_or(0);
        jailing.remove_jailed_validators(|_, stake| !stake.is_positive());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(n: u8) -> ComponentAddress {
        ComponentAddress::new_or_panic(
            NodeId::new(EntityType::GlobalValidator as u8, &[n; NodeId::RID_LENGTH]).0,
        )
    }

    fn set_of(stakes: &[u64]) -> ActiveValidatorSet {
        ActiveValidatorSet {
            validators_by_stake_desc: stakes
                .iter()
                .enumerate()
                .map(|(i, stake)| {
                    (
                        address(i as u8),
                        Validator {
                            key: Secp256k1PublicKey([0; Secp256k1PublicKey::LENGTH]),
                            stake: Decimal::from(*stake),
                        },
                    )
                })
                .collect(),
        }
    }

    fn stat(made: u64, missed: u64) -> ProposalStatistic {
        ProposalStatistic { made, missed }
    }

    #[test]
    fn counter_increments_only_for_epochs_with_misses_and_no_successes() {
        // 60 validators with equal stake, i.e. each one below 2%
        let set = set_of(&[10; 60]);
        let counters = indexmap!(address(0) => 5, address(1) => 5, address(2) => 5);
        let mut statistics = vec![stat(1, 0); 60];
        statistics[0] = stat(0, 3);
        statistics[1] = stat(1, 3);
        statistics[2] = stat(0, 0);
        statistics[3] = stat(0, 1);
        let plan = plan_jailing(&counters, &set, &statistics).unwrap();
        assert_eq!(
            plan.epochs_without_proposal,
            indexmap!(address(0) => 6, address(2) => 5, address(3) => 1)
        );
        assert!(plan.candidates.is_empty());
    }

    #[test]
    fn validator_above_two_percent_is_exempt() {
        // 51 validators with stake 1 => 2 / 53 > 2%, 1 / 53 < 2%
        let mut stakes = vec![2u64];
        stakes.extend(std::iter::repeat(1).take(51));
        let set = set_of(&stakes);
        let counters = indexmap!(
            address(0) => VALIDATOR_JAILING_EPOCHS_WITHOUT_PROPOSAL,
            address(1) => VALIDATOR_JAILING_EPOCHS_WITHOUT_PROPOSAL,
        );
        let statistics = vec![stat(0, 1); stakes.len()];
        let plan = plan_jailing(&counters, &set, &statistics).unwrap();
        assert_eq!(plan.epochs_without_proposal.get(&address(0)), None);
        assert_eq!(
            plan.epochs_without_proposal.get(&address(1)),
            Some(&(VALIDATOR_JAILING_EPOCHS_WITHOUT_PROPOSAL + 1))
        );
        assert_eq!(plan.candidates.len(), 1);
        assert_eq!(plan.candidates[0].0, address(1));
    }

    #[test]
    fn candidates_are_ordered_by_ascending_stake() {
        let set = set_of(&[30, 20, 10]);
        let threshold = VALIDATOR_JAILING_EPOCHS_WITHOUT_PROPOSAL - 1;
        let counters =
            indexmap!(address(0) => threshold, address(1) => threshold, address(2) => threshold);
        let plan = plan_jailing(&counters, &set, &[stat(0, 1), stat(0, 1), stat(0, 1)]).unwrap();
        // All have more than 2% here, so none would be jailed - use a bigger set instead:
        assert!(plan.candidates.is_empty());

        let mut stakes = vec![1000u64; 60];
        stakes.extend([3u64, 2, 1]);
        let set = set_of(&stakes);
        let counters =
            indexmap!(address(60) => threshold, address(61) => threshold, address(62) => threshold);
        let statistics = vec![stat(0, 1); stakes.len()];
        let plan = plan_jailing(&counters, &set, &statistics).unwrap();
        let order: Vec<_> = plan.candidates.iter().map(|c| c.0).collect();
        assert_eq!(order, vec![address(62), address(61), address(60)]);
    }

    #[test]
    fn mismatched_statistics_skip_jailing() {
        let set = set_of(&[10, 10]);
        assert_eq!(plan_jailing(&index_map_new(), &set, &[stat(0, 1)]), None);
    }

    /// Runs [`jail_within_limits`], where all candidates except `unregistered` can be jailed.
    fn jail(
        candidates: &[(ComponentAddress, Decimal, u64)],
        active_set_stake: Decimal,
        jailed_stake: Decimal,
        registered_validator_count: usize,
        unregistered: &[ComponentAddress],
    ) -> (
        Vec<(ComponentAddress, Decimal)>,
        Vec<ComponentAddress>,
        usize,
    ) {
        let mut calls = 0;
        let (jailed, skipped) = jail_within_limits::<()>(
            candidates,
            active_set_stake,
            jailed_stake,
            registered_validator_count,
            |address, _| {
                calls += 1;
                Ok(!unregistered.contains(address))
            },
        )
        .unwrap();
        (jailed, skipped, calls)
    }

    fn select_validators_to_jail(
        candidates: &[(ComponentAddress, Decimal, u64)],
        active_set_stake: Decimal,
        jailed_stake: Decimal,
        registered_validator_count: usize,
    ) -> Option<(Vec<(ComponentAddress, Decimal)>, Vec<ComponentAddress>)> {
        let (jailed, skipped, _) = jail(
            candidates,
            active_set_stake,
            jailed_stake,
            registered_validator_count,
            &[],
        );
        Some((jailed, skipped))
    }

    #[test]
    fn unregistered_candidates_do_not_count_towards_the_limits() {
        // Count limit: 51 registered (the unregistered candidate 1 is not among them).
        let candidates = vec![(address(1), dec!(1), 600), (address(2), dec!(1), 600)];
        let (jailed, skipped, calls) =
            jail(&candidates, dec!(1000), Decimal::ZERO, 51, &[address(1)]);
        assert_eq!(jailed, vec![(address(2), dec!(1))]);
        assert!(skipped.is_empty());
        assert_eq!(calls, 2);

        // Stake limit: total = 90 => limit 9; the unregistered 5 does not use it up.
        let candidates = vec![
            (address(1), dec!(4), 600),
            (address(2), dec!(5), 600),
            (address(3), dec!(5), 600),
        ];
        let (jailed, skipped, _) = jail(&candidates, dec!(90), Decimal::ZERO, 100, &[address(2)]);
        assert_eq!(jailed, vec![(address(1), dec!(4)), (address(3), dec!(5))]);
        assert!(skipped.is_empty());
    }

    #[test]
    fn candidates_beyond_the_limits_are_not_called() {
        let candidates = vec![(address(1), dec!(1), 600), (address(2), dec!(1), 600)];
        let (jailed, skipped, calls) = jail(&candidates, dec!(1000), Decimal::ZERO, 50, &[]);
        assert!(jailed.is_empty());
        assert_eq!(skipped, vec![address(1), address(2)]);
        assert_eq!(calls, 0);
    }

    #[test]
    fn jail_errors_are_propagated() {
        let candidates = vec![(address(1), dec!(1), 600), (address(2), dec!(1), 600)];
        let result = jail_within_limits(&candidates, dec!(1000), Decimal::ZERO, 100, |_, _| {
            Err::<bool, _>("error")
        });
        assert_eq!(result, Err("error"));
    }

    fn jailed_set(count: u8, cursor: u32) -> ValidatorJailingSubstate {
        ValidatorJailingSubstate {
            epochs_without_proposal: index_map_new(),
            jailed_validators: (0..count).map(|i| (address(i), dec!(10))).collect(),
            stake_refresh_cursor: cursor,
        }
    }

    #[test]
    fn removing_jailed_validators_keeps_the_refresh_cursor_on_the_same_entry() {
        // Removal before the cursor: the cursor moves along with its entry.
        let mut jailing = jailed_set(15, 10);
        assert!(jailing.remove_jailed_validators(|a, _| *a == address(3)));
        assert_eq!(jailing.jailed_validators.len(), 14);
        assert_eq!(jailing.stake_refresh_cursor, 9);
        assert_eq!(
            jailing.jailed_validators.get_index(9).unwrap().0,
            &address(10)
        );

        // Removal at and after the cursor: the cursor stays (now at the following entry).
        let mut jailing = jailed_set(15, 10);
        assert!(jailing.remove_jailed_validators(|a, _| { *a == address(10) || *a == address(12) }));
        assert_eq!(jailing.stake_refresh_cursor, 10);
        assert_eq!(
            jailing.jailed_validators.get_index(10).unwrap().0,
            &address(11)
        );

        // Removal of all entries from the cursor on: wraps around to the start.
        let mut jailing = jailed_set(15, 10);
        assert!(jailing.remove_jailed_validators(|a, _| *a >= address(10)));
        assert_eq!(jailing.jailed_validators.len(), 10);
        assert_eq!(jailing.stake_refresh_cursor, 0);

        // Removal of everything.
        let mut jailing = jailed_set(15, 10);
        assert!(jailing.remove_jailed_validators(|_, _| true));
        assert_eq!(jailing.stake_refresh_cursor, 0);

        // Nothing removed.
        let mut jailing = jailed_set(15, 10);
        assert!(!jailing.remove_jailed_validators(|_, _| false));
        assert_eq!(jailing.stake_refresh_cursor, 10);
    }

    #[test]
    fn clearing_a_released_validator_keeps_the_refresh_cursor_on_the_same_entry() {
        let mut jailing = jailed_set(15, 10);
        assert!(jailing.clear_validator(&address(2), true));
        assert_eq!(jailing.stake_refresh_cursor, 9);
        assert_eq!(
            jailing.jailed_validators.get_index(9).unwrap().0,
            &address(10)
        );
        // A registered (not jailed) validator only loses its counter.
        let mut jailing = jailed_set(15, 10);
        assert!(!jailing.clear_validator(&address(2), false));
        assert_eq!(jailing.stake_refresh_cursor, 10);
    }

    #[test]
    fn selection_respects_jailed_stake_limit() {
        let candidates = vec![
            (address(1), dec!(4), 600),
            (address(2), dec!(5), 600),
            (address(3), dec!(6), 600),
        ];
        // total = 90 + 0 = 90 => limit 9: 4 fits, 4 + 5 = 9 fits, + 6 does not
        let (selected, skipped) =
            select_validators_to_jail(&candidates, dec!(90), Decimal::ZERO, 100).unwrap();
        assert_eq!(selected.len(), 2);
        assert_eq!(skipped, vec![address(3)]);
        // already jailed stake counts towards the limit
        let (selected, skipped) =
            select_validators_to_jail(&candidates, dec!(90), dec!(10), 100).unwrap();
        assert_eq!(selected.len(), 0);
        assert_eq!(skipped, vec![address(1), address(2), address(3)]);
    }

    #[test]
    fn selection_respects_minimum_registered_validators() {
        let candidates = vec![(address(1), dec!(1), 600), (address(2), dec!(1), 600)];
        let (selected, skipped) =
            select_validators_to_jail(&candidates, dec!(1000), Decimal::ZERO, 51).unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(skipped, vec![address(2)]);
        let (selected, skipped) =
            select_validators_to_jail(&candidates, dec!(1000), Decimal::ZERO, 50).unwrap();
        assert_eq!(selected.len(), 0);
        assert_eq!(skipped, vec![address(1), address(2)]);
    }
}
