// Fails on purpose: the action must pass apitest's exit code on.
let s = suite("action-fail");
s.test("missing file is served", |cx| {
    cx.http("GET", "/missing.txt").expect(200);
});
s
