//! Trace propagation, User-Agent precedence and authentication.
//!
//! The tests live here so their ids stay `headers::<test>`; the service under test and the
//! probing helpers are submodules.

mod probe;
mod service;

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use apitest::Response;
use apitest::prelude::*;
use apitest::report::Outcome;
use apitest::script::rhai::load_str as rhai_suites;
use apitest::trace::SpanContext;

use probe::{Probe, echo_record, futures_join};
use service::{MFA_SECRET, start, stats};

/// A quiet run config with the service registered as `svc` and as the default base URL.
fn cfg(srv: &TestServer) -> RunConfig {
    RunConfig::new(srv.base_url())
        .service("svc", srv.base_url())
        .quiet(true)
}

/// Every request carries a sampled W3C `traceparent` with a fresh span; requests of one
/// test share a trace, different tests get different traces, and the default User-Agent
/// names the crate version.
#[tokio::test(flavor = "multi_thread")]
async fn w3c_traceparent_by_default_one_trace_per_test() {
    let (srv, _) = start().await;
    let probe = Probe::default();
    let (p1, p2) = (probe.clone(), probe.clone());
    let suite = Suite::new("trace")
        .test("first", move |_| {
            let p = p1.clone();
            async move {
                echo_record(&p, "first").await?;
                echo_record(&p, "first").await
            }
        })
        .test("second", move |_| {
            let p = p2.clone();
            async move { echo_record(&p, "second").await }
        });
    run_suite(&suite, &cfg(&srv)).await.assert_passed();

    let rows = probe.all();
    let mut spans = HashSet::new();
    for r in &rows {
        let received = r["received"]["traceparent"].as_str().unwrap();
        let tp = Traceparent::parse(received).unwrap();
        assert!(tp.sampled());
        assert_eq!(
            tp.trace_id, r["test_trace"],
            "header carries the test's trace id"
        );
        assert_eq!(
            received, r["sent"]["traceparent"],
            "resp.request shows what was sent"
        );
        let span: SpanContext = serde_json::from_value(r["span"].clone()).unwrap();
        assert_eq!(
            span.traceparent(),
            received,
            "resp.trace matches the header"
        );
        assert!(spans.insert(tp.span_id), "every request is a new span");
        assert_eq!(
            r["received"]["user-agent"],
            format!("apitest/{}", env!("CARGO_PKG_VERSION"))
        );
    }
    assert_eq!(
        rows[0]["test_trace"], rows[1]["test_trace"],
        "same trace within a test"
    );
    assert_ne!(
        rows[0]["test_trace"], rows[2]["test_trace"],
        "a new trace per test"
    );
}

/// With every propagation format enabled, B3, X-Ray, GCP and Datadog headers all encode
/// the same trace and span ids, next to `tracestate` and `baggage`.
#[tokio::test(flavor = "multi_thread")]
async fn all_formats_carry_the_same_ids() {
    let (srv, _) = start().await;
    let probe = Probe::default();
    let p = probe.clone();
    let suite = Suite::new("formats").test("all", move |_| {
        let p = p.clone();
        async move { echo_record(&p, "all").await }
    });
    let mut c = cfg(&srv);
    c.tracing = TracingConfig {
        formats: vec![
            TraceFormat::W3c,
            TraceFormat::B3,
            TraceFormat::B3multi,
            TraceFormat::Xray,
            TraceFormat::Gcp,
            TraceFormat::Datadog,
        ],
        tracestate: Some("apitest=1".into()),
        test_baggage: true,
        baggage: BTreeMap::from([("env".into(), "ci".into())]),
        ..Default::default()
    };
    run_suite(&suite, &c).await.assert_passed();
    let r = &probe.all()[0]["received"];
    let span: SpanContext = serde_json::from_value(probe.all()[0]["span"].clone()).unwrap();
    let (trace, span_id) = (&span.trace_id, &span.span_id);
    assert_eq!(r["tracestate"], "apitest=1");
    assert_eq!(
        r["baggage"],
        "apitest.suite=formats,apitest.test=all,env=ci"
    );
    assert_eq!(r["b3"], format!("{trace}-{span_id}-1"));
    assert_eq!(r["x-b3-traceid"], *trace);
    assert_eq!(r["x-b3-spanid"], *span_id);
    assert_eq!(
        r["x-amzn-trace-id"],
        format!(
            "Root=1-{}-{};Parent={span_id};Sampled=1",
            &trace[..8],
            &trace[8..]
        )
    );
    assert_eq!(
        r["x-cloud-trace-context"],
        format!("{trace}/{};o=1", u64::from_str_radix(span_id, 16).unwrap())
    );
    assert_eq!(
        r["x-datadog-trace-id"],
        u64::from_str_radix(&trace[16..], 16).unwrap().to_string()
    );
    assert_eq!(r["x-datadog-tags"], format!("_dd.p.tid={}", &trace[..16]));
}

/// Tracing can be switched off globally, per suite and per request, `trace(true)` forces
/// it on, and an explicit `traceparent` header is never replaced.
#[tokio::test(flavor = "multi_thread")]
async fn tracing_is_opt_out_at_every_level() {
    let (srv, _) = start().await;
    let probe = Probe::default();
    let p = probe.clone();
    let tests = move |suite: Suite| {
        let p = p.clone();
        suite.test("t", move |_| {
            let p = p.clone();
            async move {
                let plain = Actor::on("svc").get("/echo").await?;
                let off = Actor::on("svc").get("/echo").no_trace().await?;
                let forced = Actor::on("svc").get("/echo").trace(true).await?;
                let own = Actor::on("svc")
                    .get("/echo")
                    .header(
                        "traceparent",
                        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
                    )
                    .await?;
                p.push(json!([
                    plain.body["traceparent"],
                    off.body["traceparent"],
                    forced.body["traceparent"],
                    own.body["traceparent"]
                ]));
                Ok(())
            }
        })
    };
    // Enabled (default), globally disabled, disabled for one suite.
    run_suite(&tests(Suite::new("on")), &cfg(&srv))
        .await
        .assert_passed();
    run_suite(
        &tests(Suite::new("off")),
        &cfg(&srv).tracing(TracingConfig::disabled()),
    )
    .await
    .assert_passed();
    run_suite(&tests(Suite::new("suite-off").no_tracing()), &cfg(&srv))
        .await
        .assert_passed();

    let own = json!("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01");
    for (i, row) in probe.all().iter().enumerate() {
        let enabled = i == 0;
        assert_eq!(row[0].is_string(), enabled, "plain request, run {i}");
        assert!(row[1].is_null(), "no_trace() always suppresses");
        assert!(row[2].is_string(), "trace(true) always sends");
        assert_eq!(row[3], own, "an explicit traceparent is never replaced");
    }
}

/// A configured parent trace is inherited: same trace id, own span id.
#[tokio::test(flavor = "multi_thread")]
async fn runs_inside_a_parent_trace() {
    let (srv, _) = start().await;
    let probe = Probe::default();
    let p = probe.clone();
    let suite = Suite::new("child").test("t", move |_| {
        let p = p.clone();
        async move { echo_record(&p, "t").await }
    });
    let mut c = cfg(&srv);
    c.tracing.parent = Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".into());
    run_suite(&suite, &c).await.assert_passed();
    let tp =
        Traceparent::parse(probe.all()[0]["received"]["traceparent"].as_str().unwrap()).unwrap();
    assert_eq!(
        tp.trace_id, "4bf92f3577b34da6a3ce929d0e0e4736",
        "inherits the parent's trace id"
    );
    assert_ne!(tp.span_id, "00f067aa0ba902b7", "but sends its own span");
}

/// User-Agent precedence: request beats actor beats scope beats suite beats global.
#[tokio::test(flavor = "multi_thread")]
async fn user_agent_precedence() {
    let (srv, _) = start().await;
    let probe = Probe::default();
    let p = probe.clone();
    let suite = Suite::new("ua").user_agent("suite/1").test("t", move |cx| {
        let p = p.clone();
        async move {
            let ua = |r: Response| r.body["user-agent"].clone();
            let suite_level = ua(Actor::on("svc").get("/echo").await?);
            cx.default_header("User-Agent", "scope/1");
            let scope_level = ua(Actor::on("svc").get("/echo").await?);
            let actor_level = ua(Actor::on("svc").user_agent("actor/1").get("/echo").await?);
            let request_level = ua(Actor::on("svc")
                .user_agent("actor/1")
                .get("/echo")
                .user_agent("request/1")
                .await?);
            p.push(json!([
                suite_level,
                scope_level,
                actor_level,
                request_level
            ]));
            Ok(())
        }
    });
    run_suite(&suite, &cfg(&srv).user_agent("global/1"))
        .await
        .assert_passed();
    let global = Suite::new("ua-global").test("t", {
        let p = probe.clone();
        move |_| {
            let p = p.clone();
            async move {
                p.push(Actor::on("svc").get("/echo").await?.body["user-agent"].clone());
                Ok(())
            }
        }
    });
    run_suite(&global, &cfg(&srv).user_agent("global/1"))
        .await
        .assert_passed();
    assert_eq!(
        probe.all(),
        vec![
            json!(["suite/1", "scope/1", "actor/1", "request/1"]),
            json!("global/1")
        ]
    );
}

/// Bearer, Basic and API-key credentials are sent as configured; an actor's credentials
/// beat the scope's, and an explicit `Authorization` header beats both.
#[tokio::test(flavor = "multi_thread")]
async fn static_credentials_and_precedence() {
    let (srv, _) = start().await;
    let probe = Probe::default();
    let p = probe.clone();
    let suite = Suite::new("auth").test("t", move |cx| {
        let p = p.clone();
        async move {
            let authz = |r: Response| r.body["authorization"].clone();
            let svc = Actor::on("svc");
            let bearer = authz(svc.clone().bearer("abc").get("/echo").await?);
            let basic = authz(
                svc.clone()
                    .basic("Aladdin", "open sesame")
                    .get("/echo")
                    .await?,
            );
            let key = svc
                .clone()
                .api_key("X-Api-Key", "k-123")
                .get("/echo")
                .await?
                .body["x-api-key"]
                .clone();
            cx.bearer("scope-token");
            let scope = authz(svc.get("/echo").await?);
            let actor_beats_scope = authz(svc.clone().bearer("actor-token").get("/echo").await?);
            let explicit_beats_actor = authz(
                svc.clone()
                    .bearer("actor-token")
                    .get("/echo")
                    .header("Authorization", "Custom xyz")
                    .await?,
            );
            p.push(json!([
                bearer,
                basic,
                key,
                scope,
                actor_beats_scope,
                explicit_beats_actor
            ]));
            Ok(())
        }
    });
    run_suite(&suite, &cfg(&srv)).await.assert_passed();
    assert_eq!(
        probe.all()[0],
        json!([
            "Bearer abc",
            "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==",
            "k-123",
            "Bearer scope-token",
            "Bearer actor-token",
            "Custom xyz"
        ])
    );
}

/// A login actor logs in once for ten concurrent first requests and logs in again,
/// transparently, after the service rejects its token with `401`.
#[tokio::test(flavor = "multi_thread")]
async fn lazy_login_is_cached_single_flight_and_retried_on_401() {
    let (srv, _) = start().await;
    let suite = Suite::new("login").test("t", |_| async move {
        let alice = Actor::on("svc").login("alice", "pw"); // no request yet
        // Ten concurrent first requests: exactly one login.
        let calls = (0..10).map(|_| alice.get("/me").expect(200));
        for r in futures_join(calls).await {
            r?;
        }
        // The service forgets all tokens; the next request re-logs in transparently.
        Actor::on("svc").post("/revoke-all").expect(204).await?;
        alice.get("/me").expect(200).await?;
        Ok(())
    });
    run_suite(
        &suite,
        &cfg(&srv).login_flow("svc", LoginFlow::path("/login")),
    )
    .await
    .assert_passed();
    assert_eq!(stats(&srv).await["logins"], 2);
}

/// A failed login names the user, the service and the service's error message.
#[tokio::test(flavor = "multi_thread")]
async fn login_failures_say_who_and_where() {
    let (srv, _) = start().await;
    let suite = Suite::new("login").test("t", |_| async move {
        Actor::on("svc")
            .login("mallory", "wrong")
            .get("/me")
            .await?;
        Ok(())
    });
    let report = run_suite(
        &suite,
        &cfg(&srv).login_flow("svc", LoginFlow::path("/login")),
    )
    .await;
    let Outcome::Failed { message, .. } = &report.tests[0].outcome else {
        panic!("expected failure")
    };
    assert!(
        message.contains("login as 'mallory' on 'svc' failed"),
        "{message}"
    );
    assert!(message.contains("bad credentials"), "{message}");
}

/// A named actor whose first login fails is created by its `ensure` request,
/// sent as another actor, and signs in on the second try. An `ensure` that does
/// not help runs only once: later logins just fail.
#[tokio::test(flavor = "multi_thread")]
async fn ensure_creates_an_actor_whose_first_login_fails() {
    let (srv, _) = start().await;
    let ensure = |user: &str| apitest::auth::Ensure {
        as_actor: Some("admin".into()),
        method: "POST".into(),
        path: "/users".into(),
        json: Some(json!({ "username": user })),
        ..Default::default()
    };
    let mut c = cfg(&srv)
        .login_flow("svc", LoginFlow::path("/strict-login"))
        .actor("admin", "svc", Auth::login("svc", "admin", "pw"))
        .actor("newbie", "svc", Auth::login("svc", "${NEWBIE}", "pw"))
        .actor("ghost", "svc", Auth::login("svc", "ghost", "pw"))
        .var("NEWBIE", "newbie");
    c.actors.get_mut("newbie").unwrap().ensure = Some(ensure("${NEWBIE}"));
    c.actors.get_mut("ghost").unwrap().ensure = Some(ensure("someone-else"));
    let suite = Suite::new("ensure").test("t", |_| async move {
        actor("newbie")?.get("/me").expect(200).await?;
        actor("newbie")?.get("/me").expect(200).await?;
        for _ in 0..2 {
            let err = actor("ghost")?.get("/me").await.unwrap_err();
            ensure!(format!("{err:#}").contains("unknown user"), "{err:#}");
        }
        Ok(())
    });
    run_suite(&suite, &c).await.assert_passed();
    assert_eq!(stats(&srv).await["users_created"], 2, "once for each actor");
}

/// A login answered with a challenge id gets its token from the TOTP challenge
/// endpoint, even though the challenge came with a `401`; a flow whose login
/// response has no challenge id uses that response as before. The secret never
/// shows up in the report.
#[tokio::test(flavor = "multi_thread")]
async fn a_login_challenge_is_answered_with_a_totp_code() {
    let (srv, _) = start().await;
    // The pointer without its leading `/` is read like the token pointer.
    let mfa = Mfa::totp("${MFA_TEST_SECRET}", "/mfa", "challenge/id");
    let c = cfg(&srv)
        .service("plain", srv.base_url())
        .login_flow("svc", LoginFlow::path("/mfa-login").mfa(mfa.clone()))
        .login_flow("plain", LoginFlow::path("/login").mfa(mfa))
        .var("MFA_TEST_SECRET", MFA_SECRET);
    let suite = Suite::new("mfa").test("t", |_| async move {
        let me = Actor::on("svc")
            .login("staff", "pw")
            .get("/me")
            .expect(200)
            .await?;
        ensure!(
            me["token"]
                .as_str()
                .unwrap_or_default()
                .starts_with("tok-mfa-c-staff-")
        );
        let me = Actor::on("plain")
            .login("staff", "pw")
            .get("/me")
            .expect(200)
            .await?;
        ensure!(
            me["token"]
                .as_str()
                .unwrap_or_default()
                .starts_with("tok-staff-")
        );
        let err = Actor::on("svc")
            .login("mallory", "nope")
            .get("/me")
            .await
            .unwrap_err();
        ensure!(format!("{err:#}").contains("bad credentials"), "{err:#}");
        Err(anyhow!("leak check {MFA_SECRET}"))
    });
    let report = run_suite(&suite, &c).await;
    let Outcome::Failed { message, .. } = &report.tests[0].outcome else {
        panic!(
            "expected the deliberate failure, got {:?}",
            report.tests[0].outcome
        )
    };
    assert!(message.contains("leak check ***"), "{message}");
}

/// A failed `ensure` is reported as such, not as a login failure, and is sent
/// again by the next login in the same process.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_ensure_is_sent_again() {
    let (srv, _) = start().await;
    let mut c = cfg(&srv)
        .login_flow("svc", LoginFlow::path("/strict-login"))
        .actor("admin", "svc", Auth::login("svc", "admin", "pw"))
        .actor("late", "svc", Auth::login("svc", "late", "pw"));
    c.actors.get_mut("late").unwrap().ensure = Some(apitest::auth::Ensure {
        as_actor: Some("admin".into()),
        method: "POST".into(),
        path: "/users-flaky".into(),
        json: Some(json!({ "username": "late" })),
        ..Default::default()
    });
    let suite = Suite::new("ensure").test("t", |_| async move {
        let err = actor("late")?.get("/me").await.unwrap_err();
        let err = format!("{err:#}");
        ensure!(
            err.contains("ensure for actor 'late' on 'svc' failed"),
            "{err}"
        );
        ensure!(!err.contains("login as 'late'"), "{err}");
        actor("late")?.get("/me").expect(200).await?;
        Ok(())
    });
    run_suite(&suite, &c).await.assert_passed();
    assert_eq!(stats(&srv).await["users_created"], 1);
}

/// A client-credentials token is reused until shortly before it expires, then refreshed.
#[tokio::test(flavor = "multi_thread")]
async fn client_credentials_are_cached_until_shortly_before_expiry() {
    let (srv, _) = start().await;
    let token_url = format!("{}/oauth/token", srv.base_url());
    let suite = Suite::new("cc").test("t", move |_| {
        let token_url = token_url.clone();
        async move {
            let service = Actor::on("svc").client_credentials(
                ClientCredentials::new(token_url, "svc", "s3cret").scope("read"),
            );
            service.get("/me").expect(200).await?;
            service.get("/me").expect(200).await?;
            // expires_in = 3 s → refreshed 1 s early.
            tokio::time::sleep(Duration::from_millis(2100)).await;
            service.get("/me").expect(200).await?;
            Ok(())
        }
    });
    run_suite(&suite, &cfg(&srv)).await.assert_passed();
    assert_eq!(stats(&srv).await["cc_tokens"], 2);
}

/// Actors named in the run config, with credentials from variables, work from Rust, JS
/// and Rhai suites; scripts also see the request trace and can set credentials.
#[tokio::test(flavor = "multi_thread")]
async fn named_actors_from_config_with_variables() {
    let (srv, _) = start().await;
    let c = cfg(&srv)
        .login_flow("svc", LoginFlow::path("/login"))
        .actor(
            "alice",
            "svc",
            Auth::login("svc", "${ALICE_USER}", "${ALICE_PASSWORD}"),
        )
        .var("ALICE_USER", "alice")
        .var("ALICE_PASSWORD", "pw");
    let suite = Suite::new("named").test("t", |_| async move {
        let me = actor("alice")?.get("/me").expect(200).await?;
        ensure!(
            me["token"]
                .as_str()
                .unwrap_or_default()
                .starts_with("tok-alice-")
        );
        Ok(())
    });
    run_suite(&suite, &c).await.assert_passed();

    // The same actor from a JS suite: `{ as: "alice" }`, plus trace access.
    let js = r#"
        const s = suite("js");
        s.test("as named actor", (cx) => {
          const me = cx.http("GET", "/me", { as: "alice" }).expect(200);
          assert(me.body.token.startsWith("tok-alice-"), "token from the configured login");
          const echo = cx.http("GET", "/echo", { service: "svc" }).expect(200);
          assert(echo.request.headers.traceparent === echo.body.traceparent, "resp.request shows the sent header");
          assert(echo.trace.trace_id === cx.trace().trace_id, "same trace as the test");
          cx.bearer("from-js");
          assertEq(cx.http("GET", "/echo").body.authorization, "Bearer from-js");
        });
    "#;
    for s in apitest::script::js::load_str(js, std::path::Path::new("."), 1).unwrap() {
        run_suite(&s, &c).await.assert_passed();
    }

    // And from Rhai.
    let rhai = r#"
        let s = suite("rhai");
        s.test("trace and auth", |cx| {
            let echo = cx.http("GET", "/echo").expect(200);
            assert_eq(echo.request.headers.traceparent, echo.body.traceparent);
            assert_eq(echo.trace.trace_id, cx.trace().trace_id);
            cx.basic("u", "p");
            assert_eq(cx.http("GET", "/echo").body.authorization, "Basic dTpw");
        });
        s
    "#;
    for s in rhai_suites(rhai, std::path::Path::new(".")).unwrap() {
        run_suite(&s, &c).await.assert_passed();
    }
}

/// Scope credentials reach the base URL but not another origin; a bearer
/// given on the request itself goes wherever the request goes.
#[tokio::test(flavor = "multi_thread")]
async fn scope_auth_stays_on_configured_origins() {
    let (own, _) = start().await;
    let (foreign, _) = start().await;
    let urls = [own.base_url(), foreign.base_url()].map(|u| format!("{u}/echo"));
    let probe = Probe::default();
    let p = probe.clone();
    let suite = Suite::new("auth-origins").test("t", move |cx| {
        let (p, urls) = (p.clone(), urls.clone());
        async move {
            cx.bearer("scope-token");
            for url in &urls {
                let r = cx.request("GET", url).send().await?;
                p.push(r.body["authorization"].clone());
            }
            let r = cx
                .request("GET", &urls[1])
                .bearer("own-token")
                .send()
                .await?;
            p.push(r.body["authorization"].clone());
            Ok(())
        }
    });

    run_suite(&suite, &RunConfig::new(own.base_url()).quiet(true))
        .await
        .assert_passed();

    assert_eq!(
        probe.all(),
        [
            json!("Bearer scope-token"),
            json!(null),
            json!("Bearer own-token")
        ]
    );
}

/// The parameter check of a contract call sees the trace headers, so a spec
/// that requires `traceparent` is satisfied when tracing is on.
#[tokio::test(flavor = "multi_thread")]
async fn a_required_traceparent_parameter_is_satisfied_by_tracing() {
    let (srv, _) = start().await;
    let doc = json!({
        "info": { "version": "1" },
        "paths": { "/echo": { "get": {
            "operationId": "echo",
            "parameters": [{ "name": "traceparent", "in": "header", "required": true }],
            "responses": { "200": { "description": "the request headers" } }
        } } }
    });
    let spec = apitest::contract::Spec::from_value(&doc, String::new()).unwrap();
    let suite = Suite::new("traced")
        .contract(Contract::from_spec("api", spec))
        .test("call", |cx| async move {
            cx.call("api", "echo")?.expect(200).await?;
            Ok(())
        });

    run_suite(&suite, &cfg(&srv)).await.assert_passed();
}

/// `traceparent` goes to every host; `tracestate` and `baggage` only to the
/// base URL and configured services.
#[tokio::test(flavor = "multi_thread")]
async fn trace_context_stays_on_configured_origins() {
    let (own, _) = start().await;
    let (foreign, _) = start().await;
    let urls = [own.base_url(), foreign.base_url()].map(|u| format!("{u}/echo"));
    let probe = Probe::default();
    let p = probe.clone();
    let suite = Suite::new("trace-origins").test("t", move |cx| {
        let (p, urls) = (p.clone(), urls.clone());
        async move {
            for url in &urls {
                let r = cx.request("GET", url).send().await?;
                p.push(json!([
                    r.body["traceparent"].is_string(),
                    r.body["tracestate"],
                    r.body["baggage"]
                ]));
            }
            Ok(())
        }
    });
    let mut c = RunConfig::new(own.base_url()).quiet(true);
    c.tracing = TracingConfig {
        tracestate: Some("apitest=1".into()),
        test_baggage: true,
        ..Default::default()
    };

    run_suite(&suite, &c).await.assert_passed();

    assert_eq!(
        probe.all(),
        [
            json!([
                true,
                "apitest=1",
                "apitest.suite=trace-origins,apitest.test=t"
            ]),
            json!([true, null, null]),
        ]
    );
}

/// Default headers of a scope reach the base URL and configured services,
/// but not another origin; a header given on the request itself still does.
#[tokio::test(flavor = "multi_thread")]
async fn scope_default_headers_stay_on_configured_origins() {
    let (own, _) = start().await;
    let (service, _) = start().await;
    let (foreign, _) = start().await;
    let urls =
        [own.base_url(), service.base_url(), foreign.base_url()].map(|u| format!("{u}/echo"));
    let probe = Probe::default();
    let p = probe.clone();
    let suite = Suite::new("origins")
        .header("X-Suite", "s")
        .test("t", move |cx| {
            let (p, urls) = (p.clone(), urls.clone());
            async move {
                cx.default_header("X-Tenant", "t1");
                for url in &urls {
                    let r = cx
                        .request("GET", url)
                        .header("X-Request", "r")
                        .send()
                        .await?;
                    p.push(json!([
                        r.body["x-suite"],
                        r.body["x-tenant"],
                        r.body["x-request"]
                    ]));
                }
                Ok(())
            }
        });
    let c = RunConfig::new(own.base_url())
        .service("other", service.base_url())
        .quiet(true);

    run_suite(&suite, &c).await.assert_passed();

    assert_eq!(
        probe.all(),
        [
            json!(["s", "t1", "r"]),
            json!(["s", "t1", "r"]),
            json!([null, null, "r"]),
        ]
    );
}

/// A fresh directory under the system temp dir for `.env` files, unique to `name`.
fn env_dir(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("apitest-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Client credentials from `.env` files win over `vars:` defaults, and the secret, the
/// fetched token and pattern matches are masked in the report and its terminal form.
#[tokio::test(flavor = "multi_thread")]
async fn credentials_from_env_files_are_masked_in_reports() {
    let (srv, _) = start().await;
    let dir = env_dir("envfile");
    std::fs::write(dir.join(".env"), "APITEST_T_CLIENT_ID=nobody\n").unwrap();
    std::fs::write(
        dir.join(".env.local"),
        "APITEST_T_CLIENT_ID=svc\nAPITEST_T_CLIENT_SECRET=s3cret\n",
    )
    .unwrap();
    let token_url = format!("{}/oauth/token", srv.base_url());
    let c = cfg(&srv)
        .actor(
            "reporting",
            "svc",
            Auth::ClientCredentials(ClientCredentials::new(
                token_url,
                "${APITEST_T_CLIENT_ID}",
                "${APITEST_T_CLIENT_SECRET}",
            )),
        )
        .var_default("APITEST_T_CLIENT_ID", "default-id")
        .env_file(dir.join(".env"))
        .unwrap()
        .env_file(dir.join(".env.local"))
        .unwrap()
        .redact_pattern(r"cust-\d+")
        .unwrap();
    let suite = Suite::new("dotenv").test("leaks", |_| async move {
        let me = actor("reporting")?.get("/me").expect(200).await?;
        let token = me["token"].as_str().unwrap_or_default().to_string();
        ensure!(token.starts_with("cc-"), "token {token}");
        bail!("secret s3cret, token {token}, customer cust-1234")
    });

    let report = run_suite(&suite, &c).await;
    let Outcome::Failed { message, chain } = &report.tests[0].outcome else {
        panic!("expected a failure: {}", report.render())
    };
    assert_eq!(message, "secret ***, token ***, customer ***");
    assert!(
        chain
            .iter()
            .all(|c| !c.contains("s3cret") && !c.contains("cust-1234")),
        "{chain:?}"
    );
    let rendered = report.render_terminal(false);
    assert!(
        !rendered.contains("s3cret") && !rendered.contains("cust-1234"),
        "{rendered}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// Unresolved actor variables stop the suite before any test, listing every field.
#[tokio::test(flavor = "multi_thread")]
async fn missing_variables_fail_before_any_test_runs() {
    let (srv, _) = start().await;
    let c = cfg(&srv)
        .actor(
            "a",
            "svc",
            Auth::login("svc", "${APITEST_T_NOPE_USER}", "${APITEST_T_NOPE_PW}"),
        )
        .actor("b", "svc", Auth::bearer("${APITEST_T_NOPE_PW}"));
    let suite = Suite::new("missing").test("never runs", |_| async move { bail!("must not run") });

    let report = run_suite(&suite, &c).await;
    let err = report.setup_error.clone().expect("setup error");
    assert!(
        err.contains("APITEST_T_NOPE_PW (used by actors.a.auth.password, actors.b.auth.token)"),
        "{err}"
    );
    assert!(
        err.contains("APITEST_T_NOPE_USER (used by actors.a.auth.username)"),
        "{err}"
    );
    assert!(matches!(report.tests[0].outcome, Outcome::Skipped { .. }));
}

/// `cx.totp` gives the RFC 6238 code in Rhai and JavaScript, reads enrollment
/// URIs, and keeps the secret out of the report.
#[tokio::test(flavor = "multi_thread")]
async fn scripts_compute_totp_codes_and_mask_the_secret() {
    const SECRET: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";
    let rhai = format!(
        r#"let s = suite("r");
        s.test("codes", |cx| {{
            assert_eq(cx.totp("{SECRET}", #{{ digits: 8, time: 59 }}), "94287082", "code");
            assert_eq(cx.totp("{SECRET}").len(), 6, "default length");
            assert_eq(cx.totp_uri("otpauth://totp/a?secret={SECRET}").len(), 6, "uri");
        }});
        s.test("leak", |cx| {{ cx.totp("{SECRET}"); throw "secret was {SECRET}"; }});
        s"#
    );
    let js = format!(
        r#"const s = suite("j");
        s.test("codes", (cx) => {{
            assertEq(cx.totp("{SECRET}", {{ digits: 8, time: 59 }}), "94287082", "code");
            assertEq(cx.totp("{SECRET}").length, 6, "default length");
            assertEq(cx.totpUri("otpauth://totp/a?secret={SECRET}").length, 6, "uri");
        }});
        s.test("leak", (cx) => {{ cx.totp("{SECRET}"); throw new Error("secret was {SECRET}"); }});
        s"#
    );
    let dir = std::path::Path::new(".");
    let mut suites = rhai_suites(&rhai, dir).unwrap();
    suites.extend(apitest::script::js::load_str(&js, dir, 1).unwrap());

    for s in suites {
        let report = run_suite(&s, &RunConfig::new("http://127.0.0.1:9").quiet(true)).await;
        assert!(
            matches!(report.tests[0].outcome, Outcome::Passed),
            "{report:?}"
        );
        let Outcome::Failed { message, .. } = &report.tests[1].outcome else {
            panic!("{}: expected a failure", s.name)
        };
        assert!(message.contains("secret was ***"), "{message}");
    }
}
