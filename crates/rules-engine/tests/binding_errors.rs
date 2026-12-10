//! An error in a function argument or a `let` value, and `get()` of a
//! missing document. Every verdict below is a row of the official emulator
//! capture `conformance/fixtures/rules-binding-errors-v1` (its replay,
//! `conformance/test/rules-binding-errors-replay.test.mjs`, compares all of
//! them over the wire); the accounting test fixes the costs its budget rows
//! imply.

use std::collections::BTreeMap;

use firenook_rules_engine::{
    CoverageObserver, EmptyDocumentAccess, EvaluationRequest, EvaluationResult, ExpressionKey,
    ExpressionValue, RequestOperation, Resource, Timestamp, Value, compile,
};

const ABSENT: &str = "get(/databases/$(database)/documents/absent/document)";

const FUNCTIONS: &str = "
    function ignore(value) { return true; }
    function first(left, right) { return left == 1; }
    function equalsOne(value) { return value == 1; }
    function both(value) { return value == 1 && value == 1; }
    function orTrue(value) { return value == 1 || true; }
    function notAndFalse(value) { return !(value == 1 && false); }
    function after(flag, value) { return flag || value == 1; }
    function choose(flag, left, right) { return flag ? left == 1 : right == 1; }
    function pass(value) { return ignore(value); }
    function passToEqualsOne(value) { return equalsOne(value); }
    function keep(value) { let kept = value; return true; }
    function inner(a) { return a == 2; }
    function outer(a) { return inner(a + 1); }
    function outerLet() { let a = 1; return inner(a + 1); }
    function isX(a) { return a == 'x'; }
    function letUnused() { let value = 1 / 0; return true; }
    function letRead() { let value = 1 / 0; return value == 1; }
    function letOrTrue() { let value = 1 / 0; return value == 1 || true; }
    function letChainUnused() { let a = 1 / 0; let b = a; return true; }
    function letChainRead() { let a = 1 / 0; let b = a; return b == 1; }
    function plain() { return true; }
    function oneLet() { let a = 1; return true; }
    function twoLets() { let a = 1; let b = 1; return true; }
    function letReadOnce() { let a = 1; return a == 1; }
    function letReadTwice() { let a = 1; return a == 1 && a == 1; }
";

#[derive(Default)]
struct Visits(usize);
impl CoverageObserver for Visits {
    fn observe(&mut self, _: ExpressionKey, _: ExpressionValue<'_>) {
        self.0 += 1;
    }
}

/// A signed-out request for `c/{id}`, which exists unless `id` is `missing`.
fn evaluate(
    operation: RequestOperation,
    method: &str,
    id: &str,
    condition: &str,
) -> EvaluationResult {
    let source = format!(
        "rules_version = '2'; service cloud.firestore {{
           match /databases/{{database}}/documents {{{FUNCTIONS}
             match /c/{{document}} {{ allow {method}: if {condition}; }}
           }}
         }}"
    );
    let rules = compile(&source).unwrap_or_else(|error| panic!("{condition}: {error:?}"));
    let path = format!("/databases/(default)/documents/c/{id}");
    let mut request = EvaluationRequest::new(operation, path.clone(), Timestamp::new(1, 0));
    if id != "missing" && operation == RequestOperation::Get {
        request.resource = Some(Resource::new(
            path,
            BTreeMap::from([("n".to_owned(), Value::Integer(1))]),
        ));
    }
    let result = rules.evaluate(&request, &EmptyDocumentAccess);
    // Coverage and tracing observe the same evaluation.
    let mut visits = Visits::default();
    assert_eq!(
        result,
        rules
            .evaluate_with_coverage(&request, &EmptyDocumentAccess, &mut visits)
            .0,
        "{condition}"
    );
    assert_eq!(
        result,
        rules.evaluate_with_trace(&request, &EmptyDocumentAccess).0,
        "{condition}"
    );
    result
}

fn get(condition: &str) -> EvaluationResult {
    evaluate(RequestOperation::Get, "get", "x", condition)
}

#[test]
fn an_error_in_an_argument_fails_the_function_only_where_it_reads_the_parameter() {
    for (condition, allowed) in [
        // argument/unused-*
        ("ignore(1 / 0)", true),
        ("ignore(resource.data.absent)", true),
        ("ignore(request.auth.uid)", true),
        ("ignore([1 / 0])", true),
        ("first(1, 1 / 0)", true),
        ("pass(1 / 0)", true),
        ("keep(1 / 0)", true),
        // argument/read*, argument/reached-* and argument/not-reached-*
        ("equalsOne(1 / 0)", false),
        ("both(1 / 0)", false),
        ("passToEqualsOne(1 / 0)", false),
        ("orTrue(1 / 0)", true),
        ("notAndFalse(1 / 0)", true),
        ("after(true, 1 / 0)", true),
        ("after(false, 1 / 0)", false),
        ("choose(true, 1, 1 / 0)", true),
        ("choose(false, 1, 1 / 0)", false),
        // inline/*: nothing else holds an error back.
        ("1 / 0 == 1", false),
        ("1 / 0 == 1 || true", true),
        ("equalsOne(1 / 0) || true", true),
        ("[1 / 0, 1].size() == 2", false),
        ("{'a': 1 / 0}.size() == 1", false),
        ("debug(1 / 0) == 1", false),
        // scope/*: an argument is evaluated where the call is written.
        ("outer(1)", true),
        ("outerLet()", true),
        ("isX(document)", true),
    ] {
        let result = get(condition);
        assert_eq!(result.allowed, allowed, "{condition}: {result:?}");
        assert_eq!(result.error.is_some(), !allowed, "{condition}: {result:?}");
    }
}

#[test]
fn an_error_in_a_let_value_fails_the_function_only_where_it_reads_the_name() {
    for (condition, allowed) in [
        ("letUnused()", true),
        ("letRead()", false),
        ("letOrTrue()", true),
        ("letChainUnused()", true),
        ("letChainRead()", false),
    ] {
        let result = get(condition);
        assert_eq!(result.allowed, allowed, "{condition}: {result:?}");
    }
}

#[test]
fn a_bound_error_keeps_the_message_of_the_expression_that_failed() {
    let inline = get("1 / 0 == 1").error.expect("an error");
    let read = get("equalsOne(1 / 0)").error.expect("an error");
    assert_eq!(read.message, inline.message);
}

#[test]
fn get_of_a_missing_document_is_null() {
    for (condition, allowed) in [
        // missing/*
        (format!("{ABSENT} == null"), true),
        (format!("{ABSENT} != null"), false),
        (format!("ignore({ABSENT})"), true),
        (format!("{ABSENT}.data.n == 1"), false),
        (format!("{ABSENT}.data.n == 1 || true"), true),
        (format!("ignore({ABSENT}.data.n)"), true),
        (
            "!exists(/databases/$(database)/documents/absent/document)".to_owned(),
            true,
        ),
    ] {
        let result = get(&condition);
        assert_eq!(result.allowed, allowed, "{condition}: {result:?}");
    }
    // Reading a field of the null is the error, not the read of the document.
    let result = get(&format!("{ABSENT}.data.n == 1"));
    assert_eq!(result.document_accesses, 1);
    assert!(result.error.is_some(), "{result:?}");

    // missing-resource/* and create/*
    let (read, create) = (RequestOperation::Get, RequestOperation::Create);
    let get_after = "getAfter(/databases/$(database)/documents/absent/document)";
    for (operation, condition, allowed) in [
        (read, "resource == null".to_owned(), true),
        (read, "resource.data.n == 1".to_owned(), false),
        (read, "ignore(resource.data.n)".to_owned(), true),
        (read, "orTrue(resource.data.n)".to_owned(), true),
        (read, "equalsOne(resource.data.n)".to_owned(), false),
        (create, "ignore(resource.data.n)".to_owned(), true),
        (create, "equalsOne(resource.data.n)".to_owned(), false),
        (create, format!("{get_after} == null"), true),
        (create, format!("ignore({get_after}.data.n)"), true),
    ] {
        let method = if operation == create { "create" } else { "get" };
        let result = evaluate(operation, method, "missing", &condition);
        assert_eq!(result.allowed, allowed, "{method} {condition}: {result:?}");
    }
}

#[test]
fn an_unused_argument_or_let_value_is_evaluated_all_the_same() {
    let gets = |count: usize| {
        (0..count)
            .map(|index| format!("get(/databases/$(database)/documents/access/a{index})"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let another = "get(/databases/$(database)/documents/access/another) == null";
    // access/*: the reads count towards the ten a request may make, and the
    // read past them is an error held back like any other.
    let result = get(&format!("ignore([{}])", gets(10)));
    assert!(result.allowed, "{result:?}");
    assert_eq!(result.document_accesses, 10);
    assert!(get(&format!("ignore([{}])", gets(11))).allowed);
    assert!(get(&format!("ignore([{}]) && {another}", gets(9))).allowed);
    assert!(!get(&format!("ignore([{}]) && {another}", gets(10))).allowed);

    // budget/*: `&& expression` after a list that leaves it exactly `cost`
    // expressions, then one fewer. The list and its comparison cost n + 4.
    let padded = |expression: &str, length: usize| {
        format!(
            "[{}].size() == {length} && {expression}",
            vec!["1"; length].join(", ")
        )
    };
    for (expression, cost) in [
        ("plain()", 4),
        ("ignore(1)", 5),
        ("ignore([1, 1, 1, 1, 1, 1, 1, 1, 1, 1])", 15),
        ("both(1)", 12),
        ("oneLet()", 6),
        ("twoLets()", 8),
        ("letReadOnce()", 8),
        ("letReadTwice()", 13),
    ] {
        let fits = get(&padded(expression, 996 - cost));
        assert!(fits.allowed, "{expression}: {fits:?}");
        assert_eq!(fits.evaluated_expressions, 1_000, "{expression}");
        let exceeds = get(&padded(expression, 997 - cost));
        assert!(!exceeds.allowed, "{expression}: {exceeds:?}");
    }
    // budget/exhausted-in-an-unused-argument: every later step fails too.
    let exhausted = get(&format!("ignore([{}])", vec!["1"; 1_100].join(", ")));
    assert!(!exhausted.allowed, "{exhausted:?}");
}
