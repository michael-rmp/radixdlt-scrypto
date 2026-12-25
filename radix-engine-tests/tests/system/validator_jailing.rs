//! Tests of the automatic validator jailing (introduced by the Flounder protocol update).
//! See `radix_engine::blueprints::consensus_manager::jailing` for the rules.

use radix_engine::blueprints::consensus_manager::*;
use radix_engine::system::system_db_reader::SystemDatabaseReader;
use radix_engine::updates::*;
use scrypto_test::prelude::*;

/// The number of rounds per epoch in these tests. Each epoch is concluded by a single round change,
/// which reports `ROUNDS_PER_EPOCH - 1` gap rounds (i.e. missed proposals).
const ROUNDS_PER_EPOCH: u64 = 10;
const THRESHOLD: u64 = VALIDATOR_JAILING_EPOCHS_WITHOUT_PROPOSAL;

struct JailingTestLedger {
    ledger: DefaultLedgerSimulator,
    keys: Vec<Secp256k1PublicKey>,
    addresses: Vec<ComponentAddress>,
    rounds_per_epoch: u64,
}

fn equal_stakes(count: usize) -> Vec<Decimal> {
    vec![dec!(1000); count]
}

impl JailingTestLedger {
    /// A ledger with one validator per given stake (validator `i` is owned by the account of key `i + 1`).
    fn new(stakes: &[Decimal]) -> Self {
        Self::new_at(stakes, ProtocolVersion::LATEST)
    }

    fn new_at(stakes: &[Decimal], protocol_version: ProtocolVersion) -> Self {
        Self::new_with(stakes, protocol_version, ROUNDS_PER_EPOCH, Decimal::ZERO)
    }

    /// Like [`Self::new_at`], with a custom number of rounds per epoch and emission per epoch.
    fn new_with(
        stakes: &[Decimal],
        protocol_version: ProtocolVersion,
        rounds_per_epoch: u64,
        emission_xrd_per_epoch: Decimal,
    ) -> Self {
        let mut validators = Vec::new();
        let mut accounts = Vec::new();
        let mut allocations = Vec::new();
        let mut keys = Vec::new();
        for (i, stake) in stakes.iter().enumerate() {
            let key = Secp256k1PrivateKey::from_u64(i as u64 + 1)
                .unwrap()
                .public_key();
            let account = ComponentAddress::preallocated_account_from_public_key(&key);
            validators.push(GenesisValidator {
                key,
                accept_delegated_stake: true,
                is_registered: true,
                fee_factor: Decimal::ONE,
                metadata: vec![],
                owner: account,
            });
            accounts.push(account);
            allocations.push((
                key,
                vec![GenesisStakeAllocation {
                    account_index: i as u32,
                    xrd_amount: *stake,
                }],
            ));
            keys.push(key);
        }
        let genesis = BabylonSettings {
            genesis_data_chunks: vec![
                GenesisDataChunk::Validators(validators),
                GenesisDataChunk::Stakes {
                    accounts,
                    allocations,
                },
            ],
            genesis_epoch: Epoch::of(1),
            consensus_manager_config: ConsensusManagerConfig::test_default()
                .with_max_validators(100)
                .with_total_emission_xrd_per_epoch(emission_xrd_per_epoch)
                .with_epoch_change_condition(EpochChangeCondition {
                    min_round_count: rounds_per_epoch,
                    max_round_count: rounds_per_epoch,
                    target_duration_millis: 0,
                }),
            initial_time_ms: 1,
            initial_current_leader: Some(0),
            faucet_supply: *DEFAULT_TESTING_FAUCET_SUPPLY,
        };
        let ledger = LedgerSimulatorBuilder::new()
            .with_custom_protocol(|builder| {
                builder
                    .configure_babylon(|_| genesis)
                    .from_bootstrap_to(protocol_version)
            })
            .build();
        let addresses = keys
            .iter()
            .map(|key| ledger.get_active_validator_with_key(key))
            .collect();
        Self {
            ledger,
            keys,
            addresses,
            rounds_per_epoch,
        }
    }

    fn validator_set(&self) -> ActiveValidatorSet {
        let reader = SystemDatabaseReader::new(self.ledger.substate_db());
        reader
            .read_typed_object_field::<ConsensusManagerCurrentValidatorSetFieldPayload>(
                CONSENSUS_MANAGER.as_node_id(),
                ModuleId::Main,
                ConsensusManagerField::CurrentValidatorSet.field_index(),
            )
            .unwrap()
            .fully_update_and_into_latest_version()
            .validator_set
    }

    fn jailing_state(&self) -> ValidatorJailingSubstate {
        let reader = SystemDatabaseReader::new(self.ledger.substate_db());
        reader
            .read_typed_object_field::<ConsensusManagerJailingFieldPayload>(
                CONSENSUS_MANAGER.as_node_id(),
                ModuleId::Main,
                ConsensusManagerField::Jailing.field_index(),
            )
            .unwrap()
            .fully_update_and_into_latest_version()
    }

    fn counter(&self, validator: usize) -> u64 {
        self.jailing_state()
            .epochs_without_proposal
            .get(&self.addresses[validator])
            .copied()
            .unwrap_or(0)
    }

    fn is_registered(&self, validator: usize) -> bool {
        self.ledger
            .get_validator_info(self.addresses[validator])
            .is_registered
    }

    fn is_in_set(&self, validator: usize) -> bool {
        self.validator_set()
            .validators_by_stake_desc
            .contains_key(&self.addresses[validator])
    }

    /// Concludes the current epoch: each validator in `missing` misses (at least) one proposal and
    /// makes none; the largest other validator of the set makes the one successful proposal; all
    /// remaining validators have no assigned proposal (`0 / 0`).
    fn conclude_epoch(&mut self, missing: &[usize]) -> TransactionReceipt {
        self.conclude_epoch_with_leader(missing, None)
    }

    /// Like [`Self::conclude_epoch`], with an explicitly chosen leader (which makes the successful proposal).
    fn conclude_epoch_with_leader(
        &mut self,
        missing: &[usize],
        leader: Option<usize>,
    ) -> TransactionReceipt {
        let set = self.validator_set();
        let index_of = |address: &ComponentAddress| {
            set.validators_by_stake_desc
                .get_index_of(address)
                .map(|index| index as ValidatorIndex)
        };
        let missing_addresses: Vec<_> = missing.iter().map(|v| self.addresses[*v]).collect();
        let leader = match leader {
            Some(leader) => index_of(&self.addresses[leader]).expect("leader must be in the set"),
            None => set
                .validators_by_stake_desc
                .keys()
                .position(|address| !missing_addresses.contains(address))
                .expect("at least one validator must make a proposal")
                as ValidatorIndex,
        };
        let mut gap_round_leaders: Vec<ValidatorIndex> =
            missing_addresses.iter().filter_map(index_of).collect();
        assert!(gap_round_leaders.len() < self.rounds_per_epoch as usize);
        while gap_round_leaders.len() < (self.rounds_per_epoch - 1) as usize {
            gap_round_leaders.push(leader);
        }
        let timestamp = self.ledger.get_current_proposer_timestamp_ms();
        let receipt = self.ledger.execute_system_transaction(
            ManifestBuilder::new_system_v1()
                .call_method(
                    CONSENSUS_MANAGER,
                    CONSENSUS_MANAGER_NEXT_ROUND_IDENT,
                    ConsensusManagerNextRoundInput {
                        round: Round::of(self.rounds_per_epoch),
                        proposer_timestamp_ms: timestamp,
                        leader_proposal_history: LeaderProposalHistory {
                            gap_round_leaders,
                            current_leader: leader,
                            is_fallback: false,
                        },
                    },
                )
                .build(),
            btreeset![system_execution(SystemExecution::Validator)],
        );
        // All events (including the jailing events) must be convertible into typed native events.
        assert_receipt_events_can_be_typed(receipt.expect_commit_success());
        receipt
    }

    /// Concludes `count` epochs with the given missing validators; returns the receipt of the last one.
    fn conclude_epochs(&mut self, count: u64, missing: &[usize]) -> TransactionReceipt {
        assert!(count > 0);
        for _ in 1..count {
            self.conclude_epoch(missing);
        }
        self.conclude_epoch(missing)
    }

    fn register(&mut self, validator: usize) -> TransactionReceipt {
        let key = self.keys[validator];
        let address = self.addresses[validator];
        let manifest = ManifestBuilder::new()
            .lock_fee_from_faucet()
            .create_proof_from_account_of_non_fungibles(
                ComponentAddress::preallocated_account_from_public_key(&key),
                VALIDATOR_OWNER_BADGE,
                [NonFungibleLocalId::bytes(address.as_node_id().0).unwrap()],
            )
            .register_validator(address)
            .build();
        self.ledger
            .execute_manifest(manifest, vec![NonFungibleGlobalId::from_public_key(key)])
    }

    fn jailed_events(&self, receipt: &TransactionReceipt) -> Vec<ValidatorJailedEvent> {
        self.ledger
            .extract_events_of_type::<ValidatorJailedEvent>(receipt.expect_commit_success())
    }

    fn limit_events(&self, receipt: &TransactionReceipt) -> Vec<ValidatorJailingLimitReachedEvent> {
        self.ledger
            .extract_events_of_type::<ValidatorJailingLimitReachedEvent>(
                receipt.expect_commit_success(),
            )
    }
}

#[test]
fn validator_is_jailed_after_threshold_epochs_without_proposal() {
    let mut t = JailingTestLedger::new(&equal_stakes(60));

    t.conclude_epochs(THRESHOLD - 1, &[59]);
    assert_eq!(t.counter(59), THRESHOLD - 1);
    assert!(t.is_registered(59));
    assert!(t.is_in_set(59));

    let receipt = t.conclude_epoch(&[59]);
    assert!(!t.is_registered(59));
    assert!(!t.is_in_set(59));
    assert_eq!(
        t.jailed_events(&receipt),
        vec![ValidatorJailedEvent {
            epoch: Epoch::of(THRESHOLD + 1),
            epochs_without_proposal: THRESHOLD,
        }]
    );
    let next_epoch = receipt.expect_commit_success().next_epoch().unwrap();
    assert!(!next_epoch
        .validator_set
        .validators_by_stake_desc
        .contains_key(&t.addresses[59]));
    let state = t.jailing_state();
    assert_eq!(state.epochs_without_proposal.get(&t.addresses[59]), None);
    assert_eq!(state.jailed_validators.len(), 1);
    assert!(state.jailed_validators.contains_key(&t.addresses[59]));
    // all other validators are unaffected
    assert!((0..59).all(|v| t.is_registered(v) && t.is_in_set(v)));
}

#[test]
fn successful_proposal_resets_the_counter() {
    let mut t = JailingTestLedger::new(&equal_stakes(60));

    t.conclude_epochs(THRESHOLD - 1, &[59]);
    // validator 59 makes a successful proposal in this epoch
    t.conclude_epoch_with_leader(&[], Some(59));
    assert_eq!(t.counter(59), 0);

    t.conclude_epochs(THRESHOLD - 1, &[59]);
    assert!(t.is_registered(59));
    assert_eq!(t.counter(59), THRESHOLD - 1);
}

#[test]
fn epochs_without_assigned_proposals_do_not_change_the_counter() {
    let mut t = JailingTestLedger::new(&equal_stakes(60));

    t.conclude_epochs(100, &[59]);
    t.conclude_epochs(200, &[]);
    assert_eq!(t.counter(59), 100);
    t.conclude_epochs(THRESHOLD - 101, &[59]);
    assert!(t.is_registered(59));

    let receipt = t.conclude_epoch(&[59]);
    assert_eq!(t.jailed_events(&receipt).len(), 1);
    assert!(!t.is_registered(59));
}

#[test]
fn validator_with_more_than_two_percent_of_stake_is_never_jailed() {
    // validator 0: 5000 / 64000 = 7.8% of the stake
    let mut stakes = equal_stakes(60);
    stakes[0] = dec!(5000);
    let mut t = JailingTestLedger::new(&stakes);

    t.conclude_epochs(THRESHOLD + 10, &[0]);
    assert!(t.is_registered(0));
    assert!(t.is_in_set(0));
    assert_eq!(t.counter(0), 0);
}

#[test]
fn validator_falling_below_two_percent_starts_counting_from_zero() {
    // validator 0: 3000 / 62000 = 4.8% of the stake
    let mut stakes = equal_stakes(60);
    stakes[0] = dec!(3000);
    let mut t = JailingTestLedger::new(&stakes);
    t.conclude_epochs(THRESHOLD + 10, &[0]);
    assert_eq!(t.counter(0), 0);

    // the owner (the only staker) unstakes 2500: 500 / 59500 = 0.8% of the stake
    let key = t.keys[0];
    let account = ComponentAddress::preallocated_account_from_public_key(&key);
    let address = t.addresses[0];
    let stake_unit = t.ledger.get_validator_info(address).stake_unit_resource;
    let manifest = ManifestBuilder::new()
        .lock_fee_from_faucet()
        .withdraw_from_account(account, stake_unit, dec!(2500))
        .take_all_from_worktop(stake_unit, "stake_units")
        .unstake_validator(address, "stake_units")
        .try_deposit_entire_worktop_or_abort(account, None)
        .build();
    t.ledger
        .execute_manifest(manifest, vec![NonFungibleGlobalId::from_public_key(key)])
        .expect_commit_success();

    // The concluded epoch's validator set still has the old stake (exempt).
    t.conclude_epoch(&[0]);
    assert_eq!(t.counter(0), 0);
    // From now on it counts - from zero: the exempt epochs do not count towards jailing.
    t.conclude_epochs(THRESHOLD - 1, &[0]);
    assert_eq!(t.counter(0), THRESHOLD - 1);
    assert!(t.is_registered(0));
    let receipt = t.conclude_epoch(&[0]);
    assert_eq!(t.jailed_events(&receipt).len(), 1);
    assert!(!t.is_registered(0));
}

#[test]
fn register_resets_the_counter_and_prevents_jailing() {
    let mut t = JailingTestLedger::new(&equal_stakes(60));

    t.conclude_epochs(THRESHOLD - 1, &[59]);
    assert_eq!(t.counter(59), THRESHOLD - 1);

    // The owner calls `register` within the epoch which would otherwise lead to jailing.
    let receipt = t.register(59);
    let result = receipt.expect_commit_success();
    assert!(t
        .ledger
        .extract_events_of_type::<RegisterValidatorEvent>(result)
        .is_empty());
    assert_eq!(t.counter(59), 0);

    let receipt = t.conclude_epoch(&[59]);
    assert!(t.jailed_events(&receipt).is_empty());
    assert!(t.is_registered(59));
    assert_eq!(t.counter(59), 1);
}

#[test]
fn register_releases_a_jailed_validator() {
    let mut t = JailingTestLedger::new(&equal_stakes(60));
    t.conclude_epochs(THRESHOLD, &[59]);
    assert!(!t.is_registered(59));

    let receipt = t.register(59);
    let result = receipt.expect_commit_success();
    assert_eq!(
        t.ledger
            .extract_events_of_type::<RegisterValidatorEvent>(result)
            .len(),
        1
    );
    assert!(t.is_registered(59));
    assert!(t.jailing_state().jailed_validators.is_empty());

    // back in the active set from the next epoch on
    assert!(!t.is_in_set(59));
    t.conclude_epoch(&[]);
    assert!(t.is_in_set(59));
    assert_eq!(t.counter(59), 0);
}

#[test]
fn combined_jailed_stake_is_limited_to_ten_percent() {
    // 60 equal validators: 6 of them are exactly 10% of the stake
    let mut t = JailingTestLedger::new(&equal_stakes(60));
    let missing: Vec<usize> = (51..60).collect(); // 9 validators

    t.conclude_epochs(THRESHOLD - 1, &missing);
    let receipt = t.conclude_epoch(&missing);
    assert_eq!(t.jailed_events(&receipt).len(), 6);
    assert_eq!(missing.iter().filter(|v| !t.is_registered(**v)).count(), 6);
    // the limit event names exactly the 3 candidates which are still registered
    let limit_events = t.limit_events(&receipt);
    assert_eq!(limit_events.len(), 1);
    assert_eq!(limit_events[0].epoch, Epoch::of(THRESHOLD + 1));
    let still_registered: IndexSet<ComponentAddress> = missing
        .iter()
        .filter(|v| t.is_registered(**v))
        .map(|v| t.addresses[*v])
        .collect();
    assert_eq!(limit_events[0].skipped_validators.len(), 3);
    assert_eq!(
        limit_events[0]
            .skipped_validators
            .iter()
            .copied()
            .collect::<IndexSet<_>>(),
        still_registered
    );

    // the skipped validators keep their counter and are jailed once the limit allows it
    let jailed: Vec<usize> = missing
        .iter()
        .copied()
        .filter(|v| !t.is_registered(*v))
        .collect();
    let skipped: Vec<usize> = missing
        .iter()
        .copied()
        .filter(|v| t.is_registered(*v))
        .collect();
    assert!(skipped.iter().all(|v| t.counter(*v) >= THRESHOLD));
    t.register(jailed[0]).expect_commit_success();
    t.register(jailed[1]).expect_commit_success();
    // jailed: 4 x 1000, active set: 54 x 1000 => limit 5800 => only one more fits
    let receipt = t.conclude_epoch(&skipped);
    assert_eq!(t.jailed_events(&receipt).len(), 1);
    assert_eq!(
        t.limit_events(&receipt)
            .iter()
            .map(|e| e.skipped_validators.len())
            .collect::<Vec<_>>(),
        vec![2]
    );
}

#[test]
fn at_least_fifty_registered_validators_remain() {
    // 52 equal validators (each below 2%), 3 of them stop proposing
    let mut t = JailingTestLedger::new(&equal_stakes(52));
    let missing = [49, 50, 51];

    let receipt = t.conclude_epochs(THRESHOLD, &missing);
    assert_eq!(t.jailed_events(&receipt).len(), 2);
    assert_eq!((0..52).filter(|v| t.is_registered(*v)).count(), 50);
    // the limit event names the one candidate which stays registered
    let skipped: Vec<ComponentAddress> = missing
        .iter()
        .filter(|v| t.is_registered(**v))
        .map(|v| t.addresses[*v])
        .collect();
    assert_eq!(skipped.len(), 1);
    assert_eq!(
        t.limit_events(&receipt),
        vec![ValidatorJailingLimitReachedEvent {
            epoch: Epoch::of(THRESHOLD + 1),
            skipped_validators: skipped,
        }]
    );
}

#[test]
fn jail_cannot_be_called_from_a_transaction() {
    let mut t = JailingTestLedger::new(&equal_stakes(60));
    let key = t.keys[59];
    let address = t.addresses[59];
    let manifest = ManifestBuilder::new()
        .lock_fee_from_faucet()
        .create_proof_from_account_of_non_fungibles(
            ComponentAddress::preallocated_account_from_public_key(&key),
            VALIDATOR_OWNER_BADGE,
            [NonFungibleLocalId::bytes(address.as_node_id().0).unwrap()],
        )
        .call_method(
            address,
            VALIDATOR_JAIL_IDENT,
            ValidatorJailInput {
                epoch: Epoch::of(1),
                epochs_without_proposal: 1,
            },
        )
        .build();
    let receipt = t
        .ledger
        .execute_manifest(manifest, vec![NonFungibleGlobalId::from_public_key(key)]);
    receipt.expect_specific_failure(|e| {
        matches!(
            e,
            RuntimeError::SystemModuleError(SystemModuleError::AuthError(..))
                | RuntimeError::SystemError(..)
        )
    });
    assert!(t.is_registered(59));
}

#[test]
fn no_jailing_before_the_protocol_update() {
    let mut t = JailingTestLedger::new_at(&equal_stakes(60), ProtocolVersion::EagleRay);
    t.conclude_epochs(THRESHOLD + 10, &[59]);
    assert!(t.is_registered(59));
    assert!(t.is_in_set(59));
}

#[test]
fn protocol_update_enables_jailing_on_an_existing_ledger() {
    let mut t = JailingTestLedger::new_at(&equal_stakes(60), ProtocolVersion::EagleRay);
    t.conclude_epochs(THRESHOLD + 10, &[59]);
    assert!(t.is_registered(59));

    ProtocolBuilder::for_simulator()
        .from_current_to_latest()
        .commit_each_protocol_update(t.ledger.substate_db_mut());
    t.ledger
        .update_transaction_validator_after_manual_protocol_update();

    // Counting starts with the protocol update.
    assert_eq!(t.jailing_state(), ValidatorJailingSubstate::default());
    t.conclude_epochs(THRESHOLD - 1, &[59]);
    assert!(t.is_registered(59));
    t.conclude_epoch(&[59]);
    assert!(!t.is_registered(59));

    // Other functionality of the package keeps working (incl. the Anemone time functions).
    let receipt = t.ledger.execute_manifest(
        ManifestBuilder::new()
            .lock_fee_from_faucet()
            .call_method(
                CONSENSUS_MANAGER,
                CONSENSUS_MANAGER_GET_CURRENT_TIME_IDENT,
                ConsensusManagerGetCurrentTimeInputV2 {
                    precision: TimePrecisionV2::Second,
                },
            )
            .build(),
        vec![],
    );
    receipt.expect_commit_success();
    t.register(59).expect_commit_success();
    assert!(t.is_registered(59));
}

#[test]
fn jailed_stake_is_refreshed_after_unstaking() {
    let mut t = JailingTestLedger::new(&equal_stakes(60));
    t.conclude_epochs(THRESHOLD, &[59]);
    assert_eq!(
        t.jailing_state().jailed_validators.get(&t.addresses[59]),
        Some(&dec!(1000))
    );

    // the owner (the only staker) unstakes everything
    let key = t.keys[59];
    let account = ComponentAddress::preallocated_account_from_public_key(&key);
    let address = t.addresses[59];
    let stake_unit = t.ledger.get_validator_info(address).stake_unit_resource;
    let manifest = ManifestBuilder::new()
        .lock_fee_from_faucet()
        .withdraw_from_account(account, stake_unit, dec!(1000))
        .take_all_from_worktop(stake_unit, "stake_units")
        .unstake_validator(address, "stake_units")
        .try_deposit_entire_worktop_or_abort(account, None)
        .build();
    t.ledger
        .execute_manifest(manifest, vec![NonFungibleGlobalId::from_public_key(key)])
        .expect_commit_success();

    // the next epoch change refreshes the stake and drops the validator from the jailed stake
    t.conclude_epoch(&[]);
    assert!(t.jailing_state().jailed_validators.is_empty());
}

#[test]
fn epoch_change_with_maximum_number_of_jailings() {
    // Worst case for a single epoch change: a full set of 100 validators with emissions, of which
    // 50 (small ones) stop proposing at once - the maximum which can be jailed in one epoch, as at
    // least 50 registered validators must remain. Every jailing adds two events and two calls.
    // Note: round update transactions run without the limits and costing modules (see
    // `RoundUpdateTransactionV1`), so the duration is the relevant measure.
    let mut stakes = vec![dec!(1000000); 50];
    stakes.extend(vec![dec!(1000); 50]);
    let mut t = JailingTestLedger::new_with(&stakes, ProtocolVersion::LATEST, 60, dec!(1000));
    let missing: Vec<usize> = (50..100).collect();

    let start = std::time::Instant::now();
    let normal = t.conclude_epoch(&[]);
    let normal_duration = start.elapsed();
    t.conclude_epochs(THRESHOLD - 1, &missing);
    let start = std::time::Instant::now();
    let receipt = t.conclude_epoch(&missing);
    let duration = start.elapsed();

    assert_eq!(t.jailed_events(&receipt).len(), 50);
    assert_eq!((0..100).filter(|v| t.is_registered(*v)).count(), 50);
    assert!(!t.is_in_set(99));
    let start = std::time::Instant::now();
    t.conclude_epoch(&[]);
    let refresh_duration = start.elapsed();
    println!(
        "normal epoch change: {} events, {:?}; with 50 jailings: {} events, {:?}; refreshing 10 jailed stakes: {:?}",
        normal.expect_commit_success().application_events.len(),
        normal_duration,
        receipt.expect_commit_success().application_events.len(),
        duration,
        refresh_duration,
    );
}

#[test]
fn jailed_stakes_are_refreshed_round_robin() {
    // 55 large and 15 small validators: all 15 small ones are jailed (well within 10% of the stake,
    // and 55 registered validators remain).
    let mut stakes = vec![dec!(1000); 55];
    stakes.extend(vec![dec!(10); 15]);
    let mut t = JailingTestLedger::new_with(&stakes, ProtocolVersion::LATEST, 20, Decimal::ZERO);
    let missing: Vec<usize> = (55..70).collect();
    let receipt = t.conclude_epochs(THRESHOLD, &missing);
    assert_eq!(t.jailed_events(&receipt).len(), 15);
    assert_eq!(t.jailing_state().jailed_validators.len(), 15);
    assert_eq!(t.jailing_state().stake_refresh_cursor, 0);

    // Somebody stakes 5 XRD to each jailed validator.
    let account = ComponentAddress::preallocated_account_from_public_key(&t.keys[0]);
    let mut builder = ManifestBuilder::new()
        .lock_fee_from_faucet()
        .get_free_xrd_from_faucet();
    for v in 55..70 {
        let bucket = format!("xrd_{v}");
        builder = builder
            .take_from_worktop(XRD, dec!(5), bucket.clone())
            .stake_validator(t.addresses[v], bucket);
    }
    let manifest = builder
        .try_deposit_entire_worktop_or_abort(account, None)
        .build();
    t.ledger
        .execute_manifest(manifest, vec![])
        .expect_commit_success();

    let refreshed = |t: &JailingTestLedger| {
        t.jailing_state()
            .jailed_validators
            .values()
            .filter(|stake| **stake == dec!(15))
            .count()
    };
    t.conclude_epoch(&[]);
    assert_eq!(refreshed(&t), 10);
    assert_eq!(t.jailing_state().stake_refresh_cursor, 10);
    t.conclude_epoch(&[]);
    assert_eq!(refreshed(&t), 15);
    assert_eq!(t.jailing_state().stake_refresh_cursor, 5);
}

#[test]
fn validator_unregistering_itself_in_the_jailing_epoch_is_not_jailed() {
    let mut t = JailingTestLedger::new(&equal_stakes(60));
    t.conclude_epochs(THRESHOLD - 1, &[59]);

    // The owner unregisters within the epoch which would otherwise lead to jailing.
    let key = t.keys[59];
    let address = t.addresses[59];
    let manifest = ManifestBuilder::new()
        .lock_fee_from_faucet()
        .create_proof_from_account_of_non_fungibles(
            ComponentAddress::preallocated_account_from_public_key(&key),
            VALIDATOR_OWNER_BADGE,
            [NonFungibleLocalId::bytes(address.as_node_id().0).unwrap()],
        )
        .unregister_validator(address)
        .build();
    t.ledger
        .execute_manifest(manifest, vec![NonFungibleGlobalId::from_public_key(key)])
        .expect_commit_success();

    // Still in the set of the concluded epoch, so it is a candidate - but `jail` changes nothing.
    let receipt = t.conclude_epoch(&[59]);
    assert!(t.jailed_events(&receipt).is_empty());
    assert!(t.limit_events(&receipt).is_empty());
    assert!(t.jailing_state().jailed_validators.is_empty());
    assert!(!t.is_in_set(59));

    // Its counter is dropped once it is no longer in the active set.
    t.conclude_epoch(&[]);
    assert_eq!(t.counter(59), 0);
    t.register(59).expect_commit_success();
    t.conclude_epoch(&[]);
    assert!(t.is_in_set(59));
}

#[test]
fn unregistered_candidate_does_not_use_up_the_jailing_limits() {
    // 52 validators, 2 of them stop proposing. Without validator 51, 51 validators stay
    // registered - so exactly one more can be jailed. Validator 51 has the smallest stake, so it
    // comes first in the (ascending) candidate order.
    let mut stakes = equal_stakes(52);
    stakes[51] = dec!(999);
    let mut t = JailingTestLedger::new(&stakes);
    let missing = [50, 51];
    t.conclude_epochs(THRESHOLD - 1, &missing);

    // Validator 51 unregisters itself in the last epoch.
    let key = t.keys[51];
    let address = t.addresses[51];
    let manifest = ManifestBuilder::new()
        .lock_fee_from_faucet()
        .create_proof_from_account_of_non_fungibles(
            ComponentAddress::preallocated_account_from_public_key(&key),
            VALIDATOR_OWNER_BADGE,
            [NonFungibleLocalId::bytes(address.as_node_id().0).unwrap()],
        )
        .unregister_validator(address)
        .build();
    t.ledger
        .execute_manifest(manifest, vec![NonFungibleGlobalId::from_public_key(key)])
        .expect_commit_success();

    // Validator 51 must not block validator 50: it is jailed, and no limit event is emitted.
    let receipt = t.conclude_epoch(&missing);
    let jailed = t.jailed_events(&receipt);
    assert_eq!(jailed.len(), 1);
    assert!(t.limit_events(&receipt).is_empty());
    assert!(!t.is_registered(50));
    assert_eq!(
        t.jailing_state()
            .jailed_validators
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        vec![t.addresses[50]]
    );
    assert_eq!((0..52).filter(|v| t.is_registered(*v)).count(), 50);
}

#[test]
fn releasing_a_jailed_validator_keeps_the_refresh_order() {
    // 55 large and 15 small validators, all 15 small ones get jailed.
    let mut stakes = vec![dec!(1000); 55];
    stakes.extend(vec![dec!(10); 15]);
    let mut t = JailingTestLedger::new_with(&stakes, ProtocolVersion::LATEST, 20, Decimal::ZERO);
    let missing: Vec<usize> = (55..70).collect();
    t.conclude_epochs(THRESHOLD, &missing);
    t.conclude_epoch(&[]);
    let state = t.jailing_state();
    assert_eq!(state.jailed_validators.len(), 15);
    assert_eq!(state.stake_refresh_cursor, 10);
    let next = *state.jailed_validators.get_index(10).unwrap().0;
    let released = *state.jailed_validators.get_index(2).unwrap().0;
    let released_index = t.addresses.iter().position(|a| *a == released).unwrap();

    // Releasing a validator before the cursor must not skip the next validator to be refreshed.
    t.register(released_index).expect_commit_success();
    let state = t.jailing_state();
    assert_eq!(state.jailed_validators.len(), 14);
    assert_eq!(state.stake_refresh_cursor, 9);
    assert_eq!(*state.jailed_validators.get_index(9).unwrap().0, next);
}

#[test]
fn consensus_manager_created_after_the_update_has_the_jailing_field() {
    let mut ledger = LedgerSimulatorBuilder::new().build();
    let address = ComponentAddress::new_or_panic([
        134, 12, 99, 24, 198, 49, 140, 108, 78, 27, 64, 204, 99, 24, 198, 49, 140, 247, 188, 165,
        46, 181, 74, 106, 134, 49, 140, 99, 24, 0,
    ]);
    let mut manifest_builder = ManifestBuilder::new_system_v1();
    let consensus_manager_reservation = manifest_builder.use_preallocated_address(
        address,
        CONSENSUS_MANAGER_PACKAGE,
        CONSENSUS_MANAGER_BLUEPRINT,
    );
    let validator_owner_reservation = manifest_builder.use_preallocated_address(
        VALIDATOR_OWNER_BADGE,
        RESOURCE_PACKAGE,
        NON_FUNGIBLE_RESOURCE_MANAGER_BLUEPRINT,
    );
    ledger
        .execute_system_transaction(
            manifest_builder
                .call_function(
                    CONSENSUS_MANAGER_PACKAGE,
                    CONSENSUS_MANAGER_BLUEPRINT,
                    CONSENSUS_MANAGER_CREATE_IDENT,
                    ConsensusManagerCreateManifestInput {
                        validator_owner_token_address: validator_owner_reservation,
                        component_address: consensus_manager_reservation,
                        initial_epoch: Epoch::of(1),
                        initial_config: ConsensusManagerConfig::test_default(),
                        initial_time_ms: 120000i64,
                        initial_current_leader: Some(0),
                    },
                )
                .build(),
            btreeset![system_execution(SystemExecution::Protocol)],
        )
        .expect_commit_success();

    let reader = SystemDatabaseReader::new(ledger.substate_db());
    let jailing = reader
        .read_typed_object_field::<ConsensusManagerJailingFieldPayload>(
            address.as_node_id(),
            ModuleId::Main,
            ConsensusManagerField::Jailing.field_index(),
        )
        .unwrap()
        .fully_update_and_into_latest_version();
    assert_eq!(jailing, ValidatorJailingSubstate::default());
}
