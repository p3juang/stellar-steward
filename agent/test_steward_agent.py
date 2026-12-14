"""Unit tests for the agent CLI's local decision logic (no network)."""

import unittest

from steward_agent import Policy, decide, stroops_to_xlm, xlm_to_stroops

NOW = 1_800_000_000
RECIPIENT = "GDJ5XRWQANHIY3RAVC6TJOH5GYDVDYRHF4VUO7Z27S4KCU56DFJINKAQ"


def make_policy(**overrides) -> Policy:
    base = dict(
        owner="GOWNER",
        agent="GAGENT",
        token="CTOKEN",
        daily_cap=1_000_000_000,       # 100 XLM
        per_payment_cap=250_000_000,   # 25 XLM
        spent_today=50_000_000,        # 5 XLM
        day_start=NOW - 3600,
        frozen=False,
        receipt_count=1,
    )
    base.update(overrides)
    return Policy(**base)


def run_decide(policy=None, **overrides):
    kwargs = dict(
        to=RECIPIENT,
        amount_stroops=xlm_to_stroops("5"),
        reason="Monthly market data feed",
        is_allowed=True,
        balance_stroops=xlm_to_stroops("45"),
        now=NOW,
    )
    kwargs.update(overrides)
    return decide(policy or make_policy(), **kwargs)


class AmountParsing(unittest.TestCase):
    def test_whole_and_fractional_xlm(self):
        self.assertEqual(xlm_to_stroops("5"), 50_000_000)
        self.assertEqual(xlm_to_stroops("0.25"), 2_500_000)
        self.assertEqual(xlm_to_stroops("0.0000001"), 1)

    def test_sub_stroop_and_garbage_rejected(self):
        with self.assertRaises(ValueError):
            xlm_to_stroops("0.00000001")
        with self.assertRaises(ValueError):
            xlm_to_stroops("five")

    def test_formatting_round_trip(self):
        self.assertEqual(stroops_to_xlm(50_000_000), "5")
        self.assertEqual(stroops_to_xlm(2_500_000), "0.25")
        self.assertEqual(stroops_to_xlm(1), "0.0000001")


class Decide(unittest.TestCase):
    def test_approves_payment_inside_policy(self):
        decision = run_decide()
        self.assertTrue(decision.approved)
        self.assertTrue(any("allowlisted" in r for r in decision.reasons))

    def test_rejects_over_per_payment_cap(self):
        decision = run_decide(amount_stroops=xlm_to_stroops("30"))
        self.assertFalse(decision.approved)
        self.assertTrue(any("OverPerPaymentCap" in r for r in decision.reasons))

    def test_rejects_non_allowlisted_recipient(self):
        decision = run_decide(is_allowed=False)
        self.assertFalse(decision.approved)
        self.assertTrue(any("NotAllowed" in r for r in decision.reasons))

    def test_rejects_empty_reason_and_frozen_vault(self):
        self.assertFalse(run_decide(reason="  ").approved)
        frozen = run_decide(policy=make_policy(frozen=True))
        self.assertFalse(frozen.approved)
        self.assertTrue(any("Frozen" in r for r in frozen.reasons))

    def test_rejects_over_daily_cap(self):
        policy = make_policy(spent_today=xlm_to_stroops("98"))
        decision = run_decide(policy=policy)
        self.assertFalse(decision.approved)
        self.assertTrue(any("OverDailyCap" in r for r in decision.reasons))

    def test_window_reset_frees_daily_budget(self):
        policy = make_policy(
            spent_today=xlm_to_stroops("98"), day_start=NOW - 86_400
        )
        self.assertEqual(policy.effective_spent(NOW), 0)
        self.assertTrue(run_decide(policy=policy).approved)

    def test_rejects_amount_above_balance(self):
        decision = run_decide(balance_stroops=xlm_to_stroops("4"))
        self.assertFalse(decision.approved)
        self.assertTrue(any("balance" in r for r in decision.reasons))


if __name__ == "__main__":
    unittest.main()
