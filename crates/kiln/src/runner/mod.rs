//! The runner side of CI (docs/ci.md §2.2): the GitHub-exact step runtime (W06), actions (W07),
//! executors and facts (W13), job terminals (W17). `exec.rs` keeps running v1 assignments until
//! the runtime here takes over `AssignV2`; each workstream adds its own submodule here.

pub mod artifacts;
pub mod attest;
pub mod auth;
pub mod builtins;
pub mod cache;
pub mod chaos;
pub mod cpus;
pub mod credential;
pub mod docker;
pub mod docker_sock;
pub mod pool;
pub mod egress;
#[cfg(target_os = "linux")]
pub mod firecracker;
pub mod freeze;
#[cfg(target_os = "linux")]
pub mod guest;
pub mod hashfiles;
pub mod custody;
pub mod identity;
#[cfg(target_os = "linux")]
pub mod jail;
pub mod kept;
pub mod observe;
pub mod lease;
pub mod probe;
pub mod reap_projects;
#[cfg(target_os = "linux")]
pub mod rootfs;
pub mod rustc;
pub mod runtime;
pub mod setup;
pub mod shards_ci;
pub mod signed;
pub mod toolchain;
pub mod warm;
pub mod work;
pub mod workspaces;
