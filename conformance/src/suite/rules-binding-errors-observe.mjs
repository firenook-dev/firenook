// What a rules function makes of an error in one of its arguments or let
// values, and what `get()` answers for a missing document, as seen by a
// signed-out caller of one document or query under rules that allow it only if
// an expression holds. Shared by the capture and the replay.
export const project = 'demo-firenook-rules-binding-errors';
const documents = `projects/${project}/databases/(default)/documents`;

const absent = 'get(/databases/$(database)/documents/absent/document)';
const absentAfter = 'getAfter(/databases/$(database)/documents/absent/document)';
const list = (length) => `[${Array.from({ length }, () => '1').join(', ')}]`;
const ten = list(10);
/** `get()` of `count` distinct documents, none of which exists. */
const gets = (count) => Array.from({ length: count }, (_, index) => `get(/databases/$(database)/documents/access/a${index})`).join(', ');
const another = 'get(/databases/$(database)/documents/access/another) == null';

/** The functions every row's rules declare. */
export const FUNCTIONS = `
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
    function letMissing() { let value = ${absent}.data.n; return true; }
    function letNine() { let value = [${gets(9)}]; return true; }
    function letTen() { let value = [${gets(10)}]; return true; }
    function plain() { return true; }
    function oneLet() { let a = 1; return true; }
    function oneLetList() { let a = ${ten}; return true; }
    function twoLets() { let a = 1; let b = 1; return true; }
    function letReadOnce() { let a = 1; return a == 1; }
    function letReadTwice() { let a = 1; return a == 1 && a == 1; }
`;

// Signed-out `get` of the existing document c/x ({n: 1}): 200 when the
// expression holds, 403 when it is false or an error.
export const EXPRESSIONS = {
  // An argument the function never reads.
  'argument/unused-division-by-zero': 'ignore(1 / 0)',
  'argument/unused-missing-field': 'ignore(resource.data.absent)',
  'argument/unused-field-of-a-missing-document': `ignore(${absent}.data.n)`,
  'argument/unused-uid-of-a-signed-out-caller': 'ignore(request.auth.uid)',
  'argument/unused-list-holding-an-error': 'ignore([1 / 0])',
  'argument/unused-second-of-two': 'first(1, 1 / 0)',
  'argument/unused-through-two-functions': 'pass(1 / 0)',
  'argument/bound-to-an-unused-let': 'keep(1 / 0)',
  // An argument the function reads.
  'argument/read': 'equalsOne(1 / 0)',
  'argument/read-twice': 'both(1 / 0)',
  'argument/read-through-two-functions': 'passToEqualsOne(1 / 0)',
  'argument/read-under-or-true': 'orTrue(1 / 0)',
  'argument/read-under-and-false': 'notAndFalse(1 / 0)',
  'argument/not-reached-after-a-true-or': 'after(true, 1 / 0)',
  'argument/reached-after-a-false-or': 'after(false, 1 / 0)',
  'argument/not-reached-in-a-conditional': 'choose(true, 1, 1 / 0)',
  'argument/reached-in-a-conditional': 'choose(false, 1, 1 / 0)',
  // A let value.
  'let/unused': 'letUnused()',
  'let/unused-field-of-a-missing-document': 'letMissing()',
  'let/read': 'letRead()',
  'let/read-under-or-true': 'letOrTrue()',
  'let/chain-unused': 'letChainUnused()',
  'let/chain-read': 'letChainRead()',
  // The same errors where no function binds them.
  'inline/error': '1 / 0 == 1',
  'inline/error-under-or-true': '1 / 0 == 1 || true',
  'inline/call-error-under-or-true': 'equalsOne(1 / 0) || true',
  'inline/list-element': '[1 / 0, 1].size() == 2',
  'inline/map-value': "{'a': 1 / 0}.size() == 1",
  'inline/built-in-argument': 'debug(1 / 0) == 1',
  // An argument is evaluated where the call is written.
  'scope/argument-reads-the-caller-parameter': 'outer(1)',
  'scope/argument-reads-the-caller-let': 'outerLet()',
  'scope/argument-reads-the-caller-wildcard': 'isX(document)',
  // A missing document.
  'missing/get-is-null': `${absent} == null`,
  'missing/get-is-not-something': `${absent} != null`,
  'missing/get-as-an-unused-argument': `ignore(${absent})`,
  'missing/field-of-get-is-an-error': `${absent}.data.n == 1`,
  'missing/field-of-get-under-or-true': `${absent}.data.n == 1 || true`,
  'missing/exists-is-false': '!exists(/databases/$(database)/documents/absent/document)',
};

// An unused argument or let value is still evaluated: its document reads count
// towards the ten a request may make, and the read that goes past them is an
// error like any other. None of the documents exists. `expression` is the one
// to show, `source` the one in the rules.
const reads = (count) => `get(a0), ... ${count} documents`;
export const ACCESSES = {
  'access/ten-in-an-unused-argument': { expression: `ignore([${reads(10)}])`, source: `ignore([${gets(10)}])` },
  'access/eleven-in-an-unused-argument': { expression: `ignore([${reads(11)}])`, source: `ignore([${gets(11)}])` },
  'access/nine-in-an-unused-argument-then-one': { expression: `ignore([${reads(9)}]) && get(another) == null`, source: `ignore([${gets(9)}]) && ${another}` },
  'access/ten-in-an-unused-argument-then-one': { expression: `ignore([${reads(10)}]) && get(another) == null`, source: `ignore([${gets(10)}]) && ${another}` },
  'access/nine-in-an-unused-let-then-one': { expression: `letNine() && get(another) == null, where letNine has let value = [${reads(9)}]`, source: `letNine() && ${another}` },
  'access/ten-in-an-unused-let-then-one': { expression: `letTen() && get(another) == null, where letTen has let value = [${reads(10)}]`, source: `letTen() && ${another}` },
};

// What each binding costs of the 1000 expressions a request may evaluate. Each
// expression runs as the right operand of `&&`, after a list that leaves the
// request exactly the `cost` expressions that takes (`fits`), then one fewer.
const COSTS = {
  'no-binding': ['plain()', 4],
  'unused-argument': ['ignore(1)', 5],
  'unused-list-argument': [`ignore(${ten})`, 15],
  'argument-read-twice': ['both(1)', 12],
  'unused-let': ['oneLet()', 6],
  'unused-list-let': ['oneLetList()', 16],
  'two-unused-lets': ['twoLets()', 8],
  'let-read-once': ['letReadOnce()', 8],
  'let-read-twice': ['letReadTwice()', 13],
};
// `[1, ... n].size() == n` costs n + 4.
const padded = (expression, length) => `${list(length)}.size() == ${length} && ${expression}`;
export const BUDGETS = Object.fromEntries(Object.entries(COSTS).flatMap(([id, [expression, cost]]) => [
  [`budget/${id}-fits`, { fits: true, expression: `${expression}, with the ${cost} expressions it takes left`, source: padded(expression, 996 - cost) }],
  [`budget/${id}-exceeds`, { fits: false, expression: `${expression}, with ${cost - 1} expressions left`, source: padded(expression, 997 - cost) }],
]));
// Running out inside an unused argument still fails the request.
BUDGETS['budget/exhausted-in-an-unused-argument'] = { fits: false, expression: 'ignore([1, ... 1100 elements])', source: `ignore(${list(1100)})` };

// Signed-out `get` of c/missing, which does not exist: 404 when the
// expression holds (the read is allowed and finds nothing), 403 otherwise.
export const MISSING = {
  'missing-resource/is-null': 'resource == null',
  'missing-resource/field-is-an-error': 'resource.data.n == 1',
  'missing-resource/unused-field-argument': 'ignore(resource.data.n)',
  'missing-resource/field-argument-read-under-or-true': 'orTrue(resource.data.n)',
  'missing-resource/field-argument-read': 'equalsOne(resource.data.n)',
};

// Signed-out list of c under `allow list`.
export const LISTS = {
  'list/unused-argument-error': 'ignore(1 / 0)',
  'list/unused-field-of-a-missing-document': `ignore(${absent}.data.n)`,
  'list/argument-read': 'equalsOne(1 / 0)',
};

// Signed-out create of c/new under `allow create`.
export const CREATES = {
  'create/unused-field-of-the-missing-resource': 'ignore(resource.data.n)',
  'create/field-of-the-missing-resource-read': 'equalsOne(resource.data.n)',
  'create/get-after-of-a-missing-document-is-null': `${absentAfter} == null`,
  'create/unused-field-of-get-after': `ignore(${absentAfter}.data.n)`,
};

/** The rules of one row: every function, and one allow. */
export const rulesFor = (expression, method = 'get') => `rules_version = '2';
service cloud.firestore {
  match /databases/{database}/documents {${FUNCTIONS}
    match /c/{document} {
      allow ${method}: if ${expression};
    }
  }
}
`;

/**
 * Every row as `{id, method, target, expression, source}`, in the order
 * `observe` makes them: `source` is the allow's condition and `expression` the
 * one to show (an access or budget row's condition is long).
 */
export const rows = () => [
  ...Object.entries(EXPRESSIONS).map(([id, expression]) => ({ id, method: 'get', target: 'c/x', expression, source: expression })),
  ...Object.entries(ACCESSES).map(([id, { expression, source }]) => ({ id, method: 'get', target: 'c/x', expression, source })),
  ...Object.entries(BUDGETS).map(([id, { expression, source }]) => ({ id, method: 'get', target: 'c/x', expression, source })),
  ...Object.entries(MISSING).map(([id, expression]) => ({ id, method: 'get', target: 'c/missing', expression, source: expression })),
  ...Object.entries(LISTS).map(([id, expression]) => ({ id, method: 'list', target: 'c', expression, source: expression })),
  ...Object.entries(CREATES).map(([id, expression]) => ({ id, method: 'create', target: 'c/new', expression, source: expression })),
];

export const observe = async (host, log = () => {}) => {
  const owner = { authorization: 'Bearer owner', 'content-type': 'application/json' };
  const seeded = await fetch(`http://${host}/v1/${documents}/c/x`, {
    method: 'PATCH', headers: owner, body: JSON.stringify({ fields: { n: { integerValue: '1' } } }),
  });
  if (!seeded.ok) throw new Error(`seed failed: ${seeded.status} ${await seeded.text()}`);
  const answers = {};
  for (const { id, method, target, source } of rows()) {
    const installed = await fetch(`http://${host}/emulator/v1/projects/${project}:securityRules`, {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ rules: { files: [{ name: 'firestore.rules', content: rulesFor(source, method) }] } }),
    });
    await installed.arrayBuffer();
    if (!installed.ok) {
      answers[id] = { rulesRefused: installed.status };
      log(`${id}: rules refused ${installed.status}`);
      continue;
    }
    let answered;
    if (method === 'create') {
      answered = await fetch(`http://${host}/v1/${documents}/c?documentId=new`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ fields: { n: { integerValue: '2' } } }),
      });
      await (await fetch(`http://${host}/v1/${documents}/c/new`, { method: 'DELETE', headers: owner })).arrayBuffer();
    } else {
      answered = await fetch(`http://${host}/v1/${documents}/${target}`);
    }
    await answered.arrayBuffer();
    answers[id] = { status: answered.status };
    log(`${id}: ${answered.status}`);
  }
  return { answers };
};
