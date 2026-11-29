//! The store's schema and statements, as SQL any SQLite-compatible engine runs (Turso on a
//! machine). Migrations go by number: each runs once, in order, recorded in `meta`.

/// The migrations, in order. Never edit one that shipped: add the next.
pub const MIGRATIONS: &[&str] = &[
    // 1: sessions, events, the harness's record.
    "CREATE TABLE IF NOT EXISTS sessions (
        id TEXT PRIMARY KEY,
        info TEXT,
        meta TEXT,
        state TEXT,
        changes TEXT,
        updated_at INTEGER NOT NULL DEFAULT 0,
        closed_at INTEGER
    );
    CREATE TABLE IF NOT EXISTS events (
        session TEXT NOT NULL,
        id TEXT NOT NULL,
        seq INTEGER NOT NULL,
        at INTEGER NOT NULL,
        parent TEXT,
        by TEXT,
        kind TEXT NOT NULL,
        level TEXT,
        tool TEXT,
        status TEXT,
        text TEXT NOT NULL,
        body TEXT NOT NULL,
        PRIMARY KEY (session, id)
    );
    CREATE INDEX IF NOT EXISTS events_by_seq ON events (session, seq);
    CREATE INDEX IF NOT EXISTS events_by_time ON events (at);
    CREATE TABLE IF NOT EXISTS records (
        session TEXT NOT NULL,
        n INTEGER NOT NULL,
        line TEXT NOT NULL,
        PRIMARY KEY (session, n)
    );",
    // 2: revisions (a store numbers its writes; a feed sends what came after a number), epochs
    // (a session's writer), the machine a feed brought a session from, the harness's record by
    // the file it is from, what was dropped (a feed sends that too), and the peers a store takes
    // feeds from. Rows from before get numbers of their own: sessions even, events odd.
    "ALTER TABLE sessions ADD COLUMN epoch INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE sessions ADD COLUMN rev INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE sessions ADD COLUMN machine TEXT;
    ALTER TABLE events ADD COLUMN rev INTEGER NOT NULL DEFAULT 0;
    UPDATE sessions SET rev = rowid * 2;
    UPDATE events SET rev = rowid * 2 + 1;
    CREATE INDEX IF NOT EXISTS sessions_by_rev ON sessions (rev);
    CREATE INDEX IF NOT EXISTS events_by_rev ON events (rev);
    DROP TABLE IF EXISTS records;
    CREATE TABLE records (
        session TEXT NOT NULL,
        source TEXT NOT NULL,
        n INTEGER NOT NULL,
        line_end INTEGER NOT NULL,
        line TEXT NOT NULL,
        rev INTEGER NOT NULL,
        PRIMARY KEY (session, source, n)
    );
    CREATE INDEX records_by_rev ON records (rev);
    CREATE TABLE drops (
        rev INTEGER PRIMARY KEY,
        session TEXT NOT NULL,
        what TEXT NOT NULL,
        source TEXT,
        n INTEGER,
        at INTEGER NOT NULL
    );
    CREATE TABLE peers (
        peer TEXT PRIMARY KEY,
        rev INTEGER NOT NULL,
        at INTEGER NOT NULL
    );",
    // 3: the sessions a mirror's copy brought back into this store while it restores from it:
    // the copy fills those in, and leaves alone what the store has from anywhere else.
    "CREATE TABLE IF NOT EXISTS copied (session TEXT PRIMARY KEY);",
    // 4: a subagent's thread, its events by the call that started it ([`EVENTS_OF_PARENT`]): read
    // by an index of their own, however many other events the session has around them.
    "CREATE INDEX IF NOT EXISTS events_by_parent ON events (session, parent, seq);",
    // 5: each session's inbox and journal (`crate::harness::inbox`: the ids of the messages it took, its head and epoch,
    // the messages in its custody), kept here beside its conversation and fed with it (Ada, 2026-11-20): rows by family
    // and key as kiln-seams' `Records` keeps them, the session each is of, its value (NULL: deleted, kept so a feed
    // carries the delete), and the number of the write that last wrote it (one number for every row of one commit).
    "CREATE TABLE IF NOT EXISTS inbox (
        family TEXT NOT NULL,
        key BLOB NOT NULL,
        session TEXT NOT NULL,
        value BLOB,
        rev INTEGER NOT NULL,
        PRIMARY KEY (family, key)
    );
    CREATE INDEX IF NOT EXISTS inbox_by_rev ON inbox (rev);",
    // 6: scale indexes for 10k+ sessions: accelerate unended hydration (`closed_at IS NULL ORDER BY updated_at`)
    // and ended keyset pagination (`closed_at IS NOT NULL ORDER BY closed_at, id`).
    "CREATE INDEX IF NOT EXISTS sessions_closed_updated ON sessions (closed_at, updated_at);
    CREATE INDEX IF NOT EXISTS sessions_closed_id ON sessions (closed_at, id);",
    // 7: CP-T3.2. Local inbox transactions waiting for quorum. Acknowledgment removes the whole
    // session transaction; the ordinary feed's revision alone cannot reproduce overwritten rows.
    "CREATE INDEX inbox_by_session_rev ON inbox(session, rev);
     CREATE TABLE inbox_outbox(session TEXT NOT NULL, rev INTEGER NOT NULL, ord INTEGER NOT NULL,
        family TEXT NOT NULL, key BLOB NOT NULL, value BLOB, epoch INTEGER, row_body BLOB,
        PRIMARY KEY(session, rev, ord));
     CREATE INDEX inbox_outbox_key ON inbox_outbox(session, family, key);
     CREATE TABLE convo_raft_state(session TEXT PRIMARY KEY, applied INTEGER NOT NULL, term INTEGER NOT NULL, complete INTEGER NOT NULL, inbox_epoch INTEGER);
     CREATE TABLE convo_raft_cells(session TEXT NOT NULL, kind TEXT NOT NULL, source BLOB NOT NULL, id BLOB NOT NULL, n INTEGER NOT NULL, body BLOB NOT NULL,
        PRIMARY KEY(session, kind, source, id));
     CREATE INDEX convo_raft_order ON convo_raft_cells(session, kind, source, n, id);",
    // 8: W21-R02. Viewer catch-up seeks the one session on each revision index.
    "CREATE INDEX events_by_session_rev ON events(session, rev);
     CREATE INDEX drops_by_session_rev ON drops(session, rev);",
    // 9: a node upgrading from speculative Tee writes repairs each existing timeline once.
    "ALTER TABLE convo_raft_state ADD COLUMN verify_events INTEGER NOT NULL DEFAULT 1;",
    // 10: events can share a sequence after replacement or rewind. Replicas preserve the
    // original commit order at that sequence so recovery presents the same latest event.
    "ALTER TABLE convo_raft_cells ADD COLUMN ordinal INTEGER NOT NULL DEFAULT 0;
     UPDATE convo_raft_cells SET ordinal=COALESCE((SELECT e.rev FROM events e WHERE e.session=convo_raft_cells.session AND e.id=CAST(convo_raft_cells.id AS TEXT)),0) WHERE kind='event';
     DROP INDEX convo_raft_order;
     CREATE INDEX convo_raft_order ON convo_raft_cells(session,kind,source,n,ordinal,id);",
    // 11: CP-T3.2. Recovery can fence originals against the committed owner even when an
    // older speculative mirror omitted or replaced its visible sessions.machine. Recheck all
    // older working row families once on the next committed ownership change.
    "ALTER TABLE convo_raft_state ADD COLUMN owner TEXT;
     UPDATE convo_raft_state SET owner=(SELECT machine FROM sessions WHERE id=convo_raft_state.session),verify_events=1 WHERE applied>0;",
    // 12: only a database that already possessed its stable ID on upgrade may attest to a
    // pre-charter holder's historical namespace. A reinstalled empty store cannot prove absence.
    "CREATE TABLE convo_name_origin(store_id TEXT PRIMARY KEY NOT NULL);
     INSERT INTO convo_name_origin(store_id) SELECT value FROM meta WHERE key='id' AND value<>'';",
    // 13: the same position can occur on different provisional founders. Bind the
    // committed projection and custody to the exact founding WAL operation.
    "ALTER TABLE convo_raft_state ADD COLUMN genesis BLOB;",
    // 14: each former executor confirms its own durable admission fence independently of
    // the replicated head, which now belongs to the newly elected owner.
    "CREATE TABLE convo_local_owner_fence(session TEXT PRIMARY KEY, epoch INTEGER NOT NULL);",
    // 15: Bugbash #15 monotonic tombstone table for permanently ended conversations so ended
    // conversations can never resurrect across restarts, upgrades, feeds, or Raft replays.
    "CREATE TABLE IF NOT EXISTS closed_sessions (
        id TEXT PRIMARY KEY,
        closed_at INTEGER NOT NULL,
        closed_by TEXT NOT NULL DEFAULT '',
        epoch INTEGER NOT NULL DEFAULT 0,
        rev INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX IF NOT EXISTS closed_sessions_by_rev ON closed_sessions (rev);
    INSERT INTO closed_sessions (id, closed_at, closed_by, epoch, rev)
    SELECT id, closed_at, COALESCE(machine, ''), epoch, rev FROM sessions WHERE closed_at IS NOT NULL
    ON CONFLICT (id) DO UPDATE SET
        closed_at = MIN(closed_sessions.closed_at, excluded.closed_at),
        epoch = MAX(closed_sessions.epoch, excluded.epoch),
        rev = MAX(closed_sessions.rev, excluded.rev);",

];

// Each session's inbox and journal (migration 5): a row as it is now, a deleted one kept empty for the feed.
pub const INBOX_GET: &str = "SELECT value, rev FROM inbox WHERE family = ?1 AND key = ?2";
/// A family's rows from a key on (inclusive: `?2`, the prefix; or past `after`, exclusive, `?3`), before `?4` (none: to
/// the end), deleted ones left out.
pub const INBOX_SCAN: &str = "SELECT key, value, rev FROM inbox WHERE family = ?1 AND key >= ?2 AND (?3 IS NULL OR key > ?3) AND (?4 IS NULL OR key < ?4) AND value IS NOT NULL ORDER BY key LIMIT ?5";
pub const INBOX_PUT: &str = "INSERT INTO inbox (family, key, session, value, rev) VALUES (?1, ?2, ?3, ?4, ?5)
    ON CONFLICT (family, key) DO UPDATE SET session = excluded.session, value = excluded.value, rev = excluded.rev";
pub const INBOX_DELETE: &str = "UPDATE inbox SET value = NULL, rev = ?3 WHERE family = ?1 AND key = ?2 AND value IS NOT NULL";
/// Every inbox row of a session including delete tombstones (`value IS NULL`) so Raft replication
/// removes deleted pending rows on followers instead of leaving delivered messages looking waiting.
pub const INBOX_SESSION_ALL: &str = "SELECT family, key, value FROM inbox WHERE session = ?1 ORDER BY rev ASC";
/// The rows of one commit (its number), as they are now: what a page that cut it short didn't read.
pub const INBOX_AT: &str = "SELECT rev, * FROM inbox WHERE rev = ?1";

/// Where the migrations done so far are counted.
pub const META: &str = "CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)";
pub const SCHEMA_GET: &str = "SELECT value FROM meta WHERE key = 'schema'";
pub const SCHEMA_SET: &str = "INSERT INTO meta (key, value) VALUES ('schema', ?1) ON CONFLICT (key) DO UPDATE SET value = excluded.value";

/// A store's own values: `rev` (the last number it gave a write), `id` (who it is to a peer).
pub const META_GET: &str = "SELECT value FROM meta WHERE key = ?1";
pub const META_SET: &str = "INSERT INTO meta (key, value) VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = excluded.value";
/// The highest number each table gave, for a store opened again.
pub const REV_MAX: &[&str] = &["SELECT MAX(rev) FROM sessions", "SELECT MAX(rev) FROM events", "SELECT MAX(rev) FROM records", "SELECT MAX(rev) FROM drops"];

/// A session's parts: each one given replaces what was kept (NULL: unchanged). Its epoch only
/// rises.
pub const SESSION_UPSERT: &str = "INSERT INTO sessions (id, info, meta, state, changes, updated_at, epoch, rev) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
    ON CONFLICT (id) DO UPDATE SET
        info = COALESCE(excluded.info, sessions.info),
        meta = COALESCE(excluded.meta, sessions.meta),
        state = COALESCE(excluded.state, sessions.state),
        changes = COALESCE(excluded.changes, sessions.changes),
        updated_at = excluded.updated_at,
        epoch = MAX(excluded.epoch, sessions.epoch),
        rev = excluded.rev";
/// Bugbash #15: strictly monotonic close on `sessions` (write-once `closed_at`; creates a
/// minimal closed row if the session row has not been written yet so out-of-order closes stick).
pub const SESSION_CLOSE: &str = "INSERT INTO sessions (id, updated_at, closed_at, epoch, rev) VALUES (?1, ?2, ?2, 0, ?3)
    ON CONFLICT (id) DO UPDATE SET closed_at = COALESCE(sessions.closed_at, excluded.closed_at), rev = excluded.rev";
/// Bugbash #15: strictly monotonic tombstone upsert in `closed_sessions`.
pub const CLOSED_SESSION_UPSERT: &str = "INSERT INTO closed_sessions (id, closed_at, closed_by, epoch, rev) VALUES (?1, ?2, ?3, ?4, ?5)
    ON CONFLICT (id) DO UPDATE SET
        closed_at = MIN(closed_sessions.closed_at, excluded.closed_at),
        closed_by = CASE WHEN closed_sessions.closed_by = '' THEN excluded.closed_by ELSE closed_sessions.closed_by END,
        epoch = MAX(closed_sessions.epoch, excluded.epoch),
        rev = MAX(closed_sessions.rev, excluded.rev)";
pub const CLOSED_SESSION_GET: &str = "SELECT closed_at FROM closed_sessions WHERE id = ?1";
pub const SESSION_GET: &str = "SELECT info, meta, state, changes, updated_at, closed_at FROM sessions WHERE id = ?1";
pub const SESSION_EPOCH: &str = "SELECT epoch FROM sessions WHERE id = ?1";
/// Sessions not ended, heard of since `?1` (unix ms).
pub const SESSIONS_UNENDED: &str = "SELECT id, info, meta, state, machine FROM sessions WHERE closed_at IS NULL AND info IS NOT NULL AND updated_at >= ?1 ORDER BY updated_at";
/// Sessions not ended, heard of since `?1` (unix ms), strictly excluding `closed_sessions` tombstones.
pub const SESSIONS_UNENDED_TOMBSTONED: &str = "SELECT id, info, meta, state, machine FROM sessions WHERE closed_at IS NULL AND info IS NOT NULL AND updated_at >= ?1 AND NOT EXISTS (SELECT 1 FROM closed_sessions WHERE closed_sessions.id = sessions.id) ORDER BY updated_at";
/// Sessions that ended after `(?1, ?2)` by close (unix ms) and id together, oldest first, `?3` at
/// most: a page by keyset, so sessions that closed in one millisecond each come once.
pub const SESSIONS_ENDED_AFTER: &str = "SELECT id, closed_at FROM sessions WHERE closed_at IS NOT NULL AND (closed_at > ?1 OR (closed_at = ?1 AND id > ?2)) ORDER BY closed_at, id LIMIT ?3";
/// The machine whose feed brought the session.
pub const SESSION_MACHINE: &str = "UPDATE sessions SET machine = ?2 WHERE id = ?1";

/// An event as it is now. One that comes again as it is kept (a restart, a runner's new store
/// sending what the server has) writes nothing, and keeps its number: no feed sends it again.
pub const EVENT_UPSERT: &str = "INSERT INTO events (session, id, seq, at, parent, by, kind, level, tool, status, text, body, rev) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
    ON CONFLICT (session, id) DO UPDATE SET
        seq = excluded.seq, at = excluded.at, parent = excluded.parent, by = excluded.by, kind = excluded.kind,
        level = excluded.level, tool = excluded.tool, status = excluded.status, text = excluded.text, body = excluded.body,
        rev = excluded.rev
    WHERE events.seq IS NOT excluded.seq OR events.at IS NOT excluded.at OR events.parent IS NOT excluded.parent OR events.by IS NOT excluded.by
        OR events.kind IS NOT excluded.kind OR events.level IS NOT excluded.level OR events.tool IS NOT excluded.tool
        OR events.status IS NOT excluded.status OR events.text IS NOT excluded.text OR events.body IS NOT excluded.body";
/// A session's events from number `?2` on (a reset: `?2` is 0 for all of them).
pub const EVENTS_RESET: &str = "DELETE FROM events WHERE session = ?1 AND seq >= ?2";
/// A session's last `?2` events, newest first (the caller turns them around). W21-R02: a
/// replacement id at the same sequence is newest by durable revision, including at a row limit.
/// A session's newest events by number alone, for listing a session again (`Store::restorable_committed`):
/// `events_by_seq` (session, seq) gives them in order, read backwards and stopped at the limit, with no sort of the
/// session's events (EVENTS_LAST's `rev` key isn't in an index; on a session of hundreds of thousands of events its
/// sort outlasted READ_WAIT, 2026-11-13 08:41Z). [`EVENTS_LAST`] and [`EVENTS_BEFORE`] say the order a page has; no
/// read runs them any more (`EVENTS_BEFORE_BY_SEQ`), and the store's tests hold its pages to theirs.
pub const EVENTS_NEWEST: &str = "SELECT session, id, seq, at, parent, by, kind, level, tool, status, text, body FROM events WHERE session = ?1 ORDER BY seq DESC LIMIT ?2";
pub const EVENTS_LAST: &str = "SELECT session, id, seq, at, parent, by, kind, level, tool, status, text, body FROM events WHERE session = ?1 ORDER BY seq DESC, rev DESC LIMIT ?2";
/// A session's `?3` events before event number `?2`, newest first.
pub const EVENTS_BEFORE: &str = "SELECT session, id, seq, at, parent, by, kind, level, tool, status, text, body FROM events WHERE session = ?1 AND seq < ?2 ORDER BY seq DESC, rev DESC LIMIT ?3";

/// A session's `?4` events under call `?2` (a subagent's thread) before event number `?3`, newest
/// first: `events_by_parent` read backwards and stopped at the limit, no sort. Named (`INDEXED BY`):
/// with no statistics, Turso's planner takes the key's `session` prefix and sorts every event of
/// the session; ordered by number alone, as [`EVENTS_NEWEST`], since `rev` isn't in the index.
pub const EVENTS_OF_PARENT: &str = "SELECT session, id, seq, at, parent, by, kind, level, tool, status, text, body FROM events INDEXED BY events_by_parent WHERE session = ?1 AND parent = ?2 AND seq < ?3 ORDER BY seq DESC LIMIT ?4";

/// [`EVENTS_BEFORE`] and [`EVENTS_LAST`] by number alone, each event with its durable revision last: `events_by_seq`
/// (session, seq) read backwards from the page's end and stopped at the limit, so a page costs its own events and no
/// more, wherever it is in however long a session. W21-R02's "Earlier messages".
///
/// Each names its index (`INDEXED BY`), because Turso's planner can't be left to choose it. Given a session and a
/// bound on the number, it costs this index and the primary key's (`sqlite_autoindex_events_1 (session=?)`) the same,
/// and takes whichever its schema lists first: this one in a process that opened the store's file, the primary key's
/// in one that made the file, which then reads the session's every event and sorts them for each page. A number's own
/// events ([`EVENTS_AT`]) it reads by the primary key's in both, and [`EVENTS_BEFORE`], whose `rev` key no index has,
/// it sorts in both. Counted by the statements' own metrics on a session of 100,000 events (400 bytes each; vendored
/// Turso 0.9.0-pre.1, 2026-11-13): a page of 101 from its middle read 100,100 rows in 751,469 VM steps and a sort
/// (67 ms) by the primary key's index, and 100 rows in 924 steps and no sort (0.08 ms) by this one, the same 924
/// steps at the session's start, at its end and in a session of 300 events. On kiln's lab (`kiln-lab bar`), an older
/// page of a 45,154-event session took 0.7 to 10 s by how many events lay before it.
///
/// Events that share a number (another id took it) come here in no order of their own: the reader takes the last
/// number's all ([`EVENTS_AT`]) and orders what it read as those two do (`Link::newest`).
pub const EVENTS_BEFORE_BY_SEQ: &str = "SELECT session, id, seq, at, parent, by, kind, level, tool, status, text, body, rev FROM events INDEXED BY events_by_seq WHERE session = ?1 AND seq < ?2 ORDER BY seq DESC LIMIT ?3";
pub const EVENTS_LAST_BY_SEQ: &str = "SELECT session, id, seq, at, parent, by, kind, level, tool, status, text, body, rev FROM events INDEXED BY events_by_seq WHERE session = ?1 ORDER BY seq DESC LIMIT ?2";
/// Every event of a session numbered `?2`, each with its durable revision last.
pub const EVENTS_AT: &str = "SELECT session, id, seq, at, parent, by, kind, level, tool, status, text, body, rev FROM events INDEXED BY events_by_seq WHERE session = ?1 AND seq = ?2";
/// Ascending keyset cursor for Raft snapshot construction (first page): index-seeks directly on
/// `events_by_seq(session, seq)` in O(log N) for `seq <= ?2`.
pub const EVENTS_SNAPSHOT_FIRST: &str = "SELECT session, id, seq, at, parent, by, kind, level, tool, status, text, body, rowid FROM events INDEXED BY events_by_seq WHERE session = ?1 AND seq <= ?2 ORDER BY seq ASC, rowid ASC LIMIT ?3";
/// Ascending keyset cursor for Raft snapshot construction (subsequent pages): seeks directly to
/// `(session, seq >= ?3)` on `events_by_seq` in O(log N) on every page while handling arbitrary
/// duplicate `seq` ties at page boundaries via `(seq > ?3 OR rowid > ?4)` without scanning from 0.
pub const EVENTS_SNAPSHOT_AFTER: &str = "SELECT session, id, seq, at, parent, by, kind, level, tool, status, text, body, rowid FROM events INDEXED BY events_by_seq WHERE session = ?1 AND seq >= ?3 AND seq <= ?2 AND (seq > ?3 OR rowid > ?4) ORDER BY seq ASC, rowid ASC LIMIT ?5";
/// Atomic session snapshot wipe statements (run inside one transaction before replaying snapshot rows
/// so deleted inbox keys and deleted record sources are never left behind on an installing follower).
pub const SNAPSHOT_CLEAR_EVENTS: &str = "DELETE FROM events WHERE session = ?1";
pub const SNAPSHOT_CLEAR_RECORDS: &str = "DELETE FROM records WHERE session = ?1";
pub const SNAPSHOT_CLEAR_INBOX: &str = "DELETE FROM inbox WHERE session = ?1";

/// The columns an event row is read from, in this order.
pub const EVENT_COLUMNS: usize = 12;
/// A search looks at events newest first by an index, a slice at a time: across every agent by
/// time (`events_by_time`), from `?1` back; in one agent's by number (`events_by_seq`), from `?2`
/// back. Each row: its rowid, the key it goes in order of, its time, kind, tool, status, text.
///
/// One agent's names its index, as its pages' statements do and for their reason ([`EVENTS_BEFORE_BY_SEQ`]): left to
/// choose, Turso's planner reads it by `events_by_seq` in a process that opened the store's file and by the primary
/// key's index, every event of the session sorted before the first is looked at, in one that made the file.
pub const SEARCH_ALL: &str = "SELECT rowid, at, at, kind, tool, status, text FROM events WHERE at <= ?1 ORDER BY at DESC, rowid DESC";
pub const SEARCH_SESSION: &str = "SELECT rowid, seq, at, kind, tool, status, text FROM events INDEXED BY events_by_seq WHERE session = ?1 AND seq <= ?2 ORDER BY seq DESC, rowid DESC";
/// W21-R02: bounded timeline Find sees the newest durable revision at each sequence, as history
/// paging does. Filter obsolete ids before matching their text; legacy search keeps its contract.
///
/// Both of its reads name `events_by_seq`. Whether a number has a newer event is asked for each event looked at, and
/// left to choose, Turso's planner answered it by the primary key's index: the session's every event read for each one
/// looked at. Counted by the statement's own metrics (vendored Turso 0.9.0-pre.1, 2026-11-13): 200 events looked at
/// in a session of 300 read 59,999 rows in 366,214 VM steps (197 ms), and with the index named 398 rows in 7,413
/// steps (0.8 ms), as in a session of 100,000 (402 rows, 7,459 steps).
pub const SEARCH_CANONICAL_SESSION: &str = "SELECT e.rowid, e.seq, e.at, e.kind, e.tool, e.status, e.text FROM events e INDEXED BY events_by_seq WHERE e.session = ?1 AND e.seq <= ?2
    AND NOT EXISTS (SELECT 1 FROM events newer INDEXED BY events_by_seq WHERE newer.session = e.session AND newer.seq = e.seq
        AND (newer.rev > e.rev OR (newer.rev = e.rev AND newer.rowid > e.rowid))) ORDER BY e.seq DESC, e.rowid DESC";
/// An event a search found, whole.
pub const EVENT_BY_ROWID: &str = "SELECT session, id, seq, at, parent, by, kind, level, tool, status, text, body FROM events WHERE rowid = ?1";

/// A line of a harness's record. One that comes again as it is kept writes nothing, and keeps its
/// number (as [`EVENT_UPSERT`]).
pub const RECORD_UPSERT: &str = "INSERT INTO records (session, source, n, line_end, line, rev) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
    ON CONFLICT (session, source, n) DO UPDATE SET line_end = excluded.line_end, line = excluded.line, rev = excluded.rev
    WHERE records.line_end IS NOT excluded.line_end OR records.line IS NOT excluded.line";
pub const RECORDS_RESET: &str = "DELETE FROM records WHERE session = ?1 AND source = ?2";
/// Each file of a session's record, with its last line kept: where following it goes on.
pub const RECORD_SOURCES: &str = "SELECT source, MAX(n) FROM records WHERE session = ?1 GROUP BY source";
pub const RECORD_LINE: &str = "SELECT line_end, line FROM records WHERE session = ?1 AND source = ?2 AND n = ?3";
/// `?4` lines of a session's record from `source`, from line `?3` on, in order.
pub const RECORD_LINES: &str = "SELECT n, line FROM records WHERE session = ?1 AND source = ?2 AND n >= ?3 ORDER BY n LIMIT ?4";
/// `?2` record lines written before number `?1`, newest first: what compressing the lines kept
/// before lines were compressed walks through, down the numbers.
pub const RECORDS_BELOW: &str = "SELECT session, source, n, line, rev FROM records WHERE rev < ?1 ORDER BY rev DESC LIMIT ?2";
/// A line, compressed: the same line, so its number for a feed stays as it was.
pub const RECORD_SQUEEZE: &str = "UPDATE records SET line = ?4 WHERE session = ?1 AND source = ?2 AND n = ?3";
/// The sessions that ended before `?1` (unix ms): their records go after `keep_closed_days`.
pub const SESSIONS_ENDED_BEFORE: &str = "SELECT id FROM sessions WHERE closed_at IS NOT NULL AND closed_at < ?1";
/// The first file of a session's record still kept.
pub const RECORD_FIRST_SOURCE: &str = "SELECT source FROM records WHERE session = ?1 ORDER BY source, n LIMIT 1";
/// The numbers of the first `?3` lines kept of a file of a session's record.
pub const RECORD_FIRST_LINES: &str = "SELECT n FROM records WHERE session = ?1 AND source = ?2 ORDER BY n LIMIT ?3";
/// A file of a session's record let go through line `?3`. No drop is written: every store lets
/// an ended session's record go by its own clock, so no feed carries it.
pub const RECORDS_PRUNE: &str = "DELETE FROM records WHERE session = ?1 AND source = ?2 AND n <= ?3";

/// A copy restoring this store (`copied`): the sessions it brought, and whether one is its.
pub const COPIED_HAS: &str = "SELECT 1 FROM copied WHERE session = ?1";
pub const COPIED_ADD: &str = "INSERT INTO copied (session) VALUES (?1) ON CONFLICT (session) DO NOTHING";
pub const COPIED_DROP: &str = "DELETE FROM copied WHERE session = ?1";
pub const COPIED_ANY: &str = "SELECT 1 FROM copied LIMIT 1";
pub const COPIED_COUNT: &str = "SELECT count(*) FROM copied";
pub const COPIED_CLEAR: &str = "DELETE FROM copied";
/// Whether the store has anything of a session: its row, an event, a line of its record.
pub const KNOWN_SESSION: &str = "SELECT 1 FROM sessions WHERE id = ?1 LIMIT 1";
pub const KNOWN_EVENTS: &str = "SELECT 1 FROM events WHERE session = ?1 LIMIT 1";
pub const KNOWN_RECORDS: &str = "SELECT 1 FROM records WHERE session = ?1 LIMIT 1";
/// Whether the store holds any session at all.
pub const ANY_SESSION: &str = "SELECT 1 FROM sessions LIMIT 1";
pub const ANY_EVENT: &str = "SELECT 1 FROM events LIMIT 1";

/// What was dropped, numbered as the writes are (each one kept: a feed sends them in order).
pub const DROP_ADD: &str = "INSERT INTO drops (rev, session, what, source, n, at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)";

/// A feed: what came after a number, oldest first, `?2` at most of each kind.
pub const FEED_SESSIONS: &str = "SELECT id, info, meta, state, changes, updated_at, closed_at, epoch, rev, machine FROM sessions WHERE rev > ?1 ORDER BY rev LIMIT ?2";
pub const FEED_EVENTS: &str = "SELECT session, id, seq, at, parent, by, kind, level, tool, status, text, body, rev FROM events WHERE rev > ?1 ORDER BY rev LIMIT ?2";
pub const FEED_RECORDS: &str = "SELECT session, source, n, line_end, line, rev FROM records WHERE rev > ?1 ORDER BY rev LIMIT ?2";
pub const FEED_DROPS: &str = "SELECT rev, session, what, source, n, at FROM drops WHERE rev > ?1 ORDER BY rev LIMIT ?2";
pub const FEED_CLOSED: &str = "SELECT id, closed_at, epoch, rev FROM closed_sessions WHERE rev > ?1 ORDER BY rev LIMIT ?2";
pub const VIEW_SESSIONS: &str = "SELECT id, info, meta, state, changes, updated_at, closed_at, epoch, rev, machine FROM sessions WHERE id = ?3 AND rev > ?1 ORDER BY rev LIMIT ?2";
pub const VIEW_EVENTS: &str = "SELECT session, id, seq, at, parent, by, kind, level, tool, status, text, body, rev FROM events INDEXED BY events_by_session_rev WHERE session = ?3 AND rev > ?1 ORDER BY rev LIMIT ?2";
pub const VIEW_DROPS: &str = "SELECT rev, session, what, source, n, at FROM drops INDEXED BY drops_by_session_rev WHERE session = ?3 AND rev > ?1 AND what != 'record' ORDER BY rev LIMIT ?2";
pub const VIEW_CLOSED: &str = "SELECT id, closed_at, epoch, rev FROM closed_sessions WHERE id = ?3 AND rev > ?1 ORDER BY rev LIMIT ?2";
pub const FEED_INBOX: &str = "SELECT session, family, key, value, rev FROM inbox WHERE rev > ?1 ORDER BY rev LIMIT ?2";
/// The rest of one inbox commit a page of the feed cut short (its rows share its number).
pub const FEED_INBOX_AT: &str = "SELECT session, family, key, value, rev FROM inbox WHERE rev = ?1";

/// Through where a store took a peer's feed.
pub const PEER_GET: &str = "SELECT rev FROM peers WHERE peer = ?1";
/// Every peer whose feed a store took, through where, and when it last took from it.
pub const PEERS_ALL: &str = "SELECT peer, rev, at FROM peers ORDER BY peer";
pub const PEER_SET: &str = "INSERT INTO peers (peer, rev, at) VALUES (?1, ?2, ?3) ON CONFLICT (peer) DO UPDATE SET rev = excluded.rev, at = excluded.at";
