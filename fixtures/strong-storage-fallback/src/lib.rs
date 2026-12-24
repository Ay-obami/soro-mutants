#![no_std]
use soroban_sdk::{contract, contractimpl, Env};

#[contract]
pub struct Ledger;

#[contractimpl]
impl Ledger {
    pub fn store(env: Env, user: u32, value: u32) {
        env.storage().persistent().set(&user, &value);
    }

    pub fn balance(env: Env, user: u32) -> u32 {
        env.storage().persistent().get::<u32, u32>(&user).unwrap_or(7)
    }

    // Lookalikes: a fallback closure and a non-storage `get` are not mutated.
    pub fn lazy_balance(env: Env, user: u32) -> u32 {
        env.storage().persistent().get::<u32, u32>(&user).unwrap_or_else(|| 7)
    }

    pub fn first(values: soroban_sdk::Vec<u32>) -> u32 {
        values.get(0).unwrap_or(3)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_key_uses_documented_default() {
        let env = Env::default();
        let client = LedgerClient::new(&env, &env.register(Ledger, ()));
        client.store(&1, &42);
        assert_eq!(client.balance(&1), 42);
        assert_eq!(client.balance(&9), 7, "missing keys must read the default balance");
    }
}
