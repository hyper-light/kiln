//! Fingerprints (docs/ci.md W24-R01, R03, R05): what a unit of work (a run, a leg, a step, a
//! tool's action, a test) depends on, hashed canonically, so the same inputs always give the same
//! key and a change to any of them gives another.
//!
//! - A **weak key** holds what is known before the unit runs: its definition and the secrets it
//!   receives (by name), the environment the rules keep ([`relevant_env`]), its platform and
//!   toolchains, its declared inputs by git tree id, its upstream units' output digests and its
//!   trust domain. Upstream units enter by what they produced, never by their keys: one that
//!   reruns and produces the same bytes leaves everything after it reusable (R03).
//! - A **strong key** adds what the unit was seen to read (R04): each path's digest, or that it
//!   was absent.
//!
//! The encoding is SHA-256 over tagged, length-prefixed fields after [`VERSION`] and the key's and
//! the unit's kinds, so no two different units encode alike, granularities never collide, and a
//! version bump invalidates every key.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// Bumped when what a key covers changes: every key made before then stops matching.
pub const VERSION: &str = "kiln/work/v1";

/// The granularity of a unit of work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Run,
    Leg,
    Step,
    Action,
    Test,
    /// A code workflow's plan leg (W25): the program's tree as its input, its toolchain in its
    /// platform, the event's projection as its definition. Its tag keeps its keys apart from
    /// every other kind's.
    Plan,
}

impl Kind {
    fn tag(self) -> &'static str {
        match self {
            Kind::Run => "run",
            Kind::Leg => "leg",
            Kind::Step => "step",
            Kind::Action => "action",
            Kind::Test => "test",
            Kind::Plan => "plan",
        }
    }
}

/// What a unit runs on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Platform {
    pub os: String,
    pub arch: String,
    pub libc: String,
    pub executor: String,
    /// The job container's image digest, when it runs in one.
    pub image: Option<String>,
    /// Each toolchain's identity: `rustc` to a hash of `rustc -vV` and its sysroot, and so on.
    pub toolchains: BTreeMap<String, String>,
}

/// What a unit depends on before it runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unit {
    pub kind: Kind,
    /// The job or step after evaluation; a secret appears in it by name only.
    pub definition: String,
    /// The secrets it receives, by name: their values never enter a key (R05).
    pub secrets: BTreeSet<String>,
    /// The environment the rules keep ([`relevant_env`]).
    pub env: BTreeMap<String, String>,
    pub platform: Platform,
    /// Declared inputs: each path's or glob's git tree (or blob) id.
    pub inputs: BTreeMap<String, String>,
    /// Upstream units' outputs, by name, as content digests (R03).
    pub upstream: BTreeMap<String, String>,
    /// Its trust domain: `trusted`, `protected`, `untrusted` or `person:<id>` (R21).
    pub trust: String,
}

/// What a unit was seen to read at one path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Read {
    /// A file, by its content's digest.
    File(String),
    /// A folder it listed, by its listing's digest.
    Dir(String),
    /// A path it looked for and didn't find.
    Absent,
}

/// What a unit read, path by path (R04).
pub type PathSet = BTreeMap<String, Read>;

/// What a unit was seen to write at one path through Slates VFS tracing (AD-2, W24-R04): captures
/// every created, modified, or removed path — including `.gitignore`d outputs that `git status`
/// never sees.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Write {
    /// A file written, by its post-execution content digest.
    File(String),
    /// A folder created or mutated, by its post-execution listing digest.
    Dir(String),
    /// A path removed by the unit.
    Removed,
}

/// What a unit wrote, path by path (AD-2).
pub type WriteSet = BTreeMap<String, Write>;

/// Exact read/write pathsets observed by Slates VFS during a unit's execution (AD-2, W24-R04):
/// pure deterministic data with zero `.gitignore` blindspots.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VfsTrace {
    /// Pre-execution state of every path read or probed (including `.gitignore`d files).
    pub reads: PathSet,
    /// Post-execution state of every path written, created, or removed (including `.gitignore`d
    /// outputs).
    pub writes: WriteSet,
}

impl VfsTrace {
    pub fn new() -> Self {
        Self::default()
    }

    /// Normalizes a VFS-observed path into canonical `/`-separated form: translates Windows `\`
    /// separators to `/`, drops `.` and empty segments, and lexically collapses `..` segments
    /// without popping past an absolute root (`/` or Windows drive `C:/`).
    pub fn normalize_path(path: &str) -> String {
        let unified = path.trim().replace('\\', "/");
        let (root, rest) = if let Some(rest) = unified.strip_prefix('/') {
            ("/".to_owned(), rest)
        } else {
            let mut chars = unified.chars();
            if let (Some(drive), Some(':')) = (chars.next(), chars.next())
                && drive.is_ascii_alphabetic()
            {
                let rest = unified.get(2..).unwrap_or_default().trim_start_matches('/');
                (format!("{drive}:/"), rest)
            } else {
                (String::new(), unified.as_str())
            }
        };
        let mut parts: Vec<&str> = Vec::new();
        for seg in rest.split('/') {
            match seg {
                "" | "." => {}
                ".." => match parts.last() {
                    Some(&last) if last != ".." => {
                        parts.pop();
                    }
                    _ if !root.is_empty() => {}
                    _ => parts.push(".."),
                },
                p => parts.push(p),
            }
        }
        let joined = parts.join("/");
        match (root.is_empty(), joined.is_empty()) {
            (true, true) => ".".to_owned(),
            (true, false) => joined,
            (false, true) => root,
            (false, false) => format!("{root}{joined}"),
        }
    }

    /// Records a pre-execution read observation. If the path was already created/written earlier
    /// within the same unit (and never previously read), the self-produced read is not recorded as
    /// an external input; if read twice, the first pre-execution observation stands.
    pub fn record_read(&mut self, path: impl AsRef<str>, read: Read) {
        let p = Self::normalize_path(path.as_ref());
        if self.writes.contains_key(&p) {
            return;
        }
        self.reads.entry(p).or_insert(read);
    }

    /// Records a post-execution write observation (creating, modifying, or removing a path).
    pub fn record_write(&mut self, path: impl AsRef<str>, write: Write) {
        let p = Self::normalize_path(path.as_ref());
        self.writes.insert(p, write);
    }

    /// Merges a sequential downstream trace `other` into `self`: reads of paths already written by
    /// `self` stay internal, external reads keep their first observation, and writes take `other`'s
    /// final post-execution state.
    pub fn merge(&mut self, other: VfsTrace) {
        for (p, r) in other.reads {
            if !self.writes.contains_key(&p) {
                self.reads.entry(p).or_insert(r);
            }
        }
        for (p, w) in other.writes {
            self.writes.insert(p, w);
        }
    }

    /// Re-probes every observed read path (including `.gitignore`d files) against `now` for phase-2
    /// strong-key lookup.
    pub fn reprobe_reads(&self, now: &dyn Fn(&str) -> Read) -> PathSet {
        self.reads.keys().map(|p| (p.clone(), now(p))).collect()
    }

    /// Whether every path this trace read still holds the exact digest/state in `now`.
    pub fn reads_still_match(&self, now: &dyn Fn(&str) -> Read) -> bool {
        self.reprobe_reads(now) == self.reads
    }

    /// Canonical `sha256:<hex>` digest over every written/removed path (including `.gitignore`d
    /// outputs), suitable for output-digest early cutoff (W24-R03, AD-2).
    pub fn writes_digest(&self) -> String {
        let mut e = Enc::new("vfs-writes", "");
        e.writes(1, &self.writes);
        format!("sha256:{}", e.finish().hex())
    }

    /// Every path touched (read or written), ignoring `.gitignore`.
    pub fn all_paths(&self) -> BTreeSet<String> {
        self.reads.keys().chain(self.writes.keys()).cloned().collect()
    }
}

/// A fingerprint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key(pub [u8; 32]);

impl Key {
    pub fn hex(&self) -> String {
        self.0.iter().map(|b| format!("{b:02x}")).collect()
    }
}

impl std::fmt::Display for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.hex())
    }
}

/// The canonical encoding: each field tagged, every string and collection length-prefixed.
struct Enc(Sha256);

impl Enc {
    fn new(domain: &str, kind: &str) -> Self {
        let mut e = Enc(Sha256::new());
        e.str(VERSION);
        e.str(domain);
        e.str(kind);
        e
    }

    fn tag(&mut self, t: u8) {
        self.0.update([t]);
    }

    fn len(&mut self, n: usize) {
        self.0.update((n as u64).to_be_bytes());
    }

    fn str(&mut self, s: &str) {
        self.len(s.len());
        self.0.update(s.as_bytes());
    }

    fn opt(&mut self, o: Option<&str>) {
        match o {
            None => self.tag(0),
            Some(s) => {
                self.tag(1);
                self.str(s);
            }
        }
    }

    fn map(&mut self, tag: u8, m: &BTreeMap<String, String>) {
        self.tag(tag);
        self.len(m.len());
        for (k, v) in m {
            self.str(k);
            self.str(v);
        }
    }

    fn set(&mut self, tag: u8, s: &BTreeSet<String>) {
        self.tag(tag);
        self.len(s.len());
        for v in s {
            self.str(v);
        }
    }

    fn reads(&mut self, tag: u8, read: &PathSet) {
        self.tag(tag);
        self.len(read.len());
        for (path, r) in read {
            self.str(path);
            match r {
                Read::File(d) => {
                    self.tag(1);
                    self.str(d);
                }
                Read::Dir(d) => {
                    self.tag(2);
                    self.str(d);
                }
                Read::Absent => self.tag(3),
            }
        }
    }

    fn writes(&mut self, tag: u8, writes: &WriteSet) {
        self.tag(tag);
        self.len(writes.len());
        for (path, w) in writes {
            self.str(path);
            match w {
                Write::File(d) => {
                    self.tag(1);
                    self.str(d);
                }
                Write::Dir(d) => {
                    self.tag(2);
                    self.str(d);
                }
                Write::Removed => self.tag(3),
            }
        }
    }

    fn finish(self) -> Key {
        Key(self.0.finalize().into())
    }
}

/// A unit's weak key: what is known before it runs.
pub fn weak(u: &Unit) -> Key {
    let mut e = Enc::new("weak", u.kind.tag());
    e.tag(1);
    e.str(&u.definition);
    e.set(2, &u.secrets);
    e.map(3, &u.env);
    let p = &u.platform;
    e.tag(4);
    e.str(&p.os);
    e.str(&p.arch);
    e.str(&p.libc);
    e.str(&p.executor);
    e.opt(p.image.as_deref());
    e.map(5, &p.toolchains);
    e.map(6, &u.inputs);
    e.map(7, &u.upstream);
    e.tag(8);
    e.str(&u.trust);
    e.finish()
}

/// A unit's strong key: its weak key and what it was seen to read.
pub fn strong(weak: &Key, read: &PathSet) -> Key {
    let mut e = Enc::new("strong", "");
    e.0.update(weak.0);
    e.len(read.len());
    for (path, r) in read {
        e.str(path);
        match r {
            Read::File(d) => {
                e.tag(1);
                e.str(d);
            }
            Read::Dir(d) => {
                e.tag(2);
                e.str(d);
            }
            Read::Absent => e.tag(3),
        }
    }
    e.finish()
}

/// Full post-execution Slates VFS witness fingerprint (AD-2): hashes `(weak, trace.reads,
/// trace.writes)` for provenance/audit records. NOT a pre-execution cache lookup key — phase-2
/// recording and lookup both key strictly over `(weak, reads)` via [`strong`] / [`strong_reads`],
/// while `trace.writes` enters output identity and early cutoff via [`VfsTrace::writes_digest`].
pub fn execution_fingerprint(weak: &Key, trace: &VfsTrace) -> Key {
    let mut e = Enc::new("exec-vfs", "");
    e.0.update(weak.0);
    e.reads(1, &trace.reads);
    e.writes(2, &trace.writes);
    e.finish()
}

/// Phase-2 strong lookup key for a recorded [`VfsTrace`]: re-probes every observed read path
/// (including `.gitignore`d files) against `now` and hashes `(weak, current_reads)` with [`strong`]
/// — identical to phase-2 recording (`strong(weak, &trace.reads)`).
pub fn strong_reads(weak: &Key, trace: &VfsTrace, now: &dyn Fn(&str) -> Read) -> Key {
    let reprobed = trace.reprobe_reads(now);
    strong(weak, &reprobed)
}

/// Whether a variable is one kiln sets per run (its ids, attempts, tokens, paths), which a key
/// keeps only when the unit names it or reads it (R05).
pub fn per_run(name: &str) -> bool {
    ["KILN_", "GITHUB_", "RUNNER_", "ACTIONS_"].iter().any(|p| name.starts_with(p)) || name == "CI"
}

/// The environment a key keeps (R01, R05): each variable the unit declares (`env:`, `memo.env`),
/// a toolchain is known to read (`CARGO_*` names a prefix) or the unit was seen reading; and of
/// kiln's per-run variables only those its text names or it was seen reading.
pub fn relevant_env(all: &BTreeMap<String, String>, declared: &BTreeSet<String>, toolchain: &[&str], text: &str, read: &BTreeSet<String>) -> BTreeMap<String, String> {
    let known = |k: &str| toolchain.iter().any(|t| t.strip_suffix('*').map_or(*t == k, |prefix| k.starts_with(prefix)));
    all.iter()
        .filter(|(k, _)| {
            let seen = read.contains(*k);
            if per_run(k) { seen || text.contains(k.as_str()) } else { seen || declared.contains(*k) || known(k) }
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn text() -> impl Strategy<Value = String> {
        "[a-zA-Z0-9_./=:-]{0,12}"
    }

    fn map() -> impl Strategy<Value = BTreeMap<String, String>> {
        proptest::collection::btree_map("[A-Z_]{1,8}", "[a-z0-9]{0,8}", 0..5)
    }

    fn kind() -> impl Strategy<Value = Kind> {
        prop_oneof![Just(Kind::Run), Just(Kind::Leg), Just(Kind::Step), Just(Kind::Action), Just(Kind::Test), Just(Kind::Plan)]
    }

    fn unit() -> impl Strategy<Value = Unit> {
        let platform = (text(), text(), text(), text(), proptest::option::of(text()), map()).prop_map(|(os, arch, libc, executor, image, toolchains)| Platform { os, arch, libc, executor, image, toolchains });
        (kind(), text(), proptest::collection::btree_set("[A-Z_]{1,8}", 0..4), map(), platform, map(), map(), text())
            .prop_map(|(kind, definition, secrets, env, platform, inputs, upstream, trust)| Unit { kind, definition, secrets, env, platform, inputs, upstream, trust })
    }

    /// Inserts a key no generated map has (`~` is outside their alphabet), changes a value, or
    /// removes an entry: the map always ends different.
    fn edit_map(m: &mut BTreeMap<String, String>, salt: u8) {
        let first = m.keys().next().cloned();
        match (salt % 3, first) {
            (1, Some(k)) => {
                if let Some(v) = m.get_mut(&k) {
                    v.push('~');
                }
            }
            (2, Some(k)) => {
                m.remove(&k);
            }
            _ => {
                m.insert(format!("~{}", m.len()), String::new());
            }
        }
    }

    const COMPONENTS: usize = 13;

    /// One component of `u` changed, whichever `which` names.
    fn edit(u: &mut Unit, which: usize, salt: u8) {
        let c = char::from(b'a' + salt % 26);
        match which {
            0 => {
                u.kind = match u.kind {
                    Kind::Run => Kind::Leg,
                    Kind::Leg => Kind::Step,
                    Kind::Step => Kind::Action,
                    Kind::Action => Kind::Test,
                    Kind::Test => Kind::Plan,
                    Kind::Plan => Kind::Run,
                }
            }
            1 => u.definition.push(c),
            2 => match (salt % 2, u.secrets.iter().next().cloned()) {
                (1, Some(s)) => {
                    u.secrets.remove(&s);
                }
                _ => {
                    u.secrets.insert(format!("~{}", u.secrets.len()));
                }
            },
            3 => edit_map(&mut u.env, salt),
            4 => u.platform.os.push(c),
            5 => u.platform.arch.push(c),
            6 => u.platform.libc.push(c),
            7 => u.platform.executor.push(c),
            8 => {
                u.platform.image = match u.platform.image.take() {
                    None => Some(String::new()),
                    Some(i) if salt.is_multiple_of(2) => Some(format!("{i}{c}")),
                    Some(_) => None,
                }
            }
            9 => edit_map(&mut u.platform.toolchains, salt),
            10 => edit_map(&mut u.inputs, salt),
            11 => edit_map(&mut u.upstream, salt),
            _ => u.trust.push(c),
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(100_000))]

        /// W24-AC01: every random single-component edit changes the key.
        #[test]
        fn w24_ac01_every_component_edit_changes_the_key(u in unit(), which in 0..COMPONENTS, salt in any::<u8>()) {
            let mut edited = u.clone();
            edit(&mut edited, which, salt);
            prop_assert_ne!(&u, &edited);
            prop_assert_ne!(weak(&u), weak(&edited));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(10_000))]

        /// W24-AC01's other half: what isn't a component never changes the key. The same unit
        /// built again, or carried through JSON, keys alike; so does its environment with
        /// variables kiln sets per run that it neither names nor reads, or others it neither
        /// declares nor reads, added or changed.
        #[test]
        fn w24_ac01_edits_outside_the_components_never_change_it(u in unit(), noise in "[a-z0-9]{1,8}") {
            prop_assert_eq!(weak(&u), weak(&u.clone()));
            let json = serde_json::to_string(&u).map_err(|e| TestCaseError::fail(e.to_string()))?;
            let back: Unit = serde_json::from_str(&json).map_err(|e| TestCaseError::fail(e.to_string()))?;
            prop_assert_eq!(weak(&u), weak(&back));
            let declared: BTreeSet<String> = u.env.keys().cloned().collect();
            let mut all = u.env.clone();
            let kept = relevant_env(&all, &declared, &[], &u.definition, &BTreeSet::new());
            all.insert("KILN_RUN_ID".into(), noise.clone());
            all.insert("GITHUB_RUN_ATTEMPT".into(), noise.clone());
            all.insert("UNDECLARED_VALUE".into(), noise);
            let after = relevant_env(&all, &declared, &[], &u.definition, &BTreeSet::new());
            prop_assert_eq!(&kept, &after);
            prop_assert_eq!(weak(&Unit { env: kept, ..u.clone() }), weak(&Unit { env: after, ..u }));
        }

        /// The same entry under another component, or split differently between a name and
        /// its value, keys differently: the encoding is unambiguous.
        #[test]
        fn w24_r01_the_encoding_is_unambiguous(u in unit(), k in "[A-Z_]{1,6}", v in "[a-z0-9]{1,6}") {
            let mut a = u.clone();
            let mut b = u.clone();
            a.env.clear();
            b.env.clear();
            a.inputs.clear();
            b.inputs.clear();
            a.env.insert(k.clone(), v.clone());
            b.inputs.insert(k.clone(), v.clone());
            prop_assert_ne!(weak(&a), weak(&b));
            let mut c = a.clone();
            c.env.clear();
            c.env.insert(format!("{k}{v}"), String::new());
            prop_assert_ne!(weak(&a), weak(&c));
        }
    }

    #[test]
    fn w24_r04_strong_keys_add_what_was_read() {
        let u = Unit { kind: Kind::Step, definition: "cargo test".into(), secrets: BTreeSet::new(), env: BTreeMap::new(), platform: Platform::default(), inputs: BTreeMap::new(), upstream: BTreeMap::new(), trust: "trusted".into() };
        let w = weak(&u);
        let none = strong(&w, &PathSet::new());
        assert_ne!(w, none, "a strong key is its own domain");
        let read = |path: &str, r: Read| PathSet::from([(path.to_owned(), r)]);
        let a = strong(&w, &read("src/lib.rs", Read::File("d1".into())));
        assert_ne!(a, none);
        assert_ne!(a, strong(&w, &read("src/lib.rs", Read::File("d2".into()))), "a changed file");
        assert_ne!(a, strong(&w, &read("src/lib.rs", Read::Dir("d1".into()))), "a folder, not a file");
        assert_ne!(strong(&w, &read("src/lib.rs", Read::Absent)), none, "a path looked for and absent");
        assert_eq!(a, strong(&w, &read("src/lib.rs", Read::File("d1".into()))));
        assert_eq!(w.hex().len(), 64);
    }

    #[test]
    fn w24_r05_secrets_and_per_run_values_stay_out_unless_used() {
        let all = BTreeMap::from([
            ("KILN_RUN_ID".to_owned(), "r1".to_owned()),
            ("GITHUB_SHA".to_owned(), "abc".to_owned()),
            ("CARGO_INCREMENTAL".to_owned(), "0".to_owned()),
            ("RUSTFLAGS".to_owned(), "-Dwarnings".to_owned()),
            ("PATH".to_owned(), "/bin".to_owned()),
            ("MODE".to_owned(), "fast".to_owned()),
        ]);
        let declared = BTreeSet::from(["MODE".to_owned()]);
        let kept = relevant_env(&all, &declared, &["CARGO_*", "RUSTFLAGS"], "cargo build", &BTreeSet::new());
        assert_eq!(kept.keys().map(String::as_str).collect::<Vec<_>>(), ["CARGO_INCREMENTAL", "MODE", "RUSTFLAGS"]);
        // Named in the text, or seen read, a per-run variable counts.
        let named = relevant_env(&all, &declared, &[], "echo $GITHUB_SHA", &BTreeSet::from(["PATH".to_owned()]));
        assert_eq!(named.keys().map(String::as_str).collect::<Vec<_>>(), ["GITHUB_SHA", "MODE", "PATH"]);
    }

    /// W25 on W24-R01: a code workflow's plan leg is a unit of its own kind: one alike in every
    /// other part to a leg keys apart from it, weak and strong.
    #[test]
    fn w25_a_plan_unit_keys_apart_from_a_leg() {
        let plan = Unit {
            kind: Kind::Plan,
            definition: "{\"event\":\"push\",\"ref\":\"refs/heads/main\"}".into(),
            secrets: BTreeSet::new(),
            env: BTreeMap::new(),
            platform: Platform { toolchains: BTreeMap::from([("node".into(), "sha256:t".into())]), ..Platform::default() },
            inputs: BTreeMap::from([("program".into(), "tree:1".into())]),
            upstream: BTreeMap::new(),
            trust: "trusted".into(),
        };
        let leg = Unit { kind: Kind::Leg, ..plan.clone() };
        assert_ne!(weak(&plan), weak(&leg));
        assert_eq!(serde_json::to_string(&Kind::Plan).ok().as_deref(), Some("\"plan\""));
    }

    /// AD-2 / CI-W1-C: Slates VFS observed read/write pathsets eliminate `.gitignore` blindspots:
    /// mutating a `.gitignore`d input or output always invalidates the strong key, self-produced
    /// writes do not pollute external reads, and two-phase lookup re-probes `.gitignore`d paths.
    #[test]
    fn ad2_slates_vfs_gitignored_path_invalidates_strong_key() -> Result<(), serde_json::Error> {
        let u = Unit {
            kind: Kind::Step,
            definition: "cargo build".into(),
            secrets: BTreeSet::new(),
            env: BTreeMap::new(),
            platform: Platform { os: "linux".into(), arch: "amd64".into(), ..Platform::default() },
            inputs: BTreeMap::from([("src/lib.rs".into(), "tree:1".into())]),
            upstream: BTreeMap::new(),
            trust: "trusted:main".into(),
        };
        let w = weak(&u);
        let mut t1 = VfsTrace::new();
        t1.record_read("./src/lib.rs", Read::File("sha256:src1".into()));
        // `.gitignore`d generated codegen file read by the step (invisible to `git status`).
        t1.record_read("target/codegen/.gitignored_schema.rs", Read::File("sha256:gen1".into()));
        t1.record_read(".env.local", Read::Absent);
        // `.gitignore`d output written by the step (using Windows backslash + `..` traversal).
        t1.record_write("dist\\sub\\..\\.gitignored_bundle.js", Write::File("sha256:out1".into()));
        // Reading back its own freshly written output via POSIX/relative spelling must not
        // register as an external input read.
        t1.record_read("./dist/.gitignored_bundle.js", Read::File("sha256:out1".into()));
        assert!(!t1.reads.contains_key("dist/.gitignored_bundle.js"));
        assert!(t1.writes.contains_key("dist/.gitignored_bundle.js"));
        assert!(t1.reads.contains_key("src/lib.rs"));

        // Phase-2 recording strong key == Phase-2 lookup strong_reads on unchanged workspace.
        let recorded = strong(&w, &t1.reads);
        let unchanged = |p: &str| t1.reads.get(p).cloned().unwrap_or(Read::Absent);
        assert!(t1.reads_still_match(&unchanged));
        assert_eq!(strong_reads(&w, &t1, &unchanged), recorded, "two-phase VFS lookup must match recorded strong key");

        // Post-execution witness fingerprint is strictly distinct from the lookup key.
        let witness = execution_fingerprint(&w, &t1);
        assert_ne!(witness, w, "execution fingerprint is its own domain");
        assert_ne!(witness, recorded, "execution fingerprint is distinct from phase-2 lookup key");

        // Mutating the `.gitignore`d input file invalidates the strong lookup key (0 stale hits).
        let mutated = |p: &str| {
            if p == "target/codegen/.gitignored_schema.rs" {
                Read::File("sha256:gen2".into())
            } else {
                t1.reads.get(p).cloned().unwrap_or(Read::Absent)
            }
        };
        assert!(!t1.reads_still_match(&mutated));
        assert_ne!(strong_reads(&w, &t1, &mutated), recorded, "mutated .gitignore'd input must invalidate strong key");

        // Creating a previously absent `.gitignore`d probe (`.env.local`) invalidates the strong key.
        let env_created = |p: &str| {
            if p == ".env.local" {
                Read::File("sha256:secret-override".into())
            } else {
                t1.reads.get(p).cloned().unwrap_or(Read::Absent)
            }
        };
        assert_ne!(strong_reads(&w, &t1, &env_created), recorded, "newly present .gitignore'd probe must invalidate strong key");

        // Mutating a `.gitignore`d output changes both `writes_digest` and `execution_fingerprint`,
        // while keeping the input-only strong lookup key stable.
        let mut t_out = t1.clone();
        t_out.record_write("dist/.gitignored_bundle.js", Write::File("sha256:out2".into()));
        assert_eq!(strong(&w, &t_out.reads), recorded);
        assert_ne!(t1.writes_digest(), t_out.writes_digest());
        assert_ne!(witness, execution_fingerprint(&w, &t_out));

        // Windows backslash & `..` traversal normalization.
        assert_eq!(VfsTrace::normalize_path("dist\\out"), "dist/out");
        assert_eq!(VfsTrace::normalize_path("src\\.gen.rs"), "src/.gen.rs");
        assert_eq!(VfsTrace::normalize_path("dist/sub/../a.js"), "dist/a.js");
        assert_eq!(VfsTrace::normalize_path("/a/b/../../.."), "/");
        assert_eq!(VfsTrace::normalize_path("C:\\work\\sub\\..\\a.rs"), "C:/work/a.rs");
        assert_eq!(VfsTrace::normalize_path("../outside/file.rs"), "../outside/file.rs");

        // Sequential merge keeps earlier external reads and drops reads of earlier writes.
        let mut downstream = VfsTrace::new();
        downstream.record_read("dist/.gitignored_bundle.js", Read::File("sha256:out1".into()));
        downstream.record_read("target/codegen/.extra_ignored", Read::File("sha256:extra".into()));
        downstream.record_write("dist/final.tar", Write::File("sha256:final".into()));
        let mut merged = t1.clone();
        merged.merge(downstream);
        assert!(!merged.reads.contains_key("dist/.gitignored_bundle.js"));
        assert!(merged.reads.contains_key("target/codegen/.extra_ignored"));
        assert!(merged.writes.contains_key("dist/final.tar"));

        // JSON round-trip preserves exact strong key & execution fingerprint.
        let back: VfsTrace = serde_json::from_str(&serde_json::to_string(&t1)?)?;
        assert_eq!(strong(&w, &back.reads), recorded);
        assert_eq!(execution_fingerprint(&w, &back), witness);
        Ok(())
    }
}
