import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import test from 'node:test';
import { rows } from '../src/suite/rules-map-get-observe.mjs';

test('the capture pins what the official rules runtime makes of get() with a list of keys', async () => {
  const root = new URL('../fixtures/rules-map-get-v1/', import.meta.url);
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
  const refused = new Set([
    // A `get` that is an error.
    'fails/a-number-in-the-path', 'fails/a-null-in-the-path', 'fails/a-number-after-an-absent-key', 'fails/a-number-after-a-list',
    'fails/a-list-in-the-path', 'fails/a-number-key', 'fails/a-null-key', 'fails/a-boolean-key', 'fails/a-map-key', 'fails/one-argument',
    'fails/an-erroring-default-with-the-key-present', 'fails/an-erroring-default-with-the-path-present',
    'signed-out/fails-a-string-key', 'signed-out/fails-a-path', 'query/fails-a-number-in-the-path', 'query/fails-a-number-key',
    // An expression that is false: a query's rules read no document, and a
    // filtered field is not the default.
    'list/path-is-not-the-document', 'query/path-to-the-filtered-field-is-not-the-default',
  ]);
  for (const id of refused) assert.ok(id in fixture.answers, id);
  // Every other row's expression holds: a path reads through nested maps, and
  // answers the default where it leads nowhere.
  for (const id of Object.keys(fixture.answers)) assert.equal(status(id), refused.has(id) ? 403 : 200, id);
});
