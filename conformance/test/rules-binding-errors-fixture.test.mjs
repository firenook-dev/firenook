import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import { BUDGETS, rows } from '../src/suite/rules-binding-errors-observe.mjs';

test('the capture pins what the official rules runtime makes of an error bound to a name', async () => {
  const root = new URL('../fixtures/rules-binding-errors-v1/', import.meta.url);
  const bytes = await readFile(new URL('fixture.json', root));
  const sha = (await readFile(new URL('SHA256SUMS', root), 'utf8')).split(' ')[0];
  assert.equal(createHash('sha256').update(bytes).digest('hex'), sha);
  const fixture = JSON.parse(bytes);
  assert.equal(fixture.syntheticOnly, true);
  assert.equal(fixture.passed, true);
  assert.equal(fixture.oracle.firestore, '1.22.0');
  assert.deepEqual(Object.keys(fixture.answers), rows().map((row) => row.id));
  // Every row's rules installed: each answer is a request's status.
  for (const [id, answer] of Object.entries(fixture.answers)) assert.deepEqual(Object.keys(answer), ['status'], id);
  const status = (id) => fixture.answers[id].status;
  const held = (ids) => { for (const id of ids) assert.equal(status(id), 200, id); };
  const refused = (ids) => { for (const id of ids) assert.equal(status(id), 403, id); };

  // An error in an argument or a let value fails the function only where the
  // function reads the name.
  held(['argument/unused-division-by-zero', 'argument/unused-missing-field', 'argument/unused-field-of-a-missing-document', 'argument/unused-uid-of-a-signed-out-caller', 'argument/unused-list-holding-an-error', 'argument/unused-second-of-two', 'argument/unused-through-two-functions', 'argument/bound-to-an-unused-let']);
  held(['argument/read-under-or-true', 'argument/read-under-and-false', 'argument/not-reached-after-a-true-or', 'argument/not-reached-in-a-conditional']);
  refused(['argument/read', 'argument/read-twice', 'argument/read-through-two-functions', 'argument/reached-after-a-false-or', 'argument/reached-in-a-conditional']);
  held(['let/unused', 'let/unused-field-of-a-missing-document', 'let/read-under-or-true', 'let/chain-unused']);
  refused(['let/read', 'let/chain-read']);
  // Nothing else holds an error back.
  refused(['inline/error', 'inline/list-element', 'inline/map-value', 'inline/built-in-argument']);
  held(['inline/error-under-or-true', 'inline/call-error-under-or-true']);
  held(['scope/argument-reads-the-caller-parameter', 'scope/argument-reads-the-caller-let', 'scope/argument-reads-the-caller-wildcard']);

  // get() of a missing document is null.
  held(['missing/get-is-null', 'missing/get-as-an-unused-argument', 'missing/field-of-get-under-or-true', 'missing/exists-is-false']);
  refused(['missing/get-is-not-something', 'missing/field-of-get-is-an-error']);
  assert.equal(status('missing-resource/is-null'), 404);
  assert.equal(status('missing-resource/unused-field-argument'), 404);
  assert.equal(status('missing-resource/field-argument-read-under-or-true'), 404);
  refused(['missing-resource/field-is-an-error', 'missing-resource/field-argument-read']);

  // An unused argument or let value is evaluated all the same: its document
  // reads count, and so do its expressions.
  held(['access/ten-in-an-unused-argument', 'access/eleven-in-an-unused-argument', 'access/nine-in-an-unused-argument-then-one', 'access/nine-in-an-unused-let-then-one']);
  refused(['access/ten-in-an-unused-argument-then-one', 'access/ten-in-an-unused-let-then-one']);
  for (const [id, row] of Object.entries(BUDGETS)) {
    assert.equal(status(id), row.fits ? 200 : 403, id);
  }

  held(['list/unused-argument-error', 'list/unused-field-of-a-missing-document']);
  refused(['list/argument-read']);
  held(['create/unused-field-of-the-missing-resource', 'create/get-after-of-a-missing-document-is-null', 'create/unused-field-of-get-after']);
  refused(['create/field-of-the-missing-resource-read']);
});
