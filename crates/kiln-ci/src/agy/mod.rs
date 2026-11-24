//! Antigravity's CLI (`agy acp`) as t3code drives it, the pure part. kiln matches t3code f58085a1c2
//! almost exactly, as Google bans clients that behave unexpectedly; each item cites its ID in
//! docs/research/agy-t3code/README.md (`A3`, `W2`). The platform is an input, so every platform's
//! forms are checked on any host.

use sha2::{Digest, Sha256};

pub mod account;
pub mod helper;
pub mod http;
pub mod install;
pub mod launch;
pub mod quota;
pub mod session_files;
pub mod wire;

/// The platform agy runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    Macos,
    Windows,
}

impl Os {
    /// Node's `process.platform`, the spelling upstream sends (A53).
    pub fn node_platform(self) -> &'static str {
        match self {
            Os::Linux => "linux",
            Os::Macos => "darwin",
            Os::Windows => "win32",
        }
    }

    /// The separator between a path's parts.
    pub fn sep(self) -> char {
        if self == Os::Windows { '\\' } else { '/' }
    }

    /// The separator between a list's paths, as in `PATH` (W6).
    pub fn list_sep(self) -> char {
        if self == Os::Windows { ';' } else { ':' }
    }

    /// `base` with `parts` joined on, in this platform's form.
    pub fn join(self, base: &str, parts: &[&str]) -> String {
        let sep = self.sep();
        let mut out = base.to_owned();
        for part in parts {
            if !out.ends_with(sep) {
                out.push(sep);
            }
            out.push_str(part);
        }
        out
    }
}

/// The processor agy runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arch {
    X64,
    Arm64,
}

impl Arch {
    /// Node's `process.arch`, the spelling upstream sends (A53) and names release folders by (A15).
    pub fn node_arch(self) -> &'static str {
        match self {
            Arch::X64 => "x64",
            Arch::Arm64 => "arm64",
        }
    }
}

/// How an account signs in: agy's `authMethods` ids (A5, A7, A23).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    OauthPersonal,
    OauthBusiness,
    GeminiApiKey,
    AgentPlatform,
}

impl Method {
    pub const ALL: [Method; 4] = [Method::OauthPersonal, Method::OauthBusiness, Method::GeminiApiKey, Method::AgentPlatform];

    pub fn id(self) -> &'static str {
        match self {
            Method::OauthPersonal => "oauth-personal",
            Method::OauthBusiness => "oauth-business",
            Method::GeminiApiKey => "gemini-api-key",
            Method::AgentPlatform => "agent-platform",
        }
    }

    pub fn parse(id: &str) -> Option<Method> {
        Method::ALL.into_iter().find(|m| m.id() == id)
    }
}

/// The one account kiln keeps on a machine: t3code's default instance, whose id is its driver's
/// name (t3code packages/contracts/src/providerInstance.ts:107-108).
pub const ACCOUNT: &str = "antigravity";

/// An account's folders (A3, A6): its profile, which agy takes as `--gemini-dir` and `GEMINI_HOME`,
/// and the root its processes' temp folders go under, beside the profile so Windows paths stay
/// under 260 characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub dir: String,
    pub tmp_root: String,
}

impl Profile {
    /// `<state>/providers/antigravity/<sha256 of the account id, hex>` and
    /// `<state>/antigravity-tmp/<its first 12 hex digits>`: hashed, so ids differing only in case
    /// stay apart on case-insensitive file systems.
    pub fn of(os: Os, state: &str, account: &str) -> Profile {
        let key: String = Sha256::digest(account.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        let short = key.get(..12).unwrap_or(&key);
        Profile { dir: os.join(state, &["providers", "antigravity", &key]), tmp_root: os.join(state, &["antigravity-tmp", short]) }
    }

    /// agy's own folder in the profile: `--app-data-dir antigravity-acp`, which agy joins beneath
    /// the profile (A2).
    pub fn app_data(&self, os: Os) -> String {
        os.join(&self.dir, &["antigravity-acp"])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "ac0a3dfd6dddb20962cecff6ee5fe65e19d3923be20e52c5ab52ff877f7e4c32";

    #[test]
    fn agy_t3code_a3_an_accounts_profile_is_its_hashed_id_under_the_state_folder_on_every_platform() {
        let linux = Profile::of(Os::Linux, "/home/ada/.kiln", ACCOUNT);
        assert_eq!(linux.dir, format!("/home/ada/.kiln/providers/antigravity/{KEY}"));
        assert_eq!(linux.tmp_root, "/home/ada/.kiln/antigravity-tmp/ac0a3dfd6ddd");
        assert_eq!(linux.app_data(Os::Linux), format!("/home/ada/.kiln/providers/antigravity/{KEY}/antigravity-acp"));
        assert_eq!(Profile::of(Os::Macos, "/Users/ada/.kiln/", ACCOUNT).dir, format!("/Users/ada/.kiln/providers/antigravity/{KEY}"));
        let windows = Profile::of(Os::Windows, r"C:\Users\ada\.kiln", ACCOUNT);
        assert_eq!(windows.dir, format!(r"C:\Users\ada\.kiln\providers\antigravity\{KEY}"));
        assert_eq!(windows.tmp_root, r"C:\Users\ada\.kiln\antigravity-tmp\ac0a3dfd6ddd");
        assert_ne!(Profile::of(Os::Linux, "/s", "Antigravity").dir, Profile::of(Os::Linux, "/s", ACCOUNT).dir, "ids differing in case stay apart");
    }

    #[test]
    fn agy_t3code_methods_are_agys_own_ids() {
        assert_eq!(Method::ALL.map(Method::id), ["oauth-personal", "oauth-business", "gemini-api-key", "agent-platform"]);
        assert!(Method::ALL.into_iter().all(|m| Method::parse(m.id()) == Some(m)));
        assert_eq!(Method::parse("Oauth-Personal"), None);
    }

    #[test]
    fn agy_t3code_platforms_as_node_spells_them() {
        assert_eq!([Os::Linux, Os::Macos, Os::Windows].map(Os::node_platform), ["linux", "darwin", "win32"]);
        assert_eq!([Os::Linux, Os::Windows].map(Os::list_sep), [':', ';']);
    }
}
