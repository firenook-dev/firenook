// What `get(key, default)` answers on a rules map when the key is a list of
// keys, a path into nested maps, as seen by a caller of one document or query
// under rules that allow it only if an expression holds. Shared by the capture
// and the replay.
export const project = 'demo-firenook-rules-map-get';
const documents = `projects/${project}/databases/(default)/documents`;

// The claims of the signed-in caller, whose uid is `alice`.
const CLAIMS = { authorize: true, nested: { level: 2 } };

// Signed-out `get` of c/x, which holds {n: 1, m: {a: {b: 2}, s: 'text'}}: 200
// when the expression holds, 403 when it is false or an error.
export const EXPRESSIONS = {
  // A key that is a string names one key, dots and all.
  'string/present': "{'a': 1}.get('a', 0) == 1",
  'string/absent-is-the-default': "{'a': 1}.get('b', 0) == 0",
  'string/dots-are-not-a-path': "{'a': {'b': 1}}.get('a.b', 0) == 0",
  'string/a-key-with-a-dot': "{'a.b': 1}.get('a.b', 0) == 1",
  'string/present-null-is-null': "{'a': null}.get('a', 0) == null",
  // A key that is a list: each element names a key one map further in.
  'path/two-keys': "{'a': {'b': 1}}.get(['a', 'b'], 0) == 1",
  'path/three-keys': "{'a': {'b': {'c': 3}}}.get(['a', 'b', 'c'], 0) == 3",
  'path/one-key': "{'a': 1}.get(['a'], 0) == 1",
  'path/one-key-to-a-map': "{'a': {'b': 1}}.get(['a'], 0) == {'b': 1}",
  'path/last-key-absent-is-the-default': "{'a': {'b': 1}}.get(['a', 'c'], 0) == 0",
  'path/first-key-absent-is-the-default': "{'a': {'b': 1}}.get(['x', 'b'], 0) == 0",
  'path/present-null-is-null': "{'a': {'b': null}}.get(['a', 'b'], 0) == null",
  'path/through-a-number-is-the-default': "{'a': 1}.get(['a', 'b'], 0) == 0",
  'path/through-a-string-is-the-default': "{'a': 'text'}.get(['a', 'b'], 0) == 0",
  'path/through-null-is-the-default': "{'a': null}.get(['a', 'b'], 0) == 0",
  'path/through-a-list-is-the-default': "{'a': [{'b': 1}]}.get(['a', 'b'], 0) == 0",
  'path/empty-is-the-map': "{'a': 1}.get([], 0) == {'a': 1}",
  'path/a-key-with-a-dot-is-one-key': "{'a.b': 1}.get(['a.b'], 0) == 1",
  'path/dots-in-a-key-are-not-a-path': "{'a': {'b': 1}}.get(['a.b'], 0) == 0",
  'path/default-may-be-a-map': "{'a': 1}.get(['b', 'c'], {'d': 4}).d == 4",
  // Whether a `get` is an error at all: a list of its value has one element
  // whatever the value, so these deny only when the `get` fails.
  'fails/control-absent-key': "[{'a': 1}.get('b', 0)].size() == 1",
  'fails/control-absent-path': "[{'a': 1}.get(['b', 'c'], 0)].size() == 1",
  'fails/a-number-in-the-path': "[{'a': {'b': 1}}.get(['a', 1], 0)].size() == 1",
  'fails/a-null-in-the-path': "[{'a': {'b': 1}}.get([null, 'b'], 0)].size() == 1",
  'fails/a-number-after-an-absent-key': "[{'a': 1}.get(['x', 1], 0)].size() == 1",
  'fails/a-number-after-a-list': "[{'a': [{'b': 1}]}.get(['a', 0, 'b'], 0)].size() == 1",
  'fails/a-list-in-the-path': "[{'a': 1}.get([['a']], 0)].size() == 1",
  'fails/a-number-key': "[{'a': 1}.get(1, 0)].size() == 1",
  'fails/a-null-key': "[{'a': 1}.get(null, 0)].size() == 1",
  'fails/a-boolean-key': "[{'a': 1}.get(true, 0)].size() == 1",
  'fails/a-map-key': "[{'a': 1}.get({'a': 1}, 0)].size() == 1",
  'fails/one-argument': "[{'a': 1}.get('a')].size() == 1",
  'fails/an-erroring-default-with-the-key-present': "[{'a': 1}.get('a', 1 / 0)].size() == 1",
  'fails/an-erroring-default-with-the-path-present': "[{'a': {'b': 1}}.get(['a', 'b'], 1 / 0)].size() == 1",
  // The document.
  'resource/path': "resource.data.get(['m', 'a', 'b'], 0) == 2",
  'resource/path-to-a-map': "resource.data.get(['m', 'a'], 0) == {'b': 2}",
  'resource/path-through-a-string': "resource.data.get(['m', 's', 'b'], 0) == 0",
  'resource/path-absent': "resource.data.get(['absent', 'b'], 0) == 0",
  'resource/nested-receiver': "resource.data.m.get(['a', 'b'], 0) == 2",
  // Signed out, `request.auth` is null, which has no `get`.
  'signed-out/auth-is-null': 'request.auth == null',
  'signed-out/fails-a-string-key': "[request.auth.get('uid', null)].size() == 1",
  'signed-out/fails-a-path': "[request.auth.get(['token', 'authorize'], false)].size() == 1",
};

// The same `get` of c/x by the signed-in caller.
export const SIGNED_IN = {
  'auth/uid': "request.auth.get('uid', null) == 'alice'",
  'auth/uid-as-a-path': "request.auth.get(['uid'], null) == 'alice'",
  'auth/claim-by-path': "request.auth.get(['token', 'authorize'], false) == true",
  'auth/absent-claim-by-path': "request.auth.get(['token', 'absent'], false) == false",
  'auth/nested-claim-by-path': "request.auth.get(['token', 'nested', 'level'], 0) == 2",
  'auth/nested-claim-from-the-token': "request.auth.token.get(['nested', 'level'], 0) == 2",
  'auth/path-through-the-uid': "request.auth.get(['uid', 'x'], 0) == 0",
  'auth/absent-first-key': "request.auth.get(['absent', 'authorize'], false) == false",
};

// A query of c under `allow list`, signed out. With no filter, the rules are
// proved without a document.
export const LISTS = {
  'list/path-is-the-default': "resource.data.get(['m', 'a', 'b'], 0) == 0",
  'list/path-is-not-the-document': "resource.data.get(['m', 'a', 'b'], 0) == 2",
  'list/string-key-is-the-default': "resource.data.get('n', 0) == 0",
  'list/path-on-a-literal': "{'a': {'b': 1}}.get(['a', 'b'], 0) == 1",
};
export const SIGNED_IN_LISTS = {
  'list/claim-by-path': "request.auth.get(['token', 'authorize'], false) == true",
};

// The same query with one equality filter, `[field, value]`.
export const QUERIES = {
  'query/path-to-the-filtered-field': [['m.a.b', 2], "resource.data.get(['m', 'a', 'b'], 0) == 2"],
  'query/path-to-the-filtered-field-is-not-the-default': [['m.a.b', 2], "resource.data.get(['m', 'a', 'b'], 0) == 0"],
  'query/path-from-a-map-above-the-filtered-field': [['m.a.b', 2], "resource.data.m.get(['a', 'b'], 0) == 2"],
  'query/path-beside-the-filtered-field': [['m.a.b', 2], "resource.data.get(['m', 's'], 0) == 0"],
  'query/path-above-the-filtered-field': [['m.a.b', 2], "resource.data.get(['m', 'a'], 0).b == 2"],
  'query/string-key-above-the-filtered-field': [['m.a.b', 2], "resource.data.get('m', 0).a.b == 2"],
  'query/one-key-path-to-the-filtered-field': [['n', 1], "resource.data.get(['n'], 0) == 1"],
  'query/string-key-to-the-filtered-field': [['n', 1], "resource.data.get('n', 0) == 1"],
  'query/fails-a-number-in-the-path': [['n', 1], "[resource.data.get(['n', 1], 0)].size() == 1"],
  'query/fails-a-number-key': [['n', 1], "[resource.data.get(1, 0)].size() == 1"],
};

/** The rules of one row: one allow. */
export const rulesFor = (expression, method = 'get') => `rules_version = '2';
service cloud.firestore {
  match /databases/{database}/documents {
    match /c/{document} {
      allow ${method}: if ${expression};
    }
  }
}
`;

/** Every row as `{id, method, target, signedIn, where, expression}`, in the order `observe` makes them. */
export const rows = () => [
  ...Object.entries(EXPRESSIONS).map(([id, expression]) => ({ id, method: 'get', target: 'c/x', signedIn: false, expression })),
  ...Object.entries(SIGNED_IN).map(([id, expression]) => ({ id, method: 'get', target: 'c/x', signedIn: true, expression })),
  ...Object.entries(LISTS).map(([id, expression]) => ({ id, method: 'list', target: 'c', signedIn: false, expression })),
  ...Object.entries(SIGNED_IN_LISTS).map(([id, expression]) => ({ id, method: 'list', target: 'c', signedIn: true, expression })),
  ...Object.entries(QUERIES).map(([id, [where, expression]]) => ({ id, method: 'list', target: 'c', signedIn: false, where, expression })),
];

// An unsigned token, which only a local emulator accepts; it is made for each
// run and never recorded.
const token = () => {
  const part = (value) => Buffer.from(JSON.stringify(value)).toString('base64url');
  const issued = Math.floor(Date.now() / 1000) - 30;
  return `${part({ alg: 'none', typ: 'JWT' })}.${part({
    ...CLAIMS, aud: project, auth_time: issued, exp: issued + 86_400, iat: issued,
    firebase: { sign_in_provider: 'custom' }, iss: `https://securetoken.google.com/${project}`, sub: 'alice', user_id: 'alice',
  })}.`;
};

export const observe = async (host, log = () => {}) => {
  const owner = { authorization: 'Bearer owner', 'content-type': 'application/json' };
  const map = (fields) => ({ mapValue: { fields } });
  const seeded = await fetch(`http://${host}/v1/${documents}/c/x`, {
    method: 'PATCH', headers: owner,
    body: JSON.stringify({ fields: { n: { integerValue: '1' }, m: map({ a: map({ b: { integerValue: '2' } }), s: { stringValue: 'text' } }) } }),
  });
  if (!seeded.ok) throw new Error(`seed failed: ${seeded.status} ${await seeded.text()}`);
  const signedIn = { authorization: `Bearer ${token()}` };
  const answers = {};
  for (const { id, method, target, signedIn: caller, where, expression } of rows()) {
    const installed = await fetch(`http://${host}/emulator/v1/projects/${project}:securityRules`, {
      method: 'PUT',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ rules: { files: [{ name: 'firestore.rules', content: rulesFor(expression, method) }] } }),
    });
    await installed.arrayBuffer();
    if (!installed.ok) {
      answers[id] = { rulesRefused: installed.status };
      log(`${id}: rules refused ${installed.status}`);
      continue;
    }
    const headers = caller ? signedIn : {};
    const answered = await (where
      ? fetch(`http://${host}/v1/${documents}:runQuery`, {
        method: 'POST', headers: { ...headers, 'content-type': 'application/json' },
        body: JSON.stringify({ structuredQuery: {
          from: [{ collectionId: target }],
          where: { fieldFilter: { field: { fieldPath: where[0] }, op: 'EQUAL', value: { integerValue: String(where[1]) } } },
        } }),
      })
      : fetch(`http://${host}/v1/${documents}/${target}`, { headers }));
    await answered.arrayBuffer();
    answers[id] = { status: answered.status };
    log(`${id}: ${answered.status}`);
  }
  return { answers };
};
