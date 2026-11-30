# Seams

kiln reaches every product through `kiln-seams` (`crates/kiln-seams`; the critical path's master
plan, §3, CP-M2): a trait for each, its simulator, and its conformance suite. A track that needs
another's component builds and tests against the simulator, and switches to the real one when it
lands; the real one passes the same suite.

Each section below says what a seam is, what implements it, what uses it, its methods, and its
contract, clause by clause. A clause's id is its conformance case's (`kiln_seams::<seam>::cases`),
and its words are the case's: `crates/kiln-seams/tests/doc_truth.rs` fails when this page and the
code part (a method or a clause added, removed or reworded on one side only).

How a suite runs: `kiln_seams::conformance::run(seam, &cases, make)` runs each case against a
fresh fixture from `make`, an implementation and what the case needs of it (a simulated clock to
move, a real one to wait out). `run_within(seam, &cases, make, deadline)` gives each case a
deadline too, a sleep on the implementation's runtime: a case it never answers fails, named, and
the suite goes on (kiln's runs give each 30 s). Every simulator is deterministic, in memory and
bounded: past a bound it refuses, typed, or lets its oldest go and says so (a read from before
them refused, typed, or a count of what went), never dropping silently.

## Clock

Time: a monotonic now (what durations and deadlines are measured by), the wall clock (what records
are stamped with), and sleeps.

- **Implementations:** `kiln::rt::RtClock` (kiln's runtime: `Instant`, the system's clock, the
  runtime's timers); `kiln_seams::clock::SimClock`, whose time moves only when a test moves it
  (`advance`, `advance_to_next`), its sleeps waking in deadline order, at most 1,048,576 of them
  waiting (one more completes at once, and `refusals()` counts it). A test waits for the code
  under test to come round to its next sleep (`sleeping_since`, `advance_and_settle`) without
  sleeping itself.
- **Used by:** the goal driver (`goals/mod.rs`, through the hub's clock) and the harness host
  (`harness/host.rs`: its watch every 10 s, the half second before its record is written).
- **Passed by:** both, every clause (`rt`'s tests run the suite on real time).

Methods: `now`, `unix_ms`, `sleep_until`, `sleep`, `unix_s`.

- **CLOCK-1** now() never goes back, and moves by the time that passes
- **CLOCK-2** unix_ms() is the wall clock, moving forward as time passes; unix_s() is it in seconds
- **CLOCK-3** a sleep until now or a deadline already past, or of zero, completes at once
- **CLOCK-4** a sleep never completes before its deadline
- **CLOCK-5** a sleep completes once its deadline has passed
- **CLOCK-6** sleeps complete in deadline order, whatever order they started in
- **CLOCK-7** a sleep of Duration::MAX waits as long as the platform's time can say, without overflowing
- **CLOCK-8** a thousand sleeps at once all complete once their deadlines pass

## Spawn

Tasks, run on their own.

- **Implementations:** `kiln::rt::RtSpawn` (kiln's runtime; a task it can't take is refused
  `Full`); `kiln_seams::spawn::SimSpawn`, which runs its tasks only in `run_until_stalled`, one
  poll each in the order they were woken, at most a million polls a run (a task that wakes itself
  forever ends the run at its budget), at most 10,000 tasks held.
- **Used by:** kiln-sim (CP-T6.1), to run kiln's loops on a seeded scheduler.
- **Passed by:** both, every clause.

Methods: `spawn_boxed`.

- **SPAWN-1** a spawned task runs to its end, and its handle gives its output
- **SPAWN-2** a task runs to its end whether or not its handle is kept
- **SPAWN-3** tasks run side by side: two that wait on each other both end
- **SPAWN-4** abort ends a task at its next wait: its handle says Aborted, and what came after never runs
- **SPAWN-5** a task that panics ends alone: its handle says Lost, and other tasks run on
- **SPAWN-6** a thousand tasks all run to their ends

## Records

Every record kiln keeps, by family and key, each at the revision of the commit that last wrote it.

- **Implementations:** Amphora's typed records (CP-T1.5, which takes this suite past 200 cases);
  until then two of kiln's own: a host's over kiln's embedded Turso (`kiln::records::turso`, a
  file per host, each commit synced before it's answered, commits that come together written
  together; CP-T3.2), the one `records::open` swaps for Amphora's; and the server's
  (`kiln::records::StoreRecords`, durable in kiln's store, until CP-T1.5 takes its place, copying
  each family through the seam);
  `kiln_seams::records::SimRecords`: linearizable, snapshot reads from each key's last 32
  versions and the last 100,000 deleted keys' histories (older: refused `Compacted`), a change
  feed of the last 100,000 changes (a read of changes or a wait from before it: refused
  `Compacted`), a million rows. Its horizon is the store's, not each key's: once any key has
  lost a version, a snapshot from before the oldest kept is refused for every key (coarse,
  never wrong). Its `compact` forgets the history before a revision at once, as a compaction
  does; a suite's fixture makes its store do that for RECORDS-14.
- **Used by:** sessions' inboxes (CP-T3.2, `harness/inbox`); deploying by API's records
  (docs/deploy-api.md §14.1); goal stacks, goal items, plans, plan runs and keep-going, once
  CP-T1.5 moves them off rusqlite; the session journal (CP-T3.1).
- **Passed by:** the simulator, every clause; kiln's Turso store, every clause
  (`records/turso.rs`'s test); kiln's store's, every clause; Amphora's, when CP-T1.5 lands it.
- **Bounds:** family names 1 to 64 of `a-z 0-9 _ - .`; keys 1 to 1024 bytes; values to 1 MiB;
  1000 conditions and 1000 writes a transaction; 1000 rows a page or a change read.

Methods: `get`, `scan`, `commit`, `commit_owned`, `changes`, `wait`, `head`.

`commit_owned` keeps the supplied allocation owner with the transaction and transient driver
bindings until the worker releases them, including when the caller cancels its wait. An
implementation without this guarantee refuses `Unavailable` before enqueueing the transaction.

- **RECORDS-1** a row written is read back with its value and its commit's revision; a key never written reads as none
- **RECORDS-2** every commit's revision is higher than every one before it, and head() is the newest
- **RECORDS-3** a write conditioned on a row's absence succeeds once; the next is refused Conflict and writes nothing
- **RECORDS-4** a write conditioned on a row's revision (compare-and-set) succeeds at the current one and is refused Conflict at a stale one, naming the current
- **RECORDS-5** a transaction is all or nothing: one failed condition and no write applies, the head unmoved; together, its writes share one revision
- **RECORDS-6** a deleted row reads as none, leaves scans, and satisfies an absence condition
- **RECORDS-7** a scan returns a family's rows in key order, within its prefix, after its cursor, at most its limit, saying when more follow; a limit of 0 is refused
- **RECORDS-8** families are apart: one key in two families is two rows
- **RECORDS-9** a family's change feed gives every change committed after a revision, in commit order, a delete as none, at most its limit
- **RECORDS-10** a wait completes once a change to the family is committed after its revision, at once when one already is
- **RECORDS-11** a snapshot read sees the store as it was just after its revision; one ahead of the head is refused Ahead
- **RECORDS-12** bad family names, empty or long keys, large values and large transactions are refused, typed, and write nothing
- **RECORDS-13** a transaction with no writes commits nothing and returns the head; a key written twice in one commit keeps the last
- **RECORDS-14** after a compaction, snapshots and the feed from its revision on read as before; from before it, a snapshot, a read of changes and a wait are each refused Compacted or answered right, at once

## Bus

Topics of messages, in order, read from any offset kept, each topic of a durability class
(Focal's doc 33: ephemeral, replicated, persisted, windowed).

- **Implementations:** Quiver (CP-T2.1, `kiln::bus`: the vendored `quiver` node, on Focal's bus,
  in the server's process; it serves the ephemeral class, and opened as a node of a cluster the
  persisted class (CP-T2.2: each topic a part of Focal's replicated by the cluster's nodes, a
  group of one on one server, its payloads 1,102 bytes under the limit), and refuses the others,
  typed, until their goals land); `kiln_seams::bus::SimBus`: in memory (ephemeral, whatever class
  is asked), messages stamped by its clock, 10,000 topics.
- **Used by:** the UI's live feed of session events (CP-T2.1, docs/bus.md), then CI and CD
  events, webhooks and sends.
- **Passed by:** the simulator and Quiver, every clause; Quiver for its ephemeral and persisted
  classes alike (a fixture names the class its cases' topics take).
- **Bounds:** topic names 1 to 128 of `A-Z a-z 0-9 _ - . /`; payloads to 1 MiB, keys to 1024
  bytes; 1000 messages a read; a topic retains 1 to a million messages.

Methods: `create`, `publish`, `read`, `wait`, `bounds`, `delete`.

- **BUS-1** a topic's messages get offsets 0, 1, 2… in the order they were published
- **BUS-2** a read from an offset gives the messages from it in publish order, keys and payloads intact, and where to go on
- **BUS-3** every reader reads every message kept: readers don't take them from each other
- **BUS-4** a topic keeps its newest messages up to its retention; a read from before them is refused Behind, naming where they start
- **BUS-5** a wait completes once a message at its offset or later is there, at once when one is
- **BUS-6** a publish to or read of a topic that doesn't exist is refused NoTopic
- **BUS-7** creating a topic again with the same settings changes nothing; with others it's refused Exists; bad names and a retention of 0 are refused
- **BUS-8** a payload over the limit is refused TooLarge and publishes nothing
- **BUS-9** a read gives at most its limit and says where to go on; at the end it's empty; a limit of 0 is refused
- **BUS-10** topics are apart: each has its own messages and offsets
- **BUS-11** a deleted topic is gone: its waits, publishes, reads and deletes are refused NoTopic, and created again its offsets start at 0

## Blobs

Bytes, with S3's semantics. An object's etag is its content's SHA-256, however it was uploaded. A
listing names each object's key, size and modified time, not its etag (an S3's listing carries its
own ETags, MD5s or digests of parts, not the content's SHA-256): head says that. Head, get and list
say the same modified time, the store's, to its resolution (an S3's is a whole second); a put's
answer says when the store acknowledged it, as near as the store tells. What every implementation
takes is checked by the same functions (`check_key`, `check_sha256`, `byte_range`, `check_parts`,
`lifetime_secs` in `kiln_seams::blobs`), so a key, range or lifetime one store takes, every store
takes. A put is checked in this order: its key, its size, its checksum, then its condition.

- **Implementations:** kiln's local store (`kiln::blobs::local::LocalBlobs`: kiln's
  content-addressed store, its data where it was), any S3 (`kiln::blobs::s3::S3Blobs`), and Mantle
  over its native protocol (`kiln::blobs::mantle::MantleBlobs`, CP-T10.2);
  `kiln_seams::blobs::SimBlobs`: in memory, its presigned URLs signed and timed by its clock,
  objects to 64 MiB, a million of them, a GiB in all (uploads' parts included), 1000 uploads under
  way.
- **Used by:** kiln's content-addressed store (caches, artifacts, registry blobs, release assets and
  test reports, which CD reads its artifacts from), sync's blobs, recordings, transcripts and
  runner upgrade binaries (docs/blobs.md); Reliquary's bytes (CP-T9.1).
- **Passed by:** the simulator, every clause; the local store, every clause; the S3 store against
  MinIO, every clause (docs/blobs.md, "The suite against MinIO").
- **Bounds:** keys 1 to 960 bytes (S3's 1024, less 64 a store may put before them), in segments of
  1 to 254 bytes between `/`s (a file name's 255, less the space an S3 store ends a key with), none
  `.` or `..` and none ending in a space, with no control characters and no backslash;
  1000 keys a listing (S3's); part numbers 1 to 10,000, every part but the last at least 5 MiB
  (S3's); presigned URLs for up to an hour (S3 allows 7 days: a URL is a credential, kept short),
  their lifetimes rounded up to whole seconds. A presigned URL's signature covers its method, its
  exact key, its expiry and, for a put, the length of the body it takes.

Methods: `put`, `get`, `head`, `delete`, `list`, `start_upload`, `upload_part`, `complete_upload`, `abort_upload`, `presign`.

- **BLOBS-1** an object put is got back whole, with its size and its content's SHA-256 as its etag
- **BLOBS-2** a get with a byte range gives those bytes (an end past the object, to its end); a range outside it is refused InvalidRange
- **BLOBS-3** head gives an object's metadata; head or get of a key with no object is refused NotFound
- **BLOBS-4** a put over an object replaces it, and new content has a new etag
- **BLOBS-5** a put If-None-Match creates only where there's no object; else it's refused PreconditionFailed and stores nothing
- **BLOBS-6** a put If-Match replaces only the object with that etag; else it's refused PreconditionFailed
- **BLOBS-7** a deleted object is gone; deleting a key with no object succeeds
- **BLOBS-8** a listing gives a prefix's objects in key order, after its cursor, at most its limit, saying when it's truncated; a limit of 0 is refused
- **BLOBS-9** a put with a SHA-256 its content doesn't have is refused BadChecksum and stores nothing
- **BLOBS-10** a multipart upload's parts, uploaded in any order, are joined in part order into one object
- **BLOBS-11** a multipart upload is refused when a part but the last is under the minimum or parts are named out of order; part numbers run 1 to 10,000
- **BLOBS-12** an aborted upload is gone: completing it is refused NoSuchUpload
- **BLOBS-13** a presigned get works until it expires by the store's clock, then is refused Expired; a URL's lifetime is more than 0 and at most an hour
- **BLOBS-14** a presigned put stores what its holder sends; a URL changed after signing is refused
- **BLOBS-15** keys are 1 to 960 bytes: an empty or longer one is refused Invalid
- **BLOBS-16** a key of multibyte UTF-8 is kept as it is: its object is got back by it, and head names it so
- **BLOBS-17** keys with spaces and URL-reserved characters are kept exactly, each its own object, and listed as they were put
- **BLOBS-18** a space, a plus, a slash and an escaped slash make different keys: "a b", "a+b", "a/b" and "a%2Fb" are four objects
- **BLOBS-19** keys that differ only in case are different objects
- **BLOBS-20** keys that differ only in Unicode normalization (NFC and NFD) are different objects: keys are their bytes
- **BLOBS-21** a key with a control character (NUL, tab, newline, DEL, a C1 control) is refused Invalid
- **BLOBS-22** a key with a backslash is refused Invalid, so keys are the same on every platform's file system
- **BLOBS-23** a key that starts or ends with '/', or holds an empty segment ('//'), is refused Invalid
- **BLOBS-24** a key with a '.' or '..' segment is refused Invalid; dots within a segment's name ('a.b', '..c', '...') are taken
- **BLOBS-25** a key's segments are 1 to 254 bytes: one of 254 is taken, last or not; one of 255 refused Invalid
- **BLOBS-26** a key's bytes are counted, not its characters: 960 bytes, most of them two-byte characters, are taken, one byte more refused Invalid
- **BLOBS-27** every request that names a key refuses a bad one Invalid: get, head, delete, start_upload and presign as put does
- **BLOBS-28** a key refused stores nothing: nothing is listed after
- **BLOBS-29** keys are exact: " a" isn't "a", and "a " is no key at all (a segment doesn't end in a space)
- **BLOBS-30** objects are apart: a put to one key changes no other, however alike their keys ('a', 'a/b', 'ab', 'a b')
- **BLOBS-31** an empty object is kept: its size is 0, its etag the SHA-256 of nothing, and a get gives no bytes
- **BLOBS-32** every byte value round-trips: 0 to 255 and back down are got back exactly
- **BLOBS-33** objects of 1 byte, 64 KiB, 1 MiB and 1 MiB and a byte are each got back exactly
- **BLOBS-34** an object of 9 MiB of noise is got back exactly, its etag its SHA-256
- **BLOBS-35** an object as large as the store takes is kept; one byte more is refused TooLarge and stores nothing
- **BLOBS-36** a put's answer says the key, size and etag head then says
- **BLOBS-37** an etag is 64 lowercase hex digits
- **BLOBS-38** a get's answer carries the object's key, size and etag, as head says them
- **BLOBS-39** the same content put again keeps its etag, and the object is got back unchanged
- **BLOBS-40** a smaller object put over a larger leaves exactly the new bytes, no tail of the old
- **BLOBS-41** an empty object put over another leaves it empty
- **BLOBS-42** two keys may hold the same content, each its own object: deleting one leaves the other whole
- **BLOBS-43** replacing one of two keys that held the same content leaves the other's as it was
- **BLOBS-44** content a bit apart has etags apart
- **BLOBS-45** the same content under two keys has one etag
- **BLOBS-46** a put with its content's SHA-256 is taken, in lower or upper case hex
- **BLOBS-47** a put whose SHA-256 isn't 64 hex digits is refused Invalid and stores nothing
- **BLOBS-48** a put with a wrong SHA-256 over an object leaves the object as it was
- **BLOBS-49** an empty object put with the SHA-256 of nothing is taken
- **BLOBS-50** a put's checksum is checked before its condition: a wrong one is refused BadChecksum even where If-None-Match fails too
- **BLOBS-51** a create (If-None-Match) with its content's SHA-256 is taken
- **BLOBS-52** a replace (If-Match) with its content's SHA-256 is taken
- **BLOBS-53** a create refused leaves the object as it was: its bytes, its etag and its time
- **BLOBS-54** a key whose object was deleted can be created again with If-None-Match
- **BLOBS-55** If-Match an object's etag holds after the same content is put again
- **BLOBS-56** If-Match an etag the object hasn't (empty, garbage, another's) is refused PreconditionFailed, and the object stays
- **BLOBS-57** If-Match the etag of an object since deleted is refused PreconditionFailed, and nothing is stored
- **BLOBS-58** of 8 creates (If-None-Match) of one key at once, exactly one is taken, the rest refused PreconditionFailed, and the object is the one taken
- **BLOBS-59** of 8 replaces at once, each If-Match the same etag, exactly one is taken, the rest refused PreconditionFailed, and the object is the one taken
- **BLOBS-60** of 8 unconditional puts of one key at once, every one is taken and the object is one of them whole
- **BLOBS-61** a create where an upload was aborted is taken: the upload left nothing
- **BLOBS-62** after a delete, If-Match any etag is refused PreconditionFailed
- **BLOBS-63** bytes 0-0 give the first byte; the last byte's range, closed or open, gives the last
- **BLOBS-64** a range from 0 to the last byte, closed or open, gives the whole object
- **BLOBS-65** a range's answer says the whole object's key, size and etag, not the range's
- **BLOBS-66** any range of an empty object is refused InvalidRange, naming size 0
- **BLOBS-67** a range that starts at or past the end is refused InvalidRange, naming the object's size; one on the last byte gives it
- **BLOBS-68** a range of a key with no object is refused NotFound, not InvalidRange
- **BLOBS-69** 40 ranges spread over 3 MiB of noise each give exactly their bytes
- **BLOBS-70** an object read in 1 MiB ranges, put together, is the object
- **BLOBS-71** a range across the joins of a multipart object's parts gives its bytes
- **BLOBS-72** ranges of one byte and of three in an object's middle give exactly those
- **BLOBS-73** head after a delete is refused NotFound
- **BLOBS-74** an object being uploaded in parts isn't there until its upload completes: head and get are refused NotFound
- **BLOBS-75** head, get and list say the same size and modified time of an object
- **BLOBS-76** an object written again later has a later modified time, by the store's clock
- **BLOBS-77** a key between two objects' ('a' and 'a/b/c' put, 'a/b' not) is refused NotFound: keys aren't folders
- **BLOBS-78** deleting a key leaves keys that start with it ('a/b', 'ab') as they were
- **BLOBS-79** a key put again after a delete has the new content, size and etag
- **BLOBS-80** deleting a key with no object succeeds, again and again
- **BLOBS-81** a deleted object leaves the listing at once
- **BLOBS-82** content deleted under one key and put again stays whole under another that holds it too
- **BLOBS-83** an empty store's listing is empty and not truncated
- **BLOBS-84** a listing of the prefix "" gives every object
- **BLOBS-85** a prefix is a string, not a folder: "p" lists "p", "p/x", "pa" and "pb", not "q"
- **BLOBS-86** keys list in the order of their UTF-8 bytes: A, Z, a, a/b, a0, aa, z, é
- **BLOBS-87** a prefix that names nothing lists nothing, and isn't truncated
- **BLOBS-88** a listing's limit of 1 gives one object, truncated when more follow
- **BLOBS-89** a listing whose limit is what's there, or more, gives it all and isn't truncated
- **BLOBS-90** a limit over 1000 gives 1000 and says the rest follow; paged, 1001 objects are each listed
- **BLOBS-91** a listing after a key starts past it, whether or not the key is there
- **BLOBS-92** a listing after a key before its prefix starts at the prefix
- **BLOBS-93** a listing after the last key, or past it, is empty and not truncated
- **BLOBS-94** paging with a limit of 2, each page after the one before's last key, visits every object once, in order
- **BLOBS-95** a listing says each object's size and modified time as head says them
- **BLOBS-96** a listing after an overwrite says the new size
- **BLOBS-97** an upload under way isn't listed; once completed, its object is
- **BLOBS-98** an empty object is listed, with size 0
- **BLOBS-99** multibyte and reserved keys are listed as they were put
- **BLOBS-100** objects stored by a presigned put and by an upload are listed like any other
- **BLOBS-101** a put refused for its condition, checksum or size lists nothing new
- **BLOBS-102** a prefix that is a whole key lists that object and those that go on from it
- **BLOBS-103** a prefix with reserved characters ("s/q?") matches them exactly
- **BLOBS-104** a cursor within a prefix lists only the prefix's later keys
- **BLOBS-105** an object put after a page was read is on a later page when its key is past the cursor
- **BLOBS-106** a key of 960 bytes is listed and deleted like any other
- **BLOBS-107** parts uploaded in order and completed are one object, its etag the SHA-256 of the whole
- **BLOBS-108** an upload of one part smaller than the minimum is one object: the last part may be any size
- **BLOBS-109** an object put in parts has the etag of the same bytes put whole
- **BLOBS-110** a part uploaded again replaces the one before: completing with the old etag is refused BadParts, with the new it's taken
- **BLOBS-111** completing with a part named twice is refused BadParts
- **BLOBS-112** completing with no parts named is refused BadParts
- **BLOBS-113** completing with a part never uploaded is refused BadParts
- **BLOBS-114** completing with a part's etag wrong is refused BadParts
- **BLOBS-115** parts 1 and 10,000 are taken; 0 and 10,001 are refused Invalid
- **BLOBS-116** completing or aborting an upload that was never started is refused NoSuchUpload
- **BLOBS-117** a completed upload is gone: completing it again, aborting it or a part for it is refused NoSuchUpload
- **BLOBS-118** a part for an aborted upload is refused NoSuchUpload
- **BLOBS-119** a completed upload replaces the object at its key
- **BLOBS-120** aborting an upload leaves the object at its key as it was
- **BLOBS-121** two uploads to one key are apart, each with its own parts; the one completed last is the object
- **BLOBS-122** each upload started has an id of its own
- **BLOBS-123** a part over the store's object limit is refused TooLarge
- **BLOBS-124** completing an upload whose parts sum past the object limit is refused TooLarge and stores nothing
- **BLOBS-125** parts of exactly the minimum, then a last of one byte, are taken
- **BLOBS-126** parts of one upload uploaded at once are each kept and joined in order
- **BLOBS-127** deleting a key doesn't end an upload to it: the upload completes after, and is the object
- **BLOBS-128** a put while an upload is under way is replaced when the upload completes
- **BLOBS-129** a part uploaded again and again is joined as its last upload
- **BLOBS-130** an upload aborted after parts lists nothing
- **BLOBS-131** a completed upload's object is headed and listed like any other, with one modified time
- **BLOBS-132** parts of different content have different etags
- **BLOBS-133** a presigned get of a key with no object is refused NotFound
- **BLOBS-134** a presigned get gives the object as it is when used: put again since signing, the new bytes
- **BLOBS-135** a presigned put replaces the object at its key
- **BLOBS-136** an object stored by a presigned put has its content's SHA-256 as its etag
- **BLOBS-137** a presigned put that has expired is refused Expired and stores nothing
- **BLOBS-138** a get's URL can't put and a put's can't get: each is refused
- **BLOBS-139** a URL changed to name another key is refused
- **BLOBS-140** presigning makes nothing: a presigned put's key has no object until its URL is used
- **BLOBS-141** a presigned get of an object deleted since signing is refused NotFound
- **BLOBS-142** a presigned put of no bytes stores an empty object
- **BLOBS-143** a presigned URL works for a multibyte key
- **BLOBS-144** a presigned URL works for a key with spaces and reserved characters
- **BLOBS-145** a presigned get gives an object of 2 MiB whole
- **BLOBS-146** puts to 16 keys at once all land, each got back as put
- **BLOBS-147** gets during a replacement each give one version whole, the old or the new
- **BLOBS-148** deletes of 10 keys at once leave none listed
- **BLOBS-149** of If-Match and If-None-Match puts racing on one object, exactly one If-Match is taken
- **BLOBS-150** 12 uploads started at once to 12 keys each complete as their own object
- **BLOBS-151** a put's answer and head name the object's key
- **BLOBS-152** a multipart object got whole says its whole size and etag
- **BLOBS-153** ranges of an object stored by a presigned put give its bytes
- **BLOBS-154** after a large object is replaced by a small one, a range past the small one's end is refused InvalidRange naming its size
- **BLOBS-155** an upload completes with the parts it names, in their order, gaps allowed; small parts not last are refused BadParts
- **BLOBS-156** parts 1 and 9, with none between, complete into one object of the two
- **BLOBS-157** parts uploaded but not named are left out of the object, and gone with the upload
- **BLOBS-158** If-Match chains: each replace names the etag the last answered, and an older etag is refused PreconditionFailed
- **BLOBS-159** If-Match compares content, not size: an etag of same-sized, other content is refused PreconditionFailed
- **BLOBS-160** objects stored by a put, an upload and a presigned put each have their content's SHA-256 as their etag
- **BLOBS-161** a presigned put takes a body of exactly the length its URL declares: one longer or shorter is refused and stores nothing
- **BLOBS-162** a listing by a prefix ending in a space gives only the keys that start with it, the space included
- **BLOBS-163** a key with a segment that ends in a space is refused Invalid; spaces elsewhere in a segment are taken, and listed as they were put

## Secrets

Secrets by path, after AWS Secrets Manager and Vault: versions, the stages `AWSCURRENT`,
`AWSPREVIOUS` and `AWSPENDING`, scheduled deletes, and leases. A value never shows: its `Debug`
and `Display` say only how long it is, and dropped, its buffer is zeroed (`zeroize`): a copy made
of it is the copy's to clear.

- **Implementations:** Veil (CP-T8.1); `kiln_seams::secrets::SimSecrets`: in memory, timed by its
  clock, 100,000 secrets and leases; kiln's own store (`crates/kiln/src/secrets/seam.rs`,
  `KilnSecrets`), each value sealed with AES-256-GCM under the secrets service's data keys, bound
  to its name and version, until Veil's.
- **Used by:** the run-lease broker (`crates/kiln/src/secrets/broker.rs`: a run's credential
  leases, bound to its microVM's key and revoked as it ends or moves; sign-ins kept outside the
  microVM, refreshed one at a time; Shards' plan step 33, CP-T8.3); kiln's deploy and CI secrets
  (behind the secrets service's `Backend`), once CP-T8.1 lands Veil.
- **Passed by:** the simulator and kiln's store, every clause; Veil, when CP-T8.1 lands it.
- **Bounds:** names 1 to 512 of `A-Z a-z 0-9 / _ + = . @ -` and values to 64 KiB (Secrets
  Manager's); 100 names a listing; 100 versions kept a secret (the oldest without a stage go
  first); deletes 7 to 30 days out (Secrets Manager's); leases up to a day (kiln-seams' own bound, which no
  provider gave: a run's credential lease ends at its value's own end or its run's, the broker taking
  a store's lease anew as it needs one).

Methods: `create`, `put`, `get`, `promote`, `describe`, `list`, `delete`, `restore`, `lease`, `read_leased`, `renew`, `revoke`.

- **SECRETS-1** a secret created has one version, current, read back as created
- **SECRETS-2** a version put current becomes AWSCURRENT, and the one it replaced AWSPREVIOUS
- **SECRETS-3** a version put pending is read as AWSPENDING and isn't current until promoted; promoted, the old current is previous and the pending stage goes
- **SECRETS-4** a version is read by its id with the value it was made with, however many came after; an unknown one is refused NoSuchVersion
- **SECRETS-5** a value never shows: not in Debug or Display, a describe or a listing
- **SECRETS-6** creating a name that exists is refused Exists, reading one that doesn't NotFound; bad names and values over 64 KiB are refused
- **SECRETS-7** a delete is scheduled 7 to 30 days out: reads are refused Deleted until it's restored, and once the window passes it's gone
- **SECRETS-8** a lease reads the current value until its time passes by the store's clock, then is refused Expired; renewing extends it, revoking ends it
- **SECRETS-9** a listing gives names with a prefix in name order, after its cursor, at most its limit

## Artifacts

OCI repositories, as the Distribution Specification v1.1 has them: blobs by digest, manifests by
tag or digest, kept byte for byte, tags that move, and referrers.

- **Implementations:** Reliquary (CP-T9.1, from kiln's `ci/registry`, passing the OCI conformance
  suite); `kiln_seams::artifacts::SimArtifacts`: in memory, 100,000 repositories, and 100,000
  blobs, manifests and tags in each, a GiB in all.
- **Used by:** kiln's registry, with agents, harnesses, skills and MCP servers checked on push,
  once CP-T9.1 lands Reliquary.
- **Passed by:** the simulator, every clause; Reliquary, when CP-T9.1 lands it.
- **Bounds:** manifests to 4 MiB; names to 255 bytes; 1000 tags a listing.

Methods: `push_blob`, `blob`, `push_manifest`, `manifest`, `tags`, `delete_manifest`, `referrers`.

- **ARTIFACTS-1** a blob pushed is named by the SHA-256 of its bytes and read back by it; one never pushed is refused BLOB_UNKNOWN
- **ARTIFACTS-2** a blob pushed under a digest that isn't its own is refused DIGEST_INVALID and stored nowhere
- **ARTIFACTS-3** a manifest is read back by tag and by digest, byte for byte, with its media type; its digest is its bytes' SHA-256
- **ARTIFACTS-4** a manifest that references a blob or manifest not in the repository is refused MANIFEST_BLOB_UNKNOWN, and its tag isn't set
- **ARTIFACTS-5** a tag moves to the manifest last pushed under it; the one before stays, by its digest
- **ARTIFACTS-6** a repository's tags are listed in order, after a cursor, at most a limit
- **ARTIFACTS-7** a manifest deleted by digest is gone, and every tag on it with it; deleting it again is refused MANIFEST_UNKNOWN
- **ARTIFACTS-8** the referrers of a manifest are the manifests whose subject it is, filtered by artifact type when asked
- **ARTIFACTS-9** names, tags and digests outside the Distribution Specification's grammar are refused NAME_INVALID, TAG_INVALID and DIGEST_INVALID
- **ARTIFACTS-10** a repository sees only what was pushed to it
- **ARTIFACTS-11** a manifest pushed under another digest, not JSON, of another media type than it says, or over 4 MiB is refused

## Sandbox

A harness or a CI leg launched in a boundary (the host, a rootless OCI container, a microVM): its
program, its folder and the folders shared with it, its environment, its limits and the hosts it may
reach, its stdio streamed back, the signals it's sent, and its end said once, last. Its limits are
memory and processes, and its shares of the CPU and the disk, on cgroup v2's weights (1 to 10,000,
100 an even share: a build held below an agent). A limit can be none, and a grant can be any host its
boundary lets it reach: a process on the host, as kiln runs harnesses today; a microVM's image's own
grants. In a microVM, what runs is a member of its image (an Agentfile's HARNESS or AGENT), with its
image's command and the arguments the launch adds. The suite asks its fixture for programs by what
they do (echo, exit with a code, use memory, start processes, connect, ask a host with a credential's
placeholder), so each implementation supplies its own.

A sandbox says what it holds its runs to (`holds`): a memory limit, a process limit, shares other
than an even one, no egress at all, egress to named hosts alone, folders shared at another path or
read-only, signals, credentials filled in at its egress, changes to a run while it runs, a run's member swapped for another, components laid over its image's own, warm pools kept for its launches, volumes of its boundary's store given to a launch, folders another server serves a launch. What it holds it enforces; a launch that
asks for what it doesn't hold is refused `Unsupported`, never taken and ignored, and the suite checks
both halves.

A run's credentials are granted by reference (`CredentialGrant`; Shards' D242, kiln plan
01a1d2b88be57304b972761e2a5c6781 step 6): a secret's name in kiln's store and the hosts it's filled
in toward, never its value, which its boundary fills in at the run's egress, outside the boundary,
into its requests to those hosts alone, where its placeholder stands: a token the launch's maker mints
and gives the run where it reads its credential (RFC 6750 §2.1's `b64token`, refused `Invalid` otherwise), so
the run holds the placeholder and never the value. A grant grants no egress: each of its hosts is one the
launch's egress reaches, named as TLS names a server (a DNS name without a port, RFC 6066 §3), and
its reference is a name the store could hold. A grant that could never be filled in is refused
`Invalid` before anything it asks is found unheld.

How a limit ends a run, as Linux's cgroup v2 has it (agreed with Hex's track, CP-T7.1): memory when
the boundary killed it for going over (`memory.events` counts an `oom_kill`); processes when it was
refused one past its limit (`pids.max` fails the fork, the run isn't stopped) and then failed. A run
refused a process that copes and ends well ends with its code.

A launch whose run fails as it starts, its command never starting or its boundary failing it, is
refused `Failed`, in its boundary's words: the launch was valid, and the run is what failed.

A sandbox that holds them keeps warm pools for a microVM's launches as kiln names them (`keep`; kiln
plan 01a1dd2e…, P3.2, through Hex's P3.1 for Shards' D253 pools): a pool is an image pinned by its
digest and a size (vCPUs and MiB, or none for the least its boundary boots), and how many hosts it
keeps warm is its boundary's own demand rule's, within its machine's room (Shards' D26): kiln names a
pool, never its size. A keep is answered without waiting on a host's start, and one kept already is
kept; `let_go` ends a pool's warm hosts and gives their room back, a host a launch took going on, and
a pool it doesn't keep is let go already; `pools` lists those it keeps and what each holds, warm and
starting. A sandbox that keeps none refuses a keep and a let-go `Unsupported`, and lists none.

A sandbox that holds them gives a launch's members volumes of its boundary's own store as it starts
(`Launch::volumes`; kiln plan 01a1dd2e…, P6.2, through Hex for Shards' D271 and D281): each by its name
there, made empty where the store has none, at its place in the members it names, read-only or not,
its files held to its bound, and kept past the run for the next run given it. A launch's volume has a
name, an absolute place and a member at least, or it's refused `Invalid`. A run holds its volumes from
its start to its end: a launch asking one it holds with another bound is refused `Volume(Bound)`.
`volumes` lists the volumes its store keeps, as the store reads them as it's asked (each one's files
walked: a cost for a person's view or a placement, never for a launch): each one's name, the bytes its
files take, its bound, its charge (what its files take by its bound's own measure) and when it was
made. `clear_volume` removes one with its files once no run holds it, refused at once, never waited
for: `Volume(InUse)` while a run holds it, its files kept; `Volume(Unknown)` where the store has none
of that name; and `Volume(Clearing)`, which a launch is refused too, while a clearing holds it. A
sandbox that keeps none refuses a launch given one, a listing and a clearing `Unsupported`.

A sandbox that holds them gives a launch folders another server serves (`Launch::served`; kiln goal
01a1ec34599974448f6b7663ddb07001, through Hex's `ShardsImage::served` for Shards' D286): each by its source in that
server's own words (for kiln's agents, a Slates volume's id), at its place, read-only or not, given to the members it
names; its boundary asks the server for it as the run starts, and the server answers the run's file requests itself,
with no folder of the machine and no mount between them (Slates over its own virtio-fs device). A served folder has a
source and an absolute place, at no share's or other served folder's place, or it's refused `Invalid`. A sandbox that
holds none refuses a launch given one `Unsupported`.

- **Implementations:** `host` (today's launch, which holds none of it: `kiln::sandbox::host`), the
  microVMs kiln's isolated harnesses run in (`kiln::sandbox`: Shards' members, through Hex, kiln plan
  01a1cd8e862e7169a074db3d5fa33f3d step 17; docs/isolation.md), then Hex's classes: `process`, `oci`,
  `firecracker`, `shards` (CP-T7.1, CP-T7.2); `kiln_seams::sandbox::SimSandbox`: built-in programs
  that do those things on the host boundary (a container or a microVM is refused `Unsupported`),
  holding everything unless made to hold less, 1000 runs at once, 10,000 outputs unread a run (past
  it, the run is killed), keeping pools as names alone, none holding a host, one at most for each run
  it may hold (past them, a keep is refused `Full`), and volumes as names alone too, none holding a
  file, one at most for each run it may hold (past them, a launch making one is refused `Full`), and served folders
  answered by a built-in program (`served <place>`) with their source and mode as given.
- **Used by:** every isolated harness kiln launches (step 17), and its CI legs once CP-T7.1 lands
  them.
- **Passed by:** the simulator, every clause, holding everything and holding nothing; `host`
  (`kiln::sandbox::host`, on Unix); the microVMs' when their implementation lands on a machine that
  runs them.

Methods: `launch`, `boundaries`, `holds`, `keep`, `let_go`, `pools`, `volumes`, `clear_volume`.

A launch gives a `Run`: stdin given to it in order, what it says (its output, then its end, once),
signals (refused `Unsupported` where its boundary delivers none), and a kill (its end, unless it had
one, is `Killed`). It says where its boundary holds it, the same each time it's asked: its
boundary's own name for it (`id`: a microVM's, as its runtime names it; none for a process of the
machine's, which its pid names), and the agent-control link it is driven over into its boundary, as
each end says its TLS 1.3 handshake negotiated (`link`: a microVM's Shards agent control, kiln plan
01a1cd8e862e7169a074db3d5fa33f3d step 11, the controller's word and the endpoint's own report, and
the lanes its controller was granted on it, by Shards' names, its stdio's among them where they ride
it). A link is awaited: it's said once it's made, none at once for a process of the machine's, whose
stdio are its pipes, and none where its link ends before it's made.

A run's network and folders change while it runs (`change`; kiln plan 01a1dd2e…, P6b.4, through Hex's
wire calls for Shards' P6b.1 and P6b.2): a host port published to a member's port and unpublished,
egress granted to a member toward a host and port and revoked, a member connected to a named network
shared with other runs and its grant there taken back, a machine's folder plugged in for members,
read-only or writable, its files run from it or not (`exec`; where not, each member's mount of it is
`noexec`, Shards' D279), and unplugged. Every one names who, to whom, which ports and which way
(default deny). A connection (Shards' D285) grants nothing but its grant (`NetworkGrant`): the
member's name on the network (a host's name, one member's there, as its peers name it), its peer (a
member of another run on it, by its name there, which outlasts that run's restarts as its `id`
doesn't), its ports (TCP or UDP, a range) and which way a flow opens (`Out`, toward its peer; `In`,
from it); a flow between two runs' members is where the grants of both its ends take it, and its
replies come back by its state. Taking a grant back resets the flows it let open, and the member
leaves the network with its last grant there. A connection whose grant names no host's name or peer,
itself as its peer, port 0 or its ports out of order is refused `Invalid`. A change after its end is
refused `Ended`; a boundary that takes none live refuses one `Unsupported`, and its run goes on.

A run's member is swapped for another in its boundary (`swap`; kiln plan 01a1dd2e…, P6c.5, through
Shards' P6c.1 component attached by Hex's P6c.2): its member ends as its input ends, the other starts in
its place with what its launch gives it, and the run it gives is the other's, its boundary the same
(the same `id`); the one swapped out says its end, which ends nothing more of its boundary, and swaps no
more. A boundary that swaps none refuses one `Unsupported`, and its run goes on.

A component is an image's AGENT, HARNESS or MCP install built alone from its pinned source (kiln plan 01a1dd2e…,
P6c.3, through Hex's P6c.2 for Shards' P6c.1): its kind, its source as an Agentfile's `FROM` writes it, and its pin
(`checksum`, `version_id`) where its source isn't pinned in itself. A launch lays components over its image's own, each
at its member's directory (`components`: those a person swapped into its session while it ran before, and the one a
`swap` of its member gives it), and a run takes one swapped in at a member's directory (`Swap`) and its image's own given
back (`Restore`) while it runs, that member alone started again with it at once. A boundary that holds no components
refuses both `Unsupported`, and its run goes on.

A run is paused where it is and resumed (`pause`; kiln plan 01a1dd2e…, P5.5c, through Hex's P5.5b for Shards'
D267): paused, its boundary runs none of it (a microVM's guest runs no CPU) and keeps its stdio and connections until
it's resumed. A pause after its end is refused `Ended`; a boundary that pauses none refuses one `Unsupported`, and its
run goes on as it was.

Methods of Run: `stdin`, `close_stdin`, `next`, `signal`, `kill`, `id`, `link`, `change`, `swap`, `pause`.

- **SANDBOX-1** what a run writes reaches its stdout in order, then its end, then nothing
- **SANDBOX-2** stdin reaches the program in order, and closing it is the end of its input
- **SANDBOX-3** a run's stderr and exit code are said as they are, and its end comes once, last
- **SANDBOX-4** a run killed ends Killed, and takes no more input
- **SANDBOX-5** a run over its memory limit is ended OverLimit(Memory); under it, it runs to its end; a sandbox that holds no memory limit refuses one Unsupported, and runs a launch without one
- **SANDBOX-6** a run refused processes past its process limit, that then fails, ends OverLimit(Processes); under it, it runs to its end; a sandbox that holds no process limit refuses one Unsupported, and runs a launch without one
- **SANDBOX-7** a run reaches only the hosts it's granted, none when granted none, and a host when granted any; a sandbox refuses Unsupported the grants it doesn't hold
- **SANDBOX-8** a launch of a program that doesn't exist is refused NoSuchProgram
- **SANDBOX-9** a run works in the folder it's given
- **SANDBOX-10** cpu and io weights outside cgroup v2's 1 to 10,000 are refused Invalid; at its ends a run goes ahead where the sandbox holds weights, and is refused Unsupported where it doesn't
- **SANDBOX-11** a run sent a signal to end ends, its end said once, and a signal after its end is refused Ended; a sandbox that delivers no signals refuses one Unsupported, and its run goes on
- **SANDBOX-12** a run on the host has no id of a boundary's and no link, and a run says the same id and link after its end as before
- **SANDBOX-13** a run's credential, granted by reference toward a host its egress reaches, is filled in toward that host alone: never toward another host it reaches, for a credential it isn't granted, or for a run granted none; a grant toward a host its egress doesn't reach, an address, a host with a port or no host, or by a reference no store names, is refused Invalid; a sandbox that fills in no credentials refuses them Unsupported
- **SANDBOX-14** a run takes a change to its network or folders while it runs, a member connected to a network and its grant there taken back among them; a connection whose grant names no host's name or peer, itself as its peer, port 0 or its ports out of order is refused Invalid; a change after its end is refused Ended; a sandbox that takes no change live refuses one Unsupported, and its run goes on
- **SANDBOX-15** a run's member swapped for another in its boundary ends, its end said once, and the run it gives runs the other in the same boundary; one swapped out swaps no more; a sandbox that swaps none refuses one Unsupported, and its run goes on
- **SANDBOX-16** a launch's components are laid for it, and a run takes a component swapped in and its image's own given back while it runs, and one after its end is refused Ended; a sandbox that holds no components refuses both Unsupported, and its run goes on
- **SANDBOX-17** a sandbox keeps a warm pool it's asked to keep, once however often it's asked, and lists it until it's let go; a pool it doesn't keep is let go already; a sandbox that keeps no pools refuses one Unsupported, and lists none
- **SANDBOX-18** a launch's volume is made where its store has none and held by its run: listed with its bound, refused Volume(Bound) to a launch asking another bound while the run holds it, kept past the run, and cleared only once no run holds it, a clearing refused Volume(InUse) while one does and Volume(Unknown) once it's gone; a sandbox that keeps no volumes refuses one Unsupported, and lists and clears none
- **SANDBOX-19** a folder another server serves a run is that server's at its place, its source's, writable or read-only as given; one with no source, at a relative place or at another's place is refused Invalid; a sandbox that holds none refuses one Unsupported

## Placement

Where work runs, by the resources it needs and the labels it asks for. A placement never
over-commits a node; one that can't be made is refused with why, in words; releasing frees exactly
what was placed.

- **Implementations:** Hex (CP-T7.1, with priorities, quotas and fair share);
  `kiln_seams::placement::SimPlacement`: on the node with the most memory free, then by name, a
  million placements.
- **Used by:** builds that can't starve a machine, and microVM CI legs (CP-T7.1).
- **Passed by:** the simulator, every clause; kiln's headroom rule (`kiln_ci::sched::place`, the
  engine's and the v1 dispatcher's, docs/runners.md §5), every clause, its target all of a node;
  Hex, when CP-T7.1 lands it. Every case runs on the same two nodes
  (`kiln_seams::placement::conformance_nodes`).

Methods: `place`, `release`, `nodes`.

- **PLACEMENT-1** work placed is on a node whose use grows by what it needs
- **PLACEMENT-2** no node is ever over-committed: work that doesn't fit is refused Unplaceable, saying why
- **PLACEMENT-3** releasing frees exactly what was placed; releasing what isn't placed is fine
- **PLACEMENT-4** the same id placed again is where it is, and uses nothing more
- **PLACEMENT-5** work goes only on nodes with the labels it asks for; none with them, it's refused
- **PLACEMENT-6** a refusal's why names what's short
- **PLACEMENT-7** small work fills the cluster exactly to its capacity, and is placed again once some is released

## Capacity

A machine's capacity keeper, as kiln's runner holds room through it (Hex's
`docs/design/capacity-view.md`; kiln plan `01a1cd8e862e7169a074db3d5fa33f3d`, step 13): links to the
keeper, each a connection to its port on which the holder's words go in order and the keeper's
answers come back in that order, with the hints it owes the link between them (CV9). The words are
Hex's (`hex_api::capacity::{ToKeeper, ToHolder}`), and the order of a holder's words is Hex's holder
core's, which kiln-ci's `place::holder` drives (docs/lb.md, "A machine's keeper").

- **Implementations:** Hex's keeper on its node, reached over QUIC on its `CAPACITY_PORT` (kiln's
  `capacity::Quic`, through `hex_quic`); `kiln_seams::capacity::SimCapacity`: Hex's own keeper over
  records in memory (`hex_api::capacity::sim::SimView`) behind links in memory, its bounds its
  keeper's (CV8): two links for each holder it serves (one, and the one replacing it), and on each
  the answers to as many words as one holder may leave unheard (a reserve and two releases for each
  reservation it may hold, and its hello and its sync), the hints between them coalesced; past
  either, `Full`.
- **Used by:** kiln's runner, where its configuration names its machine's keeper (`[capacity]`).
- **Passed by:** the simulator, every clause, and the keeper it holds Hex's own keeper suite
  (`hex_api::capacity::conformance`, HEX-CV-1 on); kiln's link to Hex's keeper over QUIC, on two
  machines (owed).

Methods: `link`.

A link carries words both ways until it ends; dropped, it ends, and the keeper hears its holder is
away, what that holds staying held (CV5).

Methods of Link: `say`, `hear`.

- **CAPACITY-1** a hello on a new link is welcomed under its epoch, with the machine's room and what is held there
- **CAPACITY-2** a link's words are answered on it in the order said: a sync, a reserve and a release said together are synced, granted and released in turn
- **CAPACITY-3** what a holder holds outlives its link: the next link is welcomed with it held, and its sync listing it is answered agreeing
- **CAPACITY-4** a word under another link's session is closed Session, and the other link's session goes on
- **CAPACITY-5** a reserve past the room is refused Room with the view, and one asking a GPU by count Devices
- **CAPACITY-6** another holder's reserve owes a synced link a hint with the view as it is
- **CAPACITY-7** a hello under an older epoch than its holder's newest is closed OlderEpoch, naming the newest

## HarnessPort

kiln's agents as the code that drives them sees them: who they are, what their harness takes (its
command catalog), and commands to them. Generic over kiln's types: an agent is kiln's
`harness::session::Info`, a command its `harness::model::Command`.

- **Implementations:** kiln's harness registry (`harness/port.rs`: the hub's own sessions and every
  runner's); `kiln_seams::harness::SimHarness`, which keeps agents in memory and records each
  command it's handed, stamped by its clock: 100,000 agents, what the 100,000 closed last were
  sent, and 100,000 commands an agent (past it, refused `Full`). An older closed agent's
  deliveries go, and `forgotten()` counts them; it keeps nothing for an agent it doesn't know (a
  catalog, a machine away).
- **Used by:** the goal driver and keep-going (`goals/mod.rs`, `goals/keep.rs`); the inbox and the
  dispatcher of sends (CP-T3.2, CP-T3.3).
- **Passed by:** the simulator, every clause; kiln's registry, every clause (`harness/port.rs`'s
  test, each clause on a hub of its own). A message reaches an agent when its inbox takes it
  (CP-T3.2: once, whatever retried it); what reached one is what its inbox took, in order.

Methods: `agents`, `agent`, `catalog`, `send`, `send_status`.

`send_status` marks an explicitly replaceable status stream. Implementations that support durable
replacement retain every accepted original in history; other implementations deliver each original
normally. `Retained` means durable sender custody, while `Delivered` means the receiver has it.
An explicit `Cancelled` outcome preserves the original in history without claiming consumption.

- **HARNESS-1** an open agent is listed once by agents() and found by agent(id); one never opened is neither
- **HARNESS-2** a command to an agent the port doesn't know is refused NoSession
- **HARNESS-3** commands delivered to an agent reach it in the order they were sent, each once
- **HARNESS-4** a closed agent is no longer known, and a command to it is refused NoSession
- **HARNESS-5** what's sent to one agent never reaches another

## Forge

What a git host does with changes (docs/ci.md W26-R20), for Review in Ship: stacks, the host's
queue, updating a stale change, batched reviews, merging, what the host verified of a change's
commits' signatures (W27-R03), and what a repository has of each (`abilities`). Theirs where a
host has it, kiln's where it doesn't: a host lacking one refuses it `Unsupported`, naming what kiln
does instead, and one that verifies no signatures says each commit's is `Unknown`, and why.

| | GitHub | GitLab | Bitbucket |
|---|---|---|---|
| Stacks | the Stacks API; merged bottom-up only, in the background, with a linear history | stacked merge requests: one author, 20 at most; each merges into the one below, the next retargeted | none: kiln chains pull requests by their bases and holds their order with a commit status |
| Queue | its merge queue, where the repository has one (a change taken out takes those stacked above it) | merge trains (Premium), into the default branch | none: kiln's merge queue (W28) |
| Updating | update-branch against an expected head (the base merged in) | its rebase, in the background | none: kiln replays the change and pushes it with a lease |
| Any host | a commit kiln replayed, pushed with a lease on the expected head | | |
| Batched review | its pending review | its draft notes | held by kiln, then posted together |
| Merging | in the background, polled (`merge_result`), cancelled if the head moved | at once, against an expected head | at once, against an expected head |
| Signatures | each commit's `verification` on the pull request's commits, kept from the push on | each commit's signature, asked of it (none: unsigned) | none: each commit `Unknown` |

Reads are conditional: a read with the ETag of a change, or of the open changes, that hasn't
changed is `NotModified` and costs no request, as GitHub's 304s don't count. Every other request
counts against the host's rate limit, and past it requests are refused `RateLimited` with when it
resets, never dropped.

- **Implementations:** githost (`kiln::githost::forge`: kiln's GitHub App, GitLab and Bitbucket,
  over their REST APIs, every read conditional, the limit read from each host's rate-limit
  headers); `kiln_seams::forge::SimForge` (`github()`, `gitlab()`, `bitbucket()`): each host
  simulated in memory, deterministic, keeping its rules (GitLab's stacks detected from target
  branches, as GitLab detects them), with a commit graph per repository so
  staleness, linear history, rebases and leases are real. Its bounds: 10,000 changes and 100,000
  commits a repository, 1000 drafts a change, the last 10,000 background merges (an older one's
  id reads `NotFound`, as GitHub forgets a result after 24 hours), comments to 64 KiB, titles to
  256 bytes (past each, refused `Full` or `Invalid`); GitLab's 20 merge requests a stack at most;
  rate limits of GitHub 5000 requests an hour, GitLab 7200, Bitbucket 1000 (a GitHub App
  installation's, Self-Managed GitLab's default once on, Bitbucket Cloud's), on the simulator's
  own clock (`advance`). Bitbucket's drafts are kiln's to hold and cost the host nothing.
  `verifications` reads a change's first 250 commits (GitHub lists no more of a pull request's).
  A simulated commit is unsigned until `sign` signs it: by a key the host has as the signer's
  (verified on GitHub and GitLab, as each says it), or by one it hasn't (unverified).
- **Used by:** Review in Ship (docs/ci.md W26): keeping changes fresh (R16), landing through a
  host's own queue where a repository has one (R19), batched reviews (R07, R08), and the hosts'
  mirror of pull requests, which keeps what each host verified of each commit (W27-R03) in
  `verifications`' terms, read from the same shapes.
- **Passed by:** each simulator (GitHub's, GitLab's, Bitbucket's), every clause; githost against
  each simulator, served in its host's REST shape, every clause. The suite's fixture gives the
  host's git side too (pushes, the queue's checks, the clock), as the simulator the implementation
  reaches.

Methods: `abilities`, `open`, `change`, `changes`, `update`, `stack`, `stack_add`, `stack_of`, `unstack`, `merge`, `merge_result`, `enqueue`, `dequeue`, `queued`, `draft`, `drafts`, `publish`, `comments`, `rate`, `verifications`.

- **FORGE-1** abilities say what the repository has of stacks, a queue, updating, batched reviews and merging, as its host has them, its queue only while it's on
- **FORGE-2** a change opened is read back with its author, branches and head; one never opened is refused NotFound
- **FORGE-3** a read with the ETag of a change, or of the open changes, that hasn't changed is NotModified and costs no request; once it changes the read gives it, with a new ETag
- **FORGE-4** a stale change updated the host's own way at its expected head comes to have its base's head, at once or once the host is done; at another head it's refused Moved and nothing moves; a host with no way of its own refuses Unsupported
- **FORGE-5** a replayed commit is pushed to a change's branch only with a lease on its expected head: at another head it's refused Moved and the branch stays
- **FORGE-6** a host with stacks makes one of changes bottom to top, each based on the head of the one below, each saying its place; a change that doesn't chain, or is in a stack already, is refused Invalid
- **FORGE-7** a host that bounds its stacks takes a stack of its most, and refuses StackLimit a change past it or by another author than the stack's
- **FORGE-8** a host without stacks refuses them Unsupported, naming what kiln does instead
- **FORGE-9** a host that merges stacks bottom-up merges a change with every unmerged change below it, bottom first, onto the trunk in a linear history, and leaves those above it open on the trunk
- **FORGE-10** a host that retargets merges a stack's bottom change into the trunk and retargets the next onto the trunk
- **FORGE-11** a bottom-up stack whose history isn't linear isn't merged (refused NotLinear, or failing once polled) until it's updated
- **FORGE-12** a merge of a change whose head isn't the one expected is refused Moved, or fails once polled, and nothing merges; at its head it ends merged, at once or once polled
- **FORGE-13** a repository's queue on its host lands changes in the order they were queued, each at its expected head; where it has none, queueing is refused Unsupported, naming kiln's queue
- **FORGE-14** taking a change out of its host's queue takes out the changes stacked above it too, and leaves the rest queued
- **FORGE-15** a batched review's comments are seen only by their author until published, then all appear together, with its verdict
- **FORGE-16** every request but a read answered NotModified counts against the host's rate limit; past it requests are refused RateLimited, saying when it resets, nothing is done, and they go again once it has
- **FORGE-17** a merged change refuses updates, merges, queueing, stacking and drafts: Closed
- **FORGE-18** bad requests are refused Invalid and change nothing: a branch that isn't there, a change into itself or from a branch with one open, a blank title, a blank or long comment, an empty stack
- **FORGE-19** unstacking takes a stack's unmerged changes out of it, leaving those queued in place, and dissolves it once none are left; a host that can't refuses Unsupported
- **FORGE-20** a change's commits are read oldest first with what the host verified of each signature, and why: one by a key the host has as its signer's Verified, naming them; one by a key it hasn't Unverified; one unsigned Unsigned; a host that verifies none (its abilities say) says Unknown of each; a change never opened is refused NotFound

## Search

A tree's files, searched by their text or by the shape of their code, each hit with the definition
it sits in (docs/ci.md W26-R07, the search across a change). A tree is built once, under its id (a
git tree's SHA), searched as often as asked, and forgotten. Text is the query's words, as written
when they hold a capital and in any case when they don't, or the regex between its slashes; code is
an ast-grep pattern (`$A` one node, `$$$` any run of them) matched in each language the tree's
files are in, or one by name. A hit is the line a match starts on: its file, line, column, last
line and text, and the innermost definition holding it, by name and kind.

- **Implementations:** vorpal (`kiln_search::VorpalSearch`, vendored at `vendor/vorpal`: an index
  per tree in a folder of the server's cache, the files, each one's definitions by vorpal's outline
  and its trigrams in vorpal's trigram store, which prunes what a query reads; code by vorpal's
  pattern engine, on the tree-sitter grammars kiln takes, Markdown, which reads any text as prose,
  only when a query names it); `kiln_seams::search::SimSearch`, which
  keeps trees in memory and reads definitions and patterns line by line, holding 64 trees (past
  them, building another forgets the one searched least recently).
- **Used by:** a change's search (`crates/kiln/src/ci/search.rs`): a kiln diff's version, and a
  host's pull request at its mirrored head.
- **Passed by:** the simulator and vorpal, every clause (`crates/kiln-search`'s test).
- **Bounds:** tree ids 1 to 128 bytes; files to 1 MiB (a bigger one is left out, as a binary one
  is); 200,000 files and 512 MiB a tree; queries to 1000 bytes; 1000 hits a search, the total
  counting the rest; 500 characters of a hit's line.

Methods: `build`, `built`, `search`, `forget`.

- **SEARCH-1** a built tree is searched by its words: each hit is a line holding them, with its file, line, column and text, by path then line
- **SEARCH-2** each hit names the innermost definition it sits in, by name and kind, and a line in none names none
- **SEARCH-3** words with a capital match as written, words without one in any case, and a query between slashes is a regex
- **SEARCH-4** a code pattern finds each place of its shape, never a definition's own name, each with the definition it sits in
- **SEARCH-5** a query nothing answers finds nothing, and isn't refused
- **SEARCH-6** an empty or long query, a regex or a pattern that doesn't parse, or a language no one knows is refused BadQuery, saying why; a limit of 0 is refused
- **SEARCH-7** hits past the limit are left out, and the total counts them
- **SEARCH-8** a tree not built is refused NotBuilt; a forgotten tree reads as never built, and forgetting it again is fine
- **SEARCH-9** trees are apart: one path in two trees answers from each tree's own files
- **SEARCH-10** a binary file, one that isn't UTF-8, or one past the bound is left out and counted as skipped
- **SEARCH-11** building a tree already built keeps it as it was built
- **SEARCH-12** past its bound of trees, building another forgets the one searched least recently
- **SEARCH-13** a code pattern given a language, by name or alias, searches only that language's files

## Sigstore

An outside Fulcio and Rekor (docs/ci.md W18-R02, W27-R12). Fulcio certifies a key for whoever an
identity token names, the key's holder proving it has it by signing the token's subject; Rekor logs
entries, numbered in the order they come, promises each (its signed entry timestamp), proves each
is in its tree, and gives each back by its number.

- **Implementations:** kiln's clients of the Fulcio and Rekor `[ci.attest]` names: Rekor's v1 API
  (`kiln::ci::signing::Remote`: Fulcio's `/api/v2/signingCert`, Rekor's `/api/v1/log/entries`), or
  with `rekor_api = "v2"` Rekor v2's (`kiln::ci::signing::RemoteV2`, rekor-tiles: an entry logged at
  `/api/v2/log/entries`, hashedrekord the one kind it takes, read back from its tiles under
  `/api/v2` and proven against its checkpoint; it promises nothing, its checkpoints and proofs are
  what hold it);
  `kiln_seams::sigstore::SimSigstore`, which certifies with a CA of its own and logs in an RFC 6962
  tree of its own, its promises and checkpoints signed with a key of its own:
  `SimSigstore::trusted_root` is Sigstore's trust in it, so kiln's verifier verifies what it signs.
  Its keys come from a seed; its certificates are for code signing and valid ten minutes; its log
  holds 100,000 entries (past it, refused `Full`), each request a second after the last from the
  start it's given.
- **Used by:** kiln's keyless signing (`[ci.attest] signing = "keyless"`, `ci/signing.rs`), and the
  trail's anchors: each checkpoint the server signs, logged as a hashedrekord entry where
  `[ci.attest] rekor_url` names a Rekor (`trail.rs`, docs/ci.md W27-R09).
- **Passed by:** the simulator, every clause; kiln's clients, every clause, over Fulcio's and
  Rekor's HTTP APIs (v1, and v2's with its tiles) against an HTTP front of the simulator
  (`ci::signing`'s tests). Where a log takes hashedrekord entries alone (v2), the clauses log those,
  and SIGSTORE-7 asks no promise of a log that makes none (`SigstoreFixture::kinds`, `promises`). Not yet against
  a real Fulcio and Rekor (one deployed in kiln's cluster, W18-R02).

Methods: `certify`, `log`, `entry`.

- **SIGSTORE-1** a key with a token it takes is certified: a chain of PEM certificates, the key's first (for code signing, naming the token's issuer), then what issued it
- **SIGSTORE-2** a token that isn't one is refused Unauthorized; a key that isn't one, or a proof that isn't the key's, is refused Invalid, naming which
- **SIGSTORE-3** an entry logged is found again at its index, with the same uuid, body and time
- **SIGSTORE-4** entries are numbered in the order they're logged, and their times never go back
- **SIGSTORE-5** the same entry logged twice is refused Conflict, naming where it is
- **SIGSTORE-6** an index never logged is refused NotFound
- **SIGSTORE-7** an entry comes with the proof of its inclusion: its index in a tree of more entries than that, the hashes leading from it to the tree's root, and a checkpoint of that tree; and with the log's promise, where the log promises
- **SIGSTORE-8** an entry whose signature isn't its verifier's is refused Invalid, naming the entry
- **SIGSTORE-9** a hashedrekord entry (a SHA-256, and its key's signature over it) is logged and found again, keeping its hash; one whose signature is over another hash is refused Invalid, naming the entry

## DependencySources

Dependency source facts for locks (docs/ci.md W29-R23, R26): stable repository identity, a ref's
peeled commit, ancestry from a captured revision, a file at a selected commit, OCI manifest
bytes and the exact location and SHA-256 of a runtime archive. The adapter keeps credentials
private; none enters a request, answer or refusal. Resolving may refresh a private mirror;
it never writes to a host, announces a release or queues an update draft. Panes keep reading
their existing cached facts without fetching. A cached resolution says `fresh = false` and
cannot establish what an upstream ref names now. Missing or shallow history proves nothing.
Qualified refs are exact: a tag whose name looks like a qualified branch or tag cannot
substitute its history for that requested ref (W29-R23/R24).
A full commit SHA names that object, even if a tag has the same spelling.
Runtime requests can name an exact version; a newer default does not replace that version's
archive metadata (W29-R24). Code comparisons return complete changed file contents and modes
between captured commits of the same repository identity, including binary files, symlinks
and gitlinks. Diff drivers and text conversion cannot alter these facts. A comparison supplies
evidence for a review; it never grants approval or makes either commit executable (W29-R25).
The tags at a commit come from the same view as the revision they're asked of, in byte order:
a full-commit pin records the first of them as `gh actions-lock` does (W29-R23).

- **Implementations:** `kiln_seams::dependencies::SimDependencySources`, deterministic and in
  memory; kiln's git, host, OCI and runtime adapter (`ci::dependency_sources`).
- **Used by:** dependency lock preflight and explicit regeneration (W29-R23); acceptance policy
  remains pure code in kiln-ci.
- **Passed by:** the simulator's shared contract. The real adapter runs the same contract on
  isolated git repositories and HTTP fixtures in its tests.
- **Bounds:** names to 256 bytes; paths and URLs to 4096 bytes; files to 1 MiB; manifests to 4 MiB.
  A complete code difference has at most 4096 changed files and 4 MiB of paths and file bytes;
  overflow is refused, never truncated. Git diagnostics are drained separately and discarded.
  The simulator keeps 256 repositories, each with at most 4096 commits, 4096 files and 1024 refs,
  16 parents per commit, 64 MiB of repository file bytes across repositories; 256 manifests and
  runtime archives each, with at most 64 MiB of manifest bytes. Insertion past a table or byte
  bound is refused atomically as `Full`. A read past its byte bound is refused `TooLarge`.
  `tags_at` gives the first 1024 tags at a commit, in byte order.
  Runtime metadata is read with the existing downloader's bounds (at most 16 MiB); archive
  bytes are downloaded and checked later by the runner. No archive bytes cross this seam.
  The real adapter keeps an identity record beside its mirror, at most 8 KiB, bound to the
  actual source's host and repository. Changing a source mapping cannot borrow that identity.

Methods: `resolve`, `contains`, `file`, `manifest`, `runtime`, `compare`, `tags_at`.

- **DEPENDENCIES-1** a ref resolves to its source identity and peeled commit, retaining the request and qualified ref; HEAD names its default branch
- **DEPENDENCIES-2** moving a tag changes a new resolution, while a captured revision keeps its commit, history and file bytes
- **DEPENDENCIES-3** history means ancestry from the captured commit in that source; an unrelated object is not proof, and an unknown object is refused Missing
- **DEPENDENCIES-4** a file is read at the selected commit within captured history; outside history is refused NotReachable, a missing file Missing, and traversal Invalid
- **DEPENDENCIES-5** a file over the byte bound is refused TooLarge before its bytes are copied into an answer
- **DEPENDENCIES-6** a changed repository identity refuses the old revision as IdentityChanged, even when its name and commit remain
- **DEPENDENCIES-7** an unreachable upstream can answer from a prior mirror, explicitly marked not fresh, preserving its identity and bytes
- **DEPENDENCIES-8** an unreachable source without a prior mirror is refused Unavailable
- **DEPENDENCIES-9** access denial refuses cached resolutions and files as Denied
- **DEPENDENCIES-10** a manifest is bound to its bytes and requested digest, and runtime metadata names an immutable archive and SHA-256; credentials and unsupported runtimes are refused
- **DEPENDENCIES-11** repository URLs and git revision expressions are refused Invalid, and a missing ref is refused Missing
- **DEPENDENCIES-12** code comparisons retain both captured identities and commits, include complete changed file bytes and modes within their bounds, and obey source access without accepting a pin
- **DEPENDENCIES-13** the tags at a commit are its source's qualified tags pointing at it, in byte order; an untagged commit has none, a moved tag is found at its new commit, and an unknown commit is refused Missing

## CiProvider

What a CI provider does across all 18 UI-driven CI operations (AD-4, CI-W1-A; docs/ci.md W23):
workflows (list, enable and disable), `workflow_dispatch` returning an immediate `DispatchedRun`
(GitHub REST API `2026-03-10` `200 OK` shape), `repository_dispatch`, runs (filtered list and read),
jobs carrying both `job_key` and `external_id` with steps, parsed per-step job logs with ISO
timestamps and live running step status, cancel and force-cancel, rerun (all, failed, or single job
with `enable_debug_logging`), artifacts (active listing omitting expired artifacts, bounded chunked
streaming download via `ArtifactStream`, delete), caches (filtered list, aggregate usage, delete),
pending deployment reviews, normalized environments for `/board` and `/:name` (protection rules,
reviewers, wait timer, latest deployment), and repository or environment secrets (pre-sealed base64
ciphertext and `key_id` only — plaintext never crosses the seam) and variables.

Reads that take `IfNoneMatch` answer `Conditional::NotModified` (HTTP 304) when unchanged and cost
nothing against the provider's rate limit; counted requests past the budget are refused
`RateLimited` with `retry_after_ms`, never dropped. Missing permissions are refused
`PermissionDenied` naming the required scope (`actions:read`, `actions:write`, `deployments:write`,
`environments:read`, `secrets:read`, `secrets:write`, `actions_variables:read`,
`actions_variables:write`). Credentials remain private inside the provider implementation.

- **Implementations:** `kiln_seams::ci_provider::SimCiProvider`, deterministic, in memory, and
  strictly bounded, with clock control and fault-injection hooks (rate limits, permission denials,
  ETag 304, conflicts, unavailable, unsupported, and mid-stream artifact read failures); kiln's
  GitHub Actions REST API `2026-03-10` adapter (`ci::providers::github_actions`, CI-W2-A) and
  sibling provider adapters.
- **Used by:** kiln's per-project federated CI provider layer (`ci::providers`, `ci::runs_api`,
  `ci::workflows`, `ci::environments`, `ci::secrets`, `ci::retry`, `ci::api`), serving the UI
  without provider-specific UI branching.
- **Passed by:** the simulator, every clause; production provider adapters run the same suite
  against isolated HTTP fixtures.
- **Bounds:** names to 256 bytes; values to 64 KiB; sealed secret payloads to 65,600 bytes (a full
  48 KiB LibSodium `crypto_box_seal` ciphertext in base64); 100 items a page (limit 0 refused
  `Invalid`, limits above 100 clamped); artifact chunks to 1 MiB (never buffering a multi-GiB
  archive in RAM); job logs to 64 MiB (truncated cleanly on a UTF-8 line boundary). The simulator
  defaults to 5000 requests an hour and holds at most 256 repositories, 256 workflows, 10,000 runs,
  1000 jobs a run, 64 MiB of job log bytes across repositories, 1000 artifacts, 64 MiB of artifact
  bytes across repositories, 1000 caches, 256 environments (and 256 pending deployments a run),
  1000 secrets and 1000 variables a scope, 1000 repository dispatches, and 256 queued faults;
  overflow is refused `Full`. Pending deployment listings and reviews accept an optional signed-in
  `actor` so adapters can select that person's OAuth/PAT token without per-caller provider
  instances; `get_job_logs` accepts an optional `run_id` alongside `job_id` for providers that
  scope logs by run.

Methods: `list_workflows`, `set_workflow_enabled`, `workflow_dispatch`, `repository_dispatch`, `list_runs`, `get_run`, `list_jobs`, `get_job_logs`, `cancel_run`, `rerun`, `list_artifacts`, `download_artifact`, `delete_artifact`, `list_caches`, `cache_usage`, `delete_cache`, `list_pending_deployments`, `review_pending_deployment`, `list_environments`, `get_environment`, `get_secrets_public_key`, `list_secrets`, `upsert_secret`, `delete_secret`, `list_variables`, `upsert_variable`, `delete_variable`.

An artifact download hands out an `ArtifactStream`, yielding bounded chunks up to `CHUNK_MAX` until
EOF (`Ok(None)`), refusing a chunk size of 0 `Invalid`.

Methods of ArtifactStream: `size_hint`, `content_type`, `next_chunk`.

- **CIPROVIDER-1** list_workflows lists a repository's workflows with ETag conditional reads (NotModified costs no request) and cursor pagination to exhaustion; a limit of 0 is refused Invalid
- **CIPROVIDER-2** set_workflow_enabled disables and re-enables a workflow idempotently, updates its state and invalidates the workflows ETag; an unknown workflow is refused NotFound
- **CIPROVIDER-3** workflow_dispatch returns an immediate DispatchedRun with external_id, url and html_url whose queued run is readable at once; dispatching a disabled workflow is refused Conflict
- **CIPROVIDER-4** repository_dispatch records a custom event type and JSON payload for the repository, and refuses blank event types or oversized payloads Invalid or TooLarge
- **CIPROVIDER-5** list_runs filters by workflow, branch, event and status, paginates with cursors to exhaustion, and answers NotModified for a matching ETag without counting against the rate limit
- **CIPROVIDER-6** get_run reads a run by external id with conditional ETag support, and refuses an unknown run NotFound
- **CIPROVIDER-7** list_jobs returns a run's jobs with job_key, external_id and steps with status, conclusion and timestamps, paged and conditional by ETag
- **CIPROVIDER-8** get_job_logs parses per-step log slices with ISO timestamps, preserves running step status for in-progress jobs, and filters to a single step when asked
- **CIPROVIDER-9** cancel_run cancels active runs idempotently across concurrent cancels, force-cancels runs stuck cancelling, and refuses Conflict on already-succeeded runs
- **CIPROVIDER-10** rerun supports All, Failed and single Job scopes with enable_debug_logging, coalesces concurrent reruns idempotently, and refuses Conflict on an active first attempt
- **CIPROVIDER-11** list_artifacts, download_artifact and delete_artifact omit expired artifacts, stream artifact bytes in bounded chunks up to CHUNK_MAX without buffering the whole archive, and remove deleted artifacts
- **CIPROVIDER-12** list_caches, cache_usage and delete_cache filter caches by key prefix and ref, track active count and byte usage with conditional ETags, and update usage when a cache is deleted
- **CIPROVIDER-13** list_pending_deployments and review_pending_deployment expose pending gates, approve or reject named environment ids with a comment, and refuse PermissionDenied when the caller cannot approve
- **CIPROVIDER-14** list_environments and get_environment return normalized environments with protection rules, reviewers, wait timer and latest deployment, paged and conditional by ETag
- **CIPROVIDER-15** get_secrets_public_key, list_secrets, upsert_secret and delete_secret operate on repository and environment scopes using pre-sealed base64 payloads and key_id only, never exposing values
- **CIPROVIDER-16** list_variables, upsert_variable and delete_variable create, update, list with ETag and pagination, and delete variables across repository and environment scopes without cross-scope leakage
- **CIPROVIDER-17** every counted request consumes rate-limit budget while NotModified does not; past the limit requests are refused RateLimited with retry_after_ms until the window resets
- **CIPROVIDER-18** missing scopes are refused PermissionDenied naming the scope, and injected transient, conflict, unsupported and mid-stream faults surface typed without corrupting state
