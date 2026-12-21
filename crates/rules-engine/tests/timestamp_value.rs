//! `timestamp.value(epochMillis)`: a timestamp from Unix milliseconds, as the
//! `rules.timestamp` reference documents it.

use firenook_rules_engine::{
    EmptyDocumentAccess, EvaluationRequest, RequestOperation, Timestamp, compile,
};

fn allows(condition: &str) -> bool {
    let source = format!(
        "rules_version = '2';
         service cloud.firestore {{
           match /databases/{{database}}/documents {{
             match /a/{{id}} {{ allow get: if {condition}; }}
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

#[test]
fn milliseconds_become_the_same_instant() {
    assert!(allows(
        "timestamp.value(1420070400000) == timestamp.date(2015, 1, 1)"
    ));
    assert!(allows(
        "timestamp.value(1420070400123).toMillis() == 1420070400123"
    ));
    assert!(allows("timestamp.value(-1).toMillis() == -1"));
}

#[test]
fn the_result_takes_part_in_duration_arithmetic() {
    assert!(allows(
        "(timestamp.value(1420070400000) - duration.value(3, 'h')).year() == 2014"
    ));
}

#[test]
fn an_instant_outside_the_supported_range_is_an_error() {
    assert!(!allows(
        "timestamp.value(9223372036854775807) != timestamp.date(2015, 1, 1)"
    ));
}
