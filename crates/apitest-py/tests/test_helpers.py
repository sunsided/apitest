"""What needs no service of its own: test data, retries, TOTP codes, contract paths, digests and signatures."""

import base64
import hashlib
import hmac
import http.server
import json
import threading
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


def test_a_suite_that_misses_a_declared_variable_is_skipped():
    s = apitest.Suite("needs").requires(["PY_TOKEN_APITEST"])
    ran = []

    @s.test
    def counts(cx):
        ran.append(cx.env("PY_TOKEN_APITEST"))

    report = s.run("http://127.0.0.1:9", quiet=True)
    outcome = report["tests"][0]["outcome"]
    assert outcome["status"] == "skipped", outcome
    assert outcome["reason"].startswith("missing required variables: PY_TOKEN_APITEST; hint:"), outcome
    load = s.load("counts", "http://127.0.0.1:9", iterations=1, vus=1)
    assert not load["passed"] and "PY_TOKEN_APITEST" in load["skipped"], load
    assert ran == []

    report = s.run("http://127.0.0.1:9", vars={"PY_TOKEN_APITEST": "p-12345678"}, quiet=True)
    assert report["tests"][0]["outcome"]["status"] == "passed", report
    assert ran == ["p-12345678"]
    with pytest.raises(ValueError, match="empty"):
        s.requires([""])


def test_relative_contract_paths_resolve_against_the_calling_file(tmp_path, monkeypatch):
    monkeypatch.chdir(tmp_path)
    s = apitest.Suite("paths")
    s.contract("billing", "../../../demo/specs/billing-1.0.yaml")
    with pytest.raises(Exception, match="nope.yaml"):
        s.contract("other", "nope.yaml")


DOC = b'{"hello": "world"}'
DOC_SHA256 = "X48E9qOokqqrvdts8nOJRJN3OWDUoyWxBf7kbu9DBPE="
RFC4231 = "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"


class _Digests(http.server.BaseHTTPRequestHandler):
    """RFC 9530's example body, with its right digest at /doc and a wrong one at /bad."""

    def do_GET(self):
        digest = DOC_SHA256 if self.path == "/doc" else "A" * 43 + "="
        self.send_response(200)
        self.send_header("Content-Digest", f"sha-256=:{digest}:")
        self.send_header("Content-Length", str(len(DOC)))
        self.end_headers()
        self.wfile.write(DOC)

    def log_message(self, *args):
        pass


def test_hash_hmac_hex_and_base64_take_text_or_bytes():
    assert apitest.base64(apitest.hash("sha-256", DOC)) == DOC_SHA256
    assert apitest.hash("SHA256", DOC.decode()) == apitest.hash("sha-256", DOC)
    assert apitest.hex(apitest.hmac("sha-256", "Jefe", "what do ya want for nothing?")) == RFC4231
    assert apitest.hex(apitest.hmac("sha-256", b"Jefe", b"what do ya want for nothing?")) == RFC4231
    assert apitest.hex(b"\x00\xff\x80") == "00ff80" and apitest.base64(b"\x00\xff\x80") == "AP+A"
    with pytest.raises(RuntimeError, match="unknown hash algorithm 'md6'"):
        apitest.hash("md6", "x")


# RFC 8032 7.1 test 1 as a PKCS#8 private key, and its signature over the empty message.
ED25519_PKCS8 = "MC4CAQAwBQYDK2VwBCIEIJ1hsZ3v/VpguoRK9JLsLMREScVpezJpGXA7rAMcrn9g"
ED25519_SPKI = "MCowBQYDK2VwAyEA11qYAYKxCrfVS/7TyWQHOg7hcvPapiMlrwIaaPcHURo="
ED25519_SIG = (
    "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bac"
    "c61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
)


def test_sign_with_text_or_byte_keys_and_build_a_jws():
    assert apitest.hex(apitest.sign("ed25519", ED25519_PKCS8, "")) == ED25519_SIG
    signing_input = apitest.base64url('{"alg":"ML-DSA-65"}') + "." + apitest.base64url('{"iss":"c"}')
    assert len(apitest.sign("ml-dsa-65", bytes([7] * 32), signing_input)) == 3309
    assert apitest.base64url(b"\xfb\xff") == "-_8"
    with pytest.raises(RuntimeError, match="use hmac"):
        apitest.sign("hmac-sha256", "c2VjcmV0", "x")
    sig = apitest.base64url(apitest.sign("ed25519", ED25519_PKCS8, "m"))
    assert apitest.verify("ed25519", ED25519_SPKI, "m", sig)
    assert not apitest.verify("ed25519", ED25519_SPKI, "n", sig)
    mac = apitest.hmac("sha-256", "Jefe", "x")
    assert apitest.verify("hmac-sha256", "Jefe", "x", mac)
    with pytest.raises(RuntimeError, match="not base64"):
        apitest.verify("ed25519", ED25519_SPKI, "m", "not base64!")


def test_responses_carry_their_bytes_and_verify_their_digest():
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Digests)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    s = apitest.Suite("digests")

    @s.test
    def bytes_and_digest(cx):
        r = cx.http("GET", "/doc")
        assert isinstance(r.bytes, bytes) and r.bytes == DOC
        r.verify_digest()

    @s.test
    def mismatch(cx):
        cx.http("GET", "/bad").verify_digest()

    @s.test
    def leak(cx):
        apitest.hmac("sha-256", "hmac-key-12345", "x")
        raise ValueError("key was hmac-key-12345")

    try:
        report = s.run(f"http://127.0.0.1:{server.server_port}", quiet=True)
    finally:
        server.shutdown()
    outcomes = {t["name"]: t["outcome"] for t in report["tests"]}
    assert outcomes["bytes and digest"]["status"] == "passed", outcomes
    assert "Content-Digest sha-256 mismatch" in outcomes["mismatch"]["message"], outcomes
    assert "key was ***" in outcomes["leak"]["message"], outcomes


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


SIGNING_SECRET = b"a-shared-signing-secret"


class _Signed(http.server.BaseHTTPRequestHandler):
    """Signs its responses (RFC 9421, hmac-sha256) over the status and the request's query;
    correctly at /signed, with another key at /forged. /jwks.json publishes the key as an oct JWK."""

    def do_GET(self):
        path, _, query = self.path.partition("?")
        if path == "/jwks.json":
            k = base64.urlsafe_b64encode(SIGNING_SECRET).decode().rstrip("=")
            body = json.dumps({"keys": [{"kty": "oct", "kid": "k", "k": k}]}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        params = '("@status" "@query";req);created=1700000000;keyid="k";alg="hmac-sha256"'
        base = f'"@status": 200\n"@query";req: ?{query}\n"@signature-params": {params}'
        key = SIGNING_SECRET if path == "/signed" else b"another-key"
        sig = base64.b64encode(hmac.new(key, base.encode(), hashlib.sha256).digest()).decode()
        self.send_response(200)
        self.send_header("Signature-Input", f"sig1={params}")
        self.send_header("Signature", f"sig1=:{sig}:")
        self.send_header("Content-Length", "0")
        self.end_headers()

    def log_message(self, *args):
        pass


def test_responses_verify_signatures_with_the_run_keys():
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Signed)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    s = apitest.Suite("signatures")

    @s.test
    def signed(cx):
        cx.http("GET", "/signed", query={"a": 1}).verify_signature()

    @s.test
    def forged(cx):
        cx.http("GET", "/forged").verify_signature()

    @s.test
    def masked(cx):
        cx.http("GET", "/signed").verify_signature()
        raise ValueError(f"secret {cx.env('SIG_SECRET')}")

    secret = base64.b64encode(SIGNING_SECRET).decode()
    try:
        report = s.run(
            f"http://127.0.0.1:{server.server_port}",
            quiet=True,
            vars={"SIG_SECRET": secret},
            signing_keys={"k": {"alg": "hmac-sha256", "key": "${SIG_SECRET}"}},
        )
    finally:
        server.shutdown()
    outcomes = {t["name"]: t["outcome"] for t in report["tests"]}
    assert outcomes["signed"]["status"] == "passed", outcomes
    assert "is invalid over:" in outcomes["forged"]["message"], outcomes
    assert "secret ***" in outcomes["masked"]["message"] and secret not in outcomes["masked"]["message"], outcomes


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


def test_interactive_tests_follow_the_policy():
    s = apitest.Suite("manual")

    @s.test(interactive=True)
    def look_at_the_inbox(cx):
        pass

    skipped = s.run("http://127.0.0.1:9", quiet=True, interactive="skip")
    assert skipped["passed"], skipped
    assert skipped["tests"][0]["outcome"] == {
        "status": "skipped",
        "reason": "interactive (non-interactive run)",
    }
    failed = s.run("http://127.0.0.1:9", quiet=True, interactive="fail")
    assert failed["tests"][0]["outcome"]["status"] == "failed", failed
    with pytest.raises(ValueError, match="parallel"):
        s.test(lambda cx: None, name="both", parallel=True, interactive=True)


def test_pause_outside_an_asking_run_fails():
    s = apitest.Suite("undeclared")

    @s.test
    def looks(cx):
        cx.pause("check the inbox")

    report = s.run("http://127.0.0.1:9", quiet=True, interactive="skip")
    outcome = report["tests"][0]["outcome"]
    assert outcome["status"] == "failed", report
    assert "mark the test interactive" in outcome["message"]


def test_ask_outside_an_asking_run_fails():
    s = apitest.Suite("undeclared")

    @s.test
    def asks(cx):
        cx.ask("code?")

    @s.test
    def asks_secret(cx):
        cx.ask_secret("pin?", timeout_ms=1000)

    report = s.run("http://127.0.0.1:9", quiet=True, interactive="fail")
    messages = [t["outcome"]["message"] for t in report["tests"]]
    assert "cx.ask needs a person" in messages[0], report
    assert "cx.ask_secret needs a person" in messages[1], report


def test_signing_keys_come_from_a_jwks():
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Signed)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    s = apitest.Suite("jwks")

    @s.test
    def signed(cx):
        cx.http("GET", "/signed").verify_signature()

    @s.test
    def forged(cx):
        cx.http("GET", "/forged").verify_signature()

    base = f"http://127.0.0.1:{server.server_port}"
    try:
        report = s.run(base, quiet=True, signing_jwks=[f"{base}/jwks.json"])
    finally:
        server.shutdown()
    outcomes = {t["name"]: t["outcome"] for t in report["tests"]}
    assert outcomes["signed"]["status"] == "passed", outcomes
    assert "is invalid over:" in outcomes["forged"]["message"], outcomes


def test_steps_are_named_nested_and_reraise():
    s = apitest.Suite("steps")
    tries = []

    @s.test
    def stepped(cx):
        assert cx.step("outer", lambda: cx.step("inner", lambda: 1) + 1) == 2
        with pytest.raises(KeyError):
            cx.step("missing", lambda: {}["x"])

        def send():
            tries.append(1)
            raise ValueError("boom")

        cx.step_retry("send", send)

    report = s.run("http://127.0.0.1:9", quiet=True, interactive="skip")
    test = report["tests"][0]
    assert test["outcome"]["status"] == "failed", report
    assert "boom" in test["outcome"]["message"]
    assert [st["name"] for st in test["steps"]] == ["inner", "outer", "missing", "send"]
    assert len(tries) == 1
