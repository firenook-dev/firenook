//! `request.writeFields`: the field paths a write names, as the official
//! emulator exposes them (developer-tools-request-metadata-v1): the update
//! mask with the transformed fields, or null for a full replacement.

use firenook_rules_engine::{
    EmptyDocumentAccess, EvaluationRequest, RequestOperation, Timestamp, compile,
};

fn allows_update(condition: &str, write_fields: Option<&[&str]>) -> bool {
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
fn a_masked_write_lists_its_fields() {
    let fields = Some(&["paidCents", "updatedAt"][..]);
    assert!(allows_update(
        "request.writeFields.hasAny(['paidCents'])",
        fields
    ));
    assert!(allows_update(
        "request.writeFields.hasOnly(['paidCents','updatedAt','total'])",
        fields
    ));
    assert!(!allows_update(
        "request.writeFields.hasOnly(['paidCents'])",
        fields
    ));
}

#[test]
fn a_full_replacement_has_null_write_fields() {
    assert!(allows_update("request.writeFields == null", None));
}

#[test]
fn an_empty_mask_is_an_empty_list() {
    assert!(allows_update("request.writeFields == []", Some(&[])));
}
