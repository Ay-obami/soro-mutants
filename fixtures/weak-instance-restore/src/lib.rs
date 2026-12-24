#![no_std]
use soroban_sdk::{contract, contractimpl, symbol_short, Env};

#[contract]
pub struct Keeper;

#[contractimpl]
impl Keeper {
    pub fn bump(env: Env, value: u32) -> u32 {
        env.storage().instance().set(&symbol_short!("value"), &value);
        env.storage().instance().extend_ttl(100, 1000);
        value
    }

    pub fn value(env: Env) -> u32 {
        env.storage().instance().get(&symbol_short!("value")).unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bump_returns_value() {
        let env = Env::default();
        let client = KeeperClient::new(&env, &env.register(Keeper, ()));
        assert_eq!(client.bump(&3), 3);
    }
}
