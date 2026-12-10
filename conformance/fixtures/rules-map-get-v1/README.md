# `get(key, default)` on a rules map with a list of keys

Independent live capture from the official Firestore emulator 1.22.0, using only
one synthetic document and local callers: signed out, or signed in with an
unsigned token made for the run and not recorded. The jar, Node and Java
identities are recorded in `fixture.json`. `passed` means the capture completed,
not that every request succeeded. No production project or consumer data is used.

Each row installs rules that allow one request only if an expression holds, and
makes it: a `get` of `c/x`, which holds `{n: 1, m: {a: {b: 2}, s: 'text'}}`, a
list of `c`, or a query of `c` with one equality filter. 200 means the expression
held and 403 that it was false or an error. The expressions are in
`conformance/src/suite/rules-map-get-observe.mjs`.

Observed contracts:

- A key that is a string names one key of the map, dots and all (`string/*`).
- A key that is a list is a path: each element names a key one map further in,
  so `{'a': {'b': 1}}.get(['a', 'b'], 0)` is `1`. The answer is the default when
  a key is absent, and when the value a key is read from is not a map: a number,
  a string, a list or `null`. A value found is answered as it is, `null`
  included. An element is one key, dots and all, and the empty path is the map
  itself (`path/*`).
- The `fails/*` rows put the `get` in a list and take its size, so they deny only
  when the `get` itself is an error. A path element that is not a string is an
  error wherever it stands in the path, even after a key that is absent. So is a
  key that is neither a string nor a list, a `get` with one argument, and a
  default that fails, though the key is present.
- A document's data and the maps in it take a path the same way (`resource/*`),
  and so do `request.auth`, a map of `uid` and `token`, and the token's claims
  (`auth/*`). Signed out, `request.auth` is `null` and has no `get`
  (`signed-out/*`).
- A query's rules are proved without a document. There a path to a field the
  query's filter constrains, or to a map holding it, reads that field, from the
  data or from a map above the field; any other path is the default, as a string
  key is. A path element or key of the wrong type is an error there too
  (`list/*`, `query/*`).

`conformance/test/rules-map-get-replay.test.mjs` replays the capture, with no
differences accepted.

Re-record into a new directory with
`node conformance/src/suite/capture-rules-map-get.mjs <fresh-directory>`.
