#![no_std]
use soroban_sdk::{contract, contractimpl, Env, Symbol};

#[contract]
pub struct Registry;

#[contractimpl]
impl Registry {
    pub fn save(env: Env, primary: Symbol, backup: Symbol, value: u32) {
        env.storage().persistent().set(&primary, &value);
        env.storage().persistent().set(&backup, &value);
        env.storage().persistent().extend_ttl(&primary, 100, 1000);
    }

    // Lookalike: no other parameter shares the key type, so no key swap.
    pub fn touch(env: Env, key: Symbol, slot: u32) {
        env.storage().persistent().set(&key, &slot);
        env.storage().persistent().extend_ttl(&key, 100, 1000);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::{symbol_short, testutils::{storage::Persistent as _, Ledger as _}};

    #[test]
    fn only_the_primary_key_is_extended() {
        let env = Env::default();
        env.ledger().set_min_persistent_entry_ttl(10);
        let id = env.register(Registry, ());
        let client = RegistryClient::new(&env, &id);
        let (primary, backup) = (symbol_short!("main"), symbol_short!("spare"));
        client.save(&primary, &backup, &5);
        env.as_contract(&id, || {
            assert!(env.storage().persistent().get_ttl(&primary) >= 900, "primary key lifetime must be extended");
            assert!(env.storage().persistent().get_ttl(&backup) < 100, "backup key keeps its short lifetime");
        });
    }
}
