# Compatibility

Firenook is not yet a universal Firebase Emulator Suite replacement.

| Surface | 0.2.0 | Not claimed |
| --- | --- | --- |
| Firestore | Native/Admin and browser SDK paths, rules, realtime targets, queries that name no collection as the SDK's `recursiveDelete` sends them, disk/WAL, official-format import/export, named databases with per-database rules | Every production feature, edition or arbitrary client version |
| Auth | Every operation the official Auth emulator implements (61), replayed from a 1068-step oracle corpus and an 18-step custom-claims-limit corpus with parity: password, anonymous, custom token, email link, phone, fake IdP (Google/Apple/SAML/OIDC-shaped credentials), account update/delete, OOB and phone codes, session cookies, tenants, SMS MFA, passkeys, Admin batch create/get/delete/query, project and tenant configuration, emulator inspection routes, legacy `relyingparty` routes, blocking functions and lifecycle triggers, official-format export/import, the local popup/redirect helper pages | Anything the official emulator itself answers with 501 (IdP/SAML/OIDC provider configuration, `initializeAuth`, IAM on tenants, Game Center, reCAPTCHA enforcement, TOTP MFA); real email/SMS delivery; production token verification |
| Storage | Captured Firebase/GCS paths, including uploads as the native iOS and Android SDKs and browsers send them, checked with the real clients; metadata, gzip, pagination, single-file and multi-bucket rules, export/import; Security Rules evaluated natively (no Java) with the recorded official request model and production expression semantics, including `firestore.get`/`exists` and `/internal/setRules` | All GCS features; the official emulator's missing `request.method` (production semantics are followed and recorded as a divergence) |
| Functions | Firenook runtime with one Node worker per codebase: discovery through the pinned SDK control API or `functions.yaml`, HTTP/callable/streaming, Firestore/Storage/Auth/Pub/Sub/Eventarc/schedule/task-queue triggers (one on a service the suite does not run is listed and warned about), blocking Auth functions, params resolved as the official CLI answers them without a terminal, dotenv files including `.env.<alias>`, secret files, reload, background controls, `--inspect-functions`; every invocation kept with its request or event, its answer, its timing and the log lines it printed (the last 2,000, at most 64 MiB) | Pure Rust JavaScript execution, a network sandbox, Python/Dart runtimes, Secret Manager access, Firebase Alerts delivery (an alert function is listed and receives nothing), request headers named `x-firenook-*` (the engine's own, removed before a function sees them) |
| Extensions | Resolved and run by Firenook with the recorded parameter, spec and trigger semantics from local, vendored, cached or registry sources; an instance whose triggers need a service the suite does not emulate or does not start is left out and named; an instance's parameter files are watched and a change reloads that instance | Dynamic (in-code) extensions, lifecycle tasks (onInstall/onUpdate/onConfigure: an extension's task-queue functions are not delivered, as on the official emulator), Secret Manager access |
| Eventarc | Trigger registration, `getTriggers` and `publishEvents` on the `google` and named channels, delivery to `onCustomEventPublished` handlers by event type and filters; every event kept with what each subscription did, including events that could not be read or that nothing listens for (the last 1,000, at most 16 MiB) | Firebase Alerts on the native channel |
| Cloud Tasks | The official emulator's four routes (queue registration, enqueue, delete, `/queueStats`), a queue per `onTaskDispatched` export, and its dispatcher (token bucket, dispatch slots, the `X-CloudTasks-*` headers, the retry ladder and backoff formula, execution count on non-5xx failures, `dispatchDeadline`), replayed from a 61-step oracle corpus with parity; the Admin SDK's `taskQueue().enqueue()`/`delete()` under `CLOUD_TASKS_EMULATOR_HOST`. The console lists queues and tasks, pauses, resumes and purges queues, runs, stops and deletes tasks, holds scheduled tasks until their time, and records what a re-registration drops; the Tasks port is unchanged | Everything the official emulator does not do either, on the Tasks port: `scheduleTime` as a delay, OIDC tokens, queue pause/resume/purge and task listing (the console's controls are not an API), the Cloud Tasks v2 API surface, persistence |
| Pub/Sub | Every RPC of the official emulator (`google.pubsub.v1` Publisher, Subscriber, SchemaService and `google.iam.v1` IAMPolicy) over gRPC and HTTP/JSON on one port, replayed from a 916-step oracle corpus with parity: topics, publish, subscriptions with ack deadlines, redelivery, dead-letter and retry policies, ordering keys, filters, retention, seek, snapshots, pull, streaming pull, push delivery with retries, Avro schemas with revisions and topic binding, function delivery through `emulator-sub-<topic>`; dead-lettered messages reach functions on the dead-letter topic; schedules run in their declared time zone. The console's history, backlog peeking, force acknowledge and release, publish jobs, schedule pause and run now are console-only: no client protocol reaches them | Protocol Buffer schemas, IAM, `detachSubscription` and `updateSnapshot` (the official emulator answers 501 too); BigQuery/Cloud Storage/Bigtable export subscriptions; persistence across restarts (the official emulator has none) |
| Hub/UI | Captured discovery/control/logging paths and `/api/config`; the logging feed writes levels in lower case and `--debug-log` keeps every line whole, as the official CLI does; the hub lists only the services that run. The UI port serves Firenook's own console at `/console`, which covers every service the suite runs; the port's root and the official UI's page addresses lead to it | Google's Emulator UI itself, not served since `0.2.0-next.3` ([the parity checklist](support/console-parity.md) maps each of its features to the console screen that covers it), and its test Firebase Alerts, which wait on alert delivery; the official feed's `user` level for a function's console output |
| Other services | None claimed | Realtime Database, Hosting, App Hosting, Data Connect and universal extensions (a `firebase.json` that configures them is accepted; those emulators are skipped with a warning) |
| CLI | `init` / `init --adopt`, `use`, `target:apply` / `target:clear`, `setup` (nothing to download since `0.2.0-next.3`), `doctor`, `emulators:start` / `emulators:exec` (any service subset, `--only`, `--ui`, `--debug`, the official compatibility flags, a shell-string script), `emulators:export` on a running suite, `firestore:delete`, `functions:invoke` for HTTPS/callable calls and background events, `ext:vendor`, `mcp`, state/resume | `functions:shell` (Firenook never starts a second Functions runtime), cloud deploy, login, and the official terminal launch experience (banner and status table) |
| Configuration | `firebase.json` service derivation as the official `filterEmulatorTargets`, `storage` object/array/absent, `firestore` object or database array, any project id (demo or real, with the official banners), any listen host (loopback connect addresses for a wildcard bind, one warning for a public bind), `emulators.ui.enabled: false`, `emulators.singleProjectMode`, per-service ports incl. Eventarc/Tasks/logging/WebSocket, a missing `.firebaserc` | Per-service listen hosts that differ from the suite host |

Since `0.1.0-next.4` the published engine includes the Firestore
Requests/rule-evaluation tracing and rules-coverage tooling whose
[scoped source qualification](support/phase-bcd-qualification.md) preceded it;
`firenook emulators:start` records bounded diagnostics by default and
`--no-diagnostics` disables them. Since `0.1.0-next.7` the Eventarc port
serves trigger registration, `getTriggers` and `publishEvents` on the `google`
and named channels and delivers to `onCustomEventPublished` handlers. Since
`0.1.0-next.9` the Tasks port is the Cloud Tasks emulator described above.

Functions workers print what they printed before: the terminal and the
logging feed carry the same lines, while the console also keeps each line
with the invocation that printed it. Request headers whose names start with
`x-firenook-` are the engine's control headers and are removed before a
function sees them, from `headers` and `rawHeaders` alike; an answer carries
`x-firenook-execution` only when its request asked for it. A worker ends
itself within a second of its runtime going away, so an engine killed
outright leaves no Node process behind.

While the suite runs, each Extensions instance's parameter files
(`extensions/<id>.env`, `extensions/<id>.env.<suffix>` and
`extensions/<id>.secret.local`) are watched: a change reloads that instance
in place, and a change that does not load is logged with its error. Writes
the console makes itself reload once, and are put back when the new values
do not load.

Firenook serves every Firestore database named on the wire
(`projects/{project}/databases/{database}`), applies rules per database and
exports every database of the project into the one `firestore_export`, which
an import restores in full. A `firebase.json` `firestore` array lists one
entry per database (`database`, `rules`, `indexes`; an entry without
`database` is `(default)`, and a project may list only named databases); each
entry's rules govern that database until a project-wide
`PUT /emulator/v1/projects/{project}:securityRules` hot reload, which replaces
the project's rules for every database as it does on the official emulator. A
database `firebase.json` does not list is governed by the `(default)` entry's
rules, or by the first entry's when there is no `(default)` entry, and follows
them as they change: the official emulator applies its one rules file to
every database, an unlisted one included
(`conformance/fixtures/request-identity-v1`), so an unlisted database is never
open while rules are configured. The official emulator refuses more than one
database (`Cloud Firestore Emulator does not support multiple databases yet.`)
and then loads no rules at all.

The official emulator answers every query, so one that needs a composite
index passes there and fails in production. `emulators:start` and
`emulators:exec` answer it too, and warn once per missing index, in the plain
log, the terminal screen and the console's log (`firestore.index.missing`),
with the entry to copy into that database's `firestore.indexes.json` (a field
override that keeps the field's automatic indexes when a collection group
query needs a single-field one). The console's Firestore Indexes page lists
every missing index with the first query that needed it (its fields and
operators, never its values) and how many did, and adds it to the file (or
takes a declared one out) in one click, and the MCP tool
`firestore_missing_indexes` answers the same list. `--strict-indexes`
refuses the query with `FAILED_PRECONDITION`, as production does. The index
file is watched like the rules file: saved, it is in force for the next
query, with no restart, and one that is not valid leaves the indexes in force
and says why. The console's own queries are neither warned of nor refused. Whether an index serves a query follows
Firestore's documented rules: equality (`==`, `in`) and array-contains fields
first, in any order, an equality field in either direction; then exactly the
query's ordering (its `orderBy` fields, then each other inequality field in
field-path order with the last `orderBy`'s direction), a reversed index being
another index; several indexes merged for equalities and an `orderBy` alone,
each ending with that ordering, but not for a range or inequality filter;
equalities alone, array-contains beside equalities, and one inequality
ordered by its own field need no composite index. An aggregation is answered
from one index, never from merged ones, so one over more than one field needs
the composite index: production refuses a count and sum over two equalities
for want of it (`conformance/fixtures/rest-v1`). Not documented, and so not
verified against production: equality fields in any order within an index (the
documentation shows them as a prefix), merging with more than one `orderBy`
field or with array-contains, a collection-group index serving a collection
query (treated as not serving), an explicit `orderBy('__name__')` (not part of
the index required), queries with `or`, whose fields are checked as one
query instead of one disjunction at a time, and the aggregation rule for any
other aggregation than that count and sum over equalities (a count alone, an
average, array-contains).

Who a Firestore request is from follows the official emulator on gRPC, REST
and WebChannel alike (`conformance/fixtures/request-identity-v1`). A request
without an `Authorization` header is a signed-out client, which is what the
client SDKs send while nobody is signed in, and the rules decide it;
`Bearer owner`, in any letter case, which the Admin SDKs send, skips them.
Any other `Bearer` token is read, not verified: its times, its project
(`aud`, `iss`), its algorithm, its signature and its claims are not checked,
`request.auth.uid` is its `sub` claim when that is a string (null otherwise)
and `request.auth.token` is its payload, so the tokens
`@firebase/rules-unit-testing` mints, issued at time 0, are read like any
other. A header that is not three base64 JSON segments is `INVALID_ARGUMENT`,
as on the official emulator, which answers a credential that is not `Bearer`
with an empty `UNKNOWN` instead. `ListCollectionIds` needs the owner, with
rules or without, as officially; so does `PartitionQuery`, which the
official emulator does not implement, and Enterprise pipelines are ruled as
the query they run. Since `0.2.0`; before it, a gRPC request without a
header was the owner and skipped the rules, and an expired token or one for
another project was `UNAUTHENTICATED`.

A request the rules refuse is `PERMISSION_DENIED` with production's text,
`Missing or insufficient permissions.`, followed on the next line by what the
official emulator adds: each allow that refused it (`false for 'get' @ L4`,
or the condition's failure in place of `false`), or `No matching allow
statements` when no allow applies. The console log's line for the refusal
names the rules file and line (`firestore.rules:4`), and the console's
request view marks the lines in the rules. The REST front reads a body typed
`text/plain` (with any parameters) or not typed at all as JSON, as the
official emulator does, so the reload route takes the rules
`@firebase/rules-unit-testing` sends.

A rules function is not failed by an error in an argument or a `let` value it
does not read, as on the official emulator
(`conformance/fixtures/rules-binding-errors-v1`): the error is raised where
the function reads the name, so `allowed(get(path).data.owner)` holds when
the branch that decides it does not read the owner, whether or not the
document exists. The value is evaluated all the same, and its document reads
and expressions count. `get()` and `getAfter()` of a missing document are
`null`. Up to `0.2.7` such an argument or `let` value denied the request
where it was written, and `get()` of a missing document was an error.

`get(key, default)` on a rules map takes a list of keys as a path into nested
maps, as on the official emulator
(`conformance/fixtures/rules-map-get-v1`): `request.auth.get(['token',
'role'], null)` reads a claim, and a path that leads nowhere answers the
default. Up to `0.2.7` a list key was an error, which denied the request.

Rules that nest one expression too deep do not compile, as in production: a
node 100 levels down (99 `&&` terms of `request.auth.token.n >= k`, or 100
`true` terms) is refused with production's `Expression is too complex to
evaluate safely.`, once per such node, where it starts, in a reload's
`Error compiling rules:` answer as anywhere else. Production also fails some
shorter long chains with 500 INTERNAL (from 52 such terms); Firenook evaluates
them. Since `0.2.4`.

Firestore timestamp values are stored to the microsecond, as production
stores them ("any additional precision is rounded down") and as the official
emulator answers a write (`conformance/fixtures/developer-tools-request-values-v1`):
a finer value in a document, a map or array in it, or a transform's operand
is rounded down before rules see the write, on REST, gRPC and WebChannel
alike. Since `0.2.0-next.7`; an export of data saved earlier with a finer
value rounds it down too, where it used to refuse the whole export.

Every Firestore REST v1 method the official emulator answers is answered with
its status and body (most error messages are Firenook's own words), checked by
`conformance/test/rest-methods.test.ts` and `rest-rules.test.ts`, which run
against both emulators: get, list (`pageSize`,
`pageToken`, `orderBy`, `mask`, `showMissing`), createDocument (`documentId`
or a 20-character automatic id, `mask`, ALREADY_EXISTS, Security Rules as a
create), patch (`updateMask`, `mask`, `currentDocument`), delete, batchGet,
beginTransaction, commit, rollback, runQuery and runAggregationQuery at the
root or under a document with a transaction, a new transaction or a read time,
listCollectionIds and batchWrite. An empty body is `{}`, and a body that is not
a JSON object is "Payload isn't valid for request.". A transaction that has
ended is ABORTED. Since `0.2.0`. Firenook keeps production's behaviour where
the official REST adapter departs from it: it answers partitionQuery (the
official emulator: UNIMPLEMENTED), compares a `currentDocument.updateTime`
given in the query string (the official adapter reads it as 0 and refuses
every one), reads `readTime` and `transaction` given to get and list (the
official adapter refuses the first and never answers the second), applies
`mask` with `showMissing`, refuses two `currentDocument` preconditions at once,
refuses writes and reads naming another project, ends a runQuery stream without
`"done": true` (as production does), and answers ExecutePipeline on a Standard
edition database with FAILED_PRECONDITION (the official emulator:
INVALID_ARGUMENT). Its transactions are optimistic: a write that conflicts
with a read-write transaction succeeds and the transaction's commit is
ABORTED, where the official emulator holds a lock and aborts the write
(`Transaction lock timeout.`, after about two seconds). A write conflicts
when it changes a document the transaction read, or changes the results of
a query the transaction ran, including one that found nothing.

Each configured Firestore rules file is watched while the suite runs and
reloaded on change, as the official CLI watches the configured rules file
(chokidar) and re-uploads it. One second after the last change in a burst the
file is compiled and installed for the database that configures it. A file
identical to the rules in force is left alone (the console's own save lands
there), and a file that does not compile leaves the rules in force serving
requests: the diagnostics are logged and the console shows them beside the
file. A file that compiles with warnings (an unknown service or method, a
parameter nothing reads) is put in force, and each warning is logged as the
official CLI logs it after a reload (`firestore.rules:2:9 - WARNING Invalid
service name: cloud.firestor.`). Firenook logs them at start too, where the
official CLI says nothing: rules of a misspelled service compile and govern
nothing, so every request is denied, in both.

Storage rules files are watched and reloaded on change the same way, whether
or not Firestore runs: a `storage: { rules }` file governs every bucket, and
each `storage` target's file governs every bucket `.firebaserc` maps the
target to (a demo project with a target mapped to no bucket ignores every
target for the default open rules, as officially:
`conformance/fixtures/storage-demo-targets-v1`). A file that does not compile
leaves the previous rules in force, as the official watcher keeps its previous
ruleset. (`/internal/setRules` keeps the official semantics: a body that does
not compile leaves no ruleset until the next valid one.)

Storage events are sent only when the suite runs Functions, as the official
emulator dispatches them only then; with `--only storage` an upload, a
metadata change or a delete queues nothing.

Resumable upload sessions idle for seven days are removed with their staged
bytes (production expires a resumable session URI after a week; the official
emulator keeps unfinished sessions for ever).

The console works on Storage through its own routes, never through the
protocol, and a few of its behaviours have no counterpart in the official
emulator. It reads and writes as Admin in a bucket no rules govern, where
the emulator refuses every request, the Admin SDK's included, and the page
says so. A zero-byte `folder/` marker object is shown as an empty folder
(the protocol still lists it). Its uploads mint a download token and send
the finalize event as an upload through the SDK does (a text edited in
place as Admin keeps the file's tokens); a copy mints its own token, and a
move is one operation that sends the events a copy and then a delete would
send.
Bulk work runs in batches of 200 and waits between batches while the
Functions emulator has more than 10,000 requests queued. A client
identity's console listing read again within a minute (a refresh, a live
update) is recorded as one rules decision, not one per read.

Auth's action links (password reset, email verification, email sign-in and
email change) always carry the Auth emulator's own address, as the
registered official emulator's do, including for a code requested through
the console. Custom claims are held to the 1,000 limit as the official
emulator counts them: JavaScript string length (UTF-16 code units) of the
compact JSON, so `é` counts one and an emoji two. Auth state is written to
`auth-state.json` after the response instead of before it: a change reaches
the file within 250 ms (four times the last encode when that is longer,
which only a very large state takes), encoded off the request path, while
the native checkpoint, an import and a clean stop write it at once. A tool
that reads the file while the suite runs can see a state that much older.

Pub/Sub keeps three deliberate divergences from the official emulator, each
following production or the official architecture where the recorded corpus
says nothing. An acknowledged message is dropped once nothing can bring it back
(the subscription retains acknowledged messages, a snapshot lists or predates
it, or another subscription of the topic still holds it), so turning
`retainAckedMessages` on later does not bring earlier acknowledgements back to a
seek. A topic's history is a bounded ring (the newest 5,000 messages and 16 MiB,
or its retention window up to 100,000 messages and 256 MiB, 512 MiB across
topics), and topic retention seeds a new subscription from that ring, so a
topic whose retention is set later seeds only what the ring kept while it was
off. A message forwarded to a dead-letter topic reaches the functions listening
there, as any publish does; no capture of the official emulator confirms this
yet.

The package supports only its enumerated native targets after their exact
candidate checks pass. Linux musl, Windows ARM64/32-bit, network-filesystem
durability and Windows power-loss recovery are not qualified.

Use synthetic demo data, loopback interfaces and a representative private
consumer test before adoption. A real project id never makes the suite contact
Firebase (every Functions worker gets the emulator hosts and no Google
credentials), but user code with explicit credentials can still reach the
real project; a non-loopback listen host exposes the unauthenticated emulators
to the network. Consult the CLI guide for the configuration contract. Performance depends on workload and hardware; source separation
is not evidence of faster execution or lower memory.
