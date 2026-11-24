//! kiln as the harness: AI coding agents (Claude Code, Codex, ...) run as structured sessions on
//! a machine, and kiln's UI is their whole front end.
//!
//! * [`model`] — the normalized timeline, state and commands every adapter speaks.
//! * [`core`] — a session's state plus what came out of the last step (updates, stdin lines).
//! * [`claude`] — Claude Code over stream-json and the control protocol.
//! * [`codex`] — Codex over its app-server (JSON-RPC v2).
//! * [`acp`] — any Agent Client Protocol agent (Devin, Gemini CLI, opencode, Goose, Amp's adapter,
//!   Cursor's CLI).
//! * [`pi`] — Pi over its RPC mode (JSON commands and events on stdio).
//! * [`diff`] — line diffs for edit previews.
//! * [`handoff`] — a conversation carried from one harness to another (switching models across them).
//! * [`kinds`] — the registry of harnesses and their adapters.
//! * [`session`] — one agent session: the harness process, its adapter and its state.
//! * [`host`] — a machine's sessions: limits, commands, continuing them after a restart.
//! * [`limit`] — how many agent sessions a machine runs at once: set from the server, in its config,
//!   or kiln's default.
//! * [`registry`] — the server's copy of every session, for any number of viewers.
//! * [`copies`] — each session's copy, owned by one shard and read from the views it publishes.
//! * [`lineage`] — agents an agent starts: its children, held to no more than it has.
//! * [`ops`] — the `agents.*` operations (HTTP, MCP, code mode, the CLI).
//! * [`wait`] — where agents stand, and waiting for them to settle.
//! * [`queued`] — what waits in an agent's queue, and the messages kiln keeps there itself.
//! * [`subagent`] — messages a person writes to one of an agent's own subagents.
//! * [`transcript`] — Claude Code transcripts as the timeline (history on resume, sessions elsewhere).
//! * [`builds`] — agents' builds on the runner's work: the cache variables, warm build folders.

pub mod about;
pub mod acp;
pub mod admission;
pub mod agentenv;
pub mod agy_account;
pub mod agy_install;
pub mod agy_launch;
pub mod agy_quota;
pub mod answers;
pub mod archive;
pub mod attention;
pub mod attention_hooks;
pub mod asked;
pub mod broadcast;
pub mod builds;
pub mod carry;
pub mod claude;
pub mod cli;
pub mod codex;
pub mod components;
pub mod copies;
pub mod core;
pub mod diff;
pub mod elicit;
pub mod elsewhere;
pub mod engine;
pub mod files;
pub mod fill;
pub mod gitstate;
pub mod goback;
pub mod handing;
pub mod handoff;
pub mod hold;
pub mod homes;
pub mod history;
pub mod host;
pub mod inbox;
/// What kiln assumes of a harness's host, held inside a microVM of its own (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 18).
pub mod isolated;
pub mod kept;
pub mod kinds;
pub mod limit;
pub mod lineage;
pub mod live;
pub mod mail;
pub mod mail_delivery;
pub mod mail_transfer;
pub mod model;
pub mod moving;
pub mod opened;
pub mod ops;
pub mod overrides;
pub mod packed;
pub mod pause;
pub mod pi;
pub mod port;
pub mod queued;
pub mod registry;
pub mod relocate;
pub mod returning;
pub mod route;
pub mod screen;
pub mod session;
pub mod subagent;
pub mod survivors;
pub mod told;
pub mod socket;
/// Sealed chunks' segments kept on disk rather than in memory (goal 11, plan 01a1a87b2e56 step 5).
pub mod spill;
pub mod state_doc;
pub mod state_reads;
pub mod state_view;
pub mod stores;
pub mod streams;
pub mod transcript;
/// What keeps a harness from its provider, as its own stream says it (kiln plan 01a1cd8e862e7169a074db3d5fa33f3d step 18).
pub mod trouble;
pub mod visuals;
pub mod wait;
pub mod webrtc;
pub mod weigh;
pub mod whose;
pub mod window;
pub mod worktree;
