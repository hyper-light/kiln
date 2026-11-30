# Conversations: durable, replicated, searchable

> **Phase 2 of usage limits and durability (2026-10-18).** The status table at the end says what
> is built. Phase 1, pausing at a usage limit and going on at the reset, is in
> [agents.md](agents.md) ("Usage limits: pause and resume").

Each enrolled session node keeps its conversations on disk. The machine selected when a session
starts leads that session's Raft group. Connected members replicate its committed events, inbox
and provider records. The server's conversation feed also supplies fleet-wide search. A
conversation can be:

- **resumed** after any restart, exactly as it was, with every event's id, order and time;
- **resumed on another machine**, even when the one it ran on is gone;
- **filtered and searched**, per agent and across every agent on every machine.

## What is kept

For each agent session (kiln's id):

| Record | What | From |
|---|---|---|
| the session | info, meta, state (queue, pause, limits …), changeset, its epoch | the session's updates (`Open`, `State`, `Meta`, `Changes`) |
| its events | every timeline event, upserted by id: messages, thoughts, tool calls with output, notices | `Events` updates (streamed text is kept once its event is whole) |
| the harness's record | the harness's own transcript, line by line: Claude Code's JSONL, Codex's rollouts | followed on the session's machine as its files grow (`convo/record.rs`) |
| its inbox and journal | the ids of the messages it took, its head and epoch, the messages in its custody and those waiting to be handed to it (docs/sends.md) | its inbox, as it takes and hands on each message (`convo/inbox.rs`) |

- **Large payloads** stay as they are today. Tool output is clipped to `TEXT_MAX` in the event, and
  a task's full output is read on its machine.
- **A reset** (`Update::Reset { from }`) means the timeline starts over after a restart, a move or a
  rewind. The store drops the session's events from number `from` on, then keeps the snapshot that
  follows. Events before `from` stay: the timeline no longer holds them in memory (it holds
  `MAX_EVENTS`, 4,000), but they are its history.
- **A clear** (`/clear`) is a reset too: the timeline starts over from the line saying so, and
  `State::cleared` holds that line's number. The events before it stay in the store, where search
  finds them, but a timeline taken up again from the store (after a restart, a move, or in the
  server's list of agents whose machine is away) leaves them out.
- **Transcripts are kept compressed.** They are nearly all of what a store holds: on the first
  server, 5.4 GB of 6.5 GB, in 15 transcripts of long-running agents. A line of 256 bytes or more
  is kept brotli-compressed (quality 5) when that saves a tenth or more, about 3× overall. Lines
  kept before that are compressed in the background, a few thousand at a time while the store has
  nothing else to do, under the same numbers, so no feed sends them again. Feed batches travel
  compressed too, to a taker that says it takes them (`zip` in its answer), and a compressed line
  goes as it is kept to a taker that says it takes lines so (`kept`): it is never decompressed on
  one side and compressed again on the other. A store from before says neither, and gets text.
- **An ended agent's transcript goes after `keep_closed_days`** (30 unless set). Its events stay,
  where search finds them; only the harness's record of it is let go, as nothing reads that once
  the agent has ended. Each store lets go by its own clock, a few thousand lines at a time while
  it has nothing else to do, and writes no drop, so no feed carries it: the server's store keeps
  them as long as `[conversations] keep_closed_days` says, runners and mirrors the 30 days.
  Claude Code keeps its own transcripts 30 days by default too. On the server, a transcript is also
  archived in kiln's store of bytes once its agent ends (docs/blobs.md, `transcripts/`), and the
  store lets no record go before that: it holds back every session that ended since the oldest
  close not archived yet, for at most 30 days past `keep_closed_days`, when that archive is given
  up (`kiln_blobs_archives_given_up_total`).
- **The harness's record** is numbered among each file's non-empty lines, from 0. Its files are
  looked at once their session flushes its harness's updates (once the store has them), and
  between, each at its own pace: the time between its lines, as its looks find them; a quiet file
  is looked at again after as long as it's been quiet, so less and less often (`convo/record.rs`;
  it looked at every file every second). A move carries
  those lines alone, so a copy of the file on another machine numbers them the same way. After a
  restart, following a file goes on where the store's copy ends. The file is first checked: one
  that was replaced since (shorter, or not ending with the line kept) starts over. A store that
  can't say where its copy ends (busy, or stopped) is asked again at the next look. It was once
  taken to have nothing of the file, which was read from its top and sent again: 1.88M rows on
  adas-macbook-pro-2 after a restart on 2026-10-25, its store too busy to answer in time.

## The store: Turso, per machine

Each machine keeps its conversations in a [Turso](https://github.com/tursodatabase/turso) database:
the SQLite-compatible engine in Rust, embedded in kiln's binary and vendored in `vendor/turso`
(`UPSTREAM.md` lists the commit, the features kiln builds it with, and the changes). Rust only: no
C, no SIMD, no FTS.

- **Where:**
  - A runner's store is `<state>/conversations.db` and holds its own sessions. A runner beside
    another one of its machine (`<state>/instances/<id>/`) has a store of its own; a new build
    taking over from one in an upgrade goes on with that one's store, moved into its folder (see
    "A runner's upgrade" below).
  - The server's store is `<data_dir>/harness/conversations.db` and holds every session, from every
    machine.
- **Reading it by hand:** the file is SQLite's format. kiln holds it open exclusively, so `sqlite3`
  reads it when kiln isn't running, or reads a copy of it together with its `-wal`.
- **Turning it off:** `KILN_CONVERSATIONS=off` turns the store off on a machine, which then runs as
  it did without one.
- **Per event.** Every update a session flushes also goes to the machine's store writer, which
  commits in batches, self-clocked: each commit as soon as the last is durable, with everything
  flushed meanwhile as one. An idle store commits an update at once; a busy one commits what came
  during its last commit, so its batches grow with its load and its disk's pace. One writer thread
  owns the database; sessions reach it by channel, never by lock. What's flushed while it commits
  waits for it without waking it.
- **Revisions.** Every write gets the store's next number (`rev`). That is what a feed sends: what
  came after a number (see Replication). Each reset of a session's events is a row of its own in
  `drops`, numbered like the writes, so a feed sends it in its place. An event or a record line
  that comes again as it is kept writes nothing and gets no number: a timeline or a transcript
  read again, or a runner's new store sending what the server has from its old one, costs a
  lookup each, not a write, and no feed sends it again (the mirrors' included). The server counts
  them (`same`, in its intake's view of each store).
- **Schema** (`convo/sql.rs`, migrations by number; one that shipped is never edited):
  - `sessions(id, info, meta, state, changes, updated_at, closed_at, epoch, rev, machine)`. The JSON
    columns hold the model as it serializes. `machine` is the machine whose feed brought the
    session (the server's store).
  - `events(session, id, seq, at, parent, by, kind, level, tool, status, text, body, rev)`, keyed by
    `(session, id)`. `text` holds what a search matches: a message's words, a tool's title and
    output, a notice's text. Indexed by `(session, seq)`, by `at`, by `rev`, and (migration 4) by
    `(session, parent, seq)`, which reads a subagent's thread alone (`Store::thread_committed`).
  - `records(session, source, n, line_end, line, rev)`: the harness's record. `source` is Claude
    Code's session id, or a Codex rollout's file name.
  - `drops(rev, session, what, source, n, at)`: what was dropped.
  - `peers(peer, rev, at)`: through where this store has each peer's feed.
  - `inbox(family, key, session, value, rev)` (migration 5): each session's inbox and journal, rows as
    kiln-seams' `Records` keeps them, as they are now. A deleted row stays, its value NULL, so the feed
    carries the delete; every row of one inbox commit shares its number, and a feed's batch never parts
    them.
- **Migrations an older kiln lives with.** A new build that takes a runner's store over migrates
  it, and a rollback hands it back to the older build, which skips the migrations it doesn't know
  (see "A runner's upgrade"). So each migration leaves a store an older kiln still reads and
  writes: tables added, columns added with defaults. Migration 3's rebuild of `records` wouldn't
  have (it came before stores were handed over).
- **Restarts.** A session restored after a restart (`host::restore`) takes its timeline and state
  from the store (`Core::adopt`), as a move does, instead of rebuilding them from the harness's
  transcript. The harness still resumes its own conversation.

## Replication: the feed

A runner's store sends the server's what it wrote after the number the server has, oldest first
(`convo/feed.rs`). The server takes each batch in one transaction, with that number kept beside
what it took, and says through where it has it.

- **The link.** The feed travels on the runner's link to the server: hyper-QUIC
  (hyper-transport on hyper-rt), on a lane of its own (`LANE_CONVO`, bulk frames). There are no new
  ports and no HTTP. The runner announces it with `CAP_CONVO`.
- **The exchange:**
  1. When the link comes up, the runner says hello with its store's id.
  2. The server answers with the number it has (0 for a store it hasn't seen), and how it takes
     batches (`zip`, `kept`).
  3. The runner sends batches from there, two ahead of what the server has acknowledged. A batch
     larger than a frame goes in parts, so a transcript line of any size arrives whole. Reading a
     batch reads no more of the store than the batch takes: a page of rows stops at its bytes.
  4. A batch that doesn't follow what the server has, or doesn't come whole, is answered with the
     number the server has and the batch it answers (`about`). The runner goes on from there, unless
     the batch that starts there is on its way already and the answer is about one sent before it
     (which didn't follow either) or is a hello's answer come late. An answer about a batch it sent
     since says those before it were lost, and it goes on from there. Each batch says where the
     runner was last told to go on from (`told`). A runner from before says neither and goes on
     from every answer, so the server tells it once until a batch of it is taken. Answered each
     time, such a runner sent the same batches again for every answer, and each was answered the
     same: on 2026-10-24 a store on a busy server took nothing for 12 minutes.
- **Batched.** At its store's tip a feed keeps one batch on its way: it ships the next once the
  last is taken, with everything its store committed meanwhile as one (Nagle on the Ack). What it
  reads after it's told where to go on, and what it still has to read of a backlog, go as its
  window allows, as before; a copy sent back is never held. Each batch is a custody record of both
  ends, kept in kiln.db, and a write the cluster group sends its learners: a batch per commit made
  most of kiln.db's writes. A feed hears of its store's commits only at its store's tip, holding
  nothing: the commits while it holds, or reads on, wake nothing.
- **Nothing is lost.** A runner killed, a server killed mid-turn, or a runner away for days: the
  server's number says where to go on, and the runner's store still has everything after it.
  Applying is idempotent: events upsert by id, record lines by number.
- **The sessions' inboxes.** A store's inbox rows go to a taker that says it takes them (`inbox` in
  its answer), the server and, from its store, the mirrors: so a session's inbox and journal outlive its
  machine as its conversation does. A taker from before isn't sent them; its feed reads on past them.
- **What the server keeps from where.** A runner that sends its store is the one source of its
  sessions in the server's store. The server stops keeping them from their updates, which a
  reconnect sends again in full. A runner from before the feed is kept from its updates, as in C1.
- **Session ownership.** The machine selected at Start founds a Raft group for that conversation.
  Connected members replicate its committed history and inbox. Members that can run sessions vote
  under the group's declared failover policy. Losing a quorum fences the old writer. An elected owner
  commits a new epoch and recovers the provider and pending messages from the committed records.
  A retry with the same message ID and content returns the original receipt, including its
  sequence, timestamp and accepting epoch. If the previous provider may have acted before it
  died, Kiln keeps that turn for reconciliation. Replaying it automatically could repeat an
  external action.
  A provider that needs missing credentials, workspace files or a native transcript reports the
  missing prerequisite and retries recovery. The store feed still serves older peers and mirrors.
- **Election timing.** Each pair of nodes with a session group in common exchanges one stream
  of authenticated, kernel-timestamped heartbeats. An idle group sends no packets. The detector
  measures link delays and disk writes, and keeps its failure history across restarts. A group
  that loses trust in its leader can elect a successor once it has timing and a voting quorum.
  A stalled disk can cost a node log leadership while its running agent keeps custody. Automatic
  agent takeover requires the failover policy (`KILN_CONVO_FAILOVER=1` to opt in).
- **Starting a session during an outage.** The original enrollment authority reserves new session
  IDs until three eligible executors can take over. It signs a fixed list of those voters and the
  names already reserved. After a node verifies that record, two of the three voters can confirm
  a new ID while the enrollment authority is offline. The selected runner still leads the new
  session. Adding a machine to the fleet does not change who can reserve an ID. If the voters
  cannot reach a majority during an outage, the caller can retry the same request and ID when
  they reconnect. Each voter records one founding decision per ID. If three different starts
  race for the same explicit ID and each receives one vote, that ID stays reserved. Kiln
  returns a conflict once a majority reports incompatible votes. A different ID can start
  normally. A timeout leaves the outcome unknown until the caller reads the session status
  or retries the original request.
  During an upgrade, Kiln must account for names already held by older runners. An offline
  holder can therefore delay fresh starts until its history is recovered. Existing sessions
  continue under their committed voting configuration.
- **Starting a session.** A named machine receives the start over direct QUIC or, if that
  path fails, over the authenticated Reach relay. The selected machine checks admission and
  confirms its committed founding record. An omitted target, `server`, or a request for
  machine capabilities goes through fleet placement. If a known destination cannot answer, the
  source keeps the request on disk and returns HTTP 202 with the source and destination names.
  A restart releases capacity reserved by its previous process for slots it never dispatched.
  If dispatch had begun, the source shows the slot as `unconfirmed` until it learns its
  committed outcome or the same keyed request is answered. A missing reply keeps that slot charged.
  A restored link triggers delivery under the original key. The source reports held slots at
  `GET /api/harness/start-requests/<key>`. A mixed batch returns HTTP 207 with a result for
  each slot. Repeating the same key and content returns the original sessions. The CLI accepts
  that key as `kiln spawn --key`. A session-node login dispatches from the contacted node.
  A fleet user or scoped token uses the server's current permission check and dispatches from
  that server. An enrolled node also holds a placement request when its authenticated server
  link is down. Reconnection submits each slot to the server under its original key and ID.
  The source encrypts held payloads and binds each to its destination and slot. It opens
  named environments and build secrets again at delivery. A process takeover requires a
  live destination because a saved process ID can be reused.
- **Connecting session nodes.** A fleet owner can approve a machine as a session node or issue a
  one-machine installation invitation. Its local owner token authorizes a person on that machine.
  Its session-node certificate allows that machine to forward session starts and messages over
  direct hyper-quic links to known peers. Previously connected nodes retain the peer keys,
  addresses and revocations they last received. During a partition, a new revocation takes effect
  on each node when it learns it. The online issuer renews a valid grant before expiry using the
  same key and permissions. An expired grant requires fresh approval. Revoking the original also
  revokes its renewals.

## Fencing: epochs

A session's `epoch` (`State::epoch`, also in its `Info`) counts the times it went on on another
machine. A move raises it as the session is taken over, and so does a resume from the server's
store.

- **In the server's store:** a session's rows from a lower epoch than the one it has are left out.
  These are a former writer's late rows, after it went on elsewhere.
- **In the registry:** a machine that announces a copy of a session from a lower epoch (it was away
  when the session went on elsewhere) is told to let go of it (`HarnessRelease`). Its harness stops,
  and the session isn't closed. A runner from before letting go has its copy closed instead.
  Nothing a copy left behind says counts. Its updates, its inventory and its feed rows are left
  out, and it never takes the session's messages from the machine it runs on.

## Resuming on another machine

**Move** on an agent whose machine is away (`agents.move`: `POST /api/harness/agents/:id/move {to}`) goes on from
the server's store (`convo/resume.rs`).

`GET /api/harness/sessions/:id/transcripts?records=1` reports the native records the server has durably
received as `records: [{source, lines, end}]` (complete line count and byte position), alongside
the existing archived `pieces`. These positions come from the server's store, so a caller can
check that a transcript arrived before taking its machine away without waiting for another
telemetry report. An empty `records` means it has no native record kept there yet.

A move proceeds as follows:

1. The server packs the session as a move does (`harness::moving::Package`):
   - its settings as last chosen;
   - its state, queue included;
   - its timeline;
   - the harness's record: Claude Code's transcript lines, or for Codex the conversation as a new
     thread's history. For a harness whose own record kiln doesn't keep (Gemini CLI, opencode,
     Goose, Amp, Antigravity), the conversation in words from kiln's timeline
     (`handoff::as_words`): the harness there starts a new conversation and is given it, once, with
     the first message it gets. The timeline shows that message as the person wrote it.
2. It raises the session's epoch, here and in its store.
3. It takes the session for the process that held it, which can't hand it on: a take signed by the
   server, saying when it last heard from that machine, which the package carries (docs/ci.md
   W27-R08). The runner taking the session signs its receipt of it.
4. It sends the package to the target runner in pieces on the feed's lane (`HarnessPackage`).
5. That runner installs the record where its harness looks for it, and takes the session over under
   the same id, as it does a moved one.

The agent's folder is mapped as a move maps it: a copy of its repository kept in step there, else
the same place under that machine's home. Its files stay on the machine that's away. Its environment
stays there too: the machine it goes to runs it with its own.

**A machine that's gone.** Once a machine has been offline for two minutes with agents on it,
Mission Control says so above the list: if it's gone, **Move them on** moves every agent of it
that hasn't ended at once, each to the machine that suits it best (connected, its harness
installed, the same platform first, then the one running the fewest agents) or all to one machine
picked there (`agents.recover`: `POST /api/harness/machines/:machine/recover {"to"?}`, the agents you may act on, and an agent's waits on its person's click; a machine that's connected is
refused, since its own runner hands its agents over). Each goes on as Move does, and the answer says
where each went or why it couldn't. The notice's × (or a swipe on a touch screen) puts it away, and
moving them all marks it done: either way it stays so for you on every device (a notice mark,
`machine-gone:<machine>:<offline since>`, as approval cards keep theirs) until the machine goes
offline again; some that couldn't move keep it there for them.

**After a server restart**, the agents of machines that are away (not ended, heard of in the last 30
days) are listed from the store, as away, with their recent timeline, so they can be moved on. A
machine that comes back says what it has, and that wins. Removing an away agent ends it in the store
too.

## Mirrors

Other runners keep a copy of the server's whole store (`convo/mirror.rs`). A conversation then
outlives the server's disk and its own machine both.

- **How.** The server sends each mirror its store the way a runner sends the server its own: the
  same feed, the other way, on the same lane. A mirror keeps the copy beside its own store, in
  `<state>/mirror.db`, with where each session runs.
- **Which runners.** `[conversations] mirrors` says how many (1 unless set; 0 for none). The server
  picks them among the connected runners that keep a store:
  1. those named in `mirror_on` (one named takes the place of one that wasn't);
  2. then the ones connected the longest (a machine that sleeps reconnects often);
  3. then the most free disk.

  A mirror away for a day is replaced; its copy stays where it is.
- **Seeing them.** `GET /api/conversations/mirrors` returns `{mirrors: [{machine, connected,
  chosen_at, last_seen}]}`.
- **Restoring the server's store from a mirror.** A mirror sends its copy back the way it got it,
  over the same feed, and the server takes it as a fill: a session the server has nothing of
  comes back as it was, listed away on the machine it ran on; a session the server has anything
  of from elsewhere (its own machine, still there, sent it again) keeps what it has, and one whose
  machine comes back while the copy is being taken goes on with what its machine says. What the
  copy dropped stays dropped. The copy goes through what it held when it began, then the mirror
  says so (`Restored`), and the sessions it brought back are listed at once, no restart needed.
  What the copy brought isn't sent back to that mirror: the server notes the numbers it wrote it
  under, and the mirror's feed goes through them without sending them.
  - **By itself:** a server that starts with an empty store while `mirrors.json` still names its
    mirrors (the store was lost, the rest wasn't) asks the first of them to connect.
  - **On demand:** `POST /api/conversations/restore {"from": "<machine>"}` asks that runner;
    `GET /api/conversations/restore` says where it stands (`idle`, `asked`, `copying`, `done` with
    how many sessions came back, or `failed` and why). A runner that keeps no copy says so.
  - **By hand,** as before: stop the server, copy the mirror's `<state>/mirror.db` with its `-wal`
    to `<data_dir>/harness/conversations.db`, start the server.

## Filtering and search

- `GET /api/conversations/search?q=&kind=&tool=&status=&agent=&since=&until=&limit=` returns
  matching events across every agent, newest first: `{agent, name, machine, event}`. The server
  answers from its store. Words match anywhere, in any case, all of them.
  - It looks at events newest first by an index (across agents by time, in one agent's by number),
    so nothing is sorted and it stops once it has as many as asked: a word many events say is
    found in milliseconds.
  - It looks a slice at a time, each slice holding the store for about 50 ms (how many events a
    slice holds follows how quick the disk is), and the store's other reads and writes go between
    slices. A word few events say means looking at all of them: on a store of 1M events about
    5 s, the store answering everything else meanwhile in tens of milliseconds. Past 8 s it
    answers with the newest matches it found. (It once sorted every event on the store's writer:
    23 s for such a word on 1M events, everything else waiting.)
- `GET /api/harness/sessions/:id/events?before=&limit=` returns a session's history beyond what the
  timeline keeps in memory (`MAX_EVENTS`), page by page, from the store.
- **In the console:**
  - **Mission Control's filter box** also searches conversations, from three characters typed. Under
    the agents, *In conversations* lists the matching events, newest first: which agent, which
    machine, who said it, when, and the words around the match, marked. A match opens its agent
    with the find bar already looking for the same words. An agent that ended and is forgotten has
    its matches listed, but not as links.
  - **A long conversation** opens on its latest 30 turns. Earlier ones join as you scroll up, without
    moving what you're reading, and back at the end it holds the latest again. A long turn shows its
    latest 60 steps, with *N earlier steps* to show the rest.
  - **An agent's find bar** finds what its timeline holds, and opens the turn of the match it shows. When the timeline holds only the latest
    events (`MAX_EVENTS`), the matches before them, from its history, are listed under the bar
    (*N earlier, in its history*) to read in place.
  - The UI mock answers the search too: `MOCK_DROPPED=n` gives its long conversation an earlier
    history.

## Telemetry

What every store is doing, live: on the System page (*02 Conversations*), on `/metrics`, and from
the API. Nothing of it asks a store's writer for anything.

- **What each store counts** (`convo/telemetry.rs`), as its writer and its readers go:
  - commits and the rows in them, reads run, and how long the writer was held (by commits, reads,
    and looking after the file);
  - updates dropped while the writer couldn't keep up, reads that got no answer in time, and how
    long reads waited, by power of two of milliseconds.
- **What it sees of its file.** Every 2 s, between whatever else it does, the writer looks at its
  file. That takes the header's numbers and the log's size, nothing more. It notes:
  - the file's size, its free part and its log, and its last write number (and when that last
    changed);
  - its sessions, counted every 30 s;
  - what it does to the file while idle: compressing older lines, letting old transcripts go, or
    making it compact (which phase, which table, and how much of it is copied);
  - when it last made the file compact, and when it last let old transcripts go.
- **Feeds.** The sending side counts batches, rows and bytes, acknowledgements, hellos and quiet
  spells (`ShipStats`). The taking side counts, for each store that feeds it:
  - batches, the rows taken and those left out, and bytes;
  - gaps and errors;
  - through where it has the store, and how long the last batch held the store (`PeerView`).
- **Runners report.** Every 5 s while linked, with its host sample, a runner sends the server what
  its stores are doing (`Msg::Stats` on the feed's lane): its own store and its feed, and its mirror
  copy if it keeps one. Versions mix safely:
  - a server from before takes the report for nothing;
  - a runner from before says nothing, and is shown as *feeding*: its batches still count, but how
    far behind it is isn't known.
- **The board** (`convo/board.rs`, `harness/stores.rs`): the server puts it together. It holds:
  - the server's own store;
  - each runner's store, from what the runner said, what its feed brought, and the store's `peers`
    table (that table covers those not heard from since the server started);
  - the machines that keep none;
  - each mirror's copy.

  Each store is in one state: *in sync*, *catching up*, *behind* (and nothing moving), *offline*,
  *feeding* or *keeps no store*. *Rows to come* is, for a runner's store, its last write less what
  the server has of it; for a mirror's copy, the server's last write less what the mirror
  acknowledged.
- **Series and notes.** Every 5 s the server samples the board.
  - Each store's series takes a point: an hour at 5 s and a day at a minute, kept in memory like the
    machines' samples.
  - What changed since the last sample is noted: a store that came or went, fell behind or caught
    up, a gap, a batch that couldn't be taken, a quiet spell, updates dropped, reads that timed
    out, a compaction begun or done, old transcripts let go, a restore.
  - The replication log takes a line for what each feed moved since the sample before (batches,
    their rows and bytes on the wire, and the row it reached), into the server's store from each
    runner's and out of it to each mirror's copy, and a line for each note. It keeps its last
    5,000 lines. A feed's counters count from when kiln started: one seen first is only counted,
    and counters that went down (a restart) count from nothing.
- **API** (`runners.read`):
  - `GET /api/conversations/status` returns `{at, on, mirrors_wanted, restore, stores, notes}`;
  - `GET /api/conversations/series?key=&window=` returns one store's series, a column each, rates
    per second;
  - `GET /api/conversations/log?since=&q=&limit=` returns `{at, total, matched, lines}`: the
    replication log's lines after `since` (unix ms) with `q` in their words or their store's key
    (any case), newest first, at most `limit` (1,000; up to 5,000).
- **Prometheus.** `/metrics` labels each store line by `store`, `role` and `machine`, plus per-node
  conversation Raft WAL gauges and counters:
  - `kiln_convo_store_up`, `_bytes`, `_free_bytes`, `_wal_bytes`, `_rev`, `_sessions` and
    `_behind_rows`;
  - `kiln_convo_store_commits_total`, `_busy_milliseconds_total`, `_dropped_total` and
    `_read_timeouts_total`;
  - `kiln_convo_feed_batches_total` and `kiln_convo_feed_bytes_total`;
  - Segmented conversation Raft WAL (`crates/kiln/src/convo/wal.rs`):
    - Gauges: `kiln_convo_wal_segments`, `kiln_convo_wal_total_bytes`, `kiln_convo_wal_live_bytes`,
      `kiln_convo_wal_active_segment_id`, `kiln_convo_wal_min_live_segment_id`,
      `kiln_convo_wal_groups`, `kiln_convo_wal_open_sealed_readers`,
      `kiln_convo_wal_read_cache_bytes`.
    - Counters: `kiln_convo_wal_rotations_total{reason="size"|"age"}`,
      `kiln_convo_wal_flushes_total`, `kiln_convo_wal_frames_written_total`,
      `kiln_convo_wal_bytes_written_total`, `kiln_convo_wal_gc_relocations_total`,
      `kiln_convo_wal_gc_segments_deleted_total`, `kiln_convo_wal_gc_bytes_reclaimed_total`,
      `kiln_convo_wal_read_cache_hits_total`, `kiln_convo_wal_read_cache_misses_total`.
    - Histogram: `kiln_convo_wal_flush_seconds`.
- **On the System page,** the figure draws every store as a database:
  - runners' stores on the left, the server's in the middle, the mirror's copy on the right (below
    it on a phone);
  - a light runs on a cable about once a batch while batches move on it, rows to come wait as marks
    at its start, and a cable whose store is away is faint; idle cables stay still;
  - picking a store says what it is doing and dims the other runners' cables; under the picture,
    the stores in sync, the rows still to come and the mirror's copy.

  Below it, the replication log: read again every 4 s, searched on the server as you type, and
  downloaded whole (every line that matches). Then every store in a table. Picking one (in the
  table or in the figure) shows its dashboard: writes, the file, the feed (rows to come, batches),
  and the writer (busy, reads' waits at p50 and p99), over 1 h, 6 h or 24 h, with what happened to
  it lately. The UI mock has stores too: they write, feed, fall behind and catch up, the server's
  file is made compact every ten minutes, and its log is sampled every 5 s as the server's is.

## Settings

- `KILN_CONVERSATIONS`, the same on every machine: `off` turns the store off. Replication to the
  server needs no setting: a runner with a store sends it.
- The server's (and standalone `kiln agent --config` / `kiln node --config` runner's) `kiln.toml`:

```toml
[conversations]
mirrors = 1          # runners that keep a copy of the server's store; 0: none
mirror_on = []       # runners to pick first, by name
keep_closed_days = 30  # days an ended agent's transcript is kept (its events stay); 0: for good
keep_archived_days = 365  # days its archive in kiln's store of bytes is kept after its last close; 0: for good
compact = true       # make the store's file compact once a third of it is free (runners and mirrors too)

[conversations.wal]
rotate_max_bytes = "2GiB"     # max active segment size before rotation (min 4096 bytes)
rotate_max_age = "24h"        # max active segment age before rotation (ms/s/m/h/d; whichever comes first)
compact_sparse_percent = 15   # copy-forward oldest sealed segment when live disk bytes <= % (1..=95)
max_open_sealed_readers = 16  # bounded LRU of open read-only handles for sealed segments (min 1)
soft_disk_target_bytes = 0    # optional soft disk target across segments (0: disabled; never stalls writes)
read_cache_bytes = "64MiB"    # shared in-memory LRU read cache across active Raft groups
```

- **Environment overrides** (`KILN_CONVO_WAL_*`, taking precedence over `kiln.toml` and defaults):
  - `KILN_CONVO_WAL_ROTATE_MAX_BYTES`
  - `KILN_CONVO_WAL_ROTATE_MAX_AGE`
  - `KILN_CONVO_WAL_COMPACT_SPARSE_PERCENT`
  - `KILN_CONVO_WAL_MAX_OPEN_SEALED_READERS`
  - `KILN_CONVO_WAL_SOFT_DISK_TARGET_BYTES`
  - `KILN_CONVO_WAL_READ_CACHE_BYTES`

### Conversation Raft segmented WAL layout & legacy migration

Each node stores per-session Raft logs under `<wal_dir>/segments/` (`<data_dir>/convo-raft/segments/`
on the server; `<own_dir>/convo-raft/segments/` on a runner) alongside `meta.db`, `state/`,
`archive/`, and `.wal-owner.lock`:

- **On-disk files:** `<wal_dir>/segments/wal-{segment_id:020}.seg` (64-byte `KILNWAL1` header with
  persisted `created_at_unix_ms` so age rotation survives restarts, followed by CRC32-framed `KWF1`
  batches and clean `SealSegment` footers). No `mmap` is used; sealed segments are read via
  positioned `read_at`/`seek_read` through a bounded `SealedReaderCache` (default 16 handles), and
  `Manager::shutdown()` joins all shards and drops every WAL handle before releasing
  `.wal-owner.lock`.
- **Rotation & GC:** The active segment rotates on `rotate_max_bytes` (default 2 GiB) **or**
  `rotate_max_age` (default 24h), whichever comes first. Sealed segments are strictly immutable;
  compaction, suffix truncation, and group retirement mark superseded bytes dead, and O(live groups)
  sparse-tail copy-forward GC relocates remaining live records into the active segment, advances the
  durable `min_live_segment` watermark, and unlinks dead segments to return real disk space to the OS.
- **One-way legacy migration & rollback boundary:** On first open of an existing directory containing
  legacy `convo-raft-NNN.log` (`hyper-log`) files without `meta_kv['wal_format'] = 'segmented-v1'`,
  kiln reads only the authoritative live `(shard, gid)` slots from `meta.db` (`session_slots`),
  copies their exact `start`, `hard_state`, `proposals`, `released`, `health`, and log entries into
  `segments/`, validates contiguity, `sync_all`s segments and directories, atomically commits
  `wal_format = 'segmented-v1'` in `meta.db`, and then unlinks the legacy `.log` files. Once
  `segmented-v1` is committed, migration is **one-way**: downgrading directly to an older kiln build
  that only reads `convo-raft-NNN.log` will not read `segments/wal-*.seg`; recover or roll back by
  retaining a pre-upgrade backup of `<wal_dir>` or allowing the fleet to re-sync from peers/Turso.

## Milestones

| | What | Done when |
|---|---|---|
| C1 | Turso embedded; each machine's store (a runner keeps its own sessions; the server keeps every session as its updates come in); the writer (per event, batched); restore from the store; `events?before=` paging | a session restarted keeps its whole timeline; 10k events written and read back in tests; musl, macOS and Windows builds |
| C2 | Replication: the feed, the lane, epochs; the harness's record followed and replicated | killing a runner loses nothing; a server killed mid-turn catches up; a runner offline catches up; checked with a real Claude Code |
| C3 | Resuming on another machine from the server's store; the copy left behind lets go | a session whose machine is gone goes on elsewhere, its conversation and harness record intact, also after a server restart; checked in the lab with a real Claude Code |
| C4 | Search in the console: the filter box and the find bar | search across agents, newest first, by words; a match opens its agent where the words are |
| C5 | Mirrors: other runners keep a copy of the server's store | the server's store lost and a runner gone too: nothing lost |

## Risks

- **Turso is pre-1.0** (0.9.0-pre.1). The store is a copy, never the only record: the harness keeps
  its transcript, and the server holds a replica. The file is SQLite's, so it can be recovered with
  `sqlite3`. Turso is pinned by commit and vendored, with changes listed in its `UPSTREAM.md`.
- **Lock order.** The writer never takes a session's lock: updates come to it by channel from
  `flush`. The recorder takes a session's locks one at a time (`Session::record_source`). See the
  lesson of c0ffda6 (agents.md).
- **Disk.** Conversations grow, and so do transcripts: a long-running agent's reaches hundreds of
  MB. They are kept compressed, and ended agents' transcripts go after `keep_closed_days`. What
  that frees is used again for what comes next, and once a third of the file (and 256 MiB) is
  free, the store makes it compact while it has nothing else to do (`Engine::compact_some`):
  1. It copies itself into `<file>.compact.tmp` a step at a time: the writer reads 4 MiB of rows,
     and a thread of its own writes them into the copy, a transaction of their own there, under
     the same numbers, the copy's log written into it each time. Two batches ahead at most.
  2. Then what was written meanwhile, by its numbers, in the order it was written: what a drop
     took away is taken away from the copy too, and a session changed without a number of its
     own (where it runs) is copied again.
  3. Caught up, the copy goes to disk and is counted against the store, table by table.
  4. With nothing else writing, the rest is copied, the copy counted again, and it takes the
     file's place.

  A step holds the store for a few tens of milliseconds (it only reads; the copy's disk is the
  copier's to wait on). Counting the store before the swap, and the swap, hold it for up to a
  second or two on a busy disk. The memory it takes is a few steps'. A copy written whole before a crash
  takes the file's place at the next start; one written in part is removed. It needs room beside
  the file for what the file holds, and waits until there is. `compact = false` turns it off. It
  once copied the whole file in one go (`VACUUM INTO`, one transaction), which took more memory
  than the first server had: it was killed for it every minute until rolled back (2026-10-18).
- **A runner's first feed** sends its whole store, everything it kept before the feed.
- **A runner's upgrade** (blue/green, docs/releases.md) hands its stores to the new build, which
  goes on with them: its own store and, on a mirror, its copy of the server's. Once the old
  runner has handed its sessions out and what they said last has gone into its store, it lets go
  of each store, as long as its disk takes to sync it (the new build waits for its word, and opens
  no store meanwhile; it gave up after 10 s once, and a disk that stalled the sync longer had the
  new build open a fresh store while the old one was still syncing), moves its files into the new
  build's folder (`<state>/instances/<id>/`) and says so first (`Frame::Stores`, the new build
  saying it takes them: `Ready.stores`). The new build opens them there, the same ids and
  numbers, so the server's feed of the store, and its feed to the copy, go on where they are and
  nothing is sent again. The mirror's feed follows the process the machine promotes. The stores
  never hold an upgrade back: one the new build can't open (tried once: nothing else holds it,
  where it was tried three times, a second apart) it sets aside, kept whole beside its new one
  (`conversations.db.unopened`, `.unopened.2` and on if that's taken, its log by the same name
  and `-wal`, so it still opens as it is), and goes on in a new store (a new copy, for a
  mirror's), saying where in its answer (`Frame::StoresTaken`). One that can't keep a store at
  all (not even a new one opens) leaves what it was handed in its folder under its own name, for
  its next start, and takes the rest of the upgrade all the same: nothing is lost either way. A
  rollback moves the files back before the new build's folder goes (a store it set aside comes
  back from where it said, as it was, not the new one; one that couldn't be moved back keeps the
  folder), and the old runner goes on with them. An old runner that ends before
  it says (it died, or their link broke) leaves the new build the store in its own folder: the
  files it had moved there, or a new one. A build from before neither says nor takes: an upgrade
  from one opens a store of its own in the new build, which writes what each session it takes
  over has, and its feed sends all of it to the server, which has it already, as it is, and
  writes nothing of it (a lookup a row). Before this, every upgrade did that (609k rows from
  adacachy on 2026-10-25), and a mirror's new copy took the server's whole store again (5.7 GB).

## Status

| Part | State |
|---|---|
| C1 store | live (1a59fad, 2026-10-18): the Turso engine, each runner's store of its sessions, the server's store of every session, the writer, restore from the store, search and paging API |
| C2 replication | live (dfbbd1a, 2026-10-18): revisions, the feed on its lane, the harness's record followed, epochs, resets that keep history. Lab with a real Claude Code: the server's store matches the runner's and the transcript line for line; a server killed mid-turn catches up; a runner killed comes back and goes on |
| C3 resume elsewhere | live (dfbbd1a, 2026-10-18): Move falls back to the server's store when the machine is away; the transcript lands where Claude Code looks; the copy left behind lets go; away agents listed after a server restart. Lab with two runners and a real Claude Code: the conversation goes on with its context. Built since (e1bb7f2): every harness (ACP agents and Antigravity with their conversation in words), and a gone machine's agents moved on at once (Mission Control's Move them on). Lab (`~/.cache/kiln-mcp-lab/recover_e2e.py`, 12 checks): an ACP agent's runner killed outright, its agent moved on to the other runner, which answers from the conversation it was given |
| C4 search UI | live (dfbbd1a, 2026-10-18): Mission Control's filter box finds what was said across every agent; an agent's find bar lists the matches in its earlier history. Checked against the UI mock on desktop Chromium, and on phone-sized Chromium and WebKit. Quick on big stores (4be95ec): newest first by an index, a slice at a time; on 1M events a common word in a few ms, a word none says in about 5 s, other reads meanwhile waiting at most 75 ms (they waited the whole 10 s and failed before) |
| C5 mirrors | live (dfbbd1a, 2026-10-18): the server picks runners to keep a copy of its store and feeds them; a copy restores the server's store. Lab with two runners and a real Claude Code: the source runner killed and the server's store deleted, the store restored from the mirror, the agent listed away on its machine, moved on, its conversation going on with its context |
| Compression | live (2540397, deployed with 2bd78af, 2026-10-18): transcript lines of 256 bytes or more kept brotli-compressed, older ones compressed in the background under the same numbers; feed batches compressed to a taker that says it takes them. Labs C2, C3 and C5 pass on compressed stores |
| Pruning and compaction | pruning live (902b999, deployed with 5360484, 2026-10-19): an ended agent's transcript goes after `keep_closed_days`. Compaction went live with c98ae28 as one copy of the whole file in one transaction (`VACUUM INTO`) and took the first server down: out of memory on its store of several GB, every minute, until rolled back. The fix (9b7558f, live with 5360484) took it out, and a server answers nothing rather than "from 0" when it can't read where a runner's store stands. Built again (6ca8494): a copy a step at a time, written on a thread of its own, under the same numbers, caught up by them, counted, then swapped. On a 4 GB store (1M events, 76k compressed transcript lines), capped at 2 GiB with a runner feeding it meanwhile: made 2.8 GB in 3 to 5 minutes, identical after (integrity ok), memory under 140 MB, reads 2 ms median and 0.15 to 0.46 s at p99, none failed; the swap held the store 0.3 to 1.4 s |
| Restore from a mirror | live (5360484, 2026-10-19): a server that starts with an empty store asks a mirror named in `mirrors.json` for its copy, or `POST /api/conversations/restore` asks one; the copy fills in what the store lacks and never overwrites what a machine's own feed brought. Lab C6 (12 checks): the store deleted and the agent's machine killed, the server restores by itself, the agent is listed away and moved on with its context; a second restore changes nothing. At scale (a 4 GB store: 40 sessions, 75,764 transcript lines kept compressed; the server and the mirror each capped at 2 GiB like the pod): restored by itself in 18 seconds, identical row for row, the server at 107 MB and the mirror at 93 MB at most, no OOM (122 seconds before the feed read only what a batch takes, sent lines as kept, and stopped sending the copy back). Mixed versions (an old server with new runners, and the other way) pass labs C2 and C6 |
| Telemetry | built 2026-10-19, not deployed: each store's counters and file, the feeds' positions, runners' reports, the server's board with each store's series and notes, `kiln_convo_*` on `/metrics`, and the System page's figure and dashboards. Lab (`board_e2e.py`): a server with an empty store and a runner whose 150 MB store feeds it. The board shows the runner's store catching up from 22,885 rows to in sync, the runner picked as the mirror and its copy caught up, series and notes, 38 `kiln_convo_*` lines on `/metrics`, and no errors in either log. Checked on the UI mock on desktop Chromium and phone WebKit |
