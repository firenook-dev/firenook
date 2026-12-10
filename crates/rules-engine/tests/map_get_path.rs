//! `get(key, default)` on a rules map with a list of keys, a path into nested
//! maps. Every verdict below is a row of the official emulator capture
//! `conformance/fixtures/rules-map-get-v1` (its replay,
//! `conformance/test/rules-map-get-replay.test.mjs`, compares all of them over
//! the wire).

use std::collections::BTreeMap;

use firenook_rules_engine::{
    Auth, ConstraintOperator, EmptyDocumentAccess, EvaluationRequest, EvaluationResult,
    FieldConstraint, Query, QueryFilter, QueryScope, RequestOperation, Resource, Timestamp, Value,
    compile,
};

const PATH: &str = "/databases/(default)/documents/c/x";

fn fields<const N: usize>(entries: [(&str, Value); N]) -> BTreeMap<String, Value> {
    entries
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

fn map<const N: usize>(entries: [(&str, Value); N]) -> Value {
    Value::Map(fields(entries))
}

fn evaluate(condition: &str, request: &EvaluationRequest) -> EvaluationResult {
    let source = format!(
        "rules_version = '2'; service cloud.firestore {{
           match /databases/{{database}}/documents {{
             match /c/{{document}} {{ allow get, list: if {condition}; }}
           }}
         }}"
    );
    compile(&source)
        .unwrap_or_else(|error| panic!("{condition}: {error:?}"))
        .evaluate(request, &EmptyDocumentAccess)
}

/// A `get` of `c/x`, which holds `{n: 1, m: {a: {b: 2}, s: 'text'}}`.
fn get(signed_in: bool) -> EvaluationRequest {
    let mut request = EvaluationRequest::new(RequestOperation::Get, PATH, Timestamp::new(1, 0));
    request.resource = Some(Resource::new(
        PATH,
        fields([
            ("n", Value::Integer(1)),
            (
                "m",
                map([
                    ("a", map([("b", Value::Integer(2))])),
                    ("s", Value::from("text")),
                ]),
            ),
        ]),
    ));
    if signed_in {
        request.auth = Some(Auth {
            uid: Some("alice".to_owned()),
            token: fields([
                ("authorize", Value::Bool(true)),
                ("nested", map([("level", Value::Integer(2))])),
            ]),
        });
    }
    request
}

/// A query of `c`, with an equality filter on `field` if there is one.
fn list(filter: Option<(&[&str], i64)>) -> EvaluationRequest {
    let mut request = EvaluationRequest::new(RequestOperation::List, PATH, Timestamp::new(1, 0));
    request.query = Query {
        filter: filter.map(|(field, value)| {
            QueryFilter::Field(FieldConstraint {
                field: field.iter().map(|part| (*part).to_owned()).collect(),
                operator: ConstraintOperator::Equal,
                value: Value::Integer(value),
            })
        }),
        scope: Some(QueryScope::Collection("c".to_owned())),
        ..Query::default()
    };
    request
}

fn assert_allowed(conditions: &[&str], request: &EvaluationRequest) {
    for condition in conditions {
        let result = evaluate(condition, request);
        assert!(result.allowed, "{condition}: {result:?}");
    }
}

#[test]
fn a_string_key_names_one_key() {
    assert_allowed(
        &[
            "{'a': 1}.get('a', 0) == 1",
            "{'a': 1}.get('b', 0) == 0",
            "{'a': {'b': 1}}.get('a.b', 0) == 0",
            "{'a.b': 1}.get('a.b', 0) == 1",
            "{'a': null}.get('a', 0) == null",
        ],
        &get(false),
    );
}

#[test]
fn a_list_key_is_a_path_into_nested_maps() {
    assert_allowed(
        &[
            // path/*
            "{'a': {'b': 1}}.get(['a', 'b'], 0) == 1",
            "{'a': {'b': {'c': 3}}}.get(['a', 'b', 'c'], 0) == 3",
            "{'a': 1}.get(['a'], 0) == 1",
            "{'a': {'b': 1}}.get(['a'], 0) == {'b': 1}",
            "{'a': {'b': null}}.get(['a', 'b'], 0) == null",
            "{'a': 1}.get([], 0) == {'a': 1}",
            "{'a.b': 1}.get(['a.b'], 0) == 1",
            "{'a': {'b': 1}}.get(['a.b'], 0) == 0",
            // resource/*
            "resource.data.get(['m', 'a', 'b'], 0) == 2",
            "resource.data.get(['m', 'a'], 0) == {'b': 2}",
            "resource.data.m.get(['a', 'b'], 0) == 2",
        ],
        &get(false),
    );
}

#[test]
fn a_path_that_leads_nowhere_is_the_default() {
    assert_allowed(
        &[
            "{'a': {'b': 1}}.get(['a', 'c'], 0) == 0",
            "{'a': {'b': 1}}.get(['x', 'b'], 0) == 0",
            "{'a': 1}.get(['a', 'b'], 0) == 0",
            "{'a': 'text'}.get(['a', 'b'], 0) == 0",
            "{'a': null}.get(['a', 'b'], 0) == 0",
            "{'a': [{'b': 1}]}.get(['a', 'b'], 0) == 0",
            "{'a': 1}.get(['b', 'c'], {'d': 4}).d == 4",
            "resource.data.get(['m', 's', 'b'], 0) == 0",
            "resource.data.get(['absent', 'b'], 0) == 0",
        ],
        &get(false),
    );
}

#[test]
fn a_key_of_another_type_is_an_error() {
    let request = get(false);
    // The controls: a list of a `get` has one element whatever it answers.
    assert_allowed(
        &[
            "[{'a': 1}.get('b', 0)].size() == 1",
            "[{'a': 1}.get(['b', 'c'], 0)].size() == 1",
        ],
        &request,
    );
    for failing in [
        "{'a': {'b': 1}}.get(['a', 1], 0)",
        "{'a': {'b': 1}}.get([null, 'b'], 0)",
        // Even after a key that is absent, or one a list answers.
        "{'a': 1}.get(['x', 1], 0)",
        "{'a': [{'b': 1}]}.get(['a', 0, 'b'], 0)",
        "{'a': 1}.get([['a']], 0)",
        "{'a': 1}.get(1, 0)",
        "{'a': 1}.get(null, 0)",
        "{'a': 1}.get(true, 0)",
        "{'a': 1}.get({'a': 1}, 0)",
        "{'a': 1}.get('a')",
        // The default is evaluated though the key is present.
        "{'a': 1}.get('a', 1 / 0)",
        "{'a': {'b': 1}}.get(['a', 'b'], 1 / 0)",
        // Signed out, `request.auth` is null.
        "request.auth.get('uid', null)",
        "request.auth.get(['token', 'authorize'], false)",
    ] {
        let result = evaluate(&format!("[{failing}].size() == 1"), &request);
        assert!(!result.allowed, "{failing}: {result:?}");
        assert!(result.error.is_some(), "{failing}: {result:?}");
    }
}

#[test]
fn request_auth_takes_a_path_to_a_claim() {
    assert_allowed(
        &[
            "request.auth.get('uid', null) == 'alice'",
            "request.auth.get(['uid'], null) == 'alice'",
            "request.auth.get(['token', 'authorize'], false) == true",
            "request.auth.get(['token', 'absent'], false) == false",
            "request.auth.get(['token', 'nested', 'level'], 0) == 2",
            "request.auth.token.get(['nested', 'level'], 0) == 2",
            "request.auth.get(['uid', 'x'], 0) == 0",
            "request.auth.get(['absent', 'authorize'], false) == false",
        ],
        &get(true),
    );
    assert_allowed(
        &["request.auth.get(['token', 'authorize'], false) == true"],
        &{
            let mut request = list(None);
            request.auth = get(true).auth;
            request
        },
    );
}

#[test]
fn a_query_reads_a_path_to_a_field_its_filter_constrains() {
    // list/*: with no filter every path is the default.
    let unfiltered = list(None);
    assert_allowed(
        &[
            "resource.data.get(['m', 'a', 'b'], 0) == 0",
            "resource.data.get('n', 0) == 0",
            "{'a': {'b': 1}}.get(['a', 'b'], 0) == 1",
        ],
        &unfiltered,
    );
    assert!(!evaluate("resource.data.get(['m', 'a', 'b'], 0) == 2", &unfiltered).allowed);

    // query/*
    let nested = list(Some((&["m", "a", "b"], 2)));
    assert_allowed(
        &[
            "resource.data.get(['m', 'a', 'b'], 0) == 2",
            "resource.data.m.get(['a', 'b'], 0) == 2",
            "resource.data.get(['m', 's'], 0) == 0",
            "resource.data.get(['m', 'a'], 0).b == 2",
            "resource.data.get('m', 0).a.b == 2",
        ],
        &nested,
    );
    assert!(!evaluate("resource.data.get(['m', 'a', 'b'], 0) == 0", &nested).allowed);

    let top = list(Some((&["n"], 1)));
    assert_allowed(
        &[
            "resource.data.get(['n'], 0) == 1",
            "resource.data.get('n', 0) == 1",
        ],
        &top,
    );
    for failing in ["resource.data.get(['n', 1], 0)", "resource.data.get(1, 0)"] {
        let result = evaluate(&format!("[{failing}].size() == 1"), &top);
        assert!(!result.allowed, "{failing}: {result:?}");
    }
}
