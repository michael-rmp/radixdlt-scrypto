# Consensus Manager

The consensus manager package contains two blueprints:
* `ConsensusManager` - a singleton which tracks epochs, rounds and time, manages the set of
  registered validators and selects the active validator set at each epoch change.
* `Validator` - an inner blueprint of the consensus manager, one object per validator, which holds
  the validator's stake, fee and registration state.

Topics:
* [Validator Jailing](validator_jailing.md) (proposed with the Flounder protocol update).
