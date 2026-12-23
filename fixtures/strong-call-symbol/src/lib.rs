#![no_std]
use soroban_sdk::{contract, contractclient, contractimpl, Address, Env, Symbol, Vec};

/// Declared callee interface: `ping` and `pong` have identical signatures,
/// so CALL-004 may substitute one declared symbol for the other.
#[contractclient(name = "CalleeClient")]
pub trait Callee {
    fn ping(env: Env) -> u32;
    fn pong(env: Env) -> u32;
}

#[contract]
pub struct CalleeContract;

#[contractimpl]
impl CalleeContract {
    pub fn ping(env: Env) -> u32 {
        let count = env.storage().instance().get::<_, u32>(&1u32).unwrap_or(0) + 1;
        env.storage().instance().set(&1u32, &count);
        7
    }
    pub fn pong(env: Env) -> u32 {
        let count = env.storage().instance().get::<_, u32>(&2u32).unwrap_or(0) + 1;
        env.storage().instance().set(&2u32, &count);
        9
    }
    pub fn ping_count(env: Env) -> u32 {
        env.storage().instance().get(&1u32).unwrap_or(0)
    }
}

#[contract]
pub struct RouterContract;

#[contractimpl]
impl RouterContract {
    pub fn route(env: Env, target: Address) -> u32 {
        env.invoke_contract::<u32>(&target, &Symbol::new(&env, "ping"), Vec::new(&env))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn route_calls_ping_exactly() {
        let env = Env::default();
        let callee = env.register(CalleeContract, ());
        let router = env.register(RouterContract, ());
        let client = RouterContractClient::new(&env, &router);
        assert_eq!(client.route(&callee), 7);
        let callee_client = CalleeContractClient::new(&env, &callee);
        assert_eq!(callee_client.ping_count(), 1);
    }
}
