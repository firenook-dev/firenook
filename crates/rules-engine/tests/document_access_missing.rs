//! A document that does not exist, as the rules reference documents it:
//! `get` and `getAfter` return null, and `existsAfter(path)` is
//! `getAfter(path) != null`.

use firenook_rules_engine::{
    EmptyDocumentAccess, EvaluationRequest, RequestOperation, Timestamp, compile,
};

fn allows_get(condition: &str) -> bool {
    let source = format!(
        "rules_version = '2';
         service cloud.firestore {{
           match /databases/{{database}}/documents {{
             match /a/{{id}} {{ allow read: if {condition}; }}
           }}
         }}"
    );
    let request = EvaluationRequest::new(
        RequestOperation::Get,
        "/databases/(default)/documents/a/x",
        Timestamp::new(1, 0),
    );
    compile(&source)
        .unwrap_or_else(|error| panic!("{condition}: {error:?}"))
        .evaluate(&request, &EmptyDocumentAccess)
        .allowed
}

const MISSING: &str = "/databases/$(database)/documents/b/missing";

#[test]
fn get_of_a_missing_document_is_null() {
    assert!(allows_get(&format!("get({MISSING}) == null")));
}

#[test]
fn get_after_of_a_missing_document_is_null() {
    assert!(allows_get(&format!("getAfter({MISSING}) == null")));
}

#[test]
fn exists_after_of_a_missing_document_is_false() {
    assert!(allows_get(&format!("!existsAfter({MISSING})")));
    assert!(!allows_get(&format!("existsAfter({MISSING})")));
}

#[test]
fn a_field_of_a_missing_document_is_still_an_error() {
    assert!(!allows_get(&format!("get({MISSING}).data.x == 1")));
    assert!(!allows_get(&format!("get({MISSING}).data.x != 1")));
}
