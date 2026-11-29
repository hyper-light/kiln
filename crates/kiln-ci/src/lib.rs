//! kiln's CI core (docs/ci.md): everything that *decides*, written as pure code with no clock,
//! no disk, no network and no randomness except what the caller passes in, the way
//! `kiln-cd`'s engine is. The kiln crate feeds it events and carries out what it says, so
//! every decision here is testable at full speed and benchmarkable.
//!
//! - [`expr`]: the `${{ }}` expression language, GitHub-exact, with kiln's additions (W01).
//! - [`wf`]: workflows of both dialects, overlays and action metadata, validated (W02).
//! - [`trigger`]: events and how workflows match them (W03).
//! - [`plan`]: a run's graph, matrices, reusable workflows, outputs (W04).
//! - [`policy`]: which remote actions a run may use (W07).
//! - [`protect`]: what protects a machine's own services from kiln's heaviest work: objectives,
//!   reaction budgets, stalls, causes and the gate's guard (LB05, docs/protect.md).
//! - [`oidc`]: the OIDC issuer's key rotation, claims and subjects (W10).
//! - [`sched`]: queues, concurrency, priorities, fairness, routing, retries (W05).
//! - [`place`]: placement for commands with no leader on its path: owners' tickets and runners'
//!   admission (docs/reach.md §2, docs/needs.md E5).
//! - [`lb`]: the placement kernel: where a run goes in O(1), admitted by its runner (W05, docs/lb.md).
//! - [`results`]: test reports and flaky classification (W16).
//! - [`verdict`]: each commit's verdict per unit and test: direct, covered, suspect, culprit (W28).
//! - [`insights`]: rollups that merge, percentiles, critical paths (W19).
//! - [`compare`]: what differs between two runs or legs (W19).
//! - [`sbom`]: SBOMs from lockfiles, SPDX and CycloneDX (W18).
//! - [`attest`]: provenance statements, DSSE envelopes and Sigstore bundles (W18).
//! - [`logs`]: a step's log by digest, its chunks' chain against what kiln keeps of it (W27).
//! - [`trust`]: which untrusted runs wait for approval, and where legs may connect (W18).
//! - [`turn`]: whose turn it is on a change under review (W26).
//! - [`suggest`]: a comment's suggestion blocks, and what applying one does to a file (W26).
//! - [`mirror`]: when to read the hosts' pull requests, within their rate limits (W26).
//! - [`conflicts`]: a replay's conflicts where they fall, and the files their resolutions make (W26).
//! - [`fresh`]: what to replay as a trunk moves, what follows, and the collision radar (W26).
//! - [`runner`]: what the runner decides: workflow commands, environment files, masking (W06).
//! - [`store`]: chunking and GitHub's cache rules for the runtime store (W08).
//! - [`secrets`]: secret scopes, and which secrets a leg reads (W09).
//! - [`stats`]: bootstrap intervals for benchmarks and experiments (W16, W20).
//! - [`facts`]: what runners report about themselves (W13).
//! - [`graphql`]: GraphQL documents, for the facade's GraphQL (W14).
//! - [`identity`]: a change's identity across rewrites: kiln's trailer, aliases, matching (W26);
//!   actors' identities and the chain of whom each acts for, checked (W27).
//! - [`wire`]: the JSON payloads between the server and CI runners (§2.5).
//! - [`work`]: fingerprints for doing the least work a change needs (W24).
//! - [`sizes`]: what a reach run used where it ran, and the size its history predicts for the
//!   next run, its ask the ceiling (docs/reach.md, "Sizes from history"; docs/needs.md E6).
//! - [`pools`]: the warm microVM pools kiln asks a runner's node to keep, from its agents' starts,
//!   and when it lets each go (kiln plan 01a1dd2e313f72f69c6d93061143cc2e, P3.2).
//! - [`agy`]: Antigravity's CLI as t3code drives it: profiles, launches and what goes over its wire
//!   (docs/research/agy-t3code/README.md).

pub mod agy;
pub mod attention;
pub mod attention_examination;
pub mod attention_lifecycle;
pub mod attest;
pub mod catalog;
pub mod compare;
pub mod conflicts;
pub mod detect;
pub mod dockerfile;
pub mod drafts;
pub mod env;
pub mod experiments;
pub mod expr;
pub mod facts;
pub mod fresh;
pub mod graphql;
pub mod headroom;
pub mod identity;
pub mod insights;
pub mod ladder;
pub mod land;
pub mod lb;
pub mod lock;
pub mod logs;
pub mod mirror;
pub mod oidc;
pub mod pace;
pub mod pipelines;
pub mod place;
pub mod plan;
pub mod policy;
pub mod polyglot;
pub mod pools;
pub mod releases;
pub mod protect;
pub mod results;
pub mod runtime;
pub mod review;
pub mod runner;
pub mod sbom;
pub mod scaffold;
pub mod sched;
pub mod secrets;
pub mod sharing;
pub mod sizes;
pub mod split;
pub mod stats;
pub mod store;
pub mod topo;
pub mod suggest;
pub mod trigger;
pub mod trust;
pub mod turn;
pub mod updates;
pub mod verdict;
pub mod wf;
pub mod wire;
pub mod work;

/// W20-R01: skill package detection and selection, from supplied files alone.
pub mod skills;
