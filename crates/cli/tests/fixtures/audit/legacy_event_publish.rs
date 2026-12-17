use soroban_sdk::{contract, contractimpl, Env, Symbol};

#[contract]
pub struct Legacy;

#[contractimpl]
impl Legacy {
    pub fn legacy_notify(env: Env, value: u32) {
        env.events().publish((Symbol::new(&env, "legacy"),), value);
    }

    pub fn typed_notify(env: Env, value: u32) {
        Transfer::new(value).publish(&env);
    }
}

fn unrelated(bus: Bus) {
    bus.publish(1);
}
