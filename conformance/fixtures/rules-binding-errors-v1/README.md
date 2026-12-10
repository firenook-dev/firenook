# Errors bound by a rules function, and `get()` of a missing document

Independent live capture from the official Firestore emulator 1.22.0, using only
one synthetic document and local signed-out callers. The jar, Node and Java
identities are recorded in `fixture.json`. `passed` means the capture completed,
not that every request succeeded. No production project or consumer data is used.

Each row installs rules that allow one signed-out request only if an expression
holds, and makes it: a `get` of `c/x` (which exists), a `get` of `c/missing`
(which does not), a list of `c`, or a create of `c/new`. 200 means the expression
held and 403 that it was false or an error; for `c/missing` a held expression
answers 404, the allowed read finding nothing. The expressions and the functions
they call are in `conformance/src/suite/rules-binding-errors-observe.mjs`.

Observed contracts:

- An argument of a user function, and the value of a `let`, is evaluated where it
  is written, whether or not the function reads it. When it fails, the call goes
  on, and the error is raised where the function reads the name: a function that
  never reads it, or reads it only under an `||` or `&&` the other operand
  decides, or in the branch of a conditional not taken, is not failed by it
  (`argument/*`, `let/*`). Read, it fails the function as it would inline.
- This is not lazy evaluation. An unused argument's or `let` value's document
  reads count towards the ten a request may make (`access/*`), and its
  expressions towards the 1000 a request may evaluate (`budget/*`). The read past
  the ten is an error like any other, held back the same way; running out of
  expressions is not, since every later step fails too.
- The budget rows put each call after a list that leaves it an exact number of
  expressions: a call costs one, each argument what its expression costs, each
  read of a parameter or `let` name one, and each `let` one more than its value.
- Only user function arguments and `let` values hold an error back. A list
  element, a map value and the argument of a built-in fail where they are
  (`inline/*`).
- An argument is evaluated in the scope of the call: it reads the caller's
  parameters, `let` names and wildcards (`scope/*`).
- `get()` and `getAfter()` of a missing document are `null`, so `get(path) ==
  null` holds; reading a field of that null is the error. `resource` of a missing
  document is `null` the same way (`missing/*`, `missing-resource/*`,
  `create/*`).

`conformance/test/rules-binding-errors-replay.test.mjs` replays the capture, with
no differences accepted.

Re-record into a new directory with
`node conformance/src/suite/capture-rules-binding-errors.mjs <fresh-directory>`.
