"""The helpers that need no service: unique test data."""

import apitest


def test_unique_values_differ_and_keep_their_prefix():
    a, b = apitest.unique("user"), apitest.unique("user")

    assert a != b
    assert a.startswith("user-") and b.startswith("user-")


def test_unique_email_is_on_the_reserved_test_domain():
    mail = apitest.unique_email("user")

    assert mail.startswith("user-") and mail.endswith("@example.test")
    assert mail != apitest.unique_email("user")
