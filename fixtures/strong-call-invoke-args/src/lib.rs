#![no_std]
use soroban_sdk::{contract, contractimpl, vec, Address, Env, IntoVal, Symbol};

#[contract]
pub struct Recorder;

#[contractimpl]
impl Recorder {
    pub fn record(env: Env, actor: Address, amount: i128) -> i128 {
        env.storage().instance().set(&1u32, &actor);
        amount
    }
    pub fn actor(env: Env) -> Address {
        env.storage().instance().get(&1u32).unwrap()
    }
}

#[contract]
pub struct Router;

#[contractimpl]
impl Router {
    pub fn route(
        env: Env,
        dependency: Address,
        actor: Address,
        alternate: Address,
        amount: i128,
    ) -> i128 {
        let _ = alternate;
        env.invoke_contract::<i128>(
            &dependency,
            &Symbol::new(&env, "record"),
            vec![&env, actor.into_val(&env), amount.into_val(&env)],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::testutils::Address as _;

    #[test]
    fn callee_receives_expected_actor() {
        let env = Env::default();
        let dependency = env.register(Recorder, ());
        let router = env.register(Router, ());
        let actor = Address::generate(&env);
        let alternate = Address::generate(&env);
        let client = RouterClient::new(&env, &router);
        assert_eq!(client.route(&dependency, &actor, &alternate, &7), 7);
        let recorder = RecorderClient::new(&env, &dependency);
        assert_eq!(recorder.actor(), actor);
    }
}
