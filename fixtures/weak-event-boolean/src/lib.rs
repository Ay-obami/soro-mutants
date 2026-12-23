#![no_std]

use soroban_sdk::{contract, contractevent, contractimpl, Env};

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FlagNotice {
    pub active: bool,
}

#[contract]
pub struct EventContract;

#[contractimpl]
impl EventContract {
    pub fn set(env: Env, active: bool) -> bool {
        FlagNotice { active }.publish(&env);
        active
    }
}

#[cfg(test)]
mod test {
    extern crate std;

    use super::*;

    #[test]
    fn checks_only_the_return_value() {
        let env = Env::default();
        let id = env.register(EventContract, ());
        let client = EventContractClient::new(&env, &id);
        assert!(client.set(&true));
    }
}
