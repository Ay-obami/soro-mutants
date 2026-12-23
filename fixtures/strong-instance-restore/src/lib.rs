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
    use soroban_sdk::testutils::{Deployer as _, Ledger as _};

    #[test]
    fn instance_outlives_short_initial_lifetime() {
        let env = Env::default();
        env.ledger().set_min_persistent_entry_ttl(10);
        env.ledger().set_sequence_number(100);
        let id = env.register(Keeper, ());
        let client = KeeperClient::new(&env, &id);
        assert_eq!(client.bump(&3), 3);
        let ttl = env.deployer().get_contract_instance_ttl(&id);
        assert!(ttl >= 900, "instance TTL must be extended to the target, got {ttl}");
        env.ledger().set_sequence_number(100 + 500);
        assert_eq!(client.value(), 3, "instance state stays live inside the extended window");
    }

    // Records a host-test limitation, pinned to soroban-sdk 25.3.0: once the
    // live-until ledger passes, the test host still serves the instance and
    // reports the minimum TTL again, so archival is not observable by invoking
    // the contract. Lifecycle mutants are killed by the TTL assertion above.
    #[test]
    fn host_serves_instance_after_live_window() {
        let env = Env::default();
        env.ledger().set_min_persistent_entry_ttl(10);
        env.ledger().set_sequence_number(100);
        let id = env.register(Keeper, ());
        let client = KeeperClient::new(&env, &id);
        client.bump(&3);
        env.ledger().set_sequence_number(100 + 5000);
        assert_eq!(client.value(), 3);
        assert_eq!(env.deployer().get_contract_instance_ttl(&id), 9);
    }
}
