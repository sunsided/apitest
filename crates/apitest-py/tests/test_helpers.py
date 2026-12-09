"""The helpers that need no service: unique test data and retries."""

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
