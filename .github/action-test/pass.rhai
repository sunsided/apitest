// Passes against `python -m http.server` serving www/.
let s = suite("action-pass");
s.test("static file is served", |cx| {
    cx.http("GET", "/health.txt").expect(200);
});
s
