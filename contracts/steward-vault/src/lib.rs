#![no_std]
//! Agent Treasury Steward — a Soroban vault for autonomous agents.
//!
//! The owner funds the vault and sets a spending policy (daily cap,
//! per-payment cap, recipient allowlist, freeze switch). The agent may
//! only pay inside that policy, and every payment must carry a written
//! reason that is stored permanently on-chain as a receipt, so anyone
//! can audit not just *what* the agent spent, but *why*.

use soroban_sdk::{
    contract, contracterror, contractevent, contractimpl, contracttype, token, Address, Env,
    String, Vec,
};

/// Length of the rolling spending window, in seconds (24 hours).
const DAY_SECONDS: u64 = 86_400;
/// Maximum receipts returned by a single `receipts_page` call.
const MAX_PAGE: u32 = 50;
/// TTL extension applied to storage entries on writes (ledgers).
const TTL_THRESHOLD: u32 = 100_000;
const TTL_EXTEND: u32 = 500_000;

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    /// The vault is frozen by the owner; the agent cannot pay.
    Frozen = 1,
    /// The recipient is not on the owner's allowlist.
    NotAllowed = 2,
    /// The amount exceeds the per-payment cap.
    OverPerPaymentCap = 3,
    /// The amount would exceed the daily cap for the current window.
    OverDailyCap = 4,
    /// A payment must carry a non-empty reason.
    EmptyReason = 5,
    /// Amounts must be positive.
    InvalidAmount = 6,
    /// No receipt exists with the requested id.
    ReceiptNotFound = 7,
}

/// One auditable record of an agent payment, stored on-chain forever.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Receipt {
    pub to: Address,
    pub amount: i128,
    pub reason: String,
    pub ts: u64,
    pub agent: Address,
}

/// Snapshot of the vault configuration and current spending window.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Policy {
    pub owner: Address,
    pub agent: Address,
    pub token: Address,
    pub daily_cap: i128,
    pub per_payment_cap: i128,
    pub spent_today: i128,
    pub day_start: u64,
    pub frozen: bool,
    pub receipt_count: u64,
}

#[contracttype]
#[derive(Clone)]
enum DataKey {
    Owner,
    Agent,
    Token,
    DailyCap,
    PerPaymentCap,
    SpentToday,
    DayStart,
    Frozen,
    ReceiptCount,
    Allowed(Address),
    Receipt(u64),
}

/// Emitted for every successful agent payment.
#[contractevent]
pub struct Payment {
    #[topic]
    pub to: Address,
    pub id: u64,
    pub amount: i128,
    pub reason: String,
}

/// Emitted when the vault is topped up.
#[contractevent]
pub struct Deposit {
    #[topic]
    pub from: Address,
    pub amount: i128,
}

/// Emitted when the owner freezes or unfreezes the vault.
#[contractevent]
pub struct FreezeChanged {
    pub frozen: bool,
}

#[contract]
pub struct StewardVault;

#[contractimpl]
impl StewardVault {
    /// Create the vault. `token` is any SEP-41 token contract (for
    /// example the Stellar Asset Contract wrapping native XLM).
    pub fn __constructor(
        env: Env,
        owner: Address,
        agent: Address,
        token: Address,
        daily_cap: i128,
        per_payment_cap: i128,
    ) {
        assert!(daily_cap >= 0 && per_payment_cap >= 0, "caps must be non-negative");
        let s = env.storage().instance();
        s.set(&DataKey::Owner, &owner);
        s.set(&DataKey::Agent, &agent);
        s.set(&DataKey::Token, &token);
        s.set(&DataKey::DailyCap, &daily_cap);
        s.set(&DataKey::PerPaymentCap, &per_payment_cap);
        s.set(&DataKey::SpentToday, &0i128);
        s.set(&DataKey::DayStart, &0u64);
        s.set(&DataKey::Frozen, &false);
        s.set(&DataKey::ReceiptCount, &0u64);
        s.extend_ttl(TTL_THRESHOLD, TTL_EXTEND);
    }

    /// Top up the vault. Anyone may deposit; `from` must authorize.
    pub fn deposit(env: Env, from: Address, amount: i128) -> Result<(), Error> {
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }
        from.require_auth();
        token::Client::new(&env, &Self::token(&env))
            .transfer(&from, &env.current_contract_address(), &amount);
        Deposit { from, amount }.publish(&env);
        Ok(())
    }

    /// Pay `amount` to an allowlisted recipient. Only the agent may call
    /// this, only inside the owner's policy, and only with a written
    /// `reason`. Returns the id of the on-chain receipt that was stored.
    pub fn pay(env: Env, to: Address, amount: i128, reason: String) -> Result<u64, Error> {
        let agent = Self::agent(&env);
        agent.require_auth();

        if Self::frozen(&env) {
            return Err(Error::Frozen);
        }
        if reason.is_empty() {
            return Err(Error::EmptyReason);
        }
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }
        if !Self::is_allowed(env.clone(), to.clone()) {
            return Err(Error::NotAllowed);
        }
        if amount > Self::per_payment_cap(&env) {
            return Err(Error::OverPerPaymentCap);
        }

        // Rolling 24h window anchored at the first payment of the window.
        let now = env.ledger().timestamp();
        let mut day_start = Self::day_start(&env);
        let mut spent = Self::spent_today(&env);
        if day_start == 0 || now >= day_start + DAY_SECONDS {
            day_start = now;
            spent = 0;
        }
        if spent + amount > Self::daily_cap(&env) {
            return Err(Error::OverDailyCap);
        }

        token::Client::new(&env, &Self::token(&env))
            .transfer(&env.current_contract_address(), &to, &amount);

        let s = env.storage().instance();
        s.set(&DataKey::DayStart, &day_start);
        s.set(&DataKey::SpentToday, &(spent + amount));
        let id = Self::receipt_count(&env);
        s.set(&DataKey::ReceiptCount, &(id + 1));
        s.extend_ttl(TTL_THRESHOLD, TTL_EXTEND);

        let receipt = Receipt {
            to: to.clone(),
            amount,
            reason: reason.clone(),
            ts: now,
            agent,
        };
        let p = env.storage().persistent();
        p.set(&DataKey::Receipt(id), &receipt);
        p.extend_ttl(&DataKey::Receipt(id), TTL_THRESHOLD, TTL_EXTEND);

        Payment {
            to,
            id,
            amount,
            reason,
        }
        .publish(&env);
        Ok(id)
    }

    /// Update the spending caps. Owner only. Does not reset the current
    /// window's spent amount.
    pub fn set_policy(env: Env, daily_cap: i128, per_payment_cap: i128) {
        Self::owner(&env).require_auth();
        assert!(daily_cap >= 0 && per_payment_cap >= 0, "caps must be non-negative");
        let s = env.storage().instance();
        s.set(&DataKey::DailyCap, &daily_cap);
        s.set(&DataKey::PerPaymentCap, &per_payment_cap);
        s.extend_ttl(TTL_THRESHOLD, TTL_EXTEND);
    }

    /// Allow the agent to pay `to`. Owner only.
    pub fn allow(env: Env, to: Address) {
        Self::owner(&env).require_auth();
        let p = env.storage().persistent();
        p.set(&DataKey::Allowed(to.clone()), &true);
        p.extend_ttl(&DataKey::Allowed(to), TTL_THRESHOLD, TTL_EXTEND);
    }

    /// Remove `to` from the allowlist. Owner only.
    pub fn disallow(env: Env, to: Address) {
        Self::owner(&env).require_auth();
        env.storage().persistent().remove(&DataKey::Allowed(to));
    }

    /// Freeze the vault: the agent cannot pay until unfrozen. Owner only.
    pub fn freeze(env: Env) {
        Self::set_frozen(&env, true);
    }

    /// Unfreeze the vault. Owner only.
    pub fn unfreeze(env: Env) {
        Self::set_frozen(&env, false);
    }

    /// Replace the agent address. Owner only.
    pub fn set_agent(env: Env, new_agent: Address) {
        Self::owner(&env).require_auth();
        let s = env.storage().instance();
        s.set(&DataKey::Agent, &new_agent);
        s.extend_ttl(TTL_THRESHOLD, TTL_EXTEND);
    }

    /// Withdraw funds from the vault. Owner only — the owner's exit path,
    /// unaffected by caps, allowlist, or freeze.
    pub fn withdraw(env: Env, to: Address, amount: i128) -> Result<(), Error> {
        Self::owner(&env).require_auth();
        if amount <= 0 {
            return Err(Error::InvalidAmount);
        }
        token::Client::new(&env, &Self::token(&env))
            .transfer(&env.current_contract_address(), &to, &amount);
        Ok(())
    }

    // ---- Views ----

    /// Current policy and spending-window state.
    pub fn policy(env: Env) -> Policy {
        Policy {
            owner: Self::owner(&env),
            agent: Self::agent(&env),
            token: Self::token(&env),
            daily_cap: Self::daily_cap(&env),
            per_payment_cap: Self::per_payment_cap(&env),
            spent_today: Self::spent_today(&env),
            day_start: Self::day_start(&env),
            frozen: Self::frozen(&env),
            receipt_count: Self::receipt_count(&env),
        }
    }

    /// Token balance currently held by the vault.
    pub fn balance(env: Env) -> i128 {
        token::Client::new(&env, &Self::token(&env)).balance(&env.current_contract_address())
    }

    /// Whether the agent is allowed to pay `to`.
    pub fn is_allowed(env: Env, to: Address) -> bool {
        env.storage()
            .persistent()
            .get(&DataKey::Allowed(to))
            .unwrap_or(false)
    }

    /// Fetch one receipt by id (ids start at 0).
    pub fn receipt(env: Env, id: u64) -> Result<Receipt, Error> {
        env.storage()
            .persistent()
            .get(&DataKey::Receipt(id))
            .ok_or(Error::ReceiptNotFound)
    }

    /// Fetch up to `limit` receipts starting at id `from`, oldest first.
    /// `limit` is clamped to 50.
    pub fn receipts_page(env: Env, from: u64, limit: u32) -> Vec<Receipt> {
        let count = Self::receipt_count(&env);
        let limit = core::cmp::min(limit, MAX_PAGE) as u64;
        let mut page = Vec::new(&env);
        let mut id = from;
        while id < count && id < from + limit {
            if let Some(r) = env
                .storage()
                .persistent()
                .get::<DataKey, Receipt>(&DataKey::Receipt(id))
            {
                page.push_back(r);
            }
            id += 1;
        }
        page
    }
}

// Internal storage accessors (not exported).
impl StewardVault {
    fn owner(env: &Env) -> Address {
        env.storage().instance().get(&DataKey::Owner).unwrap()
    }
    fn agent(env: &Env) -> Address {
        env.storage().instance().get(&DataKey::Agent).unwrap()
    }
    fn token(env: &Env) -> Address {
        env.storage().instance().get(&DataKey::Token).unwrap()
    }
    fn daily_cap(env: &Env) -> i128 {
        env.storage().instance().get(&DataKey::DailyCap).unwrap()
    }
    fn per_payment_cap(env: &Env) -> i128 {
        env.storage()
            .instance()
            .get(&DataKey::PerPaymentCap)
            .unwrap()
    }
    fn spent_today(env: &Env) -> i128 {
        env.storage().instance().get(&DataKey::SpentToday).unwrap()
    }
    fn day_start(env: &Env) -> u64 {
        env.storage().instance().get(&DataKey::DayStart).unwrap()
    }
    fn frozen(env: &Env) -> bool {
        env.storage().instance().get(&DataKey::Frozen).unwrap()
    }
    fn receipt_count(env: &Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::ReceiptCount)
            .unwrap()
    }
    fn set_frozen(env: &Env, frozen: bool) {
        Self::owner(env).require_auth();
        let s = env.storage().instance();
        s.set(&DataKey::Frozen, &frozen);
        s.extend_ttl(TTL_THRESHOLD, TTL_EXTEND);
        FreezeChanged { frozen }.publish(env);
    }
}

mod test;
