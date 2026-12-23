#![no_std]
// `Events::publish` is deprecated in favour of `#[contractevent]`; EVENT-006
// targets the legacy form on purpose.
#![allow(deprecated)]
use soroban_sdk::{contract, contractimpl, symbol_short, Address, Env};

#[contract]
pub struct Notifier;

#[contractimpl]
impl Notifier {
    pub fn transfer(env: Env, from: Address, to: Address) {
        env.events().publish((symbol_short!("xfer"),), (from, to));
    }

    // Lookalike: heterogeneous data tuple, never reordered.
    pub fn note(env: Env, from: Address, amount: i128) {
        env.events().publish((symbol_short!("note"),), (from, amount));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use soroban_sdk::{testutils::{Address as _, Events as _}, vec, IntoVal};

    #[test]
    fn transfer_event_data_is_from_then_to() {
        let env = Env::default();
        let id = env.register(Notifier, ());
        let client = NotifierClient::new(&env, &id);
        let (from, to) = (Address::generate(&env), Address::generate(&env));
        client.transfer(&from, &to);
        assert_eq!(
            env.events().all(),
            vec![&env, (id.clone(), (symbol_short!("xfer"),).into_val(&env), (from, to).into_val(&env))]
        );
    }
}
