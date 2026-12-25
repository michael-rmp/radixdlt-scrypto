use super::*;
use crate::blueprints::consensus_manager::*;
use crate::blueprints::models::*;
use crate::blueprints::package::*;
use crate::internal_prelude::*;
use crate::system::system_db_reader::*;
use radix_engine_interface::blueprints::consensus_manager::*;

#[derive(Clone, ScryptoSbor)]
pub struct FlounderSettings {
    /// Introduces automatic jailing of validators which do not make any successful proposal for
    /// too many consecutive epochs (see [`ValidatorJailingSubstate`] for the rules).
    pub validator_jailing: UpdateSetting<NoSettings>,
}

impl UpdateSettings for FlounderSettings {
    type UpdateGenerator = FlounderGenerator;

    fn protocol_version() -> ProtocolVersion {
        ProtocolVersion::Flounder
    }

    fn all_enabled_as_default_for_network(network: &NetworkDefinition) -> Self {
        Self {
            validator_jailing: UpdateSetting::enabled_as_default_for_network(network),
        }
    }

    fn all_disabled() -> Self {
        Self {
            validator_jailing: UpdateSetting::Disabled,
        }
    }

    fn create_generator(&self) -> Self::UpdateGenerator {
        Self::UpdateGenerator {
            settings: self.clone(),
        }
    }
}

pub struct FlounderGenerator {
    settings: FlounderSettings,
}

impl ProtocolUpdateGenerator for FlounderGenerator {
    fn batch_groups(&self) -> Vec<Box<dyn ProtocolUpdateBatchGroupGenerator<'_> + '_>> {
        vec![FixedBatchGroupGenerator::named("principal")
            .add_batch("primary", |store| {
                generate_main_batch(store, &self.settings)
            })
            .build()]
    }
}

fn generate_main_batch(
    store: &dyn SubstateDatabase,
    FlounderSettings { validator_jailing }: &FlounderSettings,
) -> ProtocolUpdateBatch {
    let mut batch = ProtocolUpdateBatch::empty();

    if let UpdateSetting::Enabled(NoSettings) = validator_jailing {
        batch.mut_add_flash(
            "flounder-validator-jailing",
            generate_validator_jailing_state_updates(store),
        );
    }

    batch
}

/// Generates the state updates introducing validator jailing:
/// * a new native code ([`NativeCodeId::ConsensusManagerCode3`]) serving the exports listed in
///   [`ConsensusManagerJailingNativeCode::CONSENSUS_MANAGER_EXPORTS`] and
///   [`ConsensusManagerJailingNativeCode::VALIDATOR_EXPORTS`] (all other exports stay on their
///   current code),
/// * the extended schemas of both blueprints of the consensus manager package (the schemas
///   currently referenced by the blueprint definitions are kept),
/// * the updated blueprint definitions (new `Jailing` state field of the consensus manager, new
///   `jail` method of the validator, new events) and the validator's auth config (`jail` is only
///   callable by the consensus manager),
/// * the initial (empty) `Jailing` state field of the consensus manager.
pub fn generate_validator_jailing_state_updates<S: SubstateDatabase + ?Sized>(
    db: &S,
) -> StateUpdates {
    let reader = SystemDatabaseReader::new(db);
    let package_node_id = CONSENSUS_MANAGER_PACKAGE.into_node_id();

    let mut new_definition =
        ConsensusManagerNativePackage::definition(ConsensusManagerV1MinorVersion::One);
    let consensus_manager_init = new_definition
        .blueprints
        .swap_remove(CONSENSUS_MANAGER_BLUEPRINT)
        .unwrap();
    let validator_init = new_definition
        .blueprints
        .swap_remove(VALIDATOR_BLUEPRINT)
        .unwrap();

    // The new native code
    let (code_hash, code_substate, vm_type_substate) = {
        let original_code = (NativeCodeId::ConsensusManagerCode3 as u64)
            .to_be_bytes()
            .to_vec();
        let code_hash = CodeHash::from_hash(hash(&original_code));
        let code_substate = PackageCodeOriginalCodeV1 {
            code: original_code,
        }
        .into_versioned()
        .into_locked_substate();
        let vm_type_substate = PackageCodeVmTypeV1 {
            vm_type: VmType::Native,
        }
        .into_versioned()
        .into_locked_substate();
        (code_hash, code_substate, vm_type_substate)
    };

    let read_definition = |blueprint: &str| {
        reader
            .read_object_collection_entry::<_, VersionedPackageBlueprintVersionDefinition>(
                &package_node_id,
                ObjectModuleId::Main,
                ObjectCollectionKey::KeyValue(
                    PackageCollection::BlueprintVersionDefinitionKeyValue.collection_index(),
                    &BlueprintVersionKey::new_default(blueprint),
                ),
            )
            .unwrap()
            .unwrap()
            .fully_update_and_into_latest_version()
    };

    // Consensus manager: new state field, `create` and `next_round` on the new code, new event
    let consensus_manager_schema_hash = consensus_manager_init.schema.schema.generate_schema_hash();
    let consensus_manager_definition_substate = {
        let mut definition = read_definition(CONSENSUS_MANAGER_BLUEPRINT);
        definition.interface.state = IndexedStateSchema::from_schema(
            consensus_manager_schema_hash,
            consensus_manager_init.schema.state,
            Default::default(),
        );
        for export in ConsensusManagerJailingNativeCode::CONSENSUS_MANAGER_EXPORTS {
            definition
                .function_exports
                .get_mut(export)
                .unwrap()
                .code_hash = code_hash;
        }
        let event_type = consensus_manager_init
            .schema
            .events
            .event_schema
            .get(ValidatorJailingLimitReachedEvent::EVENT_NAME)
            .unwrap()
            .assert_static();
        definition.interface.events.insert(
            ValidatorJailingLimitReachedEvent::EVENT_NAME.to_string(),
            BlueprintPayloadDef::Static(ScopedTypeId(consensus_manager_schema_hash, event_type)),
        );
        definition.into_locked_substate()
    };

    // Validator: new `jail` method, `register` on the new code, new event, auth for `jail`
    let validator_schema_hash = validator_init.schema.schema.generate_schema_hash();
    let validator_definition_substate = {
        let mut definition = read_definition(VALIDATOR_BLUEPRINT);
        let jail_function = validator_init
            .schema
            .functions
            .functions
            .get(VALIDATOR_JAIL_IDENT)
            .unwrap();
        definition.interface.functions.insert(
            VALIDATOR_JAIL_IDENT.to_string(),
            FunctionSchema {
                receiver: jail_function.receiver.clone(),
                input: BlueprintPayloadDef::Static(ScopedTypeId(
                    validator_schema_hash,
                    jail_function.input.assert_static(),
                )),
                output: BlueprintPayloadDef::Static(ScopedTypeId(
                    validator_schema_hash,
                    jail_function.output.assert_static(),
                )),
            },
        );
        for export in ConsensusManagerJailingNativeCode::VALIDATOR_EXPORTS {
            // Existing exports (`register`) keep their position, `jail` is appended.
            definition.function_exports.insert(
                export.to_string(),
                PackageExport {
                    code_hash,
                    export_name: export.to_string(),
                },
            );
        }
        let event_type = validator_init
            .schema
            .events
            .event_schema
            .get(ValidatorJailedEvent::EVENT_NAME)
            .unwrap()
            .assert_static();
        definition.interface.events.insert(
            ValidatorJailedEvent::EVENT_NAME.to_string(),
            BlueprintPayloadDef::Static(ScopedTypeId(validator_schema_hash, event_type)),
        );
        definition.into_locked_substate()
    };
    let validator_auth_config_substate = {
        let mut auth_config = reader
            .read_object_collection_entry::<_, VersionedPackageBlueprintVersionAuthConfig>(
                &package_node_id,
                ObjectModuleId::Main,
                ObjectCollectionKey::KeyValue(
                    PackageCollection::BlueprintVersionAuthConfigKeyValue.collection_index(),
                    &BlueprintVersionKey::new_default(VALIDATOR_BLUEPRINT),
                ),
            )
            .unwrap()
            .unwrap()
            .fully_update_and_into_latest_version();
        let MethodAuthTemplate::StaticRoleDefinition(ref mut static_roles) =
            auth_config.method_auth
        else {
            panic!("The validator blueprint is expected to have static method auth");
        };
        static_roles.methods.insert(
            MethodKey::new(VALIDATOR_JAIL_IDENT),
            MethodAccessibility::OuterObjectOnly,
        );
        auth_config.into_locked_substate()
    };

    let definition_partition =
        PackagePartitionOffset::BlueprintVersionDefinitionKeyValue.as_main_partition();
    let auth_config_partition =
        PackagePartitionOffset::BlueprintVersionAuthConfigKeyValue.as_main_partition();
    let code_vm_type_partition = PackagePartitionOffset::CodeVmTypeKeyValue.as_main_partition();
    let original_code_partition =
        PackagePartitionOffset::CodeOriginalCodeKeyValue.as_main_partition();
    let schema_partition = SCHEMAS_PARTITION.at_offset(PartitionOffset(0)).unwrap();

    StateUpdates::empty()
        .set_node_updates(
            package_node_id,
            NodeStateUpdates::empty()
                .set_substate(
                    definition_partition,
                    SubstateKey::map(&BlueprintVersionKey::new_default(
                        CONSENSUS_MANAGER_BLUEPRINT,
                    )),
                    consensus_manager_definition_substate,
                )
                .set_substate(
                    definition_partition,
                    SubstateKey::map(&BlueprintVersionKey::new_default(VALIDATOR_BLUEPRINT)),
                    validator_definition_substate,
                )
                .set_substate(
                    auth_config_partition,
                    SubstateKey::map(&BlueprintVersionKey::new_default(VALIDATOR_BLUEPRINT)),
                    validator_auth_config_substate,
                )
                .set_substate(
                    code_vm_type_partition,
                    SubstateKey::map(&code_hash),
                    vm_type_substate,
                )
                .set_substate(
                    original_code_partition,
                    SubstateKey::map(&code_hash),
                    code_substate,
                )
                .set_substate(
                    schema_partition,
                    SubstateKey::map(&consensus_manager_schema_hash),
                    consensus_manager_init.schema.schema.into_locked_substate(),
                )
                .set_substate(
                    schema_partition,
                    SubstateKey::map(&validator_schema_hash),
                    validator_init.schema.schema.into_locked_substate(),
                ),
        )
        .set_substate(
            CONSENSUS_MANAGER,
            MAIN_BASE_PARTITION,
            ConsensusManagerField::Jailing,
            ConsensusManagerJailingFieldPayload::from_content_source(
                ValidatorJailingSubstate::default(),
            )
            .into_unlocked_substate(),
        )
}
