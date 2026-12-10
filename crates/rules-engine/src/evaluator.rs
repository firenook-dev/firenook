use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use md5::{Digest as _, Md5};
use regex::Regex;
use sha2::Sha256;
use time::{Date, Month};

use crate::ast::{
    BinaryOperator, Expr, ExprKind, Function, MatchBlock, Operation, PathPart, PatternSegment,
    Program, SEGMENT_SLASH, TypeName, UnaryOperator, decode_path_text,
};
use crate::model::{
    AtomicEvaluationResult, Auth, DocumentAccess, EvaluationRequest, EvaluationResult, LatLng,
    MAXIMUM_REFUSALS, Query, RefusingAllow, RequestOperation, Resource, RulesDuration,
    RulesService, RuntimeError, Timestamp, Value,
};
use crate::{
    AllowDecision, ConstraintOperator, CoverageObserver, EvaluationTrace, ExpressionKey,
    ExpressionValue, FieldConstraint, QueryComparison, QueryProof,
};

#[path = "query_constraints.rs"]
mod query_constraints;

/// The expressions one request may evaluate. Each costs one when it has its
/// value, a user function call one when it is entered (not again for its
/// value), a `let` one more than its value, and `&&` or `||` one more when it
/// goes on to its right operand, at the operator; a literal right operand is
/// charged before the left operand. The 1,001st charge fails, at the
/// expression that made it.
///
/// Production's balanced limit probes (100 to 300 terms of
/// `request.auth.token.n >= k` in a tree of functions) all stop where this
/// accounting stops, with values for exactly the expressions production's
/// reports give values. The probes fix where evaluation stops, not every
/// step's cost: charging one per step is the simplest accounting that fits
/// them, not the only one. The official emulator's budget rows
/// (rules-binding-errors-v1 budget/*) fix the cost of a call, of an argument
/// and of a `let`, read or not.
const MAXIMUM_EVALUATED_EXPRESSIONS: usize = 1_000;
/// The deepest user function frame, the first being depth 0: production
/// evaluates the 21 frames `f0` … `f20` (`function-depth-21` of the
/// production limit probes).
const MAXIMUM_FUNCTION_CALL_DEPTH: usize = 20;
const SINGLE_REQUEST_ACCESS_LIMIT: usize = 10;
const MULTI_REQUEST_ACCESS_LIMIT: usize = 20;

pub(crate) fn evaluate<A: DocumentAccess + ?Sized>(
    program: &Program,
    request: &EvaluationRequest,
    access: &A,
) -> EvaluationResult {
    let mut state = AccessState::new(SINGLE_REQUEST_ACCESS_LIMIT);
    evaluate_with_state(program, request, access, &mut state, None, None)
}

pub(crate) fn evaluate_with_trace<A: DocumentAccess + ?Sized>(
    program: &Program,
    request: &EvaluationRequest,
    access: &A,
) -> (EvaluationResult, EvaluationTrace) {
    let mut state = AccessState::new(SINGLE_REQUEST_ACCESS_LIMIT);
    let mut trace = EvaluationTrace::default();
    let result = evaluate_with_state(program, request, access, &mut state, Some(&mut trace), None);
    (result, trace)
}

pub(crate) fn evaluate_atomic_with_trace<A: DocumentAccess + ?Sized>(
    program: &Program,
    requests: &[EvaluationRequest],
    access: &A,
) -> (AtomicEvaluationResult, Vec<EvaluationTrace>) {
    evaluate_atomic_observed(program, requests, access, None)
}

pub(crate) fn evaluate_with_coverage<A: DocumentAccess + ?Sized>(
    program: &Program,
    request: &EvaluationRequest,
    access: &A,
    observer: &mut dyn CoverageObserver,
) -> (EvaluationResult, EvaluationTrace) {
    let mut state = AccessState::new(SINGLE_REQUEST_ACCESS_LIMIT);
    let mut trace = EvaluationTrace::default();
    let result = evaluate_with_state(
        program,
        request,
        access,
        &mut state,
        Some(&mut trace),
        Some(observer),
    );
    (result, trace)
}

pub(crate) fn evaluate_atomic_with_coverage<A: DocumentAccess + ?Sized>(
    program: &Program,
    requests: &[EvaluationRequest],
    access: &A,
    observer: &mut dyn CoverageObserver,
) -> (AtomicEvaluationResult, Vec<EvaluationTrace>) {
    evaluate_atomic_observed(program, requests, access, Some(observer))
}

fn evaluate_atomic_observed<A: DocumentAccess + ?Sized>(
    program: &Program,
    requests: &[EvaluationRequest],
    access: &A,
    mut observer: Option<&mut dyn CoverageObserver>,
) -> (AtomicEvaluationResult, Vec<EvaluationTrace>) {
    let mut state = AccessState::new(MULTI_REQUEST_ACCESS_LIMIT);
    let mut traces = Vec::with_capacity(requests.len());
    let operations = requests
        .iter()
        .map(|request| {
            let mut trace = EvaluationTrace::default();
            let result = match observer.as_mut() {
                Some(observer) => evaluate_with_state(
                    program,
                    request,
                    access,
                    &mut state,
                    Some(&mut trace),
                    Some(&mut **observer),
                ),
                None => evaluate_with_state(
                    program,
                    request,
                    access,
                    &mut state,
                    Some(&mut trace),
                    None,
                ),
            };
            traces.push(trace);
            result
        })
        .collect::<Vec<_>>();
    (
        AtomicEvaluationResult {
            allowed: operations.iter().all(|result| result.allowed),
            operations,
            document_accesses: state.document_accesses,
            document_cache_hits: state.document_cache_hits,
        },
        traces,
    )
}

pub(crate) fn evaluate_atomic<A: DocumentAccess + ?Sized>(
    program: &Program,
    requests: &[EvaluationRequest],
    access: &A,
) -> AtomicEvaluationResult {
    let mut state = AccessState::new(MULTI_REQUEST_ACCESS_LIMIT);
    let operations = requests
        .iter()
        .map(|request| evaluate_with_state(program, request, access, &mut state, None, None))
        .collect::<Vec<_>>();
    AtomicEvaluationResult {
        allowed: operations.iter().all(|result| result.allowed),
        operations,
        document_accesses: state.document_accesses,
        document_cache_hits: state.document_cache_hits,
    }
}

fn evaluate_with_state<A: DocumentAccess + ?Sized>(
    program: &Program,
    request: &EvaluationRequest,
    access: &A,
    state: &mut AccessState,
    trace: Option<&mut EvaluationTrace>,
    observer: Option<&mut dyn CoverageObserver>,
) -> EvaluationResult {
    let initial_accesses = state.document_accesses;
    let initial_cache_hits = state.document_cache_hits;
    let mut evaluator = Evaluator::new(request, access, state, trace, observer);
    if let Some(observer) = evaluator.observer.as_deref_mut() {
        observer.begin_operation();
    }
    let functions = program
        .functions
        .iter()
        .map(|(name, function)| (name.clone(), function))
        .collect();
    let branches = if request.operation == RequestOperation::List && request.query.scope.is_some() {
        match query_constraints::branches(request.query.filter.as_ref()) {
            Ok(branches) => branches.into_iter().map(Some).collect(),
            Err(error) => {
                evaluator.record_error(error);
                Vec::new()
            }
        }
    } else {
        vec![None]
    };
    'branches: for branch in branches {
        // A branch that names its documents by id is decided on each of
        // them as it stands, as the official emulator does: every one must
        // be allowed, a missing one with a null `resource`.
        if let Some(paths) = branch.as_deref().and_then(pinned_paths) {
            evaluator.query_branch = None;
            for path in paths {
                evaluator.allowed = false;
                let resource = match access.get(&path) {
                    Ok(resource) => resource,
                    Err(error) => {
                        evaluator.record_error(RuntimeError::new(format!(
                            "document access failed: {error}"
                        )));
                        break 'branches;
                    }
                };
                evaluator.pinned = Some(PinnedDocument { path, resource });
                for block in &program.matches {
                    evaluator.walk(block, &[], &functions);
                    if evaluator.allowed {
                        break;
                    }
                }
                evaluator.pinned = None;
                if !evaluator.allowed {
                    break 'branches;
                }
            }
            continue;
        }
        evaluator.allowed = false;
        evaluator.query_branch = branch;
        for block in &program.matches {
            evaluator.walk(block, &[], &functions);
            if evaluator.allowed {
                break;
            }
        }
        // Every alternative is a possible result, even if the store is empty.
        // Budgets/caches and expression accounting remain shared across proof
        // branches, rather than multiplying the allowed resource usage.
        if !evaluator.allowed {
            break;
        }
    }
    EvaluationResult {
        allowed: evaluator.allowed,
        error: if evaluator.allowed {
            None
        } else {
            evaluator.first_error
        },
        evaluated_expressions: evaluator.evaluated_expressions,
        document_accesses: evaluator.state.document_accesses - initial_accesses,
        document_cache_hits: evaluator.state.document_cache_hits - initial_cache_hits,
        matching_allows: evaluator.matching_allows,
        refused_by: if evaluator.allowed {
            Vec::new()
        } else {
            evaluator.refused_by
        },
    }
}

/// What each name in scope is bound to. The argument of a user function and
/// the value of a `let` are evaluated where they are written, read or not,
/// and one that fails keeps its error, which is raised where the name is
/// read: a function that never reads the name is not failed by it
/// (rules-binding-errors-v1 argument/*, let/*).
type Environment = BTreeMap<String, Result<EvalValue, RuntimeError>>;

struct AccessState {
    maximum_accesses: usize,
    document_accesses: usize,
    document_cache_hits: usize,
    current_cache: BTreeMap<String, Option<Resource>>,
    after_cache: BTreeMap<String, Option<Resource>>,
}

impl AccessState {
    fn new(maximum_accesses: usize) -> Self {
        Self {
            maximum_accesses,
            document_accesses: 0,
            document_cache_hits: 0,
            current_cache: BTreeMap::new(),
            after_cache: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Namespace {
    Duration,
    Firestore,
    Hashing,
    LatLng,
    Math,
    Timestamp,
}

#[derive(Clone, Debug)]
struct MapDiff {
    left: BTreeMap<String, Value>,
    right: BTreeMap<String, Value>,
}

#[derive(Clone, Debug)]
enum EvalValue {
    Data(Value),
    Auth(Auth),
    Query(Query),
    Request,
    Resource(Resource),
    Namespace(Namespace),
    Set(Vec<Value>),
    MapDiff(MapDiff),
    Bytes { value: Vec<u8>, uppercase_hex: bool },
    QueryResource,
    QueryData,
    Constraint(query_constraints::Constraint),
    Unknown,
}

impl EvalValue {
    fn is_symbolic(&self) -> bool {
        matches!(
            self,
            Self::QueryResource | Self::QueryData | Self::Constraint(_) | Self::Unknown
        )
    }

    fn data(value: impl Into<Value>) -> Self {
        Self::Data(value.into())
    }

    fn into_data(self) -> Result<Value, RuntimeError> {
        match self {
            Self::Data(value) => Ok(value),
            Self::Bytes { value, .. } => Ok(Value::Bytes(value)),
            Self::Set(values) => Ok(Value::List(values)),
            _ => Err(RuntimeError::new("value cannot be used as rules data")),
        }
    }
}

struct Evaluator<'a, 'observer, A: DocumentAccess + ?Sized> {
    request: &'a EvaluationRequest,
    access: &'a A,
    allowed: bool,
    first_error: Option<RuntimeError>,
    evaluated_expressions: usize,
    state: &'a mut AccessState,
    operation_document_accesses: usize,
    matching_allows: usize,
    refused_by: Vec<RefusingAllow>,
    call_depth: usize,
    query_branch: Option<Vec<crate::FieldConstraint>>,
    /// A document a list query's branch names by its id: the rules run on
    /// it as it is, by its path, instead of proving the branch's filters.
    pinned: Option<PinnedDocument>,
    trace: Option<&'a mut EvaluationTrace>,
    observer: Option<&'a mut (dyn CoverageObserver + 'observer)>,
    provenance: QueryProvenance,
}

/// One document a list query names by its id (`documentId() ==`, or one value
/// of `in`), as it stands: the official emulator decides such a branch on the
/// document itself, null when it is missing, and not on the other filters.
struct PinnedDocument {
    path: String,
    resource: Option<Resource>,
}

/// Where the expression budget fails at an expression: a field access fails
/// where its member chain starts, as its other errors do (production's
/// `balanced-expression-terms-125` runs out at `request` in
/// `request.auth.token.n`).
fn budget_key(expression: &Expr) -> ExpressionKey {
    let at = match &expression.kind {
        ExprKind::Field { base, .. } => member_root(base),
        _ => expression,
    };
    ExpressionKey {
        start: at.span.start,
        end: at.span.end,
    }
}

/// The two characters of a `&&` or `||` operator at `start`.
const fn operator_key(start: usize) -> ExpressionKey {
    ExpressionKey {
        start,
        end: start + 2,
    }
}

/// A literal: evaluating it cannot fail and reads nothing.
const fn is_literal(expression: &Expr) -> bool {
    matches!(
        expression.kind,
        ExprKind::Null
            | ExprKind::Bool(_)
            | ExprKind::Integer(_)
            | ExprKind::Float(_)
            | ExprKind::String(_)
    )
}

/// The value of a literal expression, which evaluating cannot fail.
fn literal_value(expression: &Expr) -> Option<EvalValue> {
    Some(EvalValue::Data(match &expression.kind {
        ExprKind::Null => Value::Null,
        ExprKind::Bool(value) => Value::Bool(*value),
        ExprKind::Integer(value) => Value::Integer(*value),
        ExprKind::Float(value) => Value::Float(*value),
        ExprKind::String(value) => Value::String(value.clone()),
        _ => return None,
    }))
}

/// The expression a chain of field accesses starts from: `resource` for
/// `resource.data.missing`.
fn member_root(mut expression: &Expr) -> &Expr {
    while let ExprKind::Field { base, .. } = &expression.kind {
        expression = base;
    }
    expression
}

/// Whether a value read from a query's document data is a map: the data
/// itself, or a field a filter names a field inside.
fn is_query_map(value: &EvalValue) -> bool {
    match value {
        EvalValue::QueryData => true,
        EvalValue::Constraint(constraint) => constraint.predicates.iter().any(|predicate| {
            predicate.field.len() > constraint.field.len()
                && predicate.field.starts_with(&constraint.field)
        }),
        _ => false,
    }
}

/// The documents a query branch names by id, by their rules paths, or `None`
/// when the branch names none and is proved from its filters as usual.
fn pinned_paths(branch: &[FieldConstraint]) -> Option<Vec<String>> {
    let paths = branch
        .iter()
        .filter(|constraint| {
            constraint.operator == crate::ConstraintOperator::Equal
                && constraint.field.len() == 1
                && constraint.field[0] == "__name__"
        })
        .filter_map(|constraint| match &constraint.value {
            Value::Path(name) => Some(rules_document_name(name.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    (!paths.is_empty()).then_some(paths)
}

/// Which document field a list-query proof value was read from, kept only
/// when the observer explains queries. It never influences a value.
#[derive(Default)]
struct QueryProvenance {
    /// The observer asked for list-query proof details.
    explains: bool,
    /// The field the innermost `field()` access just read, handed to the
    /// observation of the expression that performed the access.
    pending: Option<QueryField>,
    /// The field the most recently completed expression read, so a
    /// comparison knows which operand stood for a document field even when
    /// the query's equality filter already made it a concrete value.
    last: Option<QueryField>,
}

impl QueryProvenance {
    fn note(&mut self, field: &[String], predicates: &[FieldConstraint]) {
        if self.explains {
            self.pending = Some(QueryField {
                field: field.to_vec(),
                predicates: predicates.to_vec(),
            });
        }
    }
}

/// A document field read during a list-query proof, with the predicates of
/// the branch under proof. Diagnostic provenance only.
#[derive(Clone, Debug)]
struct QueryField {
    field: Vec<String>,
    predicates: Vec<FieldConstraint>,
}

impl<'a, 'observer, A: DocumentAccess + ?Sized> Evaluator<'a, 'observer, A> {
    fn new(
        request: &'a EvaluationRequest,
        access: &'a A,
        state: &'a mut AccessState,
        trace: Option<&'a mut EvaluationTrace>,
        observer: Option<&'a mut (dyn CoverageObserver + 'observer)>,
    ) -> Self {
        let provenance = QueryProvenance {
            explains: observer
                .as_deref()
                .is_some_and(CoverageObserver::explains_queries),
            ..QueryProvenance::default()
        };
        Self {
            request,
            access,
            allowed: false,
            first_error: None,
            evaluated_expressions: 0,
            state,
            operation_document_accesses: 0,
            matching_allows: 0,
            refused_by: Vec::new(),
            call_depth: 0,
            query_branch: None,
            pinned: None,
            trace,
            observer,
            provenance,
        }
    }

    /// What `resource` is in this evaluation: a query proof's symbolic
    /// document, a Storage object, a document a query names by id, or the
    /// request's document; null when there is none.
    fn resource_value(&self) -> EvalValue {
        let document = |resource: &Option<Resource>| {
            resource
                .clone()
                .map_or(EvalValue::Data(Value::Null), EvalValue::Resource)
        };
        if self.query_branch.is_some() {
            EvalValue::QueryResource
        } else if self.request.service == RulesService::FirebaseStorage {
            self.request
                .storage_resource
                .as_ref()
                .map_or(EvalValue::Data(Value::Null), |object| {
                    EvalValue::Data(object.to_value())
                })
        } else if let Some(pinned) = &self.pinned {
            document(&pinned.resource)
        } else {
            document(&self.request.resource)
        }
    }

    fn walk<'program>(
        &mut self,
        block: &'program MatchBlock,
        parent_pattern: &[PatternSegment],
        inherited_functions: &BTreeMap<String, &'program Function>,
    ) {
        let mut pattern = parent_pattern.to_vec();
        pattern.extend(block.pattern.iter().cloned());
        let mut functions = inherited_functions.clone();
        functions.extend(
            block
                .functions
                .iter()
                .map(|(name, function)| (name.clone(), function)),
        );

        let bindings = if let Some(scope) = self
            .request
            .query
            .scope
            .as_ref()
            .filter(|_| self.query_branch.is_some())
        {
            query_constraints::bindings(&pattern, &self.request.path, scope)
        } else if self.request.storage_lists_folder {
            query_constraints::child_bindings(&pattern, &self.request.path)
        } else {
            let path = self
                .pinned
                .as_ref()
                .map_or(&self.request.path, |pinned| &pinned.path);
            match_pattern(&pattern, path).map(|bindings| {
                bindings
                    .into_iter()
                    .map(|(name, value)| (name, EvalValue::Data(value)))
                    .collect()
            })
        };
        if let Some(bindings) = bindings {
            let mut environment = bindings
                .into_iter()
                .map(|(name, value)| (name, Ok(value)))
                .collect::<Environment>();
            environment.insert("request".to_owned(), Ok(EvalValue::Request));
            environment.insert("resource".to_owned(), Ok(self.resource_value()));
            for allow in &block.allows {
                if !allow
                    .operations
                    .iter()
                    .any(|operation| operation_matches(*operation, self.request.operation))
                {
                    continue;
                }
                self.matching_allows += 1;
                let result = self.eval_expr(&allow.condition, &mut environment, &functions);
                if let Some(trace) = &mut self.trace {
                    let decision = match &result {
                        Ok(EvalValue::Data(Value::Bool(true))) => AllowDecision::Allow,
                        Ok(EvalValue::Data(Value::Bool(false))) => AllowDecision::Deny,
                        _ => AllowDecision::Error,
                    };
                    trace.record(allow.location, decision);
                }
                match result {
                    Ok(EvalValue::Data(Value::Bool(true))) => {
                        self.allowed = true;
                        return;
                    }
                    Ok(EvalValue::Data(Value::Bool(false))) => {
                        self.refused(allow.location.line, None);
                    }
                    Ok(_) => {
                        let error =
                            RuntimeError::new("allow condition did not evaluate to a boolean");
                        self.refused(allow.location.line, Some(&error));
                        self.record_error(error);
                    }
                    Err(error) => {
                        self.refused(allow.location.line, Some(&error));
                        self.record_error(error);
                    }
                }
            }
        }

        for child in &block.children {
            self.walk(child, &pattern, &functions);
            if self.allowed {
                return;
            }
        }
    }

    /// Notes an allow that refused the request, for its denial message.
    /// Alternative query branches run the same allow again; it is named once.
    fn refused(&mut self, line: usize, error: Option<&RuntimeError>) {
        let error = error.map(|error| error.message.as_str());
        if self.refused_by.len() == MAXIMUM_REFUSALS
            || self
                .refused_by
                .iter()
                .any(|refusal| refusal.line == line && refusal.error.as_deref() == error)
        {
            return;
        }
        self.refused_by.push(RefusingAllow {
            line,
            operation: self.request.operation,
            error: error.map(str::to_owned),
        });
    }

    fn record_error(&mut self, error: RuntimeError) {
        if self.first_error.is_none() {
            self.first_error = Some(error);
        }
    }

    /// Charges one step to the expression budget. Past the budget the step
    /// fails, at `key` when given (else at the expression that made it).
    fn charge(&mut self, key: Option<ExpressionKey>) -> Result<(), RuntimeError> {
        self.evaluated_expressions += 1;
        if self.evaluated_expressions > MAXIMUM_EVALUATED_EXPRESSIONS {
            let mut error =
                RuntimeError::new("maximum of 1000 expressions to evaluate has been reached");
            error.expression_key = key;
            return Err(error);
        }
        Ok(())
    }

    fn eval_expr<'program>(
        &mut self,
        expression: &'program Expr,
        environment: &mut Environment,
        functions: &BTreeMap<String, &'program Function>,
    ) -> Result<EvalValue, RuntimeError> {
        let mut result = self.eval_expr_inner(expression, environment, functions);
        // A call charges itself (`eval_call`); every other expression is
        // charged once it has its value.
        if result.is_ok()
            && !matches!(expression.kind, ExprKind::Call { .. })
            && let Err(mut error) = self.charge(None)
        {
            error.expression_key = Some(budget_key(expression));
            result = Err(error);
        }
        if let Err(error) = &mut result {
            error.expression_key.get_or_insert(ExpressionKey {
                start: expression.span.start,
                end: expression.span.end,
            });
        }
        // Always `None` unless the observer explains queries.
        let query_field = self.provenance.pending.take();
        if !matches!(
            expression.kind,
            ExprKind::Null
                | ExprKind::Bool(_)
                | ExprKind::Integer(_)
                | ExprKind::Float(_)
                | ExprKind::String(_)
        ) {
            self.observe(
                ExpressionKey {
                    start: expression.span.start,
                    end: expression.span.end,
                },
                &result,
                query_field.as_ref(),
            );
        }
        if self.provenance.explains {
            self.provenance.last = query_field;
        }
        result
    }

    fn observe(
        &mut self,
        key: ExpressionKey,
        result: &Result<EvalValue, RuntimeError>,
        query_field: Option<&QueryField>,
    ) {
        let Some(observer) = self.observer.as_deref_mut() else {
            return;
        };
        let value = match result {
            Err(error) => ExpressionValue::Error(error),
            Ok(value) => match value {
                EvalValue::Data(data) => ExpressionValue::Data(data),
                EvalValue::Auth(auth) => ExpressionValue::Auth(auth),
                EvalValue::Query(_) => ExpressionValue::Query(self.request),
                EvalValue::Request => ExpressionValue::Request(self.request),
                EvalValue::Resource(resource) => ExpressionValue::Resource(resource),
                EvalValue::Set(values) => ExpressionValue::Set(values),
                EvalValue::MapDiff(diff) => ExpressionValue::MapDiff(crate::MapDifference {
                    left: &diff.left,
                    right: &diff.right,
                }),
                EvalValue::Bytes { value, .. } => ExpressionValue::Bytes(value),
                _ => ExpressionValue::Symbolic,
            },
        };
        if self.provenance.explains && self.query_branch.is_some() {
            let proof = match (result, query_field) {
                (_, Some(read)) => Some(QueryProof::Field {
                    field: &read.field,
                    constraints: &read.predicates,
                }),
                (Ok(EvalValue::Constraint(constraint)), None) => Some(QueryProof::Field {
                    field: &constraint.field,
                    constraints: &constraint.predicates,
                }),
                (Ok(EvalValue::QueryResource), None) => Some(QueryProof::Resource),
                (Ok(EvalValue::QueryData), None) => Some(QueryProof::Data),
                (Ok(EvalValue::Unknown), None) => Some(QueryProof::Unknown),
                _ => None,
            };
            if let Some(proof) = proof {
                observer.observe_query(key, value, proof);
                return;
            }
        }
        observer.observe(key, value);
    }

    fn eval_expr_inner<'program>(
        &mut self,
        expression: &'program Expr,
        environment: &mut Environment,
        functions: &BTreeMap<String, &'program Function>,
    ) -> Result<EvalValue, RuntimeError> {
        match &expression.kind {
            ExprKind::Null => Ok(EvalValue::Data(Value::Null)),
            ExprKind::Bool(value) => Ok(EvalValue::Data(Value::Bool(*value))),
            ExprKind::Integer(value) => Ok(EvalValue::Data(Value::Integer(*value))),
            ExprKind::Float(value) => Ok(EvalValue::Data(Value::Float(*value))),
            ExprKind::String(value) => Ok(EvalValue::Data(Value::String(value.clone()))),
            ExprKind::List(values) => values
                .iter()
                .map(|value| self.eval_expr(value, environment, functions)?.into_data())
                .collect::<Result<Vec<_>, _>>()
                .map(|values| EvalValue::Data(Value::List(values))),
            ExprKind::Map(entries) => entries
                .iter()
                .map(|(key, value)| {
                    Ok((
                        key.clone(),
                        self.eval_expr(value, environment, functions)?.into_data()?,
                    ))
                })
                .collect::<Result<BTreeMap<_, _>, RuntimeError>>()
                .map(|map| EvalValue::Data(Value::Map(map))),
            ExprKind::Path(parts) => self.eval_path(parts, environment, functions),
            ExprKind::Variable(name) => self.variable(name, environment),
            ExprKind::Field { base, name } => {
                let value = self.eval_expr(base, environment, functions)?;
                self.field(value, name).map_err(|mut error| {
                    // The official emulator places a failed field access at
                    // the expression its member chain starts from: `resource`
                    // in `resource.data.missing` (coverage oracle profile
                    // missing-field; its denials name that column too).
                    let root = member_root(base);
                    error.expression_key.get_or_insert(ExpressionKey {
                        start: root.span.start,
                        end: root.span.end,
                    });
                    error
                })
            }
            ExprKind::Index { base, index } => {
                let base = self.eval_expr(base, environment, functions)?;
                let index = self.eval_expr(index, environment, functions)?;
                self.index(base, index)
            }
            ExprKind::Slice { base, start, end } => {
                let base = self.eval_expr(base, environment, functions)?;
                let start = start
                    .as_deref()
                    .map(|value| self.eval_expr(value, environment, functions))
                    .transpose()?;
                let end = end
                    .as_deref()
                    .map(|value| self.eval_expr(value, environment, functions))
                    .transpose()?;
                slice_value(base, start, end)
            }
            ExprKind::Call { callee, arguments } => {
                self.eval_call(callee, arguments, environment, functions)
            }
            ExprKind::Unary { operator, operand } => {
                let value = self.eval_expr(operand, environment, functions)?;
                eval_unary(*operator, value)
            }
            ExprKind::Binary {
                operator,
                operator_at,
                left,
                right,
            } => self.eval_binary(
                *operator,
                *operator_at,
                left,
                right,
                ExpressionKey {
                    start: expression.span.start,
                    end: expression.span.end,
                },
                environment,
                functions,
            ),
            ExprKind::Is { value, expected } => {
                let value = self.eval_expr(value, environment, functions)?;
                if value.is_symbolic() {
                    return Ok(EvalValue::Unknown);
                }
                Ok(EvalValue::Data(Value::Bool(is_type(&value, *expected))))
            }
            ExprKind::Conditional {
                condition,
                then,
                otherwise,
            } => self.eval_conditional(condition, then, otherwise, environment, functions),
        }
    }

    fn variable(&self, name: &str, environment: &Environment) -> Result<EvalValue, RuntimeError> {
        if let Some(bound) = environment.get(name) {
            return bound.clone();
        }
        let namespace = match name {
            "duration" => Namespace::Duration,
            "firestore" if self.request.service == RulesService::FirebaseStorage => {
                Namespace::Firestore
            }
            "hashing" => Namespace::Hashing,
            "latlng" => Namespace::LatLng,
            "math" => Namespace::Math,
            "timestamp" => Namespace::Timestamp,
            _ => return Err(RuntimeError::new(format!("undefined rules name {name:?}"))),
        };
        Ok(EvalValue::Namespace(namespace))
    }

    fn eval_path<'program>(
        &mut self,
        parts: &'program [PathPart],
        environment: &mut Environment,
        functions: &BTreeMap<String, &'program Function>,
    ) -> Result<EvalValue, RuntimeError> {
        let mut path = String::new();
        for part in parts {
            match part {
                PathPart::Literal(value) => path.push_str(value),
                PathPart::Interpolation(expression) => {
                    let value = self.eval_expr(expression, environment, functions)?;
                    // A list proof has no concrete child document wildcard.
                    // Do not manufacture a path or look up a current result row.
                    if value.is_symbolic() {
                        return Ok(EvalValue::Unknown);
                    }
                    path.push_str(&path_interpolation(value)?);
                }
            }
        }
        Ok(EvalValue::Data(Value::Path(path)))
    }

    /// `get(key, default)` on a query's document data. The official emulator
    /// reads a field that the query's filters constrain (a filter on the
    /// field or on one inside it) and answers the default for any other field.
    /// A key that is a list is a path, read one key at a time the same way
    /// (rules-map-get-v1).
    fn query_get(
        &mut self,
        receiver: EvalValue,
        arguments: Vec<EvalValue>,
    ) -> Result<EvalValue, RuntimeError> {
        let [key, default] = exact_arguments::<2>("get", arguments)?;
        let path = match key {
            EvalValue::Data(Value::String(key)) => vec![key],
            key @ EvalValue::Data(Value::List(_)) => get_path(key)?,
            _ => return Ok(EvalValue::Unknown),
        };
        let mut current = receiver;
        for (depth, key) in path.iter().enumerate() {
            match self.query_names(&current, key) {
                Some(true) => current = self.field(current, key)?,
                Some(false) => return Ok(EvalValue::Data(default.into_data()?)),
                // An equality filter gave the field a value, and the rest of
                // the path reads it as it would any other.
                None => {
                    return match current {
                        EvalValue::Data(value) => Ok(EvalValue::Data(
                            value_at(value, &path[depth..]).unwrap_or(default.into_data()?),
                        )),
                        _ => Ok(EvalValue::Unknown),
                    };
                }
            }
        }
        Ok(current)
    }

    /// Whether the query's branch names `key` in `receiver`, a query's
    /// document data or a map inside it: a filter on that field or on one
    /// inside it, as the official emulator decides `get(key, default)` and
    /// `key in`. `None` for any other receiver.
    fn query_names(&self, receiver: &EvalValue, key: &str) -> Option<bool> {
        let (mut field, predicates) = match receiver {
            EvalValue::Constraint(constraint) => {
                (constraint.field.clone(), constraint.predicates.as_slice())
            }
            EvalValue::QueryData => (Vec::new(), self.query_branch.as_deref().unwrap_or_default()),
            _ => return None,
        };
        field.push(key.to_owned());
        Some(
            predicates
                .iter()
                .any(|predicate| predicate.field.starts_with(&field)),
        )
    }

    fn field(&mut self, base: EvalValue, name: &str) -> Result<EvalValue, RuntimeError> {
        match base {
            EvalValue::QueryResource => Ok(match name {
                "data" => EvalValue::QueryData,
                _ => EvalValue::Unknown,
            }),
            EvalValue::QueryData => {
                let predicates = self.query_branch.as_deref().unwrap_or_default();
                let field = vec![name.to_owned()];
                self.provenance.note(&field, predicates);
                Ok(query_constraints::field_value(field, predicates))
            }
            EvalValue::Constraint(mut constraint) => {
                constraint.field.push(name.to_owned());
                self.provenance
                    .note(&constraint.field, &constraint.predicates);
                Ok(query_constraints::field_value(
                    constraint.field,
                    &constraint.predicates,
                ))
            }
            EvalValue::Unknown => Ok(EvalValue::Unknown),
            EvalValue::Data(Value::Map(map)) => map
                .get(name)
                .cloned()
                .map(EvalValue::Data)
                .ok_or_else(|| RuntimeError::new(format!("map field {name:?} does not exist"))),
            EvalValue::Request => match name {
                "auth" => Ok(self
                    .request
                    .auth
                    .clone()
                    .map_or(EvalValue::Data(Value::Null), EvalValue::Auth)),
                "method" => Ok(EvalValue::data(operation_name(self.request.operation))),
                "time" => Ok(EvalValue::Data(Value::Timestamp(self.request.time))),
                "path" => Ok(EvalValue::Data(Value::Path(self.request.path.clone()))),
                "resource" if self.request.service == RulesService::FirebaseStorage => Ok(self
                    .request
                    .storage_request_resource
                    .as_ref()
                    .map_or(EvalValue::Data(Value::Null), |object| {
                        EvalValue::Data(object.to_value())
                    })),
                "resource" => Ok(self
                    .request
                    .request_resource
                    .clone()
                    .map_or(EvalValue::Data(Value::Null), EvalValue::Resource)),
                "query" if self.request.service == RulesService::CloudFirestore => {
                    Ok(EvalValue::Query(self.request.query.clone()))
                }
                _ => Err(RuntimeError::new(format!(
                    "request field {name:?} does not exist"
                ))),
            },
            EvalValue::Auth(auth) => match name {
                "uid" => Ok(EvalValue::Data(auth.uid.map_or(Value::Null, Value::String))),
                "token" => Ok(EvalValue::Data(Value::Map(auth.token))),
                _ => Err(RuntimeError::new(format!(
                    "auth field {name:?} does not exist"
                ))),
            },
            EvalValue::Query(query) => match name {
                "limit" => Ok(EvalValue::Data(
                    query.limit.map_or(Value::Null, Value::Integer),
                )),
                "offset" => Ok(EvalValue::Data(Value::Integer(query.offset.unwrap_or(0)))),
                "orderBy" => Ok(EvalValue::Data(Value::Map(
                    query
                        .order_by
                        .into_iter()
                        .map(|(field, direction)| (field, Value::String(direction)))
                        .collect(),
                ))),
                _ => Err(RuntimeError::new(format!(
                    "query field {name:?} does not exist"
                ))),
            },
            EvalValue::Resource(resource) => resource_field(resource, name),
            _ => Err(RuntimeError::new(format!(
                "field {name:?} is not available on this value"
            ))),
        }
    }

    /// `base[index]`: a string index on a document or a query's data reads the
    /// field of that name.
    fn index(&mut self, base: EvalValue, index: EvalValue) -> Result<EvalValue, RuntimeError> {
        if matches!(base, EvalValue::QueryData | EvalValue::Constraint(_)) {
            let EvalValue::Data(Value::String(name)) = index else {
                return Ok(EvalValue::Unknown);
            };
            return self.field(base, &name);
        }
        if let (EvalValue::Resource(_), EvalValue::Data(Value::String(name))) = (&base, &index) {
            return self.field(base, name);
        }
        index_value(base, index)
    }

    fn eval_call<'program>(
        &mut self,
        callee: &'program Expr,
        arguments: &'program [Expr],
        environment: &mut Environment,
        functions: &BTreeMap<String, &'program Function>,
    ) -> Result<EvalValue, RuntimeError> {
        if let ExprKind::Variable(name) = &callee.kind {
            if let Some(function) = functions.get(name) {
                // Every argument is evaluated, and one that fails is bound
                // with its error: the call goes on, and the error is raised
                // only where the function reads that parameter.
                let values = arguments
                    .iter()
                    .map(|argument| self.eval_expr(argument, environment, functions))
                    .collect::<Vec<_>>();
                // Charged once, as it is entered, not again for its value.
                self.charge(None)?;
                return self.call_user_function(function, values, environment, functions);
            }
            let values = arguments
                .iter()
                .map(|argument| self.eval_expr(argument, environment, functions))
                .collect::<Result<Vec<_>, _>>()?;
            let value = self.call_builtin(name, values)?;
            self.charge(None)?;
            return Ok(value);
        }
        if let ExprKind::Field { base, name } = &callee.kind {
            let receiver = self.eval_expr(base, environment, functions)?;
            let values = arguments
                .iter()
                .map(|argument| self.eval_expr(argument, environment, functions))
                .collect::<Result<Vec<_>, _>>()?;
            let value = if matches!(receiver, EvalValue::Namespace(Namespace::Firestore)) {
                self.firestore_namespace(name, values)
            } else if name == "get"
                && matches!(receiver, EvalValue::QueryData | EvalValue::Constraint(_))
            {
                self.query_get(receiver, values)
            } else {
                call_method(receiver, name, values)
            }?;
            self.charge(None)?;
            return Ok(value);
        }
        Err(RuntimeError::new("rules call target is not callable"))
    }

    fn call_user_function<'program>(
        &mut self,
        function: &'program Function,
        arguments: Vec<Result<EvalValue, RuntimeError>>,
        caller_environment: &Environment,
        functions: &BTreeMap<String, &'program Function>,
    ) -> Result<EvalValue, RuntimeError> {
        if function.parameters.len() != arguments.len() {
            return Err(RuntimeError::new(format!(
                "function expected {} arguments but received {}",
                function.parameters.len(),
                arguments.len()
            )));
        }
        if self.call_depth > MAXIMUM_FUNCTION_CALL_DEPTH {
            return Err(RuntimeError::new(
                "maximum allowed call depth of 20 is reached",
            ));
        }
        self.call_depth += 1;
        // Lexical scope: the function sees `request`, `resource` and the
        // wildcards of its enclosing match blocks, never the caller's other
        // bindings (storage-rules-v1 fn-service-level-inherits-binding).
        let mut environment = caller_environment
            .iter()
            .filter(|(name, _)| {
                *name == "request" || *name == "resource" || function.scope.contains(name)
            })
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect::<Environment>();
        for (name, value) in function.parameters.iter().zip(arguments) {
            environment.insert(name.clone(), value);
        }
        let result = (|| {
            for (name, expression) in &function.lets {
                // A `let` is bound like an argument, with its error when it
                // fails, and costs one expression more than its value.
                let value = self.eval_expr(expression, &mut environment, functions);
                self.charge(Some(ExpressionKey {
                    start: expression.span.start,
                    end: expression.span.end,
                }))?;
                environment.insert(name.clone(), value);
            }
            self.eval_expr(&function.result, &mut environment, functions)
        })();
        self.call_depth -= 1;
        if !function.lets.is_empty() {
            self.observe(
                ExpressionKey {
                    start: function.body_start,
                    end: function.result.span.end,
                },
                &result,
                None,
            );
        }
        result
    }

    fn call_builtin(
        &mut self,
        name: &str,
        arguments: Vec<EvalValue>,
    ) -> Result<EvalValue, RuntimeError> {
        match name {
            "debug" => one_argument(name, arguments),
            "string" => {
                let value = one_argument(name, arguments)?;
                Ok(EvalValue::data(string_coercion(value)?))
            }
            "int" => match one_argument(name, arguments)? {
                EvalValue::Data(Value::Integer(value)) => {
                    Ok(EvalValue::Data(Value::Integer(value)))
                }
                EvalValue::Data(Value::Float(value)) => {
                    if value.is_finite() && value.trunc().abs() < 9.2e18 {
                        #[allow(clippy::cast_possible_truncation)]
                        Ok(EvalValue::Data(Value::Integer(value.trunc() as i64)))
                    } else {
                        Err(RuntimeError::new("float cannot be converted to an int"))
                    }
                }
                EvalValue::Data(Value::String(value)) => value
                    .trim()
                    .parse::<i64>()
                    .map(|value| EvalValue::Data(Value::Integer(value)))
                    .map_err(|_| RuntimeError::new(format!("string {value:?} is not an int"))),
                _ => Err(RuntimeError::new("value cannot be converted to an int")),
            },
            "float" => match one_argument(name, arguments)? {
                #[allow(clippy::cast_precision_loss)]
                EvalValue::Data(Value::Integer(value)) => {
                    Ok(EvalValue::Data(Value::Float(value as f64)))
                }
                EvalValue::Data(Value::Float(value)) => Ok(EvalValue::Data(Value::Float(value))),
                EvalValue::Data(Value::String(value)) => value
                    .trim()
                    .parse::<f64>()
                    .map(|value| EvalValue::Data(Value::Float(value)))
                    .map_err(|_| RuntimeError::new(format!("string {value:?} is not a float"))),
                _ => Err(RuntimeError::new("value cannot be converted to a float")),
            },
            "path" => {
                let argument = one_argument(name, arguments)?;
                if argument.is_symbolic() {
                    return Ok(EvalValue::Unknown);
                }
                match argument {
                    EvalValue::Data(Value::String(text)) => {
                        path_from_text(&text).map(|path| EvalValue::Data(Value::Path(path)))
                    }
                    _ => Err(RuntimeError::new("path() requires a string")),
                }
            }
            "get" | "exists" | "getAfter"
                if self.request.service == RulesService::FirebaseStorage =>
            {
                // Storage rules reach Cloud Firestore only through the
                // `firestore` namespace (storage-rules-v1 fs-bare-get-unavailable).
                Err(RuntimeError::new(format!(
                    "Function not found error: Name: [{name}]"
                )))
            }
            "get" | "exists" | "getAfter" => {
                let argument = one_argument(name, arguments)?;
                if argument.is_symbolic() {
                    return Ok(EvalValue::Unknown);
                }
                let path = data_path(argument)?;
                let after = name == "getAfter";
                let resource = self.document(path, after, true)?;
                if name == "exists" {
                    Ok(EvalValue::Data(Value::Bool(resource.is_some())))
                } else {
                    // A missing document is null, so `get(path) == null`
                    // holds and reading a field of it is the error
                    // (rules-binding-errors-v1 missing/*).
                    Ok(resource.map_or(EvalValue::Data(Value::Null), EvalValue::Resource))
                }
            }
            _ => Err(RuntimeError::new(format!(
                "undefined rules function {name:?}"
            ))),
        }
    }

    /// `firestore.get` / `firestore.exists` under `service firebase.storage`.
    /// The official runtime answers at least 21 distinct accesses in one
    /// request (storage-rules-v1 firestore-access-limits), so no Firestore
    /// access budget applies; the per-request cache still does.
    fn firestore_namespace(
        &mut self,
        name: &str,
        arguments: Vec<EvalValue>,
    ) -> Result<EvalValue, RuntimeError> {
        match name {
            "get" | "exists" => {
                let path = data_path(one_argument(name, arguments)?)?;
                let resource = self.document(path, false, false)?;
                if name == "exists" {
                    return Ok(EvalValue::Data(Value::Bool(resource.is_some())));
                }
                resource.map_or_else(
                    || Err(RuntimeError::new("Null value error")),
                    |resource| Ok(EvalValue::Data(storage_document_value(resource))),
                )
            }
            _ => Err(RuntimeError::new(format!(
                "Function not found error: Name: [firestore.{name}]"
            ))),
        }
    }

    fn document(
        &mut self,
        path: String,
        after: bool,
        limited: bool,
    ) -> Result<Option<Resource>, RuntimeError> {
        let cache = if after {
            &mut self.state.after_cache
        } else {
            &mut self.state.current_cache
        };
        if let Some(resource) = cache.get(&path) {
            self.state.document_cache_hits += 1;
            return Ok(resource.clone());
        }
        if limited && self.operation_document_accesses >= SINGLE_REQUEST_ACCESS_LIMIT {
            return Err(RuntimeError::new(format!(
                "maximum of {SINGLE_REQUEST_ACCESS_LIMIT} document access calls for one operation is exceeded"
            )));
        }
        if limited && self.state.document_accesses >= self.state.maximum_accesses {
            return Err(RuntimeError::new(format!(
                "maximum of {} document access calls is exceeded",
                self.state.maximum_accesses
            )));
        }
        self.operation_document_accesses += 1;
        self.state.document_accesses += 1;
        let resource = if after {
            self.access.get_after(&path)
        } else {
            self.access.get(&path)
        }
        .map_err(|error| RuntimeError::new(format!("document access failed: {error}")))?;
        cache.insert(path, resource.clone());
        Ok(resource)
    }

    fn eval_conditional<'program>(
        &mut self,
        condition: &'program Expr,
        then: &'program Expr,
        otherwise: &'program Expr,
        environment: &mut Environment,
        functions: &BTreeMap<String, &'program Function>,
    ) -> Result<EvalValue, RuntimeError> {
        // Only the taken branch runs. A query proof that cannot decide the
        // condition takes neither, even when both would prove the query.
        let condition = self.eval_expr(condition, environment, functions)?;
        if self.query_branch.is_some() && condition.is_symbolic() {
            return Ok(EvalValue::Unknown);
        }
        let taken = if data_bool(condition)? {
            then
        } else {
            otherwise
        };
        self.eval_expr(taken, environment, functions)
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_binary<'program>(
        &mut self,
        operator: BinaryOperator,
        operator_at: usize,
        left: &'program Expr,
        right: &'program Expr,
        key: ExpressionKey,
        environment: &mut Environment,
        functions: &BTreeMap<String, &'program Function>,
    ) -> Result<EvalValue, RuntimeError> {
        if self.query_branch.is_some()
            && matches!(operator, BinaryOperator::And | BinaryOperator::Or)
        {
            let left = self
                .eval_expr(left, environment, functions)
                .and_then(query_boolean);
            let terminal = operator == BinaryOperator::Or;
            if matches!(&left, Ok(EvalValue::Data(Value::Bool(value))) if *value == terminal) {
                return left;
            }
            // Official query proofs allow an independent true OR / false AND
            // branch to dominate unknowns and runtime errors. Keep the failed
            // branch's error unless the other operand actually proves that
            // terminal value. Access caches and all budgets remain shared.
            let right = match self.charge(Some(operator_key(operator_at))) {
                Ok(()) => self
                    .eval_expr(right, environment, functions)
                    .and_then(query_boolean),
                Err(error) => Err(error),
            };
            if matches!(&right, Ok(EvalValue::Data(Value::Bool(value))) if *value == terminal)
                || matches!(&left, Ok(EvalValue::Data(Value::Bool(_))))
            {
                return right;
            }
            left?;
            right?;
            return Ok(EvalValue::Unknown);
        }
        if matches!(operator, BinaryOperator::And | BinaryOperator::Or) {
            // Production is three-valued over runtime errors: a false operand
            // decides `&&` and a true operand decides `||` even when the other
            // operand errors; otherwise the first error stands
            // (storage-rules-v1 fn-error-*). The left operand short-circuits
            // when it decides, so the right side is not evaluated then.
            let terminal = operator == BinaryOperator::Or;
            let left = self
                .eval_expr(left, environment, functions)
                .and_then(data_bool);
            if left == Ok(terminal) {
                return Ok(EvalValue::Data(Value::Bool(terminal)));
            }
            // Going on to the right operand is a step of its own, failing at
            // the operator (production's `balanced-expression-terms-175`).
            let right = match self.charge(Some(operator_key(operator_at))) {
                Ok(()) => self
                    .eval_expr(right, environment, functions)
                    .and_then(data_bool),
                Err(error) => Err(error),
            };
            return match (left, right) {
                (_, Ok(value)) if value == terminal => Ok(EvalValue::Data(Value::Bool(terminal))),
                (Ok(_), Ok(value)) => Ok(EvalValue::Data(Value::Bool(value))),
                (Err(error), _) | (Ok(_), Err(error)) => Err(error),
            };
        }
        // A literal operand is charged before the other operand is evaluated
        // (`request.auth.token.n >= 122` runs out at `122` with `request`
        // not yet evaluated, production's `balanced-expression-terms-150`).
        let literal_first = is_literal(right);
        if literal_first {
            self.charge(Some(ExpressionKey {
                start: right.span.start,
                end: right.span.end,
            }))?;
        }
        let left = self.eval_expr(left, environment, functions)?;
        let left_field = self.provenance.last.take();
        let right = match literal_value(right) {
            Some(value) => value,
            None => self.eval_expr(right, environment, functions)?,
        };
        let right_field = self.provenance.last.take();
        // A query's document data, and each map inside it, holds the fields
        // its filters name, as the official emulator answers, so
        // `'f' in resource.data` and `'g' in resource.data.f` are decided. A
        // field is a map when a filter names one inside it; a filter on the
        // field itself, such as `array-contains`, leaves `in` to the proof.
        if operator == BinaryOperator::In
            && let EvalValue::Data(Value::String(key)) = &left
            && is_query_map(&right)
            && let Some(named) = self.query_names(&right, key)
        {
            return Ok(EvalValue::data(named));
        }
        if self.provenance.explains
            && self.query_branch.is_some()
            && let Some((field, operator_needed, value)) =
                query_comparison(operator, &left, left_field, &right, right_field)
        {
            let result = eval_binary_values(operator, left, right);
            let proven = match &result {
                Ok(EvalValue::Data(Value::Bool(false))) => Some(Some(false)),
                Ok(EvalValue::Unknown) => Some(None),
                _ => None,
            };
            if let (Some(proven), Some(observer)) = (proven, self.observer.as_deref_mut()) {
                observer.observe_query_comparison(QueryComparison {
                    key,
                    field: &field.field,
                    operator: operator_needed,
                    value: &value,
                    constraints: &field.predicates,
                    proven,
                });
            }
            return result;
        }
        eval_binary_values(operator, left, right)
    }
}

/// The filter a query would need for a comparison between one document field
/// and a concrete value, oriented with the field on the left. `None` for any
/// other comparison: two fields, two concrete values, or a non-comparison.
fn query_comparison(
    operator: BinaryOperator,
    left: &EvalValue,
    left_field: Option<QueryField>,
    right: &EvalValue,
    right_field: Option<QueryField>,
) -> Option<(QueryField, ConstraintOperator, Value)> {
    let read = |value: &EvalValue, field: Option<QueryField>| {
        field.or_else(|| match value {
            EvalValue::Constraint(constraint) => Some(QueryField {
                field: constraint.field.clone(),
                predicates: constraint.predicates.clone(),
            }),
            _ => None,
        })
    };
    let (field, value, reversed) = match (read(left, left_field), read(right, right_field)) {
        (Some(field), None) => (field, right, false),
        (None, Some(field)) => (field, left, true),
        _ => return None,
    };
    let EvalValue::Data(value) = value else {
        return None;
    };
    let needed = match (operator, reversed) {
        (BinaryOperator::Equal, _) => ConstraintOperator::Equal,
        (BinaryOperator::NotEqual, _) => ConstraintOperator::NotEqual,
        (BinaryOperator::Less, false) | (BinaryOperator::Greater, true) => ConstraintOperator::Less,
        (BinaryOperator::LessEqual, false) | (BinaryOperator::GreaterEqual, true) => {
            ConstraintOperator::LessEqual
        }
        (BinaryOperator::Greater, false) | (BinaryOperator::Less, true) => {
            ConstraintOperator::Greater
        }
        (BinaryOperator::GreaterEqual, false) | (BinaryOperator::LessEqual, true) => {
            ConstraintOperator::GreaterEqual
        }
        (BinaryOperator::In, false) => ConstraintOperator::In,
        (BinaryOperator::In, true) => ConstraintOperator::ArrayContains,
        _ => return None,
    };
    Some((field, needed, value.clone()))
}

fn query_boolean(value: EvalValue) -> Result<EvalValue, RuntimeError> {
    if matches!(value, EvalValue::Data(Value::Bool(_))) || value.is_symbolic() {
        Ok(value)
    } else {
        Err(RuntimeError::new("logical operand is not a boolean"))
    }
}

fn operation_matches(operation: Operation, requested: RequestOperation) -> bool {
    matches!(
        (operation, requested),
        (Operation::Get, RequestOperation::Get)
            | (Operation::List, RequestOperation::List)
            | (Operation::Create, RequestOperation::Create)
            | (Operation::Update, RequestOperation::Update)
            | (Operation::Delete, RequestOperation::Delete)
    )
}

fn operation_name(operation: RequestOperation) -> &'static str {
    match operation {
        RequestOperation::Get => "get",
        RequestOperation::List => "list",
        RequestOperation::Create => "create",
        RequestOperation::Update => "update",
        RequestOperation::Delete => "delete",
    }
}

/// The map returned by `firestore.get` under `service firebase.storage`:
/// `data`, `id` and the accessor-supplied `__name__`
/// (storage-rules-v1 firestore-document-shape).
fn storage_document_value(resource: Resource) -> Value {
    let id = resource
        .name
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_owned();
    let mut map = BTreeMap::new();
    map.insert("data".to_owned(), Value::Map(resource.data));
    map.insert("id".to_owned(), Value::String(id));
    map.insert("__name__".to_owned(), Value::Path(resource.name));
    Value::Map(map)
}

pub(crate) fn match_pattern(
    pattern: &[PatternSegment],
    path: &str,
) -> Option<BTreeMap<String, Value>> {
    let path = path.trim_matches('/');
    let segments = if path.is_empty() {
        Vec::new()
    } else {
        path.split('/').collect::<Vec<_>>()
    };
    match_pattern_from(pattern, &segments, 0, 0, BTreeMap::new())
}

fn match_pattern_from(
    pattern: &[PatternSegment],
    path: &[&str],
    pattern_index: usize,
    path_index: usize,
    bindings: BTreeMap<String, Value>,
) -> Option<BTreeMap<String, Value>> {
    if pattern_index == pattern.len() {
        return (path_index == path.len()).then_some(bindings);
    }
    match &pattern[pattern_index] {
        PatternSegment::Literal(expected) => {
            if path.get(path_index).copied() != Some(expected.as_str()) {
                return None;
            }
            match_pattern_from(pattern, path, pattern_index + 1, path_index + 1, bindings)
        }
        PatternSegment::Wildcard(name) => {
            let value = path.get(path_index)?;
            let mut bindings = bindings;
            bindings.insert(name.clone(), Value::String((*value).to_owned()));
            match_pattern_from(pattern, path, pattern_index + 1, path_index + 1, bindings)
        }
        PatternSegment::RecursiveWildcard(name) => {
            for end in path_index..=path.len() {
                let mut candidate = bindings.clone();
                candidate.insert(
                    name.clone(),
                    Value::Path(format!("/{}", path[path_index..end].join("/"))),
                );
                if let Some(candidate) =
                    match_pattern_from(pattern, path, pattern_index + 1, end, candidate)
                {
                    return Some(candidate);
                }
            }
            None
        }
    }
}

fn resource_field(resource: Resource, name: &str) -> Result<EvalValue, RuntimeError> {
    match name {
        "data" => Ok(EvalValue::Data(Value::Map(resource.data))),
        "id" => Ok(EvalValue::data(
            resource.name.rsplit('/').next().unwrap_or_default(),
        )),
        "__name__" => Ok(EvalValue::Data(Value::Path(rules_document_name(
            resource.name,
        )))),
        "createTime" => resource.create_time.map_or_else(
            || Err(RuntimeError::new("resource createTime is unavailable")),
            |value| Ok(EvalValue::Data(Value::Timestamp(value))),
        ),
        "updateTime" => resource.update_time.map_or_else(
            || Err(RuntimeError::new("resource updateTime is unavailable")),
            |value| Ok(EvalValue::Data(Value::Timestamp(value))),
        ),
        _ => Err(RuntimeError::new(format!(
            "resource field {name:?} does not exist"
        ))),
    }
}

/// A document's name as rules see it: `/databases/{database}/documents/...`,
/// with no project, whichever form the store names it in.
fn rules_document_name(name: String) -> String {
    match name
        .strip_prefix("projects/")
        .and_then(|rest| rest.split_once('/'))
    {
        Some((_, rest)) => format!("/{rest}"),
        None => name,
    }
}

/// The text of a path as `path()` reads it: its leading slash is optional and
/// always there afterwards, and no segment may be empty.
fn path_from_text(text: &str) -> Result<String, RuntimeError> {
    let invalid = || RuntimeError::new(format!("{text:?} is not a valid path"));
    let segments = text.strip_prefix('/').unwrap_or(text);
    if segments.split('/').any(str::is_empty) {
        return Err(invalid());
    }
    let decoded = decode_path_text(segments).ok_or_else(invalid)?;
    Ok(format!("/{decoded}"))
}

/// A value as one segment of a path: a slash in it stays inside the segment.
fn segment_text(value: &EvalValue) -> Result<String, RuntimeError> {
    match value {
        EvalValue::Data(Value::String(value)) => Ok(value.replace('/', &SEGMENT_SLASH.to_string())),
        EvalValue::Data(Value::Integer(value)) => Ok(value.to_string()),
        EvalValue::Data(Value::Float(value)) => Ok(value.to_string()),
        EvalValue::Data(Value::Bool(value)) => Ok(value.to_string()),
        EvalValue::Data(Value::Null) => Ok("null".to_owned()),
        _ => Err(RuntimeError::new(
            "a path segment must be a string, number, bool or null",
        )),
    }
}

/// `path.bind(map)`: a segment `{key}` takes that value, and every key must be
/// used and every such segment bound.
fn path_method(
    path: &str,
    name: &str,
    arguments: Vec<EvalValue>,
) -> Result<EvalValue, RuntimeError> {
    if name != "bind" {
        return Err(RuntimeError::new(format!(
            "method {name:?} is not available on a path"
        )));
    }
    let values = data_map(one_argument(name, arguments)?)?;
    let mut unused = values.keys().map(String::as_str).collect::<BTreeSet<_>>();
    let mut bound = String::new();
    for segment in path_segments(path) {
        bound.push('/');
        match segment
            .strip_prefix('{')
            .and_then(|segment| segment.strip_suffix('}'))
        {
            Some(key) => {
                let value = values
                    .get(key)
                    .ok_or_else(|| RuntimeError::new(format!("path binds no value for {key:?}")))?;
                unused.remove(key);
                bound.push_str(&segment_text(&EvalValue::Data(value.clone()))?);
            }
            None => bound.push_str(segment),
        }
    }
    if let Some(key) = unused.first() {
        return Err(RuntimeError::new(format!(
            "path has no segment for {key:?}"
        )));
    }
    Ok(EvalValue::Data(Value::Path(bound)))
}

fn one_argument(name: &str, arguments: Vec<EvalValue>) -> Result<EvalValue, RuntimeError> {
    let [value]: [EvalValue; 1] = arguments.try_into().map_err(|arguments: Vec<_>| {
        RuntimeError::new(format!(
            "function {name:?} expected one argument but received {}",
            arguments.len()
        ))
    })?;
    Ok(value)
}

fn exact_arguments<const N: usize>(
    name: &str,
    arguments: Vec<EvalValue>,
) -> Result<[EvalValue; N], RuntimeError> {
    arguments.try_into().map_err(|arguments: Vec<_>| {
        RuntimeError::new(format!(
            "function {name:?} expected {N} arguments but received {}",
            arguments.len()
        ))
    })
}

#[allow(clippy::needless_pass_by_value)]
fn data_bool(value: EvalValue) -> Result<bool, RuntimeError> {
    match value {
        EvalValue::Data(Value::Bool(value)) => Ok(value),
        _ => Err(RuntimeError::new("expected a boolean value")),
    }
}

#[allow(clippy::needless_pass_by_value)]
fn data_integer(value: EvalValue) -> Result<i64, RuntimeError> {
    match value {
        EvalValue::Data(Value::Integer(value)) => Ok(value),
        _ => Err(RuntimeError::new("expected an integer value")),
    }
}

#[allow(clippy::needless_pass_by_value)]
fn data_number(value: EvalValue) -> Result<Number, RuntimeError> {
    match value {
        EvalValue::Data(Value::Integer(value)) => Ok(Number::Integer(value)),
        EvalValue::Data(Value::Float(value)) => Ok(Number::Float(value)),
        _ => Err(RuntimeError::new("expected a numeric value")),
    }
}

fn data_string(value: EvalValue) -> Result<String, RuntimeError> {
    match value {
        EvalValue::Data(Value::String(value)) => Ok(value),
        _ => Err(RuntimeError::new("expected a string value")),
    }
}

/// The key of `get(key, default)` as a path: a string is one key, and a list
/// of strings is a key for each map on the way in. A list holding anything
/// else is an error wherever the path would have ended (rules-map-get-v1).
fn get_path(key: EvalValue) -> Result<Vec<String>, RuntimeError> {
    let expected = || RuntimeError::new("expected a string or a list of strings as the key");
    match key {
        EvalValue::Data(Value::String(key)) => Ok(vec![key]),
        EvalValue::Data(Value::List(keys)) => keys
            .into_iter()
            .map(|key| match key {
                Value::String(key) => Ok(key),
                _ => Err(expected()),
            })
            .collect(),
        _ => Err(expected()),
    }
}

/// The value `path` leads to from `value`, each key read from a map: `None`
/// where a key is absent or is asked of a value that is not a map. The empty
/// path is the value itself.
fn value_at(value: Value, path: &[String]) -> Option<Value> {
    let mut current = value;
    for key in path {
        let Value::Map(mut map) = current else {
            return None;
        };
        current = map.remove(key)?;
    }
    Some(current)
}

fn data_path(value: EvalValue) -> Result<String, RuntimeError> {
    match value {
        EvalValue::Data(Value::Path(value)) => Ok(value),
        _ => Err(RuntimeError::new("expected a path value")),
    }
}

fn data_list(value: EvalValue) -> Result<Vec<Value>, RuntimeError> {
    match value {
        EvalValue::Data(Value::List(value)) | EvalValue::Set(value) => Ok(value),
        _ => Err(RuntimeError::new("expected a list or set value")),
    }
}

fn data_map(value: EvalValue) -> Result<BTreeMap<String, Value>, RuntimeError> {
    match value {
        EvalValue::Data(Value::Map(value)) => Ok(value),
        _ => Err(RuntimeError::new("expected a map value")),
    }
}

fn data_bytes(value: EvalValue) -> Result<Vec<u8>, RuntimeError> {
    match value {
        EvalValue::Data(Value::Bytes(value)) | EvalValue::Bytes { value, .. } => Ok(value),
        _ => Err(RuntimeError::new("expected a bytes value")),
    }
}

fn path_interpolation(value: EvalValue) -> Result<String, RuntimeError> {
    match value {
        // A path adds its segments, where any other value is one segment.
        EvalValue::Data(Value::Path(path)) => Ok(path.trim_start_matches('/').to_owned()),
        value => segment_text(&value),
    }
}

fn string_coercion(value: EvalValue) -> Result<String, RuntimeError> {
    match value {
        EvalValue::Data(Value::Path(path)) => Ok(path.replace(SEGMENT_SLASH, "/")),
        EvalValue::Data(Value::String(value)) => Ok(value),
        EvalValue::Data(Value::Integer(value)) => Ok(value.to_string()),
        EvalValue::Data(Value::Float(value)) => Ok(value.to_string()),
        EvalValue::Data(Value::Bool(value)) => Ok(value.to_string()),
        EvalValue::Data(Value::Null) => Ok("null".to_owned()),
        _ => Err(RuntimeError::new("value cannot be converted to a string")),
    }
}

fn eval_unary(operator: UnaryOperator, value: EvalValue) -> Result<EvalValue, RuntimeError> {
    if value.is_symbolic() {
        return Ok(EvalValue::Unknown);
    }
    match operator {
        UnaryOperator::Not => Ok(EvalValue::Data(Value::Bool(!data_bool(value)?))),
        UnaryOperator::Negate => match data_number(value)? {
            Number::Integer(value) => value.checked_neg().map_or_else(
                || Err(RuntimeError::new("integer negation overflow")),
                |value| Ok(EvalValue::Data(Value::Integer(value))),
            ),
            Number::Float(value) => Ok(EvalValue::Data(Value::Float(-value))),
        },
    }
}

fn eval_binary_values(
    operator: BinaryOperator,
    left: EvalValue,
    right: EvalValue,
) -> Result<EvalValue, RuntimeError> {
    if let Some(proof) = query_constraints::binary(operator, &left, &right) {
        return Ok(proof);
    }
    match operator {
        BinaryOperator::Equal => Ok(EvalValue::Data(Value::Bool(eval_equal(&left, &right)))),
        BinaryOperator::NotEqual => Ok(EvalValue::Data(Value::Bool(!eval_equal(&left, &right)))),
        BinaryOperator::Less
        | BinaryOperator::LessEqual
        | BinaryOperator::Greater
        | BinaryOperator::GreaterEqual => {
            let ordering = eval_compare(&left, &right)?;
            let value = match operator {
                BinaryOperator::Less => ordering == Ordering::Less,
                BinaryOperator::LessEqual => ordering != Ordering::Greater,
                BinaryOperator::Greater => ordering == Ordering::Greater,
                BinaryOperator::GreaterEqual => ordering != Ordering::Less,
                _ => unreachable!(),
            };
            Ok(EvalValue::Data(Value::Bool(value)))
        }
        BinaryOperator::In => {
            let needle = left.into_data()?;
            let contains = match right {
                EvalValue::Data(Value::List(values)) | EvalValue::Set(values) => {
                    values.iter().any(|value| rules_equal(&needle, value))
                }
                EvalValue::Data(Value::Map(values)) => match needle {
                    Value::String(key) => values.contains_key(&key),
                    _ => false,
                },
                _ => return Err(RuntimeError::new("right side of 'in' is not a list or map")),
            };
            Ok(EvalValue::Data(Value::Bool(contains)))
        }
        BinaryOperator::Add => eval_add(left, right),
        BinaryOperator::Subtract => eval_subtract(left, right),
        BinaryOperator::Multiply => numeric_binary(
            left,
            right,
            i64::checked_mul,
            |left, right| left * right,
            "multiplication overflow",
        ),
        BinaryOperator::Divide => match (data_number(left)?, data_number(right)?) {
            (Number::Integer(left), Number::Integer(right)) => {
                if right == 0 {
                    return Err(RuntimeError::new("division by zero"));
                }
                left.checked_div(right).map_or_else(
                    || Err(RuntimeError::new("integer division overflow")),
                    |value| Ok(EvalValue::Data(Value::Integer(value))),
                )
            }
            (left, right) => {
                let right = right.to_f64();
                if right == 0.0 {
                    return Err(RuntimeError::new("division by zero"));
                }
                Ok(EvalValue::Data(Value::Float(left.to_f64() / right)))
            }
        },
        BinaryOperator::Remainder => {
            let left = data_integer(left)?;
            let right = data_integer(right)?;
            if right == 0 {
                return Err(RuntimeError::new("remainder by zero"));
            }
            left.checked_rem(right).map_or_else(
                || Err(RuntimeError::new("integer remainder overflow")),
                |value| Ok(EvalValue::Data(Value::Integer(value))),
            )
        }
        BinaryOperator::And | BinaryOperator::Or => unreachable!(),
    }
}

#[derive(Clone, Copy, Debug)]
enum Number {
    Integer(i64),
    Float(f64),
}

impl Number {
    #[allow(clippy::cast_precision_loss)]
    fn to_f64(self) -> f64 {
        match self {
            Self::Integer(value) => value as f64,
            Self::Float(value) => value,
        }
    }
}

fn numeric_binary(
    left: EvalValue,
    right: EvalValue,
    integer: impl FnOnce(i64, i64) -> Option<i64>,
    float: impl FnOnce(f64, f64) -> f64,
    overflow: &str,
) -> Result<EvalValue, RuntimeError> {
    match (data_number(left)?, data_number(right)?) {
        (Number::Integer(left), Number::Integer(right)) => integer(left, right).map_or_else(
            || Err(RuntimeError::new(overflow)),
            |value| Ok(EvalValue::Data(Value::Integer(value))),
        ),
        (left, right) => Ok(EvalValue::Data(Value::Float(float(
            left.to_f64(),
            right.to_f64(),
        )))),
    }
}

fn eval_add(left: EvalValue, right: EvalValue) -> Result<EvalValue, RuntimeError> {
    match (left, right) {
        (EvalValue::Data(Value::String(mut left)), EvalValue::Data(Value::String(right))) => {
            left.push_str(&right);
            Ok(EvalValue::Data(Value::String(left)))
        }
        (EvalValue::Data(Value::List(mut left)), EvalValue::Data(Value::List(right))) => {
            left.extend(right);
            Ok(EvalValue::Data(Value::List(left)))
        }
        (
            EvalValue::Data(Value::Timestamp(timestamp)),
            EvalValue::Data(Value::Duration(duration)),
        )
        | (
            EvalValue::Data(Value::Duration(duration)),
            EvalValue::Data(Value::Timestamp(timestamp)),
        ) => add_timestamp_duration(timestamp, duration)
            .map(|value| EvalValue::Data(Value::Timestamp(value))),
        (EvalValue::Data(Value::Duration(left)), EvalValue::Data(Value::Duration(right))) => {
            let total = left
                .total_nanoseconds()
                .checked_add(right.total_nanoseconds())
                .ok_or_else(|| RuntimeError::new("duration addition overflow"))?;
            Ok(EvalValue::Data(Value::Duration(
                RulesDuration::from_nanoseconds(total),
            )))
        }
        (left, right) => numeric_binary(
            left,
            right,
            i64::checked_add,
            |left, right| left + right,
            "integer addition overflow",
        ),
    }
}

fn eval_subtract(left: EvalValue, right: EvalValue) -> Result<EvalValue, RuntimeError> {
    match (left, right) {
        (EvalValue::Data(Value::Timestamp(left)), EvalValue::Data(Value::Timestamp(right))) => {
            let left = i128::from(left.seconds()) * 1_000_000_000 + i128::from(left.nanoseconds());
            let right =
                i128::from(right.seconds()) * 1_000_000_000 + i128::from(right.nanoseconds());
            Ok(EvalValue::Data(Value::Duration(
                RulesDuration::from_nanoseconds(left - right),
            )))
        }
        (
            EvalValue::Data(Value::Timestamp(timestamp)),
            EvalValue::Data(Value::Duration(duration)),
        ) => {
            let negated = RulesDuration::from_nanoseconds(-duration.total_nanoseconds());
            add_timestamp_duration(timestamp, negated)
                .map(|value| EvalValue::Data(Value::Timestamp(value)))
        }
        (EvalValue::Data(Value::Duration(left)), EvalValue::Data(Value::Duration(right))) => {
            let total = left
                .total_nanoseconds()
                .checked_sub(right.total_nanoseconds())
                .ok_or_else(|| RuntimeError::new("duration subtraction overflow"))?;
            Ok(EvalValue::Data(Value::Duration(
                RulesDuration::from_nanoseconds(total),
            )))
        }
        (left, right) => numeric_binary(
            left,
            right,
            i64::checked_sub,
            |left, right| left - right,
            "integer subtraction overflow",
        ),
    }
}

fn add_timestamp_duration(
    timestamp: Timestamp,
    duration: RulesDuration,
) -> Result<Timestamp, RuntimeError> {
    let total =
        i128::from(timestamp.seconds()) * 1_000_000_000 + i128::from(timestamp.nanoseconds());
    let total = total
        .checked_add(duration.total_nanoseconds())
        .ok_or_else(|| RuntimeError::new("timestamp arithmetic overflow"))?;
    let seconds = total.div_euclid(1_000_000_000);
    let nanos = total.rem_euclid(1_000_000_000);
    Ok(Timestamp::new(
        i64::try_from(seconds).map_err(|_| RuntimeError::new("timestamp is outside range"))?,
        u32::try_from(nanos).map_err(|_| RuntimeError::new("timestamp is outside range"))?,
    ))
}

fn eval_equal(left: &EvalValue, right: &EvalValue) -> bool {
    match (left, right) {
        (EvalValue::Data(left), EvalValue::Data(right)) => rules_equal(left, right),
        (EvalValue::Bytes { value: left, .. }, EvalValue::Bytes { value: right, .. })
        | (EvalValue::Bytes { value: left, .. }, EvalValue::Data(Value::Bytes(right)))
        | (EvalValue::Data(Value::Bytes(left)), EvalValue::Bytes { value: right, .. }) => {
            left == right
        }
        (EvalValue::Set(left), EvalValue::Set(right)) => set_equal(left, right),
        _ => false,
    }
}

#[allow(clippy::cast_precision_loss, clippy::float_cmp)]
pub(crate) fn rules_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Integer(left), Value::Float(right))
        | (Value::Float(right), Value::Integer(left)) => {
            right.is_finite() && right.fract() == 0.0 && (*left as f64) == *right
        }
        (Value::Float(left), Value::Float(right)) if left.is_nan() && right.is_nan() => true,
        (Value::List(left), Value::List(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| rules_equal(left, right))
        }
        (Value::Map(left), Value::Map(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .all(|(key, left)| right.get(key).is_some_and(|right| rules_equal(left, right)))
        }
        _ => left == right,
    }
}

#[allow(clippy::cast_precision_loss)]
fn eval_compare(left: &EvalValue, right: &EvalValue) -> Result<Ordering, RuntimeError> {
    match (left, right) {
        (EvalValue::Data(Value::Integer(left)), EvalValue::Data(Value::Integer(right))) => {
            Ok(left.cmp(right))
        }
        (EvalValue::Data(Value::Integer(left)), EvalValue::Data(Value::Float(right))) => (*left
            as f64)
            .partial_cmp(right)
            .ok_or_else(|| RuntimeError::new("NaN values are unordered")),
        (EvalValue::Data(Value::Float(left)), EvalValue::Data(Value::Integer(right))) => left
            .partial_cmp(&(*right as f64))
            .ok_or_else(|| RuntimeError::new("NaN values are unordered")),
        (EvalValue::Data(Value::Float(left)), EvalValue::Data(Value::Float(right))) => left
            .partial_cmp(right)
            .ok_or_else(|| RuntimeError::new("NaN values are unordered")),
        (EvalValue::Data(Value::String(left)), EvalValue::Data(Value::String(right)))
        | (EvalValue::Data(Value::Path(left)), EvalValue::Data(Value::Path(right))) => {
            Ok(left.cmp(right))
        }
        (EvalValue::Data(Value::Timestamp(left)), EvalValue::Data(Value::Timestamp(right))) => {
            Ok(left.cmp(right))
        }
        (EvalValue::Data(Value::Duration(left)), EvalValue::Data(Value::Duration(right))) => {
            Ok(left.total_nanoseconds().cmp(&right.total_nanoseconds()))
        }
        _ => Err(RuntimeError::new("values cannot be ordered")),
    }
}

fn is_type(value: &EvalValue, expected: TypeName) -> bool {
    match expected {
        TypeName::Null => matches!(value, EvalValue::Data(Value::Null)),
        TypeName::Bool => matches!(value, EvalValue::Data(Value::Bool(_))),
        TypeName::Int => matches!(value, EvalValue::Data(Value::Integer(_))),
        TypeName::Float => matches!(value, EvalValue::Data(Value::Float(_))),
        TypeName::Number => matches!(value, EvalValue::Data(Value::Integer(_) | Value::Float(_))),
        TypeName::String => matches!(value, EvalValue::Data(Value::String(_))),
        TypeName::List => matches!(value, EvalValue::Data(Value::List(_))),
        TypeName::Map => matches!(value, EvalValue::Data(Value::Map(_))),
        TypeName::Timestamp => matches!(value, EvalValue::Data(Value::Timestamp(_))),
        TypeName::Duration => matches!(value, EvalValue::Data(Value::Duration(_))),
        TypeName::Path => matches!(value, EvalValue::Data(Value::Path(_))),
        TypeName::Bytes => matches!(
            value,
            EvalValue::Data(Value::Bytes(_)) | EvalValue::Bytes { .. }
        ),
        TypeName::LatLng => matches!(value, EvalValue::Data(Value::LatLng(_))),
    }
}

fn path_segments(path: &str) -> Vec<&str> {
    path.split('/')
        .filter(|segment| !segment.is_empty())
        .collect()
}

fn index_value(base: EvalValue, index: EvalValue) -> Result<EvalValue, RuntimeError> {
    match base {
        EvalValue::Data(Value::Path(path)) => {
            // A path indexes like a list of its segments; a string index is
            // a property access, which paths do not have.
            let EvalValue::Data(Value::Integer(position)) = index else {
                return Err(RuntimeError::new("path segments are indexed by position"));
            };
            let segments = path_segments(&path);
            if segments.last() == Some(&query_constraints::UNBOUND_CHILD) {
                return Err(RuntimeError::new(
                    "Variable  is not bound in path template.",
                ));
            }
            usize::try_from(position)
                .ok()
                .and_then(|position| segments.get(position))
                .map(|segment| EvalValue::data(segment.replace(SEGMENT_SLASH, "/")))
                .ok_or_else(|| {
                    RuntimeError::new(format!(
                        "Index out of bound error. Index: [{position}] , size: [{}].",
                        segments.len()
                    ))
                })
        }
        EvalValue::Data(Value::List(values)) => {
            let index = usize::try_from(data_integer(index)?)
                .map_err(|_| RuntimeError::new("list index is negative"))?;
            values
                .get(index)
                .cloned()
                .map(EvalValue::Data)
                .ok_or_else(|| RuntimeError::new("list index is outside the available range"))
        }
        EvalValue::Data(Value::String(value)) => {
            // The official emulator indexes a string by UTF-16 code unit, as
            // Java's `charAt` does: "é🔥x"[3] is "x".
            let index = usize::try_from(data_integer(index)?)
                .map_err(|_| RuntimeError::new("string index is negative"))?;
            value
                .encode_utf16()
                .nth(index)
                .map(|unit| EvalValue::data(String::from_utf16_lossy(&[unit])))
                .ok_or_else(|| RuntimeError::new("string index is outside the available range"))
        }
        EvalValue::Data(Value::Map(values)) => {
            let key = data_string(index)?;
            values
                .get(&key)
                .cloned()
                .map(EvalValue::Data)
                .ok_or_else(|| RuntimeError::new(format!("map key {key:?} does not exist")))
        }
        _ => Err(RuntimeError::new("value cannot be indexed")),
    }
}

/// The range a list or string slice `[start:end]` takes, as the official
/// emulator checks it: `start` must be an element's index and `end` one past
/// an element's, so `0 <= start < size`, `1 <= end <= size` and
/// `start <= end`. An empty value has no slice at all.
fn slice_range(
    start: Option<EvalValue>,
    end: Option<EvalValue>,
    size: usize,
) -> Result<std::ops::Range<usize>, RuntimeError> {
    let start = start.map(data_integer).transpose()?.unwrap_or(0);
    let end = end
        .map(data_integer)
        .transpose()?
        .unwrap_or(i64::try_from(size).unwrap_or(i64::MAX));
    let start = usize::try_from(start).map_err(|_| RuntimeError::new("slice start is negative"))?;
    let end = usize::try_from(end).map_err(|_| RuntimeError::new("slice end is negative"))?;
    if start >= size || end == 0 || end > size || start > end {
        return Err(RuntimeError::new("slice is outside the available range"));
    }
    Ok(start..end)
}

fn slice_value(
    base: EvalValue,
    start: Option<EvalValue>,
    end: Option<EvalValue>,
) -> Result<EvalValue, RuntimeError> {
    let values = match base {
        EvalValue::Data(Value::List(values)) => values,
        EvalValue::Data(Value::String(value)) => {
            let units = value.encode_utf16().collect::<Vec<_>>();
            let range = slice_range(start, end, units.len())?;
            // A slice that splits a surrogate pair keeps U+FFFD in its place,
            // as the index does: a Rust string cannot hold half a pair.
            return Ok(EvalValue::data(String::from_utf16_lossy(&units[range])));
        }
        EvalValue::Data(Value::Path(path)) => {
            let segments = path_segments(&path);
            let start = start.map(data_integer).transpose()?.unwrap_or(0);
            let end = end
                .map(data_integer)
                .transpose()?
                .unwrap_or(i64::try_from(segments.len()).unwrap_or(i64::MAX));
            let start =
                usize::try_from(start).map_err(|_| RuntimeError::new("slice start is negative"))?;
            let end =
                usize::try_from(end).map_err(|_| RuntimeError::new("slice end is negative"))?;
            if start > end || end > segments.len() {
                return Err(RuntimeError::new("slice is outside the available range"));
            }
            return Ok(EvalValue::Data(Value::Path(format!(
                "/{}",
                segments[start..end].join("/")
            ))));
        }
        _ => {
            return Err(RuntimeError::new(
                "only lists, strings and paths can be sliced",
            ));
        }
    };
    let range = slice_range(start, end, values.len())?;
    Ok(EvalValue::Data(Value::List(values[range].to_vec())))
}

fn call_method(
    receiver: EvalValue,
    name: &str,
    arguments: Vec<EvalValue>,
) -> Result<EvalValue, RuntimeError> {
    match receiver {
        EvalValue::Namespace(namespace) => call_namespace(namespace, name, arguments),
        EvalValue::Data(Value::String(value)) => string_method(value, name, arguments),
        EvalValue::Data(Value::Path(value)) => path_method(&value, name, arguments),
        EvalValue::Data(Value::List(value)) => list_method(value, name, arguments),
        EvalValue::Data(Value::Map(value)) => map_method(value, name, arguments),
        // `request.auth` is a map with `uid` and `token` for method calls
        // (storage-rules-v1 auth-token-claims/auth-keys).
        EvalValue::Auth(auth) => map_method(
            BTreeMap::from([
                (
                    "uid".to_owned(),
                    auth.uid.map_or(Value::Null, Value::String),
                ),
                ("token".to_owned(), Value::Map(auth.token)),
            ]),
            name,
            arguments,
        ),
        EvalValue::Set(value) => set_method(value, name, arguments),
        EvalValue::MapDiff(value) => map_diff_method(value, name, arguments),
        EvalValue::Bytes {
            value,
            uppercase_hex,
        } => bytes_method(value, uppercase_hex, name, arguments),
        EvalValue::Data(Value::Bytes(value)) => bytes_method(value, false, name, arguments),
        EvalValue::Data(Value::Duration(value)) => duration_method(value, name, arguments),
        EvalValue::Data(Value::Timestamp(value)) => timestamp_method(value, name, arguments),
        EvalValue::Data(Value::LatLng(value)) => latlng_method(value, name, arguments),
        _ => Err(RuntimeError::new(format!(
            "method {name:?} is not available on this value"
        ))),
    }
}

#[allow(clippy::needless_pass_by_value)]
fn no_arguments(name: &str, arguments: Vec<EvalValue>) -> Result<(), RuntimeError> {
    if arguments.is_empty() {
        Ok(())
    } else {
        Err(RuntimeError::new(format!(
            "method {name:?} expected no arguments but received {}",
            arguments.len()
        )))
    }
}

fn string_method(
    value: String,
    name: &str,
    arguments: Vec<EvalValue>,
) -> Result<EvalValue, RuntimeError> {
    match name {
        // A string is measured, indexed and sliced by UTF-16 code unit, as on
        // the official emulator: "🔥".size() is 2.
        "size" => {
            no_arguments(name, arguments)?;
            Ok(EvalValue::Data(Value::Integer(
                i64::try_from(value.encode_utf16().count()).unwrap_or(i64::MAX),
            )))
        }
        // The official emulator changes the case of ASCII letters only:
        // "é🔥x".upper() is "é🔥X", and "ß" and Greek stay as they are.
        "lower" => {
            no_arguments(name, arguments)?;
            Ok(EvalValue::data(value.to_ascii_lowercase()))
        }
        "upper" => {
            no_arguments(name, arguments)?;
            Ok(EvalValue::data(value.to_ascii_uppercase()))
        }
        "trim" => {
            no_arguments(name, arguments)?;
            Ok(EvalValue::data(value.trim().to_owned()))
        }
        "matches" => {
            let pattern = data_string(one_argument(name, arguments)?)?;
            let regex = Regex::new(&pattern)
                .map_err(|error| RuntimeError::new(format!("invalid regex: {error}")))?;
            Ok(EvalValue::Data(Value::Bool(regex.is_match(&value))))
        }
        "replace" => {
            let [from, to] = exact_arguments::<2>(name, arguments)?;
            Ok(EvalValue::data(
                value.replace(&data_string(from)?, &data_string(to)?),
            ))
        }
        "split" => {
            // Production splits on a regular expression: every match, zero
            // width included and at any position, is a delimiter; trailing
            // empty pieces are dropped; an all-empty result is `['']`
            // (storage-rules-v1 res-name-split-*).
            let pattern = data_string(one_argument(name, arguments)?)?;
            let regex = regex::Regex::new(&pattern)
                .map_err(|error| RuntimeError::new(format!("invalid split pattern: {error}")))?;
            let mut pieces = Vec::new();
            let mut index = 0_usize;
            let mut matched = false;
            for found in regex.find_iter(&value) {
                matched = true;
                pieces.push(value[index..found.start()].to_owned());
                index = found.end();
            }
            if !matched {
                return Ok(EvalValue::Data(Value::List(vec![Value::String(value)])));
            }
            pieces.push(value[index..].to_owned());
            while pieces.last().is_some_and(String::is_empty) {
                pieces.pop();
            }
            if pieces.is_empty() {
                pieces.push(String::new());
            }
            Ok(EvalValue::Data(Value::List(
                pieces.into_iter().map(Value::String).collect(),
            )))
        }
        "toUtf8" => {
            no_arguments(name, arguments)?;
            Ok(EvalValue::Bytes {
                value: value.into_bytes(),
                uppercase_hex: false,
            })
        }
        _ => Err(RuntimeError::new(format!(
            "unsupported string method {name:?}"
        ))),
    }
}

fn list_method(
    mut value: Vec<Value>,
    name: &str,
    arguments: Vec<EvalValue>,
) -> Result<EvalValue, RuntimeError> {
    match name {
        "size" => {
            no_arguments(name, arguments)?;
            Ok(EvalValue::Data(Value::Integer(
                i64::try_from(value.len()).unwrap_or(i64::MAX),
            )))
        }
        "concat" => {
            value.extend(data_list(one_argument(name, arguments)?)?);
            Ok(EvalValue::Data(Value::List(value)))
        }
        "hasAll" => {
            let required = data_list(one_argument(name, arguments)?)?;
            Ok(EvalValue::Data(Value::Bool(required.iter().all(
                |required| value.iter().any(|value| rules_equal(value, required)),
            ))))
        }
        "hasAny" => {
            let candidates = data_list(one_argument(name, arguments)?)?;
            Ok(EvalValue::Data(Value::Bool(candidates.iter().any(
                |candidate| value.iter().any(|value| rules_equal(value, candidate)),
            ))))
        }
        "hasOnly" => {
            let expected = data_list(one_argument(name, arguments)?)?;
            Ok(EvalValue::Data(Value::Bool(value.iter().all(|value| {
                expected.iter().any(|expected| rules_equal(value, expected))
            }))))
        }
        "join" => {
            let separator = data_string(one_argument(name, arguments)?)?;
            let values = value
                .into_iter()
                .map(|value| string_coercion(EvalValue::Data(value)))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(EvalValue::data(values.join(&separator)))
        }
        "removeAll" => {
            let removed = data_list(one_argument(name, arguments)?)?;
            value.retain(|value| !removed.iter().any(|removed| rules_equal(value, removed)));
            Ok(EvalValue::Data(Value::List(value)))
        }
        "toSet" => {
            no_arguments(name, arguments)?;
            Ok(EvalValue::Set(unique_values(value)))
        }
        _ => Err(RuntimeError::new(format!(
            "unsupported list method {name:?}"
        ))),
    }
}

fn map_method(
    value: BTreeMap<String, Value>,
    name: &str,
    arguments: Vec<EvalValue>,
) -> Result<EvalValue, RuntimeError> {
    match name {
        "size" => {
            no_arguments(name, arguments)?;
            Ok(EvalValue::Data(Value::Integer(
                i64::try_from(value.len()).unwrap_or(i64::MAX),
            )))
        }
        "keys" => {
            no_arguments(name, arguments)?;
            Ok(EvalValue::Data(Value::List(
                value.keys().cloned().map(Value::String).collect(),
            )))
        }
        "values" => {
            no_arguments(name, arguments)?;
            Ok(EvalValue::Data(Value::List(value.into_values().collect())))
        }
        "get" => {
            let [key, default] = exact_arguments::<2>(name, arguments)?;
            let path = get_path(key)?;
            let default = default.into_data()?;
            Ok(EvalValue::Data(
                value_at(Value::Map(value), &path).unwrap_or(default),
            ))
        }
        "diff" => {
            let right = data_map(one_argument(name, arguments)?)?;
            Ok(EvalValue::MapDiff(MapDiff { left: value, right }))
        }
        _ => Err(RuntimeError::new(format!(
            "unsupported map method {name:?}"
        ))),
    }
}

#[allow(clippy::needless_pass_by_value)]
fn map_diff_method(
    diff: MapDiff,
    name: &str,
    arguments: Vec<EvalValue>,
) -> Result<EvalValue, RuntimeError> {
    no_arguments(name, arguments)?;
    let keys: Vec<String> = match name {
        "addedKeys" => diff
            .left
            .keys()
            .filter(|key| !diff.right.contains_key(*key))
            .cloned()
            .collect(),
        "removedKeys" => diff
            .right
            .keys()
            .filter(|key| !diff.left.contains_key(*key))
            .cloned()
            .collect(),
        "changedKeys" => diff
            .left
            .iter()
            .filter_map(|(key, left)| {
                diff.right
                    .get(key)
                    .filter(|right| !rules_equal(left, right))
                    .map(|_| key.clone())
            })
            .collect(),
        "unchangedKeys" => diff
            .left
            .iter()
            .filter_map(|(key, left)| {
                diff.right
                    .get(key)
                    .filter(|right| rules_equal(left, right))
                    .map(|_| key.clone())
            })
            .collect(),
        "affectedKeys" => diff
            .left
            .keys()
            .chain(diff.right.keys())
            .filter(|key| match (diff.left.get(*key), diff.right.get(*key)) {
                (Some(left), Some(right)) => !rules_equal(left, right),
                _ => true,
            })
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        _ => {
            return Err(RuntimeError::new(format!(
                "unsupported map diff method {name:?}"
            )));
        }
    };
    Ok(EvalValue::Set(
        keys.into_iter().map(Value::String).collect(),
    ))
}

fn set_method(
    value: Vec<Value>,
    name: &str,
    arguments: Vec<EvalValue>,
) -> Result<EvalValue, RuntimeError> {
    match name {
        "size" => {
            no_arguments(name, arguments)?;
            Ok(EvalValue::Data(Value::Integer(
                i64::try_from(value.len()).unwrap_or(i64::MAX),
            )))
        }
        "hasAll" => {
            let required = data_list(one_argument(name, arguments)?)?;
            Ok(EvalValue::Data(Value::Bool(required.iter().all(
                |required| value.iter().any(|value| rules_equal(value, required)),
            ))))
        }
        "hasAny" => {
            let candidates = data_list(one_argument(name, arguments)?)?;
            Ok(EvalValue::Data(Value::Bool(candidates.iter().any(
                |candidate| value.iter().any(|value| rules_equal(value, candidate)),
            ))))
        }
        "hasOnly" => {
            let expected = data_list(one_argument(name, arguments)?)?;
            Ok(EvalValue::Data(Value::Bool(value.iter().all(|value| {
                expected.iter().any(|expected| rules_equal(value, expected))
            }))))
        }
        "union" => {
            let mut result = value;
            result.extend(data_list(one_argument(name, arguments)?)?);
            Ok(EvalValue::Set(unique_values(result)))
        }
        "intersection" => {
            let right = data_list(one_argument(name, arguments)?)?;
            Ok(EvalValue::Set(unique_values(
                value
                    .into_iter()
                    .filter(|left| right.iter().any(|right| rules_equal(left, right)))
                    .collect(),
            )))
        }
        "difference" => {
            let right = data_list(one_argument(name, arguments)?)?;
            Ok(EvalValue::Set(unique_values(
                value
                    .into_iter()
                    .filter(|left| !right.iter().any(|right| rules_equal(left, right)))
                    .collect(),
            )))
        }
        _ => Err(RuntimeError::new(format!(
            "unsupported set method {name:?}"
        ))),
    }
}

fn unique_values(values: Vec<Value>) -> Vec<Value> {
    let mut unique = Vec::new();
    for value in values {
        if !unique
            .iter()
            .any(|candidate| rules_equal(candidate, &value))
        {
            unique.push(value);
        }
    }
    unique
}

fn set_equal(left: &[Value], right: &[Value]) -> bool {
    left.iter()
        .all(|left| right.iter().any(|right| rules_equal(left, right)))
        && right
            .iter()
            .all(|right| left.iter().any(|left| rules_equal(left, right)))
}

fn bytes_method(
    value: Vec<u8>,
    uppercase_hex: bool,
    name: &str,
    arguments: Vec<EvalValue>,
) -> Result<EvalValue, RuntimeError> {
    no_arguments(name, arguments)?;
    match name {
        "size" => Ok(EvalValue::Data(Value::Integer(
            i64::try_from(value.len()).unwrap_or(i64::MAX),
        ))),
        "toHexString" => {
            let mut encoded = String::with_capacity(value.len() * 2);
            for byte in value {
                use std::fmt::Write as _;
                if uppercase_hex {
                    write!(&mut encoded, "{byte:02X}").expect("writing to a string cannot fail");
                } else {
                    write!(&mut encoded, "{byte:02x}").expect("writing to a string cannot fail");
                }
            }
            Ok(EvalValue::data(encoded))
        }
        "toBase64" => Ok(EvalValue::data(BASE64_STANDARD.encode(value))),
        _ => Err(RuntimeError::new(format!(
            "unsupported bytes method {name:?}"
        ))),
    }
}

fn call_namespace(
    namespace: Namespace,
    name: &str,
    arguments: Vec<EvalValue>,
) -> Result<EvalValue, RuntimeError> {
    match namespace {
        Namespace::Duration => duration_namespace(name, arguments),
        Namespace::Firestore => Err(RuntimeError::new(format!(
            "Function not found error: Name: [firestore.{name}]"
        ))),
        Namespace::Hashing => hashing_namespace(name, arguments),
        Namespace::LatLng => latlng_namespace(name, arguments),
        Namespace::Math => math_namespace(name, arguments),
        Namespace::Timestamp => timestamp_namespace(name, arguments),
    }
}

fn duration_namespace(name: &str, arguments: Vec<EvalValue>) -> Result<EvalValue, RuntimeError> {
    if name != "value" {
        return Err(RuntimeError::new(format!(
            "unsupported duration function {name:?}"
        )));
    }
    let [amount, unit] = exact_arguments::<2>(name, arguments)?;
    let amount = data_integer(amount)?;
    let unit = data_string(unit)?;
    let multiplier = match unit.as_str() {
        "w" => 604_800_000_000_000_i128,
        "d" => 86_400_000_000_000_i128,
        "h" => 3_600_000_000_000_i128,
        "m" => 60_000_000_000_i128,
        "s" => 1_000_000_000_i128,
        "ms" => 1_000_000_i128,
        "us" | "µs" => 1_000_i128,
        "ns" => 1_i128,
        _ => {
            return Err(RuntimeError::new(format!(
                "unsupported duration unit {unit:?}"
            )));
        }
    };
    let total = i128::from(amount)
        .checked_mul(multiplier)
        .ok_or_else(|| RuntimeError::new("duration is outside the supported range"))?;
    Ok(EvalValue::Data(Value::Duration(
        RulesDuration::from_nanoseconds(total),
    )))
}

fn hashing_namespace(name: &str, arguments: Vec<EvalValue>) -> Result<EvalValue, RuntimeError> {
    // Production hashes a string argument as its UTF-8 bytes
    // (storage-rules-v1 res-name-hash).
    let bytes = match one_argument(name, arguments)? {
        EvalValue::Data(Value::String(value)) => value.into_bytes(),
        other => data_bytes(other)?,
    };
    let value = match name {
        "md5" => Md5::digest(bytes).to_vec(),
        "sha256" => Sha256::digest(bytes).to_vec(),
        _ => {
            return Err(RuntimeError::new(format!(
                "unsupported hashing function {name:?}"
            )));
        }
    };
    Ok(EvalValue::Bytes {
        value,
        uppercase_hex: true,
    })
}

fn latlng_namespace(name: &str, arguments: Vec<EvalValue>) -> Result<EvalValue, RuntimeError> {
    if name != "value" {
        return Err(RuntimeError::new(format!(
            "unsupported latlng function {name:?}"
        )));
    }
    let [latitude, longitude] = exact_arguments::<2>(name, arguments)?;
    let latitude = data_number(latitude)?.to_f64();
    let longitude = data_number(longitude)?.to_f64();
    if !(-90.0..=90.0).contains(&latitude) || !(-180.0..=180.0).contains(&longitude) {
        return Err(RuntimeError::new(
            "latitude or longitude is outside its valid range",
        ));
    }
    Ok(EvalValue::Data(Value::LatLng(LatLng {
        latitude,
        longitude,
    })))
}

fn math_namespace(name: &str, arguments: Vec<EvalValue>) -> Result<EvalValue, RuntimeError> {
    match name {
        "abs" => match data_number(one_argument(name, arguments)?)? {
            Number::Integer(value) => value.checked_abs().map_or_else(
                || Err(RuntimeError::new("integer absolute value overflow")),
                |value| Ok(EvalValue::Data(Value::Integer(value))),
            ),
            Number::Float(value) => Ok(EvalValue::Data(Value::Float(value.abs()))),
        },
        "ceil" => Ok(EvalValue::Data(Value::Float(
            data_number(one_argument(name, arguments)?)?.to_f64().ceil(),
        ))),
        "floor" => Ok(EvalValue::Data(Value::Float(
            data_number(one_argument(name, arguments)?)?
                .to_f64()
                .floor(),
        ))),
        "round" => Ok(EvalValue::Data(Value::Float(
            data_number(one_argument(name, arguments)?)?
                .to_f64()
                .round(),
        ))),
        "sqrt" => {
            let value = data_number(one_argument(name, arguments)?)?.to_f64();
            if value < 0.0 {
                return Err(RuntimeError::new("square root of a negative value"));
            }
            Ok(EvalValue::Data(Value::Float(value.sqrt())))
        }
        "pow" => {
            let [base, exponent] = exact_arguments::<2>(name, arguments)?;
            Ok(EvalValue::Data(Value::Float(
                data_number(base)?
                    .to_f64()
                    .powf(data_number(exponent)?.to_f64()),
            )))
        }
        _ => Err(RuntimeError::new(format!(
            "unsupported math function {name:?}"
        ))),
    }
}

fn timestamp_namespace(name: &str, arguments: Vec<EvalValue>) -> Result<EvalValue, RuntimeError> {
    match name {
        "date" => {
            let [year, month, day] = exact_arguments::<3>(name, arguments)?;
            let year = i32::try_from(data_integer(year)?)
                .map_err(|_| RuntimeError::new("timestamp year is outside range"))?;
            let month = u8::try_from(data_integer(month)?)
                .map_err(|_| RuntimeError::new("timestamp month is outside range"))?;
            let day = u8::try_from(data_integer(day)?)
                .map_err(|_| RuntimeError::new("timestamp day is outside range"))?;
            let month = Month::try_from(month)
                .map_err(|error| RuntimeError::new(format!("invalid month: {error}")))?;
            let date = Date::from_calendar_date(year, month, day)
                .map_err(|error| RuntimeError::new(format!("invalid date: {error}")))?;
            Ok(EvalValue::Data(Value::Timestamp(
                Timestamp::from_offset_date_time(date.midnight().assume_utc()),
            )))
        }
        _ => Err(RuntimeError::new(format!(
            "unsupported timestamp function {name:?}"
        ))),
    }
}

fn duration_method(
    value: RulesDuration,
    name: &str,
    arguments: Vec<EvalValue>,
) -> Result<EvalValue, RuntimeError> {
    no_arguments(name, arguments)?;
    match name {
        "seconds" => Ok(EvalValue::Data(Value::Integer(value.seconds))),
        "nanos" => Ok(EvalValue::Data(Value::Integer(i64::from(
            value.nanoseconds,
        )))),
        _ => Err(RuntimeError::new(format!(
            "unsupported duration method {name:?}"
        ))),
    }
}

fn timestamp_method(
    value: Timestamp,
    name: &str,
    arguments: Vec<EvalValue>,
) -> Result<EvalValue, RuntimeError> {
    no_arguments(name, arguments)?;
    let value = value
        .to_offset_date_time()
        .map_err(|error| RuntimeError::new(format!("invalid timestamp: {error}")))?;
    let component = match name {
        "year" => i64::from(value.year()),
        "month" => i64::from(u8::from(value.month())),
        "day" => i64::from(value.day()),
        "dayOfWeek" => i64::from(value.weekday().number_from_monday()),
        "dayOfYear" => i64::from(value.ordinal()),
        "hours" => i64::from(value.hour()),
        "minutes" => i64::from(value.minute()),
        "seconds" => i64::from(value.second()),
        "nanos" => i64::from(value.nanosecond()),
        "toMillis" => {
            let millis = value.unix_timestamp_nanos() / 1_000_000;
            i64::try_from(millis)
                .map_err(|_| RuntimeError::new("timestamp milliseconds overflow"))?
        }
        "date" => {
            let midnight = value.date().midnight().assume_utc();
            return Ok(EvalValue::Data(Value::Timestamp(
                Timestamp::from_offset_date_time(midnight),
            )));
        }
        "time" => {
            let nanos = i128::from(value.hour()) * 3_600_000_000_000
                + i128::from(value.minute()) * 60_000_000_000
                + i128::from(value.second()) * 1_000_000_000
                + i128::from(value.nanosecond());
            return Ok(EvalValue::Data(Value::Duration(
                RulesDuration::from_nanoseconds(nanos),
            )));
        }
        _ => {
            return Err(RuntimeError::new(format!(
                "unsupported timestamp method {name:?}"
            )));
        }
    };
    Ok(EvalValue::Data(Value::Integer(component)))
}

fn latlng_method(
    value: LatLng,
    name: &str,
    arguments: Vec<EvalValue>,
) -> Result<EvalValue, RuntimeError> {
    match name {
        "latitude" => {
            no_arguments(name, arguments)?;
            Ok(EvalValue::Data(Value::Float(value.latitude)))
        }
        "longitude" => {
            no_arguments(name, arguments)?;
            Ok(EvalValue::Data(Value::Float(value.longitude)))
        }
        "distance" => {
            let EvalValue::Data(Value::LatLng(other)) = one_argument(name, arguments)? else {
                return Err(RuntimeError::new("distance expects a latlng argument"));
            };
            Ok(EvalValue::Data(Value::Float(haversine_distance(
                value, other,
            ))))
        }
        _ => Err(RuntimeError::new(format!(
            "unsupported latlng method {name:?}"
        ))),
    }
}

fn haversine_distance(left: LatLng, right: LatLng) -> f64 {
    if left == right {
        return 0.0;
    }
    let latitude_delta = (right.latitude - left.latitude).to_radians();
    let longitude_delta = (right.longitude - left.longitude).to_radians();
    let left_latitude = left.latitude.to_radians();
    let right_latitude = right.latitude.to_radians();
    let a = (latitude_delta / 2.0).sin().powi(2)
        + left_latitude.cos() * right_latitude.cos() * (longitude_delta / 2.0).sin().powi(2);
    6_371_000.0 * 2.0 * a.sqrt().asin()
}
