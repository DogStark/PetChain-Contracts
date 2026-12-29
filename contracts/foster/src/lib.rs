#![no_std]

use soroban_sdk::{
    contract, contracterror, contractimpl, contracttype, symbol_short, Address, Env, String, Symbol,
};

/// Storage keys for the foster placement module.
///
/// Layout is versioned via `DataKey::Version` so future migrations can detect
/// the on-disk schema without breaking existing placements.
#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Version,
    Owner,
    AuthorizedShelter,
    Placement(u64),
    NextPlacementId,
    ActivePlacementForPet(u64),
}

/// Current storage schema version.
const STORAGE_VERSION: u32 = 2;
const LEGACY_PET_ID: u64 = u64::MAX;

/// Maximum number of renewals allowed per placement.
const MAX_RENEWALS: u32 = 3;

/// Maximum total placement duration (initial term + all renewals), in seconds.
/// 365 days.
const MAX_TOTAL_DURATION: u64 = 31_536_000;

#[contracttype]
#[derive(Clone, PartialEq)]
pub enum PlacementStatus {
    Active,
    Ended,
}

#[contracttype]
#[derive(Clone)]
pub struct Placement {
    pub id: u64,
    pub pet_id: u64,
    pub foster_owner: Address,
    pub start_time: u64,
    pub end_time: u64,
    pub renewals: u32,
    pub status: PlacementStatus,
}

#[contracttype]
#[derive(Clone)]
struct LegacyPlacement {
    id: u64,
    foster_owner: Address,
    start_time: u64,
    end_time: u64,
    renewals: u32,
    status: PlacementStatus,
}

fn migrate_placements(env: &Env) {
    let version: Option<u32> = env.storage().instance().get(&DataKey::Version);
    if version != Some(1) {
        return;
    }

    let next_id: u64 = env
        .storage()
        .instance()
        .get(&DataKey::NextPlacementId)
        .unwrap_or(1);
    for id in 1..next_id {
        if let Some(legacy) = env
            .storage()
            .persistent()
            .get::<_, LegacyPlacement>(&DataKey::Placement(id))
        {
            let placement = Placement {
                id: legacy.id,
                pet_id: LEGACY_PET_ID,
                foster_owner: legacy.foster_owner,
                start_time: legacy.start_time,
                end_time: legacy.end_time,
                renewals: legacy.renewals,
                status: legacy.status,
            };
            env.storage()
                .persistent()
                .set(&DataKey::Placement(id), &placement);
        }
    }

    env.storage()
        .instance()
        .set(&DataKey::Version, &STORAGE_VERSION);
}

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum FosterError {
    AlreadyInitialized = 1,
    NotInitialized = 2,
    Unauthorized = 3,
    PlacementNotFound = 4,
    PlacementNotActive = 5,
    InvalidDuration = 6,
    MaxRenewalsExceeded = 7,
    MaxTotalDurationExceeded = 8,
    ReasonTooLong = 9,
    PetAlreadyInPlacement = 10,
}

#[contract]
pub struct FosterContract;

#[contractimpl]
impl FosterContract {
    /// One-time initialization. Sets the owner and the authorized shelter that
    /// may co-approve renewals.
    pub fn initialize(env: Env, owner: Address, shelter: Address) -> Result<(), FosterError> {
        if env.storage().instance().has(&DataKey::Version) {
            return Err(FosterError::AlreadyInitialized);
        }
        owner.require_auth();
        env.storage()
            .instance()
            .set(&DataKey::Version, &STORAGE_VERSION);
        env.storage().instance().set(&DataKey::Owner, &owner);
        env.storage()
            .instance()
            .set(&DataKey::AuthorizedShelter, &shelter);
        env.storage()
            .instance()
            .set(&DataKey::NextPlacementId, &1u64);
        Ok(())
    }

    /// Opens a new foster placement for `foster_owner` starting now and lasting
    /// `duration` seconds. Both the contract owner and foster owner must authorize.
    pub fn open_placement(
        env: Env,
        pet_id: u64,
        foster_owner: Address,
        duration: u64,
    ) -> Result<u64, FosterError> {
        let owner: Address = env
            .storage()
            .instance()
            .get(&DataKey::Owner)
            .ok_or(FosterError::NotInitialized)?;
        owner.require_auth();
        foster_owner.require_auth();

        if duration == 0 || duration > MAX_TOTAL_DURATION {
            return Err(FosterError::InvalidDuration);
        }

        migrate_placements(&env);

        let id: u64 = env
            .storage()
            .instance()
            .get(&DataKey::NextPlacementId)
            .unwrap_or(1);
        let now = env.ledger().timestamp();
        if let Some(active_id) = env
            .storage()
            .persistent()
            .get::<_, u64>(&DataKey::ActivePlacementForPet(pet_id))
        {
            if let Some(active) = env
                .storage()
                .persistent()
                .get::<_, Placement>(&DataKey::Placement(active_id))
            {
                if active.status == PlacementStatus::Active && active.end_time > now {
                    return Err(FosterError::PetAlreadyInPlacement);
                }
            }
        }

        let placement = Placement {
            id,
            pet_id,
            foster_owner: foster_owner.clone(),
            start_time: now,
            end_time: now + duration,
            renewals: 0,
            status: PlacementStatus::Active,
        };

        env.storage()
            .persistent()
            .set(&DataKey::Placement(id), &placement);
        env.storage()
            .persistent()
            .set(&DataKey::ActivePlacementForPet(pet_id), &id);
        env.storage()
            .instance()
            .set(&DataKey::NextPlacementId, &(id + 1));

        env.events().publish(
            (symbol_short!("placement"), symbol_short!("opened")),
            (id, foster_owner, now, now + duration),
        );

        Ok(id)
    }

    /// Extends an active placement by `extra_duration` seconds.
    ///
    /// Requires authorization from both the placement's foster owner and the
    /// authorized shelter. Enforces `MAX_RENEWALS` and `MAX_TOTAL_DURATION`.
    /// On any failure the placement is left untouched.
    pub fn renew_placement(
        env: Env,
        placement_id: u64,
        extra_duration: u64,
        reason: String,
    ) -> Result<u64, FosterError> {
        migrate_placements(&env);

        let shelter: Address = env
            .storage()
            .instance()
            .get(&DataKey::AuthorizedShelter)
            .ok_or(FosterError::NotInitialized)?;

        let mut placement: Placement = env
            .storage()
            .persistent()
            .get(&DataKey::Placement(placement_id))
            .ok_or(FosterError::PlacementNotFound)?;

        if placement.status != PlacementStatus::Active {
            return Err(FosterError::PlacementNotActive);
        }
        if env.ledger().timestamp() > placement.end_time {
            return Err(FosterError::PlacementNotActive);
        }

        // Both the foster owner and the authorized shelter must approve.
        placement.foster_owner.require_auth();
        shelter.require_auth();

        if extra_duration == 0 {
            return Err(FosterError::InvalidDuration);
        }

        if placement.renewals >= MAX_RENEWALS {
            return Err(FosterError::MaxRenewalsExceeded);
        }

        let new_end = placement
            .end_time
            .checked_add(extra_duration)
            .ok_or(FosterError::InvalidDuration)?;

        let total = new_end
            .checked_sub(placement.start_time)
            .ok_or(FosterError::InvalidDuration)?;

        if total > MAX_TOTAL_DURATION {
            return Err(FosterError::MaxTotalDurationExceeded);
        }

        placement.end_time = new_end;
        placement.renewals += 1;

        env.storage()
            .persistent()
            .set(&DataKey::Placement(placement_id), &placement);

        env.events().publish(
            (symbol_short!("placement"), symbol_short!("renewed")),
            (placement_id, new_end, placement.renewals, reason),
        );

        Ok(new_end)
    }

    /// Ends an active placement. Only the contract owner may end placements.
    pub fn end_placement(env: Env, placement_id: u64) -> Result<(), FosterError> {
        migrate_placements(&env);

        let owner: Address = env
            .storage()
            .instance()
            .get(&DataKey::Owner)
            .ok_or(FosterError::NotInitialized)?;
        owner.require_auth();

        let mut placement: Placement = env
            .storage()
            .persistent()
            .get(&DataKey::Placement(placement_id))
            .ok_or(FosterError::PlacementNotFound)?;

        if placement.status != PlacementStatus::Active {
            return Err(FosterError::PlacementNotActive);
        }

        placement.status = PlacementStatus::Ended;
        env.storage()
            .persistent()
            .set(&DataKey::Placement(placement_id), &placement);
        if placement.pet_id != LEGACY_PET_ID
            && env
                .storage()
                .persistent()
                .get::<_, u64>(&DataKey::ActivePlacementForPet(placement.pet_id))
                == Some(placement_id)
        {
            env.storage()
                .persistent()
                .remove(&DataKey::ActivePlacementForPet(placement.pet_id));
        }

        env.events().publish(
            (symbol_short!("placement"), symbol_short!("ended")),
            placement_id,
        );

        Ok(())
    }

    /// Read-only accessor for a placement.
    pub fn get_placement(env: Env, placement_id: u64) -> Result<Placement, FosterError> {
        migrate_placements(&env);
        env.storage()
            .persistent()
            .get(&DataKey::Placement(placement_id))
            .ok_or(FosterError::PlacementNotFound)
    }

    /// Returns the active placement ID for a pet, if it has one.
    pub fn get_active_placement_for_pet(env: Env, pet_id: u64) -> Option<u64> {
        migrate_placements(&env);
        let placement_id: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::ActivePlacementForPet(pet_id))?;
        let placement: Placement = env
            .storage()
            .persistent()
            .get(&DataKey::Placement(placement_id))?;
        if placement.status == PlacementStatus::Active
            && placement.end_time > env.ledger().timestamp()
        {
            Some(placement_id)
        } else {
            None
        }
    }

    /// Exposes the configured limits so clients can pre-validate renewals.
    pub fn limits(_env: Env) -> (u32, u64) {
        (MAX_RENEWALS, MAX_TOTAL_DURATION)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use soroban_sdk::{
        testutils::{Address as _, MockAuth, MockAuthInvoke},
        Env, IntoVal,
    };

    fn setup(env: &Env) -> (FosterContractClient<'_>, Address, Address) {
        env.mock_all_auths();
        let contract_id = env.register_contract(None, FosterContract);
        let client = FosterContractClient::new(env, &contract_id);
        let owner = Address::generate(env);
        let shelter = Address::generate(env);
        client.initialize(&owner, &shelter);
        (client, owner, shelter)
    }

    #[test]
    fn renew_success() {
        let env = Env::default();
        let (client, _owner, _shelter) = setup(&env);
        let foster = Address::generate(&env);
        let id = client.open_placement(&1, &foster, &1_000);
        let new_end = client.renew_placement(&id, &500, &String::from_str(&env, "ok"));
        assert_eq!(new_end, 1_500);
        let p = client.get_placement(&id);
        assert_eq!(p.renewals, 1);
        assert_eq!(p.end_time, 1_500);
    }

    #[test]
    fn renew_unauthorized_fails() {
        let env = Env::default();
        let (client, _owner, _shelter) = setup(&env);
        let foster = Address::generate(&env);
        let id = client.open_placement(&2, &foster, &1_000);
        // Drop all auth mocks: the foster owner / shelter auth will fail.
        env.set_auths(&[]);
        let res = client.try_renew_placement(&id, &500, &String::from_str(&env, "no"));
        assert!(res.is_err());
        // State unchanged.
        let p = client.get_placement(&id);
        assert_eq!(p.renewals, 0);
        assert_eq!(p.end_time, 1_000);
    }

    #[test]
    fn renew_max_count_boundary() {
        let env = Env::default();
        let (client, _owner, _shelter) = setup(&env);
        let foster = Address::generate(&env);
        let id = client.open_placement(&3, &foster, &1_000);
        for _ in 0..MAX_RENEWALS {
            client.renew_placement(&id, &100, &String::from_str(&env, "ok"));
        }
        let res = client.try_renew_placement(&id, &100, &String::from_str(&env, "ok"));
        assert_eq!(res, Err(Ok(FosterError::MaxRenewalsExceeded)));
        let p = client.get_placement(&id);
        assert_eq!(p.renewals, MAX_RENEWALS);
    }

    #[test]
    fn renew_max_total_duration_boundary() {
        let env = Env::default();
        let (client, _owner, _shelter) = setup(&env);
        let foster = Address::generate(&env);
        let id = client.open_placement(&foster, &MAX_TOTAL_DURATION);
        let res = client.try_renew_placement(&id, &1, &String::from_str(&env, "ok"));
        assert_eq!(res, Err(Ok(FosterError::MaxTotalDurationExceeded)));
        let p = client.get_placement(&id);
        assert_eq!(p.renewals, 0);
    }

    #[test]
    fn renew_zero_duration_rejected() {
        let env = Env::default();
        let (client, _owner, _shelter) = setup(&env);
        let foster = Address::generate(&env);
        let id = client.open_placement(&6, &foster, &1_000);
        let res = client.try_renew_placement(&id, &0, &String::from_str(&env, "ok"));
        assert_eq!(res, Err(Ok(FosterError::InvalidDuration)));
    }

    #[test]
    fn renew_ended_placement_rejected() {
        let env = Env::default();
        let (client, _owner, _shelter) = setup(&env);
        let foster = Address::generate(&env);
        let id = client.open_placement(&6, &foster, &1_000);
        client.end_placement(&id);
        let res = client.try_renew_placement(&id, &100, &String::from_str(&env, "ok"));
        assert_eq!(res, Err(Ok(FosterError::PlacementNotActive)));
    }

    #[test]
    fn renew_missing_placement_rejected() {
        let env = Env::default();
        let (client, _owner, _shelter) = setup(&env);
        let res = client.try_renew_placement(&999, &100, &String::from_str(&env, "ok"));
        assert_eq!(res, Err(Ok(FosterError::PlacementNotFound)));
    }

    #[test]
    fn renew_lapsed_placement_rejected() {
        let env = Env::default();
        let (client, _owner, _shelter) = setup(&env);
        let foster = Address::generate(&env);
        let id = client.open_placement(&7, &foster, &1_000);
        env.ledger().set_timestamp(1_001);

        let res = client.try_renew_placement(&id, &100, &symbol_short!("ok"));
        assert_eq!(res, Err(Ok(FosterError::PlacementNotActive)));
        let placement = client.get_placement(&id);
        assert_eq!(placement.end_time, 1_000);
        assert_eq!(placement.renewals, 0);
        assert_eq!(client.get_active_placement_for_pet(&7), None);
    }

    #[test]
    fn pet_cannot_have_overlapping_active_placements() {
        let env = Env::default();
        let (client, _owner, _shelter) = setup(&env);
        let first_foster = Address::generate(&env);
        let second_foster = Address::generate(&env);
        let first_id = client.open_placement(&42, &first_foster, &1_000);

        assert_eq!(client.get_active_placement_for_pet(&42), Some(first_id));
        let res = client.try_open_placement(&42, &second_foster, &500);
        assert_eq!(res, Err(Ok(FosterError::PetAlreadyInPlacement)));

        client.end_placement(&first_id);
        assert_eq!(client.get_active_placement_for_pet(&42), None);
        let second_id = client.open_placement(&42, &second_foster, &500);
        assert_eq!(client.get_active_placement_for_pet(&42), Some(second_id));
    }

    #[test]
    fn open_placement_requires_foster_owner_authorization() {
        let env = Env::default();
        env.mock_all_auths();

        let contract_id = env.register_contract(None, FosterContract);
        let client = FosterContractClient::new(&env, &contract_id);
        let owner = Address::generate(&env);
        let shelter = Address::generate(&env);
        let foster = Address::generate(&env);
        let legacy = LegacyPlacement {
            id: 1,
            foster_owner: foster,
            start_time: 0,
            end_time: 1_000,
            renewals: 0,
            status: PlacementStatus:
        let contract_id = env.register_contract(None, FosterContract);
        let client = FosterContractClient::new(&env, &contract_id);
        let owner = Address::generate(&env);
        let shelter = Address::generate(&env);
        let foster = Address::generate(&env);
        let legacy = LegacyPlacement {
            id: 1,
            foster_owner: foster,
            start_time: 0,
            end_time: 1_000,
            renewals: 0,
            status: PlacementStatus::Active,
        };
        env.as_contract(&contract_id, || {
            env.storage().instance().set(&DataKey::Version, &1u32);
            env.storage().instance().set(&DataKey::Owner, &owner);
            env.storage()
                .instance()
                .set(&DataKey::AuthorizedShelter, &shelter);
            env.storage()
                .instance()
                .set(&DataKey::NextPlacementId, &2u64);
            env.storage()
                .persistent()
                .set(&DataKey::Placement(1), &legacy);
        });

        let migrated = client.get_placement(&1);
        assert_eq!(migrated.pet_id, LEGACY_PET_ID);
        assert_eq!(migrated.end_time, 1_000);
        assert_eq!(client.get_active_placement_for_pet(&LEGACY_PET_ID), None);
    }

    #[test]
    fn open_placement_requires_foster_owner_authorization() {
        let env = Env::default();
        env.mock_all_auths();
        let contract_id = env.register_contract(None, FosterContract);
        let client = FosterContractClient::new(&env, &contract_id);
        let owner = Address::generate(&env);
        let shelter = Address::generate(&env);
        let foster_owner = Address::generate(&env);
        client.initialize(&owner, &shelter);

        let invoke = MockAuthInvoke {
            contract: &contract_id,
            fn_name: "open_placement",
            args: (foster_owner.clone(), 1_000u64).into_val(&env),
            sub_invokes: &[],
        };
        let owner_auth = MockAuth {
            address: &owner,
            invoke: &invoke,
        };
        env.mock_auths(&[owner_auth]);

        assert!(client
            .try_open_placement(&foster_owner, &1_000)
            .is_err());
    }

    #[test]
    fn renewal_reason_string_enforces_the_documented_byte_limit() {
        let env = Env::default();
        let (client, _owner, _shelter) = setup(&env);
        let foster_owner = Address::generate(&env);
        let id = client.open_placement(&foster_owner, &1_000);
        let max_length_reason =
            String::from_str(&env, &"x".repeat(MAX_REASON_LEN as usize));
        client.renew_placement(&id, &100, &max_length_reason);

        let over_limit_reason =
            String::from_str(&env, &"x".repeat((MAX_REASON_LEN + 1) as usize));
        let before = client.get_placement(&id);
        assert_eq!(
            client.try_renew_placement(&id, &100, &over_limit_reason),
            Err(Ok(FosterError::ReasonTooLong))
        );
        assert_eq!(client.get_placement(&id).end_time, before.end_time);
        assert_eq!(client.get_placement(&id).renewals, before.renewals);
    }
}
