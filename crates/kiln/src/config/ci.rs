//! `[ci]`: CI settings (docs/ci.md). Each workstream adds its own section here as a field of
//! [`Ci`] with its own struct below, every field defaulted, so a config without `[ci]` keeps
//! today's behaviour.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Ci {
    /// Deprecated: unified Kiln CI is on by default (`true`); kept accepted so existing configs
    /// continue to parse cleanly under `deny_unknown_fields`.
    pub enabled: bool,
    /// Whether `.github/workflows` run (docs/ci.md W02-R02): `on` (the default), `auto` (when a
    /// commit has no `.kiln/` workflow) or `off`. Repositories can override it.
    pub github_workflows: kiln_ci::wf::GithubWorkflows,
    /// Deprecated: `.kiln/` workflows always run on unified Kiln CI (`true`; legacy CI v1 is
    /// retired). Kept accepted so existing configs continue to parse cleanly.
    pub kiln_workflows: bool,
    /// Culprit finding starts on its own for each new failure with two or more suspects (docs/ci.md
    /// W28-R57). Off until declared: kiln decides it only then.
    pub culprits: bool,
    /// Branches whose culprit finding is a gate's: its tries go at once, at gate priority
    /// (W28-R57); elsewhere they run at low priority.
    pub culprit_gates: Vec<String>,
    /// Route GitHub's hosted labels (`ubuntu-latest`, `macos-latest`, …) by OS and architecture
    /// (docs/ci.md W05-R21). On by default so GitHub Actions workflows run out of the box.
    pub github_labels: bool,
    /// `[[ci.routing]]`: the server's routing rules (docs/ci.md W05-R21), applied before any
    /// organization's, repository's or default rule, so their executor and image win:
    ///
    /// ```toml
    /// [[ci.routing]]
    /// match = { labels = ["ubuntu-latest"] }
    /// executor = ["host"]
    /// ```
    pub routing: Vec<kiln_ci::sched::routing::Rule>,
    /// Pools of executors kiln starts and stops (docs/ci.md W13-R09):
    ///
    /// ```toml
    /// [[ci.pools]]
    /// name = "docker-linux"
    /// executor = "docker"
    /// hosts = "executors contains docker"
    /// image = "kiln/runner-ubuntu-24.04"
    /// labels = ["ubuntu-latest", "linux", "x64"]
    /// min_idle = 2
    /// max = 32
    /// per_host_max = 16
    /// idle_timeout = "10m"
    /// ```
    pub pools: Vec<kiln_ci::sched::pools::PoolSpec>,
    /// Runners kept for matching legs in windows (docs/ci.md W05-R12); a pool's own go in its
    /// `reserve`:
    ///
    /// ```toml
    /// [[ci.reservations]]
    /// name = "nightly-bench"
    /// runners = "custom.rack == bench"
    /// for = "workflow == 'bench'"
    /// cron = "0 2 * * *"
    /// duration = "2h"
    /// ```
    pub reservations: Vec<kiln_ci::sched::reserve::ReservationSpec>,
    pub cache: Cache,
    /// `[ci.work]`: the work ledger's quotas (docs/ci.md W24-R15, R21, AC12).
    pub work: Work,
    pub artifacts: Artifacts,
    pub oidc: Oidc,
    pub actions: Actions,
    /// W29-R26: opt-in Require lockfile and moved-tag refusal, combined with trusted trunk.
    pub locks: kiln_ci::lock::verify::Policy,
    /// `[[ci.notify]]`: the server's notification rules (docs/ci.md W19-R06), before each
    /// repository's `.kiln/notify.yaml`:
    ///
    /// ```toml
    /// [[ci.notify]]
    /// on = ["run.failed", "run.fixed"]
    /// where = "github.ref_name == 'main'"
    /// to = ["slack:#ci"]
    /// throttle = "10m"
    /// ```
    pub notify: Vec<crate::ci::notify::Rule>,
    pub scheduler: Scheduler,
    pub fairness: Fairness,
    /// `[ci.budgets."<tenant>"]`: tenant budgets (docs/needs.md §9.1; W05-R11, LB08), a
    /// repository's (`acme/app`) or an organization's (`acme`, each of its repositories), off until
    /// one is declared. Runs placed through owners (`kiln run`, MCP `run`, `kiln.machines.run`,
    /// agent sessions) are held back until their worst case fits:
    ///
    /// ```toml
    /// [ci.budgets."acme/app"]
    /// per = "1d"              # the period, from 00:00 UTC
    /// cpu = "200h"            # CPU time a period: 200 core-hours
    /// gpu = "8h"              # GPU time a period
    /// memory = "512Gi*1d"     # memory × time a period
    /// require_timeout = true  # the default: a run without `--timeout` has no worst case
    /// ```
    pub budgets: std::collections::BTreeMap<String, Budget>,
    pub insights: Insights,
    pub untrusted: Untrusted,
    /// Where requests to addresses someone gave kiln may go besides the public internet (docs/ci.md
    /// W22-AC07): webhooks, channels and integrations' checks never reach this machine, private
    /// networks or link-local addresses (a cloud's metadata service) unless one of these allows
    /// it: a host (`hooks.corp`, `hooks.corp:8443`, `*.corp`), an address, or a network
    /// (`10.0.0.0/8`).
    pub allow_private_targets: Vec<String>,
    /// `[ci.github]`: the GitHub App kiln acts through on GitHub (docs/ci.md W14-R10, W23): its
    /// id and private key, or none (the App the manifest flow made, kept in the store).
    ///
    /// ```toml
    /// [ci.github]
    /// app_id = 123456
    /// private_key_file = "/etc/kiln/github-app.pem"
    /// webhook_secret_file = "/etc/kiln/github-webhook-secret"
    /// # GitHub Enterprise Server: api_url = "https://ghe.example.com/api/v3", web_url = "https://ghe.example.com"
    /// ```
    pub github: GithubApp,
    /// `[[ci.gitlab]]`: GitLab instances kiln acts on (docs/ci.md W23-R04; docs/deploy-api.md §7),
    /// GitLab.com or self-managed, each with a token (a group's or project's access token, or a
    /// person's) with the `api` scope.
    ///
    /// ```toml
    /// [[ci.gitlab]]
    /// url = "https://gitlab.com"
    /// token_file = "/etc/kiln/gitlab-token"
    /// webhook_secret_file = "/etc/kiln/gitlab-webhook-secret"   # the webhooks' secret token
    /// groups = ["acme"]                                          # what the token covers; none: everything
    /// ```
    pub gitlab: Vec<GitlabHost>,
    /// `[ci.bitbucket]`: Bitbucket Cloud (docs/ci.md W23-R05), with an access token (a workspace's,
    /// project's or repository's), or a user and an app password or API token (an API token's user
    /// is the account's email).
    ///
    /// ```toml
    /// [ci.bitbucket]
    /// token_file = "/etc/kiln/bitbucket-token"
    /// # or: username = "kiln-bot", password_file = "/etc/kiln/bitbucket-app-password"
    /// webhook_secret_file = "/etc/kiln/bitbucket-webhook-secret"
    /// workspaces = ["acme"]
    /// # ssh_url = "ssh://git@bitbucket.org"   # where git reads over SSH (Argo CD, with a deploy key)
    /// ```
    pub bitbucket: Option<BitbucketHost>,
    /// `[ci.registry]`: kiln's own OCI registry at `/v2/` (docs/ci.md W12-R01).
    ///
    /// ```toml
    /// [ci.registry]
    /// listen = "0.0.0.0:5000"            # its own address too (the main origin serves it as well)
    /// anonymous_pull = ["acme/public"]   # namespaces anyone may pull
    /// max_blob = 21474836480             # bytes a blob may have (20 GiB)
    /// ```
    pub registry: Registry,
    /// `[ci.advisories]`: the advisory database the dependency graph's compare looks up the
    /// packages a change adds in (docs/ci.md W14-R11, for `actions/dependency-review-action`). None
    /// by default: the changes are listed without vulnerabilities, and the answer says so.
    ///
    /// ```toml
    /// [ci.advisories]
    /// osv = "https://api.osv.dev"   # OSV's API (it carries GitHub's advisories), sent those packages' purls
    /// ```
    pub advisories: Advisories,
    /// `[ci.attest]`: how kiln signs attestations (docs/ci.md W18-R02).
    ///
    /// ```toml
    /// [ci.attest]
    /// signing = "keyless"                       # kiln (its own key, the default), key, kms or keyless
    /// fulcio_url = "https://fulcio.example.com" # keyless: a Fulcio that trusts kiln's OIDC issuer
    /// rekor_url = "https://rekor.example.com"
    /// # key: key_file = "/etc/kiln/cosign.key", key_password_file = "/etc/kiln/cosign.password"
    /// # kms: kms = "awskms:///arn:aws:kms:eu-west-1:123456789012:key/…", integration = "aws-signing"
    /// trusted_root = "/etc/kiln/trusted_root.json" # keyless bundles verify against it (default: Sigstore's public one)
    /// ```
    pub attest: Attest,
    /// `[ci.land_signing]`: the land queue signs the commits it writes (docs/ci.md W14-R07).
    ///
    /// ```toml
    /// [ci.land_signing]
    /// key = "/etc/kiln/land_ed25519"   # an SSH private key; with format = "openpgp", a key id
    /// ```
    pub land_signing: Option<LandSigning>,
    /// Whether a new repository kiln hosts requires the commits pushed to it to be signed by
    /// someone kiln verifies (`required`, the default) or only warns (`warn`), where its
    /// `.kiln/review.yaml` doesn't say (docs/ci.md W27-R03). Repositories from before warn.
    pub signatures: kiln_ci::land::SignatureMode,
    /// `[ci.trail]`: when kiln signs a checkpoint of its trail of signed statements (docs/ci.md
    /// W27-R09).
    pub trail: Trail,
    /// `kiln workflow run`'s own server (docs/ci.md W17-R06): every leg runs on its one runner,
    /// whatever names for runners its `runs-on` uses. Not a setting.
    #[serde(skip)]
    pub local: bool,
}

impl Default for Ci {
    fn default() -> Self {
        Self {
            enabled: true,
            github_workflows: kiln_ci::wf::GithubWorkflows::default(),
            kiln_workflows: true,
            culprits: false,
            culprit_gates: Vec::new(),
            github_labels: true,
            routing: Vec::new(),
            pools: Vec::new(),
            reservations: Vec::new(),
            cache: Cache::default(),
            work: Work::default(),
            artifacts: Artifacts::default(),
            oidc: Oidc::default(),
            actions: Actions::default(),
            locks: kiln_ci::lock::verify::Policy::default(),
            notify: Vec::new(),
            scheduler: Scheduler::default(),
            fairness: Fairness::default(),
            budgets: std::collections::BTreeMap::new(),
            insights: Insights::default(),
            untrusted: Untrusted::default(),
            allow_private_targets: Vec::new(),
            github: GithubApp::default(),
            gitlab: Vec::new(),
            bitbucket: None,
            registry: Registry::default(),
            advisories: Advisories::default(),
            attest: Attest::default(),
            land_signing: None,
            signatures: kiln_ci::land::SignatureMode::default(),
            trail: Trail::default(),
            local: false,
        }
    }
}

/// `[ci.trail]`'s settings: kiln signs a checkpoint of its trail once `checkpoint_every` entries
/// came after the last one, or the oldest of them has waited `checkpoint_minutes`, whichever comes
/// first (docs/ci.md W27-R09).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Trail {
    pub checkpoint_every: u64,
    pub checkpoint_minutes: u64,
}

impl Default for Trail {
    fn default() -> Self {
        Trail { checkpoint_every: 256, checkpoint_minutes: 10 }
    }
}

/// `[ci.advisories]`'s settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Advisories {
    /// OSV's API (`https://api.osv.dev`, or a mirror of it).
    pub osv: Option<String>,
}

/// The GitHub App's settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GithubApp {
    pub app_id: Option<u64>,
    pub private_key_file: Option<std::path::PathBuf>,
    pub webhook_secret_file: Option<std::path::PathBuf>,
    /// GitHub's REST API.
    pub api_url: String,
    /// GitHub's web origin: repositories there are GitHub's.
    pub web_url: String,
}

impl Default for GithubApp {
    fn default() -> Self {
        GithubApp { app_id: None, private_key_file: None, webhook_secret_file: None, api_url: "https://api.github.com".into(), web_url: "https://github.com".into() }
    }
}

/// A GitLab kiln acts on.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GitlabHost {
    /// Its web origin: repositories there are this GitLab's.
    pub url: String,
    /// Its REST API (`{url}/api/v4` unless set).
    pub api_url: Option<String>,
    pub token_file: std::path::PathBuf,
    pub webhook_secret_file: Option<std::path::PathBuf>,
    /// The groups the token covers (`acme`, `acme/platform`); none: every project there.
    pub groups: Vec<String>,
}

impl Default for GitlabHost {
    fn default() -> Self {
        GitlabHost { url: "https://gitlab.com".into(), api_url: None, token_file: std::path::PathBuf::new(), webhook_secret_file: None, groups: Vec::new() }
    }
}

/// Bitbucket Cloud, as kiln acts on it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BitbucketHost {
    pub web_url: String,
    pub api_url: String,
    /// An access token.
    pub token_file: Option<std::path::PathBuf>,
    /// Or a user and their app password (or API token).
    pub username: Option<String>,
    pub password_file: Option<std::path::PathBuf>,
    pub webhook_secret_file: Option<std::path::PathBuf>,
    /// The workspaces it covers; none: every one.
    pub workspaces: Vec<String>,
    /// Where git reads its repositories over SSH (`ssh://git@<web_url's host>` unless set): Argo
    /// CD reads a release repository there with a deploy key kiln makes.
    pub ssh_url: Option<String>,
}

impl Default for BitbucketHost {
    fn default() -> Self {
        BitbucketHost {
            web_url: "https://bitbucket.org".into(),
            api_url: "https://api.bitbucket.org/2.0".into(),
            token_file: None,
            username: None,
            password_file: None,
            webhook_secret_file: None,
            workspaces: Vec::new(),
            ssh_url: None,
        }
    }
}

/// kiln's OCI registry.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Registry {
    /// An address of its own (`0.0.0.0:5000`), beside the main origin's `/v2/`.
    pub listen: Option<String>,
    /// Namespaces (`acme`, `acme/public`; `*`: all) anyone may pull from, without signing in.
    pub anonymous_pull: Vec<String>,
    /// The biggest blob, in bytes (20 GiB by default).
    pub max_blob: Option<u64>,
    /// The names images use for kiln's registry besides the public URL's host
    /// (`registry.example.com`): an attestation about such an image is attached to it (W18).
    pub hosts: Vec<String>,
    /// `[[ci.registry.mirrors]]`: pull-through caches of other registries (docs/ci.md W12-R02).
    ///
    /// ```toml
    /// [[ci.registry.mirrors]]
    /// upstream = "docker.io"            # ghcr.io, quay.io, gcr.io, us-docker.pkg.dev, public.ecr.aws, mcr.microsoft.com, registry.k8s.io, …
    /// listen = "0.0.0.0:5001"           # Docker's registry-mirrors (Docker Hub) pull here, at the root
    /// anonymous = true                  # pulls without signing in (a public upstream's)
    /// username = "kiln"                 # the upstream's credentials (Docker Hub's pull limits)
    /// password_file = "/etc/kiln/dockerhub-token"
    /// ```
    pub mirrors: Vec<Mirror>,
    /// `[[ci.registry.proxies]]`: caching proxies for package registries at
    /// `/_kiln/proxy/<name>/…` (docs/ci.md W12-R04, R05, R06).
    ///
    /// ```toml
    /// [[ci.registry.proxies]]
    /// ecosystem = "npm"                 # pypi, crates, go, maven, nuget, rubygems, http
    /// # upstream = "https://registry.npmjs.org"   (each ecosystem's public one by default; a private one's, R05)
    /// # token_file = "…", or username + password_file: the upstream's credentials
    /// ttl = 300                         # seconds an index is trusted before asking again
    /// ```
    pub proxies: Vec<Proxy>,
}

/// A package registry kiln proxies.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Proxy {
    /// `npm`, `pypi`, `crates`, `go`, `maven`, `nuget`, `rubygems`, `http`.
    pub ecosystem: String,
    /// The path it's under (`/_kiln/proxy/<name>/`); the ecosystem's name by default.
    pub name: Option<String>,
    /// The upstream (its index's, for PyPI and crates.io), when not the ecosystem's public one.
    pub upstream: Option<String>,
    /// Where the upstream keeps its packages, when elsewhere (PyPI's files, crates.io's crates).
    pub files: Option<String>,
    /// `http`: the hosts it may reach; Go: checksum databases besides `sum.golang.org`.
    pub hosts: Vec<String>,
    /// Anyone may read through it, without signing in.
    pub anonymous: bool,
    pub token_file: Option<std::path::PathBuf>,
    pub username: Option<String>,
    pub password_file: Option<std::path::PathBuf>,
    /// Seconds an index is trusted (300).
    pub ttl: Option<u64>,
    /// Every job's tools use it by themselves: npm's, pip's and uv's, Go's, Maven's, RubyGems'
    /// and Bundler's, conda's settings point at it, with the job's token.
    pub jobs: bool,
}

/// A registry kiln pulls through.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Mirror {
    /// The upstream, as image references name it (`docker.io`, `ghcr.io`).
    pub upstream: String,
    /// Its API, when not the upstream's own (`https://<upstream>`; Docker Hub's is known).
    pub url: Option<String>,
    /// Names through kiln start with this (default: the upstream): `/v2/docker.io/library/alpine/…`.
    pub prefix: Option<String>,
    /// An address serving it at the root, for Docker's `registry-mirrors`.
    pub listen: Option<String>,
    /// Anyone may pull through it, without signing in.
    pub anonymous: bool,
    pub username: Option<String>,
    pub password_file: Option<std::path::PathBuf>,
    /// Seconds a tag is trusted before asking the upstream again (300).
    pub tag_ttl: Option<u64>,
}

impl Mirror {
    /// The names' prefix through kiln.
    pub fn prefix(&self) -> String {
        self.prefix.clone().unwrap_or_else(|| self.upstream.clone()).trim_matches('/').to_owned()
    }
}

impl Registry {
    pub fn max_blob_bytes(&self) -> u64 {
        self.max_blob.unwrap_or(20 << 30)
    }
}

/// How attestations are signed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Attest {
    /// `kiln` (its own key), `key`, `kms` or `keyless`.
    pub signing: Option<String>,
    /// `key`: cosign's key file (or a PKCS#8 or SEC1 PEM), and its password's file.
    pub key_file: Option<std::path::PathBuf>,
    pub key_password_file: Option<std::path::PathBuf>,
    /// `kms`: the key (`awskms:///<arn>`), and the `aws` integration kiln reaches it with.
    pub kms: Option<String>,
    pub integration: Option<String>,
    /// `keyless`: Fulcio and Rekor, and the audience of kiln's identity token for Fulcio.
    pub fulcio_url: Option<String>,
    pub rekor_url: Option<String>,
    /// Which of Rekor's APIs `rekor_url` speaks: `v1` (the default), or `v2` (rekor-tiles, which
    /// takes hashedrekord entries alone: the trail's anchors, not keyless signing's DSSE entries).
    pub rekor_api: RekorApi,
    pub audience: Option<String>,
    /// The Sigstore trusted root (`trusted_root.json`: its Fulcios, Rekors and CT logs) keyless
    /// bundles are verified against: the instance's kiln signs with, when that's its own.
    /// Without one, Sigstore's public instance's, through its TUF repository.
    pub trusted_root: Option<std::path::PathBuf>,
}

/// Which of Rekor's APIs kiln speaks to `[ci.attest] rekor_url` (docs/seams.md, "Sigstore").
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RekorApi {
    #[default]
    V1,
    V2,
}

/// How landed commits are signed.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LandSigning {
    /// An SSH private key file (`ssh`), or a key id (`openpgp`, `x509`).
    pub key: String,
    /// `ssh` (the default), `openpgp` or `x509`, as git's `gpg.format`.
    pub format: Option<String>,
}

impl Ci {
    /// Where requests to addresses someone supplied may go (`allow_private_targets`).
    pub fn reach(&self) -> crate::http::io::Reach {
        crate::http::io::Reach { allow: self.allow_private_targets.clone() }
    }
}

/// `[ci.scheduler]`: how waiting legs are ordered (docs/ci.md W05-R09, R10).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Scheduler {
    /// Priority a waiting leg gains per minute in its tenant's own order (W05-R09), so a tenant's
    /// own high-priority stream doesn't starve its low-priority legs.
    pub aging_per_minute: f64,
    /// Seconds a leg is expected to take when its job has no history (W19's medians).
    pub default_cost_seconds: f64,
    /// `slots` (each runner takes its `slots` legs at once) or `resources` (W05-R03): a runner
    /// offers what its facts say it has (CPUs, memory, the work volume's free disk, GPUs), times
    /// `overcommit`, and a leg takes what its job's `resources:` asks, else `default_request`.
    pub mode: String,
    pub overcommit: Overcommit,
    pub default_request: kiln_ci::sched::pools::ResourceSpec,
    /// `event` (W05-R09's defaults by event) or `intent` (W28-R64): gate 90, someone waiting 80,
    /// trunk 60, work in progress 40, a job's own `priority:` still first. Each also sets a leg's
    /// class (W05-R30): a manual run `interactive`, a land `land`, a schedule `background`, the
    /// rest `batch`; or a gate `land`, someone waiting `interactive`, the rest `batch`.
    pub priority: String,
    /// What fair share is between, outermost first (W05-R10, W28-R66): `repo`, then `actor` (the
    /// agent or person a commit is attributed to), then `lane` (a workflow on a branch).
    pub fair_by: Vec<String>,
    /// `[ci.scheduler.admission]` (docs/ci.md W24-R19): off when unset.
    pub admission: Option<Admission>,
    /// The share of a runner's CPUs and memory placement fills it to, by its live samples (docs/ci.md
    /// W05-R03, docs/runners.md): a leg goes only where it leaves the runner within it. A person's
    /// setting, with their reason; unset, it's derived for each runner: its CPUs to the knee of a
    /// queue of as many servers, its memory to what the kernel says is available
    /// (`kiln_ci::sched::state::TargetUse`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_use: Option<f64>,
    /// Whether runners' live samples place work at all (W05-R03's headroom): off, CI legs and v1
    /// jobs go by slots or resources alone, as before. kiln's own integration tests turn it off:
    /// their runners share whatever machine runs the tests, whose load isn't theirs to wait for.
    pub headroom: bool,
}

impl Scheduler {
    /// Resource mode (W05-R03).
    pub fn resources(&self) -> bool {
        self.mode.trim().eq_ignore_ascii_case("resources")
    }

    /// Priority by intent (W28-R64).
    pub fn by_intent(&self) -> bool {
        self.priority.trim().eq_ignore_ascii_case("intent")
    }

    /// `fair_by` as the scheduler takes it: always the repository first; unknown names left out.
    pub fn fair_levels(&self) -> Vec<kiln_ci::sched::FairBy> {
        use kiln_ci::sched::FairBy;
        let mut out = vec![FairBy::Repo];
        for l in &self.fair_by {
            let level = match l.trim().to_ascii_lowercase().as_str() {
                "actor" => FairBy::Actor,
                "lane" => FairBy::Lane,
                _ => continue,
            };
            if !out.contains(&level) {
                out.push(level);
            }
        }
        out
    }
}

impl Default for Scheduler {
    fn default() -> Self {
        let d = kiln_ci::sched::state::Config::default();
        Scheduler {
            aging_per_minute: f64::from(d.aging_per_minute) / 1000.0,
            default_cost_seconds: kiln_ci::sched::units::secs(d.default_cost),
            mode: "slots".into(),
            overcommit: Overcommit::default(),
            default_request: Default::default(),
            priority: "event".into(),
            fair_by: vec!["repo".into()],
            admission: None,
            target_use: None,
            headroom: true,
        }
    }
}

/// `[ci.scheduler.admission]` (docs/ci.md W24-R19): legs heavy on I/O (their job's `resources: {
/// io: heavy }`, or their job's legs lately took `heavy_after` seconds or more) aren't started on a
/// runner whose I/O pressure is past `io_full` (scaled by the leg's `io-weight`) or whose work
/// volume has less than `disk_free` free. Runners that don't report them aren't held.
///
/// ```toml
/// [ci.scheduler.admission]
/// io_full = 50          # percent: PSI's `full avg10`, for a leg of an even I/O weight; the
///                       # default, the knee of one queue (`kiln_ci::sched::load::IO_FULL_KNEE_PCT`)
/// disk_free = "20Gi"
/// heavy_after = 600     # unset: only legs whose job says so are heavy
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Admission {
    pub io_full: f64,
    pub disk_free: String,
    pub heavy_after: Option<f64>,
}

impl Default for Admission {
    fn default() -> Self {
        Admission { io_full: kiln_ci::sched::load::IO_FULL_KNEE_PCT, disk_free: "20Gi".into(), heavy_after: None }
    }
}

impl Admission {
    /// As the scheduler takes it; why not when a value doesn't read.
    pub fn admission(&self) -> Result<kiln_ci::sched::load::Admission, String> {
        if !self.io_full.is_finite() || !(0.0..=100.0).contains(&self.io_full) {
            return Err(format!("`[ci.scheduler.admission] io_full` is a percentage from 0 to 100, not {}", self.io_full));
        }
        let disk_free = kiln_ci::sched::routing::number(self.disk_free.trim()).filter(|n| n.is_finite() && *n >= 0.0).ok_or_else(|| format!("`[ci.scheduler.admission] disk_free` isn't a size (`20Gi`, `500G`): `{}`", self.disk_free))?;
        if let Some(h) = self.heavy_after.filter(|h| !h.is_finite() || *h < 0.0) {
            return Err(format!("`[ci.scheduler.admission] heavy_after` is seconds, not {h}"));
        }
        // In the engine's integers (docs/needs.md, E1): hundredths of a percent, milliseconds.
        let io_full = kiln_ci::sched::units::hundredths_of_percent(self.io_full).unwrap_or(10_000);
        let heavy_after = self.heavy_after.and_then(kiln_ci::sched::units::ms_of_secs);
        Ok(kiln_ci::sched::load::Admission { io_full, disk_free: disk_free as u64, heavy_after })
    }
}

/// How far past what a runner has its legs may ask, in resource mode: CPUs 1.5 times, memory and
/// disk once.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Overcommit {
    pub cpu: f64,
    pub memory: f64,
    pub disk: f64,
}

impl Default for Overcommit {
    fn default() -> Self {
        // The engine's, in thousandths, as people write them (`1.5`).
        let d = kiln_ci::sched::state::Config::default();
        let factor = |m: u32| f64::from(m) / 1000.0;
        Overcommit { cpu: factor(d.overcommit_cpu), memory: factor(d.overcommit_mem), disk: factor(d.overcommit_disk) }
    }
}

/// One tenant's budget (`[ci.budgets."<tenant>"]`, docs/needs.md §9.1; W05-R11, LB08): a period's
/// rights in the dimensions it names, each the person's setting (none has a default).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Budget {
    /// The period (`1d`, `7d`, `6h`): periods run from the Unix epoch, a day's from 00:00 UTC.
    pub per: String,
    /// CPU time a period, as one CPU's time (`200h`: 200 core-hours).
    pub cpu: Option<String>,
    /// Memory × time a period, `<size>*<duration>` (`512Gi*1d`).
    pub memory: Option<String>,
    /// GPU time a period, as one GPU's time (`8h`).
    pub gpu: Option<String>,
    /// A run of the tenant must say its timeout, or it's answered never: without one it has no
    /// worst case to reserve. Off, a run without one reserves until its period ends, and what it
    /// uses past that is taken from what's free where it ends, or counted as overspent.
    pub require_timeout: bool,
}

impl Default for Budget {
    fn default() -> Self {
        Budget { per: String::new(), cpu: None, memory: None, gpu: None, require_timeout: true }
    }
}

impl Budget {
    /// As placement's core takes it, in its integers: milli-CPU·ms, MiB·ms and GPU·ms a period.
    pub fn decl(&self, tenant: &str) -> Result<kiln_ci::place::budget::Decl, String> {
        let at = |what: &str| format!("`[ci.budgets.\"{tenant}\"] {what}`");
        let ms = |what: &str, s: &str| -> Result<u64, String> {
            let secs = kiln_ci::work::reap::parse_duration(s).map_err(|e| format!("{}: {e}", at(what)))?;
            secs.checked_mul(1000).ok_or_else(|| format!("{}: `{s}` is too long", at(what)))
        };
        if tenant.is_empty() {
            return Err("`[ci.budgets]` names a budget with no tenant".into());
        }
        if self.per.trim().is_empty() {
            return Err(format!("{} is the budget's period (`1d`, `7d`, `6h`)", at("per")));
        }
        let per = ms("per", &self.per)?;
        if per == 0 {
            return Err(format!("{}: a period is longer than nothing", at("per")));
        }
        let cpu = self.cpu.as_deref().map(|s| ms("cpu", s).and_then(|t| t.checked_mul(1000).ok_or_else(|| format!("{}: `{s}` is too much", at("cpu"))))).transpose()?;
        let gpu = self.gpu.as_deref().map(|s| ms("gpu", s)).transpose()?;
        let memory = self
            .memory
            .as_deref()
            .map(|s| {
                let (size, time) = s.split_once('*').ok_or_else(|| format!("{}: `{s}` is size*duration (`512Gi*1d`)", at("memory")))?;
                let bytes = kiln_ci::sched::routing::number(size.trim()).filter(|b| b.is_finite() && *b >= 0.0).ok_or_else(|| format!("{}: `{size}` isn't a size (`512Gi`)", at("memory")))?;
                let mib = (bytes / kiln_ci::place::budget::MIB as f64).ceil() as u64;
                mib.checked_mul(ms("memory", time.trim())?).ok_or_else(|| format!("{}: `{s}` is too much", at("memory")))
            })
            .transpose()?;
        if cpu.is_none() && gpu.is_none() && memory.is_none() {
            return Err(format!("`[ci.budgets.\"{tenant}\"]` names no cpu, memory or gpu to budget"));
        }
        Ok(kiln_ci::place::budget::Decl { tenant: tenant.to_owned(), per, limit: [cpu, memory, None, gpu], require_timeout: self.require_timeout })
    }
}

/// `[ci.fairness]`: fair share and quotas by repository name (docs/ci.md W05-R10, R11).
///
/// ```toml
/// [ci.fairness]
/// weights = { "acme/app" = 2 }   # 1 when not named
/// quotas = { "acme/big" = 10 }   # legs in progress at most
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Fairness {
    pub weights: std::collections::HashMap<String, f64>,
    pub quotas: std::collections::HashMap<String, usize>,
}

/// `[ci.insights]` (docs/ci.md W19-R01): what a runner-minute costs, by pool (a runner's
/// `pool:<name>` label; `default` for the rest), for the cost columns of Insights.
///
/// ```toml
/// [ci.insights]
/// cost_per_minute = { default = 0.008, gpu = 0.12 }
/// currency = "USD"
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Insights {
    pub cost_per_minute: std::collections::HashMap<String, f64>,
    pub currency: String,
}

/// `[ci.untrusted]`: runs of code from outside a repository's trust (docs/ci.md W18-R05..R08):
/// fork pull requests, other people's local runs, and what this marks.
///
/// ```toml
/// [ci.untrusted]
/// require_approval = "first-time"   # or "all-external", "none"
/// executors = ["firecracker", "shards", "docker"]
/// allow_hosts = ["registry.npmjs.org", "*.pypi.org", "files.pythonhosted.org"]
/// repos = ["acme/sandbox-*"]
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Untrusted {
    /// Which untrusted runs wait for a maintainer before any job starts (W18-R06).
    pub require_approval: kiln_ci::trust::Approval,
    /// The executors untrusted legs may run on, in order (W18-R07). The host only when listed.
    pub executors: Vec<String>,
    /// Docker for untrusted legs even when its engine runs as root (rootless only by default).
    pub rootful_docker: bool,
    /// Hosts (`*.example.com` for those under it, `:port` to narrow) untrusted legs may reach
    /// besides kiln's own server (W18-R08).
    pub allow_hosts: Vec<String>,
    /// Repositories (globs, `owner/name`) whose runs are all untrusted.
    pub repos: Vec<String>,
    /// People whose runs are untrusted wherever they run.
    pub actors: Vec<String>,
}

impl Default for Untrusted {
    fn default() -> Self {
        Untrusted {
            require_approval: kiln_ci::trust::Approval::FirstTime,
            executors: vec!["firecracker".into(), "shards".into(), "docker".into()],
            rootful_docker: false,
            allow_hosts: Vec::new(),
            repos: Vec::new(),
            actors: Vec::new(),
        }
    }
}

impl Untrusted {
    /// Whether an administrator marked runs of `repo` by `actor` untrusted.
    pub fn marks(&self, repo: &str, actor: &str) -> bool {
        self.repos.iter().any(|g| crate::ci::resources::glob_match(&g.to_ascii_lowercase(), &repo.to_ascii_lowercase())) || self.actors.iter().any(|a| a.eq_ignore_ascii_case(actor))
    }

    /// What routing needs of it.
    pub fn route(&self) -> kiln_ci::sched::routing::Untrusted {
        kiln_ci::sched::routing::Untrusted { executors: self.executors.clone(), rootful_docker: self.rootful_docker }
    }
}

/// `[ci.actions]`: which remote actions runs may use, and what to mirror ahead (docs/ci.md
/// W07-R04). Repositories can narrow this further (`/api/ci/actions/policy?repo=`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Actions {
    /// `owner/repo[/path][@ref]` globs a run may use; any when empty.
    pub allow: Vec<String>,
    /// Globs a run may not use, whatever `allow` says.
    pub deny: Vec<String>,
    /// Refuse tags and branches: every remote action pinned by its full commit SHA (`KCI4021`).
    pub require_sha_pins: bool,
    /// Actions to mirror by `kiln actions sync` (`owner/repo@ref`), for servers that will run
    /// without reaching GitHub.
    pub prefetch: Vec<String>,
    /// `[[ci.actions.sources]]`: where some owners' actions come from instead of GitHub, the
    /// first that names the owner (W07-R02).
    pub sources: Vec<ActionSource>,
}

impl Actions {
    pub fn policy(&self) -> kiln_ci::policy::Policy {
        kiln_ci::policy::Policy { allow: self.allow.clone(), deny: self.deny.clone(), require_sha_pins: self.require_sha_pins }
    }

    /// The source for `owner`'s actions, when one names it.
    pub fn source_of(&self, owner: &str) -> Option<&ActionSource> {
        let owner = owner.to_ascii_lowercase();
        self.sources.iter().find(|s| s.owners.iter().any(|g| crate::ci::resources::glob_match(&g.to_ascii_lowercase(), &owner)))
    }
}

/// Another home for some owners' actions (W07-R02): a git host (`url`, with `{owner}` and
/// `{repo}` filled in), or the repositories kiln hosts itself (`native`, W14-R01).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ActionSource {
    /// Owner globs (`acme`, `acme-*`).
    pub owners: Vec<String>,
    /// The clone URL: `https://git.example.com/{owner}/{repo}.git`.
    pub url: Option<String>,
    /// `owner/repo` is one of kiln's native repositories.
    pub native: bool,
}

/// Default percentage of the data volume capped for the work ledger (AD-2: 25% volume cap).
pub const DEFAULT_WORK_VOLUME_PERCENT: u8 = 25;
/// Default absolute ceiling (GiB) when deriving quotas from volume size.
pub const DEFAULT_WORK_MAX_CAP_GB: u64 = 256;
/// Default per-domain work ledger quotas (GiB), keeping value-density eviction active out of the box.
pub const DEFAULT_WORK_TRUSTED_GB: u64 = 128;
pub const DEFAULT_WORK_PROTECTED_GB: u64 = 64;
pub const DEFAULT_WORK_UNTRUSTED_GB: u64 = 32;
pub const DEFAULT_WORK_PERSON_GB: u64 = 32;
/// Default stochastic background re-execution audit rate (`2%` = 20,000 ppm, AD-2).
pub const DEFAULT_WORK_AUDIT_RATE: &str = "2%";

/// `[ci.work]`: what the work ledger keeps of each repository's results, by trust domain (docs/ci.md
/// W24-R15, R21, AC12; AD-2). Past a domain's quota, its entries that save the least time per byte
/// go, with the files they kept; one domain's entries never evict another's. Defaults to a bounded
/// non-zero quota (25% of the volume, capped at 256 GiB) and 2% stochastic background verification.
///
/// ```toml
/// [ci.work]
/// trusted_gb = 200
/// untrusted_gb = 20
/// volume_percent = 25
/// audit_rate = "2%"
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "WorkRaw")]
pub struct Work {
    pub trusted_gb: u64,
    pub protected_gb: u64,
    pub untrusted_gb: u64,
    /// Each person's (`person:<id>`).
    pub person_gb: u64,
    /// Maximum percentage of the data volume allocated to the work ledger (1..=90; 0 disables volume cap).
    pub volume_percent: u8,
    /// Absolute ceiling (GiB) on the volume-derived quota cap.
    pub max_cap_gb: u64,
    /// Stochastic background re-execution audit sampling rate (e.g. `"2%"`, `"0.5%"`, `"0%"`).
    pub audit_rate: String,
    /// Master switch for stochastic background re-execution auditing.
    pub audit_enabled: bool,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct WorkRaw {
    trusted_gb: u64,
    protected_gb: u64,
    untrusted_gb: u64,
    person_gb: u64,
    volume_percent: u8,
    max_cap_gb: u64,
    audit_rate: String,
    audit_enabled: bool,
}

impl Default for WorkRaw {
    fn default() -> Self {
        let d = Work::default();
        Self {
            trusted_gb: d.trusted_gb,
            protected_gb: d.protected_gb,
            untrusted_gb: d.untrusted_gb,
            person_gb: d.person_gb,
            volume_percent: d.volume_percent,
            max_cap_gb: d.max_cap_gb,
            audit_rate: d.audit_rate,
            audit_enabled: d.audit_enabled,
        }
    }
}

impl TryFrom<WorkRaw> for Work {
    type Error = String;

    fn try_from(raw: WorkRaw) -> Result<Self, Self::Error> {
        let work = Self {
            trusted_gb: raw.trusted_gb,
            protected_gb: raw.protected_gb,
            untrusted_gb: raw.untrusted_gb,
            person_gb: raw.person_gb,
            volume_percent: raw.volume_percent,
            max_cap_gb: raw.max_cap_gb,
            audit_rate: raw.audit_rate,
            audit_enabled: raw.audit_enabled,
        };
        work.validate()?;
        Ok(work)
    }
}

impl Default for Work {
    fn default() -> Self {
        Self {
            trusted_gb: DEFAULT_WORK_TRUSTED_GB,
            protected_gb: DEFAULT_WORK_PROTECTED_GB,
            untrusted_gb: DEFAULT_WORK_UNTRUSTED_GB,
            person_gb: DEFAULT_WORK_PERSON_GB,
            volume_percent: DEFAULT_WORK_VOLUME_PERCENT,
            max_cap_gb: DEFAULT_WORK_MAX_CAP_GB,
            audit_rate: DEFAULT_WORK_AUDIT_RATE.to_owned(),
            audit_enabled: true,
        }
    }
}

impl Work {
    /// The quotas, once any domain cap is non-zero (always `Some` under [`Work::default`]).
    /// Setting all domain quotas AND `volume_percent` to 0 disables quota eviction explicitly.
    pub fn quotas(&self) -> Option<kiln_ci::work::trust::Quotas> {
        let gb = |g: u64| if g == 0 { u64::MAX } else { g.saturating_mul(1 << 30) };
        let any = [self.trusted_gb, self.protected_gb, self.untrusted_gb, self.person_gb].iter().any(|g| *g > 0);
        if !any && self.volume_percent == 0 {
            return None;
        }
        if !any {
            let cap = self.max_cap_gb.max(1).saturating_mul(1 << 30);
            return Some(Self::split_budget(cap));
        }
        Some(kiln_ci::work::trust::Quotas {
            trusted: gb(self.trusted_gb),
            protected: gb(self.protected_gb),
            untrusted: gb(self.untrusted_gb),
            person: gb(self.person_gb),
        })
    }

    /// Quotas bounded by `volume_percent` of `volume_bytes` (default 25%, capped at `max_cap_gb`)
    /// intersected with any explicit per-domain `*_gb` limits.
    pub fn quotas_for_volume(&self, volume_bytes: u64) -> Option<kiln_ci::work::trust::Quotas> {
        let base = self.quotas()?;
        if self.volume_percent == 0 || volume_bytes == 0 {
            return Some(base);
        }
        let pct = u64::from(self.volume_percent.min(90));
        let cap_bytes = if self.max_cap_gb == 0 { u64::MAX } else { self.max_cap_gb.saturating_mul(1 << 30) };
        let vol_budget = ((u128::from(volume_bytes) * u128::from(pct)) / 100).min(u128::from(cap_bytes));
        let vol_budget = u64::try_from(vol_budget).unwrap_or(u64::MAX).max(1 << 20);
        let derived = Self::split_budget(vol_budget);
        Some(kiln_ci::work::trust::Quotas {
            trusted: base.trusted.min(derived.trusted),
            protected: base.protected.min(derived.protected),
            untrusted: base.untrusted.min(derived.untrusted),
            person: base.person.min(derived.person),
        })
    }

    fn split_budget(total: u64) -> kiln_ci::work::trust::Quotas {
        kiln_ci::work::trust::Quotas {
            trusted: (total / 2).max(1),
            protected: (total / 4).max(1),
            untrusted: (total / 8).max(1),
            person: (total / 8).max(1),
        }
    }

    /// Validates `[ci.work]` invariants (`volume_percent <= 90` and parseable `audit_rate`).
    pub fn validate(&self) -> Result<(), String> {
        if self.volume_percent > 90 {
            return Err(format!("[ci.work] volume_percent must be 0..=90, got {}", self.volume_percent));
        }
        let _ = self.audit_config()?;
        Ok(())
    }

    /// Parsed stochastic background audit configuration (`2%` default; AD-2).
    pub fn audit_config(&self) -> Result<kiln_ci::work::verify::AuditConfig, String> {
        if !self.audit_enabled {
            return Ok(kiln_ci::work::verify::AuditConfig::new(0));
        }
        kiln_ci::work::verify::AuditConfig::parse(&self.audit_rate)
    }
}

/// `[ci.cache]`: GitHub's cache service (docs/ci.md W08-R06).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Cache {
    /// Bytes of cache entries a repository keeps; past it, the least recently used go (GitHub's
    /// 10 GB).
    pub repo_quota_gb: u64,
    /// Entries unused this long are removed (GitHub's 7 days).
    pub max_idle_days: u64,
    /// The largest entry accepted.
    pub max_entry_gb: u64,
}

impl Default for Cache {
    fn default() -> Self {
        Cache { repo_quota_gb: 10, max_idle_days: 7, max_entry_gb: 10 }
    }
}

/// `[ci.artifacts]`: GitHub's artifact service (docs/ci.md W08-R08).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Artifacts {
    /// How long artifacts are kept when a step asks for no `retention-days`, and the most it may
    /// ask for.
    pub retention_days: u32,
    /// The largest artifact accepted.
    pub max_size_gb: u64,
}

impl Default for Artifacts {
    fn default() -> Self {
        Artifacts { retention_days: 90, max_size_gb: 10 }
    }
}

/// How kiln signs in to an S3-compatible store: an `aws` integration (kiln's own identity,
/// exchanged for the role's short-lived credentials, so no key is stored), or a key pair whose
/// secret is read from a file or an environment variable; with neither, the server's environment
/// (`AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`). The content-addressed
/// store's own bucket is `[blobs.s3]`'s (docs/blobs.md).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct S3Credentials {
    pub integration: Option<String>,
    pub access_key_id: Option<String>,
    pub secret_access_key_file: Option<std::path::PathBuf>,
    pub secret_access_key_env: Option<String>,
}

/// `[ci.oidc]`: kiln as an OpenID Connect issuer for jobs (docs/ci.md W10-R06 to W10-R10).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Oidc {
    /// The issuer URL; `<public_url>/oidc` when unset. Providers fetch its discovery document and
    /// keys from here (or from where `kiln oidc publish` put them).
    pub issuer: Option<String>,
    /// `aud` when a job asks for none; the issuer URL when unset.
    pub default_audience: Option<String>,
    /// Build `sub` from these claim keys (GitHub's `include_claim_keys`), e.g.
    /// `["repo", "context", "kiln_trust"]`; GitHub's default subject when empty.
    pub subject_claims: Vec<String>,
    /// Untrusted runs (fork pull requests) may get ID tokens too, with `kiln_trust: untrusted`.
    pub untrusted: bool,
    /// Keep the discovery document and keys written here, for a static host that serves the
    /// directory at `issuer` (W10-R12): providers that fetch from the internet read them there.
    pub publish_dir: Option<std::path::PathBuf>,
    /// Where the hourly upkeep and each rotation publish the two documents (W10-R12): a directory
    /// for a static host, `s3://<bucket>[/<prefix>]` or `gs://<bucket>[/<prefix>]`. `issuer` is
    /// then where that is served (`https://<bucket>.s3.<region>.amazonaws.com/<prefix>`, say).
    pub publish_to: Option<String>,
    /// For `s3://`: the store's endpoint, AWS S3's in `publish_region` by default (MinIO's, R2's).
    pub publish_endpoint: Option<String>,
    /// For `s3://`: the region requests are signed for (`us-east-1` by default).
    pub publish_region: Option<String>,
    /// How kiln signs in to publish: an integration (`aws` for
    /// `s3://`, `gcp` for `gs://`), a key pair, or the server's environment. An `aws` integration
    /// can't publish the first keys, since AWS checks kiln's token against them: start with a
    /// key pair. Google Cloud takes the keys pasted into its pool, so a `gcp` one can.
    pub publish_credentials: S3Credentials,
    /// Addresses of the issuer's own (W10-R12), each serving its two documents and nothing else,
    /// rate-limited, so they can face the internet without the rest of kiln: `["0.0.0.0:8444"]`.
    /// Over TLS with `listen_cert` and `listen_key` (a certificate for the issuer's public name),
    /// else the server's own when `server.https`, else plain HTTP (a TLS proxy or tunnel in front).
    pub listen: Vec<String>,
    pub listen_cert: Option<std::path::PathBuf>,
    pub listen_key: Option<std::path::PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// W24-R19: `[ci.scheduler.admission]` as the scheduler takes it, its values checked, and the
    /// I/O weights admission scales by held to the `Sandbox` seam's.
    #[test]
    fn w24_r19_admission_config() -> anyhow::Result<()> {
        let s: Scheduler = toml::from_str("[admission]\nio_full = 35\ndisk_free = \"50Gi\"\nheavy_after = 900\n")?;
        let a = s.admission.as_ref().map(Admission::admission).transpose().map_err(|e| anyhow::anyhow!(e))?;
        anyhow::ensure!(a == Some(kiln_ci::sched::load::Admission { io_full: 3_500, disk_free: 50 << 30, heavy_after: Some(900_000) }), "{a:?}");
        anyhow::ensure!(Scheduler::default().admission.is_none(), "off until set");
        let defaults: Scheduler = toml::from_str("[admission]\n")?;
        anyhow::ensure!(defaults.admission.map(|a| a.admission()) == Some(Ok(kiln_ci::sched::load::Admission { io_full: 5_000, disk_free: 20 << 30, heavy_after: None })), "the default is the knee of one queue, 50% in hundredths");
        for (bad, says) in [(Admission { io_full: 140.0, ..Admission::default() }, "io_full"), (Admission { disk_free: "lots".into(), ..Admission::default() }, "disk_free"), (Admission { heavy_after: Some(-1.0), ..Admission::default() }, "heavy_after")] {
            anyhow::ensure!(bad.admission().is_err_and(|e| e.contains(says)), "{bad:?}");
        }
        anyhow::ensure!(toml::from_str::<Scheduler>("[admission]\nio = 3\n").is_err(), "an unknown key is an error");
        use kiln_ci::sched::load as admit;
        use kiln_seams::sandbox;
        anyhow::ensure!((admit::WEIGHT_MIN, admit::WEIGHT_MAX, admit::WEIGHT_EVEN) == (sandbox::WEIGHT_MIN, sandbox::WEIGHT_MAX, sandbox::Limits::default().io_weight));
        Ok(())
    }

    /// Bugbash #2: unified Kiln CI defaults ON (`enabled`, `kiln_workflows`, `github_labels`,
    /// `github_workflows = on`), routes `ubuntu-latest`/`macos-latest`/`windows-latest` out of
    /// the box, and continues to accept deprecated fields under `deny_unknown_fields`.
    #[test]
    fn bugbash_02_unified_ci_is_on_by_default_and_accepts_deprecated_fields() -> anyhow::Result<()> {
        let cfg = crate::config::Config::default();
        assert!(cfg.ci.enabled, "ci.enabled must default true");
        assert!(cfg.ci.kiln_workflows, "ci.kiln_workflows must default true");
        assert!(cfg.ci.github_labels, "ci.github_labels must default true");
        assert_eq!(cfg.ci.github_workflows, kiln_ci::wf::GithubWorkflows::On);

        let empty: crate::config::Config = toml::from_str("")?;
        assert!(empty.ci.enabled && empty.ci.kiln_workflows && empty.ci.github_labels);
        assert_eq!(empty.ci.github_workflows, kiln_ci::wf::GithubWorkflows::On);

        let rules = crate::ci::routing::defaults(cfg.ci.github_labels);
        for label in ["ubuntu-latest", "macos-latest", "windows-latest"] {
            assert!(rules.iter().any(|r| r.matches.labels.iter().any(|l| l == label)), "missing default routing rule for {label}: {rules:?}");
        }

        // Legacy/deprecated fields remain accepted under #[serde(deny_unknown_fields)].
        let legacy: crate::config::Config = toml::from_str(
            "[ci]\nenabled = false\nkiln_workflows = false\ngithub_workflows = \"auto\"\n[gitops]\nauto_pipelines = false\n[kubernetes]\ncache_pvc = \"legacy\"\n",
        )?;
        assert!(!legacy.ci.enabled);
        assert!(!legacy.ci.kiln_workflows);
        assert_eq!(legacy.ci.github_workflows, kiln_ci::wf::GithubWorkflows::Auto);
        assert!(!legacy.gitops.auto_pipelines);
        assert_eq!(legacy.kubernetes.cache_pvc.as_deref(), Some("legacy"));
        Ok(())
    }

    /// AD-2: `[ci.work]` defaults to non-zero bounded quotas (25% volume cap with value-density
    /// eviction) and 2% stochastic audit sampling while keeping full TOML backward compatibility.
    #[test]
    fn ad2_work_config_defaults_nonzero_quotas_volume_cap_and_audit_rate() -> anyhow::Result<()> {
        let def = Work::default();
        let q = def.quotas().ok_or_else(|| anyhow::anyhow!("default work quotas must be non-zero"))?;
        assert!(q.trusted > 0 && q.protected > 0 && q.untrusted > 0 && q.person > 0);
        assert_eq!(def.volume_percent, 25);

        // 100 GiB volume -> 25% = 25 GiB total split (12.5 GiB trusted, 6.25 GiB protected, 3.125 GiB untrusted/person).
        let qv = def.quotas_for_volume(100 << 30).ok_or_else(|| anyhow::anyhow!("volume quotas"))?;
        assert_eq!(qv.trusted, (25u64 << 30) / 2);
        assert_eq!(qv.protected, (25u64 << 30) / 4);
        assert_eq!(qv.untrusted, (25u64 << 30) / 8);

        // 10 TiB volume -> bounded by `max_cap_gb` (256 GiB).
        let qbig = def.quotas_for_volume(10_000 << 30).ok_or_else(|| anyhow::anyhow!("capped quotas"))?;
        assert_eq!(qbig.trusted, 128 << 30);

        // Default 2% stochastic audit configuration.
        let audit = def.audit_config().map_err(|e| anyhow::anyhow!(e))?;
        assert_eq!(audit.effective_rate(None, None), kiln_ci::work::verify::DEFAULT_AUDIT_RATE);

        // Backward compatibility with existing `[ci.work]` snippets and explicit zero opt-out.
        let partial: Work = toml::from_str("trusted_gb = 200\nuntrusted_gb = 20\n")?;
        assert_eq!(partial.trusted_gb, 200);
        assert_eq!(partial.untrusted_gb, 20);
        assert_eq!(partial.volume_percent, 25);
        let disabled: Work = toml::from_str("trusted_gb = 0\nprotected_gb = 0\nuntrusted_gb = 0\nperson_gb = 0\nvolume_percent = 0\naudit_enabled = false\n")?;
        assert!(disabled.quotas().is_none());
        assert_eq!(disabled.audit_config().map_err(|e| anyhow::anyhow!(e))?.effective_rate(None, None), 0);

        // Invalid `volume_percent > 90` or typoed `audit_rate` rejected at config parse time (AD-2 P3).
        assert!(toml::from_str::<Work>("volume_percent = 95\n").is_err(), "volume_percent > 90 must fail");
        assert!(toml::from_str::<Work>("audit_rate = \"2pct\"\n").is_err(), "malformed audit_rate must fail");
        Ok(())
    }
}
