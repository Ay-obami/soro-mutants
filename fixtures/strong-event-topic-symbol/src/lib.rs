#![no_std]

use soroban_sdk::{contract, contractevent, contractimpl, symbol_short, Env, Symbol};

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatusNotice {
    #[topic]
    pub kind: Symbol,
    pub amount: i128,
}

#[contract]
pub struct EventContract;

#[contractimpl]
impl EventContract {
    pub fn record(env: Env, amount: i128) -> i128 {
        StatusNotice {
            kind: symbol_short!("transfer"),
            amount,
        }
        .publish(&env);
        amount
    }
}

#[cfg(test)]
mod test {
    extern crate std;

    use super::*;
    use soroban_sdk::{testutils::Events as _, Event as _};

    #[test]
    fn asserts_the_exact_topic_symbol() {
        let env = Env::default();
        let id = env.register(EventContract, ());
        let client = EventContractClient::new(&env, &id);
        assert_eq!(client.record(&123), 123);
        assert_eq!(
            env.events().all(),
            [StatusNotice {
                kind: symbol_short!("transfer"),
                amount: 123,
            }
            .to_xdr(&env, &id)]
        );
    }
}
