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
    use soroban_sdk::symbol_short;

    #[test]
    fn save_succeeds() {
        let env = Env::default();
        let client = RegistryClient::new(&env, &env.register(Registry, ()));
        client.save(&symbol_short!("main"), &symbol_short!("spare"), &5);
    }
}
