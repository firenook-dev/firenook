//! What Cloud Firestore gives a condition: a missing document
//! (`rules.firestore` reference), `request.writeFields`
//! (developer-tools-request-metadata-v1) and `timestamp.value`
//! (`rules.timestamp` reference).

use firenook_rules_engine::{
    EmptyDocumentAccess, EvaluationRequest, RequestOperation, Timestamp, compile,
};

const MISSING: &str = "/databases/$(database)/documents/b/missing";

fn allows(condition: &str, write_fields: Option<&[&str]>) -> bool {
    let source = format!(
        "rules_version = '2';
         service cloud.firestore {{
           match /databases/{{database}}/documents {{
             match /a/{{id}} {{ allow update: if {condition}; }}
           }}
         }}"
    );
    let mut request = EvaluationRequest::new(
        RequestOperation::Update,
        "/databases/(default)/documents/a/x",
        Timestamp::new(1, 0),
    );
    request.write_fields = write_fields.map(|fields| fields.iter().map(|&f| f.into()).collect());
    compile(&source)
        .unwrap_or_else(|error| panic!("{condition}: {error:?}"))
        .evaluate(&request, &EmptyDocumentAccess)
        .allowed
}

#[test]
fn a_missing_document_is_null() {
    assert!(allows(&format!("get({MISSING}) == null"), None));
    assert!(allows(&format!("getAfter({MISSING}) == null"), None));
    assert!(allows(&format!("!existsAfter({MISSING})"), None));
}

#[test]
fn a_field_of_a_missing_document_is_still_an_error() {
    assert!(!allows(&format!("get({MISSING}).data.x != 1"), None));
}

#[test]
fn write_fields_are_a_list_or_null() {
    assert!(allows(
        "request.writeFields == ['paidCents', 'updatedAt']",
        Some(&["paidCents", "updatedAt"])
    ));
    assert!(allows("request.writeFields == []", Some(&[])));
    assert!(allows("request.writeFields == null", None));
}

#[test]
fn a_timestamp_from_milliseconds_is_the_same_instant() {
    assert!(allows(
        "timestamp.value(1420070400000) == timestamp.date(2015, 1, 1)",
        None
    ));
    assert!(allows(
        "timestamp.value(1420070400123).toMillis() == 1420070400123",
        None
    ));
    assert!(allows("timestamp.value(-1).toMillis() == -1", None));
}

#[test]
fn a_timestamp_outside_the_supported_range_is_an_error() {
    assert!(!allows(
        "timestamp.value(9223372036854775807) != timestamp.date(2015, 1, 1)",
        None
    ));
}
