#![no_std]
use soroban_sdk::{contract, contractimpl, Address, Env};
#[contract] pub struct Oracle;
#[contractimpl] impl Oracle { pub fn ready(_env: Env) -> bool { true } }
#[contract] pub struct Verifier;
#[contractimpl] impl Verifier {
 pub fn verify(env: Env, dependency: Address, expected: bool) -> bool {
  let client = OracleClient::new(&env, &dependency);
  if client.ready() == expected { return true; }
  false
 }
}
#[cfg(test)] mod test { use super::*; #[test] fn accepts_true_return(){ let env=Env::default(); let dep=env.register(Oracle,()); let verifier=env.register(Verifier,()); let c=VerifierClient::new(&env,&verifier); assert!(c.verify(&dep,&true)); } #[test] fn rejects_false_expectation(){ let env=Env::default(); let dep=env.register(Oracle,()); let verifier=env.register(Verifier,()); let c=VerifierClient::new(&env,&verifier); assert!(!c.verify(&dep,&false)); } }
