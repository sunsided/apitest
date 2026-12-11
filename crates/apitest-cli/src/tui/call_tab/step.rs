//! `S` on the Call tab: a call written into a suite file as a new test with
//! the call as its one step, in the file's language (Rhai, JavaScript or
//! Gherkin).
//!
//! The step is a raw request to the call's service, as the actor by name,
//! expecting the status the call got. No resolved secret is written: the
//! actor's credentials stay in the configuration, and a form that holds a
//! credential (a header or query value by its name, judged as
//! `apitest call` judges what it hides, or anything the redactor masks) is
//! refused.

use std::io::Write as _;
use std::path::Path;

use anyhow::{Context as _, Result, bail};
use serde_json::{Map, Value};

use apitest::Redactor;
use apitest::call::path_query;
use apitest::call::summary::is_sensitive;

use super::send::Request;

/// The suite file languages a step can be written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Lang {
    /// A `.rhai` file.
    Rhai,
    /// A `.js` or `.mjs` file.
    Js,
    /// A `.feature` file.
    Gherkin,
}

impl Lang {
    /// The language of the file at `path`, by its extension.
    pub(crate) fn of(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()? {
            "rhai" => Some(Self::Rhai),
            "js" | "mjs" => Some(Self::Js),
            "feature" => Some(Self::Gherkin),
            _ => None,
        }
    }
}

/// Adds `req`, which got `status`, as a test of suite `suite` to the file
/// at `path`. `bound` says whether its actor, if any, is bound to the
/// call's service, as a Gherkin step needs. Returns the test's name.
///
/// # Errors
///
/// Fails, writing nothing, when `req` holds a credential (see
/// [`refuse_secrets`]), the file's language is not one of [`Lang`], the
/// file can't be read or written, or the suite or the place for the test
/// can't be found in it.
pub(crate) fn save(
    path: &Path,
    suite: &str,
    req: &Request,
    status: u16,
    bound: bool,
    redactor: &Redactor,
) -> Result<String> {
    refuse_secrets(req, redactor)?;
    let Some(lang) = Lang::of(path) else {
        bail!("{} is not a .rhai, .js or .feature file", path.display());
    };
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let name = unique_name(&text, &format!("{} {}", req.method, req.path));
    let added = add(lang, &text, suite, &name, req, (status, bound))?;
    replace(path, added.as_bytes()).with_context(|| format!("writing {}", path.display()))?;
    Ok(name)
}

/// Replaces the file at `path` with `bytes`, through a synced temporary
/// file in its directory renamed over it, on Unix and Windows alike: a
/// crash or a full disk leaves the old file whole, and a watcher never
/// reads it half-written. The file keeps its permissions, and a symlink
/// stays a symlink. A temporary file left by a failure is removed.
///
/// # Errors
///
/// Fails, writing nothing, when the file can't be opened for writing, as
/// `fs::write` would; else when the file can't be resolved, or the
/// temporary file can't be written or renamed over it.
fn replace(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    // The rename replaces the link's target, not the link.
    let path = std::fs::canonicalize(path)?;
    // The rename only needs a writable directory, so it would replace a file
    // that writing it never could; opening without truncating checks first.
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .map_err(|e| {
            std::io::Error::new(e.kind(), format!("{} is not writable: {e}", path.display()))
        })?;
    let perms = std::fs::metadata(&path)?.permissions();
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().set_permissions(perms)?;
    tmp.as_file().sync_all()?;
    tmp.persist(&path).map_err(|e| e.error)?;
    // Makes the rename itself durable; a platform that refuses to sync a
    // directory still has the file replaced whole, so its error is ignored.
    #[cfg(unix)]
    let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
    Ok(())
}

/// Refuses a request that would write a credential into a suite file: a
/// header or query parameter (also one written in the path) whose name
/// [`is_sensitive`] takes for a credential's (the test `apitest call` hides
/// names by, which errs towards hiding), or a method, path, header, query
/// or body the redactor masks.
///
/// # Errors
///
/// Names the part that holds it, never its value.
pub(crate) fn refuse_secrets(req: &Request, redactor: &Redactor) -> Result<()> {
    let masked = |s: &str| redactor.redact(s) != s;
    let pairs = req.headers.iter().map(|h| ("header", h));
    let inline = path_query(&req.path);
    let query = req.query.iter().chain(&inline);
    let pairs = pairs.chain(query.map(|q| ("query parameter", q)));
    for (kind, (k, v)) in pairs {
        if is_sensitive(k) || masked(k) || masked(v) {
            // A name the redactor masks is named by its value's absence.
            let name = if masked(k) {
                String::new()
            } else {
                format!(" '{k}'")
            };
            bail!(
                "not saved: a {kind}{name} holds a credential; send it as an actor, \
                 whose credentials stay in apitest.nova"
            );
        }
    }

    for (part, text) in [
        ("method", &req.method),
        ("path", &req.path),
        ("body", &req.body),
    ] {
        if masked(text) {
            bail!("not saved: the {part} holds a secret");
        }
    }

    Ok(())
}

/// `name`, or with ` #2`, ` #3`, … if `text` already quotes it.
fn unique_name(text: &str, name: &str) -> String {
    let taken = |n: &str| text.contains(&quote(n)) || text.contains(&format!("Scenario: {n}\n"));
    let mut n = name.to_string();
    for i in 2.. {
        if !taken(&n) {
            break;
        }
        n = format!("{name} #{i}");
    }
    n
}

/// `text` with test `name` of `req` added to suite `suite`, expecting
/// `status`; `bound` as for [`save`].
///
/// # Errors
///
/// Fails when the suite or the place for the test is not found, or as
/// [`gherkin`] does.
fn add(
    lang: Lang,
    text: &str,
    suite: &str,
    name: &str,
    req: &Request,
    (status, bound): (u16, bool),
) -> Result<String> {
    let opts = options(req, lang == Lang::Gherkin)?;
    Ok(match lang {
        Lang::Rhai => {
            let var = suite_var(text, suite, &["let"])?;
            insert_before_result(text, &rhai(&var, name, req, &opts, status))?
        }
        Lang::Js => {
            let var = suite_var(text, suite, &["const", "let", "var"])?;
            append(text, &js(&var, name, req, &opts, status))
        }
        Lang::Gherkin => append(text, &gherkin(name, req, &opts, status, bound)?),
    })
}

/// The request options of `req`: service, actor, query, headers and the
/// JSON body; in Gherkin, where the actor is declared in a step and
/// decides the service, without both.
///
/// # Errors
///
/// Fails when the body is not JSON.
fn options(req: &Request, gherkin: bool) -> Result<Map<String, Value>> {
    let pairs = |p: &[(String, String)]| -> Value {
        let m = p.iter().map(|(k, v)| (k.clone(), Value::String(v.clone())));
        Value::Object(m.collect())
    };
    let mut o = Map::new();
    if !gherkin {
        o.insert("service".into(), Value::String(req.service.clone()));
    }

    if let (Some(a), false) = (&req.actor, gherkin) {
        o.insert("as".into(), Value::String(a.clone()));
    }

    if !req.query.is_empty() {
        o.insert("query".into(), pairs(&req.query));
    }

    if !req.headers.is_empty() {
        o.insert("headers".into(), pairs(&req.headers));
    }

    if !req.body.trim().is_empty() {
        let json = serde_json::from_str(&req.body).context("the body is not valid JSON")?;
        o.insert("json".into(), json);
    }

    Ok(o)
}

/// `s` as a double-quoted string literal, valid in Rhai, JavaScript and
/// JSON.
fn quote(s: &str) -> String {
    Value::String(s.to_string()).to_string()
}

/// The variable that holds suite `suite` in a script: `s` from
/// `let s = suite("name")`, with one of `keywords` in front.
///
/// # Errors
///
/// Fails when no such line is found.
fn suite_var(text: &str, suite: &str, keywords: &[&str]) -> Result<String> {
    let calls = [
        format!("suite({})", quote(suite)),
        format!("suite('{suite}')"),
    ];
    for line in text.lines() {
        let Some((left, right)) = line.split_once('=') else {
            continue;
        };
        if !calls
            .iter()
            .any(|c| right.trim_start().starts_with(c.as_str()))
        {
            continue;
        }

        let mut words = left.split_whitespace();
        if let (Some(k), Some(var), None) = (words.next(), words.next(), words.next())
            && keywords.contains(&k)
        {
            return Ok(var.to_string());
        }
    }

    bail!(
        "not saved: found no `{} s = suite({})` in the file",
        keywords[0],
        quote(suite)
    )
}

/// A Rhai test: `s.test(name, |cx| { step(name, || { cx.http(..) }) })`.
fn rhai(var: &str, name: &str, req: &Request, opts: &Map<String, Value>, status: u16) -> String {
    let (name, method, path) = (quote(name), quote(&req.method), quote(&req.path));
    let opts = rhai_value(&Value::Object(opts.clone()));
    format!(
        "{var}.test({name}, |cx| {{\n    step({name}, || {{\n        \
         cx.http({method}, {path}, {opts}).expect({status});\n    }});\n}});\n"
    )
}

/// `v` as a Rhai literal: object maps as `#{ "key": value }`, `null` as
/// `()`.
fn rhai_value(v: &Value) -> String {
    match v {
        Value::Null => "()".into(),
        Value::Array(a) => {
            let items: Vec<String> = a.iter().map(rhai_value).collect();
            format!("[{}]", items.join(", "))
        }
        Value::Object(m) => {
            let items: Vec<String> = m
                .iter()
                .map(|(k, v)| format!("{}: {}", quote(k), rhai_value(v)))
                .collect();
            format!("#{{ {} }}", items.join(", "))
        }
        scalar => scalar.to_string(),
    }
}

/// A JavaScript test: `s.test(name, (cx) => { cx.step(name, () => ..) })`.
fn js(var: &str, name: &str, req: &Request, opts: &Map<String, Value>, status: u16) -> String {
    let (name, method, path) = (quote(name), quote(&req.method), quote(&req.path));
    let opts = Value::Object(opts.clone());
    format!(
        "{var}.test({name}, (cx) => {{\n  cx.step({name}, () => {{\n    \
         cx.http({method}, {path}, {opts}).expect({status});\n  }});\n}});\n"
    )
}

/// A Gherkin scenario: the actor (configured, or anonymous on the
/// service), then the request with its options as a JSON docstring. The
/// actor decides where a Gherkin request goes, so a configured one must be
/// `bound` to the call's service.
///
/// # Errors
///
/// Fails on a method the step library doesn't send, an actor bound to no
/// service, or on a `"` in the path or the names, which a quoted step
/// argument can't hold.
fn gherkin(
    name: &str,
    req: &Request,
    opts: &Map<String, Value>,
    status: u16,
    bound: bool,
) -> Result<String> {
    const METHODS: [&str; 7] = ["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];
    if !METHODS.contains(&req.method.as_str()) {
        bail!("not saved: Gherkin steps send only {}", METHODS.join(", "));
    }

    let quoted = [
        req.path.as_str(),
        &req.service,
        name,
        req.actor.as_deref().unwrap_or(""),
    ];
    if quoted.iter().any(|s| s.contains(['"', '\n'])) {
        bail!("not saved: a Gherkin step can't quote a '\"' or a line break");
    }

    let actor = match &req.actor {
        Some(a) if !bound => bail!(
            "not saved: actor '{a}' is bound to no service, and a Gherkin step sends to its actor's"
        ),
        Some(a) => format!("Given \"caller\" is the configured actor \"{a}\""),
        None => format!(
            "Given \"caller\" is an anonymous actor on \"{}\"",
            req.service
        ),
    };
    let opts = serde_json::to_string_pretty(&Value::Object(opts.clone()))?;
    let opts: String = opts.lines().flat_map(|l| ["      ", l, "\n"]).collect();
    Ok(format!(
        "\n  Scenario: {name}\n    {actor}\n    When \"caller\" sends {} \"{}\" expecting {status} \
         with options:\n      \"\"\"json\n{opts}      \"\"\"\n",
        req.method, req.path
    ))
}

/// `text` and `added`, on a line of its own after a blank one.
fn append(text: &str, added: &str) -> String {
    let text = text.trim_end();
    format!("{text}\n\n{}", added.trim_start_matches('\n'))
}

/// `text` with `added` before its last line that is the script's result:
/// a variable (`s`) or an array of them (`[a, b]`), as a Rhai suite file
/// must end.
///
/// # Errors
///
/// Fails when the file doesn't end that way.
fn insert_before_result(text: &str, added: &str) -> Result<String> {
    let is_result = |l: &str| {
        let l = l.trim().trim_end_matches(';');
        let ident = !l.is_empty() && l.chars().all(|c| c.is_alphanumeric() || c == '_');
        ident || (l.starts_with('[') && l.ends_with(']'))
    };
    let lines: Vec<&str> = text.lines().collect();
    let last = lines
        .iter()
        .rposition(|l| !l.trim().is_empty() && !l.trim_start().starts_with("//"));
    let Some(at) = last.filter(|&i| is_result(lines[i])) else {
        bail!("not saved: the file doesn't end with its suite (`s` or `[a, b]`)");
    };

    let (before, after) = lines.split_at(at);
    let before = before.join("\n");
    Ok(format!(
        "{}\n\n{added}\n{}\n",
        before.trim_end(),
        after.join("\n")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A call of `admin` to `GET /echo?page=2` on `hub` with a header and
    /// a body.
    fn req() -> Request {
        Request {
            service: "hub".into(),
            actor: Some("admin".into()),
            op: None,
            method: "GET".into(),
            path: "/echo".into(),
            query: vec![("page".into(), "2".into())],
            headers: vec![("X-Tenant".into(), "4\"2".into())],
            body: "{\"n\": [1, null]}".into(),
        }
    }

    #[test]
    fn rhai_tests_go_before_the_result() {
        let text = "let s = suite(\"api\");\n\ns.test(\"GET /echo\", |cx| {});\n\ns\n// end\n";
        let out = add(Lang::Rhai, text, "api", "GET /echo #2", &req(), (200, true)).unwrap();
        assert_eq!(
            out,
            "let s = suite(\"api\");\n\ns.test(\"GET /echo\", |cx| {});\n\n\
             s.test(\"GET /echo #2\", |cx| {\n    step(\"GET /echo #2\", || {\n        \
             cx.http(\"GET\", \"/echo\", #{ \"as\": \"admin\", \"headers\": #{ \"X-Tenant\": \"4\\\"2\" }, \
             \"json\": #{ \"n\": [1, ()] }, \"query\": #{ \"page\": \"2\" }, \"service\": \"hub\" }).expect(200);\n    \
             });\n});\n\ns\n// end\n"
        );
        assert_eq!(unique_name(text, "GET /echo"), "GET /echo #2");

        let e = add(
            Lang::Rhai,
            "let s = suite(\"api\");\ns.test();\n",
            "api",
            "n",
            &req(),
            (200, true),
        );
        assert!(
            e.unwrap_err()
                .to_string()
                .contains("doesn't end with its suite")
        );
        let e = add(Lang::Rhai, text, "other", "n", &req(), (200, true));
        assert!(e.unwrap_err().to_string().contains("suite(\"other\")"));
    }

    #[test]
    fn js_and_gherkin_append() {
        let text = "const b = suite('api');\n";
        let out = add(Lang::Js, text, "api", "n", &req(), (201, true)).unwrap();
        assert!(
            out.starts_with(
                "const b = suite('api');\n\nb.test(\"n\", (cx) => {\n  cx.step(\"n\", () => {\n"
            ),
            "{out}"
        );
        assert!(out.contains(".expect(201);"), "{out}");

        let mut anon = req();
        anon.actor = None;
        anon.headers.clear();
        let out = add(
            Lang::Gherkin,
            "Feature: f\n",
            "f",
            "GET /echo",
            &anon,
            (200, true),
        )
        .unwrap();
        assert_eq!(
            out,
            "Feature: f\n\n  Scenario: GET /echo\n    Given \"caller\" is an anonymous actor on \"hub\"\n    \
             When \"caller\" sends GET \"/echo\" expecting 200 with options:\n      \"\"\"json\n      {\n        \
             \"json\": {\n          \"n\": [\n            1,\n            null\n          ]\n        },\n        \
             \"query\": {\n          \"page\": \"2\"\n        }\n      }\n      \"\"\"\n"
        );
        assert_eq!(unique_name(&out, "GET /echo"), "GET /echo #2");

        let e = gherkin(
            "n",
            &Request {
                method: "TRACE".into(),
                ..req()
            },
            &Map::new(),
            200,
            true,
        );
        assert!(e.unwrap_err().to_string().contains("only GET"));
        let e = gherkin(
            "n",
            &Request {
                path: "/\"".into(),
                ..req()
            },
            &Map::new(),
            200,
            true,
        );
        assert!(e.unwrap_err().to_string().contains("can't quote"));
        let e = gherkin("n", &req(), &Map::new(), 200, false);
        assert!(e.unwrap_err().to_string().contains("bound to no service"));
        assert_eq!(Lang::of(Path::new("a.txt")), None);
    }

    /// Credentials are refused by their name or because the redactor knows
    /// them; the message never quotes them.
    #[test]
    fn credentials_are_never_written() {
        let r = Redactor::default();
        r.secret("sec-ret-99");
        let refused = |req: Request| refuse_secrets(&req, &r).unwrap_err().to_string();
        let auth = Request {
            headers: vec![("Authorization".into(), "Bearer abc".into())],
            ..req()
        };
        assert!(refused(auth).contains("a header 'Authorization' holds"));
        let query = Request {
            query: vec![("access_token".into(), "abc".into())],
            ..req()
        };
        assert!(refused(query).contains("a query parameter 'access_token' holds"));
        let inline = Request {
            path: "/x?api_key=abc".into(),
            ..req()
        };
        assert!(refused(inline).contains("a query parameter 'api_key' holds"));
        let header = Request {
            headers: vec![("X-Note".into(), "sec-ret-99".into())],
            ..req()
        };
        assert!(refused(header).contains("'X-Note'"));
        for (part, req) in [
            (
                "body",
                Request {
                    body: "{\"pw\": \"sec-ret-99\"}".into(),
                    ..req()
                },
            ),
            (
                "path",
                Request {
                    path: "/u/sec-ret-99".into(),
                    ..req()
                },
            ),
        ] {
            let e = refused(req);
            assert!(e.contains(part) && !e.contains("sec-ret"), "{e}");
        }
        refuse_secrets(&req(), &r).unwrap();
    }

    /// A name is judged as `apitest call` judges what it hides: any
    /// credential-like name is refused as a header and as a query
    /// parameter, idempotency keys included; a name the redactor masks is
    /// not quoted.
    #[test]
    fn names_are_judged_as_call_hides_them() {
        let r = Redactor::default();
        let refused = |req: Request| refuse_secrets(&req, &r).unwrap_err().to_string();
        for name in [
            "apikey",
            "X-ApiKey",
            "clientkey",
            "token",
            "X-Amz-Signature",
            "sig",
            "Idempotency-Key",
        ] {
            let header = Request {
                headers: vec![(name.into(), "v-123".into())],
                ..req()
            };
            let e = refused(header);
            assert!(e.contains(&format!("a header '{name}' holds")), "{e}");
            let query = Request {
                query: vec![(name.into(), "v-123".into())],
                ..req()
            };
            let e = refused(query);
            assert!(
                e.contains(&format!("a query parameter '{name}' holds")),
                "{e}"
            );
        }

        r.pattern("cust-[0-9]+").unwrap();
        let named = Request {
            headers: vec![("cust-42".into(), "v".into())],
            ..req()
        };
        let e = refused(named);
        assert!(e.contains("a header holds") && !e.contains("cust"), "{e}");

        let plain = Request {
            query: vec![("page".into(), "2".into())],
            headers: vec![("X-Tenant".into(), "42".into())],
            ..req()
        };
        refuse_secrets(&plain, &r).unwrap();
    }

    /// A save replaces the file with the step added, keeps its permissions
    /// and leaves no temporary file behind.
    #[test]
    fn save_replaces_the_file_whole_and_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("suite.rhai");
        std::fs::write(&path, "let s = suite(\"api\");\n\ns\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            // Neither a temporary file's 0600 nor the usual 0644.
            let perms = std::fs::Permissions::from_mode(0o640);
            std::fs::set_permissions(&path, perms).unwrap();
        }

        let name = save(&path, "api", &req(), 200, true, &Redactor::default()).unwrap();

        assert_eq!(name, "GET /echo");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("s.test(\"GET /echo\""), "{text}");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["suite.rhai"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o640);
        }
    }

    /// A save through a symlink writes its target and keeps the link.
    #[cfg(unix)]
    #[test]
    fn save_writes_through_a_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("suite.rhai");
        let link = dir.path().join("link.rhai");
        std::fs::write(&target, "let s = suite(\"api\");\n\ns\n").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        save(&link, "api", &req(), 200, true, &Redactor::default()).unwrap();

        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        let text = std::fs::read_to_string(&target).unwrap();
        assert!(text.contains("s.test(\"GET /echo\""), "{text}");
    }

    /// A read-only suite file is refused and left as it was, with no
    /// temporary file behind.
    #[test]
    fn save_refuses_a_read_only_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("suite.rhai");
        let text = "let s = suite(\"api\");\n\ns\n";
        std::fs::write(&path, text).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&path, perms).unwrap();
        if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
            return; // Root ignores the mode bits.
        }

        let e = save(&path, "api", &req(), 200, true, &Redactor::default()).unwrap_err();

        assert!(format!("{e:#}").contains("is not writable"), "{e:#}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["suite.rhai"]);
    }

    /// A save that fails in a read-only directory leaves the file as it was
    /// and no temporary file behind.
    #[cfg(unix)]
    #[test]
    fn a_failed_save_leaves_the_file_untouched() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("suite.rhai");
        let text = "let s = suite(\"api\");\n\ns\n";
        std::fs::write(&path, text).unwrap();
        let mode = |m| std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(m));
        mode(0o500).unwrap();
        if std::fs::File::create(dir.path().join("probe")).is_ok() {
            mode(0o700).unwrap();
            return; // Root ignores the mode bits.
        }

        let saved = save(&path, "api", &req(), 200, true, &Redactor::default());
        mode(0o700).unwrap();

        assert!(saved.is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["suite.rhai"]);
    }
}
