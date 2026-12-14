# Agent Treasury Steward on Stellar

A Soroban vault that lets an autonomous agent spend from a treasury **only inside
an owner-set policy** — and forces every payment to carry a written reason that is
stored permanently on-chain as an auditable receipt.

Built for **Stellar Hacks: Full Orbit** (Stellar Development Foundation, via DoraHacks).

## The problem

Giving an AI agent a wallet key means giving it unlimited, unexplained spending
power. Spending limits alone are not enough either: when the agent pays someone,
nobody can later answer *why*. Treasury operators need both guardrails **and**
accountability.

## The solution

`steward-vault` is a single Soroban contract with two roles:

- **Owner** — funds the vault and sets the policy: daily spending cap,
  per-payment cap, recipient allowlist, and a freeze switch.
- **Agent** — can only call `pay(to, amount, reason)`. The contract rejects the
  payment unless **all** of these hold:
  - the vault is not frozen,
  - `to` is on the owner's allowlist,
  - `amount` is within the per-payment cap,
  - today's total (rolling 24-hour window) stays within the daily cap,
  - `reason` is non-empty.

Every successful payment writes a permanent **receipt** (recipient, amount,
reason, timestamp, agent) to contract storage and emits an event. Anyone can
read the policy, balance, and full receipt history — no permission needed.
The owner can freeze the vault instantly or withdraw funds at any time.

## Live on testnet

| Item | Value |
|---|---|
| Contract | [`CA4MAYJGDUYROZL6KCGVQM4CD4SCZNUT4JUYKH2SZ6RVLZ3327IAO36D`](https://stellar.expert/explorer/testnet/contract/CA4MAYJGDUYROZL6KCGVQM4CD4SCZNUT4JUYKH2SZ6RVLZ3327IAO36D) |
| Token | XLM native SAC `CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC` |
| Owner | `GDXKONTCMEFIQH7NPKSHXKK3FE2FPRE34RIFIIMK3O5MN3FNWDVRT7WU` |
| Agent | `GCQPSTIVUBJRATUUGAKP4247HBLGIGFJIBB7FGOWZB3KDMBX63SBHFNZ` |
| Demo recipient (allowlisted) | `GDJ5XRWQANHIY3RAVC6TJOH5GYDVDYRHF4VUO7Z27S4KCU56DFJINKAQ` |
| Policy | daily cap 100 XLM · per-payment cap 25 XLM |

Example transactions (stellar.expert, testnet):

- Deploy + constructor: [`4c7eb2c9…2f812e`](https://stellar.expert/explorer/testnet/tx/4c7eb2c9e3ea72f17ec14d04f770775e38f5f5bef933bba7846ee247db2f812e)
- Owner deposits 50 XLM: [`74f2b138…dd7ed`](https://stellar.expert/explorer/testnet/tx/74f2b138543362c4998edafbd74485e2a748c52dd44285e5aeb4b543f4ddd7ed)
- Agent pays 5 XLM with reason → receipt #0: [`af8f30ab…3d1e6`](https://stellar.expert/explorer/testnet/tx/af8f30ab6acd240ad66956906eef7f0c54f67a454f6752f5dbda538b6b43d1e6)

Guardrails were verified against the live contract: a 30 XLM payment (above the
per-payment cap) is rejected with `OverPerPaymentCap`, and a payment to a
non-allowlisted address is rejected with `NotAllowed`.

## Audit dashboard

[`dashboard/index.html`](dashboard/index.html) is a single static file (no build
step, no wallet connection) that reads the live contract via Soroban RPC
simulation and shows the vault balance, active policy, remaining daily budget,
freeze status, and every receipt with its recorded reason.

Open it in a browser, or serve it locally:

```sh
python3 -m http.server --directory dashboard 8000
# then visit http://localhost:8000
```

It talks to the public testnet RPC (`https://soroban-testnet.stellar.org`) by
default; append `?rpc=<url>` to point it at another Soroban RPC endpoint.

## Agent CLI

[`agent/steward_agent.py`](agent/steward_agent.py) is the agent's side of the
vault (Python 3 standard library only; it shells out to the Stellar CLI).
Before paying, the agent reads the live policy and decides locally — mirroring
every contract check — so it never submits a payment that would be rejected
on-chain, and its approval reasoning is what gets recorded as the receipt.

```sh
# read the live policy, balance and receipt count (no signing)
python3 agent/steward_agent.py status

# decide on a payment without touching the chain
python3 agent/steward_agent.py plan --to G... --amount 5 \
  --reason "Monthly market data feed renewal"
# APPROVED
#   - recipient is allowlisted
#   - 5 XLM is within the per-payment cap of 25 XLM
#   - daily budget after payment: 90 XLM remaining of 100 XLM
#   - reason recorded on-chain: 'Monthly market data feed renewal'

# dry-run simulation of pay() — the default; add --execute to submit
python3 agent/steward_agent.py pay --to G... --amount 5 \
  --reason "Monthly market data feed renewal"

# list on-chain receipts with their recorded reasons
python3 agent/steward_agent.py receipts
```

A payment that breaks the policy is rejected locally with the exact contract
rule it would hit (e.g. `OverPerPaymentCap`, `NotAllowed`, `Frozen`), and the
CLI refuses to submit it. Unit tests for the decision logic (10 tests, no
network): `python3 -m unittest discover -s agent`.

## Contract interface

```
__constructor(owner, agent, token, daily_cap, per_payment_cap)
deposit(from, amount)                  # anyone may top up the vault
pay(to, amount, reason) -> receipt_id  # agent only, policy-enforced
set_policy(daily_cap, per_payment_cap) # owner only
allow(to) / disallow(to)               # owner only
freeze() / unfreeze()                  # owner only
set_agent(new_agent)                   # owner only
withdraw(to, amount)                   # owner only — exit path for funds
policy() / balance() / is_allowed(to) / receipt(id) / receipts_page(from, limit)
```

Amounts are in stroops (1 XLM = 10,000,000 stroops) for the native token; the
contract works with any SEP-41 token passed to the constructor. Errors are a
typed enum: `Frozen`, `NotAllowed`, `OverPerPaymentCap`, `OverDailyCap`,
`EmptyReason`, `InvalidAmount`, `ReceiptNotFound`.

## Run it locally

Prerequisites: Rust 1.84+ with the `wasm32v1-none` target, and the
[Stellar CLI](https://developers.stellar.org/docs/tools/cli).

```sh
# unit tests (12 tests: caps, allowlist, freeze, 24h window reset, receipts…)
cargo test -p steward-vault

# build the contract WASM
stellar contract build --package steward-vault

# deploy your own instance to testnet
stellar keys generate steward-owner --network testnet --fund
stellar keys generate steward-agent --network testnet --fund
stellar contract deploy \
  --wasm target/wasm32v1-none/release/steward_vault.wasm \
  --source-account steward-owner \
  --network testnet \
  --alias steward-vault \
  -- \
  --owner <owner-address> \
  --agent <agent-address> \
  --token CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC \
  --daily_cap 1000000000 \
  --per_payment_cap 250000000
```

## Roadmap

- Multi-token policies and per-recipient caps.
- Mainnet deployment with a hardware-backed owner key.

## Disclosure

The concept is inspired by our earlier **Treasury Steward** built for the GNOME
Tavern hackathon on Gno.land ([github.com/p3juang/treasury-steward](https://github.com/p3juang/treasury-steward)).
All Stellar code in this repository — the Soroban contract, its tests, the
dashboard, and the agent CLI — was written fresh during the Stellar Hacks: Full Orbit submission
period starting 14 December 2026. No code was copied from the Gno.land project.

## License

[MIT](LICENSE)
