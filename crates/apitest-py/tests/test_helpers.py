"""What needs no service: unique test data, retries, TOTP codes and contract paths."""

import time

import apitest
import pytest


def test_unique_values_differ_and_keep_their_prefix():
    a, b = apitest.unique("user"), apitest.unique("user")

    assert a != b
    assert a.startswith("user-") and b.startswith("user-")


def test_unique_email_is_on_the_reserved_test_domain():
    mail = apitest.unique_email("user")

    assert mail.startswith("user-") and mail.endswith("@example.test")
    assert mail != apitest.unique_email("user")


def test_eventually_retries_until_the_call_succeeds():
    calls = []

    def flaky():
        calls.append(1)
        assert len(calls) >= 3, "not yet"
        return "done"

    assert apitest.eventually(flaky, interval=0.001) == "done"
    assert len(calls) == 3


def test_eventually_gives_up_with_the_last_error():
    def never():
        raise ValueError("flag still off")

    with pytest.raises(AssertionError, match=r"still failing after \d+ attempts in .*flag still off"):
        apitest.eventually(never, timeout=0.05, interval=0.01)


def test_totp_gives_rfc_6238_codes_and_masks_the_secret():
    secret = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ"
    s = apitest.Suite("totp")

    @s.test
    def codes(cx):
        assert cx.totp(secret, digits=8, time=59) == "94287082"
        assert len(cx.totp(secret)) == 6
        assert len(cx.totp_uri(f"otpauth://totp/a?secret={secret}")) == 6

    @s.test
    def leak(cx):
        cx.totp(secret)
        raise ValueError(f"secret was {secret}")

    # Nothing listens on the discard port; these tests send no request.
    report = s.run("http://127.0.0.1:9", quiet=True)
    outcomes = {t["name"]: t["outcome"] for t in report["tests"]}
    assert outcomes["codes"]["status"] == "passed", outcomes
    leak = outcomes["leak"]
    assert leak["status"] == "failed", outcomes
    assert "secret was ***" in leak["message"] and secret not in leak["message"]


def test_relative_contract_paths_resolve_against_the_calling_file(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    s = apitest.Suite("paths")
    s.contract("billing", "../../../demo/specs/billing-1.0.yaml")
    with pytest.raises(Exception, match="nope.yaml"):
        s.contract("other", "nope.yaml")


def test_sleep_and_eventually_stop_when_the_test_times_out():
    ended = []
    s = apitest.Suite("cancel")

    @s.test(timeout_ms=300)
    def retries(cx):
        try:
            apitest.eventually(lambda: 1 / 0, timeout=60, interval=1)
        finally:
            ended.append(time.monotonic())

    @s.test(timeout_ms=300)
    def sleeps(cx):
        try:
            apitest.sleep(60)
        finally:
            ended.append(time.monotonic())

    started = time.monotonic()
    report = s.run("http://127.0.0.1:9", quiet=True)
    assert all(t["outcome"]["status"] == "failed" for t in report["tests"]), report
    deadline = time.monotonic() + 5
    while len(ended) < 2 and time.monotonic() < deadline:
        time.sleep(0.05)
    assert len(ended) == 2 and max(ended) - started < 5, ended


def test_interactive_option_is_checked():
    s = apitest.Suite("policy")

    @s.test
    def noop(cx):
        pass

    for mode in ("skip", "fail", None):
        report = s.run("http://127.0.0.1:9", quiet=True, interactive=mode)
        assert report["passed"], report
    with pytest.raises(ValueError, match="maybe"):
        s.run("http://127.0.0.1:9", quiet=True, interactive="maybe")
