//! The Rhai language semantics the codemode dialect card teaches, pinned as
//! assertions so a `rhai` bump cannot change them silently.
//!
//! `tests/doc.rs` runs every *fenced* example in the dialect card and the
//! built-in skill; a prose claim ("`trim` returns `()`") cannot be executed, so
//! it is pinned here instead. Everything about *this crate's* engine — tool
//! calls, limits, cancellation, console capture, the store — lives in
//! `tests/script.rs` and the unit tests, not here.
//!
//! What the spike that produced these pins turned up, none of which the design
//! assumed:
//!
//! - `call`, `eval`, `curry`, `spawn`, `type`, `switch`, `throw`, `in`, ... are
//!   reserved words, so a tool by one of those names needs a mangled callable
//!   name; a `-` in a name does not even fail to parse, it parses as arithmetic.
//! - A tool call registered the naive way is *not* elided or folded by the
//!   optimizer at any level, but the naive metadata (pure, cacheable) is the
//!   opposite of what a tool call is, so the marking stays.
//! - `on_progress` cannot raise: returning a value stops the script with
//!   `ErrorTerminated`, which `Engine::eval` does *not* map to a value (unlike
//!   the built-in `exit`, which it does). The abort is the host's to report.
//! - Property access on a map is a key lookup, so `m.len` is `()` and
//!   `m.len()` is the length -- a silent `()` where JavaScript would be a
//!   number or a throw.
//! - String and array methods do not agree with each other, or with
//!   JavaScript: `trim`/`replace`/`truncate`/`remove`/`clear` and array
//!   `push`/`sort`/`reverse` mutate in place and return `()`, while
//!   `to_upper`/`split`/`sub_string`/`index_of`/`map`/`extract` return a new
//!   value. A map is not iterable at all -- `.keys()` first -- and a string has
//!   no `to_int`.
//! - Applying the wrong operator is not an error: `"a" - "b"` is `"a"`.
//! - `try`/`catch` is a statement whose value is always `()`, so a fallback has
//!   to be assigned to a variable declared before it. `throw` is a statement
//!   too and cannot appear in an expression.
//! - Not every runtime error carries a position: a data race raised at the
//!   native-call boundary has none, while a missing function does.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};

use rhai::{Dynamic, Engine, EvalAltResult, FuncRegistration, Module, OptimizationLevel};
use serde_json::{Value, json};

use shuvarie_codemode::to_runtime_error;

/// A module-level variable (`ALL_TOOLS`, `models`) is readable as
/// `module::NAME` from the script.
#[test]
fn module_variables_are_readable_qualified() {
    let mut meta = Module::new();
    meta.set_var(
        "ALL_TOOLS",
        Dynamic::from_array(vec![Dynamic::from("read_file")]),
    );

    let mut engine = Engine::new();
    engine.register_static_module("meta", meta.into());

    assert_eq!(engine.eval::<i64>("meta::ALL_TOOLS.len").unwrap(), 1);
    assert_eq!(
        engine.eval::<String>(r#"meta::ALL_TOOLS[0]"#).unwrap(),
        "read_file"
    );
}

/// `import` resolves nothing: the design's capability story is that a script
/// cannot pull in code of its own choosing.
#[test]
fn import_resolves_nothing() {
    let engine = Engine::new();
    let err = engine
        .eval::<Dynamic>(r#"import "other" as other; 1"#)
        .unwrap_err();
    assert!(
        matches!(*err, EvalAltResult::ErrorModuleNotFound(..)),
        "unexpected error: {err}"
    );
}

/// A tool call must be registered **impure and volatile**, and must run exactly
/// once per evaluation: never at compile time (that would fire the call outside
/// the turn's permission flow), never elided as an unused effect, never folded
/// or reused for a second evaluation.
///
/// Rhai 1.28 does none of those even for a naively registered function, so this
/// test would pass without the marking. It asserts the guarantee we rely on
/// rather than Rhai's current optimizer: the naive metadata (pure, cacheable)
/// is the opposite of what a tool call is, so it stays marked.
#[test]
fn tool_calls_run_exactly_once_per_evaluation() {
    for level in [
        OptimizationLevel::None,
        OptimizationLevel::Simple,
        OptimizationLevel::Full,
    ] {
        let calls = Arc::new(AtomicU64::new(0));
        let mut module = Module::new();
        let counter = Arc::clone(&calls);
        let _ = FuncRegistration::new("double")
            .in_internal_namespace()
            .with_purity(false)
            .with_volatility(true)
            .set_into_module(&mut module, move |x: i64| {
                counter.fetch_add(1, Ordering::Relaxed);
                Ok::<_, Box<EvalAltResult>>(x * 2)
            });

        let mut engine = Engine::new();
        engine.set_optimization_level(level);
        engine.register_static_module("tools", module.into());

        let ast = engine.compile("tools::double(41) + 1").unwrap();
        assert_eq!(
            calls.load(Ordering::Relaxed),
            0,
            "{level:?}: ran at compile"
        );

        assert_eq!(engine.eval_ast::<i64>(&ast).unwrap(), 83);
        assert_eq!(engine.eval_ast::<i64>(&ast).unwrap(), 83);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            2,
            "{level:?}: a call was cached, elided or folded"
        );

        // An unused call is still an effect.
        engine.eval::<i64>("tools::double(1); 0").unwrap();
        assert_eq!(
            calls.load(Ordering::Relaxed),
            3,
            "{level:?}: an unused call was elided"
        );
    }
}

/// The Rhai footguns the dialect card has to teach, asserted as they actually
/// behave, so the prose cannot drift from the interpreter.
#[test]
fn footguns_the_dialect_card_must_teach() {
    let engine = Engine::new();

    // Integer arithmetic stays integer; division by zero is an error.
    assert_eq!(engine.eval::<i64>("7 / 2").unwrap(), 3);
    assert_eq!(engine.eval::<i64>("7 % 2").unwrap(), 1);
    assert!(engine.eval::<i64>("1 / 0").is_err());

    // Property access on a map is a key lookup, so a missing key is `()`
    // -- silently, and the same for `.missing`, `["missing"]`, and `.get(..)`.
    assert!(
        engine
            .eval::<Dynamic>(r#"let m = #{ a: 1 }; m.missing"#)
            .unwrap()
            .is_unit()
    );
    assert!(
        engine
            .eval::<Dynamic>(r#"let m = #{ a: 1 }; m["missing"]"#)
            .unwrap()
            .is_unit()
    );
    assert!(
        engine
            .eval::<Dynamic>(r#"let m = #{ a: 1 }; m.get("missing")"#)
            .unwrap()
            .is_unit()
    );
    // ... which makes `len` a trap: the property form is a key lookup.
    assert!(
        engine
            .eval::<Dynamic>("let m = #{ a: 1 }; m.len")
            .unwrap()
            .is_unit()
    );
    assert_eq!(engine.eval::<i64>("let m = #{ a: 1 }; m.len()").unwrap(), 1);
    // On an array both forms are the length.
    assert_eq!(engine.eval::<i64>("[1, 2].len").unwrap(), 2);
    assert_eq!(engine.eval::<i64>("[1, 2].len()").unwrap(), 2);

    // There is no ternary, no truthiness, and no `let _`.
    assert!(engine.eval::<i64>("true ? 1 : 2").is_err());
    assert!(engine.eval::<i64>("if () { 1 } else { 2 }").is_err());
    assert!(engine.compile("let _ = 1;").is_err());
    // `()` is only equatable, not falsy.
    assert!(engine.eval::<bool>("() == ()").unwrap());
    assert!(engine.eval::<bool>("!()").is_err());

    // A wrong operator is silently a no-op rather than an error.
    assert_eq!(engine.eval::<String>(r#""a" - "b""#).unwrap(), "a");
    // ... but `+` does convert, string on either side.
    assert_eq!(engine.eval::<String>(r#""x" + 1"#).unwrap(), "x1");
    assert_eq!(engine.eval::<String>(r#"1 + "x""#).unwrap(), "1x");
    assert_eq!(engine.eval::<String>(r#"`x` + ()"#).unwrap(), "x");

    // What replaces them: `if` as an expression, `switch`, backticks,
    // `to_string`, `try`/`catch`, and the array/map helpers.
    assert_eq!(engine.eval::<i64>("if true { 1 } else { 2 }").unwrap(), 1);
    assert_eq!(
        engine
            .eval::<String>(r#"let x = 2; switch x { 1 => "one", 2 => "two", _ => "other" }"#)
            .unwrap(),
        "two"
    );
    assert_eq!(
        engine
            .eval::<String>(r#"let n = 41; `n is ${n + 1}`"#)
            .unwrap(),
        "n is 42"
    );
    assert_eq!(
        engine.eval::<String>(r#"41.to_string() + "x""#).unwrap(),
        "41x"
    );

    // `try`/`catch` is a **statement** whose value is always `()`, and `throw`
    // is a statement too, so the recoverable-error idiom is a pre-declared
    // variable that both arms assign to.
    assert!(
        engine
            .eval::<Dynamic>(r#"try { throw "boom"; } catch (e) { "caught" }"#)
            .unwrap()
            .is_unit()
    );
    assert!(engine.eval::<Dynamic>(r#"let v = throw "boom";"#).is_err());
    assert_eq!(
        engine
            .eval::<String>(
                r#"
                fn risky() { throw "boom"; }
                let out = "unset";
                try { out = risky(); } catch (e) { out = `fell back: ${e}`; }
                out
                "#
            )
            .unwrap(),
        "fell back: boom"
    );
    assert_eq!(
        engine
            .eval::<i64>(r#"[1, 2, 3].filter(|x| x > 1).len"#)
            .unwrap(),
        2
    );
    assert_eq!(
        engine
            .eval::<Dynamic>(r#"[1, 2, 3].map(|x| x * 2)"#)
            .unwrap()
            .to_string(),
        "[2, 4, 6]"
    );
    assert_eq!(
        engine.eval::<String>(r#""a,b".split(",")[1]"#).unwrap(),
        "b"
    );
    assert_eq!(
        engine
            .eval::<i64>(
                "let hits = [#{ n: 1 }, #{ n: 2 }]; let total = 0; for h in hits { total += h.n; } total"
            )
            .unwrap(),
        3
    );
    assert_eq!(engine.eval::<String>("type_of([])").unwrap(), "array");
    assert_eq!(engine.eval::<String>("type_of(#{})").unwrap(), "map");
    assert_eq!(engine.eval::<String>("type_of(())").unwrap(), "()");
}

/// The bridge, in miniature: a tool call is a registered closure that sends a
/// request and **blocks** on the reply while the host performs the real call on
/// another thread. Nothing Rhai-aware crosses the channel -- only JSON.
#[test]
fn tool_calls_block_on_a_reply_across_threads() {
    let (request_tx, request_rx) = mpsc::channel::<(String, Value, mpsc::Sender<Value>)>();

    // The host side: one thread standing in for the async task that performs
    // the real `Tool::call`.
    let host = std::thread::spawn(move || {
        let mut calls = Vec::new();
        while let Ok((name, args, reply)) = request_rx.recv() {
            calls.push(name.clone());
            let _ = reply.send(json!({ "tool": name, "args": args }));
        }
        calls
    });

    let mut tools = Module::new();
    let _ = FuncRegistration::new("invoke")
        .in_internal_namespace()
        .with_purity(false)
        .with_volatility(true)
        .set_into_module(
            &mut tools,
            move |name: rhai::ImmutableString, args: Dynamic| {
                let args = rhai::serde::from_dynamic::<Value>(&args).map_err(to_runtime_error)?;
                let (reply_tx, reply_rx) = mpsc::channel();
                request_tx
                    .send((name.to_string(), args, reply_tx))
                    .map_err(to_runtime_error)?;
                let reply = reply_rx.recv().map_err(to_runtime_error)?;
                rhai::serde::to_dynamic(reply)
            },
        );

    let mut engine = Engine::new();
    engine.register_static_module("tools", tools.into());

    let value = engine
        .eval::<Dynamic>(
            r#"
            let a = tools::invoke("read_file", #{ path: "src/main.rs" });
            let b = tools::invoke("grep", #{ pattern: a.tool });
            b
            "#,
        )
        .unwrap();

    assert_eq!(
        rhai::serde::from_dynamic::<Value>(&value).unwrap(),
        json!({ "tool": "grep", "args": { "pattern": "read_file" } })
    );

    drop(engine);
    assert_eq!(host.join().unwrap(), vec!["read_file", "grep"]);
}

/// The async half of the bridge: the script runs on a dedicated, non-runtime
/// thread, so it may block on a tokio oneshot; the async side sends the reply
/// and receives the script's own result back the same way.
#[tokio::test]
async fn tokio_oneshot_bridges_a_blocked_script_thread() {
    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel::<Value>();
    let (result_tx, result_rx) = tokio::sync::oneshot::channel::<Value>();

    let script = std::thread::spawn(move || {
        let reply = reply_rx.blocking_recv().expect("host replied");
        result_tx.send(reply).ok();
    });

    reply_tx.send(json!({ "answer": 42 })).unwrap();
    assert_eq!(result_rx.await.unwrap(), json!({ "answer": 42 }));
    script.join().unwrap();
}

/// A script closure reaches the host as a `FnPtr` and can be called back
/// through the native call context -- the hook a later `wait_all` fan-out
/// needs, and the reason `no_closure` must stay off.
#[test]
fn fn_ptr_callbacks_cross_both_ways() {
    let mut engine = Engine::new();
    engine.register_fn(
        "apply",
        |ctx: rhai::NativeCallContext, f: rhai::FnPtr, x: i64| {
            f.call_within_context::<i64>(&ctx, (x,))
        },
    );

    // Script-defined functions and capturing closures both survive the trip.
    assert_eq!(
        engine
            .eval::<i64>("fn double(x) { x * 2 } apply(|n| double(n) + 1, 20)")
            .unwrap(),
        41
    );
    assert_eq!(
        engine
            .eval::<i64>("let base = 40; apply(|n| base + n, 2)")
            .unwrap(),
        42
    );
}

/// A script's value as JSON, so every kind of assertion reads the same way.
fn eval(engine: &Engine, script: &str) -> Value {
    let value = engine.eval::<Dynamic>(script).unwrap();
    rhai::serde::from_dynamic::<Value>(&value).unwrap()
}

/// Which string, array, and map methods mutate their receiver and return `()`,
/// and which return a new value -- the fact the dialect card and the built-in
/// skill both teach, because a model fluent in JavaScript expects every method
/// to hand back a value.
///
/// Both documents' *fenced* examples are executed by `tests/doc.rs`, but a prose
/// list of method names is not, so the claims are pinned here: a Rhai bump that
/// flips one of these fails this test rather than quietly teaching the model a
/// call that returns `()` where it expected a string.
#[test]
fn mutating_methods_return_nothing_and_the_rest_return_a_value() {
    let engine = Engine::new();

    // Mutating: the receiver changes, and the call is worth nothing.
    assert_eq!(eval(&engine, r#"let s = "  x  "; s.trim(); s"#), json!("x"));
    assert_eq!(
        eval(&engine, r#"let s = "a-b"; s.replace("-", "_"); s"#),
        json!("a_b")
    );
    assert_eq!(
        eval(&engine, r#"let s = "abcd"; s.truncate(2); s"#),
        json!("ab")
    );
    assert_eq!(
        eval(&engine, r#"let s = "abcd"; s.remove("b"); s"#),
        json!("acd")
    );
    assert_eq!(eval(&engine, r#"let s = "abcd"; s.clear(); s"#), json!(""));
    assert_eq!(
        eval(&engine, r#"type_of(" abc ".trim())"#),
        json!("()"),
        "trim returns nothing, so it cannot be chained into `split`"
    );
    assert_eq!(
        eval(&engine, r#"let a = [1]; type_of(a.push(2))"#),
        json!("()")
    );
    assert_eq!(eval(&engine, r#"let a = [2, 1]; a.sort(); a[0]"#), json!(1));
    assert_eq!(
        eval(&engine, r#"let a = [1, 2]; a.reverse(); a[0]"#),
        json!(2)
    );

    // Returning: the receiver is untouched and the call yields the new value.
    assert_eq!(
        eval(
            &engine,
            r#"let s = "ab"; let u = s.to_upper(); `${s}/${u}`"#
        ),
        json!("ab/AB")
    );
    assert_eq!(
        eval(&engine, r#"type_of("a,b".split(","))"#),
        json!("array")
    );
    assert_eq!(eval(&engine, r#""abcd".sub_string(0, 2)"#), json!("ab"));
    assert_eq!(eval(&engine, r#""abc".index_of("b")"#), json!(1));
    assert_eq!(
        eval(&engine, r#"type_of([1, 2].map(|v| v + 1))"#),
        json!("array")
    );
    assert_eq!(eval(&engine, r#"[1, 2, 3].extract(0, 2).len"#), json!(2));

    // The ones the skill's table lists that are easy to guess wrong: `pad` and
    // `crop` mutate like `trim`, and `make_upper` is the mutating half of the
    // pair whose returning half is `to_upper`.
    assert_eq!(
        eval(&engine, r#"let s = "ab"; s.pad(4, "-"); s"#),
        json!("ab--")
    );
    assert_eq!(eval(&engine, r#"type_of("ab".pad(4, "-"))"#), json!("()"));
    // An empty padding string is a no-op rather than a hang (fixed in 1.28).
    assert_eq!(
        eval(&engine, r#"let s = "ab"; s.pad(4, ""); s"#),
        json!("ab")
    );
    // `append` mutates in place as the table says (fixed in 1.28).
    assert_eq!(
        eval(&engine, r#"let s = "ab"; s.append("cd"); s"#),
        json!("abcd")
    );
    assert_eq!(eval(&engine, r#"type_of("ab".append("cd"))"#), json!("()"));
    assert_eq!(
        eval(&engine, r#"let s = "hello"; s.crop(1); s"#),
        json!("ello")
    );
    assert_eq!(
        eval(&engine, r#"let s = "ab"; s.make_upper(); s"#),
        json!("AB")
    );
    assert_eq!(
        eval(&engine, r#"let a = [1, 2, 3, 4]; a.chop(2); a"#),
        json!([3, 4])
    );
    assert_eq!(
        eval(&engine, r#"let a = [1]; a.pad(3, 0); a"#),
        json!([1, 0, 0])
    );
    // `dedup` only collapses *consecutive* duplicates, as its name promises.
    assert_eq!(
        eval(&engine, r#"let a = [1, 1, 2, 1]; a.dedup(); a"#),
        json!([1, 2, 1])
    );
    // ...and the ones that hand back what they took.
    assert_eq!(eval(&engine, r#"let a = [1, 2]; a.pop()"#), json!(2));
    assert_eq!(eval(&engine, r#"let a = [1, 2]; a.shift()"#), json!(1));
    assert_eq!(eval(&engine, r#"let a = [1, 2]; a.remove(0)"#), json!(1));
}

/// Three habits that cost a live agent a rewrite each, pinned because the skill
/// teaches against them: a stored closure is not callable by name, a function
/// receives copies so mutating a parameter reaches nobody, and Rhai's borrow
/// checker turns "mutate a captured variable inside a closure" into a data-race
/// error rather than a silent wrong answer.
#[test]
fn closures_are_called_with_dot_call_and_functions_receive_copies() {
    let engine = Engine::new();

    // The call form: `.call(...)`, not `f(...)`.
    assert_eq!(eval(&engine, r#"let f = |x| x + 1; f.call(2)"#), json!(3));
    let err = engine
        .eval::<Dynamic>(r#"let f = |x| x + 1; f(2)"#)
        .unwrap_err();
    assert!(
        matches!(*err, EvalAltResult::ErrorFunctionNotFound(..)),
        "a variable holding a closure is not a callable name: {err}"
    );

    // Arguments are values: a map mutated inside a function stays mutated only
    // in there, which reads as "the map never got built" at the call site.
    assert_eq!(
        eval(
            &engine,
            r#"fn bump(m, k) { m[k] = 1; } let m = #{}; bump(m, "a"); m.len()"#
        ),
        json!(0)
    );

    // Building a map in a `for` loop is the idiom the skill recommends.
    assert_eq!(
        eval(
            &engine,
            r#"let m = #{}; for v in ["a", "b", "a"] { m[v] = 1; } m.len()"#
        ),
        json!(2)
    );
}

/// The catch-variable and one-ended-trim habits, pinned because the card and the
/// skill teach *against* them.
#[test]
fn a_catch_variable_must_be_named_and_one_ended_trims_do_not_exist() {
    let engine = Engine::new();

    // `catch (_)` is the natural JavaScript shorthand for "I do not need it".
    assert!(matches!(
        *engine.compile("try { } catch (_) { }").unwrap_err().0,
        rhai::ParseErrorType::VariableExpected
    ));
    // Naming it is what both documents show.
    assert!(engine.compile("try { } catch (err) { }").is_ok());

    for script in [
        r#"let s = "abc"; s.trim_end_matches("c")"#,
        r#"let s = "abc"; s.strip_suffix("c")"#,
        r#"let s = "abc"; s.trim_end()"#,
    ] {
        let err = engine.eval::<Dynamic>(script).unwrap_err();
        assert!(
            matches!(*err, EvalAltResult::ErrorFunctionNotFound(..)),
            "`{script}` should not resolve: {err}"
        );
    }

    // The replacements the documents give: `trim()` for both ends, `sub_string`
    // for one.
    assert_eq!(eval(&engine, r#"let s = "  x  "; s.trim(); s"#), json!("x"));
    assert_eq!(
        eval(&engine, r#"let s = "abc"; s.sub_string(0, s.len - 1)"#),
        json!("ab")
    );
}

/// The container accessors, which are inconsistent between arrays, strings and
/// maps -- and the reason the documents spell out `.len` versus `.len()`.
#[test]
fn container_accessors_are_not_uniform() {
    let engine = Engine::new();

    // Arrays and strings take both forms; a map only the method, because
    // property access on a map is a key lookup and a key could be called `len`.
    assert_eq!(eval(&engine, "[1, 2].len"), json!(2));
    assert_eq!(eval(&engine, "[1, 2].len()"), json!(2));
    assert_eq!(eval(&engine, r#""ab".len"#), json!(2));
    assert_eq!(eval(&engine, r#""ab".len()"#), json!(2));
    assert_eq!(eval(&engine, "#{ a: 1 }.len()"), json!(1));
    assert_eq!(
        eval(&engine, "type_of(#{ a: 1 }.len)"),
        json!("()"),
        "`m.len` is a missing key, not the length"
    );

    assert_eq!(eval(&engine, "[].is_empty"), json!(true));
    assert_eq!(eval(&engine, "type_of(#{ a: 1 }.keys())"), json!("array"));
    // `remove` hands back what it removed, unlike the string methods.
    assert_eq!(
        eval(
            &engine,
            r#"let m = #{ a: 1 }; let gone = m.remove("a"); gone"#
        ),
        json!(1)
    );
    // Keys iterate; the entries do not destructure.
    assert_eq!(
        eval(
            &engine,
            r#"let out = []; for k in #{ a: 1, b: 2 }.keys() { out.push(k); } out"#
        ),
        json!(["a", "b"])
    );
    let err = engine
        .eval::<Dynamic>("for (v, k) in #{ a: 1 } { }")
        .unwrap_err();
    assert!(
        matches!(*err, EvalAltResult::ErrorParsing(..)),
        "a map is not directly iterable: {err}"
    );
}

/// A string does not convert with `to_int` -- `.parse_int(10)` is the method.
/// Pinned because `to_int` is the name anyone would reach for, and the card used
/// to list it alongside `.to_string()`.
#[test]
fn a_string_has_no_to_int() {
    let engine = Engine::new();
    assert_eq!(eval(&engine, "(12).to_string()"), json!("12"));

    let err = engine.eval::<Dynamic>(r#""12".to_int()"#).unwrap_err();
    assert!(
        matches!(*err, EvalAltResult::ErrorFunctionNotFound(..)),
        "unexpected error: {err}"
    );
}

/// Whether a data race sits at the bottom of a chain of call frames.
fn innermost_is_data_race(error: &EvalAltResult) -> bool {
    match error {
        EvalAltResult::ErrorDataRace(..) => true,
        EvalAltResult::ErrorInFunctionCall(_, _, cause, ..) => innermost_is_data_race(cause),
        _ => false,
    }
}

/// A method call on a variable, whose own closure also touches that variable, is
/// a data race: the method's result holds the value while the closure runs.
///
/// Pinned because it is easy to hit while aggregating — `m.keys().reduce(|a, k|
/// if m[k] > m[a] { k } else { a }, "")` reads naturally and dies at runtime —
/// and because the two escapes the documents give have to keep working.
#[test]
fn a_closure_cannot_touch_the_value_it_is_iterating() {
    let engine = Engine::new();

    for method in ["keys", "values"] {
        let script = format!("let m = #{{ a: 1, b: 5, c: 2 }}; m.{method}().map(|_v| m.len()).len");
        let err = engine.eval::<Dynamic>(&script).unwrap_err();
        assert!(
            innermost_is_data_race(&err),
            "`{method}` should hold the map: {err}"
        );
        // 1.28 raises the race at the native-call boundary: no `ErrorInFunctionCall`
        // frames, and no position either -- so the result block renders no
        // `at line`, and can only describe the shape rather than point at it.
        assert!(matches!(*err, EvalAltResult::ErrorDataRace(..)), "{err}");
        assert_eq!(err.position().line(), None);
    }

    // Inside a script function the race does arrive wrapped, with the call site
    // as the outer position -- the shape `classify` unwraps to name the cause.
    let err = engine
        .eval::<Dynamic>("fn boom() { let m = #{ a: 1 }; m.keys().map(|_v| m.len()).len }\nboom()")
        .unwrap_err();
    assert!(innermost_is_data_race(&err), "{err}");
    assert_eq!(err.position().line(), Some(2));

    // A plain array reduce that reads its own accumulator is fine: nothing
    // outlives the closure.
    assert_eq!(
        eval(
            &engine,
            r#"let a = [3, 5]; a.reduce(|acc, v| if v > acc { v } else { acc }, 0)"#
        ),
        json!(5)
    );

    // Escape 1: bind the receiver first, so the temporary is gone by the time
    // the closure runs.
    assert_eq!(
        eval(
            &engine,
            r#"let m = #{ a: 1, b: 5, c: 2 };
               let ks = m.keys();
               ks.reduce(|a, k| if m[k] > m[a] { k } else { a }, "a")"#
        ),
        json!("b")
    );

    // Escape 2: no closure at all.
    assert_eq!(
        eval(
            &engine,
            r#"let m = #{ a: 1, b: 5, c: 2 };
               let total = 0;
               for k in m.keys() { total += m[k]; }
               total"#
        ),
        json!(8)
    );
}

/// A map literal's keys are literals, not expressions.
///
/// Two failure modes, and the quiet one matters more:
///
/// - An interpolated key is a *parse* error, so it costs a round trip and says
///   so plainly ("Expecting name of a property").
/// - A bare name is the literal word, never the variable of the same name, so
///   `let k = "other"; #{ k: 1 }` builds `#{"k": 1}` — a wrong map with no
///   complaint at all.
///
/// The fix is to assign through the index or `.set`, which do evaluate their key.
#[test]
fn map_literal_keys_are_literals_not_expressions() {
    let engine = Engine::new();

    // The forms that exist: a bare name and a quoted string. A backtick string
    // is only a literal while it has no `${...}` in it.
    assert_eq!(eval(&engine, "#{ a: 1 }"), json!({ "a": 1 }));
    assert_eq!(eval(&engine, r#"#{ "a b": 1 }"#), json!({ "a b": 1 }));
    assert_eq!(eval(&engine, "#{ `f.md`: 1 }"), json!({ "f.md": 1 }));

    // Interpolation and concatenation are both parse errors, each with its own
    // wording -- neither evaluates to a key.
    for script in [
        r#"let d = "x"; #{ `${d}/f.md`: 1 }"#,
        r#"let d = "x"; #{ d + "/f.md": 1 }"#,
    ] {
        let err = engine.eval::<Dynamic>(script).unwrap_err();
        assert!(
            matches!(*err, EvalAltResult::ErrorParsing(..)),
            "a computed key cannot be a literal key: {err}"
        );
    }

    // Silence: the bare name is the word `k`, not the value `"other"`.
    assert_eq!(
        eval(&engine, r#"let k = "other"; #{ k: 1 }"#),
        json!({ "k": 1 }),
        "a bare key is the literal name, never the variable's value"
    );

    // Both escapes evaluate the key, which is what a per-directory map needs.
    assert_eq!(
        eval(
            &engine,
            r#"let d = "x"; let m = #{}; m[`${d}/f.md`] = 1; m"#
        ),
        json!({ "x/f.md": 1 })
    );
    assert_eq!(
        eval(&engine, r#"let k = "other"; let m = #{}; m.set(k, 1); m"#),
        json!({ "other": 1 })
    );
    // ...but `.set` returns `()`, so it cannot be chained.
    assert_eq!(
        eval(&engine, r#"let m = #{}; m.set("a", 1)"#),
        json!(null),
        "`set` returns unit"
    );

    // Maps also merge, which is the other way to add a computed key after the
    // fact when the key itself came from a literal.
    assert_eq!(
        eval(&engine, "let m = #{ a: 1 }; m += #{ b: 2 }; m"),
        json!({ "a": 1, "b": 2 })
    );
}

/// The skill's tables are a lookup aid, so an entry that does not run costs a
/// whole round trip. These are the Rhai cheat sheet entries that this engine
/// does **not** have -- the sheet tracks a newer Rhai than the one codemode
/// builds (1.28, default features plus `serde`).
///
/// Pinned rather than merely omitted: if an upgrade adds one, the reference
/// should gain the row, and this test is where that shows up.
#[test]
fn the_reference_names_only_what_this_engine_has() {
    let engine = Engine::new();
    let absent = [
        // Newer-Rhai array and map helpers. `zip` exists but takes a combiner
        // closure -- `a.zip(b, |x, y| ...)` -- so the pairing form is the trap.
        ("zip without a combiner", "[1, 2].zip([3, 4])"),
        ("get with a default", r#"#{ a: 1 }.get("z", 9)"#),
        ("round with digits", "round(3.456, 2)"),
        // String helpers under their other names. `find` exists for arrays and
        // closures, which is why a model reaches for it on a string.
        ("string find", r#""hello".find("ll")"#),
        ("substr", r#""hello".substr(1, 3)"#),
        ("join", r#"["a", "b"].join(",")"#),
        ("to_int on a string", r#""12".to_int()"#),
        // Constants. Both are *functions*, so only the bare form is missing.
        ("bare PI", "PI"),
        ("bare E", "E"),
        ("BLOB literals", "#[1, 2]"),
        // Numeric bit twiddling.
        ("bitwise NOT on an integer", "!0"),
        // Module resolution: there is no file access to resolve against.
        ("import", r#"import "x" as y; 1"#),
        ("timestamp", "now()"),
    ];
    for (name, script) in absent {
        assert!(
            engine.eval::<Dynamic>(script).is_err(),
            "{name} now works; the skill's tables should say so: {script}"
        );
    }
}

/// A script function is called by name. The cheat sheet's "Functions & Methods"
/// section describes method-call sugar and `this` receivers, and neither is
/// available here -- which matters because the sugar *is* available on every
/// built-in type, so it reads as a language feature rather than a gap.
#[test]
fn a_script_function_is_called_by_name_not_as_a_method() {
    let engine = Engine::new();

    assert_eq!(eval(&engine, r#"fn dbl(n) { n * 2 } dbl(5)"#), json!(10));
    for script in [
        r#"fn dbl(n) { n * 2 } let v = 5; v.dbl()"#,
        r#"fn dbl(n) { n * 2 } (5).dbl()"#,
        r#"fn shout(s) { s.to_upper() } "hi".shout()"#,
    ] {
        let err = engine.eval::<Dynamic>(script).unwrap_err();
        assert!(
            matches!(*err, EvalAltResult::ErrorFunctionNotFound(..)),
            "method sugar should not reach a script function: {err}"
        );
    }

    // The receiver form cannot even be declared: `this` is reserved.
    let err = engine
        .eval::<Dynamic>("fn inc(this) { this + 1 } 1.inc()")
        .unwrap_err();
    assert!(
        matches!(*err, EvalAltResult::ErrorParsing(..)),
        "`this` is a reserved keyword: {err}"
    );
}

/// `try` is a statement, so it cannot be the right-hand side of a `let`. The
/// cheat sheet shows `let result = try { ... } catch { ... }`, which is a parse
/// error here -- and the skill's "assign to a variable declared before it" only
/// makes sense if that is said out loud.
#[test]
fn try_is_a_statement_not_an_expression() {
    let engine = Engine::new();

    let err = engine
        .eval::<Dynamic>("let x = try { 1 } catch (e) { 2 }; x")
        .unwrap_err();
    assert!(
        matches!(*err, EvalAltResult::ErrorParsing(..)),
        "`try` cannot be an expression: {err}"
    );

    // The working shape, and what the caught value is.
    assert_eq!(
        eval(
            &engine,
            r#"let x = 0; try { throw "boom"; } catch (e) { x = e.len; } x"#
        ),
        json!(4)
    );
}

/// A map is not iterable, so there is no `for k in map` -- only `keys()`.
#[test]
fn a_map_iterates_only_through_its_keys() {
    let engine = Engine::new();

    let err = engine
        .eval::<Dynamic>("for k in #{ a: 1 } { k }")
        .unwrap_err();
    assert!(
        matches!(*err, EvalAltResult::ErrorParsing(..)),
        "an object map is not iterable: {err}"
    );
    assert_eq!(
        eval(
            &engine,
            "let n = 0; for k in #{ a: 1 }.keys() { n += 1; } n"
        ),
        json!(1)
    );
}

/// Concatenation accepts the non-string on either side, which is the opposite of
/// what a "strong typing, no implicit casts" language suggests -- and the skill
/// used to say `"n=" + 1` was an error until a probe showed it building `"n=1"`.
#[test]
fn a_string_concatenates_with_a_number_either_way_round() {
    let engine = Engine::new();
    assert_eq!(eval(&engine, r#""n=" + 1"#), json!("n=1"));
    assert_eq!(eval(&engine, r#"1 + "n""#), json!("1n"));
    assert_eq!(eval(&engine, r#""n=" + 1.5"#), json!("n=1.5"));
    // But two numbers still add, and a map has no `+` with a string.
    assert_eq!(eval(&engine, "1 + 2"), json!(3));
}

/// The operator set the reference documents: power and shifts exist, bitwise NOT
/// on an integer does not.
#[test]
fn numbers_have_power_and_bits_but_no_bitwise_not() {
    let engine = Engine::new();
    assert_eq!(eval(&engine, "2 ** 10"), json!(1024));
    assert_eq!(eval(&engine, "let x = 2; x **= 3; x"), json!(8));
    assert_eq!(eval(&engine, "1 << 4"), json!(16));
    assert_eq!(eval(&engine, "(6 & 3) + (6 | 3) + (6 ^ 3)"), json!(14));
    // Literal forms, including the separators.
    assert_eq!(eval(&engine, "0b1010"), json!(10));
    assert_eq!(eval(&engine, "0o755"), json!(493));
    assert_eq!(eval(&engine, "0xFF"), json!(255));
    assert_eq!(eval(&engine, "1_000_000"), json!(1_000_000));
    // A sign on a radix literal is accepted and negates it (fixed in 1.28).
    assert_eq!(eval(&engine, "-0xFF"), json!(-255));
    let err = engine.eval::<Dynamic>("!0").unwrap_err();
    assert!(
        matches!(*err, EvalAltResult::ErrorFunctionNotFound(..)),
        "there is no bitwise NOT on an integer: {err}"
    );
}

/// Map keys come back sorted, not in the order they were written, so a script
/// that reports "the first key" gets an alphabetical one.
#[test]
fn map_keys_come_back_sorted() {
    let engine = Engine::new();
    assert_eq!(
        eval(&engine, "#{ z: 1, a: 2, m: 3 }.keys()"),
        json!(["a", "m", "z"])
    );
    // And `is_empty` is a method here, because a bare `.is_empty` is a key
    // lookup like any other property on a map.
    assert_eq!(eval(&engine, "#{}.is_empty()"), json!(true));
    assert_eq!(eval(&engine, r#"type_of(#{}.is_empty)"#), json!("()"));
}

/// The numeric helpers the skill tabulates, in the form it claims for each.
///
/// The property/method split here is not guessable -- `.is_nan` is a property
/// while `to_degrees()` is a method, and `.sign` is neither -- so the table is
/// only worth having if these stay true.
#[test]
fn numeric_helpers_are_properties_or_methods_as_documented() {
    let engine = Engine::new();

    // Constants are functions in this build: `PI()` works, bare `PI` does not,
    // which the absent-features test covers from the other side.
    assert_eq!(eval(&engine, "PI() > 3.14 && PI() < 3.15"), json!(true));
    assert_eq!(eval(&engine, "E() > 2.71 && E() < 2.72"), json!(true));

    // Properties.
    assert_eq!(eval(&engine, "(0.0 / 0.0).is_nan"), json!(true));
    assert_eq!(eval(&engine, "(1.0).is_finite"), json!(true));
    assert_eq!(eval(&engine, "(0).is_zero"), json!(true));
    assert_eq!(eval(&engine, "(3.75).fraction"), json!(0.75));
    assert_eq!(eval(&engine, "(3.7).int"), json!(3.0));

    // Methods.
    assert_eq!(eval(&engine, "(3.2).ceiling()"), json!(4.0));
    assert_eq!(eval(&engine, "180.0.to_radians() > 3.14"), json!(true));
    assert_eq!(eval(&engine, "PI().to_degrees() > 179.9"), json!(true));
    assert_eq!(eval(&engine, "hypot(3.0, 4.0)"), json!(5.0));

    // `sign` is a function; neither property nor method form exists.
    assert_eq!(eval(&engine, "sign(-5)"), json!(-1));
    let err = engine.eval::<Dynamic>("(-5).sign").unwrap_err().to_string();
    assert!(err.contains("Unknown property 'sign'"), "{err}");

    // `log` takes an optional base, and `round` refuses digits.
    assert_eq!(eval(&engine, "log(8.0, 2.0)"), json!(3.0));
    assert_eq!(eval(&engine, "log(100.0)"), json!(2.0));
    assert!(engine.eval::<Dynamic>("round(3.456, 2)").is_err());
}

/// The container helpers added from the book: the whitespace split, the char
/// accessors, in-place `retain`, the three sorting levels, and `parse_json`.
#[test]
fn container_helpers_follow_the_reference() {
    let engine = Engine::new();

    // `split()` with no argument is the whitespace split, and the second
    // argument caps the pieces -- both are easy to assume away.
    assert_eq!(eval(&engine, r#""  a  b ".split()"#), json!(["a", "b"]));
    assert_eq!(
        eval(&engine, r#""a=b=c".split("=", 2)"#),
        json!(["a", "b=c"])
    );

    // The delimiter is literal text rather than a pattern, an empty piece is
    // kept rather than dropped, and `split("")` pads each end with one -- so
    // it is not a char split, and `to_chars()` is. All three are what a reader
    // coming from JavaScript's `split` would assume the other way round, and
    // the skill's strings section now states them.
    assert_eq!(
        eval(&engine, r#""a.b.c".split(".")"#),
        json!(["a", "b", "c"])
    );
    assert_eq!(
        eval(&engine, r#""a,,c,".split(",")"#),
        json!(["a", "", "c", ""])
    );
    assert_eq!(
        eval(&engine, r#""hi".split("")"#),
        json!(["", "h", "i", ""]),
        "the empty ends are why `to_chars()` is the char array"
    );
    assert_eq!(eval(&engine, r#""hi".to_chars().len"#), json!(2));

    // Trimming each piece is a statement inside the closure, and it edits the
    // copy the closure was handed, not the array it came from.
    assert_eq!(
        eval(
            &engine,
            r#"let raw = "a, b".split(","); let cleaned = raw.map(|piece| { piece.trim(); piece }); [cleaned, raw]"#
        ),
        json!([["a", "b"], ["a", " b"]])
    );

    // Characters: `get` reads, `set` replaces in place, `pop` hands one back.
    assert_eq!(eval(&engine, r#""abc".get(1)"#), json!('b'));
    assert_eq!(
        eval(&engine, r#"let s = "abc"; s.set(0, 'X'); s"#),
        json!("Xbc")
    );
    assert_eq!(
        eval(
            &engine,
            r#"let s = "ab"; let last = s.pop(); `${last}${s}`"#
        ),
        json!("ba")
    );
    // Strings compare alphabetically, unlike numbers.
    assert_eq!(eval(&engine, r#""10".min("9")"#), json!("10"));

    // `retain` filters in place, and returns nothing.
    assert_eq!(
        eval(&engine, "let a = [1, 2, 3, 4]; a.retain(|v| v % 2 == 0); a"),
        json!([2, 4])
    );
    // Keeping none removes every item (fixed in 1.28).
    assert_eq!(
        eval(&engine, "let a = [1, 2]; a.retain(|v| false); a"),
        json!([])
    );
    assert_eq!(
        eval(
            &engine,
            "let a = [1, 2, 3]; let gone = a.drain(|v| v > 1); [gone, a]"
        ),
        json!([[2, 3], [1]])
    );

    // Sorting takes a comparator. The comparator is always called with two
    // arguments, so a one-parameter closure is not a key extractor: the call
    // fails with a function-not-found error and leaves the array unchanged.
    assert_eq!(
        eval(&engine, "let a = [3, 1, 2]; a.sort_by(|x, y| x - y); a"),
        json!([1, 2, 3])
    );
    let err = engine
        .eval::<Dynamic>("let a = [3, 1, 2]; a.sort_by(|x| x); a")
        .unwrap_err();
    assert!(
        matches!(*err, EvalAltResult::ErrorFunctionNotFound(..)),
        "a one-parameter closure is called with two arguments: {err}"
    );
    assert_eq!(
        eval(
            &engine,
            "let a = [3, 1, 2]; try { a.sort_by(|x| x); } catch (e) { } a"
        ),
        json!([3, 1, 2]),
        "a failing comparator leaves the array unchanged"
    );
    // `order_by` returns a copy; `sort_by` sorts in place.
    assert_eq!(
        eval(
            &engine,
            r#"let rows = [#{ n: 2, s: "b" }, #{ n: 1, s: "a" }];
               let sorted = rows.order_by(|x, y| x.n - y.n);
               `${sorted[0].s}${rows[0].s}`"#
        ),
        json!("ab")
    );

    // `get` is total where indexing is not, `split(at)` halves, and `zip`
    // takes its combiner rather than building pairs.
    assert_eq!(eval(&engine, "type_of([1].get(5))"), json!("()"));
    // A negative index counts from the end; one before the start is still
    // out of range and changes nothing (fixed in 1.28).
    assert_eq!(eval(&engine, "[1, 2, 3].get(-1)"), json!(3));
    assert_eq!(eval(&engine, "type_of([1, 2, 3].get(-9))"), json!("()"));
    assert_eq!(
        eval(&engine, "let a = [1, 2]; a.set(-9, 0); a"),
        json!([1, 2])
    );
    assert_eq!(eval(&engine, "[1, 2, 3, 4].split(2)"), json!([3, 4]));
    assert_eq!(
        eval(&engine, r#"[1, 2].zip([10, 20], |a, b| a + b)"#),
        json!([11, 22])
    );

    // `map(|k, v| ...)` rebuilds a map; `parse_json` insists on an object.
    assert_eq!(
        eval(&engine, "#{ a: 1 }.map(|k, v| v * 2)"),
        json!({ "a": 2 })
    );
    assert_eq!(
        eval(&engine, r#"parse_json("{\"a\": [1, 2]}").a[1]"#),
        json!(2)
    );
    let err = engine
        .eval::<Dynamic>(r#"parse_json("[1, 2]")"#)
        .unwrap_err();
    assert!(
        err.to_string().contains("expecting map"),
        "a top-level JSON array is rejected: {err}"
    );
    // `to_json` round-trips Unicode and a char as valid JSON (fixed in 1.28),
    // and `parse_json` accepts JSON literal tokens only -- no expressions.
    assert_eq!(
        eval(
            &engine,
            r#"parse_json(#{ name: "héllo", ch: 'x' }.to_json()).name"#
        ),
        json!("héllo")
    );
    let err = engine
        .eval::<Dynamic>(r#"parse_json("{\"a\": 1 + 1}")"#)
        .unwrap_err();
    assert!(
        err.to_string().contains("Invalid symbol"),
        "an expression in JSON text is rejected: {err}"
    );
}
