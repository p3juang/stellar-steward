#!/usr/bin/env python3
"""Agent CLI for the steward-vault Soroban contract.

The agent is the only role that may call ``pay(to, amount, reason)`` on the
vault, and the contract only accepts payments inside the owner-set policy.
This CLI is the agent's side of that contract:

- ``status``   read the live policy, balance and receipt count (no signing)
- ``plan``     decide on a payment request *before* touching the chain:
               approve only if it fits the policy, and say why either way
- ``pay``      preflight the same checks locally, then simulate ``pay()``
               (dry-run, the default) or submit it with ``--execute``
- ``receipts`` list the on-chain receipts with their recorded reasons

It shells out to the Stellar CLI (a documented prerequisite of this repo),
so it needs no third-party Python packages. Amounts on the command line are
in XLM; the contract works in stroops (1 XLM = 10,000,000 stroops).

Examples (testnet, against the deployed demo vault):

    python3 agent/steward_agent.py status
    python3 agent/steward_agent.py plan --to G... --amount 5 \
        --reason "Monthly market data feed"
    python3 agent/steward_agent.py pay --to G... --amount 5 \
        --reason "Monthly market data feed"            # dry-run simulation
    python3 agent/steward_agent.py pay --to G... --amount 5 \
        --reason "Monthly market data feed" --execute  # real testnet payment
    python3 agent/steward_agent.py receipts
"""

from __future__ import annotations

import argparse
import json
import shutil
import subprocess
import sys
from dataclasses import dataclass
from decimal import Decimal, InvalidOperation

STROOPS_PER_XLM = 10_000_000
DAY_SECONDS = 86_400

# Deployed demo vault on Stellar testnet (see README for deploy transactions).
DEFAULT_CONTRACT = "CA4MAYJGDUYROZL6KCGVQM4CD4SCZNUT4JUYKH2SZ6RVLZ3327IAO36D"


def xlm_to_stroops(text: str) -> int:
    """Parse an XLM amount like ``5`` or ``0.25`` into exact stroops."""
    try:
        value = Decimal(text)
    except InvalidOperation:
        raise ValueError(f"not a valid XLM amount: {text!r}") from None
    stroops = value * STROOPS_PER_XLM
    if stroops != stroops.to_integral_value():
        raise ValueError(f"amount {text!r} XLM is smaller than one stroop")
    return int(stroops)


def stroops_to_xlm(stroops: int) -> str:
    whole, frac = divmod(abs(stroops), STROOPS_PER_XLM)
    sign = "-" if stroops < 0 else ""
    frac_text = f"{frac:07d}".rstrip("0")
    return f"{sign}{whole}.{frac_text}" if frac_text else f"{sign}{whole}"


@dataclass
class Policy:
    owner: str
    agent: str
    token: str
    daily_cap: int
    per_payment_cap: int
    spent_today: int
    day_start: int
    frozen: bool
    receipt_count: int

    @classmethod
    def from_json(cls, raw: dict) -> "Policy":
        return cls(
            owner=raw["owner"],
            agent=raw["agent"],
            token=raw["token"],
            daily_cap=int(raw["daily_cap"]),
            per_payment_cap=int(raw["per_payment_cap"]),
            spent_today=int(raw["spent_today"]),
            day_start=int(raw["day_start"]),
            frozen=bool(raw["frozen"]),
            receipt_count=int(raw["receipt_count"]),
        )

    def effective_spent(self, now: int) -> int:
        """Spent amount in the current rolling 24h window.

        Mirrors the contract: the window is anchored at the first payment
        and resets once 24 hours have passed since ``day_start``.
        """
        if self.day_start == 0 or now >= self.day_start + DAY_SECONDS:
            return 0
        return self.spent_today

    def remaining_today(self, now: int) -> int:
        return self.daily_cap - self.effective_spent(now)


@dataclass
class Decision:
    approved: bool
    reasons: list[str]


def decide(
    policy: Policy,
    *,
    to: str,
    amount_stroops: int,
    reason: str,
    is_allowed: bool,
    balance_stroops: int,
    now: int,
) -> Decision:
    """Mirror the contract's ``pay()`` checks and explain the outcome.

    Every rejection names the same rule the contract would enforce, so the
    agent never submits a payment that is doomed on-chain — and when it
    does pay, the approval reasoning can be reused as the receipt reason.
    """
    problems: list[str] = []
    if policy.frozen:
        problems.append("vault is frozen by the owner (contract: Frozen)")
    if not reason.strip():
        problems.append("a written reason is required (contract: EmptyReason)")
    if amount_stroops <= 0:
        problems.append("amount must be positive (contract: InvalidAmount)")
    if not is_allowed:
        problems.append(f"recipient {to} is not on the allowlist (contract: NotAllowed)")
    if amount_stroops > policy.per_payment_cap:
        problems.append(
            f"{stroops_to_xlm(amount_stroops)} XLM exceeds the per-payment cap "
            f"of {stroops_to_xlm(policy.per_payment_cap)} XLM "
            "(contract: OverPerPaymentCap)"
        )
    remaining = policy.remaining_today(now)
    if amount_stroops > remaining:
        problems.append(
            f"{stroops_to_xlm(amount_stroops)} XLM exceeds the remaining daily "
            f"budget of {stroops_to_xlm(remaining)} XLM "
            f"(cap {stroops_to_xlm(policy.daily_cap)} XLM, already spent "
            f"{stroops_to_xlm(policy.effective_spent(now))} XLM in this window) "
            "(contract: OverDailyCap)"
        )
    if amount_stroops > balance_stroops:
        problems.append(
            f"vault balance {stroops_to_xlm(balance_stroops)} XLM cannot cover "
            f"{stroops_to_xlm(amount_stroops)} XLM"
        )
    if problems:
        return Decision(approved=False, reasons=problems)
    return Decision(
        approved=True,
        reasons=[
            f"recipient is allowlisted",
            f"{stroops_to_xlm(amount_stroops)} XLM is within the per-payment cap "
            f"of {stroops_to_xlm(policy.per_payment_cap)} XLM",
            f"daily budget after payment: "
            f"{stroops_to_xlm(remaining - amount_stroops)} XLM remaining "
            f"of {stroops_to_xlm(policy.daily_cap)} XLM",
            f"reason recorded on-chain: {reason.strip()!r}",
        ],
    )


class Vault:
    """Thin wrapper over ``stellar contract invoke`` for one vault."""

    def __init__(self, contract: str, network: str, source: str, stellar_bin: str):
        self.contract = contract
        self.network = network
        self.source = source
        self.stellar_bin = stellar_bin

    def invoke(self, fn: str, *args: str, send: bool = False) -> object:
        cmd = [
            self.stellar_bin,
            "contract",
            "invoke",
            "--id",
            self.contract,
            "--source-account",
            self.source,
            "--network",
            self.network,
            "--send=yes" if send else "--send=no",
            "--",
            fn,
            *args,
        ]
        proc = subprocess.run(cmd, capture_output=True, text=True)
        if proc.returncode != 0:
            detail = (proc.stderr or proc.stdout).strip()
            raise RuntimeError(f"stellar contract invoke {fn} failed: {detail}")
        out = proc.stdout.strip()
        return json.loads(out) if out else None

    def policy(self) -> Policy:
        return Policy.from_json(self.invoke("policy"))

    def balance(self) -> int:
        return int(self.invoke("balance"))

    def is_allowed(self, to: str) -> bool:
        return bool(self.invoke("is_allowed", "--to", to))

    def receipts_page(self, start: int, limit: int) -> list[dict]:
        return self.invoke(
            "receipts_page", "--from", str(start), "--limit", str(limit)
        )

    def pay(self, to: str, amount_stroops: int, reason: str, *, execute: bool):
        return self.invoke(
            "pay",
            "--to",
            to,
            "--amount",
            str(amount_stroops),
            "--reason",
            reason,
            send=execute,
        )


def _now() -> int:
    import time

    return int(time.time())


def cmd_status(vault: Vault, _args: argparse.Namespace) -> int:
    policy = vault.policy()
    balance = vault.balance()
    now = _now()
    print(f"contract        {vault.contract}")
    print(f"owner           {policy.owner}")
    print(f"agent           {policy.agent}")
    print(f"token           {policy.token}")
    print(f"balance         {stroops_to_xlm(balance)} XLM")
    print(f"daily cap       {stroops_to_xlm(policy.daily_cap)} XLM")
    print(f"per-payment cap {stroops_to_xlm(policy.per_payment_cap)} XLM")
    print(
        f"spent (window)  {stroops_to_xlm(policy.effective_spent(now))} XLM"
        f"  ·  remaining today {stroops_to_xlm(policy.remaining_today(now))} XLM"
    )
    print(f"frozen          {policy.frozen}")
    print(f"receipts        {policy.receipt_count}")
    return 0


def _preflight(vault: Vault, args: argparse.Namespace) -> tuple[Decision, int]:
    amount = xlm_to_stroops(args.amount)
    policy = vault.policy()
    decision = decide(
        policy,
        to=args.to,
        amount_stroops=amount,
        reason=args.reason,
        is_allowed=vault.is_allowed(args.to),
        balance_stroops=vault.balance(),
        now=_now(),
    )
    return decision, amount


def _print_decision(decision: Decision) -> None:
    print("APPROVED" if decision.approved else "REJECTED")
    for line in decision.reasons:
        print(f"  - {line}")


def cmd_plan(vault: Vault, args: argparse.Namespace) -> int:
    decision, _amount = _preflight(vault, args)
    _print_decision(decision)
    return 0 if decision.approved else 1


def cmd_pay(vault: Vault, args: argparse.Namespace) -> int:
    decision, amount = _preflight(vault, args)
    _print_decision(decision)
    if not decision.approved:
        print("Not submitting: the contract would reject this payment.")
        return 1
    if args.execute:
        receipt_id = vault.pay(args.to, amount, args.reason.strip(), execute=True)
        print(f"Paid {args.amount} XLM to {args.to}; receipt #{receipt_id} on-chain.")
    else:
        receipt_id = vault.pay(args.to, amount, args.reason.strip(), execute=False)
        print(
            f"Dry-run simulation succeeded (would create receipt #{receipt_id}). "
            "Re-run with --execute to submit."
        )
    return 0


def cmd_receipts(vault: Vault, args: argparse.Namespace) -> int:
    policy = vault.policy()
    shown = 0
    start = 0
    while start < policy.receipt_count and shown < args.limit:
        page = vault.receipts_page(start, min(50, args.limit - shown))
        if not page:
            break
        for receipt in page:
            print(
                f"#{start + shown}  {stroops_to_xlm(int(receipt['amount']))} XLM"
                f"  -> {receipt['to']}"
                f"  ts={receipt['ts']}"
                f"  reason: {receipt['reason']}"
            )
            shown += 1
        start += len(page)
    if shown == 0:
        print("No receipts yet.")
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Agent CLI for the steward-vault Soroban contract."
    )
    parser.add_argument("--contract", default=DEFAULT_CONTRACT,
                        help="vault contract id (default: deployed testnet demo)")
    parser.add_argument("--network", default="testnet",
                        help="Stellar CLI network name (default: testnet)")
    parser.add_argument("--source", default="steward-agent",
                        help="Stellar CLI identity that signs as the agent "
                             "(default: steward-agent)")
    parser.add_argument("--stellar-bin", default=shutil.which("stellar") or "stellar",
                        help="path to the stellar CLI binary")
    sub = parser.add_subparsers(dest="command", required=True)

    sub.add_parser("status", help="show policy, balance and receipt count")

    for name, help_text in (
        ("plan", "decide on a payment without touching the chain"),
        ("pay", "preflight, then simulate (default) or submit with --execute"),
    ):
        p = sub.add_parser(name, help=help_text)
        p.add_argument("--to", required=True, help="recipient address (G...)")
        p.add_argument("--amount", required=True, help="amount in XLM, e.g. 5 or 0.25")
        p.add_argument("--reason", required=True,
                       help="written reason stored on-chain as the receipt")
        if name == "pay":
            p.add_argument("--execute", action="store_true",
                           help="actually submit the payment (default: dry-run)")

    p = sub.add_parser("receipts", help="list on-chain payment receipts")
    p.add_argument("--limit", type=int, default=50, help="max receipts to show")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    vault = Vault(args.contract, args.network, args.source, args.stellar_bin)
    handler = {
        "status": cmd_status,
        "plan": cmd_plan,
        "pay": cmd_pay,
        "receipts": cmd_receipts,
    }[args.command]
    try:
        return handler(vault, args)
    except (RuntimeError, ValueError) as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
