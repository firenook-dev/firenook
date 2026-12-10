# Firenook design

This living specification describes generic product contracts. Application
architecture, exports, routes, credentials and acceptance logs belong outside
this repository. A passing fixture is evidence for its recorded scope only.

## Components

| Component | Responsibility |
| --- | --- |
| core-store | Database isolation, in-memory and redb-backed snapshots, journal/recovery, scoped iteration |
| query-engine | Filtering, ordering, projection, cursors, aggregation and query planning |
| watch-broker | Multi-target snapshots, change tracking, compact retained documents and resume/checkpoint semantics |
| grpc-front / rest-front / webchannel-front | SDK transport adapters over the shared store/query/watch engine |
| rules-engine / rules-runtime | Firestore expression evaluation, query authorization and atomic-write rule context |
| export-format | Official-format metadata, entity records and streaming LevelDB log framing |
| auth-front / storage-front | Local Auth APIs/browser helpers and Storage metadata/byte APIs |
| functions-bridge / suite-runtime | Trigger dispatch, owned child lifecycle and complete-suite startup/shutdown |
| functions-runtime / extensions | Owned Functions runtime (discovery, Node workers, routing, delivery, reload, blocking Auth functions) and the Extensions loader (parameters, specs, registry, source cache, vendoring) |
| pubsub-front | Pub/Sub broker (leases, redelivery, dead-lettering, ordering keys, filters, seek/snapshots, push, Avro schemas) behind the `google.pubsub.v1` gRPC services and the HTTP/JSON transcoder on one port; function delivery and `onSchedule` ticks (the scheduler and its `ScheduleControl`); the console's history rings, read models and controls |
| tasks-front | Cloud Tasks emulator: queue registry (one queue per `onTaskDispatched` export, plus caller registration), the official four routes with Express-shaped answers, the dispatcher (token bucket, dispatch slots, `X-CloudTasks-*` headers, retry ladder, dispatch deadline) and `/queueStats`; the console's attempt logs, history, read models and controls |
| suite-front | Hub/UI/control adapters |
| console-front | The Console API and the embedded console (the emulator's own client-only UI, built from `console/`), mounted under `/console` on the UI port |
| capture-proxy | Synthetic oracle traffic capture with credential redaction; not an application gateway |
| npm CLI | Platform selection, dependency/asset checks, configuration validation and state ownership |

## Persistence and memory

The npm launcher selects disk/WAL by default. Working state is distinct from
immutable input exports. Resume is explicit; startup must not silently clear a
previous state directory. Graceful shutdown waits for owned Functions processes
and requested exports. Native persistence does not make a requested complete
export free or instantaneous.

Collection queries use scoped disk iteration with overlays; collection-group
lookups use indexed scope selection. Watch state retains compact encoded
documents, decoding as needed. The scaling regression uses 200,000 synthetic
documents, eleven parallel collection reads and listener fan-out. Linux checks
its fixed latency and RSS bounds; a macOS skip is not a Linux memory pass.
Process memory must be measured separately from browsers, application runtimes
and compatibility helpers. The default redb cache budget is 64 MiB.

### Document listing

`ListDocuments` (the REST `GET .../documents/<collection>` shape and the
Admin SDK's `listDocuments`) serves a named collection from the store's scoped
collection iterator, the same index the query engine uses, and stops after one
page plus a witness document when the order is the default `__key__` ascending.
It never scans the database. Measured on the private consumer seed the
`pageSize=1` listing went from 1.3 s (a 211,202-document scan per request) to
1-4 ms. A listing ordered by a document field still reads the whole collection,
as a query without a field index would, and a listing with no collection id
(every direct child of a parent across collections) or with `showMissing`
still scans, matching the official emulator's semantics for those rare shapes.

### Write-behind durability

Disk mode acknowledges a commit after two cheap steps: the journal record is
written with a plain `write` (no sync) and redb commits with
`Durability::None`. Both stores are then flushed together once a second by a
background flusher, and by `Store::flush` at shutdown: the journal is synced,
an empty durable redb commit persists every earlier non-durable commit, and
the journal is truncated. redb's non-durable commits live in its own write
buffer, not the operating system's cache, so the journal is what makes an
acknowledged commit survive the process: the OS retains written bytes when the
process dies, and reopening replays journal records newer than redb's durable
revision. A kernel crash or power cut can lose at most the last interval's
commits; the journal's framing and CRCs end replay at a torn tail. A flush
failure marks the store as requiring a restart, exactly like a failed commit.
`DiskDurability::PerCommit` keeps the previous behaviour (sync the journal,
durable redb commit, checkpoint, on every commit) as the `--durability
per-commit` opt-in.

Storage follows the same contract with its own `metadata.journal`: each
metadata mutation is journaled with a `write`, committed to redb without a
sync, and uploaded object files are recorded rather than synced; the flusher
syncs those files first, then the journal, then commits redb durably with the
applied journal sequence, so metadata never becomes durable ahead of the bytes
it references. Whole-state replacement (import, reset) is always durable and
supersedes the journal.

Measured on an Apple Silicon Mac against the standalone Firestore front:
a single document set went from 13.1 ms to 0.59 ms, a 20-document batch from
14.1 ms to 0.81 ms, a read-modify-write transaction from 17.9 ms to 3.3 ms
and one thousand sequential sets from 14.7 s to 0.27 s; reads are unchanged.
The process-kill guarantee is tested by a child process that commits, aborts
before any flush, and is reopened by the parent, for both stores.

### Scans decode fields, not documents

A query that is not served in `__name__` order reads every document in its
scope. Disk scans hand those documents to the query engine still encoded
(`LazyDocument::Encoded`); filters, order keys, cursors and vector distances
read single fields from the encoding, and a document is decoded in full only
once it is part of the result page. Stored document values carry a field
directory (a `0xFF` marker, then the byte range of every top-level field, then
the plain bincode document) so a top-level field is reached without walking the
values before it; nested paths walk only inside their top-level subtree. Values
written before the directory existed have no marker and are read by walking,
so no migration is required, and they gain the directory when next rewritten.
A top-level `__name__ ==` or `__name__ in` filter reads its named documents
directly instead of scanning, and a count-only aggregation outside a
transaction counts the lazy scan without decoding anything.

Measured on the private consumer seed (a 10,918-document collection of about
30 KiB documents, Apple Silicon Mac, disk/WAL) against the official emulator
at p50: order by a field with limit 20 went from 642 ms to 106 ms (official
70 ms), an integer range from 630 ms to 107 ms (80 ms), `count()` from 737 ms
to 91 ms (65 ms), `__name__ in` ten ids from 646 ms to 10 ms (403 ms), and
`array-contains` from 257 ms to 50 ms (554 ms). The remaining gap on ordered
scans was the read and copy of every candidate's bytes out of redb, which the
field index's ordered walk (below) removes for one-field orders.

### Batch reads on the wire

A gRPC `BatchGetDocuments` that nothing but the wire reads (no rules to
evaluate for the caller, no field mask, no transaction recording the read)
never decodes its documents. Each stored document is walked as a flat list
of tokens over its bincode encoding (`EncodedDocument::tokens`), and the
`google.firestore.v1.Document` bytes are written from it in two passes: one
measures every value once, bottom-up, the other writes. The response type is
written by hand (`crates/grpc-front/src/wire.rs`) so a found document travels
as those bytes; its wire and JSON forms are the generated type's, and the
REST transport still receives decoded documents. Every other path that sends
documents (`GetDocument`, `RunQuery`) goes through the service's codec, which
writes the same bytes prost does with each nested length measured once
rather than once per level of nesting. Tests compare both against prost and
against the decoded path byte for byte. On 50 documents of many small nested
values the engine's CPU per batch read went from 45 ms to 6.6 ms.

### Field index

Disk mode keeps one more derived table beside the scope indexes: for each
direct collection and top-level field, every document holding the field,
sorted by its value in the query engine's order and then by document name
(`crates/core-store/src/disk/field_index.rs`, table `field_order_v1`). It
answers two kinds of query without scanning the collection.

A query whose filter has top-level `==` or `in` conjuncts on top-level fields
reads its candidates from that table; several conjuncts are joined zig-zag,
each seeking to the largest document id another is at, so the cost follows
the most selective one. A query whose normalized order is one top-level field
followed by `__name__` in the same direction walks that field's entries in
order, forwards or backwards, and stops as soon as its offset and limit are
met: `orderBy(createdAt, desc).limit(20)` reads twenty documents of a
collection of any size. Range, `==` and `in` filters on the field and the
cursors set where the walk starts and stops, a cursor naming a document of
the collection seeking inside its value; `==`/`in` conjuncts on other fields
are checked by one point read of their entry per value before a document is
read, so `where(theme == x).orderBy(rank).limit(20)` reads only documents of
that theme. When those conjuncts leave few documents, reading them through
their own index and sorting them is cheaper than a walk that passes every
document they skip: the planner counts the lookup's documents from the index
(up to 10,000) and walks only when a page's expected walk, `page × documents
/ matches` point reads, costs less than reading the matches, each worth 16
point reads (the store's document count standing in for the collection's). Collection groups, nested or `__name__` orders, several order
fields, `limitToLast`, `findNearest` and pinned document names keep the old
paths, and so do historical snapshots, whose overlay would have to be merged
in value order.

The index orders and narrows candidates and never decides a result: every
filter, order, cursor and limit is still evaluated on each candidate. The
value key gives the guarantee that leaves only correct results. Values the
engine compares as equal share one key, and a value that orders before
another has a smaller key: integers and doubles share one exact numeric domain
(inside `[-2^63, 2^63)` an integer part truncated toward zero and a signed
fraction, both exact, so `1` and `1.0`, `0` and `-0.0`, and `2^53 + 1` and
`2^53` are all right; NaN first, then the infinities and the doubles beyond
the integers in classes of their own), strings and bytes are escaped (`0x00`
as `0x00 0xFF`, the end as `0x00 0x00`) so the document id after them cannot
reorder them, and references key on their resource path with numeric ids by
value. A key is exact when equal keys imply equal values. Strings and bytes
longer than 64 bytes, references longer than 256, and non-empty arrays, maps
and vectors are not: their key keeps an order-preserving group (the prefix,
or the type and emptiness, or a vector's length), followed for a long value by
a 16-byte SHA-256 digest of the bytes it compares (the first 1,500 in the
Standard edition), so an equality still reads only that digest's documents.
The walk marks each run of one group and the engine sorts it with its own
comparator before the run takes its place in the results, keeping only the
keys and order values of as many members as the limit can reach. Every
top-level value of every type is indexed, so an order never misses a document
holding its field.

An entry is small: each `[database][collection path][field]` is named once in
a prefix table of the index's own by a 4-byte id, the entry key is `[prefix
id][value key][ordered document id]`, and its value is the document id as
stored, from which the candidate's key is rebuilt. Entries are written in the
redb transaction of the documents they describe, by the one mutation path
that ordinary commits, bulk seed loads and journal replay share; the previous
entries of a document are read from that same transaction, decoding its
arrays and maps only as far as their emptiness, so all three paths account a
document identically. The metadata key `field_order_v1_revision` records the
revision the index describes and is stamped with every commit. An open whose
persisted revision differs (a store last written by an older release, or with
the index switched off) decides so before replaying the journal and rebuilds
the index from every stored document in one transaction; that pass also
counts the documents for the memory accounting, so the open still reads the
store once. The same open drops the equality index releases before 0.2.0
kept (`field_equality_v1`, its prefix table and its revision key), so an older
release opening the store afterwards finds no revision and rebuilds its own
index rather than trust an empty one. `FIRENOOK_FIELD_INDEXES=0` (or `off`,
`false`) opens the store without the index: commits skip it, queries scan and
sort, and the next open with it rebuilds. Memory mode has no field index: its
documents are already decoded in memory.

Tests: the key is held to the comparator over every pair of a pool of edge
values (both NaNs, both zeros, the integers' edges and the doubles beside
them, strings and bytes around 64 and 1,500 bytes, numeric ids, arrays, maps,
vectors) and a million random pairs, in both editions: equal values share a
key, smaller values have smaller keys or share a group, exact keys are never
shared by different values, and no key extends another. Then a randomized run
of writes (set, patch, delete across collections and subcollections) and
queries (orders in both directions over mixed-type fields with missing
values, ranges, `==`/`in` on the field and on others, `!=`, `not-in`, cursors
inclusive and exclusive with and without a document, offsets, limits,
projections, `count()`) and historical snapshots, each compared between a
memory store, a disk store without the index and one with it; and every cursor
and range on every edge value. Breaking the numeric encoding, a cursor's
inclusivity, a range's bound or the sorting of a group each fails them.

### Saved data and its seed

`--resume-state` picks a `--state-dir` up only when it came from the same
project, buckets, state format and seed. The receipt (`native-state.json`)
keeps one whole-seed SHA-256, every file framed by its path and length in a
fixed order; engines up to 0.2.0-next.4 read the seed in full to compare it.
Beside it, `native-seed.json` records each file's size, modification time,
inode change time and SHA-256, bound to the receipt's fingerprint. A start
compares file details only and reads just the files whose details differ;
a file changed within two seconds of its recording is read once more, since
its times may not have caught a second change. The inode change time is what
catches a copy that preserved the modification time: no tool sets it back.

Files an operating system writes into folders it shows are outside the record:
`.DS_Store`, AppleDouble `._*`, `Icon\r`, `Thumbs.db`, `ehthumbs.db`,
`desktop.ini`, and the `__MACOSX`, `.Spotlight-V100`, `.Trashes`,
`.fseventsd` and `.TemporaryItems` folders. No importer reads them (the
Storage import skips `._*` metadata as well).

A first import hashes the seed on worker threads while it imports: workers
read and hash files ahead, within a 256 MB budget, and one thread folds them
in order into the whole-seed fingerprint, so the receipt keeps a value
earlier engines verify. A details scan before and after the import catches a
seed edited meanwhile. Data saved by an earlier engine has no record: its
first start reads the seed once, accepts the fingerprint with or without the
operating system's files, and writes the record. Measured on a 7.8 GB seed of
66,714 files on an Apple Silicon Mac: the details scan takes 0.15 to 0.25 s,
the full parallel read 2.3 s, where the earlier one-file-at-a-time read took
16 to 26 s.

A seed that did change refuses the start and names the files. The way out is
the developer's: import into a new `--state-dir`, or `firenook
state:adopt-seed`, which records the seed as it is now and keeps the previous
receipt beside the new one.

Data kept without a seed (`--resume-state` with no `--import`, as a new
project starts) records an empty seed path and fingerprint in the same
receipt format, so 0.2.0-next.6 and earlier read the receipt and refuse it
as a changed seed path. Its first start reads no seed and writes no
`native-seed.json`; the receipt is written incomplete before any store opens
and complete once they exist, as an import's is. A resume checks no seed.
Seedless data never takes a seed and seeded data never drops its own: a
seedless state started with `--import`, a seeded one started without it,
and `state:adopt-seed` on a seedless state are each refused, the data kept.

### Repairs and stops while opening

redb marks its file while it is open and clears the mark on a clean close; a
file left marked is repaired at the next open, which by default walks the
whole file. The store's durable commits (the write-behind sync, imports,
initialisation) save redb's allocator state (`set_quick_repair`), so that
recovery after a crash loads it instead. It doubles a durable commit (about
4 ms to 8 ms on an Apple Silicon Mac), which the once-a-second sync does not
notice; per-commit durability leaves it out, since every one of its writes is
a durable commit. A full repair reports its progress to the terminal and the
plain log.

Stop signals (Ctrl-C, SIGTERM, SIGHUP) and the launcher's pipe are listened
for from the first moment of a start. A stop during the seed check or a repair
abandons it with nothing opened; one while documents are counted ends that
read; an import into a fresh run's directory ends at its next batch, while an
import into saved data finishes, since a half-imported state is never picked
up. Whatever was opened is then closed, and the outcome says `beforeReady`.

### Seed import path

A fresh start seeds the disk store through `Store::begin_bulk_commit`, not
through ordinary commits. Each 500-document batch is still validated and
installed in memory exactly like a commit, so revisions, commit times, scope
indexes and the change log are identical to a batch-by-batch import, but every
batch's redb writes stay inside one write transaction and the journal is
bypassed. Nothing is durable until `finish` commits with immediate durability,
which is safe only because the import precedes serving and the suite's
native-state receipt is written after it: a crash mid-import restarts from the
seed, and dropping the session marks the store as requiring a restart. Export
decoding runs on a dedicated thread (`ExportReader::into_background`) with a
bounded look-ahead of four batches of at most 64 documents or 4 MiB, so
`LevelDB` framing and protobuf decoding overlap the redb inserts instead of
alternating with them. Storage imports copy objects with bounded concurrency
(16) and commit their metadata once at the end. Measured on the private consumer
full-data seed (211,202 documents, 33,353 objects) on an Apple Silicon Mac,
these changes took the Firestore seed from 14.7 s to 12.1 s and the Storage
import from 11.1 s to 3.9 s; the remaining Firestore time is redb's
copy-on-write leaf rebuilding on insert, which a larger cache or a deeper queue
did not move. Persistent resume of the same state opens in about 2 s and is
unaffected.

## Browser transport

WebChannel v8 supports long-poll and streaming Listen/Write on the same HTTP
port as REST and h2c gRPC. Length prefixes count UTF-16 code units of decoded
text, not UTF-8 bytes. Backchannels flush an immediate noop; replay uses array
IDs and acknowledgements. Forward request maps are ordered and deduplicated.
Multi-target listeners retain checkpoint and expired-resume behavior across
reconnections. Unknown-SID, concurrent writes, Unicode and global checkpoint
contracts have separate fixtures/regressions.

Java emulator captures and production Firestore captures are independent
oracles. Where they diverge, tests name the target rather than silently treating
emulator behavior as production behavior. Rules query fixtures cover potential
result sets, not just the rows present in the synthetic seed.

## Developer inspection contract (observed; implementation pending)

The [Phase A recording](support/phase-a-developer-tools.md) pins the official
Firestore 1.22.0 / UI 1.15.0 Requests WebSocket separately from SDK WebChannel.
`/requests` opens with a retained-history array and then evaluation objects.
Correlated request IDs, rule text, request/resource context, overall outcome and
line outcomes are required for useful UI details. Reconnected history can enrich
granular outcomes already sent live; matching only a successful socket handshake
or an empty JSON object is insufficient.

The jar sends `rulesReleaseKey` and boolean granular outcomes. Intermediate rule
errors can occur even in a successful HTTP operation. The JSON coverage endpoint
returns positioned expression trees and value/count distributions; the HTML
endpoint must actually render those data. UI mutation checks await persisted
server state because the UI is optimistic. None of these observations claims the
current Firenook preview implements the missing tracing/coverage surfaces.

Before implementation, the Phase A manifest declares bounded debug history,
subscriber queues and retention, slow-reader behavior, and paired overhead
checks. Debug clients must never block application operations. Any finite-history
deviation is explicit, and tracing must not alter authorization or durability.

### Allow-decision instrumentation (Phase B, internal building block)

The rules engine retains the immutable source once per compiled ruleset and the
UTF-8 byte offset and one-based line of each allow declaration. Opt-in single and
atomic evaluation APIs record executed allow/deny/error outcomes in order, on the
same evaluation path as the normal verdict. They do not re-evaluate conditions,
read documents for diagnostics, change short-circuiting, or reset atomic access
budgets. An error followed by a successful allow remains visible in the trace even
though the final verdict is allowed. Unvisited conditions are not synthesized.

Per-operation traces retain at most 1,000 fixed-size outcomes and explicitly count
omissions. Outcomes carry no request documents, credentials or copied error text;
the normal API allocates no trace buffer. This internal limit is separate from
the frozen 256-event / 16 MiB Requests history limits. Allow-declaration byte
offsets are not expression-coverage offsets. No frontend enables this API yet:
Requests delivery, coverage reporting and browser qualification remain pending.

The Phase A jar capture also shows an earlier failed granular outcome carried
into a later allowed event (`request-6`). Internal traces describe the conditions
actually evaluated for their own request, not duplicated entries fabricated to
imitate the jar's shared mutable history. The live fixture remains unchanged.

### Bounded Requests buffer (Phase B, not yet attached to serving paths)

The shared rules runtime now provides a separately constructed `RequestHistory`.
It serializes complete events once with a 16 MiB cap, retains at most 256 events
and 16 MiB including array framing, and expires events using monotonic ten-minute
ages. A transport must run its maintenance hook during idle periods. Subscriber
registration and the initial history snapshot are atomic with respect to admitted
events; later events keep their original order and identifiers.

Each of at most four subscription handles has a bounded queue and a 16 MiB byte
budget that remains charged until its send guard is dropped, not merely dequeued.
Overflow disconnects that reader without waiting or discarding history for other
readers. Disconnected handles retain their connection slots until dropped. A
transport must enforce the declared 30-second send deadline and close on lag,
report omissions without payloads, distinguish disabled/error from empty, and
drive idle expiry. These obligations are not qualified by buffer unit tests.

Producers use `try_lock`, never wait behind a diagnostic reader, and return an
explicit, counted omission on contention. Serialization happens only after that
admission, preventing many concurrent omitted events from allocating maximum-sized
JSON buffers. Oversized or invalid events never leave partial JSON in history.
The serving runtime does not yet call this buffer; it is not a claim that Requests
or coverage work in the current preview. Request omission policy and paired
overhead still require integrated checks before enabling it.

### Requests transport component (Phase B, producer integration pending)

`suite-front::requests_router` serves the committed oracle's initial JSON array
and subsequent event objects over a real WebSocket. Reconnection replays retained,
immutable events; it does not synthesize the jar's later enrichment of old events.
The production suite runtime is not yet attached to this component.

The component refuses upgrades with HTTP 503 if no producer is supplied, during
shutdown or on contended admission, and HTTP 429 at four active clients. These
explicit bounded-resource responses are Firenook safety behavior, not captured
claims about the jar. A new producer omission invalidates existing live feeds;
overflow/omission closes them with code 1013 rather than silently continuing.
Reconnect starts a new subscription boundary; it cannot recover omitted events.
Persistent cumulative omission counters are reported in payload-free stderr
warnings, not added as invented fields to the oracle's wire objects.

Every send retains its byte permit until completion and has a 30-second timeout
that shutdown interrupts. Incoming client messages/frames are capped at 4 KiB.
Disconnect, receive error, overflow, send failure and shutdown drop subscription
handles. One-second housekeeping attempts idle expiry and emits changed counters;
it stops when its owner signals shutdown or drops the watch sender. Expired entries
are removed on access or the next successful maintenance pass, not by a hard
real-time timer at precisely 600 seconds. Idle connections check omissions on the
same cadence. Socket tests cover captured frame delivery, replay, overload,
unavailability, ping/pong, oversized input and cleanup. Virtual-clock blocked-sink
tests cover send deadlines and shutdown; these are not kernel slow-reader or
browser qualification, nor a diagnostics-overhead measurement.

### Opt-in evaluation producer and typed context (Phase B)

`RulesRuntime::with_request_history` connects its actual single-operation and
atomic evaluator paths to the bounded transport history. Default runtimes remain
untraced. The producer evaluates once and returns the original verdict/accounting;
owner bypass and open-without-rules mode do not manufacture rules events. Atomic
operations share the existing access budget/cache and emit in operation order.
Each event carries a process-scoped unique ID and an opaque release key based on
the immutable installed source's SHA-256 (base64url), computed at install time.
Failed reloads preserve the old rules and key. This is not the jar's opaque ID
generation algorithm or a network RPC correlation identifier.

The additional `developer-tools-request-values-v1` live fixture pins numeric,
non-finite, nested/list, bytes, path, geographic, timestamp and decoded-auth value
shapes. Serialization borrows the evaluation context directly under the history's
capped, nonblocking admission; it does not construct a second JSON document tree.
The diagnostic timestamp serializer preserves the evaluator's precision. It does
not implement the jar's observed upload-time microsecond truncation. Partial or
oversized serialization and truncated allow traces omit the complete event and
increment the existing loss counter without altering the request's result.

The opt-in producer/socket combination is tested through actual REST handlers
for successful writes/reads, denied writes, missing-document evaluation errors
and replay. This is not yet attached to the shipping CLI/suite. Before attachment,
qualify the actual UI, remaining context gaps and overhead. Query summaries cover
the ordinary collection/group fields described below, not every planner feature.
Firenook's existing evaluator already
receives current resources; the producer reports these without extra reads,
whereas the jar's lazy context can show undefined for an unread resource. These
differences remain explicit, not claims of complete Requests parity. The raw
bearer token is never retained, but decoded auth claims and request fields are
intentional local diagnostic content and must not be published as consumer logs.

### Query domains, write metadata and transaction reads (Phase B)

The `developer-tools-request-metadata-v1` live capture records root/nested
collections and collection groups, bounded/unbounded query metadata, read masks,
write masks/transforms, and both read-only and read/write transaction reads.
The opt-in serializer renders the actual collection domain with its wildcard,
not the evaluator's synthetic candidate document. Group `request.path` is
undefined, while the outer domain uses `/**/collection/*`. Root parent/ancestor
is null; nested parents use a typed path. A query's outer `resource` is the
recorded symbolic document: empty `data`, plus an empty `__name__` constraint
when a collection group is queried below a document. How a filter shows there
is not recorded, so a filtered query's `resource` stays undefined. Empty
order/group maps remain empty objects, absent limit is null, and absent offset
is integer zero. The ordinary
query profile has false distinct/select-only-keys flags; this is not coverage
of projections, grouping or additional planner modes.

Write metadata borrows the decoded write at its existing preview/evaluation
boundary. It reports the ordered mask/transform path union and transform-only
paths, escaping literal dots within field segments. Full replacement without
transforms has a null mask; replacement with transforms lists those paths; an
explicit empty mask is an empty list object. Read projection masks remain null
in diagnostics, as captured—not a claim that the actual projection is ignored.

Atomic batch evaluation alone no longer labels reads as transactional. The
official context uses false for ordinary and read-only-transaction reads and
true for read/write-transaction reads; writes use true. gRPC captures the mode
under the same lock as the validated snapshot, before any concurrent rollback,
and forwards it for get/list/batch/query/aggregation diagnostics. There is no
extra transaction lookup or policy evaluation. Regression tests compare real
gRPC get/batch calls to the fixture and verify masks still project returned data.
Authorization, snapshot consistency, read tracking and access accounting remain
unchanged. Missing query-domain metadata omits the complete debug event through
the existing loss counter rather than inventing a path.

Source inspection also found unqualified REST read-mask and explicit read-
transaction handling. Those frontend service-contract gaps require separate
Phase C endpoint reproduction/correction; this diagnostic change must not imply
they work, nor silently alter those backend semantics.

### Coverage source layout (Phase B foundation)

`developer-tools-coverage-v1` captures nineteen tiny official-jar policies before
and after reads, plus valid and invalid reload behavior. The source-only engine
layout is compared exactly with every captured pre-evaluation report. Positions
use zero-based Unicode scalar offsets with inclusive ends and one-based lines
and columns, not UTF-8 byte offsets or WebChannel's UTF-16 lengths. CJK, emoji,
CRLF, grouping, indexing, empty containers and interpolated paths are included.

Dynamic expressions retain their hierarchy; primitive literal children are
omitted, and a constant-only policy has no report nodes. Calls and containers
exclude their closing delimiter. Grouping includes the opening parenthesis but
not its closing delimiter in the grouped expression's own range. A function
with `let` bindings has a synthetic body node, unlike a simple return function.
AST spans are inline metadata, converted only on request; the evaluator and its
node/access limits are unchanged. Layout generation never evaluates policies or
loads documents, and existing generic expression corpus ranges are checked.

This is not yet a live coverage endpoint or value/count implementation. The
oracle's lazy preliminary resource evaluation can visit expressions more often
than HTTP requests; skipped expressions may appear with empty values. Future
counter integration must observe real evaluation, never re-evaluate policy or
perform extra reads to manufacture the jar's planner visit counts. Other syntax
shapes remain unqualified until captured. HTML/UI and overhead checks remain open.

### Live bounded coverage observations (Phase B component)

The fixture now includes 27 policies, adding duration, sets, map differences,
bytes, timestamps and request context. A borrowed observer records the original
evaluation's dynamic values and function-body outcomes. It performs no extra
document reads, cloned resource-tree retention or policy re-evaluation. The full
1,024-case expression corpus compares observed and ordinary verdicts and access
accounting. Errors preserve their original expression position when propagated;
a failed field access takes the position of the expression its member chain
starts from (`resource` in `resource.data.missing`), as the official emulator
gives it.

The opt-in runtime exposes serialized coverage to its caller; this component is
not yet wired to shipping HTTP/HTML reports. Successful reloads (even identical
source) reset counters, invalid reloads preserve them, and histories are
isolated per database (each database evaluates its own ruleset, so the
project report route covers `(default)` unless `?database=` names another).
Namespace expressions are omitted from source layout. The new capture
also records the jar rejecting a function parameter named `duration`; Firenook's
compiler currently accepts it. That is a tracked Phase C correction, not a
claim of complete compiler compatibility.

Coverage uses actual evaluator visits. Unlike the jar's preliminary/lazy planner,
unvisited nodes have no values, and available resource values are not replaced
with manufactured undefined visits. Runtime error cause text remains Firenook's
actual message. Symbolic proof values are omitted visibly, not fabricated as
concrete rows. Set membership is preserved, but serialized set order is not a
compatibility guarantee. Fixture comparisons retain all members and duplicates
while ignoring only the observed map-difference set's hash iteration order.

`benchmarks/phase-b-coverage.json` pins coverage-specific limits before overhead
qualification: 16 MiB charged retained state, four database histories, ten-minute
idle expiry, 128 distinct complete values per expression, 64 KiB per value and
32 MiB per complete JSON report. Tree/index/source metadata is conservatively
charged before admission. Contended operations do not wait for diagnostics;
omissions and evictions appear explicitly in `firenookCoverage`. Complete values
are serialized directly through capped writers; bytes use streaming base64.
These bounds supplement the unchanged Requests/overhead contract, not replace
it. HTTP integration must additionally bound in-flight responses and slow clients.
No measured overhead or full Phase B pass is claimed yet.

The additional live map-difference fixture exposed an enforcement defect:
`receiver.diff(argument).addedKeys()` means receiver-only keys, and removed keys
are argument-only. Changed keys must occur only once in `affectedKeys()`.
The engine now follows those captured directions and unique-set cardinality;
the correction is shared by ordinary and observed evaluation.

### Native coverage reports (Phase B interface)

Standalone `firestore --diagnostics` enables bounded recording explicitly;
ordinary standalone startup remains disabled. GET `:ruleCoverage` emits complete
JSON and GET `:ruleCoverage.html` serves an independent same-origin renderer.
It displays the captured source/range/value contract without vendoring the jar's
renderer. Values and source enter the DOM only through text content. No-store,
nosniff and a self-only script/connect CSP protect this local diagnostic surface.
The report warns that decoded auth claims and document data are sensitive.

One permit per shared REST router covers queued/running serialization and the
entire response's byte ownership, including cloned or sliced frames retained by
slow readers. Excess requests receive 429 rather than queueing more full reports.
Serialization executes on a blocking worker with its permit, never inline on
the async transport worker. Disabled, missing-source, contended and capacity-
limited diagnostics return explicit errors. The HTML page fetches JSON with a
30-second abort budget and requires manual refresh, not background polling.
Missing retained values are labeled unvisited or omitted, never successful.

Real Chromium tests exercise source, actual counts, manual refresh/reload,
invalid-reload preservation and script-like/CJK/emoji text with no page/console
errors. This qualifies this interface only; suite-default attachment, full UI
controls and paired diagnostic overhead remain required before Phase B completion.

### Serving-path attachment and opt-out

The native suite now passes the same `RulesRuntime` history to its Firestore
Requests listener. It no longer accepts an empty placeholder WebSocket. Suite
recording defaults on and has an explicit `--no-diagnostics` option, forwarded by
the npm launcher. Disabled Requests upgrades return 503 rather than an empty
healthy history. The suite prints a local-data privacy warning when enabled.
Standalone Firestore enables recording with either `--diagnostics` or the
jar-compatible `--websocket_port`/`--websocket-port` option; the latter binds the
real Requests transport. Transport shutdown shares the owning server's shutdown
signal, closing idle diagnostic clients. No unbounded per-connection history is
introduced. These defaults still require the predeclared paired-overhead checks
before Phase B qualification; enabling diagnostics is not an efficiency claim.

### Bounded Logging delivery and child output

The captured log object shape is unchanged. The predeclared Logging contract
adds a 1,024-record history, 8 KiB complete serialized-record cap and four-client
admission. Immutable serialized entries are shared by the history and live ring;
each connection retains at most one bounded history snapshot plus one in-flight
record. Oversized labels, JSON-escaped records and child lines produce a fixed,
payload-free omission warning instead of retaining or logging the discarded data.
Functions output is drained incrementally with at most 8 KiB line accumulation;
invalid UTF-8 is also reported without retaining it. Upload/document data and
Functions execution are not truncated—only this diagnostic output is bounded.

Subscription and replay snapshot share the recording lock, avoiding a lost or
duplicated replay/live boundary. Socket input is consumed even with no new logs,
so a closed idle browser releases its slot. Owner shutdown cancels both idle
and blocked sends. Each network send has a 30-second deadline; lagged subscribers
receive an explicit reconnect close, and timed-out sends produce a payload-free
local warning. Replay is retained-history delivery, not a persistent audit log
or exactly-once delivery across reconnects. Excess clients receive HTTP 429.
Virtual-time tests exercise deadline/owner loss; real TCP non-readers saturate
kernel buffers and verify slot reclamation without waiting in producers.

## Auth, Storage and exports

### Official UI discovery and Firestore REST browsing

The UI configuration advertises the same real Requests listener under
`firestore.webSocketHost` and `firestore.webSocketPort`, as captured from the
official UI host. A separate service-directory entry alone is insufficient.

The REST document-list and collection-ID adapters call the shared native service,
including its transaction registry, rather than constructing a second query or
snapshot engine. Captured cases cover ordering, document masks, missing-parent
placeholders, empty results and opaque cursor replay. Full terminal pages retain
a cursor; requesting the next page returns an empty result. Anonymous REST
document lists remain subject to rules, and collection-ID metadata discovery
requires owner authorization. The adapter explicitly distinguishes a missing
REST credential from the native gRPC owner's no-header convention. No client can
inject that internal authorization marker. Broader REST read-mask/transaction
coverage and large-inventory listing efficiency remain separate work.

The official jar hung on malformed string `pageSize` in repeated ten-second
captures. Firenook returns structured INVALID_ARGUMENT instead of reproducing
that hang. Tokens are server-specific opaque cursors, not byte-identical Java
tokens. Generated read/create/update timestamps are not fixture identities.

Auth exposes default-project tenant discovery as an empty list. A 404 here
cancels the pinned UI's Auth saga, including subsequent create actions. This
discovery response is not tenant creation or tenant-isolation support.

Storage `/b` enumerates configured rule buckets and buckets represented by native
objects, falling back to the demo project's default bucket when empty. Its local
bucket descriptors follow the captured UI shape; timestamps describe the runtime
opening, not durable cloud bucket creation. Empty unconfigured buckets are not
retained after their final object is removed. Cloud bucket lifecycle operations
and durable bucket metadata are not claimed by this UI inventory adapter.

Auth browser helpers implement the fixture-tested local Google popup/redirect
account selection and token return flow. Disabled users and account isolation
are tested. The pages need no secure context: an emulator reached over plain
HTTP by a LAN address or a container name completes the popup, the new account
and the redirect, as the official one does (`auth-popup-insecure-origin`).
The picker is drawn like the console but cannot use its components: it is served
from the Auth port and the engine builds without a console build, so it restates
the console's light tokens, inlines its two faces and asks for nothing else
(`console/e2e/auth-picker.spec.ts` fails when the colours part). It is always
light, as the official page is: it stands in for a provider's sign-in and opens
over the developer's app. Beyond the
official page it opens the form on a random user, to read before signing in as
them, and filters a long list; those run through the real SDK in
`conformance/test/auth-popup.test.mjs`.
This is not real provider OAuth or a general tenant-support claim.

Storage retains uploaded bytes and standard metadata. Gzip downloads follow
the observed Accept-Encoding/range behavior; uploads are not transcoded.
Metadata, copy, export/import, pagination past 1,000 entries and missing-object
browser behavior have independent synthetic official-emulator captures.
Two-bucket rules tests use small independent policies, not consumer policies.

The multi-shard metadata fixture is explicitly a **constructed synthetic input
accepted by the official importer**, not an observed multi-shard export. It
reframes four existing official synthetic entity records and verifies all four
documents through the official emulator.

## Native Storage rules

`storage-front` compiles every configured ruleset with `firenook-rules-engine`
(`service firebase.storage`) at startup and evaluates requests in process; no
rules runtime child exists. The request model is the one recorded from the
official emulator in `conformance/fixtures/storage-rules-v1`, with production
`projects.test` precedence for expression semantics:

- `request.auth.uid` is the `user_id` claim only; the token map is the raw,
  unverified payload; anything undecodable is anonymous.
- `resource` / `request.resource` are fourteen-key maps (`cacheControl` and
  `contentLanguage` are never exposed); every upload is `create` with the
  stored object as `resource`; a metadata PATCH sees the merged object with
  the next metageneration; `get`/`list`/`delete` carry a null
  `request.resource`.
- Rules run before existence checks (403 on deny or error, then 404), once at
  finalize for resumable uploads under the `start` request's authorization,
  and never for the JSON API, owner credentials, valid download-token reads,
  copy or the admin-only token routes.
- `firestore.get` / `firestore.exists` read the suite's core store through an
  injected accessor at request time (latest committed state), returning
  `{data, id, __name__}` with the project-qualified name and no access budget.
- `PUT /internal/setRules` swaps every ruleset; a compile failure leaves no
  ruleset installed and every Firebase-API request answers 403 "Storage
  Emulator has no loaded ruleset." until a valid reload, as the official
  emulator does. A ruleset that does not compile at startup is a startup
  failure. A `firebase.json` `storage.rules` file governs every bucket;
  targets give one ruleset per bucket, and an untargeted bucket has none.
- Where the official runtime diverges from production (`request.method`
  missing, prefix-template `list` matching, a crash on empty path segments),
  production semantics are implemented and the divergence is asserted by the
  replay tests rather than reproduced.

## Functions runtime

`functions-runtime` owns everything firebase-tools' `FunctionsEmulator` did,
with the pinned `firebase-functions` SDK as the only Node dependency of a
codebase. The contract is the recorded corpus in
`conformance/fixtures/functions-runtime-v1` (43 programs over the official
emulator), replayed by `npm run replay:functions:runtime`:

- **Discovery** runs the SDK's own control binary
  (`node_modules/firebase-functions/lib/bin/firebase-functions.js` with
  `FUNCTIONS_CONTROL_API=true`) or reads a static `functions.yaml`; the
  manifest is converted with the official parameter interpolation, region
  grouping (`REGION_TBD` bucket first, then regions in first-appearance
  order), `secretEnvironmentVariables` and the shared-label rule for
  multi-region endpoints. dotenv files follow the official chain
  (`.env`, `.env.<projectId>`, `.env.<alias>` for the `.firebaserc` alias the
  project was selected by, `.env.local`, every `.secret.local` key). Params
  resolve before the options that reference them, as the official CLI
  answers its prompts without a terminal: an env file value, else the
  default, else the codebase does not load; nothing is written to
  `.env.local`. A trigger on a service the suite does not run is listed and
  warned about once; it is still called directly.
  The discovery client keeps no connection open: the SDK's
  `/__/quitquitquit` calls `server.close()`, which waits for every
  connection, so a kept one held the process (and the codebase's load) for
  Node's 5 s keep-alive timeout before 0.2.0-next.7. The official ten-second
  kill of a process that does not end stays.
- **Workers**: one Node process per backend (`support/functions-worker.mjs`,
  loopback TCP, Express stack identical to the official runtime) serves every
  function of its codebase; the target, signature and service reach it as
  control headers and become `FUNCTION_TARGET` / `FUNCTION_SIGNATURE_TYPE` /
  `K_SERVICE` per invocation (left unset in `--inspect-functions` debug mode,
  as the official single-process runtime does).
- **Node**: every worker runs on the one `--node` (the npm CLI passes the
  Node running it; the CLI starts on 22, 24 and 26, refuses older ones and
  warns on untested newer ones). The worker uses only Node's standard
  modules. A user codebase that asks for another Node (firebase.json
  `runtime`, else package.json `engines.node`, read as an npm range) gets
  one warning on the load that finds it, as the official emulator warns
  when the majors differ; the version comes from one `node --version`
  started beside the first loads.
- **Routing** reproduces the official Express surface: `/backends`,
  `/functions/projects/{p}/triggers/{key}`, `trigger_multicast`, the
  `/{project}/{region}/{name}` HTTPS routes, the Eventarc router, the 404
  "does not exist, valid functions are" listing in registration order, 204
  for disabled records, and 500 `{"code":"ECONNRESET"}` where the official
  worker dies (timeouts, background handler failures, functions a reload
  removed). Records of removed functions stay in the inventory as stale
  entries, as the official trigger map keeps them.
- **Delivery** registers Firestore triggers with `functions-bridge` (exact
  and path-pattern v2 filters, `withAuthContext` variants, `us-central1`
  location), fans Auth and Storage multicasts out to matching records,
  serves Pub/Sub and schedules through `pubsub-front` (generation-keyed
  topics, implicit `emulator-sub-*` subscriptions, cron and daily schedules
  in their declared zone with the IANA database bundled), and answers
  blocking Auth functions from `auth-front` with the official JWT payload
  and `BLOCKING_FUNCTION_ERROR_RESPONSE` wording.
- **Lifecycle**: a debounced source watcher reloads the codebase in place
  (existing keys keep their positions, new functions append), hub background
  controls bump the generation, and the readiness receipt
  (`FIRENOOK_FUNCTIONS_HOST_READY`) carries the inventory fingerprint the
  suite verifies before announcing readiness.

Deliberate divergences are asserted by the replay: the worker survives
handler failures and timeouts (the official one is killed and lazily
restarted, which also changes when "Loaded environment variables" is
logged), `req.ip` is `127.0.0.1` over TCP where the Unix-socket official
worker sees none, and Secret Manager is never contacted.

## Extensions

`extensions` turns `firebase.json` instances into extra Functions backends
with the official `planner.want` / `toEmulatableBackend` semantics:
parameter files (`extensions/<id>.env`, `.env.<alias>`, `.env.<projectId>`,
`.env.local`, `.secret.local`) in the official dotenv dialect, `${X}` and
`${param:X}` textual substitution in parameter order, project auto-parameters,
system parameters, defaults left literal, `extension.yaml` read like the
`yaml` package, registry `propertiesYaml` parsing, trigger conversion with the
`ext-<instance>-` prefix (HTTPS resources still log the official "missing a
trigger" warning; `taskQueueTrigger`-only resources become triggerless
definitions), the `/backends` view with parameters substituted and console
links rewritten, and whole-instance exclusion when a trigger needs an
emulator the suite lacks.

Sources resolve in this order: a local path, `<project>/extensions/.sources/
<publisher>/<name>@<version>` (vendored), the firebase-tools cache
(`~/.cache/firebase/extensions`, `FIREBASE_EXTENSIONS_CACHE_PATH`), then a
download from the registry's `sourceDownloadUri` followed by `npm install`
and `npm run gcp-build`. The registry objects (`extension`,
`extensionVersion`) are stored next to the source in
`firenook-registry.json`, so a source that was fetched or vendored once
starts with no network and no token; `--offline` (or `FIRENOOK_OFFLINE=1`)
makes any registry access a startup error. Registry calls use the Firebase
CLI's own OAuth client with `FIREBASE_TOKEN` or the CLI's stored login;
that credential never reaches a worker's environment. `firenook ext:vendor`
copies resolved sources into the project and records how unpinned refs
resolved, which is the recommended path for CI.

## Pub/Sub and Cloud Tasks for the console

The console reads both emulators from the engines' own models; nothing it
shows is rebuilt in the browser, and nothing it controls is reachable from a
client protocol.

**pubsub-front.** Every change of a tracked message goes through one
transition that keeps the subscription's counts and its indexes in step:
available messages in delivery order, leases and pushes by due time, ack ids
and leased ordering keys. A pull walks the available index and stops at its
maximum, an ack is one lookup, and the 50 ms timer visits only due leases and
pushes. The broker has two watches: `changed` is deliverability, which wakes
waiting pulls, and `console` is the revision every console view reads; a
console-only change on `changed` would make every waiting pull spin. Each
topic keeps a history ring of what it received, each entry with the outcome
every subscription gave it when it let go (acknowledged, dead-lettered,
drained by the functions consumer) and the functions it was handed to, so a
message's marks stay answerable after the backlog moved on. The read models
(`broker::inspect`) page the ring and a backlog in the order the next pull
takes it by cursor; a search that reads data examines at most
20,000 messages or 64 MiB per request, and the last 8 searches are cached.
`console_delta` reports counters, moved backlog rows and the messages whose
fanout changed since a cursor, with a ring of 1,000 changed keys per scope; a
cursor past it gets a reset. The scheduler is keyed by function id and is the
one a scheduled function's Schedule tab (in Functions) drives through
`ScheduleControl`: run now, pause, the next five ticks, the first run and the
nineteen latest. Cron, daily, weekly and window cadences
evaluate in the declared zone with jiff and its bundled IANA database
(tzdata 2026e, `tzdb-bundle-always`, so a host without `/usr/share/zoneinfo`
fires at the same instants); a civil time a daylight-saving change skips fires
right after the gap and a repeated one fires once, at its first occurrence.
Intervals ignore the zone, and a zone the database does not know leaves the
schedule "not automatic" with that reason.

**tasks-front.** Each task has a runtime-wide id, its enqueue time and origin
(the wire or the console). A slot keeps an attempt log: the first attempt, the
nine latest and the count between, each with the first KiB of the response
(read for at most 500 ms, after the outcome is written). Beside each queue
the runtime keeps its configuration's sources, the console's controls, its
registrations and the last replacement, and a history of finished tasks that
survives re-registration (a replaced queue's waiting tasks go to it as
`replaced`). The controls — pause, hold scheduled tasks, run now, stop
retrying, delete by id, purge, enqueue again — never touch the Tasks port; a
paused queue or one holding only future tasks is idle, so the ticker sleeps
instead of polling every 5 ms. The retry plan the console shows runs through
the dispatcher's own `updateMetadata` and `shouldStopRetrying`, so it cannot
disagree with what happens.

**Memory.** Everything the console makes the engines keep is bounded:

| What | Bound |
| --- | --- |
| A topic's history ring | the newest 5,000 messages and 16 MiB, or with topic retention its window up to 100,000 and 256 MiB; 512 MiB across topics, taken first from topics without retention (never below 100 each) |
| Retained acknowledged messages | the subscription's retention, at most 100,000 per subscription, pruned each second |
| Other acknowledged messages | none once nothing can bring them back (below) |
| Push streaks (console ring) | 20,000 streaks, 16 MiB |
| Recent fanouts per topic, changed keys per scope | 1,000 each |
| Schedule runs | the first and the nineteen latest per schedule |
| Refused requests (Pub/Sub, Tasks) | 200 each, coalesced with a count |
| Tasks history | 1,000 tasks and 4 MiB per queue, 32 MiB in all (the largest queue's oldest go first) |
| Task attempt log | the first and the nine latest, 1 KiB of response each |
| Tasks statistics windows | five minutes, trimmed each second |

The unacknowledged backlog is not bounded (it is the data, as on the official
emulator), and reserved task names stay until a clear, as the official
emulator keeps them.

**Deliberate divergences**, each following production or the official
architecture where the recorded corpus is silent: an acknowledged message is
dropped once nothing can bring it back — the subscription retains acknowledged
messages, a snapshot lists or predates it, or another subscription of the
topic still holds it — so turning `retainAckedMessages` on later does not
revive earlier acknowledgements for a seek, where the official emulator kept
every message for the life of the process; topic retention seeds a new
subscription from the bounded history ring, so a topic whose retention was set
later seeds only what the ring kept while it was off; and a message forwarded
to a dead-letter topic reaches the functions listening there (and drains their
`emulator-sub-*` subscription), as any publish does, until a capture of the
official emulator confirms or corrects it.

## The terminal

The npm package draws the terminal for `emulators:start` when both its
output and its input are a terminal (and not CI, `TERM=dumb`, `--plain` or
`FIRENOOK_PLAIN`). The engine never sees the terminal: it runs with stdout
and stderr piped as always, and with `--terminal-events` it prints, in place
of the human lines they stand for, one `FIRENOOK_EVENT <json>` line per fact:

- `opening` (resume with when the data was saved, import with its seed, or
  fresh), then `step` per start-up row (`data`, `firestore`, `auth`,
  `storage`, `functions`, `pubsub`): running with its verb and progress,
  done with its figures, or failed; a repair after an unclean stop is the
  Firestore row `repairing`, its progress a `percent` out of a thousand;
- `seed` before a refusal for a changed seed: the first few files changed,
  added and removed with their counts, or, for data an earlier engine saved,
  that they cannot be named and which Finder files the seed holds;
- `ready` with the console's address, the ports and the warnings said before
  readiness, once, instead of along the log;
- `codebase` and `call`: the Functions runtime's own records, as the
  console's Functions and Invocations pages show them, taken from a second
  reader of its monitor beside the console's;
- `log` for every other line, a function's output with its execution, so the
  terminal prints it under the call that wrote it;
- `failed` (`port`, `state` or `other`), then `stopping` and `stopped`
  (whose outcome says `beforeReady` for a stop while starting).

A line with no event (one the switch does not cover yet) still prints, and
the terminal shows it as it is. One thread writes the event lines, so the
Functions monitor, which hands them over under its lock, never waits on the
terminal reading.

Without the switch nothing changes: pipes, CI, `emulators:exec` and every
harness get the same lines, `All emulators ready` alone on its line. In the
terminal the phrase is the ready title, whole, so a tool that watches a
terminal for it (mprocs, an editor's task runner) still finds it.

Start-up counts are cheap by design. Firestore's is the documents table's
own length (redb keeps it in the table's header), Auth's and Storage's are
in memory, and an import counts what it brought in.

## Distribution and trust boundaries

### Failed export still drains the owned suite

Export-on-exit errors remain nonzero failures, but are collected rather than
returned before teardown. The scheduler and admitted deliveries stop before the
Functions host and listeners. A Functions-stop or
locator-removal error likewise does not skip remaining teardown. The final error
retains all observed failures, the working-directory recovery path and an explicit
warning when Firestore was volatile. Failed export does not imply a portable
backup exists; retained native disk state can be reopened independently. This
follows the official CLI's continued shutdown after an export failure while
deliberately retaining Firenook's nonzero failure status.

### Rules package identifiers in variable declarations

The compiler-only `rule-bindings-v1` official-jar capture distinguishes package
names from function and property names in forty rules-install observations.
`duration`, `hashing`, `latlng`, `math` and `timestamp` are rejected as parameters,
let bindings and match wildcards. They remain legal as function names and map
fields. `request` and `resource` are not package names and remain accepted in
the captured shadowing positions. Validation is applied at binding sites, not
to every identifier token, with source-positioned diagnostics. This resolves
the earlier duration-parameter gap without changing evaluation semantics or
claiming exhaustive language parity.

### Rules compile errors

A ruleset that does not compile is answered as the official emulator answers
a rules reload: `Error compiling rules:` and a line `L<line>:<column>
<message>` per problem, from 120 reloads recorded in
`developer-tools-compile-errors-v1`. The official parser is generated by
ANTLR from a grammar that is not public. Firenook's hand-written parser
does not reproduce the grammar, but it reproduces what the recordings show
of how that parser reports and recovers, and the recordings agree with
ANTLR's own error strategy:

- It reports ANTLR's `mismatched input 'X' expecting {…}`, `missing 'X' at
  'Y'`, `Unexpected 'X'.` for an unwanted token, and the grammar's own
  messages (`Missing conditional expression after 'if'.`, `Missing 'match'
  keyword before path.`, `Forward slash '/' found where identifier or binding
  expected.`). The answer lists them by position, and at one position by
  their text.
- It skips one unwanted token, or supplies one missing token, where that
  lets it go on. Otherwise the rule it is in recovers: it skips to a token
  that may follow one of the rules being parsed, and skips one more when it
  recovers twice at the same token in the same state, so every recovery
  ends. Until a token is matched it reports nothing more but the grammar's
  messages. An unwanted token after a declaration or a let is reported and
  skipped to the next one without that.
- At a service, a function, a match and a path's segment the official
  parser chooses its form by looking ahead: through a match's path to the
  first token in its block, through a function's parameters to the first
  token of its body. A token no form fits is reported there, and the rule
  recovers from where it starts. So a match whose block cannot start is
  skipped from `match`, and its path is then read as a match missing its
  keyword (braces/match-open-missing, keywords/alow).
- Where a token it matches is missing, it expects what fitted at the first
  place since then where a rule could end: after a path, `{'{', '/',
  PATH_SEGMENT}`.

The lexer reads as the official one where the recordings depend on it: a
match path segment by segment, `//` as a comment even in a path, the word
after `service` as its name. Firenook recovers from an error in an
expression at the statement that holds it; how the official parser looks
ahead inside an expression (a path in a call's arguments, a map) is not
reproduced, so a second error after one in an expression may be answered
otherwise.

Characters no token starts with are reported only without a syntax error,
and what Firenook refuses in a source that parses (package names as
bindings, duplicates, a version it does not serve) only without either.
With what it refuses, and with a reload that compiles, Firenook answers the
official compiler's warnings that the recordings show (`issues` in a
reload's answer): a service other than `cloud.firestore` or
`firebase.storage`, whose rules then govern nothing, as the official
emulator refuses every request under them; a method it does not know, which
grants nothing; `request` or `resource` where no allow naming a method
defines them; a parameter or let nothing reads. The official compiler also
infers types and warns of names it does not define and of functions nothing
calls; Firenook does not. Following the recordings, an allow's `;` is
optional before another declaration, a string closes on its line, the
official keywords are not variables, and a match block must hold a
declaration. Production's Rules API words the five refusals recorded from
both alike. The official emulator compiles `rules_version = '1'` with a
warning and serves version 1 of the language; Firenook serves version 2
only, so that answer is listed in `conformance/unreplayed.json` under #247.

### Queries that name no collection

The Admin SDK's `recursiveDelete` finds what to delete with an all-descendants
selector and no collection id, recorded from the official emulator in
`kindless-query-v1`. Only `__name__` may filter or order such a query, so each key
can be judged without its document. Results sort by path segment with numeric ids
first, and no stored order spans collections that way: the documents table is in
byte order, where `rd-sibling/a` sorts before `rd/A`. So the keys are selected from
the collection index, which holds no document bodies, into a heap the size of the
limit, and only the selected documents are read. Each collection arrives in name
order, so it stops being read once it can add nothing, and one outside the
query's prefix costs a seek. A page therefore costs about its limit plus one seek
per collection, not a scan of the store. As on the official emulator, a listener
on such a query gets its first snapshot and no change after it.

### Storage clients and list rules

`storage-native-clients-v1` records what the official emulator answers to the
requests the real clients send. The iOS SDK starts an upload with a POST on the
object path, so a POST or PUT there is an upload unless it asks for a download
token, which stays admin-only. A preflight is answered with the headers it asks
for and responses expose the upload headers, because the web SDK's resumable upload
needs both and only a browser enforces them, so `storage-browser.test.mjs` runs the
real SDK in a real browser. `conformance/flutter-check` runs the native SDKs.

A list over HTTP is matched as the folder and one more segment, which stays unknown
in rule expressions: `match /open/{name}` proves a list of `open/` and `match /open`
does not. The production `projects.test` API matches the literal path it is given,
and `storage-rules-v1`'s production corpus keeps replaying that way, so the matching
is asked for by the Storage front end (`storage_lists_folder`) and not implied by a
list. This replaces the production-first choice `storage-rules-v1` records as
`list-prefix-template-matching`: it refused listing `open/` under `match
/open/{name}`, a rule written for exactly that, and allowed listing `open/sub/`.

### Read times and resume tokens

A client takes a read time to mean "the data was like this then". A document the
snapshot lacked counts as absent at that time, and a later commit stamped no later
is dropped as out of date: the write stays pending and never reaches the listener.
So a read time cannot be the clock read after a snapshot. `Store::snapshot` takes it
under the lock commits take, no earlier than the last commit, and a later commit is
stamped after it, even within one microsecond. It is at the microsecond, as read
times on the wire are, so it can be read at again. Every listener frame and read
response carries the snapshot's time, deletions included. The JS SDK's stuck
`hasPendingWrites` came from this, in 54 of 60 rounds, and is
`listener-write-race.test.mjs` now.

A device keeps a resume token per query in its cache and sends it to whatever
emulator it meets next: the same one restarted, or another. Production refuses a
token it did not issue, and only ever sees its own. The official emulator starts the
target over for any token, recorded in `listen-resume-v1`, and the native engine now
does that for any token this opened store did not issue, or any read time it cannot
use. A token names the store's instance as well as a revision, because a run counts
revisions from where its data starts: without it, a token from an earlier run at the
same revision looks current, and the client keeps the old documents as if the server
had confirmed them, with no error. A token from this very run still replays only
what changed. The empty token the Android SDK sends for a new target is one more
token that names nothing.

### Paths in rules

A rules path has real segments, recorded from the official runtime in
`rules-document-paths-v1`. `Value::Path` stays a string for everything that compares
or joins it, with `SEGMENT_SLASH` standing for a slash inside one segment, which
`/a%2Fb` and `/a/$('b/c')` make. `string()` and indexing turn it back into a slash.
A document's name reaches rules without its project, the form the store keeps being
for the wire. Under Storage, `firestore.get(...).__name__` keeps the project, as
`storage-rules-v1` records.

### Errors bound to a name in rules

The argument of a user function and the value of a `let` are evaluated where they
are written, and one that fails is bound with its error, which is raised where the
function reads the name, as the official runtime does in `rules-binding-errors-v1`.
So `allowed(get(path).data.owner)` is not denied by a missing document when
`allowed` has a branch that decides it without reading the owner. The scope a
name lives in therefore maps it to a value or an error (`Environment` in
`evaluator.rs`); nothing else holds an error back, a list element, a map value and
a built-in's argument included.

This is not lazy evaluation, and the capture says so: an unused argument's document
reads count towards a request's ten, and its expressions towards the 1000, each
`let` costing one more than its value. Running out of expressions fails the request
whoever would have read the value, because every later step is charged too.
Storage rules run on the same evaluator and bind errors the same way; the capture is
of Firestore rules, and no Storage capture has such a case.

`get()` and `getAfter()` of a missing document are null, like `resource` of one, so
`get(path) == null` holds and reading a field of it is the error. Under Storage,
`firestore.get` of a missing document is left an error at the call:
`storage-rules-v1` records that reading `.data` of one fails, which either reading
gives, and nothing records what the call alone answers there.

### A list of keys given to `get` on a rules map

`get(key, default)` on a map takes a string, one key, or a list of strings, a path
with a key for each map on the way in, as the official runtime does in
`rules-map-get-v1`: `request.auth.get(['token', 'role'], null)` reads a claim and
is `null` without it. A path answers the default where a key is absent or is asked
of a value that is not a map, the empty path is the map itself, and a string key is
never split at its dots. A key of any other type, or a path holding one, is an error
wherever the path would have ended. `request.auth` is such a map, of `uid` and
`token`, and signed out it is `null`, which has no `get`.

A query's rules read no document, so there a path is followed one key at a time
through the fields the query's filters constrain, as a string key is: a path to a
filtered field, or to a map holding one, reads it, and any other is the default.
Storage rules run on the same evaluator and take a path the same way; the capture
is of Firestore rules.

### How deep one rules expression may nest

Production's Rules compiler refuses an expression once a node of it sits 100
levels down, the expression's root being level 1: `Expression is too complex to
evaluate safely.` once per such node, at its start, and nothing for the nodes
under one it names (`rules-v2/expression-size`). A binary operator is a level, a
grouping bracket is a level of its own, named at its `(`, and a chain of fields
down to a variable (`request.auth.token.n`) is one node. So 99 terms
`request.auth.token.n >= k` joined by `&&` are refused and 98 compile, 100 `true`
terms are refused, and a chain bracketed to the right is refused at 50 terms.
The parser keeps no grouping node, so `expression_depth.rs` reads a node's
brackets from its span, which starts at the outermost `(`.

Nothing records the other node kinds. Firenook counts a unary operator, an
index, a slice, a call or method call, a list, a map, a path, `is` and the
conditional as a level each over their operands; a field chain over anything
but a variable has its base one level down; and function `return` and `let`
values are checked as allow conditions are. The check runs at compile and walks
no deeper than the limit, so evaluation is unchanged. The deepest expressions it
lets through evaluate on a 2 MiB stack in a debug build, with little to spare (98
`>=` terms need about 1.9 MiB), which the module's own test guards.

One expression is bounded; a call is not a level of it. With 21 functions, each
calling the next from the deepest point of an expression at the limit, one
evaluation nests about 2,100 levels, which overflowed Tokio's 2 MiB worker stack
and aborted the engine (#228): from 2 such functions in a debug build, from 6 in
a release build. The runtimes rules are evaluated in (the suite's and the
standalone Firestore's) give their threads `EVALUATION_STACK_BYTES`: 32 MiB in a
release build, where the hungriest shape at the limits needs 8 to 10, and 128 MiB
in a debug build, where it needs up to 48. Stacks are reserved, not committed.

The parser comes before the depth check, and it recurses once per nested
operand and per match block, so a source of thousands of brackets, `!`, lists
or match blocks overflowed it before anything could refuse it (#231); a
ruleset may hold about 128,000 brackets, more than any stack holds. The parser
goes 240 expression levels deep: past that it stops with `Expression is too
complex to evaluate safely.` where the 100th level starts, the node the depth
check names for brackets, unary operators, lists, maps and calls. Below it the
depth check answers, so every recorded refusal keeps its answer (the deepest,
100 terms bracketed to the right, is parsed 200 levels deep), and at 240 the
hungriest shapes still parse on a 2 MiB thread in a debug build. Match blocks
nest 128 deep, in Firenook's words past that: nothing records production's
limit, and rules nest a handful. A chain of `&&` is parsed in a loop, not
recursively, so it has no such bound. Only freeing a very long one recurses
deep, and only a debug build runs out: on 2 MiB it frees 5,000 terms but not
32,000, about the longest a ruleset holds, which a release build frees.

Below the limit production fails some long chains with 500 INTERNAL, from an edge
that moves with what a term is (52 `>=` terms, between 61 and 70 `true` terms).
No one measure places it, so Firenook evaluates those chains and the replay notes
them as differing.

### REST document reads and transaction boundary

`rest-read-options-v1` records independent official-jar HTTP observations before
the corresponding correction. GetDocument now applies repeated/nested/absent
`mask.fieldPaths`; batchGet applies its JSON mask. Both transcode into the same
native service used by gRPC, including snapshot selection, rules evaluation and
projection. REST supplies an explicit client-authentication source even when
the Authorization header is absent; it never inherits gRPC's implicit owner
behavior. Begin/rollback and explicit transaction commits use the same transaction
registry. Read-set conflicts and read-only write rejection are retained, not
silently ignored. Batch newTransaction emits its opaque token in a separate
first array item, matching the captured REST representation.

Native protobuf serialization alone is not the REST wire contract. The existing
map oracle and SDK CI caught a regression in the first read-adapter candidate:
enum-style nulls and `+00:00` timestamps differed from the established REST/SDK
representation, and non-finite doubles required explicit spelling. REST now
encodes typed document values, retaining JSON null, `NaN`/`Infinity` strings and
UTC `Z` timestamps, including nested values and transaction responses. It never
normalizes arbitrary user field names or string contents. The failed candidate
remains recorded in CI run 34529854577; it was not merged.

The Phase E encoder keeps this typed normalization contract while constructing
document JSON directly and moving normalized map/array children into their parent.
It no longer serializes the full typed subtree before replacing it, nor uses a
serializing JSON macro to copy already normalized descendants at each ancestor.
Default document fields remain omitted; null, special doubles, empty containers
and UTC timestamps retain their captured forms. The frozen
`benchmarks/phase-e-rest-encoding.json` microprofile measures only this encoder;
it does not establish full-service latency, RSS or startup improvements.

The pinned Java REST GET adapter timed out on transaction query parameters and
returned 400 for a valid readTime, while its gRPC transaction reads and REST JSON
batch historical reads succeeded. Firenook deliberately provides finite native
snapshot semantics for these GET selectors instead of reproducing that hang.
This is a disclosed adapter deviation, not exact HTTP parity. A transaction
that has ended (committed, rolled back or expired) is ABORTED, "The referenced
transaction has expired or is no longer valid.", as the official gRPC and REST
answers are; a token never issued is INVALID_ARGUMENT, "Invalid transaction.",
and rolling back an ended transaction succeeds. Tests compare projected payloads/status codes
where directly observable, not exact human-readable error strings or dynamic
timestamps. Replay covers both memory and disk/WAL, including anonymous denial.

*(History: the paragraphs below describe the Node host that wrapped
firebase-tools before the owned runtime replaced it; the admission rules they
motivated live in `functions-runtime`'s registry now.)*

The pinned Functions host's successful discovery and `/backends` response do
not prove registration. The independent `functions-readiness-v1` capture shows
that missing auxiliary peers leave discovered handlers in the inventory with
`ignored: true`, and failed codebase discovery can be swallowed by `connect()`.
Initial configured-backend readiness now checks each discovered definition against
the upstream registered record, requiring it to be enabled and, when upstream
marked it ignored, classifying why. It observes the single discovery owned by
`connect()`, not a second execution of user code. An ignored record whose
trigger shape upstream would have registered with one of this suite's remote
peers (HTTP/task-queue, Firestore, Pub/Sub, Eventarc, Auth, Storage, alerts)
means a registration with Firenook failed and fails with the handler
identifier before READY. An ignored record that the pinned host itself cannot
type is a different case: an event service outside the suite's profile, or a
definition with no trigger at all, which is what firebase-tools 15.22.0
produces for a published Extension function whose `extension.yaml` declares
only `taskQueueTrigger`. The official emulator logs those and continues, so
the host does the same: it names each such handler and its reason on stderr,
counts them in the READY receipt, and keeps them in the inventory identity.
The `unsupported-predefined` oracle observation captures that upstream shape
through the pinned normalizer without downloading an extension. The earlier
rule failed startup for every ignored record, which made a consumer's normal
extension set unstartable although the same set starts on the official
emulator. Readiness also verifies record ownership: a later codebase cannot
silently shadow an earlier codebase with the same function identity. Startup
rejection awaits the owned host's drain/stop and exits nonzero. This
includes predefined Extension backends; the local fixture qualifies their
regional identity normalization, not downloading/installing every extension.
The host emits a compact count and SHA-256 of admitted `[id,name,region,platform]`
tuples (each JSON encoded, sorted by UTF-8 bytes, then encoded as a JSON array).
The Rust coordinator independently checks the fetched `/backends` identities
against that receipt and the configured minimum. Missing, extra or changed
handlers cannot pass by borrowing a healthy backend's count. No environment
values cross this receipt. Discovery fetches have a five-second response/body
deadline inside the unchanged 120-second overall startup allowance.

The Eventarc port is served by the Functions runtime (trigger registration,
`getTriggers`, `publishEvents` and delivery to `onCustomEventPublished`
handlers, Phase H). The Tasks port is served by `tasks-front` (Phase K): the
suite registers a queue for every discovered `onTaskDispatched` export at
readiness and after each reload with the function's URL as the default
target, exactly as the official Functions emulator posts to its Tasks
emulator; callers may register queues through the same route. The dispatcher
reproduces `taskQueue.js` — a token bucket per queue that starts empty and
refills once a second, a slot array sized by `maxConcurrentDispatches`, the
header set and caller-override order, the retry ladder with its backoff
formula and the `maxAttempts` off-by-one, the execution count incremented on
non-5xx failures only, the `dispatchDeadline` abort, and the controller's
cadence (idle queues polled once a second, active queues continuously). The
recorded contract, including the quirks Firenook reproduces on purpose
(leading slash on generated names, a negative count after deleting a
dispatched task, `runningTasks` equal to the concurrency), is
`conformance/fixtures/tasks-v1`; the official queue's linked-list corruption
after such a delete is the one path not reproduced.

## Service selection, hosts and project ids

The suite starts the data services `SuiteConfig.services` names (`--only`;
the wrapper derives the default set from `firebase.json` as the official
`filterEmulatorTargets` does). The hub and the logging listener always run
(the official CLI starts logging whatever the UI); Eventarc and Tasks follow
Functions, the requests WebSocket follows Firestore, the UI follows
`emulators.ui.enabled`. The hub's `/emulators` and the UI's `/api/config`
list them as firebase-tools 15.22.0 does: Functions, Eventarc and Tasks carry
`listen` only when the Extensions emulator runs (then listed too, on the
Functions port), and the requests WebSocket is the Firestore entry's
`webSocketPort`. Every runtime, listener, hub entry,
import and export step is conditional on that selection; a selection naming
Functions while `firebase.json` configures no codebase and no extension drops
Functions with one notice; `--resume-state` keeps requiring Firestore, Auth
and Storage because the native state receipt covers all three. The listen
host (`--host`) may be a wildcard; `connect_host()` maps `0.0.0.0` to
`127.0.0.1` and `::` to `::1` for the hub locator, the hub and UI listings,
the worker environment and every internal origin, and a non-loopback bind is
announced once. Any project id is accepted: a `demo-*` id prints the official
demo line; a real id prints the official "will affect production" line for
services not running, and the suite never contacts Firebase either way (the
worker environment sets every emulator host and strips the developer's
credentials). `singleProjectMode` (default true) warns once per foreign
project id on the Auth and Firestore HTTP routes with the official Auth
wording; the data plane is multi-project either way. `--debug-log` appends
every log record to a file beside the in-memory replay.

The independent `functions-topic-reload-v1` capture verifies actual official
source watching and delivery after adding a Pub/Sub handler and updating an
existing handler body. The native baseline admitted the new handler in
`/backends` but retained its startup-only topic table, returning 404 on publish.
The owned wrapper now emits a compact inventory notification after upstream
`loadTriggers` completes. It does not rescan source, execute discovery twice or
poll on a timer. A latest-value watch channel coalesces notifications; the native
coordinator fetches and verifies inventory once per notification with the same
five-second bound. A superseded receipt is retried only when a newer notification
is already pending. Failed verification is an explicit suite health failure.

Routing replacement preserves topic/subscription records, message ID sequence
and acknowledged queued work while replacing only function targets. Repeated
notifications do not duplicate targets. New schedule definitions are all validated
before stopping previous timers; previous timers stop before replacement starts.
The existing supported schedule semantics are unchanged. This is function-oriented
reload support, not general Pub/Sub subscribers or a promise to repair every
upstream removal/disabled-handler behavior. The full synthetic native UI check
adds a separate topic-reload scenario; private consumer runners are unchanged.
Upstream `/backends` lists a new handler at registration, before the native
routing refresh finishes; the official emulator creates the topic during that
registration instead. A publish in that short window returns 404 on Firenook.
The coordinator therefore announces each completed refresh on stdout
(`firenook functions routing refreshed: N registered functions`), and the
topic-reload check waits for that line rather than only for the upstream
inventory. This is an ordering disclosure, not a delivery guarantee.

The pinned Functions workload host drains/stops its upstream emulator before
exiting. A served request leaves an upstream socket-discovery timer referenced
for thirty seconds even after worker/server shutdown. Like the captured official
CLI, the owned wrapper exits after the awaited stop completes; it does not wait
for unused dependency timers. Stop failures exit nonzero. This is not permission
to bypass the upstream work queue or kill an active handler before drain.

The CLI and its five native optional dependencies have exact version/source
identities. Packing and publication audit actual tar bytes: fixed file lists,
regular entries only, checksums, no credential markers, no lifecycle installer.
An optional external publication policy adds private consumer-specific terms;
those terms are not embedded in product source. Malformed supplied policy fails.

Release requires the exact seven-job generic quality matrix and five-platform
packed-install matrix, protected owner approval and public-source provenance.
Private consumer acceptance is an additional, separately pinned check; it never
runs untrusted public PR code with consumer credentials. Historical receipts or
old binaries do not qualify a changed candidate. Publication remains disabled
until the source review and owner-controlled cutover are complete.

## HTTP fronts and Nagle's algorithm

Every HTTP front (REST, Storage, Auth, hub, UI, Requests) disables Nagle's
algorithm on accepted connections. A response that reaches the socket in
several writes, such as a streamed Storage download, otherwise waits for the
peer's delayed-ACK timer, 40 ms on Linux, once a reused keep-alive connection
has left the kernel's initial quick-ACK phase. The private consumer soak
measured the effect as a bimodal 2 ms / 42 ms download stage and an idle
observer reproduced it on the same host; a cold connection never showed it,
which is why idle component measurements missed it. The gRPC front already
had it disabled through tonic's default.

