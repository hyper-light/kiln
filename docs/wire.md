# The wire: what every message kiln sends is held to

Kiln's processes talk over three kinds of wire:
- runners and the server, over QUIC lanes (`crate::proto`'s `AgentMsg` and `ServerMsg`);
- the UI and the server, over WebSockets;
- a session and wherever it runs, inside `HarnessCmd` and `Harness` (`Command`, `Update`).

Each message is in one **class**, and the class says what its sender may count on. This page lists
every message with its class, why, and what it does today. `crate::wire` holds the same tables
(`wire::class_of` gives any message's class), matched without a catch-all arm, so a new message
can't be added to a wire without a class, and a test (`cargo test -p kiln wire::contract`) fails
when this page and the tables disagree.

Why it matters: QUIC is reliable only while its connection lives. "A CONNECTION_CLOSE frame causes
all streams to immediately become closed; open streams can be assumed to be implicitly reset"
(RFC 9000, §10.2). So whatever is in flight when a link drops is gone, unless the application
keeps it and sends it again. Only the process that applied a message can say it was applied, so
acknowledgements come from that process, never from the transport under it.

## The classes

| Class | What its sender may count on |
|---|---|
| handshake | Part of connecting. The connection being made or refused answers it. |
| command, parked | It carries an id, and the process that applied it answers: an ACK, or a NACK saying why not (refused, unknown, stale epoch, unsupported, malformed). It is sent again under the same id until answered, and taken once however often it comes. While its receiver is away it is kept, then delivered in order once the receiver is back. |
| command, refused while away | As a parked command, except that while its receiver is away it is refused at once as unreachable. Done later it would surprise (a keystroke, an interrupt), so it is never replayed. |
| command, as its `Command` says | `HarnessCmd` carries one `Command`, and that command's own row decides. |
| ask | A question asked under a `req`, answered by an answer. Its asker waits with a deadline, and a lost link answers it at once with a typed error. |
| answer | The answer to an ask or a command. |
| ack | An acknowledgement, or a NACK, itself. |
| stream | An item of an ordered stream: a session's timeline, a terminal's output, a job's events. Items are numbered and acknowledged cumulatively. After a reconnect they are sent again from where the receiver says it has them, and a snapshot is sent only when the sender no longer has what's missing. |
| state | The newest of something that changes: an inventory, a session's state, a terminal's size. The newest wins, and it is sent again on every connect, so one lost to a cut comes once the link is back. |
| carried (…) | A protocol of its own, carried on the link, that acknowledges and resends by itself: the conversation feed (`convo/feed.rs`), repo sync's Raft, the cluster group's learners (docs/p2p.md), observe's group (docs/observe.md), reach's links, ports' windows, the tunnel, and the channel itself (`crate::wire::channel`, whose items carry other messages, each with its own class). |
| telemetry | Measurements sent every few seconds. The next one stands in for a lost one, so there is no ACK. |
| media | Live pictures and sound. A lost frame is overtaken by the next and never sent again. |

## Who builds what

Ada made this kiln's top priority on 2026-10-23: nothing kiln sends is fire-and-forget, and no
crash or reconnect replays a whole session. This split was proposed to the T3 Sends agent by
message on 2026-10-23, and it agreed by message on 2026-10-24. Messages *to agents* are
critical-path track T3's, on `cp/t3-sends` (its `docs/sends.md`):
- `Send`, `SkillRun` and the queue's commands: their ids made once (CP-T3.2), the inbox that takes
  each once (CP-T3.2), their states end to end and parking for a runner that's away (CP-T3.3);
- the composer's durable outbox (CP-T3.4);
- the Uncertain state after a crash mid-handoff (CP-T3.5).

Everything else here is kiln plan `01a16ba4988b71358e7edb6f309a5986` ("Nothing kiln sends between
its processes is fire-and-forget"):
- the channel each runner and the server keep, numbering, acknowledging and resending;
- every other command answered;
- runners' updates acknowledged and sent again after a reconnect;
- the UI's commands answered;
- loss below the channel counted and repaired;
- a lab that injects faults.

Messages to agents ride the same channel, and their answers are T3's inbox answers:
- `Send` and `SkillRun` go to a runner that says `CAP_INBOX` as `ServerMsg::HarnessSend`. Its inbox
  takes each id once, or refuses it with a typed reason. The answer comes back as `Update::Inbox`
  (`Said { session, message, answer }`), which the registry waits for, and asks again for the
  epoch it names. The session's other commands (open, close, files, stop, interrupt, approve,
  control) are this plan's, and take that answer's shape.
- An `Update::Inbox` rides its session's update stream like any update. The channel takes each item
  once. A stream that starts over drops what it hadn't had answered and starts from the session's
  snapshot, which holds no `Update::Inbox`. That happens when either side restarted, or the stream
  filled up. The snapshot goes whole however large it is: a stream's room (8 MiB, 64 MiB for all of
  a runner's together) bounds only what's sent after it, since a snapshot held to it could never
  start a long session's stream again (`wire/uplink.rs`). A stream that overflows again before
  the server has answered the snapshot it started with waits for that answer
  (`uplink::Updates::take_stale`): one that keeps overflowing its room on a server slow to answer
  starts over at the pace the server takes its snapshots, never with two on their way at once,
  rather than at each frame from the server, and what it takes in meanwhile is in the snapshot it
  starts with. Gone stale while its link is down, it starts over as soon as the server is back. One dropped this way leaves its send "on its way" after 10 s, as T3's registry has it.
  One case is open. After a server restart, a stream the old server took items of but answered
  none of goes on: nothing says it lost them, since a server that never received any says the
  same. Its inbox answer then reaches the new server too. That server finds no waiter for it,
  unless a retry of that very message waits there, which is then handed the first answer and not
  marked a repeat. CP-T3.3 closes it with a nonce for each send that `Said` echoes. Until then,
  nothing sends an inbox answer again on purpose.
- CP-T3.1 puts a gate on the same stream (`harness/host.rs`): what a session says goes on only once
  the record that shows it is committed. The channel's buffer of what the server hasn't answered
  is past that gate (the runner's uplink, `agent.rs`), so it holds only committed updates.
- On the wire, `ServerMsg::HarnessSend` goes after `Kept` (index 57). `CAP_INBOX` can't be
  `1 << 31`, which is P2's `CAP_CLUSTER` on main. It's `1 << 34` in `AgentMsg::Caps`'s 64 bits,
  and this plan's next bits start at 35.

The UI's command ids and their answers ("The UI's sockets", plan step 7) were agreed with T3 by
message on 2026-10-24, for CP-T3.4's composer outbox to build on. A message goes under its own id,
and the composer keeps it until a final answer: dropped on a final ack, dropped and the person told
on a final nack, sent again with backoff while it's parked or not through this time.

## Commands

The server's commands to a runner process ride that process's command streams on the channel
(`crate::wire::commands`), one stream for each way a command waits:

- **Parked** (`p:<born>.<gen>`): a leg to cancel, a session to close, a state's newest. While its
  runner is away it waits. After a reconnect it goes again from where the runner has the stream.
- **Live** (`l:<born>.<gen>`): a leg to run, a terminal or a page to open, what a viewer does. It's
  refused at once while its runner is away (its link down). A runner that has just connected and
  not yet said what it has isn't away: the command goes once it has, as a deploy's reconnecting
  runners need for the legs assigned to them at once. A link that drops before it's answered ends
  it `unanswered` (`unreachable` if it never went): sent again later, it would surprise.

An agent session's commands go on streams of the session's own, to a runner process that says it
takes them (`CAP_SESSION_STREAMS`, bit 54): `p:<born>.<gen>/<session>` and `l:<born>.<gen>/<session>`,
each waiting as the process's own of its kind does. What's for one session there (a command for it,
its close, a file its message carries, its release, a page streamed for whoever views it) goes in the
session's order on the runner's loop on the shard that owns the session, and waits for no other
session's (runner-fan: the process's two streams took every session's commands one at a time, each
behind the last). A session's opening, and a package it goes on from, stay on the process's own: they
make the session, and what's for it comes once they're answered. Once a session's close is answered,
both ends let go of its streams; an item of one that comes again is taken from its `low`, as a
receiver that lost a stream takes it. A runner process without the bit gets every command on its two.

A runner process that connects says whether it keeps the channel (its `Caps`, `CAP_WIRE`) right
after its hello and its `Build`, before anything else on its control lane. Until then its commands
wait for that, a live one too, rather than being refused as if it were away or going the old way.
Once it says it does, they go on the channel. A process that says its facts or its upgrade
preference first, or says it doesn't keep the channel, is one from before the channel: what waited
for it goes the old way, answered `sent`. The server reads what its runners say in order, and a
busy one can hear a runner's `Caps` long after its hello, so the clock decides only for a process
that says nothing at all: after 60 s. A job pod never says, and its commands go the old way at
once.

The runner process takes each command once however often it comes, applies it as if it had come
alone, and answers it: an ACK, or a NACK with its kind (`unknown`, `refused`, `stale_epoch`,
`unsupported`, `malformed`) and why. Within a live link, a command whose answer is late goes
again (`Want` and patience, as for any item: "Loss below the channel"). A stream's newer
generation, or the streams of a server that started again, let go of those before it, and an
item of one let go of that comes late (sent twice or held up below the channel) is dropped, not
taken: its server dropped that stream as it started the next, so nothing waits for its answer,
and taken anew it would be applied again (`wire::commands::Current`).

Its caller gets one of these answers:

| Answer | What it means |
|---|---|
| `taken` | The runner applied it. |
| `refused` | The runner refused it, saying how and why. |
| `unreachable` | It never reached the runner: away for a live command, gone for good, or too many waiting. |
| `unanswered` | The runner may or may not have applied it: its link dropped before it answered a live command, or no answer came in time. |
| `parked` | A person's parked command to a runner that's away: it goes once the runner is back. |
| `sent` | Sent to a runner from before the channel, which can't say. |

Callers take it in one of two ways:
- **An API call waits for it** (`Hub::command`). Its HTTP error says what the runner said: 404 for
  `unknown`, 409 for another refusal, 503 for `unreachable`, 504 for `unanswered`.
- **A caller that mustn't wait gets it to come** (`Hub::command_start`): the scheduler, and the
  hub as it takes runners' messages, which is where the answers come from. It acts on what it
  knows at once (a leg whose runner is away goes back in the queue) and logs the rest. An answer
  the server gives itself (away, too many waiting) is known at once.

A runner process that started again has neither stream. Its parked commands not yet answered go
again on a new generation, and its live ones end `unanswered`. It connects with the same
certificate, so to the server it's the same peer: each link that comes up starts its commands over
as a drop does, whether or not the server heard the old one go, and the new link's first `Have`
says what the process has (nothing, for one that started again). A parked command waits for its
runner a day at the most. A forgotten runner's waiting commands end `unreachable`. Commands live
in the server's memory: one that restarts lets go of them, which their callers see as `unanswered`.

An agent session's commands ride these streams too: `HarnessOpen`, `HarnessCmd`, `HarnessClose`,
`HarnessPackage` and `HarnessRelease`. A `HarnessCmd` rides the stream its `Command`'s class says
(`crate::wire::command_class`):
- **Parked** (waits for a runner that's away): a message (`Send`, `SkillRun`), a change to the
  queue (`QueueEdit`, `QueueRemove`, `QueueMove`) and an approval (`Approve`). A message with an
  id never parks: to a runner that's away it's refused at once (`Unreachable`, 409), and one that
  rides a `HarnessCmd` (to a process whose inbox isn't known: one from before inboxes, or one just
  connected that hasn't said yet) rides the live stream, so a link that drops before its answer
  ends it. Its sender sends it again under its id, wherever its session runs then; parked, it
  would go to the copy there with no epoch even after its session went on elsewhere (CP-T3.2,
  until CP-T3.3 parks it under its epoch).
- **Asks**, which go as asks do, answered by what they ask for: `Suggest`, `Snapshot`, `StateRead`, `McpAuth`,
  `SkillView` and `OwnEdits`.
- **Live**, refused at once while its runner is away: every other command (an interrupt, a model,
  effort or mode to change to, a move, a restart, the MCP servers' and skills' commands ...).

`state-pages` keeps session control messages within the existing 512 KiB cap, including their
stamp and wire envelope. A fitting state keeps its original representation. An oversized state
keeps status and counts, preserves fields that fit, and explicitly describes deferred fields.
`Info.queue` remains a bounded local ID/digest/length index; an incomplete index cannot prove
that a message is gone. Complete message bodies remain in the owning session and its durable
record. `StateRead` reads one bounded detail page or text range; its revision is the field's
content plus the session epoch, so unrelated status changes do not invalidate queue pages.
`AtState` applies a queue action only at the revision read, on its owner, and is never parked
while that owner is away. These messages are enabled only after named-feature negotiation;
the runner refreshes its resumable session streams when that negotiation completes.

The server fills an oversized state in itself (`harness::fill`): its copy keeps the values it had
for the fields the view left out and takes the view's own, reads the runner's with `StateRead`
(their replies go to the server alone, not to the session's viewers), and takes each field in once
read at the revision the view named; one read at another revision waits for the next view's. Pages
get the whole state and never `view`. The copy's state keeps `view` naming the fields still being
read, for the store and the server's own readers (an incomplete queue index still proves nothing).

`mail-flow` adds receiver-owned application credit, independent of transport connection.
Accepted publications first transfer durable server custody (`Published`, HTTP202 with a receipt).
Receiver admission and correlated provider handoff are subsequent owner events; neither a socket
write nor a durable inbox ACK is model consumption. Only explicitly keyed replaceable status
revisions coalesce before dispatch; every original remains in history. Actual consumption/refill
and peer lifecycle events change learned logical credit. The host-wide physical authority remains
separate. A new publication refused before custody stays the sender's responsibility; a previously
committed retry returns its same receipt even if the owner is offline or capacity has shrunk.

The parked and live ones' callers get the runner's answer:

| Answer (the registry's `Sent`) | The API | A viewer's socket |
|---|---|---|
| `Taken` | 204 | nothing more |
| `Parked` | 202, `{"parked": true}` | nothing more |
| `Rejected`: `unknown` (its runner doesn't have the session) | 404 | an `error` frame |
| `Rejected`, another kind | 409, with how and why | an `error` frame |
| `Unanswered` | 504 | an `error` frame |
| `Unreachable` (a live command while its runner is away) | 409, as before the channel | an `error` frame |
| `NoSession` (the server doesn't know the session, or it's closed) | 404 | an `error` frame |
| `Ok`: sent to a runner from before the channel, which can't say | 204 | nothing more |

Messages to agents go as T3's `HarnessSend` to runners with an inbox, answered by it. The files
a message carries (`HarnessFile`) go beside it on the terminal lane, in its order, until CP-T3.3
moves messages onto the channel.

A runner from before the channel says nothing past `Build`'s 32 bits, and skips the server's
`Caps` and `Kept`, which it can't read. The server sends it commands as before, answered `sent`,
and every connect sends its sessions whole: it goes on working while the fleet upgrades after its
server. A test build's `old` fault (`crate::runner::chaos`) makes a runner do the same, and
`tests/old_runner.rs` runs an agent session on one: its turn, a command, a message and a close.

## Loss below the channel

kiln's QUIC layer (`crate::net`) holds frames a lane can't take yet in a queue of 8,192 frames per
peer and lane. It counts every frame it lets go before the wire, by lane and reason, in
`kiln_net_frames_dropped_total{lane,reason}`:

| Reason | When |
|---|---|
| `shed` | A lane that may lose frames (every lane but control and sync: the channel's own items among them, which it sends again) had its queue full: its oldest frame went. |
| `stuck` | The control or sync lane had its queue full. Its peer is stuck, so the connection is closed rather than a control frame lost, and what it held goes with it. The warning says which messages filled it (`filled_with`: each variant's index, and how many). |
| `refused` | The transport wouldn't take the frame. |
| `closed` | Its connection closed, or its peer wasn't connected, with the frame queued. |
| `ended` | The net loop started over (a rebuild), or stopped, with the frame queued. |
| `chaos` | A test build's fault (`shed=`, `crate::runner::chaos`). |

A test build can also send frames twice (`twice=`) or late, after the next on their lane
(`late=`), from a seed of its own (`seed=`), beside those it drops. The channel takes each item
once and in order whatever comes twice or out of order, as `net::tests` show over kiln's real QUIC
layer.

The channel makes up for what of these it carried, without waiting for a reconnect:
- A receiver that sees an item past a gap drops it and asks for the stream again from the gap
  (`Want`): once for the gap, and again every 64 items past it in case that want or what it brought
  was lost, rather than for each. A runner's server's commands are few in flight, so fewer than 64
  might ever come past a gap in them. The runner asks for such a gap again on time instead: every
  half second while it's still there, as more items past it come, and on its own clock up to 8
  times after the last of them came, so a stream its server let go of isn't asked for for ever. Its
  sender sends what follows the gap again at once; a want for the same items soon after (an older
  receiver's, made before they got there again) sends them again only once 250 ms have passed.
- A receiver behind its sender's `low` (it started again with less, and the stream went on) goes on
  from there: every item through `low` is answered.
- An item whose answer doesn't come within the stream's patience (15 s for session updates and
  terminal output) is sent again, and the receiver takes it once. Its stream waits longer while
  its answers take longer: RFC 6298's retransmission timeout (RTO = SRTT + 4·RTTVAR, from items
  sent once alone, Karn's algorithm), the patience at the least. An answer that's late is mostly a
  receiver that's slow, not a frame lost, and a slow server sent a session's whole snapshot again
  at each patience only got slower.
- A closed connection resumes as every reconnect does (`Have`).
- What each side has (`Have`) goes as its link comes up, and again when its QUIC layer lets a
  frame toward that peer go on a live link (shed, or a test build's chaos: `metrics::net().drops`,
  counted by peer in `toward(peer)`), never on a clock (goal 9). A frame refused isn't said again
  for (it would be refused again), nor one its link went with (the next link says it all). A
  sender's sends wait for the first, and it takes the ones after as answers only.

What a runner's QUIC layer drops it tells the server with its samples (`NetDrops`), once that
changes. The runner's page shows both sides' counts, and the server exports what each runner last
said as `kiln_runner_net_frames_dropped{runner,lane,reason}`. A frame QUIC took and lost with its
connection isn't counted here: the channel resends it after the reconnect, as it does what the
queue let go.

## What can't be read

A message a wire can't read is refused to its sender, typed, and noted in one place
(`crate::wire::unread`), as one record, `Unread`. It holds the wire, where the message came from,
what it was, a code, and why. Where it came from is a runner and its instance (before its Hello:
its certificate and address), a person, an agent session, or an address. What it was is a
variant's index, a tag, a method or a tool, never what it said. An unknown field in a known
message isn't refused: that's how peers of different versions work together. It's taken, counted
in `kiln_wire_ignored_fields_total{wire}` (one for each such field of each payload looked at), and
logged once an hour for each wire and field; it's never audited. One payload of a kind (a message's
variant) is looked at at a time, the next once the last is done: off a shard where it's read, on one
by the compute pool's workers with time to spare (one that finds no job takes one before it rests).
`kiln_wire_checked_payloads_total{wire}` counts the payloads looked at, and `kiln_wire_checks_waiting`
those waiting for a worker's spare time.

What a runner's or the server's frame carries as JSON is read once, where the frame is read
(`crate::wire::payload_of`): each variant that carries JSON names its type there, and its handler
takes the value. A kind this build doesn't know (a tag it hasn't heard of) is `unknown`; what isn't
JSON, or isn't of its type, is `malformed`. What waits on a payload that's refused is told why too:
a question is answered `{"error": …}`, a stream to open is said to have failed, and an agent session
to start is said refused, so it can be dismissed. A field written only when it isn't its default
can be taken for one this build doesn't know when another build sends it at its default: it's
counted all the same, and never refused.

| Code | When | On the channel and in the UI's nacks |
|---|---|---|
| `unknown` | A kind of message this build doesn't know: a newer peer's. | `unsupported` |
| `malformed` | It couldn't be read: cut short, bytes left over, too large, out of order, or not this sender's link. | `malformed` |

Each refusal noted:
- is counted in `kiln_wire_refused_total{wire,code}`. Every series is there from the start, and
  no label names the sender;
- is kept for its sender's page, and for the agent session it's about when it's about one: how
  many by wire and code, and the newest 16, for at most 4,096 senders (the least recent let go
  first). The runner record (`GET /api/agents`) and an agent session's info carry them as
  `refused`, as does each of the UI's `agent` and `harness` events, which say when they change.
  A runner's page says them in its "Refused messages" row, in the fail tone while any came within
  a day; an agent's page flags them in its head, and the flag opens their list;
- is written to the audit log as `security.wire_refused`: its sender as the principal, the wire as
  the target, the code as the result, and what and why as the detail, 512 bytes at most. The
  first for a sender, wire and code in a minute is written at once, and the rest as one row a
  minute saying how many;
- is told to its sender where its wire tells it (`Unread`, below), 16 a second each at most: the
  rest are counted and folded into the next. Only those count toward it, so a `folded` is how
  many went untold: one answered another way (a NACK), or a runner's word of a frame of the
  server's, is never among them.
  A page's socket is the exception: it answers each frame it can't read on the socket it came on,
  every time, as a command's answer must come.

The UI's sockets read what comes up into their types (`crate::wire::ui`), and what they can't
read they answer on the socket, typed. The session socket answers with a `nack`. The others answer
with a `refused` frame: `of` (the frame's tag, or `text` or `binary` when it couldn't be read that
far), `code` and `why`. A binary frame on a socket that takes text alone is `malformed`. A frame
past a socket's limit closes it with 1009, text that isn't UTF-8 with 1007, and what isn't a
WebSocket frame with 1002, as RFC 6455 says. Each is noted from the person on the socket, as the
audit log names them (`admin`, `user:<name>` ...): on the agent's page for a session's sockets (its
session socket and its live pages'), on the runner's page for its terminals (a leg's too). A
runner's tunnel is open, and what it can't read is noted from its address; what the runner can't
read of what comes down it tells the server up the tunnel, as a page does (below).

A page that can't read a frame that came down (a tag its client doesn't know, or not JSON) doesn't
apply it, and says so up the same socket: `{"t": "unread", "of", "why"}`, `of` the frame's tag when
it could read one (`unknown`), or empty when it couldn't (`malformed`). The server, which sent the
frame, notes it on the socket's `*_down` wire, from the person, on the same page.

An `unknown` one is a newer build's kind, and a skew between builds can last days on frames sent
many a second (a raft's heartbeats, say). Each kind (its `what`) from a sender on a wire is audited
and told of once an hour. The rest are counted and kept for its page, and folded into the next
`Unread` its sender gets, but write no row of their own. A runner tells the server likewise, and
tells what it folded within a minute though no other word comes. The server counts a runner's
word as one refusal and the ones it folds in.

What each wire's sender is told. The wires are `crate::wire::WIRES`, their inventory, a row each
here (held to it by `wire::unread`'s tests). `tests/hostile.rs` sends each of them an unknown
message, a malformed one, one cut short, one with bytes left over and one too large, and holds each
to what its sender is told, the count, the audit row naming where it came from, its page, and the
next valid message on its wire applied.

| Wire | What it carries | Its sender is told |
|---|---|---|
| `runner` | A runner's frames, as the server reads them. | `ServerMsg::Unread`, if it says `CAP_UNREAD`. One on its control lane before its Hello is `malformed`: out of order. (One on another lane, which may outrun its Hello, is let go.) |
| `server` | The server's frames, as a runner reads them. | The runner says so (`AgentMsg::Unread`, to a server that says `CAP_UNREAD`), and the server notes it against the runner. |
| `runner_item` | The items of a runner's channel streams, as the server reads them. | A NACK: `unsupported` for a variant the server doesn't know, `malformed` for the rest. |
| `server_item` | The items of the server's channel streams, as a runner reads them. | A NACK, as for `runner_item`, and `AgentMsg::Unread` to a server that says `CAP_UNREAD`. |
| `runner_payload` | The JSON a runner's frame carries (a session's updates, an inventory), as the server reads it. | On the channel (a session's updates), its item's NACK: `unsupported` for a kind the server doesn't know, `malformed` for the rest. Off it, `ServerMsg::Unread`, if it says `CAP_UNREAD`, and a question it asked (`ReachAsk`) is answered with why. A session's update is kept for the session's page too. A live page's event (`StreamEvent`) that's JSON but not one of `StreamSaid`'s kinds goes to no viewer, and is refused as the rest are: the runner is told (`ServerMsg::Unread`) if it says `CAP_UNREAD`, and it's noted, on the stream's session's page too. |
| `server_payload` | The JSON the server's frame carries (a session's commands), as a runner reads it. | On the channel (a command), its NACK, as for `runner_payload`. Either way the runner says so (`AgentMsg::Unread`, to a server that says `CAP_UNREAD`), and the server notes it against the runner. A question (`Preview`, `Workspace`) is answered with why, a stream to open is said to have failed, and a session to start is said refused. |
| `relay` | What runners send the server's relay for one another. | One from a runner that isn't an end of the link it names, or from a job's pod, goes nowhere: `ServerMsg::Unread`, `malformed`, if it says `CAP_UNREAD`, and noted naming the link's ends. The relay's other refusals are said with a code (`ReachRefused`) to a runner that says `CAP_UNREAD`, in words (`Reach`'s `close`) to one from before. |
| `reach_link` | What a runner reads inside a reach link, from the runner at its other end. | `Say::Unread` or `Ask::Unread` in the link, then the link ends; a runner from before ends it on that as on any garbage. The server hears of it (`AgentMsg::LinkUnread`, if it says `CAP_UNREAD`) and notes it against the runner that sent it, on both runners' pages. |
| `session_up` | The session socket: what a page sends up. | A `nack`: `unsupported` for a command type or a frame the server doesn't know (`{"t":"cmd","id":"c1","c":{"type":"teleport"}}` is answered `no command teleport` under `c1`), `malformed` for the rest, a binary frame among them; under the command's id, or `id` null when it couldn't be read that far. Past the socket's limit, closed with 1009. On the agent's page. |
| `session_down` | The session socket: what a page couldn't read of what came down. | Not applied; the page sends `unread` up, noted on the agent's page. |
| `terminal_up` | A terminal's socket (a session's, a runner's, a CI leg's): what a page sends up. | A `refused` frame (`{"type": "refused", "of", "code", "why"}`); binary frames are keystrokes. Past the socket's limit, closed with 1009. On the runner's page. |
| `terminal_down` | A terminal's socket: what a page couldn't read of what came down. | Not applied; the page sends `unread` up, noted on the runner's page. |
| `stream_up` | A stream's socket: what a page sends up. | A `refused` frame (`{"refused": {"of", "code", "why"}}`); a binary frame is `malformed`. Past the socket's limit (1 MiB), closed with 1009. On the agent's page. |
| `stream_down` | A stream's socket: what a page couldn't read of what came down (a frame whose one key isn't `StreamDown`'s). | Not applied; the page sends `unread` up, noted on the agent's page. |
| `events_up` | The events socket: what a page sends up. | A `refused` frame (`{"type": "refused", "of", "code", "why"}`), to that socket alone; a binary frame is `malformed`. Past the socket's limit, closed with 1009. |
| `events_down` | The events socket: what a page couldn't read of what came down. | Not applied; the page sends `unread` up, noted. |
| `log_up` | A log's socket (a job step's, a deployment's): what a page sends up. | A `refused` frame (`{"type": "refused", "of", "code", "why"}`); a binary frame is `malformed`. Past the socket's limit, closed with 1009. |
| `log_down` | A log's socket: what a page couldn't read of what came down. | Not applied; the page sends `unread` up, noted. |
| `tunnel_up` | A runner's tunnel: what the runner sends up. | A `refused` text frame (`{"type": "refused", "of", "code", "why"}`), which the runner reads and logs: for an empty datagram, or text that isn't a binding or an `unread`. Past its bound (1,500 bytes), closed with 1009. Noted from its address: the tunnel is open, and nobody's yet. |
| `tunnel_down` | A runner's tunnel: what the runner couldn't read of what came down. | Not relayed; the runner sends `unread` up the tunnel, as a page does, and the server notes it from the tunnel's address. Past the runner's bound, it says so and closes the tunnel with 1009. |
| `mcp_http` | kiln's MCP endpoint, over HTTP. | The error JSON-RPC 2.0 gives it (`crate::mcp::rpc`): -32700 for what isn't JSON, -32600 for what isn't a request (under a null id when its id can't be read; MCP has no null id), -32601 for a method the server doesn't have, -32602 for params that don't fit it and, as MCP 2025-11-25 has it, for a tool it doesn't have. A body it can't read whole is answered under a null id: -32600 with 413 past 16 MiB, -32700 with 400 cut short. A line of `kiln mcp`'s stdio that isn't UTF-8 is refused -32700 like any that isn't JSON. In a batch each message is answered as its own. No notification is answered, but one no client sends is noted `unknown` (a client's are `notifications/initialized`, `cancelled`, `progress`, `roots/list_changed` and `tasks/status`). An input that doesn't fit an operation's type is a tool error saying where and why (docs/agents.md, "Operations"), and so are arguments that don't fit code mode's tools' (`code_search`, `code_run`). Each is noted against the agent session its token names, or the person. |
| `mcp_reach` | What an agent sends its runner's own MCP server (`kiln reach mcp`), which calls kiln's operations through reach. | The error, as for `mcp_http`, from the runner's MCP server (a line that isn't UTF-8 among them). The server hears of it (`ReachAsk`'s `unread`) and notes it against the session, on the runner's page too; an input that doesn't fit an operation is answered (`ReachAsk`'s `call`) and noted the same way. The runner's server reads the arguments of its own tools (`code_run`, `code_search`, `runners`, `run`, `output`, `stop` and the page tools) and of a program's `kiln.machines.*` calls as their types: one that doesn't fit is refused saying where and why, and the server hears of it as `unread`. |
| `bp_up` | The browser protocol (docs/browser-protocol.md): what a page sends up its connection. | An `Unread` frame (`kind`, `code`, `why`: kiln-bp's reasons, `cut_short` to `out_of_order`), and the next frame is read: an unknown kind is skipped by its length, and a body's bytes past the fields this build knows are a newer build's, counted. A refused open is answered `Refused` (`BadTicket`, `Expired`, `Reused`, `TooOld`, `TooNew`, `Schema`, `Busy`, `Malformed`) and noted here too. Noted from the person the connection's ticket names (`kiln::bp::unread`); served over `GET /api/live` (goal 3), WebTransport's to come (goal 5). |
| `bp_down` | The browser protocol: what a page couldn't read of what came down. | Not applied; the page sends `Unread` up, noted from the person. |

A message too large is refused where its wire bounds it:
- a frame (and what it carries: an item, its JSON, a relay's frame) past its lane's bound (1 MiB
  for the control and terminal lanes) never leaves its sender: its transport refuses it, and it's
  counted `refused` in `kiln_net_frames_dropped_total` (and on its runner's page, as what was let go
  below the channel). A receiver's transport skips one that comes, so no reader of kiln's has it to
  note: such a frame from a peer that isn't kiln is let go uncounted;
- a command too large for the frame its item rides (`wire::commands::ITEM_MOST`) is answered at
  once (unreachable: too large to send) and counted the same way, so it never holds up the commands
  after it;
- a message inside a reach link past 4 MiB is refused by its reader, `malformed`, as above;
- an MCP message past 16 MiB (`mcp::rpc::BODY_MOST`), over HTTP or a line to `kiln reach mcp`, is
  refused unread, -32600 under a null id (over HTTP, with a 413), and noted `malformed`.

A test build makes frames unreadable as it loses them (`crate::runner::chaos`). `unknown=` makes a
frame's variant one past what its sender's enum has. `garble=` cuts a frame short, adds bytes after
it, or mangles what follows its variant (`net::MANGLED`, which no message reads as). Either goes
marked (`net::MARK`), and its reader, a test build too, takes the mark off as it reads it and says
it came, so a lab counts what came against what was refused. The channel makes up for a frame that
couldn't be read as for one lost below it (`tests/unread_frames.rs`, `tests/wire_lab.rs`). A test
build's server also sends a runner what it never would, a frame or a command's item, byte for byte
(`POST /api/chaos/send`, the owner's alone): `tests/hostile.rs` holds runners to what they can't
read of the server's with it.

## Revisions

Each of the server's copies of a session counts the updates it takes: its revision (`rev`). The
numbers belong to one server process, so they're said with that process's incarnation (`born`).
Every frame a viewer gets carries the copy's revision, and an attach starts with it (`open` or
`resumed`). A viewer that reconnects says what it has (`?after=<born>.<rev>`). It then gets:
- `resumed`;
- the newest meta, state, changes and files;
- only the events changed since that revision.

It gets the whole session (`open`) only when the copy can't resume it: another incarnation, an
`Open` or `Reset` since, or a revision past what the copy has. A viewer that falls behind is caught
up the same way, from the last revision it was sent, and the live frames that catch-up already
holds are skipped. Its socket holds at most 128 KiB the kernel hasn't sent yet
(`TCP_NOTSENT_LOWAT`, where the platform has it): past that, the server's writer waits and the
viewer falls behind, rather than reading megabytes of frames that are stale by then.

When a session's events ride Quiver (T2's CP-T2.12), they keep both numberings apart. This was
agreed with T2's Quiver agent on 2026-10-24:
- **The offset is Quiver's.** A topic's offset is a u64 the topic assigns at publish, contiguous,
  as Kafka's are. A topic carries more than events (states, streams), and Quiver tells a reader of
  every gap by offset. So the offset is never the session's own number.
- **A session's position is its message's topic and key.** Each epoch is a topic of its own:
  `sessions/<id>/<epoch>`, as the live feed names its topics. Each event goes as a message whose
  key is its `seq`, 8 bytes big-endian, so keys sort as numbers.
- **A resend replaces an event.** Compaction by key (CP-T2.9) keeps the newest of each key, as a
  resend replaces an event by its number.
- **A consumer resumes after an (epoch, seq) by key**, as a stream's `since` does. How a key finds
  its offset is CP-T2.12's to decide: an index from seq to offset, or a read on from the consumer
  group's committed offset (CP-T2.7). Quiver leans to the committed offset, as the index is a
  second structure to keep.
- **(born, rev) stays the server's**: a viewer's resume token, never a Quiver offset.

## Windows

A long session's whole is megabytes: up to 4,000 events (`MAX_EVENTS`), a command's up to 24 KB of
output (`OUTPUT_MAX`), an edit's input and hunks. A viewer that asks for a window (`?window=1`) is
sent its newest events alone, and one that asks for lean events (`?lean=1`) is sent settled tool
calls without their bodies (`crate::harness::window`). The UI asks for both; a viewer that asks for
neither (an older tab) is sent every event, whole, as before.

- **The window.** From the newest back, at most 10 of a person's turns (a message to the main
  thread begins one), 500 events and about 1 MiB of them as sent. A bound reached inside a turn
  cuts the window back to where the oldest whole turn it holds begins; only a turn longer than the
  bounds is cut at them, and a window holds one event at least, however large. The bounds are T3
  Code's (its `docs/internals/performance-regressions.md`): its timeline is the same thing,
  parsed whole by a browser the same way, and kiln's sessions hold about ten calls a turn
  (38,570 over 3,910 turns of twelve long Claude Code transcripts), so ten turns stay well inside
  500 events. `open` says where it begins: `window: {before, more}`, `before` the number of its
  first event and `more` whether there are events before it (in the server's copy, or in its
  conversation store past what the copy holds, back to where the timeline begins, `State::cleared`).
- **Older pages.** `GET /api/harness/sessions/:id/timeline?before=<seq>[&lean=1]` is the page just
  before `before`: oldest first, at most 20 turns (T3 Code's older pages), 500 events and about 1
  MiB, whole turns where they fit, `{events, before, more}`. From the server's copy, and before what
  it holds, the conversation store. Each page is the events numbered from where it begins up to
  where the last began, and new events are numbered after them all, so pages asked for one after
  another meet with no gap and nothing twice while the session goes on. A viewer holding a window
  takes no live event from before it that it doesn't hold: that one comes with its page.
- **A subagent's thread.** The window is the newest of the whole session. In a session whose other
  subagents are busy, a quiet one's work (a long wait on one call, a while back) is older than all
  of it, and its thread would show none of it however long it ran. So a subagent's thread, as it
  opens, asks for its own events:
  `GET /api/harness/sessions/:id/thread?parent=<call>[&before=<seq>][&limit=][&lean=1]`, the
  events under the call that started it, from the conversation store by an index of their own
  (`events_by_parent`): `{events, before, more}`, oldest first, the newest 200 (at most 1000)
  before `before`, and "Earlier work" asks for the page before. They join what the viewer holds by
  number, as an older page's do, never over one held, and stay until a snapshot replaces what's
  held, when the thread asks again. A Claude Code subagent resumed (a SendMessage to one that
  finished) runs under the call that resumed it; kiln keeps it, and its output from then on, under
  the call that started it (`claude.rs`, `resumed`), so its thread is that one call's.
- **Lean events.** A settled tool call of kind shell, read, search, web or edit goes without its
  output and input (`null`) and with its diffs' hunks empty, each diff saying its lines added and
  taken out (`add`, `del`), and `held: {output, input, lines}` saying what was held back. What the
  timeline shows of a folded call (its title, status, exit code, files and counts) is all there.
  What it shows open as it comes goes whole: a call running or waiting, one that failed (an error,
  a non-zero exit), and the kinds whose answers kiln reads (a question's, a page shown, research, a
  subagent's result, a plan). Opening one asks for it whole:
  `GET /api/harness/sessions/:id/events/:event?seq=<seq>`, from the copy, else the store.
- **Live frames go whole.** The feed's frames are written once and shared by every viewer
  (`live::Payload`); a lean copy of each would write every event twice for every watched session.
  What's live is what's being watched, and a running call goes whole anyway; the window bounds the
  first load, which is where the bytes were.
- **Resumes stay bounded.** A viewer of a window that resumes (`after=`) gets what changed since,
  lean as it takes them; one that missed more than a window holds (500 events or about 1 MiB) is
  sent a window again instead, never every event.
- **A window in two parts.** A viewer under a history policy (`recent_turns=`, `event_bytes=`)
  that takes a first part ahead (`first_bytes=<bytes>`, 16 KiB at the least) is sent its window as
  two messages: the snapshot holds the window's newest events alone, as many as fit the part's
  bytes (and what current interactions need, as every window does), and its `history` says `part`;
  the rest of the window follows the snapshot's `synced` as one `earlier` frame (packed as a
  message of its own to a viewer that takes snapshots packed), before anything live: the window's
  other events, oldest first, and the window's own `cursor`, `before` and `has_more`. Both are of
  the same copy at the snapshot's revision, so the two are the events the window sends at once. A
  conversation opens on its newest events, so it shows after a part's bytes of a slow link, not a
  window's (a 41,000-event session's window is 89 KB packed, its first part 11 KB of that:
  `kiln-lab bar`, 2026-11-13), and the rest joins above what's shown. A window that fits its first
  part comes at once and says no `part`; so does what follows a resume. The UI asks for a part
  only where it shows nothing of the conversation yet; one sent to it while it shows the
  conversation (a viewer that fell behind is sent a snapshot again) waits for its rest, and the
  two take the place of what's shown in one change, so the page never shrinks to the part. A
  viewer whose socket closes before the rest came asks again without `after=`. Nothing live is
  sent before the rest: a viewer sent something live first takes it that no rest is coming on that
  socket, and reads what's before its part by pages.

## Restarts

A runner that starts again starts each session's stream anew (its streams' names carry its boot).
Each new stream sends the server only what its copy of the session lacks, not the session whole:

- Before `Welcome`, the server says what each of its copies of the runner's sessions has (`Kept`):
  the copy's epoch, where its first run begins and its newest event's number, a digest of each run
  of 64 events from there on, and a digest of each of its newest 64 events. Runs begin at the same
  numbers whoever counts them (1, 65, 129 …). A digest is of an event as the copy
  keeps it: its JSON as it went over the wire (cut to fit), read back. The copy keeps each event's
  digest and makes it again once the event changes.
- The runner works out the same of its own timeline. It sends an `Open` whose `since` says through
  which event the copy keeps its own, then the newest meta, state and changes, then those events
  through `since` whose digest differs, then every event after it. No `Reset` goes: the copy keeps
  the rest as it has it.
- `since` is the copy's newest, or the runner's own when it has fewer: the copy then lets go of the
  events after it. It had what the runner lost: a store that hadn't kept them yet when the runner
  stopped.
- An event sent again under a number the copy has under another id takes that one's place (the
  timeline went another way). The copy's viewers start over from it then, as they do when it lets
  go of events. Otherwise an `Open` with `since` isn't one to them: they go on with what they have.
- A timeline lets go of its oldest events a whole run at a time: the runner's past 4,000 events,
  the server's copies past 5,000. A timeline taken up again from a store that was cut at its bound
  begins where a run does. So a copy that has more of a session than its runner still compares run
  for run with it, and the runner doesn't send the part of a run it has again.
- The session goes whole when there's no copy, when the copy is of another epoch, or when there's a
  gap between the copy's newest and the runner's oldest. A session announced after the runner's
  `Welcome` whose copy the server has, of its epoch, starts its stream as the `Welcome` starts one.
  A new one, or one that moved here, starts with its announcement.
- A session the runner takes up again from its conversation store isn't written to that store
  again: the store has its timeline as it was. Its events go again only when their numbers had to
  change, the store having lost some of them. So the store's feed to the server carries only
  what's new.

Before its `Welcome`, a runner sends no session's updates outside the channel: the `Welcome` brings
the server what it lacks of each (or, to a server from before the channel, all of each).

A server that starts again rebuilds its copies of the sessions its store has open before it takes
in any runner's message. A session that changed within the last day gets as many events as a live
copy keeps; an older one gets its last 200, to show. The server has none of its runners' streams
any more, and the first `Have` it sends says so. Each stream then starts again as above, sending
only what the rebuilt copy lacks. A viewer attaches to the rebuilt copy at once, and gets it whole:
the server's incarnation is new.

A session the store has none of (the store is off, or no feed had brought any of it yet) has no
copy until its runner is back and sends it whole. A viewer's attach to such a session waits; it
isn't told the session is closed. It waits while the store's copies and the server's own sessions
are still being listed. It also waits while a runner connected just before the start hasn't said
what it holds, and while one has said it holds that session (its Open is on its way). It waits no
longer than those runners' grace to come back, the one their jobs get. Once the session's copy is
there, the viewer gets it as it stands, and the rest of what its runner sends as it comes.

`tests/resume_lab.rs` puts this together. Three sessions stream on a runner whose link is cut
every few seconds, watched by four viewers. The lab then:
- holds one viewer's reading still until it falls behind (a test build's live feeds keep 64
  frames, `fanout=`) and is caught up in-band;
- has another drop its socket and resume;
- kills the runner and then the server with `kill -9`, starting each again.

It holds the copies and every viewer to each line once, in order, and prints each fault's
bytes.

## Capability bits past `Build`'s 32

`AgentMsg::Build`'s caps are 32 bits, and every one of them is taken (`CAP_CLUSTER` has bit 31).
Capabilities past them are bits of a `u64`, said in a message of their own once a link comes up.
A runner's `AgentMsg::Caps` holds its `Build` caps as well, in their 32 bits. Each new capability
takes a new bit, never one that means something already, even in the other direction.

| Bit | Name | Said in | Says |
|---|---|---|---|
| 32 | `CAP_WIRE` | `AgentMsg::Caps`, `ServerMsg::Caps` | this side keeps the channel |
| 33 | `CAP_NET_DROPS` | `ServerMsg::Caps` | the server takes what a runner's QUIC layer dropped (`NetDrops`) |
| 34 | `CAP_INBOX` | `AgentMsg::Caps` | the runner's inbox takes `HarnessSend` (T3, CP-T3.2) |
| 35 | `CAP_HANDOVER` | `AgentMsg::Caps`, `ServerMsg::Caps` | hand-overs between a machine's runner processes: an older one hands its sessions to the newest (`HarnessHandOver`, `HarnessAdopted`, `HandedOver`; releases.md, "One runner a machine") |
| 36 | `CAP_WORK` | `AgentMsg::Caps`, `ServerMsg::Caps` | warm workspaces for placement: the runner says what it holds warm, the server takes it (`WorkState`; ci.md W24-R18) |
| 37 | `CAP_AGENT_LIMIT` | `AgentMsg::Caps`, `ServerMsg::Caps` | the most agent sessions a machine has at work at once, set from the server: the runner takes it and says what it holds, the server takes that (`AgentLimit`; agents.md, "How many agents a machine runs") |
| 38 | `CAP_IDENTITY` | `AgentMsg::Caps`, `ServerMsg::Caps` | identities: the runner asks for certificates for keys it makes and keeps, the server issues them (`Identity`; ci.md W27-R01) |
| 39 | `CAP_HEADROOM` | `AgentMsg::Caps`, `ServerMsg::Caps` | headroom: the runner keeps its machine's from settings the server sends and says how it does, the server takes that (`Headroom`, `HeadroomStatus`; docs/headroom.md) |
| 40 | `CAP_CHANGES_PATCH` | `ServerMsg::Caps` | the server takes a session's changeset as what changed in it (`Update::ChangesPatch`), so a runner sends the files an agent touched, not the whole changeset |
| 41 | `CAP_UNREAD` | `AgentMsg::Caps`, `ServerMsg::Caps` | this side takes word that a frame of its couldn't be read (`Unread`, "What can't be read") |
| 42 | `CAP_WORKSPACE_COMMITS` | `AgentMsg::Caps` | the runner answers `Workspace`'s `commits`: a branch's commits since its trunk, its session's own marked, and what picked ones change together (agents.md, "Commits") |
| 43 | `CAP_WORKSPACE_COMPARE` | `AgentMsg::Caps` | the runner answers `Workspace`'s `refs` and `compare`: a repository's branches, tags and latest commits, and what changes from one point to another (agents.md, "Compare") |
| 44 | `CAP_AGENT_GIT` | `ServerMsg::Caps` | the server gives an agent session its own git credential for kiln's repositories (`agents.credential`), so the runner sets its sessions' git to push as the agent (ci.md W27-R03) |
| 45 | `CAP_LEG_SIGNS` | `AgentMsg::Caps`, `ServerMsg::Caps` | a leg signs as itself what it hands on: its results at its end, and the provenance kiln writes of what it built (`LegResults`, `SignAsLeg`, `LegSignature`; ci.md W27-R05, R06) |
| 46 | `CAP_CUSTODY` | `AgentMsg::Caps`, `ServerMsg::Caps` | custody: the runner signs its sessions' hand-overs and acts and takes work handed to them signed, and checks the server's words on a hand-over; the server takes custody records and signed acts, signs its words and hands work on signed (`Custody` both ways, `ReachAsk`'s `act`, `HarnessCmd`'s `word`, `Identity`'s `hand_on` and `receipt`; ci.md W27-R08) |
| 47 | `CAP_RELAYS` | `AgentMsg::Caps`, `ServerMsg::Caps` | relays record what they pass on (ci.md W27-R08's relays, the Transfers plan's step 13): the runner sends its record of each of its agents' acts it passes on to kiln (`passed_on` beside the ask), checks what kiln relays to it (an agent's words with their records, `HarnessCmd`'s `relayed`; kiln's records of a reach link's frames, in `Custody`) and signs its receipts; the server checks the runner's records and relays so. Bit 47, not 45: as W27 lands, its own bits move to 44 to 46, after main's 42 and 43 |
| 53 | `CAP_FREEZE` | `AgentMsg::Caps` | the runner freezes a job it runs where it runs and lets it go on (`Freeze`: Pause and Resume, ci.md W26-R22); Unix and Windows runners say it |
| 54 | `CAP_SESSION_STREAMS` | `AgentMsg::Caps`, `ServerMsg::Caps` | the runner takes each session's commands on its own QUIC stream ("Commands"); a server sends a runner without it every command on the process's own two streams, as before |
| 55 | `CAP_ADMISSION` | `AgentMsg::Caps`, `ServerMsg::Caps` | admission of runners reconnecting (resilience.md R5): the runner says `Admit` first on each connection, takes `Later` and `Back`, and says `Settled` once its Welcome's catch-up is out; the server takes `Settled`, and sends `Back` to runners that say it |
| 56 | `CAP_DEPENDENCY_LOCKS` | `AgentMsg::Caps` | the runner verifies immutable runtime archives and enforces image and Dockerfile locks: assignments carrying `dependency_locks` go only to runners that say it (ci.md W29-R24) |
| 57 | `CAP_HARNESS_ARCHIVE` | `AgentMsg::Caps` | retained archive and restore, including explicit continuation from a saved conversation (`HarnessArchive`, `HarnessRestoreCopy`; attention plan 01a199e1b177752e84dad5dc990e6a15). Check the capability of the process holding the session. |
| 62 | `CAP_LEASES` | `AgentMsg::Caps`, `ServerMsg::Caps` | grants are leases (ci.md W05-R34): the runner renews the grants it holds (`Renew`) and names a leg's grant in what it sends about the leg (`Fenced`, `Refused`, and its output on the `fenced-logs` lane, 10); the server answers renewals (`Renewed`) and stops a leg by its grant (`Stop`) |
| 63 | `CAP_FEATURES` | `AgentMsg::Caps`, `ServerMsg::Caps` | this side speaks named features: each says which by name (`Features`), once the other said this bit ("Named features", below) |

Bit 63 is the last. No new capability takes a bit: it is a name ("Named features"). The bits still
free here (48 to 52, 58 to 60) are held by the lines in the registry below until they land or move
to names; 61 is never taken.

## Named features

From `CAP_FEATURES` (bit 63) on, a capability is a name, not a bit (`proto::feature`). Names don't
run out, and two lines can't take the same one by accident as they could a bit.

- **Runner and server.** Each says `CAP_FEATURES` in its `Caps`. Once the other side has said it,
  each sends its names once (`AgentMsg::Features`, `ServerMsg::Features`, appended after every
  older variant), and again whenever they change; each list supersedes the last. Neither sends
  `Features` to a side that didn't say the bit, so a runner or server from before never gets a
  variant it can't read.
- **Reach links.** A link's inner protocol (`reach::wire`) has no room for a new field in `Hello`
  or `Welcome`: postcard can't skip one. So a runner says the features it speaks on links in its
  reach announce (`Announce.features`, JSON, optional), and the directory (`RunnerInfo.features`)
  carries them to askers. An asker sends `Ask::Features` (Ask variant 13) right after the link's
  `Welcome`, and only to a runner listing `link-features`; that runner answers `Say::Features` (Say
  variant 13) with its own and keeps the asker's. After that, each side sends a variant past the
  first thirteen (0 to 12; 12 is `Custody`, gated by the link's version `CUSTODY`, not by a name)
  only if the other side named its feature on that link. Placement's two (`Ask::Place`,
  `Say::Place`, variant 14 each way, `kiln_ci::place::msg` as JSON) go only where `place` was named.
  An older runner never lists `link-features`, so it is never sent `Ask::Features` or anything after
  it, and an older asker never sends `Ask::Features`, so it is never sent a `Say` past the first
  thirteen. If a runner is replaced by an older build while the directory still lists
  its features, the first `Ask::Features` it gets ends that link as unknown (`Ask::Unread`, "What
  can't be read"); the asker's next link reads the directory again, which by then has the older
  build's announce.
- **Names.** `link-features`: the runner takes `Ask::Features`. `place`: the runner admits runs owners
  probe it with over links (docs/needs.md E5), and an owner places by probing. `offers`: a runner sends
  its admission hint (`AgentMsg::Offers`) when it changes something decided by; a server reads it (the
  offers view) and passes each runner's room on to the others that named it (`ServerMsg::Offers`), for
  their owners to choose where to probe by. `place.health`: the owner reads a runner's health in placement's words
  (`Strained`, `Barred`); to an owner on a link that didn't name it, a runner says them as `Draining`,
  which it reads. `place.sync`: the runner answers `Sync` (an owner, or the runner, started again)
  with every run of that owner's it holds a record of, then `Synced` (docs/reach.md §2.3, LB03); an
  owner says its starts again to a runner that didn't name it, as before. `place.fast`: the runner takes the kernel's
  start (`ToRunner::Fast`, answered `FastStarted` or `FastDeclined`) and says its room in the kernel's word
  (docs/lb.md "Adopted"); a runner that didn't name it is probed, as before. `place.handoff`: the runner
  takes the hand-off's words (`orphan`, `claim`, `promise`, `refused`, `own`, `extend`, `extended`,
  ops of their own in placement's JSON) and adopts runs whose owner can't be reached (docs/reach.md
  §2.4, LB03); words are said only to runners that named it, and a run whose runners don't all name
  it isn't handed off. `place.sessions`: the runner owns an agent session's start
  when the server asks it (`ServerMsg::Place`, `AgentMsg::Placed`) and holds a session's claim while
  it runs. `reach.keep`: the runner's keeper of copies hears its rules and an ask to let go now as they
  change (`ServerMsg::Copies`), not at its next report. `place.budget`: the owner holds runs back for
  their tenant's budget and moves budget rights with its peers in placement's channel,
  `{"epoch", "budget"}` (a need in `Ask::Place`, a give in `Say::Place`; docs/needs.md §9.1, LB08); a
  runner that didn't name it is in no budget's split and is asked for none. `told`: news of queued and
  started runs to the asking agent (lb/told, in place of its branch's bit 58). `reach.sizes`: sizes
  from history on links (lb/history, `Ask::RunWith` and `Say::Used`, reach index 15). `place.tokens`:
  room tokens on placement's channel (docs/lb.md "Room tokens", LB08), two ops of their own in
  placement's JSON, appended after the kernel's: a runner takes an owner's give-back, what it holds
  there and can't use (`{"op": "fast_release", "epoch", "amount"}`: forwarded once to the owner
  whose run last waited there for room), and an owner hears a runner's word to it alone, what it
  holds there (`{"op": "fast_hint", "word"}`, about no run), taking no hint of that runner's while
  it does. A kernel word that's its owner's own says `tokens` (optional, false unsaid). Each is said
  only on a link where the other side named `place.tokens`: a runner tells an owner its own word
  only where its person declared `[reach] tokens`, and an owner gives back only what such a word
  asked of it; to an owner that didn't name it, a runner says its room in hints, as before. A name
  keeps its meaning for good; a change in meaning is a new name. A name a side doesn't know, it
  ignores.
  `skills`: skills
  kiln installs for agents (docs/agents.md, "Skills kiln installs"): the server sends what's installed
  and which session has which (`ServerMsg::Skills`) and the files a runner asks for
  (`ServerMsg::SkillFile`); the runner says its packages' states, the files it wants and a folder's
  files it was asked to read (`AgentMsg::Skills`, `AgentMsg::SkillFile`).
  `state-pages`: bounded session state views retain status and counts when details exceed the
  existing frame cap; deferred fields and queue indexes are read at their owner's field revision
  using `StateRead`, by the server, which fills the state in before its pages see it.
  `AtState` applies queue actions only while that revision is current.
  `mail-flow`: receiver-owned admission and exact durable custody receipts.
  `mail-transfer`: event-driven Offered, Prepared, Committed or Aborted journal handover, with authenticated exact manifests and unchanged attempt tokens.
  `native-resume`: the runner reads a session's package that goes on natively from its harness's own
  record on its machine (`harness::moving::Carry::Native`, package version 5): handed one by an older
  runner process of its machine, an ACP agent or Antigravity continues its own conversation rather
  than taking it in words (Ada, 2026-11-13).
  `place.keeper`: the owner reads a runner's word that it isn't synced with its machine's capacity
  keeper (`Unsynced`, docs/lb.md "A machine's keeper"); to an owner on a link that didn't name it, a
  runner says it as `Strained`, its why kept, where that owner named `place.health`, else as
  `Draining`.
  `harness.history-volumes`: the runner answers `ServerMsg::HarnessHistoryFor`, a history asked for a
  person, listing with its own past sessions those kept in that person's microVM volumes there, each
  saying it ran in one (kiln plan 01a1d2c16eb074f19cf7ae7f1025c0be step 5); a runner that didn't name it
  is asked `HarnessHistory` and lists its own alone.
  `runner.engine`: retired (the person's decision of 2026-11-23: each agent session chooses its
  engine, and a runner has none). A runner from before named it to take its engine as its owner set
  it (`ServerMsg::RunnerEngine`; kiln plan 01a1dd2e…, P2.3); no runner names it now, and a server
  sends nothing for it. The name means that alone, for good.
  `reach.adopt-policy`: the runner takes the room its hand-overs' spools leave on its volume as the
  server says it (`ServerMsg::AdoptPolicy`; CP-T3.2), each time it names this, and takes sessions
  over from other machines under it; a runner that didn't name it hears it only with a transfer's
  offer (`HarnessMailTransfer`), and refuses a move until then.
  `agentfiles.prebuild`: the runner builds an Agentfile ahead of its sessions as the server asks
  (`ServerMsg::Prebuild`; kiln plan 01a1dd2e…, P4.5), as a session of its harness there builds it,
  and says where each build is (`AgentMsg::Prebuilt`); a runner that didn't name it is asked nothing,
  and its sessions build their images as they start.
  `agentfiles.prebuild.end`: the runner ends a build it runs ahead where no one waits for it: an older
  version's as its Agentfile's next version is asked, and every one of an Agentfile the server says
  was deleted (`ServerMsg::Prebuild` with `{"end": <id>}`, sent only to a runner that named this);
  a build ended drops its `shards build` and all it started (kiln goal 3cd82843).
  `secrets.leases`: the server answers its runners' runs' credential leases and sign-ins from its
  run-lease broker (`ReachAsk`'s `lessor`; plan step 33, Shards' D242); a runner asks them only of a
  server that named it, and grants its isolated harnesses no sign-in until one has. Its launches
  wait for that word where a sign-in could be granted: caps without `CAP_FEATURES`, features not
  naming it, or a first Welcome with no caps before it are a server that answers none
  (`secrets::lessor::Heard`). A `lessor` ask and its answer may carry a value or tokens, hex in their
  JSON, wiped once used: a runner wipes every `ReachAsk` it sends and every `ReachAnswer` it reads
  (it can't tell which is one before it's matched to its question), their words, the trees read from
  them and their frames (`net::Out::Wiped`); the server wipes every `ReachAsk` it reads and every
  `lessor` answer it sends, and reads a `lessor` ask, which kiln writes beginning `{"op":"lessor",`,
  without copying it to look for unknown fields.
  `agents.volumes`: the runner lists the agent volumes its microVMs' store keeps, those of the names
  the server asks alone, and clears one once no session holds it (`ServerMsg::Volumes`; kiln plan
  01a1dd2e…, P6.2), answering each refusal by its cause; a runner that didn't name it isn't asked: a
  person's view of their volumes says so, and a start's placement counts none of their bytes as held
  there.
  `workspace.slates.move`: the runner moves an agent's workspace volume with it by Slates' own move
  (`Command::MoveTo`'s `slates`, kiln goal 95101ef3 K4) once the agent's harness is down, and mounts a
  volume that arrived with a session before its harness starts; the server moves a volume only between
  two runners that name it, and refuses the move by kind otherwise (an older runner would hand the
  session over without its volume).
  `agentenv`: the runner runs sessions with the environments the server resolves for them
  (`Spec::agentenv`, `Command::Agentenv`; docs/agents.md, "Environments"; a session's stack resolved as
  one, so a runner knows nothing of stacks), and says which variables
  its user has, by name and where each is set, as the server asks (`ServerMsg::UserEnv`); a runner
  that didn't name it is sent none: a start with an environment there is refused, saying so.
  `sessions.volumes.exec`: the runner holds a volume given to a running microVM session with its
  files kept from running (`Command::Override`'s volume with `exec` off: each member's mount of it
  `noexec`, Shards' D279; kiln plan 01a1dd2e…, P6b.4); the server sends one only to a runner that
  names it, and refuses it otherwise (an older runner would give the volume with its files run).
  `runner-role`: the runner takes the certificate the server reissues it in the runner's role
  (`ServerMsg::RunnerRole`, docs/agentic.md W10), keeps it where it reads its certificate as it
  starts, presents it on its link's next connections, and says so (`AgentMsg::RunnerRole`), after
  which the server refuses the one it connected with; a runner that didn't name it keeps the
  dual-usage certificate it was enrolled with until it does.
  `workspace.hold`: the runner holds a workspace for a session that runs elsewhere, a Kubernetes
  pod's (`ServerMsg::Workspace`'s `hold` and `release` asks, `crate::workspace::held`; docs/agentic.md
  W10): its volume made with no mount over the folder there and exported to the folder's owner, the
  export's path, attachment, uid and gid answered, and questions about that session's folder answered
  from it; a runner that didn't name it is asked to hold none.
  `mail-route`: messages go to the runner their session is on, and are taken into custody there
  (docs/sends.md, "Routed to its session"; Ada, 2026-11-20). The server sends a runner that names it
  a person's and an agent's message at once, `route` beside the command in `HarnessSend`'s JSON (the
  runner it's for, its sender, its hops), and keeps none of it: the session's own inbox there takes it
  and answers after commit. A send with an explicit destination stays with that destination on a
  retry.
  `mail-route-receipt`: the targeted runner answers the request nonce with its committed receipt.
  `harness.reset`: the runner resets its agents (`Command::Reset`, docs/agents.md "Reset"): what each has
  pending ends, its intake opens again and its harness starts again fresh; a runner that didn't name it is
  asked to reset none.
  `p2p-mail`: peer-to-peer routed harness messages forwarded directly between runners (`reach::wire::Ask::HarnessSend`,
  `Say::HarnessSaid`, and direct `hyper-quic` runner-to-runner streams) without enqueueing locally on a non-owning node.
  `p2p-redirect-v1`: append-only authoritative session owner redirects (`reach::wire::P2pSendReply::Redirect`, `SESSION_OWNER_QUERY`, `reach::Question::SessionOwner`); legacy peers without it keep receiving `NoSession`/`Refused`.
  `p2p-fleet-mail`: the destination checks fleet-authorized user messages arriving over peer-to-peer Reach (`CP-T3.2`).
  `convo-raft`: per-session conversation Raft replication (`convo::raft`, `reach::wire::Ask::ConvoRaft`, `Say::ConvoRaft`,
  and `convo::feed::Msg::Raft`), led initially by the node where each session starts and runs and replicated across connected nodes in the fleet. The selected host founds the group.
  `convo-raft-v2`: versioned conversation log entries and snapshots.
  `convo-raft-v3`: compact binary postcard conversation WAL entries (`KCE3`) and raw binary multi-part chunks (`KCP3`), eliminating JSON+base64 payload overhead while decoding legacy JSON entries cleanly on replay and rolling peers.
  `p2p-datagram-v1`: dedicated AES-256-GCM UDP control plane (`hyper-datagram::Plane` + `PlaneSocket`, RFC 9221 §5 separation from QUIC bulk CWND) keyed via the peer QUIC TLS exporter (`EXPORTER-hyper-datagram-v1`), packing `hyper-liveness` heartbeats, `hyper-swim` peer-address gossip hints, and per-conversation Raft control/small-append messages across all conversations into one 41B-overhead datagram per peer per flush.
  `p2p-transport-v1`: prioritized persistent-lane peer-to-peer QUIC transport (`hyper-transport::Endpoint` + `hyper-rt-transport::Driver`, ALPN `kiln-p2p-transport/1`) with `Control`, `SessionRpc`, `RaftData`, and `SnapshotBulk` lanes, `Event::LaneRoom` backpressure, and bidirectional `ExchangeId` RPCs for `HarnessSend`. Older peers lacking `p2p-transport-v1` fall back to `LANE_REACH` relay cleanly during rolling upgrades.
  `convo-executor`: the member can run a session.
  `convo-name-charter`: the member can durably witness a fleet session-name claim under a signed charter (`CP-T3.2`).
  `session-start-receipts`: destination-confirmed session starts over direct or relayed Reach, with per-slot receipts.
  `convo-liveness`: the member has opened its authenticated UDP `PlaneSocket` (`hyper-datagram::Plane`),
  using kernel receive timestamps when available (Linux/macOS real UDP sockets) and monotonic software
  timestamps otherwise (Windows and virtual/simulated sockets), keyed via the mutual-TLS-1.3 SPKI-pinned QUIC connection exporter
  (`EXPORTER-hyper-datagram-v1`). Each `PlaneHello` exchanges the peer's `run` incarnation, UDP port,
  and monotonic epoch; each AES-256-GCM datagram carries `DG_TAG_LIVENESS` with the receiver's `to_run`
  fence and `hyper_liveness::Heartbeat`. Only a heartbeat addressed to the receiver's current `run` can
  change its detector's judgment, so delayed packets cannot carry evidence across a receiver restart.
  Eligible session voters advertise both execution and liveness. Older members can still receive replicated sessions.
  `convo-raft-move`: the member can stage provider state and transfer session leadership.
  `harness.install`: the runner installs the harnesses kiln installs itself (Antigravity's agy CLI, from Google's
  manifest, checked as t3code checks it; agy-t3code A12 to A18) and says how each install stands, as the server
  asks (`ServerMsg::HarnessInstall`); a runner that didn't name it isn't asked: a person is told to upgrade it.
  `harness.account`: the runner signs its machine's Antigravity account in and out itself, as the server asks, and
  says whether it's signed in and which models it has (agy-t3code A26 to A30, A46; `ServerMsg::HarnessAccount`); a
  runner that didn't name it isn't asked: a person is told to upgrade it.
  `p2p-cas-chunks-v1`: capability-gated sub-framed peer-to-peer FastCDC CAS chunk transfer over `hyper-transport`
  QUIC (`P2pKind::CasChunk`, sub-framed into `<= 2 MiB` slices with bounded request/retransmit recovery and
  transparent fallback to server `Blobs`; AD-2); peers that didn't name it never receive `P2pKind::CasChunk` frames.
  `p2p-swim-detector-v1`: capability-gated `hyper-swim::Detector` active probing (`Ping`, `PingReq`, `Ack`,
  `IndirectAck`, `Nack`) and late-homework `SwimFrame::Extend` over `DG_TAG_SWIM = 2`; advertised only by nodes
  with an active liveness detector (`proto::feature::for_session_host(..., true)`), while peers that didn't name it
  keep receiving legacy `SwimMessage::Sync` + `AddrHint` unchanged.
  `p2p-raft-control-v1`: capability-gated dedicated non-lossless `LANE_RAFT_CONTROL = 4` (`P2pKind::RaftControl = 6`,
  rank `0`) on the `hyper-transport` P2P QUIC endpoint so Raft control RPCs bypass bulk `LANE_RAFT_DATA` without
  sharing `LANE_CONTROL` with `PlaneHello`; peers that didn't name it never receive lane `4` frames.

## Registry

Every capability bit and appended wire variant, on main (as of c9c48f77, which this line was
merged onto), on this line (`this line`: the integrated load balancer, needs-engine, place, told,
sizes and offers) and on the lines seen in flight on 2026-11-04 (every head on GitHub and every local
branch). `proto::tests::wire_registry_holds_every_bit_and_variant_once` holds this line's rows to the
code: each bit once, each appended variant at its index, in this order.

### Capability bits

| Bit | Name | Where | State |
|---|---|---|---|
| 0–31 | `Build`'s caps (`CAP_UPGRADE` 0 … `CAP_CLUSTER` 31) | `AgentMsg::Build`, mirrored in `Caps` | main |
| 32–46 | `CAP_WIRE` … `CAP_CUSTODY` (the table above) | `Caps` | main |
| 47 | `CAP_RELAYS` | `Caps` | main |
| 48–52 | `CAP_JOB_ATTEMPT` 48, `CAP_OPEN_ONCE` 49, `CAP_RETAINED_RECEIVED` 50, `CAP_RESOURCE_OWNERSHIP` 51, `CAP_FIRECRACKER_SHAPE` 52 | `Caps` | in flight: `agents/examine-the-duplicate-fixes-agent-s-work-2824972c` (fb1bf362), which also held 47 (`CAP_HARNESS_RELEASE`), now main's `CAP_RELAYS`: to become names before it lands |
| 53 | `CAP_FREEZE` | `Caps` | main |
| 54 | `CAP_SESSION_STREAMS` | `Caps` | main |
| 55 | `CAP_ADMISSION` | `Caps` | main |
| 56 | `CAP_DEPENDENCY_LOCKS` | `Caps` | main |
| 57 | `CAP_HARNESS_ARCHIVE` | `Caps` | main |
| 58–59 | `CAP_JOB_LOG_V1` 58, `CAP_LOG_END_MARK` 59 | `Caps` | in flight, the same line (which also held 54 to 57, now main's, including `CAP_ORDINARY_EXECUTION_DEBT` 57): to become names |
| 60 | `CAP_PRESSURE` | `Caps` | in flight: `placement/pressure` (bcf13a9f), being ported by lb/sense: to become a name |
| 61 | none | | never to be taken: a new capability is a name |
| 62 | `CAP_LEASES` | `Caps` | this line (needs-engine; it had 38 before main gave 38 to `CAP_IDENTITY`) |
| 63 | `CAP_FEATURES` | `Caps` | this line |

### Appended variants

| Enum | Index | Variant | Where | State |
|---|---|---|---|---|
| `AgentMsg` | 0–60 | `Hello` … `Custody` | | main |
| `AgentMsg` | 61 | `Machine` | | main (docs/machines.md) |
| `AgentMsg` | 62 | `Admit` | | main (docs/resilience.md R5) |
| `AgentMsg` | 63 | `Settled` | | main (docs/resilience.md R5) |
| `AgentMsg` | 64 | `Renew` | | this line (needs-engine; it had 61 on main 861bbe60, before main's `Machine`, `Admit` and `Settled`: never released there) |
| `AgentMsg` | 65 | `Refused` | | this line (needs-engine) |
| `AgentMsg` | 66 | `Fenced` | | this line (needs-engine) |
| `AgentMsg` | 67 | `Features` | | this line |
| `AgentMsg` | 68 | `Offers` | | this line: the admission hint, JSON, to a server that named `offers` |
| `AgentMsg` | 69 | `Placed` | | this line: an owner's word on an agent session's start the server asked it to place, JSON |
| `AgentMsg` | 70 | `Skills` | | this line: installed skills on a runner (files it wants, its packages' states, a folder's files), JSON, to a server that named `skills` |
| `AgentMsg` | 71 | `SkillFile` | | this line: a piece of a folder's file for skills, to a server that named `skills` |
| `AgentMsg` | 72 | `HarnessMailTransfer` | | this line: exact journal transfer phase, to a server that named `mail-transfer` |
| `AgentMsg` | 73 | `Prebuilt` | | main (kiln plan 01a1dd2e…, P4.5): where a build of an Agentfile asked ahead of its sessions is, JSON, to a server that named `agentfiles.prebuild` |
| `AgentMsg` | 74 | `RunnerRole` | | this line (docs/agentic.md W10): the runner took the certificate reissued in its role (its serial), to a server that named `runner-role` |
| `AgentMsg` | 75 | `HarnessForward` | | this line (docs/sends.md, "Routed to its session"): a message routed to the runner for a session it doesn't hold, sent on a hop further, its JSON as it came with its route a hop on; only for a message that came with a route |
| `AgentMsg` | 76 | `HarnessRouteReceipt` | | negotiated by `mail-route-receipt`, the targeted runner returns the request nonce and result after committing custody |
| `AgentMsg` | 58–62 | `Amphora`, `JobFinishedV2`, `RunnerProcess`, `JobLogChunkV1`, `JobLogEndV1` | | in flight (fb1bf362), on a main older than 861bbe60: each collides, and goes after main's last when it lands |
| `AgentMsg` | 58 | `SampleWithPressure` | | in flight (`placement/pressure`), on an older main: goes after the last when it lands |
| `ServerMsg` | 0–66 | `Welcome` … `Custody` | | main |
| `ServerMsg` | 67 | `Later` | | main (docs/resilience.md R5) |
| `ServerMsg` | 68 | `Back` | | main (docs/resilience.md C3) |
| `ServerMsg` | 69 | `HarnessArchive` | | main (attention plan 01a199e1b177752e84dad5dc990e6a15) |
| `ServerMsg` | 70 | `HarnessRestoreCopy` | | main (attention plan 01a199e1b177752e84dad5dc990e6a15) |
| `ServerMsg` | 71 | `Renewed` | | this line (needs-engine; it had 67 before main's `Later` and `Back`, and 69 before main's `HarnessArchive` and `HarnessRestoreCopy`: never released there) |
| `ServerMsg` | 72 | `Stop` | | this line (needs-engine) |
| `ServerMsg` | 73 | `Features` | | this line |
| `ServerMsg` | 74 | `Offers` | | this line: another runner's room as its admission said it, JSON, for owners choosing where to probe; to a runner that named `offers` |
| `ServerMsg` | 75 | `Place` | | this line: own an agent session's start, JSON, to a runner that named `place.sessions` |
| `ServerMsg` | 76 | `Copies` | | this line: a runner's rules for the copies it keeps and its ask to let go now, JSON, to a runner that named `reach.keep` |
| `ServerMsg` | 77 | `Skills` | | this line: installed skills (what a machine lays out, which session has which) or a folder to read, JSON, to a runner that named `skills` |
| `ServerMsg` | 78 | `SkillFile` | | this line: a piece of an installed package's file a runner asked for, to a runner that named `skills` |
| `ServerMsg` | 79 | `HarnessMailTransfer` | | this line: durable journal transfer phase, to a runner that named `mail-transfer` |
| `ServerMsg` | 80 | `HarnessHistoryFor` | | main (kiln plan 01a1d2c16eb074f19cf7ae7f1025c0be step 5): a machine's past sessions for a person, JSON, to a runner that named `harness.history-volumes` |
| `ServerMsg` | 81 | `RunnerEngine` | | main (kiln plan 01a1dd2e…, P2.3), retired (the person's decision of 2026-11-23: each session chooses its engine): its place kept, as `AdoptPolicy` follows it; no server sends it, and a runner ignores it unread |
| `ServerMsg` | 82 | `AdoptPolicy` | | main (CP-T3.2): the room a hand-over's spool leaves on a runner's volume, JSON, to a runner that named `reach.adopt-policy` |
| `ServerMsg` | 83 | `Replay` | | main, withdrawn (kiln plan 01a1dd2e…, P7.1b: replays were never part of experiments): its place kept, as `Prebuild` follows it; no server sends it, and a runner refuses it as a kind it doesn't know, its `req` answered why |
| `ServerMsg` | 84 | `Prebuild` | | main (kiln plan 01a1dd2e…, P4.5): an Agentfile to build ahead of its sessions, JSON, to a runner that named `agentfiles.prebuild`; `{"end": <id>}`, a deleted Agentfile's builds to end, to one that named `agentfiles.prebuild.end` |
| `ServerMsg` | 85 | `Volumes` | | this line (kiln plan 01a1dd2e…, P6.2): agent volumes of a runner's microVMs' store listed by their names, or one cleared, JSON, to a runner that named `agents.volumes` |
| `ServerMsg` | 86 | `UserEnv` | | this line (docs/agents.md, "Environments"): which variables a runner's user has, by name and where each is set, JSON, to a runner that named `agentenv` |
| `ServerMsg` | 87 | `RunnerRole` | | this line (docs/agentic.md W10): a certificate in the runner's role for a runner's key and name, reissued over its link in place of its dual-usage one, PEM, to a runner that named `runner-role` |
| `ServerMsg` | 88 | `ConvoTransferOwnership` | | CP-T3.2: a staged native session move, addressed to its committed owner at an exact epoch; requires `convo-raft-move` |
| `ServerMsg` | 89 | `HarnessInstall` | | agy-t3code A12 to A18: how a runner's managed install of a harness stands, or one started, JSON, to a runner that named `harness.install` |
| `ServerMsg` | 90 | `HarnessAccount` | | agy-t3code A26 to A30, A46: a runner's Antigravity account, read, signed in or out, or its models read again, JSON, to a runner that named `harness.account` |
| `ServerMsg` | 65–68 | `Amphora`, `ReceivedV2`, `RetainedReceived`, `JobLogReplyV1` | | in flight (fb1bf362): collide; go after the last when they land |
| `reach::wire::Ask` | 0–11 | `Hello` … `Unread` | reach links | main |
| `reach::wire::Ask` | 12 | `Custody` | reach links | main (ci.md W27-R08; on a link at reach version `CUSTODY`, 2, or later) |
| `reach::wire::Ask` | 13 | `Features` | reach links | this line (it had 12 before main's `Custody`) |
| `reach::wire::Ask` | 14 | `Place` | reach links | this line |
| `reach::wire::Ask` | 15 | `RunWith` | reach links | this line (lb/history: a run with its sizes from history, only where `reach.sizes` was named on the link) |
| `reach::wire::Ask` | 16 | `HarnessSend` | reach links | this line (peer-to-peer routed harness message directly to the owning runner, only where `p2p-mail` was named) |
| `reach::wire::Ask` | 17 | `ConvoRaft` | reach links | this line (per-session conversation Raft message, only where `convo-raft` was named) |
| `reach::wire::Say` | 0–11 | `Welcome` … `Unread` | reach links | main |
| `reach::wire::Say` | 12 | `Custody` | reach links | main (ci.md W27-R08; on a link at reach version `CUSTODY`, 2, or later) |
| `reach::wire::Say` | 13 | `Features` | reach links | this line (it had 12 before main's `Custody`) |
| `reach::wire::Say` | 14 | `Place` | reach links | this line |
| `reach::wire::Say` | 15 | `Used` | reach links | this line (lb/history: what a run used, before its `Exit`) |
| `reach::wire::Say` | 16 | `HarnessSaid` | reach links | this line (answer to `Ask::HarnessSend`, only where `p2p-mail` was named) |
| `reach::wire::Say` | 17 | `ConvoRaft` | reach links | this line (per-session conversation Raft message, only where `convo-raft` was named) |

A line that lands takes the indexes after the last on main then, and moves its rows here in the same
change. This line's are numbered after main's at c9c48f77: main's `AgentMsg` 61 to 63 and `ServerMsg`
67 and 68 stay where main shipped them, and no released build ever carried this line's at their older
numbers, so the renumbering breaks nobody.

## Grants on the wire

A runner and a server that both announce `CAP_LEASES` (bit 62) treat each CI leg as a grant
(ci.md W05-R34, docs/needs.md §8), and name the grant in everything about the leg:

- **The grant** (`proto::Grant`): its leg, its attempt, and its fence: the epoch it was made in,
  then `n`, its number among that epoch's grants. `AssignV2` carries it (`fence`, `lease_ms`,
  `on_lease_loss`); `Stop` and `Refused` name one; `Renew` names each the runner holds, and
  `Renewed` the ones of those that aren't the runner's any more.
- **What the runner sends about a leg it holds a grant for**: its steps, events and result go whole
  inside `Fenced`, named by the grant; its output goes on a lane of its own, `fenced-logs` (lane
  10), as `FencedLog` frames (the grant, the step's index, the bytes), bulk as `logs`' frames are.
  The server tells fenced output from a `LogChunk` by its lane. What's kept to send again after a
  reconnect goes so too, to whichever server that is.
- **The server** takes what a grant sends only while it's the leg's live grant, that runner's
  (W05-R36), and the grant's tokens only then (W10-R03); the rest it refuses, counts
  (`kiln_ci_refused_writes_total`), and tells the runner once to `Stop` that grant. A runner
  without `CAP_LEASES` is fenced by runner: what it sends about a leg is taken while the leg is
  its own.
- **Epochs**: a runner doesn't apply an `AssignV2` or a `Stop` whose grant's epoch is older than
  the newest it has seen (it answers `StaleEpoch`), and doesn't take a `Renewed` from one
  (W05-R37).

## The lab

`tests/wire_lab.rs` puts it all together. It runs a server and three runners, with kiln's real net
layer between them and a hundred agent sessions streaming. Ten thousand commands come from the API
and from viewers' sockets: models to change to, and messages and skill runs under their ids. The
faults:
- each runner's link cut every few seconds;
- each side's channel frames dropped, sent twice and sent late: about one in 101 dropped by default
  (`WIRE_LAB_FRAMES`), one in 64 sent twice and one in 45 late;
- each runner killed (kill -9) and started again, then the server;
- viewers' sockets dropped and opened again, as a page reloads.

With `WIRE_LAB_GARBLE`, about one in that many of each side's channel frames is made a kind the
other doesn't know (`unknown=`), and as many garbled (`garble=`), on top of the rest. The checker
holds the commands and updates as before, and counts the frames made unreadable from the processes'
logs, which outlive their kills: those that came (the rest went below the channel with their
connections) must all have been refused, as the server's `kiln_wire_refused_total` and the runners'
own words say. kiln's CI runs it nightly on the eight seeds too.

The sessions all open before any streams, then stream a first turn of 2,000 lines each while the
commands come. A checker then holds every command to one answer and to one application at the
most: exactly one when it was answered taken, accepted or parked, none when it was refused. It
holds every update to the server's copy once and in order, and each viewer to its copy. At full
scale a run needs 200 faults and 100,000 updates. The lab runs on a seed (`WIRE_LAB_SEED`), which
picks the frames the faults hit and the moments the rest fall. kiln's CI runs it nightly on eight
seeds (`.kiln/wire-lab.yaml`). Run it with `cargo test -p kiln --features chaos --test wire_lab
--release`, which prints its counts and seed as it passes. Without `chaos` it has no faults to drive,
and cargo says so rather than running nothing.

At one frame in 11 dropped, the channel's repairs take most of its time. Updates come about three
times slower, and most commands wait past their 30 s for an answer. An item lost with nothing
after it waits out its patience (15 s for a runner's updates) before it goes again. A frame made
unreadable is made up for as one lost is: at one in 64 of each kind they about double the repairs,
and updates come about half as fast, so with them a run at full scale needs 50,000 updates, and
10,000 of those frames to have come.

Four edges are left, and the lab steers clear of each:
- **A message lost to a runner's crash.** A runner killed within half a second of its inbox
  taking a message loses it: the record of what the inbox took is written half a second after it
  changes. CP-T3.1's journal closes that.
- **A message a runner's crash hands its harness again.** A runner killed just after one of its
  sessions handed its harness a message that waited in its queue hands it again once it starts
  again: its record of the queue is written half a second after it changes. That's CP-T3.5's
  (docs/sends.md). The lab kills a runner once none of its sessions has handed its harness a
  message for a moment (1.5 s).
- **A command a runner's crash takes with it.** A runner killed after its session took a command,
  before its harness applied it (a model to change to, written to Claude Code and not yet read),
  loses it, though it was answered taken. A harness applies one within milliseconds, but nothing
  journals it yet. The lab sends a runner nothing for a moment before its kill, and kills it only
  once every model change it was sent has been answered, a moment before: with frames made
  unreadable, the channel's repairs can bring one seconds after it was sent.
- **A command sent again to a restarted server goes on again.** The server's command ids live in
  its memory, so an unanswered command sent to the server that starts again is new to it.

## Runner to server: `AgentMsg`

| Message | Class | Why | Today |
|---|---|---|---|
| `Hello` | handshake | The runner says who it is and what it runs. | Answered by `Welcome` or `Refused`. |
| `Heartbeat` | telemetry | Free slots and running jobs, to a server from before `CAP_LEASES` alone: as they change, and while legs run every 10 s, that server's own cadence (it renews a leg's grant only from a heartbeat naming it, on a lease it doesn't say). | As its class says. |
| `Sample` | telemetry | The machine's load, as something moves it: a run's start or end, the OS's word on its pressure, clocks or power (runners.md, "Pace"), a connection. Never on a clock. | As its class says. |
| `JobStarted` | answer | Answers an `Assign`: the leg runs here. | Not acknowledged as a frame. |
| `StepStarted` | stream | A v1 leg's steps, in order. | Not kept across a reconnect. |
| `StepFinished` | stream | A v1 leg's steps, in order. | Not kept across a reconnect. |
| `JobFinished` | stream | A leg's result: its stream's last item. | Kept until `Received` and sent again after a reconnect (`CAP_RECEIVED`). |
| `JobSample` | telemetry | A running leg's memory and CPU. | As its class says. |
| `Reject` | answer | The NACK of an `Assign`: the runner couldn't take the leg, and why. | Not acknowledged as a frame. |
| `TermOutput` | stream | A terminal's output, in order. | On the channel: a stream per terminal (`t:<terminal>#<boot>.<gen>`), kept until the server has it, sent again after a cut, its viewer kept attached through it. A stream that starts over starts with the terminal's replay, and its viewer is repainted. Without the channel: not kept across a reconnect; a viewer attaches again (`TermAttach`). |
| `TermExit` | stream | A terminal's last item. | On the channel: its stream's last item. Without it: not kept across a reconnect. |
| `TermList` | state | The terminals still running here. | Sent on every connect, not acknowledged. |
| `TermReplay` | answer | Answers `TermAttach`. | As its class says. |
| `AiSessions` | state | The AI sessions found running on this machine. | Sent when they change, not acknowledged. |
| `AiTranscript` | answer | Answers `AiTranscript`. | As its class says. |
| `Harness` | stream | A session's updates, in order, a stream per session. | On the channel: a stream per session (`s:<session>#<boot>.<gen>`), each update kept until the server has applied it, sent again after a cut from where the server has it. The session goes whole only when its stream starts: at its start, or once a server that restarted lost it. Without the channel (an older runner or server): fire-and-forget, and every connect sends every session whole. On the channel, an update the runner took in from its harness ends with `taken_us`: how long before its frame was made the runner took it in, in microseconds on the runner's own clock (`crate::wire::stamp`). The server reads it off before the update and observes it as the `runner` leg of `kiln_runner_wait_leg_seconds`; an older server lets it go as a field it doesn't know. |
| `HarnessInventory` | state | The sessions this machine runs and the harnesses it offers, and each session's epoch there (`epochs`, new: the server tells such a copy left behind, its session gone on elsewhere at a later epoch, to let go of it; ci.md W27-R08). | Sent on every connect, not acknowledged. |
| `AiView` | answer | Answers `AiView`. | As its class says. |
| `Instance` | handshake | Which runner process of its machine this connection is. | As its class says. |
| `Build` | handshake | The build and what it can do. | As its class says. |
| `UpgradeLog` | stream | An upgrade's output. | Not kept across a reconnect. |
| `UpgradeDone` | answer | Answers `Upgrade`. | As its class says. |
| `HarnessTaskOutput` | answer | Answers `HarnessTaskOutput`. | As its class says. |
| `DirList` | answer | Answers `DirList`. | As its class says. |
| `HarnessHistory` | answer | Answers `HarnessHistory` and `HarnessHistoryFor`. | As its class says. |
| `Sync` | carried (repo sync's Raft) | Repo sync: hyper-raft acknowledges and resends its own messages. | As its class says. |
| `FrontDoorStatus` | state | The machine's front door. | Sent on every connect and change, not acknowledged. |
| `HeadroomStatus` | state | The machine's headroom: its targets, window, held and paced work (docs/headroom.md). | Sent on every connect and when what it decides changes, not acknowledged. |
| `JobEvent` | stream | A v2 leg's events, numbered per leg (`seq`). | Kept until `Received` and sent again after a reconnect (`CAP_RECEIVED`). |
| `Facts` | state | What the runner is: OS, CPUs, tools and so on. | Sent on connect, when asked, and as what they're found from changes (ci.md W13-R01). |
| `Reach` | carried (reach link) | A frame of a link between two runners, relayed. The link's ends frame it. | As its class says. |
| `ReachHello` | state | This runner's reach identity. | Sent on every connect. |
| `ReachAsk` | ask | A question for the server, answered by `ReachAnswer`. An agent session's act (a kiln operation its MCP server calls, a page's answer, or `act`: a run on another machine asked before it's done), from a runner announcing `CAP_CUSTODY` that holds the session's key, carries beside it, as `act`, the act signed with that key at its epoch (ci.md W27-R08): the server takes it only from the session's holder now, and refuses it, answering why, from any other. Or `op: "custody"` with a peer's name (the Transfers plan's step 12): which process of that peer takes reach, by its identity's URI, so the holder of an object the peer fetches signs its hand-on to that process. The directory (`op: "directory"`) says each runner's reach version (`reach_version`). | As its class says. `custody` is new: a server from before doesn't know it, the runner hears no URI and signs nothing for that peer. `reach_version` is new and optional: none from a server from before, and a link then opens at 1. |
| `Convo` | carried (conversation feed) | The runner's conversation store, fed to the server's. Each batch goes with its giver's hand-on of it, by the SHA-256 of its rows (`hand_on` on `Msg::Batch`'s first part; ci.md W27-R08, the Transfers plan's step 12): the taker hashes what came before it takes any of it, refuses a batch that isn't what was handed on, and signs its receipt of one that is. | Acknowledged and resent by number (`convo/feed.rs`). `hand_on` is new and optional JSON: a taker from before ignores it, and a giver from before sends none. |
| `UpdatePrefs` | state | Whether this machine takes upgrades. | Sent on every connect and change. |
| `Power` | state | The machine's battery. | Sent as it connects, and when the OS says its power source or charge moved and what it reads changed. |
| `Answer` | answer | Answers `Diagnose`, `Repair`, `Preview` or `Workspace`. | As its class says. |
| `HarnessFileData` | answer | Answers `HarnessFileRead`. | As its class says. |
| `StreamFrame` | media | A streamed page's picture and sound. | As its class says. |
| `StreamEvent` | stream | What a stream says: opened, navigated, closed. | Not kept across a reconnect. |
| `PortOpened` | answer | Answers `PortOpen`. | As its class says. |
| `PortData` | carried (port window) | A port's bytes, at most a window ahead of `PortAck`. | As its class says. |
| `PortAck` | ack | Opens the server's window on a port. | As its class says. |
| `PortClose` | carried (port window) | A port's end. | As its class says. |
| `Executor` | answer | Answers `Executor`. | As its class says. |
| `Undeployed` | answer | Answers `Undeploy`. | As its class says. |
| `Caps` | handshake | What the runner can do, in 64 bits (`Build`'s 32 ran out): `CAP_WIRE` says it keeps the channel, `CAP_INBOX` that its sessions have inboxes (CP-T3.2). | New: sent from plan step 3. |
| `Wire` | carried (the channel) | A frame of the channel: numbered items carrying other messages, their ACKs and NACKs, wants, and what each side has after a reconnect. | New: `crate::wire::channel`. |
| `Cluster` | carried (the cluster group) | The runner's learner of the cluster group (docs/p2p.md, P2): hyper-raft's messages, which it acknowledges and resends, and asks for where the server's records are before a read, saying whether it checks the log's checkpoints (docs/ci.md W27-R08). | As its class says: a read whose ask goes unanswered in 2 s goes to the server. |
| `NetDrops` | telemetry | What the runner's QUIC layer let go before it reached the wire, by lane and reason, counted from its start: each supersedes the last ("Loss below the channel"). | Sent as its QUIC layer lets a frame go, once it changed, and as it connects, to a server announcing `CAP_NET_DROPS`. |
| `HarnessHandOver` | stream | An agent session packed for the machine's newest runner process, in pieces: the server passes it on as `HarnessPackage`. | New: to a server announcing `CAP_HANDOVER`, on the conversation lane. |
| `HarnessAdopted` | answer | Whether the runner took over a session an older process of its machine handed it: that process lets go of it, or goes on with it. | New: to a server announcing `CAP_HANDOVER`. |
| `WorkState` | state | What the runner holds warm: each lane's workspaces and how long its legs took there, for placement (ci.md W24-R18). Each supersedes the last. | New: as it connects, and once it changed, by this runner process or another of its machine (their records' writes), to a server announcing `CAP_WORK`. |
| `AgentLimit` | state | The most agent sessions the machine has at work at once, and where that comes from: set from the server, its config, or kiln's default (agents.md, "How many agents a machine runs"). Each supersedes the last. | New: as it's welcomed and whenever it changes, to a server announcing `CAP_AGENT_LIMIT`. |
| `Identity` | ask | A CSR for a key the runner process made and keeps: for itself, an agent session it holds at an epoch, or a leg it runs (ci.md W27-R01). A leg's says the leg signs (`signs`, optional: ci.md W27-R05, R06). An agent session's at the epoch a hand-over raised it to carries the hand-on its package brought and the process's receipt for it, signed with the key asked for (W27-R08): the server records both before the epoch rises, and certifies the key only then. The server answers with `Identity`. | New: on each connection for the process's own, to a server announcing `CAP_IDENTITY`. |
| `Observe` | carried (observe's group) | The runner's replica of observe's group (docs/observe.md §5): hyper-raft's messages, which it acknowledges and resends, and the writes it takes, offered to the leader until they commit. | Only from a runner announcing `CAP_OBSERVE`, on lane 5. |
| `Unread` | ack | A frame of the server's the runner couldn't read: on which wire, what it was, why, how many more went untold before it, and the agent session it was about, when that much of it could be read ("What can't be read"). The server notes it against the runner, and on that session's page too. | New: to a server announcing `CAP_UNREAD`. |
| `LinkUnread` | ack | A message on a reach link the runner couldn't read: the runner that sent it (the link's other end), the link, what it was, a code and why ("What can't be read"). The server notes it against that runner, as the relay knows the link's ends, on both runners' pages. | New: to a server announcing `CAP_UNREAD`. |
| `LegResults` | stream | A leg's records, signed as the leg on its runner at its end under the server's delegation of it: a JSON array of Sigstore bundles, its results (kiln's statement of each step's end, each log by its chunks' chain, each report it uploaded, and its conclusion) and its custody records (a receipt of each thing it received, then its hand-on of what it made; ci.md W27-R05). | New: before its `JobFinished`, and again with it until `Received`, to a server announcing `CAP_LEG_SIGNS`. |
| `LegSignature` | answer | Answers `SignAsLeg`: the provenance kiln wrote of what the leg built, signed as the leg, or why it isn't (ci.md W27-R06). | New: to a server announcing `CAP_LEG_SIGNS`. |
| `Custody` | stream | A signed custody record of one of its sessions' hand-overs (ci.md W27-R08): its hand-on, as it hands the session on (the package carries it too), which the server takes once, by its digest; a hand-over's word it refused, not being the process it was for; or an act of one of its sessions it didn't do, the server out of reach (`refused_act`). Or the runner process's own records of a leg's inputs (ci.md W27-R08, the Transfers plan's step 11): its receipt of each of kiln's hand-ons of them and its hand-on of each to the leg's executor, signed as itself at the leg's end, ahead of the leg's `LegResults`; or its receipt of other bytes than kiln handed on, which the server records as the break at that hop. The server records both. Or what it refused that another runner handed it over a reach link (`refused_hop`: `{what, from, why}`; a sync's workspace, a run or its output that isn't what was handed on, or came with no hand-on; the Transfers plan's step 12), which the server keeps with its refusals. | New: to a server announcing `CAP_CUSTODY`; a record kept and sent again after a reconnect, a refusal sent once. A server from before step 12 refuses `refused_hop` as an unreadable record, as it does any it can't read. |
| `Machine` | handshake | The machine this runner is, said before `Instance` and `Hello` on every connection: a runner whose certificate carries a name from before is keyed by this id from its `Hello` on (machines.md, "One record a machine"). | New. A job's pod never sends it. An older server skips it, as it skips `Caps`. |
| `Admit` | handshake | Admission (resilience.md R5): the first thing a runner says on every connection, before `Machine`, so the server takes runners back only as fast as it can. Admitted, its `Machine`, `Instance` and `Hello` follow as ever; over the limit, it's told its turn (`Later`) and what its connection sends is let go until it closes. | New. An older server skips it, as it skips `Machine`. A runner from before never sends it and is taken as before. |
| `Settled` | handshake | Admission: what the runner sends on its `Welcome` (what it held, its jobs' events and results, its terminals, its sessions' inventory and first updates) is out: its admission ends, and what it took is learned. | New: to a server announcing `CAP_ADMISSION`. |
| `Renew` | telemetry | The grants the runner holds, each named by its leg, attempt and fence (ci.md W05-R34): every leg it runs, or whose result the server hasn't said it has. Each lives a lease from when the server takes this; the next stands in for a lost one. | New: as it's welcomed and, while it holds grants, two RTOs of its `Renew`s' answers (RFC 6298) before the earliest of their lease ends (ci.md W05-R37), in place of `Heartbeat`, to a server announcing `CAP_LEASES`; answered by `Renewed`. |
| `Refused` | answer | `Reject` naming the grant it refuses (W05-R34): a refusal that comes late, after the leg was granted again, refuses nothing. | New: to a server announcing `CAP_LEASES`. |
| `Fenced` | stream | What the runner sends about a leg it holds a grant for (its steps, events and result), carried whole and named by its grant (W05-R34), so what a grant that isn't the leg's sends is told from what its grant sends. | New: to a server announcing `CAP_LEASES`, kept and sent again after a reconnect as what it carries is. |
| `Features` | handshake | The features the runner speaks, by name (docs/wire.md, "Named features"): every name it says, superseding the last list. | New: to a server announcing `CAP_FEATURES`, once its `Caps` said so, and again when they change. |
| `Offers` | state | What the runner's admission holds, as a hint for the offers view (docs/needs.md E5): budget, room, its line by class, quotes, its own runs waiting. Sent when a decision-relevant value changes, never per sample. | New: to a server that named `offers`. |
| `Placed` | answer | An owner's word on an agent session's start the server asked it to place (`ServerMsg::Place` `req`): its answer as it changes, `go` with its runner and claim, or `fallback`. | New: from runners that named `place.sessions`. |
| `Skills` | state | Installed skills on the runner (`crate::skills::heard`, JSON): the files it lacks (`want`), each package's state there (`states`: fetching, setting up, ready, needs a tool, failed), or a folder's files it was asked to read (`read`). The newest states win; a want is asked again as each manifest comes. | New: to a server that named `skills`. |
| `SkillFile` | answer | A piece of a file of a folder the server asked the runner to read for skills, by its SHA-256, at its offset; the last says so. | New: to a server that named `skills`. |
| `HarnessMailTransfer` | command, refused while away | Offer, readiness, adoption or abort for one exact fenced journal manifest. | Current authenticated custodian and expected destination only; durable phase acknowledges it. |
| `Prebuilt` | state | Where a build of an Agentfile the server asked ahead of its sessions is (`agentfiles::prebuild::Said`, JSON: `{agentfile, version, harness, how}`, `how` `{state: "building"}`, `{state: "done", image}` with its image pinned by its digest, or `{state: "failed", why}` in Shards' words or kiln's): building as it begins, done or failed as it ends. The server moves the row of the version it names forward only (queued, building, then done or failed). | New: to a server that named `agentfiles.prebuild`, answering its `Prebuild`. |
| `RunnerRole` | handshake | The runner took the certificate the server reissued it in the runner's role (`serial`, hex): it keeps it where it reads its certificate as it starts and presents it from its link's next connection on, so the server records the one it connected with superseded and refuses it from then on (docs/agentic.md W10). | New: to a server that named `runner-role`, answering its `RunnerRole`. |
| `HarnessForward` | answer | A message the server routed to the runner (`HarnessSend` with its `route`) for a session it doesn't hold: it moved on, or was never there (docs/sends.md, "Routed to its session"). In place of a `no_session` refusal, its JSON as it came with its route a hop further; the server sends the words it routed there (never what the runner says they were) on to where the session is now, whose inbox answers the sender. A forward of a message the server didn't route to that runner, or whose answer it no longer waits for, is let go of. | New: only for a message that came with a route, which only a server that named `mail-route` sends. |
| `HarnessRouteReceipt` | answer | Answers a routed `HarnessSend` carrying a request nonce with the targeted runner's committed custody receipt. | New: to a server that named `mail-route-receipt`. |

## Server to runner: `ServerMsg`

| Message | Class | Why | Today |
|---|---|---|---|
| `Welcome` | handshake | The server takes the connection. | As its class says. |
| `Refused` | handshake | The server refuses it, saying why. | As its class says. |
| `Assign` | command, refused while away | A v1 leg to run. A runner that's away gets none, and the scheduler gives it to another. | On the channel ("Commands"): answered once taken, then by `JobStarted` or `Reject`. |
| `Cancel` | command, parked | A leg to stop. A leg still running when its runner is back must stop then. | On the channel ("Commands"): answered once applied. |
| `Drain` | command, parked | Take no more jobs. | On the channel ("Commands"): answered once applied. |
| `TermOpen` | command, refused while away | A terminal to open. | On the channel ("Commands"): answered once applied; refused at once while away. |
| `TermInput` | command, refused while away | Keystrokes, never replayed later. | On the channel ("Commands"): answered once typed; refused at once while away, never typed later. |
| `TermResize` | state | A terminal's size: the newest wins. | On the channel ("Commands"), parked: the newest goes, answered once taken. |
| `TermClose` | command, parked | A terminal to close. | On the channel ("Commands"): answered once applied. |
| `TermAttach` | ask | Answered by `TermReplay`. | As its class says. |
| `AiTranscript` | ask | Answered by `AiTranscript`. | As its class says. |
| `HarnessOpen` | command, refused while away | An agent to start. One started later than asked would surprise. | On its runner's live command stream: opened once its runner says it started it; a refusal (`unsupported`, `malformed`, `refused`) is its caller's error. |
| `HarnessCmd` | command, as its `Command` says | Carries one `Command`. A hand-over's word (a local `MoveTo`, `HandedOver`) to a runner announcing `CAP_CUSTODY` carries beside it, as `word`, the server's signature naming the process it's for and the epoch it holds the session at (ci.md W27-R08): any other process refuses it. | On its runner's command stream, live or parked as its command says. Its caller gets its runner's answer: `Sent::Taken`, `Rejected` (`unknown` for a session the runner doesn't have), `Unanswered` or `Parked` (`harness/registry.rs`). A message goes as `HarnessSend` instead, to a runner with an inbox. |
| `HarnessClose` | command, parked | A session closed while its machine was away must still close once it's back. | On its runner's parked command stream. A runner that doesn't have the session answers `unknown`, and the server lets its copy go. |
| `AiView` | ask | Answered by `AiView`. | As its class says. |
| `HarnessFile` | command, parked | A piece of a file a message carries, kept with the message. | Still sent beside its message on the terminal lane, in order with `HarnessSend`. It moves onto the channel with messages (T3, CP-T3.3). |
| `Retire` | command, parked | An older runner process may stop. | On the channel ("Commands"): answered once applied. |
| `Upgrade` | command, refused while away | Upgrade the runner. The updater tries again on its own schedule. | On the channel ("Commands"): answered once taken, then by `UpgradeDone`. |
| `HarnessTaskOutput` | ask | Answered by `HarnessTaskOutput`. | As its class says. |
| `DirList` | ask | Answered by `DirList`. | As its class says. |
| `HarnessHistory` | ask | Answered by `HarnessHistory`. | As its class says. |
| `Sync` | carried (repo sync's Raft) | Repo sync. | As its class says. |
| `FrontDoor` | state | The front door's settings and certificate. | On the channel ("Commands"), parked: the newest goes, answered once taken. Sent on connect and change. |
| `Headroom` | state | The machine's headroom settings (docs/headroom.md). | Sent on connect and on change; the runner keeps them. |
| `AssignV2` | command, refused while away | A v2 leg to run, as `Assign`. To a runner announcing `CAP_LEASES`, with its grant (ci.md W05-R34) in JSON fields an older runner doesn't read: `fence` (`epoch`, `n`), `lease_ms`, `on_lease_loss` (`finish`, a CI leg's, or `stop`). | On the channel ("Commands"): answered once taken, then by `JobStarted` or `Reject`. |
| `SecretsFor` | command, parked | A running leg's secrets. A leg still running when its runner is back needs them. | Fire-and-forget. |
| `JobTerminalOpen` | command, refused while away | A terminal into a leg. | On the channel ("Commands"): answered once applied; refused at once while away. |
| `KeepRelease` | command, parked | A kept leg may be cleaned up. | On the channel ("Commands"): answered once applied. |
| `ProbeFacts` | ask | Answered by `Facts`. | As its class says. |
| `Reach` | carried (reach link) | A frame of a link from another runner. | As its class says. |
| `ReachAnswer` | answer | Answers `ReachAsk`. | As its class says. |
| `KeepExtend` | command, parked | Keep a kept leg longer. | On the channel ("Commands"): answered once applied. |
| `JobRerunStep` | command, refused while away | Run a kept leg's step again. | On the channel ("Commands"): answered once applied; refused at once while away. |
| `JobExec` | command, refused while away | Run a command in a leg's shell. | On the channel ("Commands"): answered once applied; refused at once while away. |
| `Convo` | carried (conversation feed) | The feed's answers. | As its class says. |
| `HarnessPackage` | command, refused while away | A moving session's package. A move goes only to a machine that's up. | On its runner's live command stream, in pieces of 768 KiB, each answered before the next goes. A move whose machine goes away midway says so. |
| `HarnessRelease` | command, parked | A machine that comes back must let go of a session that went on elsewhere. | On its runner's parked command stream. |
| `UpdateAvailable` | state | The newest kiln for this machine. | On the channel ("Commands"), parked: answered once taken. Sent once per commit. |
| `Diagnose` | ask | Answered by `Answer`. | As its class says. |
| `Repair` | ask | Answered by `Answer`. | As its class says. |
| `HarnessFileRead` | ask | Answered by `HarnessFileData`. | As its class says. |
| `StreamOpen` | command, refused while away | Stream a page. | On the channel ("Commands"): answered once applied; refused at once while away. |
| `StreamControl` | command, refused while away | What a viewer asks of a stream. | On the channel ("Commands"): answered once applied; refused at once while away. |
| `StreamInput` | command, refused while away | What a viewer did, never replayed later. | On the channel ("Commands"): answered once applied; refused at once while away. |
| `StreamClose` | command, parked | Close a stream. | On the channel ("Commands"): answered once applied. |
| `Preview` | ask | Answered by `Answer`. | As its class says. |
| `PortOpen` | ask | Answered by `PortOpened`. | As its class says. |
| `PortData` | carried (port window) | Bytes for a port. | As its class says. |
| `PortAck` | ack | Opens the runner's window on a port. | As its class says. |
| `PortClose` | carried (port window) | A port's end. | As its class says. |
| `Workspace` | ask | Answered by `Answer`. | As its class says. |
| `Executor` | ask | Answered by `Executor`. | As its class says. |
| `Received` | ack | The server has a leg's result. | As its class says. |
| `Undeploy` | command, parked | Take down a deployment. Answered by `Undeployed`. | On the channel ("Commands"): answered once taken, then by `Undeployed`. |
| `Caps` | handshake | What the server can do, in 64 bits, to a runner that said `CAP_WIRE`. | New: sent from plan step 3. |
| `Wire` | carried (the channel) | A frame of the channel, as the runner's. | New: `crate::wire::channel`. |
| `Cluster` | carried (the cluster group) | To the runner's learner: join or leave the group (said again on every connect), hyper-raft's messages, where the server's records are, and, to a learner that checks them, checkpoints of the log (docs/ci.md W27-R08). | As its class says. |
| `Kept` | state | What the server's copy of each of the runner's sessions has, said in digests, so a stream the runner starts sends only what the copy lacks ("Restarts", above). | Sent before `Welcome` to a runner that keeps the channel, 32 sessions a frame. |
| `HarnessSend` | command, parked | A message (or a skill run) for an agent session, for the epoch the server last heard it's at: its id made once, its inbox takes it once, refuses it typed (a stale epoch named), and answers either way (CP-T3.2, docs/sends.md). To runners that say `CAP_INBOX` in their `Caps`. | T3: answered (`Update::Inbox`); while its runner is away it's refused at once, until CP-T3.3 parks it. |
| `AgentLimit` | state | What a person set from the server for the most agent sessions the machine has at work at once, over its config's; none set, its config's (or kiln's default) holds (agents.md, "How many agents a machine runs"). | On the channel ("Commands"), parked: the newest goes, answered once taken. Sent as the runner says `CAP_AGENT_LIMIT` and whenever it changes; the runner keeps it for its restarts. |
| `Identity` | answer | The certificate kiln's CA issued for an `Identity` the runner asked for, or why there's none (ci.md W27-R01). A leg's comes with the server's delegation of the leg, by its digest (`delegation`, optional: ci.md W27-R05). | New: to runners that say `CAP_IDENTITY`. |
| `Observe` | carried (observe's group) | To the runner's replica: hyper-raft's messages, and the leader's word on the writes it took. | Only to a runner announcing `CAP_OBSERVE`, on lane 5. |
| `Unread` | ack | A frame of the runner's the server couldn't read: on which wire, what it was, why, and how many more went untold before it ("What can't be read"). | New: to runners announcing `CAP_UNREAD`. |
| `ReachRefused` | carried (reach link) | A reach frame of the runner's the relay refused: its link, the runner it was for, why in a code (`taken`, `to_itself`, `too_many`, `not_offered`, `not_accepted`, `not_connected`, `closed`) and in words. | New: to runners announcing `CAP_UNREAD`, in place of `Reach`'s `close`. |
| `Freeze` | command, refused while away | A running leg frozen where it runs, or let go on (Pause and Resume, ci.md W26-R22): its steps' processes stopped, its job container paused, its time limit stopped. A pause that waited for its runner to come back would stop the job later than the person asked. | New: to runners announcing `CAP_FREEZE`, on the channel ("Commands"): answered once done, refused saying why (no such leg there, or one it can't stop in place). |
| `SignAsLeg` | ask | The provenance kiln wrote of what a leg built, for the leg to sign as itself once it's of what its attest step reported (ci.md W27-R06). Answered by `LegSignature`. | New: to runners that say `CAP_LEG_SIGNS`. |
| `Custody` | ask | Work kiln handed one of the runner's agent sessions (a plan's step, a subagent's task, what a person handed off): its hand-on, whose receipt the process holding the session signs as the session's next turn starts (ci.md W27-R08). Answered by a `Custody` record. Or kiln's hand-ons of a leg's inputs to the runner process running it (`{leg, hand_on: [..]}`: its assignment and its commit, as kiln certifies the leg; the Transfers plan's step 11), whose receipts that process signs at the leg's end. | New: to runners that say `CAP_CUSTODY`; sent again for work not yet received when the runner says what it holds. A runner from before step 11 ignores the `leg` shape. |
| `Later` | handshake | Admission (resilience.md R5): the server is over its limit, so the runner closes its link and dials again at its turn, at a point it draws within the turn's width (one admission's time on the server). Its turn is kept for it: back at it, it's admitted. | New: only to runners that said `Admit`. |
| `Back` | handshake | The server's drain (resilience.md C3, step 5): it's going down and expects to answer again in so long (its restarts', learned), the runner's turn among its runners after that; the runner closes its link and dials then, instead of a server that's down. | New: to runners announcing `CAP_ADMISSION`; the server waits for them to close, as long as the transport's idle timeout at most. |
| `HarnessArchive` | command, refused while away | Archive a session with a durable retained transcript and workspace, or restore its native session. A failed restore keeps the archive. Automatic archive sets `only_if_quiet`: the owning process drains accepted commands and checks current work under its archive fence before admitting the stop. | Only to its owning process announcing `CAP_HARNESS_ARCHIVE`; acknowledged after the retained archive or restored active state is durable. Never translated to destructive `HarnessClose`. |
| `HarnessRestoreCopy` | command, refused while away | Explicitly start a fresh native session carrying the retained conversation. Used when native restore is unavailable, after the person chooses saved-copy continuation. | Only to its owning process announcing `CAP_HARNESS_ARCHIVE`; failed context installation leaves the archive available for retry. |
| `Renewed` | telemetry | The answer to a `Renew` (ci.md W05-R34): the lease each grant it named lives from when the server took it, the server's epoch, and the grants it named that aren't the runner's any more (lost, or granted again). The next stands in for a lost one. | New: to runners announcing `CAP_LEASES`. |
| `Stop` | command, parked | `Cancel` naming the grant to stop (W05-R34): a runner running another of the leg's grants lets that one be. | New: to runners announcing `CAP_LEASES`, on the channel ("Commands"): answered once applied. |
| `Features` | handshake | The features the server speaks, by name ("Named features"). | New: to runners announcing `CAP_FEATURES`, after `Caps`. |
| `Offers` | state | Another runner's room as its admission last said it (`{runner, epoch, seq, room}`, JSON), for this runner's owner to choose where to probe by (docs/needs.md E5). A hint, never a claim: the newest of each runner's wins. | New: to runners that named `offers`, when a runner's hint changed something decided by. |
| `Place` | ask | Own an agent session's start (docs/needs.md E5): place it among the machines that can run its harness, as this runner's owner places its runs, or let it go. Answered by `Placed` until it's told to go; the server waits on no deadline, and a lost link ends the wait at once. | New: to runners that named `place.sessions`. |
| `Copies` | state | This runner's rules for the copies of other runners' trees it keeps and the last ask to let go now, as its keeper's report's answer carries them (`reach::keep::Answer`, JSON; docs/reach.md §5.1): its keeper looks at once. The newest wins. | New: to runners that named `reach.keep`, when rules are set or an ask is made. |
| `Skills` | state | Installed skills (`crate::skills::place::Manifest`, JSON): every package the machine lays out and which of its sessions has which; or a folder to read for skills, answered by `AgentMsg::Skills` and `AgentMsg::SkillFile`. The newest wins. | New: to runners that named `skills`, as installs and sessions change and on every connect. |
| `SkillFile` | answer | A piece of an installed package's file the runner asked for (`AgentMsg::Skills` `want`), by its SHA-256, at its offset; the last says so. | New: to runners that named `skills`, in pieces of 512 KiB. |
| `HarnessMailTransfer` | command, refused while away | Apply the authoritative durable transfer phase for one exact manifest. | Persisted destination readiness precedes source permission to send; Committed precedes activation. |
| `HarnessHistoryFor` | ask | `HarnessHistory` for a person (`aisessions::Asked`, JSON: `{kind, limit, person}`, the person whoever asked the server): the machine's past sessions with those kept in that person's microVM volumes there, each saying it ran in one (`isolation`). Answered by `HarnessHistory`. | New: to runners that named `harness.history-volumes`; a runner that didn't is asked `HarnessHistory`, and lists its own alone. |
| `RunnerEngine` | state | Retired (the person's decision of 2026-11-23: each agent session chooses its engine, and a runner has none): sent by no server; a runner passes it on unread and ignores it. It carried what a runner's owner set for how it ran new sessions, on a server from before. | As its class says. |
| `AdoptPolicy` | state | The room a hand-over's spool leaves on this runner's volume (`harness::moving::stream::Told`, JSON: `{disk_floor}`, the operator's `[ci.scheduler.admission] disk_free` in bytes, or null for none set): its reach node takes sessions over from other machines under it (docs/reach.md §8), and forgets it as its server drops. Until it knows it, it refuses every hand-over. The newest wins. | New: to runners that named `reach.adopt-policy`, as they name it (each time they connect). |
| `Replay` | ask | Withdrawn (P7.1b): sent by no server; a runner refuses it as a kind it doesn't know, answering its `req` why. | As its class says. |
| `Prebuild` | command, parked | Build an Agentfile ahead of its sessions (`agentfiles::prebuild::Ask`, JSON: `{agentfile, version, harness, text, secrets?}`): its text at a version, beside kiln's harness directory for one of kiln's harnesses, given the secrets it names (P4.7), into the store the runner's microVMs boot from, as a session of that harness builds it there, so the session that starts after it builds nothing. Answered by `Prebuilt` as it goes. | New: to the newest process of a runner that named `agentfiles.prebuild`, at each save of the Agentfile (or of an agent definition naming it), and again for those not done or failed each time one of its processes names the feature. |
| `Volumes` | ask | An agent's volumes on the runner's microVMs (`agentdefs::volumes::Ask`, JSON: `{"list": {stores}}`, the store names asked, or `{"clear": {store}}`): those of the names asked that its store keeps, each with the bytes its files take, its bound, its charge and when it was made, or one cleared once no session holds it. Answered by `Answer` (`agentdefs::volumes::Answer`: `listed`, `cleared`, or `refused` with its cause: `in_use`, `unknown`, `bound`, `clearing`, `unsupported` where the machine keeps none, `failed`). | New: to runners that named `agents.volumes`; a runner that didn't isn't asked. |
| `UserEnv` | ask | Which variables the runner's user has (`harness::agentenv::Ask`, JSON: `{}`): each by name, with where it's set (`login_shell`, `launchd`, `systemd_user`, `pam`, `user_registry`, `system_registry`, `runner`), never a value. Answered by `Answer` (`harness::agentenv::Answer`: `{vars: [{name, sources}]}`). | New: to runners that named `agentenv`; a runner that didn't isn't asked. |
| `RunnerRole` | handshake | A certificate in the runner's role (clientAuth alone, PEM) for the runner's key and name, reissued over its link in place of the dual-usage one it connected with, which kiln issued before machines' certificates held their role (docs/agentic.md W10). The runner checks it is for its key and name, from its CA and in its role, keeps it, and presents it from its link's next connection on. | New: to runners that named `runner-role` and connected with such a certificate; another keeps its certificate until it names it. |
| `ConvoTransferOwnership` | command, refused while away | Transfers a staged native session's Raft ownership and provider state to its committed target runner at an exact epoch (CP-T3.2). | New: to runners that named `convo-raft-move`. |
| `HarnessInstall` | ask | How the runner's managed install of a harness stands, or one started (`harness::agy_install::Ask`, JSON: `{harness, start}`): Google's manifest read first where an install asks or an hour has passed since the last read. Answered by `Answer` (`harness::agy_install::Answer`: `{state}` with the install's phase, the version offered and the one installed, or `{error}`). | New: to runners that named `harness.install`; a runner that didn't isn't asked. |
| `HarnessAccount` | ask | The runner's Antigravity account (`harness::agy_account::Ask`, JSON: `"status"`, `{"sign_in": {method, key, project, location}}`, `{"follow": {flow, seen}}`, `{"answer": {flow, text}}`, `{"cancel": {flow}}`, `"sign_out"` or `"refresh"`): how it stands, a sign-in begun, followed (held until it has news past revision `seen`, `COMMAND_WITHIN / 2` at most), answered or cancelled, a sign-out, or its models read again. Nothing but a sign-in, a sign-out and a refresh starts agy. Answered by `Answer` (`harness::agy_account::Answer`: `{status}`, `{flow}` or `{error}`). It may carry an API key or a person's answer, which the runner wipes once read. | New: to runners that named `harness.account`; a runner that didn't isn't asked. |

## Commands to a session: `Command`

From the UI's session socket, the API and kiln's MCP operations. A command for a session on a runner
travels in `HarnessCmd`.

| Command | Class | Why | Today |
|---|---|---|---|
| `Send` | command, parked | A message. T3's: its inbox takes each id once and parks it for a runner that's away. | Its id made once and its inbox's answer (CP-T3.2, docs/sends.md); refused at once while its runner is away, until CP-T3.3 parks it. One without an id rides `HarnessCmd` instead, parked, unchecked. |
| `QueueEdit` | command, parked | Goes with the messages it edits (T3). | Fire-and-forget. |
| `QueueRemove` | command, parked | Goes with the messages it edits (T3). | Fire-and-forget. |
| `QueueMove` | command, parked | Goes with the messages it edits (T3). | Fire-and-forget. |
| `QueueSendNow` | command, refused while away | It interrupts the turn under way. | Fire-and-forget. |
| `QueueSteer` | command, refused while away | It steers the turn under way. | Fire-and-forget. |
| `Approve` | command, parked | Answers one approval by its id. One that no longer waits is NACKed unknown. | Fire-and-forget. |
| `Interrupt` | command, refused while away | An interrupt later would stop the wrong turn. | Fire-and-forget. |
| `ForceStop` | command, refused while away | As `Interrupt`. | Fire-and-forget. |
| `SetMode` | command, refused while away | The person sees it didn't apply, and sets it again. | Fire-and-forget. |
| `SetModel` | command, refused while away | As `SetMode`. | Fire-and-forget. |
| `SetEffort` | command, refused while away | As `SetMode`. | Fire-and-forget. |
| `SetSpeed` | command, refused while away | As `SetMode`. | Fire-and-forget. |
| `MoveTo` | command, refused while away | A move starts from a machine that's up. | Fire-and-forget. |
| `Moving` | command, refused while away | A move's progress note. | Fire-and-forget. |
| `HandedOver` | command, parked | How handing a session to the machine's newest runner process went: let go of it, or go on with it. Parked, so a process whose link dropped hears it once back, and never runs a session the newest took. | New: only to runners announcing `CAP_HANDOVER`. |
| `Control` | command, refused while away | A control's value, or an action. | Fire-and-forget. |
| `StopTask` | command, refused while away | Stops one task now. | Fire-and-forget. |
| `Restart` | command, refused while away | Starts the harness again now. | Fire-and-forget. |
| `Agentenv` | command, refused while away | A session's environment replaced (`{agentenv, restart}`: `harness::agentenv::Resolved` or none, its secrets' values opened; a stack resolved as one, its `id` the stack's ids joined by `+`), then its harness started again unless `restart` is false. kiln's server's alone: one from a client is refused. | New: to runners that named `agentenv`. |
| `Suggest` | ask | Answered by a `Reply` to its client. | As its class says. |
| `Snapshot` | ask | The whole session, for a server that lost track of it. A resume by revision replaces it. | Asked for by a server that restarted. |
| `StateRead` | ask | A bounded page or range of deferred session detail, at its field revision. | Reply to the requesting client; stale reads are refused. |
| `AtState` | command, refused while away | A queue action conditional on the owner's current queue revision. | Live owner only; stale actions are refused. |
| `Admit` | command, refused while away | An authenticated relay offers one immutable publication under current receiver credit. | Owner-only; the source commits body and lease before Accepted. |
| `MailAck` | command, refused while away | The relay committed this exact source receipt. | Owner-only; source keeps terminal journal until acknowledged. |
| `MailPeers` | command, refused while away | Authenticated peers with unresolved custody divide current receiver authority. | Owner-only; no peer creates extra byte authority. |
| `MailHandoff` | command, refused while away | Register an exact bounded wait response while preserving its original queue and lease. | Owner-only; native tool-result evidence establishes handoff. |
| `McpEnable` | command, refused while away | Switches an MCP server now. | Fire-and-forget. |
| `McpReconnect` | command, refused while away | As `McpEnable`. | Fire-and-forget. |
| `McpRefresh` | command, refused while away | As `McpEnable`. | Fire-and-forget. |
| `McpAuth` | ask | Answered to its client with the address to open. | As its class says. |
| `McpAdd` | command, refused while away | Runs the harness's own CLI now. | Fire-and-forget. |
| `McpRemove` | command, refused while away | As `McpAdd`. | Fire-and-forget. |
| `SkillView` | ask | Answered to its client. | As its class says. |
| `SkillRun` | command, parked | Delivered like a message (T3). | Through its session's inbox, as a message (CP-T3.2). |
| `SkillsReload` | command, refused while away | Reads the skills again now. | Fire-and-forget. |
| `StopTasks` | command, refused while away | Stops what runs now. | Fire-and-forget. |
| `Resume` | command, refused while away | Ends a pause now. | Fire-and-forget. |
| `AutoResume` | command, refused while away | A setting the person sets again if it didn't apply. | Fire-and-forget. |
| `PauseAt` | command, refused while away | As `AutoResume`. | Fire-and-forget. |
| `MaxSubagents` | command, refused while away | As `AutoResume`. | Fire-and-forget. |
| `MoveOnLimit` | command, refused while away | As `AutoResume`. | Fire-and-forget. |
| `LimitHold` | command, refused while away | The server works the hold out again once the machine is back. | Fire-and-forget. |
| `OwnEdits` | ask | Answered by a `Reply` to its client: what one who changed its files did alone (docs/agents.md, "One subagent's own edits"). | New: a session whose features have `own_edits` answers it. |
| `Pause` | command, refused while away | A person's pause of a session (its processes, held by its machine's pacer) or of one of its harness's subagents (held at its next tool call), or its end: they press it again if it didn't apply. The server sends a session's to the subagents kiln started under it too. | New. A runner from before it can't read it, and says so. |
| `Perms` | command, refused while away | What a person lets a session (and its harness's subagents) or one of those subagents do; they set it again if it didn't apply. The server narrows a session's to its parent's, and the subagents kiln started under it to it. | New. A runner from before it can't read it, and says so. |
| `Branch` | command, refused while away | A person's branch of a session, or of one of its harness's subagents: a new session on its machine from the conversation so far, beside it or of its own. They branch again if it didn't go. | New. A runner from before it can't read it, and says so. |
| `RemoveTask` | command, refused while away | A person's Remove of one of a session's harness subagents that ended: it leaves the session's tasks for good. They remove it again if it didn't go. | New: a session whose features have `remove_task` takes it. |
| `Override` | command, refused while away | A person's change of a live override of a session, in place: a port, an egress grant, a network or a volume (kiln plan 01a1dd2e…, P6b.4). Its session takes it as its own record, then its microVM and its harness, each as it can, and keeps it for its harness's every start. They make it again if it didn't apply. | New. A runner from before it can't read it, and says so. |
| `Reset` | command, refused while away | A session reset (`{by, why}`: who asked as kiln says it, and their words; docs/agents.md, "Reset"): what it has pending ends (each message it was sent and never finished cancelled, its queue, approvals and tasks; a pause, a hold, a move or switch waiting), its intake opens again, and its harness is killed and started again fresh on the same conversation. kiln's server's alone (`agents.reset`, which first cancels what kiln holds for it): one from a client is refused. | New: to runners that named `harness.reset`. |
| `MoveIsolation` | command, refused while away | Moves a running session between bare-metal host execution and microVM isolation while preserving its conversation state. | New: live command on the owning runner; refused while away. |

## Updates of a session: `Update`

From wherever a session runs to the server, inside `Harness`, and on to its viewers.

| Update | Class | Why | Today |
|---|---|---|---|
| `Open` | stream | A session's first item, and its first again after a reset. With `since`, it goes on from the copy the server has ("Restarts"). | As `Harness` (above). |
| `Closed` | stream | Its last item. | As `Harness`. |
| `State` | state | Its state: the newest wins. | As `Harness`. |
| `Meta` | state | Its harness's settings: the newest wins. | As `Harness`. |
| `Events` | stream | Timeline events, upserted by id. | As `Harness`. |
| `Changes` | state | Its whole changeset: each replaces the last. | As `Harness`. |
| `Stream` | stream | Text appended to a streaming event. | As `Harness`. |
| `Reply` | answer | Answers one client's ask. | As its class says. |
| `Inbox` | answer | What a session's inbox made of a message (`HarnessSend`): taken, a repeat with the first time's answer, or refused and why (CP-T3.2). | T3: rides the session's stream. Sent again after a server restart, it finds no waiter, or a retry's own waiter (CP-T3.3 gives each send a nonce). |
| `MailFlow` | answer | Current owner capacity and correlated admission, consumption, waiting or terminal receipt. | Named mail-flow peers; each event is fenced by publication token and source epoch. |
| `Reset` | stream | The timeline starts over (a snapshot follows). | As `Harness`. |
| `ChangesPatch` | stream | What changed in its changeset since the last one the server's copy took: the files set (each in place of the one with its key, or after the rest) and those gone. Only to a server that says `CAP_CHANGES_PATCH`, so a file an agent touches doesn't send every file's diff again; a snapshot has the whole changeset, its first frame whole and the rest as patches when it doesn't fit one. | As `Harness`. The server stores the whole changeset it makes. |
| `Archived` | stream | The session was archived cleanly without permanently ending it: removes it from active views without recording a terminal `Row::Closed` tombstone, so `agents.restore` can reopen the same session id. | As `Harness` (Bugbash #15). |

## The UI's sockets

The session socket's commands up are `Command`s, each classed in its own table. A client sends each
under an id it makes, `{"t": "cmd", "id", "c"}`, and the server answers each time it comes:
- `{"t": "ack", "id", "outcome"}`, where the outcome is one of:
  - `taken`: its runner applied it, or the server did, for what it does itself;
  - `accepted`: its inbox took a message, with the inbox's answer as it is (`epoch`, `seq`, `at`,
    and `repeat` when it had taken it before);
  - `unchecked`: it went unchecked, to a runner from before the channel or without inboxes, which
    can't say more. Nothing there takes it once, so it's never sent again: a message would be a
    second prompt;
  - `pending`: a message to a runner with inboxes whose inbox hasn't answered in 10 s;
  - `parked`: its runner is away, and it goes once the runner is back.
- `{"t": "nack", "id", "code", "why", "again"}` for one that didn't get through. `code` is the
  refusal's kind: `unknown`, `malformed`, `refused`, `stale_epoch`, `unsupported`, `unanswered`,
  `unreachable` or `no_session`, or an inbox refusal's by its tag (`stale_epoch`, `behind`,
  `moved`, `reused`, `invalid`, `full`, `no_session`, `unavailable`), with the inbox's own under
  `refused`. `invalid` is an inbox refusing a message; `unsupported`, a command type (or a frame)
  the server doesn't know; `malformed`, a frame the server can't read (`id` null when it couldn't
  read that much; "What can't be read").

Each answer is final, for now, or not this time, agreed with T3 for CP-T3.4's composer outbox
(`crate::harness::asked`):
- **Final:** the acks but `parked` and `pending`, and the nacks `unknown`, `refused`,
  `unsupported`, `malformed`, `reused`, `invalid` and `no_session`. It's kept under the id, and a client stops.
- **For now:** `parked`. Sent again, the command is answered `parked`, until its runner's answer
  comes and takes its place.
- **Not this time:** `pending`, and the nacks with `again: true`: a message's `unreachable`,
  `moved`, `behind`, `full`, `unavailable` or `stale_epoch` (after the server's own one send for
  the epoch named), and `unanswered` from a runner with inboxes. It isn't kept, and a client sends
  the command again under its id after a while: its inbox answers a repeat if it took it, and takes
  it if it was lost. A command other than a message that's refused while its runner is away, or
  whose link dropped before it answered, is final: done later, or done twice, it would surprise.

A message goes under its own id. The server keeps an id while its command waits for its answer,
or is parked, until its answer comes; and each session's newest 1,024 answered ids for 10 minutes
from their answers.
Ids are their caller's own: two callers' ids never meet. A command sent again under an id it has
isn't sent on again; it's answered as the first was, or when that answer comes. Its answer is kept
whether or not the socket that sent it is still there, and the client sends what it hasn't heard
back about again on its next socket. So the command is applied once, and each send gets one
answer. The UI's store keeps what's parked or not through this time, sending it again after 10, 20,
40, then every 60 s. Above the composer, the page shows what waits past a moment, and why, and
what was refused, and why.

A command over the API under an `Idempotency-Key` is taken once the same way; the UI makes a key
for each. A message there is its inbox's to take once (CP-T3.2). A server that restarts lets go of
its ids, so a command sent again to it goes on again. A message's inbox still takes it once.

Each socket's frames are a Rust type each way, and the server builds what it sends from them:
`crate::wire::ui` for the session, terminal, stream and log sockets (`SessionDown` and `SessionUp`
for a session's, its `ack` and `nack` among them), `crate::wire::events::ServerEvent` for
`/api/events`. Every frame a session socket sends is a `SessionDown`, `synced` and `closed`
included, and a session's feed on the bus carries its frames as that type serialized: inside the
server's process its copy and its viewers share the type. What comes up each socket is read into
its type, and what can't be is answered typed and noted ("What can't be read"). In the browser,
each socket's client checks a frame's tag against the generated type's tags (a table written
`satisfies Record<Tag, true>`, so it can't drift from the type, `ui/src/api/frames.ts`) and reads
it whole: a frame with an unknown tag, or one that isn't JSON, isn't applied, and the client sends
`unread` up. The UI reads them, and the `Command`s, `Update`s and runner records they carry, as
TypeScript made from those types with ts-rs, checked in under `ui/src/api/wire/`; it writes no copy
of its own. `cargo test -p kiln wire::ts` fails, naming the file and its first difference, when a
type changes without its file, and `KILN_WRITE_TS=1 cargo test -p kiln wire::ts` writes them. Both
CIs typecheck the UI against them.

| Socket | Way | Message | Class | Why | Today |
|---|---|---|---|---|---|
| `/api/harness/sessions/:id/ws` | up | `cmd` | command, as its `Command` says | A command under the id its client made. | Taken once per id, answered `ack` or `nack`, and sent again by the client on its next socket until then (plan step 7). |
| `/api/harness/sessions/:id/ws` | up | `unread` | ack | A frame that came down that the page couldn't read: its tag (`of`) and why. | Noted on the agent's page (`session_down`); nothing goes back. |
| `/api/harness/sessions/:id/ws` | down | `ack` | ack | A command under its id was taken. | Sent once to each socket that sent it, once its runner (or the server) answered. |
| `/api/harness/sessions/:id/ws` | down | `nack` | ack | A command under its id was refused, saying how and why. | As `ack`. |
| `/api/harness/sessions/:id/ws` | down | `open` | stream | Starts what a viewer is sent: the whole session, its revision and the server's incarnation (`rev`, `born`); to a viewer that asks for a window (`?window=1`), its newest events alone and where they begin (`window`, "Windows"). | Sent on an attach without `after=`, or when the copy can't resume it. |
| `/api/harness/sessions/:id/ws` | down | `resumed` | stream | Starts a resume (`?after=<born>.<rev>`): the newest meta, state, changes and files, then only the events changed since. | Sent when the copy can resume the viewer. |
| `/api/harness/sessions/:id/ws` | down | `meta` | state | The newest wins. | Sent whole on every attach. |
| `/api/harness/sessions/:id/ws` | down | `state` | state | The newest wins. | Sent whole on every attach. |
| `/api/harness/sessions/:id/ws` | down | `state_patch` | state | What changed since the last state. | As its class says. |
| `/api/harness/sessions/:id/ws` | down | `changes` | state | The whole changeset. | Sent whole on every attach. |
| `/api/harness/sessions/:id/ws` | down | `changes_patch` | state | What changed since the last changeset (`?patch=changes`): the files set and those gone, taken in place. | As its class says. |
| `/api/harness/sessions/:id/ws` | down | `files` | state | Files its messages mention. | Sent on attach. |
| `/api/harness/sessions/:id/ws` | down | `events` | stream | Timeline events; settled tool calls lean to a viewer that asks (`?lean=1`, "Windows"). | Every attach gets them all again, or a window of them (`?window=1`); a viewer that falls behind, what it missed. |
| `/api/harness/sessions/:id/ws` | down | `synced` | stream | Follows a snapshot. | As its class says. |
| `/api/harness/sessions/:id/ws` | down | `history` | stream | A snapshot's bounded window under a history policy (`?recent_turns=`): its cursor, where it begins, whether there's more before it, and whether it's the window's first part (`part`, "Windows"). | Sent with each snapshot to a viewer that asked. |
| `/api/harness/sessions/:id/ws` | down | `earlier` | stream | The rest of a window whose first part the snapshot was (`?first_bytes=`, "Windows"). | Follows that snapshot's `synced`; a viewer that didn't get it asks for the snapshot again. |
| `/api/harness/sessions/:id/ws` | down | `closed` | stream | The session is gone. | As its class says. |
| `/api/harness/sessions/:id/ws` | down | `archived` | stream | The session was archived cleanly without permanently closing it (Bugbash #15). | As `closed`, without recording a terminal tombstone so `agents.restore` can reopen it. |
| `/api/harness/sessions/:id/ws` | down | `error` | answer | A command's refusal. | Says a bare command's refusals, to clients from before ids. |
| `/api/harness/sessions/:id/ws` | down | `mail_flow` | answer | A committed owner capacity or publication progress event. | Optional exact publication receipt and opaque sender scope bind progress before its initial ACK. |
| `/api/events` | up | `unread` | ack | As the session socket's. | Noted (`events_down`). |
| `/api/events` | up | `topics` | state | The event types the page wants from now on, and where it was when it asked for more. | The newest wins; of the types new to it, what came since is sent too. |
| `/api/events` | down | `event` | stream | Kiln's events for the UI, each its own frame. | To a page that didn't ask for batches: not resumed after a reconnect. |
| `/api/events` | down | `batch` | stream | A window's events, coalesced, and where the feed is (`at`). | A reconnect with `?after=<at>` is sent what it missed, or `resync` when the feed no longer has it. |
| `/api/events` | down | `refused` | ack | What the page sent up that couldn't be read. | To that socket alone. |
| `/api/terminal/ws` | up | `input` | command, refused while away | Keystrokes, never replayed later. | Not answered. |
| `/api/terminal/ws` | up | `resize` | state | The newest wins. | Not answered. |
| `/api/terminal/ws` | up | `unread` | ack | As the session socket's. | Noted on the runner's page (`terminal_down`). |
| `/api/terminal/ws` | down | `output` | stream | By byte offset. | A reconnect attaches again from a replay, behind the part of it that draws the session's screen where one goes ahead ("A terminal's screen first"). |
| `/api/terminal/ws` | down | `refused` | ack | What the page sent as text that couldn't be read. | Noted on the runner's page too (`terminal_up`). |
| `/api/ci/legs/:id/terminal` | up | `input` | command, refused while away | As the terminal's. | Not answered. |
| `/api/ci/legs/:id/terminal` | up | `resize` | state | As the terminal's. | Not answered. |
| `/api/ci/legs/:id/terminal` | up | `unread` | ack | As the terminal's. | As the terminal's. |
| `/api/ci/legs/:id/terminal` | down | `output` | stream | As the terminal's. | As the terminal's. |
| `/api/ci/legs/:id/terminal` | down | `refused` | ack | As the terminal's. | As the terminal's. |
| `/api/jobs/:id/logs/ws` | up | `unread` | ack | As the session socket's. | Noted (`log_down`). |
| `/api/jobs/:id/logs/ws` | down | `log` | stream | A step's log, by offset. | As its class says. |
| `/api/jobs/:id/logs/ws` | down | `refused` | ack | What the page sent up that couldn't be read. | As its class says. |
| `/api/harness/sessions/:id/streams/:sid/ws` | up | `input` | command, refused while away | What the viewer did. | Not answered. |
| `/api/harness/sessions/:id/streams/:sid/ws` | up | `unread` | ack | As the session socket's. | Noted on the agent's page (`stream_down`). |
| `/api/harness/sessions/:id/streams/:sid/ws` | down | `frame` | media | Picture and sound. | As its class says. |
| `/api/harness/sessions/:id/streams/:sid/ws` | down | `event` | stream | What the stream says: one of `StreamSaid`'s kinds, one key naming it (`opened`, `navigated`, `loaded`, `focus`, `fields`, `selected`, `hidden`, `tabs`, `dialog`, `stats`, `recording`, `recorded`, `copied`, `agent`, `error`, `closed`). | Not resumed. A runner's of a kind the server doesn't know goes to no viewer (`runner_payload`). |
| `/api/harness/sessions/:id/streams/:sid/ws` | down | `refused` | ack | What the page sent up that couldn't be read. | Noted on the agent's page too (`stream_up`). |
| `/api/cd/apps/:app/resources/:key/logs/ws` | up | `unread` | ack | As the session socket's. | Noted (`log_down`). |
| `/api/cd/apps/:app/resources/:key/logs/ws` | down | `log` | stream | A deployment's logs, followed. | As its class says. |
| `/api/cd/apps/:app/resources/:key/logs/ws` | down | `refused` | ack | What the page sent up that couldn't be read. | As its class says. |
| `/api/agents/tunnel` | up | `datagram` | carried (tunnel) | The tunnel's own protocol. | As its class says. |
| `/api/agents/tunnel` | up | `unread` | ack | A frame that came down that the runner couldn't read: its tag (`of`) and why. | Noted from the tunnel's address (`tunnel_down`); nothing goes back. |
| `/api/agents/tunnel` | down | `datagram` | carried (tunnel) | The tunnel's own protocol. | As its class says. |
| `/api/agents/tunnel` | down | `refused` | ack | What the runner sent that couldn't be read. | Read and logged by the runner. |

The browser protocol's socket (`GET /api/live`, goal 3, docs/browser-protocol.md) carries goal 2's
frames, not JSON: what comes up is read into `kiln_bp::frames`, and what can't be is answered `Unread`
and noted on the wires `bp_up` and `bp_down` ("What can't be read").

### A terminal's screen first

A terminal's viewer attaches from a replay: a shell's is its backlog, up to 256 KiB of what it has
said (`termsess::BACKLOG_BYTES`), which a fresh terminal draws to reach the session's screen with its
scrollback above. Over a slow link the screen waited for all of it. A viewer that asks
(`first=screen`, on `/api/terminal/ws` and a leg's) is sent the part of the replay that draws the
screen ahead of it, where the replay has one: its `session` frame says `screen`, the binary message
after it is the part, and the one after that is the replay, the same any viewer is sent.

The part is the replay's own bytes from a cut on (`crate::termpart`): the last screen of lines the
shell printed and whatever follows them, behind the attributes' reset, the cursor's look as it was at
the cut and the cursor put at the start of the last row; then the modes the replay ends with. The
page draws it on its terminal at the session's size, reset in the same write, and then the replay
the same way. The replay ends on the screen the part drew, so nothing on it changes as the
scrollback comes in above it, and the page takes the session's size for itself once the replay is
drawn, as it always has. What the part asks of the terminal (where the cursor is, a colour) the page
doesn't answer: the replay asks it again.

The page's terminals attach in turn (`ui/src/views/terminal/attach-order.ts`): the one in view at
once, and each of the others once the one before it has its replay drawn, so a page of terminals
doesn't put the one in view behind the others' replays. One picked while it waits attaches then.
With ten such terminals at 1.6 Mbit/s and 300 ms, the one in view has its replay after 1.4 s, as if
it were alone, where attached all at once it had it after 1.4 to 13 s, by how the ten interleaved;
the last of the ten has its own after 14 s where it was 11 s, each attach now waiting for the one
before it.

A part is drawn by the page's terminal from the bytes the replay holds, so it's drawn as the replay
is. What has to hold is that the terminal is in one state either way once both are drawn, and that
is a matter of where the cut is (`termpart.rs` says why a cut stands). A cut is:

- after a line feed that came with the cursor in the first column, on the last row: a screen of
  line feeds have come since the cursor last moved other than along its line or down by one;
- where all a terminal keeps that shows only in what's drawn later is as a fresh terminal has it:
  no colour or attribute on, no scroll region, its character sets its own, autowrap on, no hyperlink
  open, not on the alternate screen, no sequence begun;
- followed by a screen of line feeds with the cursor moved no other way. Those lines have then
  taken the screen, and whatever comes after them is drawn the same on both.

The latest such cut is taken. It's let go of where a cursor is restored that was saved before it, or
that the screen has scrolled under since it was saved: the page keeps a saved cursor's row counted
from the top of everything it has drawn, which a part has less of.

No part goes ahead:

- of a full-screen program's replay, which is its screen already;
- where the replay has no such cut: a display that keeps redrawing the lines above its last (a
  pull's progress), a colour left on across every line's end, fewer than two screens of lines since
  a full-screen program ended;
- where the replay is no more than twice the part: it comes sooner by the replay's bytes less its
  own, and the replay later by the part's, so it would cost more than it gains;
- where the replay says whether a line feed returns the carriage (`CSI 20 h`, `l`): the page's
  terminal keeps that through a reset, so a part that said it would change how the replay after it
  is drawn. (It keeps whether the cursor shows and whether it blinks through one too; a part says
  those as they are at its cut, and the replay ends on them either way.)

`session` then says no `screen` and the replay comes alone, as to a viewer that didn't ask and as
from a server that doesn't know `first=`.

The cut follows the page's terminal, xterm.js 6.0.0: what it keeps of each sequence is read from
its handlers, where its parser and the server's part ways nothing after is taken as known, and a
test holds `ui/package-lock.json` to that version. `ci/ui/terminal_part.mjs` draws both as the page
does, in that terminal (left as an earlier attach might have left it, the part behind a reset, then
the replay behind another), and compares what it shows after each, cell for cell, over generated
output: sessions' plain lines with what moves the cursor and changes what's hidden around them, and
sequences cut short, split by line feeds and out of shape. An emulator's own account of the screen is what was sent ahead
at first, and the same comparison is why it isn't: of 264 such screens the page drew 145 otherwise
than their replays (bold with dim, a background colour as lines scroll, the cursor after a line is
put in, a character's width). Of 5,158 parts compared as they are now, over 23,400 generated
streams at six terminal sizes, it drew none otherwise.

Measured 2026-11-14 (a release kiln-server on loopback behind a paced relay, a compressed socket, a
shell that has printed 4.7 MB of base64'd noise in 76-column lines; T3 Code attaches to such a
terminal in 751 ms on the first of these links). At 5 Mbit/s and 120 ms the screen is in after 128
ms, where it was after 498 ms: the socket itself opens at 123 ms, one round trip, and the part is
3.2 KB. The replay is in at 498 ms, as before (199 KB sent, 2.4 KB more with the part). At 1.6
Mbit/s and 300 ms the screen is in after 320 ms, where it was after 1,383 ms. With ten such
terminals attaching at once, the first one's screen is in after 132 ms and 321 ms on the two links,
where it was after 1,243 ms and 1,389 ms. Finding the part takes the server 0.7 to 1.7 ms of a full
backlog. The same noise in one unbroken line has no line feed to be cut after: 494 ms, as before.

### The events socket

`/api/events` carries `crate::wire::events::ServerEvent`s, every frame `Hub::emit` sends, to every
tab, narrowed to what its caller may see (W10's repositories, "Whose agents"). A page that asks
for nothing more is sent each frame as it comes, as before.

Runner measurements reach placement, metrics and the full history as they arrive. Their UI
`sample` events publish the first reading immediately, then each runner's newest pending reading
on the server sampler's existing `[telemetry] sample_seconds` deadline (W21-R15). This publishes
the final reading even when the runner goes quiet, and keeps job and OS events from multiplying
a page's sampling cadence. Every sample event that is published goes through the feed normally.

The UI asks for four things (`crate::wire::events::feed`, `ui/src/api/events.ts`), each opt-in,
so an older page or server goes on as it did:

- **Batches** (`?batch=1`, or `?after=`): the socket's first frame, and every one after it but
  `refused`, is a `batch` (`EventsDown`): `{"t": "batch", "at": "<epoch>.<seq>", "events": [...]}`.
  It gathers what came for 50 ms after its last send (T3 Code's `groupedWithin(512, 50 ms)`;
  a frame after a quiet window goes at once, 512 at most go together). Of the frames that carry a
  thing whole (`run`, `job`, `agent`, `harness` and `harness_closed` of one agent, `update_job`, a
  land queue's entry), only each thing's newest goes, where the newest was, and none identical to
  what that socket was last sent of it. "Fetch it again" frames (`updates`, `places`, `front_door`
  ...) and the queue's counts go once a batch. Notices (`run.failed`, `mention` ...), samples,
  `cd_apps`, `ship` (each says only what one refresh of Ship's rows changed) and every other frame
  all go, in their order.
- **Topics** (`?topics=run,job`, then a `topics` frame up, `EventsUp`): only frames of those
  types, and `resync`. A `topics` frame with a `since` (a batch's `at`) is also sent, of the types
  new to it, what came after `since`: the page asks as it starts to load what needs them, so what
  changes as it loads isn't missed. The page asks for the types its listeners name
  (`events.on(types, fn)`, `useServerEvents(types, fn)`, the `on:` of the resources it shows or is
  loading); a listener that names none has it ask for all.
- **Resume** (`?after=<epoch>.<seq>`, a batch's `at`): every frame is numbered in a ring of the
  newest 4,096, the size of the broadcast behind it, under an epoch drawn as the server starts.
  A page that reconnects is sent what it missed, coalesced; when the epoch isn't this server's, or
  the ring no longer has it, its first batch starts with `resync`, and the page loads what it shows
  again. A socket that falls more than the ring behind is told `resync` too, as before. The ring
  holds at most 64 MiB of frames as well, as many bytes as a listener of the hub's events holds,
  past which its oldest go as past its 4,096. An agent's `harness` frame lets go of that agent's
  last one (it says the agent whole): readers pass over what's let go of so, with no gap and no
  `resync`, and are sent the newest (goal 11, plan 01a1a87b2e56 step 5).
- **The agents lean** (`?lean=1`, with batches; docs/ci.md W21-R02; `crate::wire::events::roster`,
  `ui/src/api/roster-feed.ts`): an agent's every change is a `harness` event that says it whole,
  1.2 KB, and one at work changes three times a second, of which a page shows nothing new (its
  last words, said as it goes, which a row shows only once its turn is over; when it was last at
  work). A socket that asks is sent each agent's entry once, lean, as a `harness` event: without
  where its harness started (`starts`, `runs`, as the sessions' list read lean leaves them out)
  and, while its turn runs (`running`, `starting`), without its last words (`summary`). From then
  on, in that agent's `harness` events' place, it is sent only what changed of that entry:
  `{"type": "harness_patch", "id", "set": {…}, "unset": […]}`, the fields that are new or have
  another value, each whole, and those gone (`unset` left out when none are); and nothing at all
  when nothing of it changed. The page keeps each agent's entry as its socket last said it and
  applies what changed, so everything that listens for `harness` events hears the entry whole.
  An agent's entry is said whole again after anything the socket may have missed (a `resync`, its
  topics changed), once the agent is gone and back (`harness_closed`), and to every new socket (a
  resume included). The socket keeps the lean entry it last sent of each agent, about a kilobyte
  an agent, of as many agents as the ring has frames (counted in `events_feed` on `/metrics`).

### Lists as columns

A list of JSON objects writes every key in every row. A list a page reads as it opens can be written
as columns instead (docs/ci.md W21-R02, `crates/kiln/src/wire/columns.rs`; read back by
`ui/src/api/columns.ts`): each key once, then its values in the rows' order.

```json
{"rows": 3, "cols": [["id", {"pre": "01a1dd4b", "v": ["7046", "73c9", "8a1e"]}], ["kind", {"of": ["claude", "codex"], "v": [0, 0, 1]}], ["queued", {"d": 0, "x": [2], "v": [3]}]]}
```

A column is in one of these forms:

| Form | What it holds |
|---|---|
| `{"v": […]}` | its values, one a row |
| `{"of": […], "v": […]}` | its distinct values once (`of`), and for each row which of them (`v`) |
| `{"d": value, "x": […], "v": […]}` | the value most rows have (`d`), and the rows that have another (`x`), with theirs (`v`) |
| `{"pre": "…", "v": […]}` | texts that begin alike: the beginning once, and each one's rest |
| `{"cols": […]}` | objects, as columns of their own |

A column also says `"at": […]` when only some rows have its key: those rows, in order, among which
its values (and `x`) then count. A row that never said a key isn't given it, and one that said
`null` is. The writer takes, for each column, whichever form is shortest written, found by writing
each: no size is chosen. Read back, a list is its rows as they were, each key with its value; only
the order of an object's keys isn't kept. A list that isn't of objects (ids, say) can be one column
of its own (`pack_column`).

Written so are the sessions' list read lean (`GET /api/harness/sessions?lean=1`: 137 sessions are
18.0 KB, where the list is 162.6 KB) and the marks and the archived of an attention snapshot read
lean (docs/agents.md, "The snapshot, lean"). A reader tells a list as columns from the list itself
by its shape (`rows` and `cols`), so a page takes either: a server from before them answers the
list.

## Dual-plane P2P consensus transport and `convo-raft-v3`

Per-conversation Raft replication (`crate::convo::raft`) and direct peer-to-peer session RPCs
(`crate::reach::quic`, `crate::convo::transport`) run over two coordinated planes negotiated via
named features (`Announce.features`):

- **QUIC Data & RPC Plane (`p2p-transport-v1`, ALPN `kiln-p2p-transport/1`):** runs on
  `hyper-transport::Endpoint` + `hyper-rt-transport::Driver` with mutual TLS 1.3 pinned by SPKI
  fingerprint across four strict-priority ranks (`0`..`3`) and five persistent lanes per peer:
  - `LANE_CONTROL` (`0`, `Control`, rank `0`, lossless): carries `PlaneHello { conn_tag, plane_port, min_epoch, run, plane_addrs, rekey }`
    immediately on `Event::Connected`, cryptographically bound to the live TLS handshake via
    RFC 5705 exporter `EXPORTER-kiln-plane-bind-v1`.
  - `LANE_RAFT_CONTROL` (`4`, `RaftControl`, `P2pKind::RaftControl = 6`, rank `0`, non-lossless,
    frame bound `<= 4800 B`), capability-gated by `p2p-raft-control-v1`: carries per-conversation
    Raft control-plane frames (`Vote`, `PreVote`, `Heartbeat`, `TimeoutNow`, `AppendResponse`,
    empty `Append`, and `ContextControl` probes) when the UDP datagram plane is unkeyed or lacks
    `p2p-datagram-v1`, so elections and probes run unstarved at rank `0` ahead of bulk appends
    without sharing `LANE_CONTROL`'s 1-frame lossless `PlaneHello` queue.
  - Bidirectional `ExchangeId` (`SessionRpc`, rank `1`, lossless): carries `HarnessSend` /
    `P2pSendReply` RPCs with progress-charged stall detection (`Progress`).
  - `LANE_RAFT_DATA` (`2`, `RaftData`, rank `2`, non-lossless): carries ordered multi-KiB `MsgAppend`
    frames (and fallback control RPCs when a peer lacks `p2p-raft-control-v1` or a frame exceeds
    `4800 B`), driven by `Event::LaneRoom` backpressure.
  - `LANE_SNAPSHOT_BULK` (`3`, `SnapshotBulk`, rank `3`, non-lossless): lowest-priority lane
    carrying `KRC1` chunked snapshots, `MsgSnapshot` transfers, and capability-gated
    `p2p-cas-chunks-v1` (`P2pKind::CasChunk = 5`, `<= 2 MiB` FastCDC chunks) so bulk transfers never
    starve elections, heartbeats, or interactive session RPCs.
- **UDP Control Plane (`p2p-datagram-v1`, RFC 9221 §5 separation):** a dedicated batched UDP
  `PlaneSocket` (`hyper-datagram::Plane`) keyed from the peer's QUIC TLS exporter
  (`EXPORTER-hyper-datagram-v1`) under the agreed monotonic epoch `max(local_min, peer_min)`.
  Each 41B-overhead AES-256-GCM datagram packs length-prefixed tagged messages across all active
  conversations per peer per flush:
  - tag `1` (`DG_TAG_LIVENESS`): `[1, to_run_be(8), hyper_liveness::Heartbeat..]` — replaces
    222B per-beat ECDSA-P384 signing with 52B worst-case (11B incremental when packed) AEAD
    heartbeats stamped with kernel receive timestamps (`Arrival::at_ns`).
  - tag `2` (`DG_TAG_SWIM`): `[2, swim_len_le(2), SwimFrame.., postcard(Vec<AddrHint>)..]` —
    under `p2p-swim-detector-v1`, carries `hyper_swim::codec::SwimFrame::Core` probe/relay
    frames (`Ping`, `Ack`, `PingReq`, `IndirectAck`, `Nack`, `Sync`) and Late Homework
    `SwimFrame::Extend` frames (always zero trailing hint bytes); falls back seamlessly to legacy
    `SwimMessage::Sync` + `AddrHint` peer UDP address hints for peers lacking `p2p-swim-detector-v1`.
  - tag `3` (`DG_TAG_CONVO_RAFT`): `[3, session_len_le(2), session_utf8.., raft_wire..]` — packs
    coalesced Raft control RPCs (`Vote`, `PreVote`, `Heartbeat`, `TimeoutNow`, `AppendResponse`,
    empty `Append`) and small `DataAppend` frames fitting `path_max_datagram`.
- **Compact binary WAL entries (`convo-raft-v3`):** when every member of a conversation's Raft
  group advertises `convo-raft-v3`, `ConvoEntry` payloads encode as `[b"KCE3", postcard(BinConvoEntry)..]`
  and oversized entries chunk as raw binary `[b"KCP3", chunk_id_be(8), part_be(4), total_be(4), raw..]`,
  eliminating JSON field overhead and 33% base64 chunk inflation. Replicas decode `KCE3`, `KCP3`,
  legacy JSON `ConvoEntry`, and legacy base64 `WirePart` seamlessly on replay and mixed-version fleets.
- **Rolling upgrade fallback:** peers lacking `p2p-transport-v1` fall back immediately to relayed
  `LANE_REACH` links (`Ask::ConvoRaft`, `Say::ConvoRaft`, `Ask::HarnessSend`), and mixed-version
  groups lacking `convo-raft-v3` fall back to legacy JSON/v2 entries without breaking live quorum.
