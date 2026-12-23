#![no_std]

use soroban_sdk::{contract, contractevent, contractimpl, symbol_short, Address, Env, Symbol};

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransferEvent {
    pub from: Address,
    pub to: Address,
    pub amount: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StatusEvent {
    #[topic]
    pub kind: Symbol,
    pub active: bool,
}

#[contract]
pub struct EventCompileViabilityContract;

#[contractimpl]
impl EventCompileViabilityContract {
    pub fn emit_events(env: Env, from: Address, to: Address, amount: i128) {
        env.events()
            .publish((symbol_short!("transfer"), from.clone()), amount);
        TransferEvent { from, to, amount }.publish(&env);
    }

    pub fn emit_status(env: Env, active: bool) {
        StatusEvent {
            kind: symbol_short!("transfer"),
            active,
        }
        .publish(&env);
    }
}
