#![cfg(test)]

use super::*;
use soroban_sdk::testutils::{Address as _, Ledger as _};
use soroban_sdk::{token, Env};

const DAILY_CAP: i128 = 1_000;
const PER_PAYMENT_CAP: i128 = 400;
const START_TS: u64 = 1_700_000_000;

struct Fixture {
    env: Env,
    owner: Address,
    agent: Address,
    vendor: Address,
    stranger: Address,
    token_id: Address,
    vault_id: Address,
}

fn setup() -> Fixture {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().set_timestamp(START_TS);

    let owner = Address::generate(&env);
    let agent = Address::generate(&env);
    let vendor = Address::generate(&env);
    let stranger = Address::generate(&env);

    // A real Stellar Asset Contract as the vault's token.
    let sac = env.register_stellar_asset_contract_v2(owner.clone());
    token::StellarAssetClient::new(&env, &sac.address()).mint(&owner, &10_000);

    let vault_id = env.register(
        StewardVault,
        (
            owner.clone(),
            agent.clone(),
            sac.address(),
            DAILY_CAP,
            PER_PAYMENT_CAP,
        ),
    );
    let vault = StewardVaultClient::new(&env, &vault_id);

    vault.deposit(&owner, &5_000);
    vault.allow(&vendor);

    Fixture {
        env,
        owner,
        agent,
        vendor,
        stranger,
        token_id: sac.address(),
        vault_id,
    }
}

impl Fixture {
    fn vault(&self) -> StewardVaultClient<'_> {
        StewardVaultClient::new(&self.env, &self.vault_id)
    }
    fn token(&self) -> token::Client<'_> {
        token::Client::new(&self.env, &self.token_id)
    }
}

fn reason(env: &Env, s: &str) -> String {
    String::from_str(env, s)
}

#[test]
fn happy_path_pay_and_receipt() {
    let f = setup();
    let id = f.vault().pay(&f.vendor, &250, &reason(&f.env, "pay for data feed"));
    assert_eq!(id, 0);
    assert_eq!(f.token().balance(&f.vendor), 250);
    assert_eq!(f.vault().balance(), 5_000 - 250);

    let r = f.vault().receipt(&0);
    assert_eq!(r.to, f.vendor);
    assert_eq!(r.amount, 250);
    assert_eq!(r.reason, reason(&f.env, "pay for data feed"));
    assert_eq!(r.ts, START_TS);
    assert_eq!(r.agent, f.agent);

    let p = f.vault().policy();
    assert_eq!(p.spent_today, 250);
    assert_eq!(p.day_start, START_TS);
    assert_eq!(p.receipt_count, 1);
    assert!(!p.frozen);
}

#[test]
fn deposit_increases_balance() {
    let f = setup();
    assert_eq!(f.vault().balance(), 5_000);
    // Anyone may top up, not just the owner.
    f.token().transfer(&f.owner, &f.stranger, &700);
    f.vault().deposit(&f.stranger, &700);
    assert_eq!(f.vault().balance(), 5_700);
    assert_eq!(
        f.vault().try_deposit(&f.owner, &0),
        Err(Ok(Error::InvalidAmount))
    );
}

#[test]
fn per_payment_cap_enforced() {
    let f = setup();
    assert_eq!(
        f.vault()
            .try_pay(&f.vendor, &(PER_PAYMENT_CAP + 1), &reason(&f.env, "too big")),
        Err(Ok(Error::OverPerPaymentCap))
    );
    // Exactly at the cap is allowed.
    f.vault()
        .pay(&f.vendor, &PER_PAYMENT_CAP, &reason(&f.env, "at cap"));
    assert_eq!(f.token().balance(&f.vendor), PER_PAYMENT_CAP);
}

#[test]
fn daily_cap_enforced() {
    let f = setup();
    f.vault().pay(&f.vendor, &400, &reason(&f.env, "one"));
    f.vault().pay(&f.vendor, &400, &reason(&f.env, "two"));
    // 800 spent of 1000; 300 more would exceed the daily cap.
    assert_eq!(
        f.vault().try_pay(&f.vendor, &300, &reason(&f.env, "three")),
        Err(Ok(Error::OverDailyCap))
    );
    // The remaining 200 still fits.
    f.vault().pay(&f.vendor, &200, &reason(&f.env, "fits"));
    assert_eq!(f.vault().policy().spent_today, DAILY_CAP);
}

#[test]
fn window_resets_after_24h() {
    let f = setup();
    f.vault().pay(&f.vendor, &400, &reason(&f.env, "one"));
    f.vault().pay(&f.vendor, &400, &reason(&f.env, "two"));
    f.vault().pay(&f.vendor, &200, &reason(&f.env, "full"));
    assert_eq!(
        f.vault().try_pay(&f.vendor, &1, &reason(&f.env, "over")),
        Err(Ok(Error::OverDailyCap))
    );

    // One second before the window ends: still capped.
    f.env.ledger().set_timestamp(START_TS + DAY_SECONDS - 1);
    assert_eq!(
        f.vault().try_pay(&f.vendor, &1, &reason(&f.env, "over")),
        Err(Ok(Error::OverDailyCap))
    );

    // At 24h the window rolls: spending resets and re-anchors.
    f.env.ledger().set_timestamp(START_TS + DAY_SECONDS);
    f.vault().pay(&f.vendor, &400, &reason(&f.env, "new day"));
    let p = f.vault().policy();
    assert_eq!(p.spent_today, 400);
    assert_eq!(p.day_start, START_TS + DAY_SECONDS);
}

#[test]
fn allowlist_enforced_and_disallow() {
    let f = setup();
    assert!(f.vault().is_allowed(&f.vendor));
    assert!(!f.vault().is_allowed(&f.stranger));
    assert_eq!(
        f.vault()
            .try_pay(&f.stranger, &100, &reason(&f.env, "not allowed")),
        Err(Ok(Error::NotAllowed))
    );

    f.vault().disallow(&f.vendor);
    assert!(!f.vault().is_allowed(&f.vendor));
    assert_eq!(
        f.vault().try_pay(&f.vendor, &100, &reason(&f.env, "removed")),
        Err(Ok(Error::NotAllowed))
    );
}

#[test]
fn freeze_blocks_payments_until_unfrozen() {
    let f = setup();
    f.vault().freeze();
    assert!(f.vault().policy().frozen);
    assert_eq!(
        f.vault().try_pay(&f.vendor, &100, &reason(&f.env, "frozen")),
        Err(Ok(Error::Frozen))
    );
    f.vault().unfreeze();
    f.vault().pay(&f.vendor, &100, &reason(&f.env, "thawed"));
    assert_eq!(f.token().balance(&f.vendor), 100);
}

#[test]
fn empty_reason_rejected() {
    let f = setup();
    assert_eq!(
        f.vault().try_pay(&f.vendor, &100, &reason(&f.env, "")),
        Err(Ok(Error::EmptyReason))
    );
    assert_eq!(f.vault().policy().receipt_count, 0);
}

#[test]
fn withdraw_is_owner_exit_path() {
    let f = setup();
    // Even while frozen and above every cap, the owner can withdraw.
    f.vault().freeze();
    f.vault().withdraw(&f.owner, &5_000);
    assert_eq!(f.vault().balance(), 0);
    assert_eq!(f.token().balance(&f.owner), 10_000);
    assert_eq!(
        f.vault().try_withdraw(&f.owner, &0),
        Err(Ok(Error::InvalidAmount))
    );
}

#[test]
fn non_agent_cannot_pay() {
    let f = setup();
    // Remove the blanket auth mock: now nobody has authorized, so the
    // agent's require_auth in pay() must fail.
    f.env.mock_auths(&[]);
    assert!(f
        .vault()
        .try_pay(&f.vendor, &100, &reason(&f.env, "impostor"))
        .is_err());
}

#[test]
fn set_policy_and_set_agent() {
    let f = setup();
    f.vault().set_policy(&2_000, &900);
    let p = f.vault().policy();
    assert_eq!(p.daily_cap, 2_000);
    assert_eq!(p.per_payment_cap, 900);
    // The new per-payment cap takes effect immediately.
    f.vault().pay(&f.vendor, &900, &reason(&f.env, "bigger now"));

    let new_agent = Address::generate(&f.env);
    f.vault().set_agent(&new_agent);
    assert_eq!(f.vault().policy().agent, new_agent);
    f.vault().pay(&f.vendor, &100, &reason(&f.env, "new agent"));
    assert_eq!(f.vault().receipt(&1).agent, new_agent);
}

#[test]
fn receipts_pagination_and_missing() {
    let f = setup();
    for i in 0..3 {
        f.vault().pay(&f.vendor, &10, &reason(&f.env, "tick"));
        let _ = i;
    }
    let page = f.vault().receipts_page(&0, &2);
    assert_eq!(page.len(), 2);
    assert_eq!(page.get(0).unwrap().amount, 10);
    let rest = f.vault().receipts_page(&2, &50);
    assert_eq!(rest.len(), 1);
    let beyond = f.vault().receipts_page(&99, &10);
    assert_eq!(beyond.len(), 0);
    assert_eq!(f.vault().try_receipt(&99), Err(Ok(Error::ReceiptNotFound)));
}
