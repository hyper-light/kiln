//! Identities kiln's CA issued, and their revocations, kept (docs/ci.md W27-R01; migration
//! `w27_identities`). Each certificate is recorded as it's issued, by kind and subject (a machine's
//! name, else its kiln:// URI) with its serial and the SHA-256 of its key. A revocation is a row
//! with the time it took effect, why and by whom: the TLS directory refuses revoked keys from
//! then on (loaded at start, so a restart keeps them, and a machine enrolling again under the same
//! name gets a new key the revocation doesn't touch), and [`revocations`] feeds the chain checker
//! (`kiln_ci::identity::chain`).

use std::sync::Arc;

use base64::Engine as _;
use kiln_ci::identity::chain::{Actor, Holder, Identity, Revocation};
use rusqlite::{OptionalExtension as _, params};

use crate::hub::Hub;
use crate::instances::PeerId;
use crate::proto::{IdentityAsk, IdentityGiven, ServerMsg};
use crate::store::Store;

/// How long a runner process's certificate lasts; it asks again on each connection.
pub const RUNNER_HOURS: i64 = 7 * 24;
/// How long an agent session's certificate lasts, for one epoch; asked again on each connection.
pub const AGENT_HOURS: i64 = 7 * 24;
/// How long the server's and CD's signing certificates last; renewed once less than 30 days are
/// left ([`own_identities`]).
pub const SERVER_DAYS: i64 = 90;

/// How often the running server looks at its and CD's identities again ([`own_identities_loop`]):
/// well inside the 30 days a certificate is renewed before it expires.
pub const OWN_EVERY: std::time::Duration = std::time::Duration::from_secs(6 * 3600);

/// The server's and CD's own signing identities (W27-R01): keys made here, in `<data>/pki`
/// (0600, never sent), apart from the server's TLS leaf; certified by kiln's CA and recorded.
/// Looked at as the server starts, every [`OWN_EVERY`] while it runs and after any revocation
/// (`POST /api/identities/revoke`): a certificate missing, expiring or not for its key is issued
/// anew; one revoked is replaced, key and all, as a revocation takes the certificate's key with it
/// (one revoked by its serial alone, as a superseded one is, is issued anew for the same key).
pub async fn own_identities(store: &Store, pki: &crate::pki::Pki) -> anyhow::Result<()> {
    let revoked = revocations(store).await?;
    for (kind, actor) in [("server", Actor::Server), ("cd", Actor::Cd)] {
        let identity = Identity::new(pki.organization(), actor);
        let uri = identity.uri().map_err(|e| anyhow::anyhow!("{e}"))?;
        let (key_path, cert_path) = signing_files(pki, kind);
        let held = std::fs::read_to_string(&cert_path).ok();
        let marks = held.as_deref().and_then(|c| crate::pki::fingerprints(c).ok());
        let key_revoked = marks.as_ref().is_some_and(|m| revoked.iter().any(|r| r.key.as_deref().is_some_and(|k| k.eq_ignore_ascii_case(&m.key))));
        let cert_revoked = marks.as_ref().is_some_and(|m| revoked.iter().any(|r| r.serial.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(&m.serial))));
        let key = match std::fs::read_to_string(&key_path) {
            Ok(k) if !key_revoked => k,
            _ => {
                let k = crate::pki::new_key_pem()?;
                crate::util::write_secret(&key_path, k.as_bytes(), 0o600)?;
                crate::custody::invalidate_signing_key_cache();
                k
            }
        };
        let current = held.filter(|c| !cert_revoked && !crate::pki::needs_renewal(c) && crate::pki::cert_matches_key(c, &key));
        if current.is_some() {
            continue;
        }
        let csr = crate::pki::make_csr_with_key("kiln-identity", &key)?;
        let pem = pki.issue_identity(&csr, &identity, &[], time::Duration::days(SERVER_DAYS))?;
        crate::util::write_secret(&cert_path, pem.as_bytes(), 0o644)?;
        crate::custody::invalidate_signing_key_cache();
        revoke(store, Target::Certificates(uri.clone()), "superseded by a newer certificate", "kiln", crate::util::now_unix()).await?;
        record(store, kind, &uri, &pem).await?;
        tracing::info!(identity = %identity, "issued an identity");
    }
    Ok(())
}

/// Where the server's or CD's (`kind`) signing key and certificate are.
fn signing_files(pki: &crate::pki::Pki, kind: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    (pki.dir().join(format!("{kind}-signing.key")), pki.dir().join(format!("{kind}-signing.pem")))
}

/// Signs `message` as the server itself, or CD (`kind`: `server` or `cd`), with its own key
/// ([`own_identities`]), read from its file each time it signs, so the hub keeps no copy: the
/// signature (ECDSA P-256 with SHA-256, ASN.1) and the certificate it verifies under (DER), as
/// `kiln_ci::identity::statement::bundle` takes them. It verifies to kiln's root as
/// `kiln://<org>/server` (CD's as `…/server/cd`) through `kiln_ci::identity::chain::verify_signed`.
pub fn sign_own(pki: &crate::pki::Pki, kind: &str, message: &[u8]) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    use rcgen::SigningKey as _;
    anyhow::ensure!(matches!(kind, "server" | "cd"), "kiln signs as its server or CD, not as {kind:?}");
    let (key_path, cert_path) = signing_files(pki, kind);
    let key = std::fs::read_to_string(&key_path).map_err(|e| anyhow::anyhow!("the {kind}'s signing key ({}): {e}", key_path.display()))?;
    let cert = std::fs::read_to_string(&cert_path).map_err(|e| anyhow::anyhow!("the {kind}'s signing certificate ({}): {e}", cert_path.display()))?;
    let signature = rcgen::KeyPair::from_pem(&key)?.sign(message)?;
    Ok((signature, crate::pki::der_of(&cert)?))
}

/// `commit` (a commit object as `git cat-file commit` gives it) signed by `sign` in git's x509 form
/// (W27-R03, `kiln_ci::identity::gitsig`): the object to write in its place. `sign` signs the bytes
/// it's given and says the certificate (DER) its signature verifies under, as [`sign_own`] does.
pub fn signed_commit(commit: &[u8], sign: impl FnOnce(&[u8]) -> anyhow::Result<(Vec<u8>, Vec<u8>)>) -> anyhow::Result<Vec<u8>> {
    use kiln_ci::identity::gitsig;
    let payload = gitsig::payload(commit);
    let (signature, cert) = sign(&gitsig::to_sign(&payload).map_err(|e| anyhow::anyhow!("{e}"))?)?;
    let armored = gitsig::armor(&payload, &signature, &[&cert]).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(gitsig::with_signature(commit, &armored))
}

/// `payload` of `payload_type`, signed as the server itself, or CD (`kind`), over its PAE
/// ([`sign_own`]): a statement's bundle ([`kiln_ci::identity::statement::bundle`]).
pub fn sign_as(pki: &crate::pki::Pki, kind: &str, payload_type: &str, payload: &[u8]) -> anyhow::Result<serde_json::Value> {
    use kiln_ci::identity::statement;
    let (signature, certificate) = sign_own(pki, kind, &statement::to_sign(payload_type, payload))?;
    Ok(statement::bundle(payload_type, payload, &signature, &certificate))
}

/// [`sign_as`] on the blocking pool, off the shards (goal 9, plan 01a1a87b2cec step 3): the key and its certificate
/// are read from their files each time ([`sign_own`]), then signed with, which a land's and a revision's VSA did on
/// the shard of the task that asked.
pub async fn sign_as_off(pki: &Arc<crate::pki::Pki>, kind: &str, payload_type: &str, payload: Vec<u8>) -> anyhow::Result<serde_json::Value> {
    let (pki, kind, payload_type) = (Arc::clone(pki), kind.to_owned(), payload_type.to_owned());
    crate::rt::blocking(move || sign_as(&pki, &kind, &payload_type, &payload)).await?
}

/// The server's delegation of attempt `attempt` of leg `job` to the identity `uri` it just
/// certified (`cert_pem`), signed as itself and kept as taken now (W27-R05, R06;
/// [`kiln_ci::attest::leg::delegation`]): about what kiln handed it (the commit its certificate
/// names, the assignment kiln sent it), until the certificate ends, with whether the leg signs
/// (`signs`, as its runner said). Its digest, for the leg's records to name in `under`.
async fn delegate_leg(hub: &Hub, job: &str, attempt: u32, uri: &str, cert_pem: &str, facts: &[(u64, String)], signs: bool) -> anyhow::Result<String> {
    use kiln_ci::identity::{chain::fulcio, statement};
    let commit = facts.iter().find(|(m, _)| *m == fulcio::SOURCE_REPOSITORY_DIGEST).map(|(_, c)| c.clone());
    let assignment = crate::ci::signed::handed_digest(&hub.store, job, attempt).await?;
    let server = Identity::new(hub.pki.organization(), Actor::Server).uri().map_err(|e| anyhow::anyhow!("{e}"))?;
    // Read, made and signed on the blocking pool: the server's key and certificate are files, read for each
    // signature, and the certificate's parse and the signature were CPU on the hub's loop, which waits for this
    // answer (goal 9, plan 01a1a87b2cec step 3).
    let (pki, uri, cert) = (Arc::clone(&hub.pki), uri.to_owned(), cert_pem.to_owned());
    let (bundle, digest) = crate::rt::blocking(move || -> anyhow::Result<(String, String)> {
        let until = crate::pki::cert_info(&cert)?.not_after;
        let payload = statement::payload(&kiln_ci::attest::leg::delegation(&server, &uri, commit.as_deref(), assignment.as_deref(), until))?;
        let bundle = sign_as(&pki, "server", statement::PAYLOAD_DELEGATION, &payload)?.to_string();
        Ok((bundle, statement::digest(statement::PAYLOAD_DELEGATION, &payload)))
    })
    .await??;
    let (j, d, at) = (job.to_owned(), digest.clone(), crate::util::now_unix());
    hub.store
        .call(move |c| {
            let tx = crate::store::tx(c)?;
            tx.execute("INSERT OR REPLACE INTO ci_leg_delegations (digest, job_id, bundle, taken_at, signs) VALUES (?1, ?2, ?3, ?4, ?5)", params![d, j, bundle, at, signs])?;
            crate::trail::take(&tx, &bundle, at)?;
            tx.commit()?;
            Ok(())
        })
        .await?;
    Ok(digest)
}

/// The delegations kiln's server gave leg `job` (each attempt's), by digest: each bundle and when
/// kiln took it, as [`kiln_ci::identity::statement::verify_under`] asks of kiln's records.
pub(crate) async fn delegations_of(store: &Store, job: &str) -> anyhow::Result<std::collections::HashMap<String, (serde_json::Value, i64)>> {
    let id = job.to_owned();
    let rows: Vec<(String, String, i64)> = store
        .call(move |c| {
            let mut st = c.prepare("SELECT digest, bundle, taken_at FROM ci_leg_delegations WHERE job_id = ?1")?;
            let rows = st.query_map([&id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await?;
    Ok(rows.into_iter().filter_map(|(d, b, at)| Some((d, (serde_json::from_str(&b).ok()?, at)))).collect())
}

/// Keeps the server's and CD's identities current while the server runs (W27-R01):
/// [`own_identities`] every [`OWN_EVERY`], so neither expires between restarts.
#[allow(clippy::disallowed_methods)] // (e) its own identities looked at every OWN_EVERY; their expiries are deadlines
pub async fn own_identities_loop(hub: std::sync::Arc<Hub>) -> anyhow::Result<()> {
    while hub.shutdown.sleep(OWN_EVERY).await {
        if let Err(e) = own_identities(&hub.store, &hub.pki).await {
            tracing::warn!(error = %format!("{e:#}"), "the server's and CD's identities weren't renewed");
        }
    }
    Ok(())
}

/// How long a CI leg's certificate lasts: as long as its attempt may run (its timeout), and an
/// hour more, as the leg's tokens do (W10-R03), never past a week (a runner process's own
/// certificate's lifetime, whatever timeout a workflow declares). Not revoked when the leg ends:
/// its key is dropped then.
pub fn leg_lifetime(timeout_minutes: u32) -> time::Duration {
    time::Duration::minutes((i64::from(timeout_minutes) + 60).min(RUNNER_HOURS * 60))
}

/// How long a person's certificate lasts after they sign in: hours, never past a day. Their CLI
/// asks again once half of it has gone, while they stay signed in ([`renewal_due`]).
pub const PERSON_HOURS: i64 = 12;

/// A person's certificate, as kiln issued it (W27-R02).
#[derive(Clone, Debug)]
pub struct Issued {
    pub uri: String,
    /// Who it names: `sam of hyper-light`.
    pub identity: String,
    pub cert_pem: String,
    pub not_before: i64,
    pub not_after: i64,
}

/// Why kiln didn't certify a person's key (W27-R02).
#[derive(Debug, thiserror::Error)]
pub enum PersonRefused {
    #[error("a person's certificate is for a person signed in (a passkey, a password, a sign-in link or a personal access token), never an agent, a job or a peer")]
    NotAPerson,
    #[error("this person was disabled: kiln certifies them no more")]
    Disabled,
    #[error("{0}")]
    Unnamed(String),
    #[error("this key was {0}: make a new one")]
    KeyRevoked(String),
    #[error("this key is already certified as {0}, and a key certifies one identity: make a new one")]
    KeyTaken(String),
    #[error("not a certificate request: {0}")]
    BadCsr(String),
    #[error("not an SSH public key kiln reads: {0}")]
    BadKey(String),
    #[error("this SSH key signs for {0} already, and a key signs for one person")]
    KeyBound(String),
    #[error(transparent)]
    Failed(#[from] anyhow::Error),
}

impl PersonRefused {
    /// The API's `code` for it: the CLI makes a new key for `key_revoked` and `key_taken`, and
    /// takes `not_a_person` and `disabled` (and a 401) as its person no longer signed in.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotAPerson => "not_a_person",
            Self::Disabled => "disabled",
            Self::Unnamed(_) => "unnamed",
            Self::KeyRevoked(_) => "key_revoked",
            Self::KeyTaken(_) => "key_taken",
            Self::BadCsr(_) => "bad_csr",
            Self::BadKey(_) => "bad_key",
            Self::KeyBound(_) => "key_bound",
            Self::Failed(_) => "failed",
        }
    }

    pub fn status(&self) -> http::StatusCode {
        use http::StatusCode;
        match self {
            Self::NotAPerson | Self::Disabled | Self::Unnamed(_) => StatusCode::FORBIDDEN,
            Self::KeyRevoked(_) | Self::KeyTaken(_) | Self::KeyBound(_) => StatusCode::CONFLICT,
            Self::BadCsr(_) | Self::BadKey(_) => StatusCode::BAD_REQUEST,
            Self::Failed(_) => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

/// The name a person's identity gives them (W27-R01, R02): the owner's is `admin`; a user's is
/// their name exactly, which kiln gives no one else (names are never reused, nor told apart by
/// case). A name that can't be an identity's part as it is (`sam@acme`, `.`), or that reads as
/// the owner's (`Admin`), gets none: changed to fit, it could name someone else.
pub fn person_name(user: Option<&str>) -> Result<String, String> {
    let Some(name) = user else { return Ok("admin".to_owned()) };
    if name.eq_ignore_ascii_case("admin") || name.eq_ignore_ascii_case("owner") {
        return Err(format!("`{name}` reads as the owner's name, and kiln certifies only the owner as admin"));
    }
    match Identity::new("kiln", Actor::Person { name: name.to_owned() }).uri() {
        Ok(_) => Ok(name.to_owned()),
        Err(kiln_ci::identity::chain::Refusal::BadIdentity { why, .. }) => Err(format!("kiln can't name `{name}` in an identity as it is ({why}), and changed to fit it could name someone else")),
        Err(e) => Err(format!("kiln can't name `{name}` in an identity: {e}")),
    }
}

/// The name of the person `caller` is (W27-R02): a person signed in (the owner, a user, a user's
/// personal access token), never an agent, a job or a peer, and still enabled.
async fn person_signed_in(store: &Store, caller: &crate::authz::Caller) -> Result<String, PersonRefused> {
    use crate::authz::gate::Kind;
    if caller.agent.is_some() || !matches!(caller.kind, Kind::Owner | Kind::User | Kind::Pat) {
        return Err(PersonRefused::NotAPerson);
    }
    let name = match caller.user.clone() {
        None => None,
        Some(uid) => Some(store.call(move |c| Ok(c.query_row("SELECT name FROM users WHERE id = ?1 AND disabled_at IS NULL", [uid], |r| r.get::<_, String>(0)).optional()?)).await?.ok_or(PersonRefused::Disabled)?),
    };
    person_name(name.as_deref()).map_err(PersonRefused::Unnamed)
}

/// The identity of the person `caller` is, as `kiln login` certifies it (`kiln://<org>/person/<name>`):
/// never an agent's, a job's or a peer's (docs/ci.md W27-R08: whom work handed to a person goes to).
pub async fn person_identity(store: &Store, org: &str, caller: &crate::authz::Caller) -> Result<String, PersonRefused> {
    let name = person_signed_in(store, caller).await?;
    Identity::new(org, Actor::Person { name }).uri().map_err(|e| PersonRefused::Unnamed(e.to_string()))
}

/// Whether `signer`, a certificate's identity, is `caller` (W27-R04): the person signed in, or the
/// agent session they are, for the person kiln says it acts for, at whatever epoch and on whatever
/// runner holds its key.
pub async fn is_caller(hub: &Hub, caller: &crate::authz::Caller, signer: &Identity) -> bool {
    if signer.org != hub.pki.organization() {
        return false;
    }
    match (&signer.actor, caller.agent.as_deref()) {
        (Actor::Person { name }, None) => person_signed_in(&hub.store, caller).await.is_ok_and(|p| p == *name),
        (Actor::Agent { person, agent, .. }, Some(session)) if agent == session => match crate::mcp::whose(hub, session).await {
            Some(p) if p == "owner" => person == "admin",
            Some(p) => *person == person_of(&p),
            None => false,
        },
        _ => false,
    }
}

/// The identity of the person `caller` is, as their verdicts and comments are signed (W27-R04).
pub async fn person_uri(hub: &Hub, caller: &crate::authz::Caller) -> Result<String, PersonRefused> {
    let name = person_signed_in(&hub.store, caller).await?;
    Identity::new(hub.pki.organization(), Actor::Person { name }).uri().map_err(|e| PersonRefused::Unnamed(e.to_string()))
}

/// An SSH key a person signs commits with, bound to their identity (W27-R03).
#[derive(Debug, Clone, serde::Serialize)]
pub struct SshSigner {
    pub fingerprint: String,
    pub kind: String,
    pub comment: String,
    pub added_at: i64,
}

/// Binds SSH public key `line` (as its `.pub` file has it) to the identity of the person `caller`
/// is (W27-R03), so the commits it signs verify as them: a person signed in, never an agent, a job
/// or a peer; a key is bound to one person.
pub async fn add_ssh_signer(store: &Store, caller: &crate::authz::Caller, line: &str) -> Result<SshSigner, PersonRefused> {
    let person = person_signed_in(store, caller).await?;
    let key = kiln_ci::identity::sshsig::PublicKey::parse(line).map_err(PersonRefused::BadKey)?;
    let signer = SshSigner { fingerprint: key.fingerprint(), kind: key.kind.clone(), comment: key.comment.clone(), added_at: crate::util::now_unix() };
    let (b64, row) = (base64::engine::general_purpose::STANDARD.encode(&key.blob), signer.clone());
    let bound = store
        .call(move |c| {
            let other: Option<String> = c.query_row("SELECT person FROM ssh_signers WHERE key = ?1 AND removed_at IS NULL AND person <> ?2", params![b64, person], |r| r.get(0)).optional()?;
            if other.is_some() {
                return Ok(other);
            }
            c.execute(
                "INSERT INTO ssh_signers (key, person, kind, fingerprint, comment, added_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(key) DO UPDATE SET person = excluded.person, comment = excluded.comment, added_at = excluded.added_at, removed_at = NULL",
                params![b64, person, row.kind, row.fingerprint, row.comment, row.added_at],
            )?;
            Ok(None)
        })
        .await?;
    match bound {
        Some(other) => Err(PersonRefused::KeyBound(other)),
        None => Ok(signer),
    }
}

/// The SSH keys bound to the person `caller` is (W27-R03).
pub async fn ssh_signers(store: &Store, caller: &crate::authz::Caller) -> Result<Vec<SshSigner>, PersonRefused> {
    let person = person_signed_in(store, caller).await?;
    Ok(store
        .call(move |c| {
            let mut q = c.prepare("SELECT fingerprint, kind, comment, added_at FROM ssh_signers WHERE person = ?1 AND removed_at IS NULL ORDER BY added_at, fingerprint")?;
            let rows = q.query_map([person], |r| Ok(SshSigner { fingerprint: r.get(0)?, kind: r.get(1)?, comment: r.get(2)?, added_at: r.get(3)? }))?.collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await?)
}

/// Unbinds the SSH key with `fingerprint` from the person `caller` is (W27-R03): it signs for no
/// one from now. Whether one was bound.
pub async fn remove_ssh_signer(store: &Store, caller: &crate::authz::Caller, fingerprint: &str) -> Result<bool, PersonRefused> {
    let person = person_signed_in(store, caller).await?;
    let fingerprint = fingerprint.to_owned();
    Ok(store.call(move |c| Ok(c.execute("UPDATE ssh_signers SET removed_at = ?3 WHERE person = ?1 AND fingerprint = ?2 AND removed_at IS NULL", params![person, fingerprint, crate::util::now_unix()])? > 0)).await?)
}

/// Every SSH key bound to a person still enabled, as a push's commits are checked against them
/// (W27-R03): each person's name and their key's blob.
pub async fn bound_ssh_keys(store: &Store) -> anyhow::Result<Vec<(String, Vec<u8>)>> {
    let rows: Vec<(String, String)> = store
        .call(|c| {
            let mut q = c.prepare(
                "SELECT s.person, s.key FROM ssh_signers s WHERE s.removed_at IS NULL
                   AND (s.person = 'admin' OR EXISTS (SELECT 1 FROM users u WHERE u.name = s.person AND u.disabled_at IS NULL))
                 ORDER BY s.person, s.added_at",
            )?;
            let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await?;
    Ok(rows.into_iter().filter_map(|(person, b64)| base64::engine::general_purpose::STANDARD.decode(b64).ok().map(|blob| (person, blob))).collect())
}

/// A person's identity for a key made on their own device (W27-R02): issued to a person signed
/// in (the owner, a user, a user's personal access token), never to an agent, a job or a peer.
pub async fn issue_person(hub: &Hub, caller: &crate::authz::Caller, csr: &str) -> Result<Issued, PersonRefused> {
    use crate::authz::gate::Kind;
    if caller.agent.is_some() || !matches!(caller.kind, Kind::Owner | Kind::User | Kind::Pat) {
        return Err(PersonRefused::NotAPerson);
    }
    // A user's session or token names them; the owner's (and the owner's tokens) name no user.
    certify_person(&hub.store, &hub.pki, caller.user.as_deref(), csr).await
}

/// A person's certificate for the key of `csr`, made on their device and never sent: for user
/// `user` (their id; `None`: the owner), for [`PERSON_HOURS`], recorded. It's recorded in the
/// transaction that checks they're still enabled, so none is issued once they're disabled; a key
/// that was revoked, or certifies another identity, isn't certified again.
pub async fn certify_person(store: &Store, pki: &crate::pki::Pki, user: Option<&str>, csr: &str) -> Result<Issued, PersonRefused> {
    let name = match user {
        None => None,
        Some(uid) => {
            let uid = uid.to_owned();
            let live: Option<String> = store.call(move |c| Ok(c.query_row("SELECT name FROM users WHERE id = ?1 AND disabled_at IS NULL", [uid], |r| r.get(0)).optional()?)).await?;
            Some(live.ok_or(PersonRefused::Disabled)?)
        }
    };
    let identity = Identity::new(pki.organization(), Actor::Person { name: person_name(name.as_deref()).map_err(PersonRefused::Unnamed)? });
    let uri = identity.uri().map_err(|e| PersonRefused::Unnamed(e.to_string()))?;
    let pem = pki.issue_identity(csr, &identity, &[], time::Duration::hours(PERSON_HOURS)).map_err(|e| PersonRefused::BadCsr(format!("{e:#}")))?;
    let f = crate::pki::fingerprints(&pem)?;
    let (uid, subject, cert, fp) = (user.map(str::to_owned), uri.clone(), pem.clone(), f.clone());
    let refused = store
        .call(move |c| {
            // A savepoint: the store may already run this inside its own transaction (the cluster group).
            let tx = c.savepoint()?;
            if let Some(uid) = &uid
                && !tx.query_row("SELECT EXISTS(SELECT 1 FROM users WHERE id = ?1 AND disabled_at IS NULL)", [uid], |r| r.get::<_, bool>(0))?
            {
                return Ok(Some(PersonRefused::Disabled));
            }
            let revoked: Option<(i64, String, String)> =
                tx.query_row("SELECT at, reason, by FROM revocations WHERE key_sha256 = ?1 ORDER BY at, id LIMIT 1", [&fp.key], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
            if let Some((at, reason, by)) = revoked {
                return Ok(Some(PersonRefused::KeyRevoked(refusal(at, &reason, &by))));
            }
            let other: Option<String> = tx.query_row("SELECT subject FROM identities WHERE key_sha256 = ?1 AND subject <> ?2 LIMIT 1", params![fp.key, subject], |r| r.get(0)).optional()?;
            if let Some(other) = other {
                return Ok(Some(PersonRefused::KeyTaken(Identity::parse(&other).map_or(other, |i| i.to_string()))));
            }
            tx.execute(
                "INSERT INTO identities (serial, kind, subject, key_sha256, not_before, not_after, issued_at, cert_pem) VALUES (?1, 'person', ?2, ?3, ?4, ?5, ?6, ?7)",
                params![fp.serial, subject, fp.key, fp.not_before, fp.not_after, crate::util::now_unix(), cert],
            )?;
            tx.commit()?;
            Ok(None)
        })
        .await?;
    match refused {
        Some(r) => Err(r),
        None => Ok(Issued { identity: identity.to_string(), uri, cert_pem: pem, not_before: f.not_before, not_after: f.not_after }),
    }
}

/// Person `name` was disabled at `at`, the moment kiln recorded it: their certificates are
/// refused from then (W27-R01), whatever device holds their keys. A name kiln never certified
/// ([`person_name`]) has none.
pub async fn person_disabled(store: &Store, pki: &crate::pki::Pki, name: &str, by: &str, at: i64) -> anyhow::Result<()> {
    let Ok(name) = person_name(Some(name)) else { return Ok(()) };
    let uri = Identity::new(pki.organization(), Actor::Person { name }).uri().map_err(|e| anyhow::anyhow!("{e}"))?;
    revoke(store, Target::Subject(uri), "person disabled", by, at).await?;
    Ok(())
}

// ------------------------------------------------------------------ a person's device (the CLI)

/// Where a person's device keeps their identity (W27-R02): `<config>/kiln` (`~/.config/kiln`).
/// `identity.key` is its key (0600, made here, never sent); `identity.pem` the certificate kiln
/// issued for it; `identity.json` (0600) the server that was and the sign-in it was asked with, so
/// the certificate is renewed while that sign-in lasts.
pub fn device_dir() -> std::path::PathBuf {
    crate::os::config_home().join("kiln")
}

/// How `kiln login` signed in to have this device's key certified, kept to renew it.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SignIn {
    /// A personal access token (or the owner's admin token), given to `kiln login`.
    Token(String),
    /// A session, from a sign-in link or a password: it lasts until it expires, they sign out or
    /// they're disabled.
    Session(String),
    /// The admin token this machine has (the server's token file, the cluster's credentials),
    /// found again each time.
    Found,
}

/// `identity.json`.
#[derive(serde::Serialize, serde::Deserialize)]
struct Kept {
    url: String,
    sign_in: SignIn,
}

/// What a request for this device's certificate is signed in with.
enum Cred<'a> {
    Bearer(&'a str),
    Cookie(&'a str),
}

/// `POST <path>` with `body` to the server `kiln login` signed this device in to, as the person it
/// signed in as (docs/ci.md W27-R08: what a person signs on this device is theirs, so it's asked
/// as them): its answer, or why not. A sign-in that's the machine's admin token is found again.
pub async fn post_as_person(cfg: &crate::config::Config, path: &str, body: &serde_json::Value) -> anyhow::Result<serde_json::Value> {
    use anyhow::Context as _;
    let dir = device_dir();
    let kept: Kept = serde_json::from_str(&std::fs::read_to_string(dir.join("identity.json")).context("this device isn't signed in: `kiln login` first")?)?;
    let found;
    let cred = match &kept.sign_in {
        SignIn::Token(t) => Cred::Bearer(t),
        SignIn::Session(s) => Cred::Cookie(s),
        SignIn::Found => {
            found = crate::access::resolve(cfg, Some(&kept.url), None).await?.token;
            Cred::Bearer(&found)
        }
    };
    let client = crate::http::client::Client::public()?;
    let req = client.post(&format!("{}{path}", kept.url.trim_end_matches('/'))).json(body);
    let req = match cred {
        Cred::Bearer(t) => req.bearer(t),
        Cred::Cookie(s) => req.header("Cookie", &format!("kiln_session={s}")),
    };
    let resp = req.send().await?;
    let status = resp.status();
    let v: serde_json::Value = resp.json(1 << 20).await.unwrap_or_default();
    anyhow::ensure!((200..300).contains(&status), "{}", v.get("error").and_then(serde_json::Value::as_str).map_or_else(|| format!("HTTP {status}"), str::to_owned));
    Ok(v)
}

/// `s` signed on this device as `payload_type`, with the key `kiln login` made it: its Sigstore
/// bundle (docs/ci.md W27-R08: a person's receipt, signed on their own device).
pub fn device_signed(payload_type: &str, s: &kiln_ci::identity::statement::Statement) -> anyhow::Result<serde_json::Value> {
    use anyhow::Context as _;
    use kiln_ci::identity::statement;
    use rcgen::SigningKey as _;
    let dir = device_dir();
    let key = std::fs::read_to_string(dir.join("identity.key")).with_context(|| format!("this device has no key to sign with ({}): `kiln login` makes one", dir.display()))?;
    let cert = std::fs::read_to_string(dir.join("identity.pem")).with_context(|| format!("this device's key has no certificate ({}): `kiln login` again", dir.display()))?;
    let payload = statement::payload(s)?;
    let signature = rcgen::KeyPair::from_pem(&key).context("this device's key")?.sign(&statement::to_sign(payload_type, &payload))?;
    Ok(statement::bundle(payload_type, &payload, &signature, &crate::pki::der_of(&cert)?))
}

/// This device's certificate, as kiln issued it.
pub struct Certified {
    pub identity: String,
    pub not_after: i64,
    pub path: std::path::PathBuf,
}

impl std::fmt::Display for Certified {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} until {} ({}; its key stays on this device, renewed while you stay signed in)", self.identity, crate::ci::cli::when(Some(self.not_after)), self.path.display())
    }
}

/// kiln's answer when it didn't certify this device's key: its status, `code` and why.
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub struct Refused {
    pub status: u16,
    pub code: String,
    pub error: String,
}

impl Refused {
    /// Whether the sign-in no longer holds: signed out, disabled, a token revoked or expired.
    fn signed_out(&self) -> bool {
        self.status == 401 || matches!(self.code.as_str(), "not_a_person" | "disabled")
    }
}

/// Whether a token is a person's own (a personal access token) or an agent's, not the owner's
/// admin token: `kiln login` with one certifies this device instead of printing the owner's links.
pub fn personal_token(token: &str) -> bool {
    token.starts_with(crate::authz::gate::PAT_PREFIX) || token.starts_with(crate::authz::gate::AGENT_PREFIX)
}

/// Whether this device's certificate should be asked for again at `now`: it's missing, isn't for
/// its key, or half of its life has gone.
pub fn renewal_due(cert_pem: Option<&str>, key_pem: Option<&str>, now: i64) -> bool {
    let (Some(cert), Some(key)) = (cert_pem, key_pem) else { return true };
    if !crate::pki::cert_matches_key(cert, key) {
        return true;
    }
    crate::pki::fingerprints(cert).map_or(true, |f| now >= f.not_before + (f.not_after - f.not_before) / 2)
}

/// `scheme://host[:port]` of a URL, lowercase, without a default port or credentials: the server
/// it names, as git's credential helper is asked about one.
fn origin(url: &str) -> String {
    let (scheme, rest) = url.trim().split_once("://").unwrap_or(("http", url.trim()));
    let scheme = scheme.to_ascii_lowercase();
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h).to_ascii_lowercase();
    let default = if scheme == "https" { ":443" } else { ":80" };
    format!("{scheme}://{}", host.strip_suffix(default).unwrap_or(&host))
}

/// This device's key (`identity.key`): made here when there's none, it's unreadable, or `fresh`.
/// One already here is kept to its owner (0600).
fn device_key(dir: &std::path::Path, fresh: bool) -> anyhow::Result<String> {
    let path = dir.join("identity.key");
    if !fresh
        && let Ok(key) = std::fs::read_to_string(&path)
        && rcgen::KeyPair::from_pem(&key).is_ok()
    {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            if std::fs::metadata(&path)?.permissions().mode() & 0o077 != 0 {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            }
        }
        return Ok(key);
    }
    let key = crate::pki::new_key_pem()?;
    crate::util::write_secret(&path, key.as_bytes(), 0o600)?;
    Ok(key)
}

/// `POST <base>/api/me/identity` with a CSR for `key`: kiln's answer, or why it refused.
async fn ask(client: &crate::http::client::Client, base: &str, cred: &Cred<'_>, key: &str) -> anyhow::Result<Result<serde_json::Value, Refused>> {
    use serde_json::Value;
    let csr = crate::pki::make_csr_with_key("kiln-identity", key)?;
    let req = client.post(&format!("{}/api/me/identity", base.trim_end_matches('/'))).json(&serde_json::json!({ "csr": csr }));
    let req = match cred {
        Cred::Bearer(t) => req.bearer(t),
        Cred::Cookie(s) => req.header("Cookie", &format!("kiln_session={s}")),
    };
    let resp = req.send().await?;
    let status = resp.status();
    let v: Value = resp.json(1 << 20).await.unwrap_or_default();
    if (200..300).contains(&status) {
        return Ok(Ok(v));
    }
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
    let error = if s("error").is_empty() { format!("HTTP {status}") } else { s("error") };
    Ok(Err(Refused { status, code: s("code"), error }))
}

/// This device's key certified at `base` as whoever `cred` signs in as (W27-R02): the key is made
/// here (a new one when kiln says this one was revoked or certifies someone else) and only a CSR
/// goes. Keeps the certificate (`identity.pem`) and `keep`, to renew it.
async fn certify_device(base: &str, cred: &Cred<'_>, keep: &SignIn) -> anyhow::Result<Certified> {
    let dir = device_dir();
    let client = crate::http::client::Client::public()?;
    let mut key = device_key(&dir, false)?;
    let mut answer = ask(&client, base, cred, &key).await?;
    if let Err(r) = &answer
        && matches!(r.code.as_str(), "key_revoked" | "key_taken")
    {
        key = device_key(&dir, true)?;
        answer = ask(&client, base, cred, &key).await?;
    }
    let v = answer?;
    let field = |k: &str| v.get(k).and_then(serde_json::Value::as_str).unwrap_or_default().to_owned();
    let pem = field("cert_pem");
    anyhow::ensure!(crate::pki::cert_matches_key(&pem, &key), "the server sent no certificate for this device's key");
    let path = dir.join("identity.pem");
    crate::util::write_secret(&path, pem.as_bytes(), 0o644)?;
    let kept = serde_json::to_vec(&Kept { url: base.trim_end_matches('/').to_owned(), sign_in: keep.clone() })?;
    crate::util::write_secret(&dir.join("identity.json"), &kept, 0o600)?;
    Ok(Certified { identity: field("identity"), not_after: v.get("not_after").and_then(serde_json::Value::as_i64).unwrap_or_default(), path })
}

/// `kiln login --certificate`, or `kiln login` with a personal access token: this device's key
/// certified as whoever `t`'s token signs in as. A token `given` (`--token`, `KILN_ADMIN_TOKEN`)
/// is kept to renew the certificate; one this machine has is found again each time.
pub async fn login_certificate(t: &crate::access::Target, given: bool) -> anyhow::Result<Certified> {
    let keep = if given { SignIn::Token(t.token.clone()) } else { SignIn::Found };
    certify_device(&t.url, &Cred::Bearer(&t.token), &keep).await
}

/// `kiln login --link <link>` or `--name <name>`: a person signs in on their own device with a
/// sign-in link or their password (W27-R02), and this device's key is certified as them; the
/// session is kept to renew the certificate while it lasts. `url`: the server (a link names its
/// own).
pub async fn login_person(url: Option<&str>, link: Option<&str>, name: Option<&str>, password_stdin: bool) -> anyhow::Result<Certified> {
    let client = crate::http::client::Client::public()?;
    let (base, resp) = match (link, name) {
        (Some(link), _) => {
            let base = url.map_or_else(|| origin(link), |u| u.trim_end_matches('/').to_owned());
            let path = link.trim().split_once("://").and_then(|(_, rest)| rest.find('/').and_then(|at| rest.get(at..))).unwrap_or_default();
            anyhow::ensure!(path.starts_with("/api/auth/otp?"), "that isn't a kiln sign-in link (…/api/auth/otp?code=…)");
            (base.clone(), client.get(&format!("{base}{path}")).send().await?)
        }
        (None, Some(name)) => {
            let base = url.map(|u| u.trim_end_matches('/').to_owned()).ok_or_else(|| anyhow::anyhow!("say which server (--url, or KILN_URL)"))?;
            let password = if password_stdin {
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                line.trim_end_matches(['\r', '\n']).to_owned()
            } else {
                rpassword::prompt_password(format!("{name}'s password for {base}: "))?
            };
            (base.clone(), client.post(&format!("{base}/api/auth/password")).json(&serde_json::json!({ "name": name, "password": password })).send().await?)
        }
        (None, None) => anyhow::bail!("sign in with a sign-in link (--link) or your name and password (--name)"),
    };
    let session = resp
        .headers()
        .into_iter()
        .filter(|(k, _)| k == "set-cookie")
        .find_map(|(_, v)| v.split(';').next().and_then(|c| c.trim().strip_prefix("kiln_session=")).filter(|s| !s.is_empty()).map(str::to_owned));
    let Some(session) = session else {
        let v: serde_json::Value = resp.json(64 << 10).await.unwrap_or_default();
        let why = v.get("error").and_then(serde_json::Value::as_str).map(str::to_owned);
        anyhow::bail!("not signed in: {}", why.unwrap_or_else(|| "the sign-in link was used already, expired, or is another server's".to_owned()));
    };
    certify_device(&base, &Cred::Cookie(&session), &SignIn::Session(session.clone())).await
}

/// The credential helper's part (W27-R02): when this device's certificate is from the server git
/// asks about (`url`) and half its life has gone, it's asked for again with the sign-in `kiln
/// login` kept, so it's renewed while that sign-in lasts. A device `kiln login` didn't certify is
/// left alone. A sign-in that no longer holds (signed out, disabled, its token revoked) is
/// forgotten, and the certificate lapses. What to tell the person, if anything.
pub async fn renew_device(cfg: &crate::config::Config, url: &str) -> Option<String> {
    let dir = device_dir();
    let kept: Kept = serde_json::from_str(&std::fs::read_to_string(dir.join("identity.json")).ok()?).ok()?;
    if origin(&kept.url) != origin(url) {
        return None;
    }
    let (cert, key) = (std::fs::read_to_string(dir.join("identity.pem")).ok(), std::fs::read_to_string(dir.join("identity.key")).ok());
    if !renewal_due(cert.as_deref(), key.as_deref(), crate::util::now_unix()) {
        return None;
    }
    let found;
    let cred = match &kept.sign_in {
        SignIn::Token(t) => Cred::Bearer(t),
        SignIn::Session(s) => Cred::Cookie(s),
        SignIn::Found => {
            found = crate::access::resolve(cfg, Some(&kept.url), None).await.ok()?.token;
            Cred::Bearer(&found)
        }
    };
    let e = certify_device(&kept.url, &cred, &kept.sign_in).await.err()?;
    match e.downcast_ref::<Refused>() {
        Some(r) if r.signed_out() => {
            let _ = std::fs::remove_file(dir.join("identity.json"));
            Some(format!("kiln: no longer signed in to {} ({r}): this device's certificate isn't renewed; `kiln login` signs in again", kept.url))
        }
        Some(r) => Some(format!("kiln: this device's certificate wasn't renewed: {r}")),
        // The server out of reach: the next time.
        None => None,
    }
}

/// What a revocation names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// One certificate, by its serial (hex).
    Serial(String),
    /// Every certificate for a key, by its SPKI's SHA-256 (hex): a key lost.
    Key(String),
    /// Every certificate recorded for a subject: a machine's name, or a kiln:// URI.
    Subject(String),
    /// A subject's certificates, by serial only: their key goes on (a runner process given a
    /// newer certificate for the same key, or gone with its key).
    Certificates(String),
}

/// Records a certificate kiln just issued.
pub async fn record(store: &Store, kind: &str, subject: &str, cert_pem: &str) -> anyhow::Result<()> {
    record_fingerprinted(store, kind, subject, cert_pem, crate::pki::fingerprints(cert_pem)?).await
}

/// [`record`], `cert_pem` fingerprinted already (`f`, where it was made: [`certify`]).
async fn record_fingerprinted(store: &Store, kind: &str, subject: &str, cert_pem: &str, f: crate::pki::Fingerprints) -> anyhow::Result<()> {
    let (kind, subject, pem, now) = (kind.to_owned(), subject.to_owned(), cert_pem.to_owned(), crate::util::now_unix());
    store
        .call(move |c| {
            c.execute(
                "INSERT OR IGNORE INTO identities (serial, kind, subject, key_sha256, not_before, not_after, issued_at, cert_pem) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![f.serial, kind, subject, f.key, f.not_before, f.not_after, now, pem],
            )?;
            Ok(())
        })
        .await
}

/// A person's name as an identity's path segment: `user:ada` and `pat:7 of user:ada` are `ada`;
/// the owner (`admin`) is `admin`; anything else is made safe the way machine names are.
pub fn person_of(caller: &str) -> String {
    let name = caller.rsplit_once("user:").map_or(caller, |(_, n)| n);
    let safe: String = name.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' }).collect();
    let safe = safe.trim_matches('-');
    if safe.is_empty() || safe == "." || safe == ".." { "admin".to_owned() } else { crate::util::truncate(safe, 128).to_owned() }
}

/// Records who enrolled `machine` (its last enrollment's).
pub async fn enrolled(store: &Store, machine: &str, by: &str) -> anyhow::Result<()> {
    let (machine, by, now) = (machine.to_owned(), person_of(by), crate::util::now_unix());
    store
        .call(move |c| {
            c.execute("INSERT INTO enrollments (machine, enrolled_by, at) VALUES (?1, ?2, ?3) ON CONFLICT (machine) DO UPDATE SET enrolled_by = excluded.enrolled_by, at = excluded.at", params![machine, by, now])?;
            Ok(())
        })
        .await
}

/// Who enrolled `machine`: `admin` for one enrolled before kiln recorded it. Read on the store's read connections, not
/// in the writer's turn (goal 9, plan 01a1a87b2cec step 5: train 8's census had it 37 times a second behind the writes,
/// 4.6 ms each, on every runner's identity and every mirror's hand-on): an enrollment committed before it is read.
pub async fn enrolled_by(store: &Store, machine: &str) -> anyhow::Result<String> {
    let machine = machine.to_owned();
    let by: Option<String> = store.read(move |c| Ok(c.query_row("SELECT enrolled_by FROM enrollments WHERE machine = ?1", [machine], |r| r.get(0)).optional()?)).await?;
    Ok(by.unwrap_or_else(|| "admin".to_owned()))
}

/// A runner process's identity: its machine and instance, who enrolled the machine, kiln's
/// organization.
pub async fn runner_identity(hub: &Hub, machine: &str, instance: &str) -> anyhow::Result<Identity> {
    let enrolled_by = enrolled_by(&hub.store, machine).await?;
    Ok(Identity::new(hub.pki.organization(), Actor::Runner { enrolled_by, machine: machine.to_owned(), instance: instance.to_owned() }))
}

/// How long an agent's ask waits for its session to open on kiln. The runner asks as the session
/// opens, and the ask can reach kiln before the session's Open does (the Open goes over the
/// channel, kept until acknowledged): refused then, the session had no identity until its next
/// update, and one done in a moment never had one (docs/ci.md W27-R01).
const OPEN_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// A runner process asked for an identity ([`crate::proto::AgentMsg::Identity`]): the certificate,
/// recorded, or why not, back to it. Its earlier certificates for the same subject are revoked by
/// serial (the key goes on in the same process). An agent's ask for a session kiln hasn't heard of
/// yet waits for the session's Open, [`OPEN_WAIT`] at most, in a task of its own, so this runner's
/// messages (the Open among them) go on being taken meanwhile; every other ask is answered at once.
#[allow(clippy::disallowed_methods)] // (e) a picked grace before it acts
pub async fn on_ask(hub: &Arc<Hub>, peer: PeerId, machine: &str, ask: IdentityAsk) {
    // A test build's `identity_late` (the server's): a leg's identity answered that long late, as a
    // busy server's is, in a task of its own as below (docs/ci.md W27-R05).
    if ask.kind == "leg"
        && let Some(late) = crate::runner::chaos::get().and_then(|c| c.identity_late)
    {
        let (hub, machine) = (Arc::clone(hub), machine.to_owned());
        crate::rt::spawn(async move {
            crate::rt::sleep(late).await;
            answer(&hub, peer, &machine, &ask).await;
        });
        return;
    }
    let unopened = |hub: &Hub, ask: &IdentityAsk| ask.kind == "agent" && ask.of.as_deref().is_some_and(|s| hub.harness.info(s).is_none());
    if unopened(hub, &ask) {
        let (hub, machine) = (Arc::clone(hub), machine.to_owned());
        crate::rt::spawn(async move {
            let until = std::time::Instant::now() + OPEN_WAIT;
            while unopened(&hub, &ask) && std::time::Instant::now() < until {
                crate::rt::sleep(std::time::Duration::from_millis(50)).await;
            }
            answer(&hub, peer, &machine, &ask).await;
        });
        return;
    }
    answer(hub, peer, machine, &ask).await;
}

/// The certificate `ask` is for, recorded, or why not, back to the runner process that asked. A
/// leg's inputs follow it, handed on signed in a task of their own: the leg's first step waits for
/// this answer (docs/ci.md W27-R05), not for them.
async fn answer(hub: &Arc<Hub>, peer: PeerId, machine: &str, ask: &IdentityAsk) {
    let mut given = IdentityGiven { kind: ask.kind.clone(), of: ask.of.clone(), epoch: ask.epoch, ..IdentityGiven::default() };
    let mut inputs = None;
    match issue(hub, peer, machine, ask).await {
        Ok((uri, pem, delegation, leg)) => {
            given.uri = uri;
            given.cert_pem = Some(pem);
            given.delegation = delegation;
            inputs = leg;
        }
        Err(e) => {
            tracing::warn!(agent = %machine, kind = %ask.kind, error = %format!("{e:#}"), "no identity issued");
            given.error = Some(format!("{e:#}"));
        }
    }
    if let Ok(json) = serde_json::to_string(&given) {
        hub.send_peer(peer, &ServerMsg::Identity { json }).await;
    }
    // And the leg's inputs handed to the runner process running it, signed (docs/ci.md W27-R08).
    if let Some(LegInputs { job, attempt, uri, commit }) = inputs {
        let hub = Arc::clone(hub);
        crate::rt::spawn(async move {
            Box::pin(crate::ci::signed::give_inputs(&hub, peer, &job, attempt, &uri, commit.as_deref())).await;
        });
    }
}

/// What kiln hands a leg it certified as `uri` once it has answered its runner process
/// ([`crate::ci::signed::give_inputs`]): attempt `attempt` of leg `job`, at `commit`.
struct LegInputs {
    job: String,
    attempt: u32,
    uri: String,
    commit: Option<String>,
}

/// Which of `machine`'s runner processes asked, as it said when it joined. One that isn't joined
/// now (gone while its ask waited for its session to open) is named in no certificate, rather than
/// certified as a process kiln can't say it is (docs/ci.md W27-R01).
fn asker(hub: &Hub, peer: PeerId, machine: &str) -> anyhow::Result<String> {
    hub.instances.load().get(peer).map(crate::instances::Instance::label).ok_or_else(|| anyhow::anyhow!("the runner process of {machine} that asked is no longer connected"))
}

/// The identity `ask` asks for, certified and recorded: its URI and certificate, and for a leg the
/// server's delegation of it, by digest ([`delegate_leg`]), and its inputs to hand on once it's
/// answered. A leg's identity comes with its delegation or not at all, since its records are taken
/// only under it.
async fn issue(hub: &Hub, peer: PeerId, machine: &str, ask: &IdentityAsk) -> anyhow::Result<(String, String, Option<String>, Option<LegInputs>)> {
    let mut facts: Vec<(u64, String)> = Vec::new();
    let instance = asker(hub, peer, machine)?;
    let (identity, lifetime) = match ask.kind.as_str() {
        "runner" => (runner_identity(hub, machine, &instance).await?, time::Duration::hours(RUNNER_HOURS)),
        "agent" => {
            let session = ask.of.as_deref().ok_or_else(|| anyhow::anyhow!("an agent's identity names its session"))?;
            let epoch = ask.epoch.ok_or_else(|| anyhow::anyhow!("an agent's identity names its epoch"))?;
            // The runner process asking holds the session's key at this epoch: named in its certificate.
            (agent_identity(hub, machine, &instance, session, epoch).await?, time::Duration::hours(AGENT_HOURS))
        }
        "leg" => {
            let leg = ask.of.as_deref().ok_or_else(|| anyhow::anyhow!("a leg's identity names its leg"))?;
            let (identity, f, lifetime) = leg_identity(hub, machine, &instance, leg).await?;
            facts = f;
            (identity, lifetime)
        }
        other => anyhow::bail!("kiln doesn't issue {other:?} identities"),
    };
    let uri = identity.uri().map_err(|e| anyhow::anyhow!("{e}"))?;
    let (pem, fingerprints) = certify(&hub.pki, &ask.csr, &identity, &facts, lifetime).await?;
    let delegation = match (&identity.actor, ask.of.as_deref()) {
        (Actor::Leg { attempt, .. }, Some(job)) => Some(delegate_leg(hub, job, *attempt, &uri, &pem, &facts, ask.signs).await.map_err(|e| e.context("the server's delegation of the leg wasn't signed"))?),
        _ => None,
    };
    // And the leg's inputs, handed to the runner process running it once it's answered.
    let inputs = match (&identity.actor, ask.of.as_deref()) {
        (Actor::Leg { attempt, .. }, Some(job)) => {
            let commit = facts.iter().find(|(m, _)| *m == kiln_ci::identity::chain::fulcio::SOURCE_REPOSITORY_DIGEST).map(|(_, c)| c.clone());
            Some(LegInputs { job: job.to_owned(), attempt: *attempt, uri: uri.clone(), commit })
        }
        _ => None,
    };
    let now = crate::util::now_unix();
    // A hand-over's (docs/ci.md W27-R08): its hand-on and the receipt for it kept first, so the
    // epoch rises with them; the key isn't certified without them.
    if let (Actor::Agent { .. }, Some(hand_on)) = (&identity.actor, ask.hand_on.as_deref()) {
        let came_from = format!("runner {machine} (instance {instance})");
        let epoch = ask.epoch.unwrap_or_default();
        if let Err(why) = crate::custody::transfer(&hub.store, &hub.pki.ca_der, &hub.pki.organization(), &came_from, &uri, epoch, hand_on, ask.receipt.as_ref(), &pem, now).await? {
            anyhow::bail!("its hand-over wasn't recorded, so kiln certifies no key at epoch {epoch}: {why}");
        }
    } else if let (Actor::Agent { epoch, .. }, Some(session)) = (&identity.actor, ask.of.as_deref())
        && *epoch > 0
        && holder_at(&hub.store, session, *epoch).await?.is_none()
    {
        // None came with it, to an epoch kiln certifies the session at for the first time: its
        // hand-over went unsigned, recorded saying which side is from before signed hand-overs.
        let gave = holder_at(&hub.store, session, epoch - 1).await?.unwrap_or_default();
        let takes = hub.instances.load().get(peer).is_some_and(|i| (u64::from(i.caps) | i.wide) & crate::proto::CAP_CUSTODY != 0);
        let why = if !takes {
            format!("the process it went to, on {}, runs a kiln from before signed hand-overs: it signed no receipt", hub.shown(machine))
        } else if gave.is_empty() {
            "the process it came from was never certified: it runs a kiln from before identities, or the session went on before kiln had them".to_owned()
        } else {
            format!("{gave} signed no hand-on: it runs a kiln from before signed hand-overs")
        };
        crate::custody::unsigned(&hub.store, session, *epoch, &gave, &uri, &why, now).await?;
    }
    revoke(&hub.store, Target::Certificates(uri.clone()), "superseded by a newer certificate", "kiln", now).await?;
    if let Actor::Agent { epoch, held_by, .. } = &identity.actor
        && let Some(session) = ask.of.as_deref()
    {
        // What the session signed at an epoch it has left is refused from the hand-over on, saying
        // both epochs and where it went: "epoch 2 left: moved on to epoch 3, on runner adacachy
        // (instance 01a17502)".
        let to = held_by.as_ref().map(|h| format!(", on runner {} (instance {})", h.machine, h.instance)).unwrap_or_default();
        for (subject, left) in epochs_of(&hub.store, session).await?.into_iter().filter(|(_, e)| e < epoch) {
            revoke(&hub.store, Target::Subject(subject), &format!("epoch {left} left: moved on to epoch {epoch}{to}"), "kiln", now).await?;
        }
        // The epoch rises with its transfer recorded, signed or said to be unsigned (W27-R08), and
        // the session's words go to the process certified at it from now on, not to whichever one
        // kiln's count of them last named (the 14:18 drop: words for the runner a blue/green
        // upgrade took over from, passed on to the new build).
        hub.harness.raise_epoch(session, *epoch);
        hub.instances.update(|i| i.own(crate::instances::Owned::Agent(session.to_owned()), peer));
        if let Some(h) = held_by {
            hub.harness.held_by(session, &h.instance);
        }
        // A test build's `stale_words` (the server's): the 14:18 drop played again, its words to
        // the machine's other processes, as kiln sent them to the one it still counted, which
        // refuse them.
        if crate::runner::chaos::get().is_some_and(|c| c.stale_words) {
            let others: Vec<crate::instances::PeerId> = hub.instances.load().of(machine).into_iter().filter(|p| *p != peer).collect();
            for was in others {
                stale_words(hub, machine, was, session).await;
            }
        }
    }
    record_fingerprinted(&hub.store, &ask.kind, &uri, &pem, fingerprints).await?;
    tracing::info!(agent = %machine, identity = %identity, "issued an identity");
    Ok((uri, pem, delegation, inputs))
}

/// The certificate for the key of `csr` as `identity`, with `facts` and for `lifetime`, and its fingerprints:
/// made on the compute pool. The CSR's signature checked and the CA's made, then the certificate read back,
/// were each runner's Identity's work on the hub's loop, which waits for its answer: every ask held its
/// shard, 0.2 ms at the median and up to 3 ms with hogs in g9p7's fill (goal 9, plan 01a1a87b2cec step 3).
async fn certify(pki: &Arc<crate::pki::Pki>, csr: &str, identity: &Identity, facts: &[(u64, String)], lifetime: time::Duration) -> anyhow::Result<(String, crate::pki::Fingerprints)> {
    let (pki, csr, identity, facts) = (Arc::clone(pki), csr.to_owned(), identity.clone(), facts.to_vec());
    crate::rt::compute(move || -> anyhow::Result<_> {
        let named: Vec<(u64, &str)> = facts.iter().map(|(m, v)| (*m, v.as_str())).collect();
        let pem = pki.issue_identity(&csr, &identity, &named, lifetime)?;
        let fingerprints = crate::pki::fingerprints(&pem)?;
        Ok((pem, fingerprints))
    })
    .await?
}

/// An agent session's identity at `epoch`, for the runner process of `machine` holding it
/// (`instance`, named in the certificate): the session must run there, at that epoch or a later
/// one than kiln last heard (a copy left behind at an older one gets none), and kiln must know
/// whom it acts for.
async fn agent_identity(hub: &Hub, machine: &str, instance: &str, session: &str, epoch: u64) -> anyhow::Result<Identity> {
    let info = hub.harness.info(session).ok_or_else(|| anyhow::anyhow!("kiln knows no agent session {session} yet"))?;
    anyhow::ensure!(info.target == format!("agent:{machine}"), "agent session {session} runs on {}, not {machine}", info.target);
    let known = hub.harness.epoch_of(session);
    anyhow::ensure!(epoch >= known, "agent session {session} is at epoch {known}; epoch {epoch} is a copy left behind");
    let person = agent_person(hub, session).await?;
    let held_by = Some(Holder { machine: machine.to_owned(), instance: instance.to_owned() });
    Ok(Identity::new(hub.pki.organization(), Actor::Agent { person, agent: session.to_owned(), epoch, held_by }))
}

/// The person agent session `session` acts for, as its identities name them.
async fn agent_person(hub: &Hub, session: &str) -> anyhow::Result<String> {
    Ok(match crate::mcp::whose(hub, session).await {
        Some(p) if p == "owner" => "admin".to_owned(),
        Some(p) => person_of(&p),
        None => anyhow::bail!("kiln can't say whom agent session {session} acts for"),
    })
}

/// Agent session `session`'s identity at `epoch`, without the runner process that holds its key
/// (`…/agent/<s>/epoch/<n>`): whom work handed to it goes to, before kiln has certified it there
/// (docs/ci.md W27-R08; the Transfers plan's step 6).
pub async fn agent_at(hub: &Hub, session: &str, epoch: u64) -> anyhow::Result<String> {
    let person = agent_person(hub, session).await?;
    Ok(Identity::new(hub.pki.organization(), Actor::Agent { person, agent: session.to_owned(), epoch, held_by: None }).uri()?)
}

/// A CI leg's identity, for the runner process of `machine` it was given to: its run's number,
/// its attempt and key, on that runner (and through it who enrolled the machine); as facts, W10's
/// claims for it in Fulcio's extensions, as Fulcio puts a CI job's (its workflow's ref and digest,
/// its repository, commit and ref, the event, its run and attempt), a v1 job's from its run;
/// and how long it lasts.
async fn leg_identity(hub: &Hub, machine: &str, instance: &str, leg: &str) -> anyhow::Result<(Identity, Vec<(u64, String)>, time::Duration)> {
    use kiln_ci::identity::chain::fulcio;
    let id = leg.to_owned();
    type Row = (i64, i64, String, Option<String>, Option<String>, serde_json::Map<String, serde_json::Value>);
    let row: Option<Row> = hub
        .store
        .call(move |c| {
            let sql = "SELECT r.number, j.attempt, j.key, j.agent, j.leg, r.id, r.sha, r.pipeline, r.event, r.branch, p.name
                       FROM jobs j JOIN runs r ON r.id = j.run_id LEFT JOIN repos p ON p.id = r.repo_id WHERE j.id = ?1";
            Ok(c.query_row(sql, [&id], |x| {
                let text = |i: usize| x.get::<_, Option<String>>(i).map(Option::unwrap_or_default);
                let (attempt, repo, sha, branch) = (x.get::<_, i64>(1)?, text(10)?, text(6)?, text(9)?);
                // A v1 job's claims, as W10 words a planned run's: its `.kiln/` pipeline at its commit.
                let at = format!("refs/heads/{branch}");
                let workflow = format!("{repo}/.kiln/{}.yaml@{at}", text(7)?);
                let v1 = serde_json::json!({
                    "job_workflow_ref": workflow, "job_workflow_sha": sha, "workflow_ref": workflow, "workflow_sha": sha, "repository": repo,
                    "sha": sha, "ref": at, "event_name": text(8)?, "run_id": text(5)?, "run_attempt": attempt.max(1).to_string(),
                });
                Ok((x.get(0)?, attempt, x.get(2)?, x.get(3)?, x.get(4)?, v1.as_object().cloned().unwrap_or_default()))
            })
            .optional()?)
        })
        .await?;
    let (number, attempt, key, agent, spec, v1) = row.ok_or_else(|| anyhow::anyhow!("kiln knows no leg {leg}"))?;
    anyhow::ensure!(agent.as_deref() == Some(machine), "leg {leg} was given to {}, not {machine}", agent.unwrap_or_else(|| "no runner".into()));
    // A run kiln planned: W10's claims for it. A v1 job's run has no plan: its claims are its
    // pipeline's, at its commit, so its results sign as the leg all the same (W27-R05).
    let claims = crate::ci::oidc::leg_claims(hub, leg).await?.unwrap_or(v1);
    let facts = fulcio::from_claims(&claims, &hub.cfg.server.public_url);
    // Its spec's timeout, as the scheduler reads it (360 minutes when it has none).
    let timeout = spec
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .and_then(|v| v.get("timeout_minutes").and_then(serde_json::Value::as_u64))
        .map_or(360, |t| u32::try_from(t).unwrap_or(u32::MAX));
    let enrolled_by = enrolled_by(&hub.store, machine).await?;
    let identity = Identity::new(
        hub.pki.organization(),
        Actor::Leg {
            enrolled_by,
            machine: machine.to_owned(),
            instance: instance.to_owned(),
            run: u64::try_from(number).unwrap_or_default(),
            attempt: u32::try_from(attempt.max(1)).unwrap_or(1),
            leg: leg_name(&key),
        },
    );
    Ok((identity, facts, leg_lifetime(timeout)))
}

/// A leg's key as its identity names it: its letters, digits, `.`, `_` and `-` (the rest `-`), at
/// most 128 of them, `leg` when none are left.
pub(crate) fn leg_name(key: &str) -> String {
    let safe: String = key.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' }).collect();
    let safe = crate::util::truncate(safe.trim_matches('-'), 128).to_owned();
    if safe.is_empty() { "leg".to_owned() } else { safe }
}

/// A session's identities, by the agent session and epoch the database reads in each one's subject as
/// `Identity::parse` does (`identities.session`, `identities.epoch`, migration `dbq_custody`, on
/// `identities_by_session`), where a pattern was matched against every agent's subject (the DB query audit,
/// 2026-11-06: 0.5-0.8 ms at production's size, 5 ms at ten times its agents). Each signed act reads them
/// ([`newest_holder`]), beside the writer, which kept every certificate they find before its process was given it.
const EPOCHS: &str = "SELECT DISTINCT subject, epoch FROM identities WHERE session = ?1";

/// A session's identities at an epoch, the newest issued first.
const AT_EPOCH: &str = "SELECT subject FROM identities WHERE session = ?1 AND epoch = ?2 ORDER BY issued_at DESC, rowid DESC";

/// A session's identities, the newest epoch first, at each the newest issued first.
const NEWEST: &str = "SELECT subject, epoch FROM identities WHERE session = ?1 ORDER BY epoch DESC, issued_at DESC, rowid DESC";

/// A session's identity issued last.
const LAST_ISSUED: &str = "SELECT subject FROM identities WHERE session = ?1 ORDER BY issued_at DESC, rowid DESC LIMIT 1";

/// Whether agent identity `subject` names the runner process holding its session's key.
fn holds_key(subject: &str) -> bool {
    Identity::parse(subject).is_ok_and(|i| matches!(i.actor, Actor::Agent { held_by: Some(_), .. }))
}

/// Every subject an agent session's certificates were issued for, with its epoch ([`EPOCHS`]).
async fn epochs_of(store: &Store, session: &str) -> anyhow::Result<Vec<(String, u64)>> {
    let s = session.to_owned();
    let rows: Vec<(String, i64)> = store.read(move |c| Ok(c.prepare_cached(EPOCHS)?.query_map([s], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<Vec<_>, _>>()?)).await?;
    Ok(rows.into_iter().filter_map(|(s, e)| u64::try_from(e).ok().map(|e| (s, e))).collect())
}

/// The identity agent session `session` was last certified as at `epoch`, naming the runner
/// process that held it then: whom kiln takes it for when that process can't hand it on
/// (docs/ci.md W27-R08). None if kiln never certified it at that epoch.
pub async fn holder_at(store: &Store, session: &str, epoch: u64) -> anyhow::Result<Option<String>> {
    let (s, e) = (session.to_owned(), i64::try_from(epoch).unwrap_or(i64::MAX));
    let subjects: Vec<String> = store.read(move |c| Ok(c.prepare_cached(AT_EPOCH)?.query_map(params![s, e], |r| r.get(0))?.collect::<Result<Vec<_>, _>>()?)).await?;
    Ok(subjects.into_iter().find(|s| holds_key(s)))
}

/// A test build's `stale_words`: the words about a hand-over kiln sent before transfers named a
/// session's holder (hand it to the newest; it was taken), sent to `was`, another process of
/// `machine` than the one certified for it (docs/ci.md W27-R08, the 14:18 drop).
async fn stale_words(hub: &Hub, machine: &str, was: crate::instances::PeerId, session: &str) {
    use crate::harness::model::Command;
    let words = [Command::MoveTo { to: machine.to_owned(), cwd: String::new(), note: None, now: false, kind: None, model: None, local: true, native: false, slates: None }, crate::handovers::Word::Taken.command()];
    for c in words {
        if let Some(json) = hub.worded(machine, was, session, &c).await {
            tracing::info!(target: "kiln.custody", %session, %machine, was, "chaos: a stale hand-over's word to the process kiln counted before");
            let _ = hub.command_peers(machine, vec![was], &crate::proto::ServerMsg::HarnessCmd { session: session.to_owned(), json }).await;
        }
    }
}

/// The newest epoch kiln certified agent session `session` at, and the identity it certified it
/// as then, naming the process holding it: the session's epoch as its transfers say (an Open that
/// says another doesn't move it), and its holder (docs/ci.md W27-R08).
pub async fn newest_holder(store: &Store, session: &str) -> anyhow::Result<Option<(u64, String)>> {
    let s = session.to_owned();
    let rows: Vec<(String, i64)> = store.read(move |c| Ok(c.prepare_cached(NEWEST)?.query_map([s], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<Vec<_>, _>>()?)).await?;
    let Some(newest) = rows.first().map(|(_, e)| *e) else { return Ok(None) };
    Ok(rows.into_iter().take_while(|(_, e)| *e == newest).find(|(s, _)| holds_key(s)).and_then(|(s, e)| u64::try_from(e).ok().map(|e| (e, s))))
}

/// The newest epoch kiln certified agent session `session` at for runner process `instance` of
/// `machine`: the epoch that process holds it at, as kiln knows it (docs/ci.md W27-R08, a hand-over's
/// word for it). None if kiln never certified it there.
pub async fn epoch_held(store: &Store, session: &str, machine: &str, instance: &str) -> anyhow::Result<Option<u64>> {
    let at = |s: &str| match Identity::parse(s).map(|i| i.actor) {
        Ok(Actor::Agent { agent, epoch, held_by: Some(h), .. }) if agent == session && h.machine == machine && h.instance == instance => Some(epoch),
        _ => None,
    };
    Ok(epochs_of(store, session).await?.iter().filter_map(|(s, _)| at(s)).max())
}

/// The identity agent session `session` signs as (W27-R04): the one kiln issued it last. None: it
/// has none yet.
pub async fn agent_uri(store: &Store, session: &str) -> anyhow::Result<Option<String>> {
    let s = session.to_owned();
    store.read(move |c| Ok(c.prepare_cached(LAST_ISSUED)?.query_row([s], |r| r.get(0)).optional()?)).await
}

/// Agent session `session` ended: every certificate of every epoch it had is revoked from now.
pub async fn agent_ended(store: &Store, session: &str) -> anyhow::Result<()> {
    let now = crate::util::now_unix();
    for (subject, _) in epochs_of(store, session).await? {
        revoke(store, Target::Subject(subject), "agent ended", "kiln", now).await?;
    }
    Ok(())
}

/// A runner process of `machine` went while another goes on (retired after a blue/green
/// upgrade): its certificates are revoked from now (its key went with it).
pub async fn runner_retired(hub: &Hub, machine: &str, instance: &str) -> anyhow::Result<()> {
    let uri = runner_identity(hub, machine, instance).await?.uri().map_err(|e| anyhow::anyhow!("{e}"))?;
    revoke(&hub.store, Target::Certificates(uri), "runner process retired", "kiln", crate::util::now_unix()).await?;
    Ok(())
}

/// One certificate kiln issued, as `GET /api/identities` lists it: checked now, against every
/// revocation, by `kiln_ci::identity::chain`.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Listed {
    pub serial: String,
    pub kind: String,
    pub subject: String,
    pub key: String,
    pub not_before: i64,
    pub not_after: i64,
    pub issued_at: i64,
    /// Who it verifies as (`agent matrix, epoch 3, for sam, of hyper-light`), else why it doesn't.
    pub verified: Option<String>,
    pub refused: Option<String>,
}

/// The certificates kiln issued of `kind` (all, when `None`), newest first, each checked now.
pub async fn list(hub: &Hub, kind: Option<&str>) -> anyhow::Result<Vec<Listed>> {
    let kind = kind.map(str::to_owned);
    let rows: Vec<(String, String, String, String, i64, i64, i64, String)> = hub
        .store
        .call(move |c| {
            let mut q = c.prepare("SELECT serial, kind, subject, key_sha256, not_before, not_after, issued_at, cert_pem FROM identities WHERE (?1 IS NULL OR kind = ?1) ORDER BY issued_at DESC, serial")?;
            let rows = q.query_map([kind], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))?.collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await?;
    let revs = revocations(&hub.store).await?;
    let now = crate::util::now_unix();
    Ok(rows
        .into_iter()
        .map(|(serial, kind, subject, key, not_before, not_after, issued_at, pem)| {
            let checked = crate::pki::der_of(&pem).map_err(|e| e.to_string()).and_then(|der| kiln_ci::identity::chain::verify(&[&der], &hub.pki.ca_der, &revs, now).map_err(|e| e.to_string()));
            let (verified, refused) = match checked {
                Ok(v) => (Some(v.to_string()), None),
                // A machine's TLS certificate names no kiln identity: say so only when it's revoked.
                Err(e) if kind == "machine" && !e.contains("revoked") => (None, None),
                Err(e) => (None, Some(e)),
            };
            Listed { serial, kind, subject, key, not_before, not_after, issued_at, verified, refused }
        })
        .collect())
}

/// Revokes what `target` names from `at` (unix seconds) on; returns the keys it revoked (for the
/// TLS directory). A subject with no recorded certificate revokes nothing.
pub async fn revoke(store: &Store, target: Target, reason: &str, by: &str, at: i64) -> anyhow::Result<Vec<String>> {
    let (reason, by) = (reason.to_owned(), by.to_owned());
    store
        .call(move |c| {
            // A savepoint: the store may already run this inside its own transaction (the cluster group).
            let tx = c.savepoint()?;
            // (serial, key, subject) of each row to write.
            let rows: Vec<(Option<String>, Option<String>, String)> = match &target {
                Target::Certificates(s) => {
                    let mut q = tx.prepare("SELECT serial FROM identities WHERE subject = ?1 AND serial NOT IN (SELECT serial FROM revocations WHERE serial IS NOT NULL)")?;
                    q.query_map([s], |r| Ok((Some(r.get::<_, String>(0)?), None, s.clone())))?.collect::<Result<Vec<_>, _>>()?
                }
                Target::Subject(s) => {
                    let mut q = tx.prepare("SELECT serial, key_sha256 FROM identities WHERE subject = ?1")?;
                    q.query_map([s], |r| Ok((Some(r.get::<_, String>(0)?), Some(r.get::<_, String>(1)?), s.clone())))?.collect::<Result<Vec<_>, _>>()?
                }
                Target::Serial(serial) => {
                    let serial = serial.to_ascii_lowercase();
                    let known: Option<(String, String)> =
                        tx.query_row("SELECT key_sha256, subject FROM identities WHERE serial = ?1", [&serial], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
                    let (key, subject) = known.map_or((None, serial.clone()), |(k, s)| (Some(k), s));
                    vec![(Some(serial), key, subject)]
                }
                Target::Key(key) => {
                    let key = key.to_ascii_lowercase();
                    let subject: Option<String> = tx.query_row("SELECT subject FROM identities WHERE key_sha256 = ?1 LIMIT 1", [&key], |r| r.get(0)).optional()?;
                    vec![(None, Some(key.clone()), subject.unwrap_or(key))]
                }
            };
            let taken_at = crate::util::now_unix();
            for (serial, key, subject) in &rows {
                tx.execute(
                    "INSERT INTO revocations (serial, key_sha256, subject, at, reason, by) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![serial, key, subject, at, reason, by],
                )?;
                let said = kiln_ci::identity::trail::revocation(serial.as_deref(), key.as_deref(), subject, at, &reason, &by);
                crate::trail::own(&tx, kiln_ci::identity::trail::PAYLOAD_REVOCATION, &said, taken_at)?;
            }
            tx.commit()?;
            let mut keys: Vec<String> = rows.into_iter().filter_map(|(_, k, _)| k).collect();
            keys.sort();
            keys.dedup();
            Ok(keys)
        })
        .await
}

/// Every revocation, for the chain checker: as [`revoked_current`] has them, the store's own list while its stamp
/// is still the database's, read whole only when it isn't.
pub async fn revocations(store: &Store) -> anyhow::Result<Vec<Revocation>> {
    Ok(revoked_current(store).await?.list.to_vec())
}

/// Every revocation `c` has, in order (when it took effect, then as it was added).
fn revocations_on(c: &rusqlite::Connection) -> rusqlite::Result<Vec<Revocation>> {
    let mut q = c.prepare("SELECT serial, key_sha256, at, reason, by FROM revocations ORDER BY at, id")?;
    q.query_map([], |r| Ok(Revocation { serial: r.get(0)?, key: r.get(1)?, at: r.get(2)?, reason: r.get(3)?, by: r.get(4)? }))?.collect()
}

/// What tells one set of revocations from another: the newest's id (0 for none). Nothing changes or deletes a
/// revocation; one is only added ([`revoke`]), under an id past every id before it (the table's `AUTOINCREMENT`,
/// migration `w27_identities`), so the stamp moves with each one added, and with nothing else.
pub type Stamp = i64;

/// The revocations' [`Stamp`] as `c` has them now: one lookup of the largest key, the same few pages read however
/// many there are. Goal 9, plan 01a1a87b2cec step 5: it counted them too, and a count visits every leaf page of the
/// table, in every custody record's keeping call, in the writer's turn; the newest id alone moves as the count did.
pub fn revoked_stamp(c: &rusqlite::Connection) -> rusqlite::Result<Stamp> {
    c.prepare_cached("SELECT COALESCE(MAX(id), 0) FROM revocations")?.query_row([], |r| r.get(0))
}

/// Every revocation as one read of them found them, with their [`Stamp`] then (goal 9, plan 01a1a87b2cec step 5):
/// what a custody record kiln takes is checked against off the store's thread, and kept only while the store's
/// stamp is still this one (`crate::custody::take`), so no record is kept that a revocation added since its check
/// would have refused.
#[derive(Debug)]
pub struct Revoked {
    pub stamp: Stamp,
    pub list: Arc<[Revocation]>,
    index: std::sync::OnceLock<RevocationIndex>,
}

#[derive(Default,Debug)]
struct RevocationIndex {
    serials:std::collections::HashMap<String,i64>,
    keys:std::collections::HashMap<String,i64>,
}

impl Revoked {
    /// Check one TLS or delegated session credential against this immutable store revision.
    pub(crate) fn covers(&self, cert:&crate::pki::Fingerprints, now:i64)->bool {
        let index=self.index.get_or_init(|| {
            let mut index=RevocationIndex::default();
            for row in &*self.list {
                for (target,table) in [(&row.serial,&mut index.serials),(&row.key,&mut index.keys)] {
                    if let Some(target)=target {
                        let earliest=table.entry(target.to_ascii_lowercase()).or_insert(row.at);
                        *earliest=(*earliest).min(row.at);
                    }
                }
            }
            index
        });
        // fingerprints_der and grant ancestry use lower-case hex.
        index.serials.get(&cert.serial).is_some_and(|at| *at<=now) || index.keys.get(&cert.key).is_some_and(|at| *at<=now)
    }
}

/// Every revocation and its stamp, read now in one call, and kept beside `store` for [`revoked`].
pub async fn revoked_now(store: &Store) -> anyhow::Result<Arc<Revoked>> {
    let read = store.call(|c| Ok(Revoked { index:Default::default(), list: revocations_on(c)?.into(), stamp: revoked_stamp(c)? })).await?;
    let read = Arc::new(read);
    // The list kept before let go of on the blocking pool: a revocation a superseded certificate, it grows for as long as
    // kiln runs, and it was freed on the shard that read the new one, once a revocation (goal 9, plan 01a1a87b2cec step 3).
    if let Some(was) = store.keep_revoked(Arc::clone(&read)) {
        drop(crate::rt::spawn(async move {
            let _ = crate::rt::blocking(move || drop(was)).await;
        }));
    }
    Ok(read)
}

/// The revocations as `store` last read them ([`revoked_now`]), or read now when it hasn't: no call to the store's
/// thread while they're kept. Their stamp says whether they're still all there are ([`revoked_stamp`]); whoever
/// keeps what it checked against them looks at it in the same call ([`crate::custody::take`]).
pub async fn revoked(store: &Store) -> anyhow::Result<Arc<Revoked>> {
    match store.revoked_kept() {
        Some(kept) => Ok(kept),
        None => revoked_now(store).await,
    }
}

/// Every revocation and its stamp as the database has them now (the DB query audit, 2026-11-05): the ones kept
/// beside `store` ([`revoked`]) when their stamp is still the database's, else read whole in the same read and kept.
/// A revocation is only ever added ([`Stamp`]), so a list whose stamp is the database's is every revocation there
/// is, in the order a read gives them; a read connection's, which sees every write committed before it began, as
/// the writer's call it was read on did.
pub async fn revoked_current(store: &Store) -> anyhow::Result<Arc<Revoked>> {
    let kept = store.revoked_kept();
    let stamp = kept.as_ref().map(|k| k.stamp);
    let read = store
        .read(move |c| {
            let now = revoked_stamp(c)?;
            if Some(now) == stamp {
                return Ok(None);
            }
            Ok(Some(Revoked { index:Default::default(), list: revocations_on(c)?.into(), stamp: now }))
        })
        .await?;
    match (read, kept) {
        (Some(read), _) => {
            let read = Arc::new(read);
            store.keep_revoked(Arc::clone(&read));
            Ok(read)
        }
        (None, Some(kept)) => Ok(kept),
        (None, None) => revoked_now(store).await,
    }
}

/// What the TLS directory says as it refuses a revoked key: `revoked at <RFC 3339> (<reason>, by
/// <who>)`, as the chain checker says it.
pub fn refusal(at: i64, reason: &str, by: &str) -> String {
    let when = time::OffsetDateTime::from_unix_timestamp(at).ok().and_then(|t| t.format(&time::format_description::well_known::Rfc3339).ok()).unwrap_or_else(|| at.to_string());
    format!("revoked at {when} ({reason}, by {by})")
}

/// Every revoked key, for the TLS directory, with its first revocation's [`refusal`].
pub async fn revoked_keys(store: &Store) -> anyhow::Result<Vec<(String, String)>> {
    let rows: Vec<(String, i64, String, String, i64)> = store
        .call(|c| {
            let mut q = c.prepare(
                "SELECT key_sha256, at, reason, by, id FROM revocations WHERE key_sha256 IS NOT NULL \
                 UNION SELECT i.key_sha256, r.at, r.reason, r.by, r.id FROM revocations r JOIN identities i ON i.serial = r.serial \
                 ORDER BY 2, 5",
            )?;
            let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await?;
    let mut first: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for (key, at, reason, by, _) in rows {
        first.entry(key).or_insert_with(|| refusal(at, &reason, &by));
    }
    Ok(first.into_iter().collect())
}

/// The kinds of certificate kiln's CA issues for a machine's name that serve both sides of their own links, and so are
/// never a runner's on kiln's link (docs/agentic.md W10): a capacity holder's, a keeper's and a Slates fleet node's, each
/// issued since 2026-11-12, so each recorded as it was issued.
pub const BOTH_SIDES_KINDS: [&str; 3] = ["holder", "keeper", "slates-node"];

/// A Kubernetes node's `tlshd` certificate's kind (docs/agentic.md W10, `Pki::sign_kubernetes_node`): clientAuth alone, as
/// a runner's is, so its key is refused on kiln's link by the kind kiln recorded as it issued it.
pub const KUBERNETES_NODE: &str = "k8s-node";

/// Every kind of certificate kiln's CA issues for a name whose key kiln's link refuses as never a runner's.
pub const NOT_RUNNERS_KINDS: [&str; 4] = ["holder", "keeper", "slates-node", KUBERNETES_NODE];

/// Why kiln's link refuses the key of a `kind` certificate for `subject` (one of [`NOT_RUNNERS_KINDS`]).
pub fn not_a_runners(kind: &str, subject: &str) -> String {
    if kind == KUBERNETES_NODE {
        return format!("a Kubernetes node's key ({subject}): its tlshd mounts pods' workspaces with it, never a runner's on kiln's link (docs/agentic.md W10)");
    }
    format!("a {kind}'s key ({subject}): it serves both sides of its own links, never a runner's on kiln's link (docs/agentic.md W10)")
}

/// What kiln's link refuses from its first handshake (docs/agentic.md W10), read from the store as the server starts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinkRefusals {
    /// Keys (SPKI SHA-256, hex), each with its refusal: every revoked key ([`revoked_keys`]), and the key of every
    /// certificate of the [`NOT_RUNNERS_KINDS`] kiln issued.
    pub keys: Vec<(String, String)>,
    /// Certificates (their serials, hex), each with its refusal: every certificate for a machine's name revoked by its
    /// serial, among them a runner's from before machines' certificates held their role once the runner took one in its
    /// role ([`runner_role_taken`]).
    pub serials: Vec<(String, String)>,
}

/// [`LinkRefusals`] from the store.
pub async fn link_refusals(store: &Store) -> anyhow::Result<LinkRefusals> {
    let mut keys = revoked_keys(store).await?;
    let (both_sides, serials) = store
        .call(|c| {
            let kinds = NOT_RUNNERS_KINDS.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
            let mut q = c.prepare(&format!("SELECT key_sha256, kind, subject FROM identities WHERE kind IN ({kinds}) ORDER BY issued_at"))?;
            let both_sides = q
                .query_map(rusqlite::params_from_iter(NOT_RUNNERS_KINDS.iter()), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            // A W27 identity's subject is its kiln:// URI, and it carries no name the link takes: only machines' names.
            let mut q = c.prepare("SELECT serial, at, reason, by FROM revocations WHERE serial IS NOT NULL AND subject NOT LIKE 'kiln://%' ORDER BY at, id")?;
            let serials = q
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok((both_sides, serials))
        })
        .await?;
    for (key, kind, subject) in both_sides {
        if !keys.iter().any(|(k, _)| *k == key) {
            keys.push((key, not_a_runners(&kind, &subject)));
        }
    }
    let mut first: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    for (serial, at, reason, by) in serials {
        first.entry(serial).or_insert_with(|| refusal(at, &reason, &by));
    }
    Ok(LinkRefusals { keys, serials: first.into_iter().collect() })
}

/// A runner's certificate reissued in the runner's role over its link ([`reissue_runner_role`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reissued {
    /// The new certificate (PEM), for the same key and name.
    pub cert_pem: String,
    /// The serial (hex) of the one it supersedes.
    pub superseded: String,
    /// The machine both name.
    pub machine: String,
}

/// The reissue a runner is owed over its link (docs/agentic.md W10) for `dual_usage`, the certificate it connected with,
/// issued before machines' certificates held their role: one in the runner's role for the same key and name
/// ([`crate::pki::Pki::sign_runner_role`]), recorded as every certificate kiln issues is (W27-R01). Refused for one
/// superseded already, so a runner is reissued once; what supersedes it is the runner's word that it took the new one
/// ([`runner_role_taken`]), never a date.
pub async fn reissue_runner_role(store: &Store, pki: &crate::pki::Pki, dual_usage: &[u8]) -> anyhow::Result<Reissued> {
    let superseded = crate::pki::fingerprints_der(dual_usage)?.serial;
    let serial = superseded.clone();
    let taken: bool = store.call(move |c| Ok(c.query_row("SELECT EXISTS (SELECT 1 FROM revocations WHERE serial = ?1)", [&serial], |r| r.get(0))?)).await?;
    anyhow::ensure!(!taken, "that certificate was superseded already: its runner took one in its role");
    let machine = crate::pki::cert_dns_name(dual_usage).ok_or_else(|| anyhow::anyhow!("that certificate names no machine"))?;
    let cert_pem = pki.sign_runner_role(dual_usage)?;
    record(store, "machine", &machine, &cert_pem).await?;
    Ok(Reissued { cert_pem, superseded, machine })
}

/// The runner's word that it took `reissued` up, kept for its next connections: the certificate it supersedes is revoked by
/// its serial (its key goes on, the new one's), recorded as every revocation is (W27-R01), so kiln's link refuses it from
/// now on and after a restart ([`link_refusals`]). The refusal, for the link to say.
pub async fn runner_role_taken(store: &Store, reissued: &Reissued) -> anyhow::Result<String> {
    let at = crate::util::now_unix();
    let reason = format!("superseded: runner {} took a certificate in its role", reissued.machine);
    revoke(store, Target::Serial(reissued.superseded.clone()), &reason, "kiln", at).await?;
    Ok(refusal(at, &reason, "kiln"))
}

/// A runner's link owed a reissue in the runner's role (docs/agentic.md W10), as the server keeps it while the link lasts:
/// the dual-usage certificate it connected with, and the reissue once given.
#[derive(Clone, Debug)]
pub struct RoleOwed {
    /// The certificate it connected with (DER).
    pub dual_usage: Vec<u8>,
    /// The reissue given it over this link, awaiting its word.
    pub given: Option<Reissued>,
}

/// A runner's features said on a link owed a reissue in the runner's role: one that names
/// [`crate::proto::feature::RUNNER_ROLE`] is reissued its certificate in that role ([`reissue_runner_role`]), once, and sent
/// it ([`crate::proto::ServerMsg::RunnerRole`]); one that doesn't keeps the one it connected with until it does.
pub async fn on_features(hub: &Hub, runner: &str, peer: PeerId, names: &[String]) {
    if !crate::proto::feature::speaks(names, crate::proto::feature::RUNNER_ROLE) {
        return;
    }
    let Some(dual_usage) = hub.role_owed.load().get(&peer).filter(|o| o.given.is_none()).map(|o| o.dual_usage.clone()) else {
        return;
    };
    match reissue_runner_role(&hub.store, &hub.pki, &dual_usage).await {
        Ok(reissued) => {
            let cert_pem = reissued.cert_pem.clone();
            hub.role_owed.update(|m| {
                if let Some(owed) = m.get_mut(&peer) {
                    owed.given = Some(reissued.clone());
                }
            });
            hub.send_peer(peer, &ServerMsg::RunnerRole { cert_pem }).await;
            tracing::info!(runner, "reissued its certificate in the runner's role over its link (docs/agentic.md W10)");
        }
        Err(e) => tracing::warn!(runner, error = %format!("{e:#}"), "its certificate wasn't reissued in the runner's role"),
    }
}

/// A runner's word that it took the reissue its link was given ([`crate::proto::AgentMsg::RunnerRole`], `serial`): the
/// certificate it connected with is recorded superseded ([`runner_role_taken`]) and the link refuses it from now on. A word
/// on a link given none, or naming another certificate, changes nothing.
pub async fn runner_role_said(hub: &Hub, runner: &str, peer: PeerId, serial: &str) {
    let given = hub.role_owed.load().get(&peer).and_then(|o| o.given.clone());
    let Some(given) = given.filter(|g| crate::pki::fingerprints(&g.cert_pem).is_ok_and(|f| f.serial.eq_ignore_ascii_case(serial))) else {
        tracing::warn!(runner, serial, "a runner said it took a certificate in its role this link wasn't given");
        return;
    };
    match runner_role_taken(&hub.store, &given).await {
        Ok(why) => {
            hub.net.command(crate::net::Out::RevokeSerials { serials: vec![given.superseded.clone()], why }).await;
            hub.role_owed.update(|m| m.remove(&peer));
            tracing::info!(runner, superseded = %given.superseded, "its certificate from before the runner's role is superseded");
        }
        Err(e) => tracing::warn!(runner, error = %format!("{e:#}"), "its taking the runner's role wasn't recorded"),
    }
}

/// Tells kiln's link to refuse the key of a certificate of one of the [`NOT_RUNNERS_KINDS`] just issued (`der`, its `kind`,
/// for `subject`), as it refuses those recorded before it started ([`link_refusals`]): never a runner's (docs/agentic.md W10).
pub async fn refuse_on_link(hub: &Hub, kind: &str, subject: &str, der: &[u8]) {
    if let Some(key) = crate::pki::key_sha256(der) {
        hub.net.command(crate::net::Out::RevokeKeys { keys: vec![key], why: not_a_runners(kind, subject) }).await;
    }
}

/// `kiln identities`: the certificates kiln's CA issued, their revocations, and revoking one
/// (W27-R01), over the API.
#[derive(clap::Args)]
pub struct IdentitiesArgs {
    #[arg(long, env = "KILN_URL", global = true)]
    url: Option<String>,
    /// The admin token, or a personal access token with `settings.manage` (to revoke) or
    /// `runners.read` (to list).
    #[arg(long, env = "KILN_ADMIN_TOKEN", hide_env_values = true, global = true, allow_hyphen_values = true)]
    token: Option<String>,
    #[command(subcommand)]
    cmd: IdentitiesCmd,
}

#[derive(clap::Subcommand)]
enum IdentitiesCmd {
    /// The certificates issued, newest first, each checked now: who it verifies as, or why not.
    List {
        /// Only this kind: machine, runner, agent, leg, person, server, cd.
        #[arg(long)]
        kind: Option<String>,
    },
    /// Every revocation: when, why, by whom.
    Revocations,
    /// Revoke from now on: one certificate (`--serial`), every certificate of a key (`--key`), or
    /// every certificate of a subject (a machine's name or a kiln:// URI).
    Revoke {
        #[arg(long, conflicts_with_all = ["key", "subject"], required_unless_present_any = ["key", "subject"])]
        serial: Option<String>,
        #[arg(long, conflicts_with = "subject")]
        key: Option<String>,
        subject: Option<String>,
        /// Why (`key lost`, `runner retired`).
        #[arg(long)]
        reason: String,
    },
}

/// `kiln forget <runner>`: the runner is forgotten, its certificates revoked from now on, with
/// why (`runner forgotten`) and by whom (W27-R01); enrolling again brings a new key.
#[derive(clap::Args)]
pub struct ForgetArgs {
    #[arg(long, env = "KILN_URL")]
    url: Option<String>,
    /// The admin token, or a personal access token that may manage runners.
    #[arg(long, env = "KILN_ADMIN_TOKEN", hide_env_values = true, allow_hyphen_values = true)]
    token: Option<String>,
    /// The runner's name.
    runner: String,
}

/// `kiln forget`.
pub async fn forget(args: ForgetArgs, cfg: &crate::config::Config) -> anyhow::Result<()> {
    let api = crate::ci::cli::Api::connect(cfg, args.url.as_deref(), args.token.as_deref()).await?;
    api.call_api(crate::http::client::Method::Delete, &format!("/api/agents/{}", crate::ci::cli::enc(&args.runner)), None).await?;
    println!("forgot {}; its certificates are revoked (runner forgotten)", args.runner);
    Ok(())
}

/// `kiln identities`.
pub async fn cli(args: IdentitiesArgs, cfg: &crate::config::Config) -> anyhow::Result<()> {
    use crate::ci::cli::{Api, enc, when};
    use crate::http::client::Method;
    use serde_json::Value;
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
    let api = Api::connect(cfg, args.url.as_deref(), args.token.as_deref()).await?;
    match args.cmd {
        IdentitiesCmd::List { kind } => {
            let path = kind.map_or_else(|| "/api/identities".to_owned(), |k| format!("/api/identities?kind={}", enc(&k)));
            let v = api.call_api(Method::Get, &path, None).await?;
            for i in v.get("identities").and_then(Value::as_array).cloned().unwrap_or_default() {
                let state = i.get("refused").and_then(Value::as_str).map_or_else(|| s(&i, "verified"), |r| format!("refused: {r}"));
                println!("{}  {:<8} {}  until {}  {state}", s(&i, "serial"), s(&i, "kind"), s(&i, "subject"), when(i.get("not_after").and_then(Value::as_i64)));
            }
        }
        IdentitiesCmd::Revocations => {
            let v = api.call_api(Method::Get, "/api/identities/revocations", None).await?;
            for r in v.get("revocations").and_then(Value::as_array).cloned().unwrap_or_default() {
                let what = r.get("serial").and_then(Value::as_str).map_or_else(|| format!("key {}", s(&r, "key")), |x| format!("serial {x}"));
                println!("{}  {what}  {} by {}", when(r.get("at").and_then(Value::as_i64)), s(&r, "reason"), s(&r, "by"));
            }
        }
        IdentitiesCmd::Revoke { serial, key, subject, reason } => {
            let v = api.call_api(Method::Post, "/api/identities/revoke", Some(serde_json::json!({ "serial": serial, "key": key, "subject": subject, "reason": reason }))).await?;
            let keys = v.get("keys").and_then(Value::as_array).map_or(0, Vec::len);
            println!("revoked at {} ({reason}); {keys} key(s) refused from now on", when(v.get("at").and_then(Value::as_i64)));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// W10: a Kubernetes node's tlshd certificate is a client's alone, as a runner's is, so kiln's link would take it as a
    /// runner but for the kind kiln recorded as it issued it. Do: issue one for a node, refuse one named as the server,
    /// record the node's as the server does, and read what the link refuses. Expect a clientAuth-alone certificate naming
    /// the node and carrying its role's organization, the server's name refused, and the node's key refused on the link in
    /// its own words.
    #[test]
    fn w10_a_kubernetes_nodes_tlshd_certificate_is_never_a_runners_on_kilns_link() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let pki = crate::pki::Pki::open_scratch(dir.path())?;
            let store = crate::store::Store::in_memory()?;
            let key = rcgen::KeyPair::generate()?;
            let csr = rcgen::CertificateParams::new(Vec::<String>::new())?.serialize_request(&key)?.pem()?;
            let cert = pki.sign_kubernetes_node(&csr, "Kind-Worker")?;
            let der = crate::pki::der_of(&cert)?;
            assert_eq!(crate::pki::link_role(&der), crate::pki::LinkRole::Runner, "clientAuth alone, as a runner's");
            let (_, parsed) = x509_parser::parse_x509_certificate(&der).map_err(|e| anyhow::anyhow!("{e}"))?;
            assert!(parsed.subject().iter_organization().any(|o| o.as_str().is_ok_and(|o| o == crate::pki::KUBERNETES_NODE_ORGANIZATION)));
            assert_eq!(crate::pki::cert_dns_name(&der).as_deref(), Some("kind-worker"));
            assert!(pki.sign_kubernetes_node(&csr, "kiln-server").is_err(), "never the server's own name");
            record(&store, KUBERNETES_NODE, "kind-worker", &cert).await?;
            let refused = link_refusals(&store).await?;
            let key_sha = crate::pki::key_sha256(&der).ok_or_else(|| anyhow::anyhow!("no key"))?;
            let why = refused.keys.iter().find(|(k, _)| *k == key_sha).map(|(_, w)| w.clone()).unwrap_or_default();
            assert!(why.contains("Kubernetes node") && why.contains("kind-worker"), "{why:?}");
            Ok(())
        })
    }

    fn cert(pki: &crate::pki::Pki, name: &str) -> anyhow::Result<String> {
        let (csr, _key) = crate::pki::make_csr(name)?;
        pki.sign_csr(&csr, name, 30)
    }

    /// Goal 9, plan 01a1a87b2cec step 5: who enrolled a machine is read on the store's read connections, not in the
    /// writer's turn: answered while the writer is held by another call, with what the last enrollment committed, and
    /// `admin` for a machine never enrolled. The writer is held by a call that goes on only once both reads have
    /// answered, so they answer while it holds the writer, or not at all (a read in the writer's turn would wait on it
    /// as it waits on the read, and the test would never end): no clock says which, as a loaded machine's reads take
    /// what time they take (1.35 s in one full parallel run on adacachy, 2026-11-20).
    #[test]
    fn g9_s5_who_enrolled_a_machine_is_read_beside_the_writer() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let store = Store::open(&dir.path().join("kiln.db"))?;
            enrolled(&store, "box", "user:sam").await?;
            enrolled(&store, "box", "user:ada").await?;
            let (taken, holding) = futures::channel::oneshot::channel::<()>();
            let (release, released) = std::sync::mpsc::channel::<()>();
            let hold = store.call(move |_| {
                let _ = taken.send(());
                released.recv().map_err(|_| anyhow::anyhow!("the reads ended without letting the writer go"))
            });
            let reader = &store;
            let ask = async move {
                // The writer holds the call from here until the reads have answered.
                holding.await.map_err(|_| anyhow::anyhow!("the writer never took the held call"))?;
                let answered = (enrolled_by(reader, "box").await, enrolled_by(reader, "never").await);
                let _ = release.send(());
                anyhow::Ok(answered)
            };
            let (held, asked) = futures::join!(hold, ask);
            held?;
            let (by, never) = asked?;
            anyhow::ensure!(by? == "ada" && never? == "admin", "the last enrollment's, and admin for none");
            Ok(())
        })
    }

    /// Goal 9, plan 01a1a87b2cec step 5: the revocations' stamp is the newest's id, no count: it moves with each one
    /// added and with nothing else (a read, another table's write), and the list read with it carries the same.
    #[test]
    fn g9_s5_the_revocations_stamp_moves_with_each_one_added() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let store = Store::in_memory()?;
            let stamp = || store.call(|c| Ok(revoked_stamp(c)?));
            let none = stamp().await?;
            anyhow::ensure!(none == 0, "none yet: {none}");
            revoke(&store, Target::Key("ab".into()), "lost", "ada", 1).await?;
            let one = stamp().await?;
            enrolled(&store, "box", "user:ada").await?;
            anyhow::ensure!(one > none && stamp().await? == one, "moved with the one added ({none} then {one}), not with another table's write");
            revoke(&store, Target::Key("cd".into()), "lost", "ada", 2).await?;
            let (two, read) = (stamp().await?, revoked_now(&store).await?);
            anyhow::ensure!(two > one && read.stamp == two && read.list.len() == 2, "{two} after {one}; the list read with it: {read:?}");
            Ok(())
        })
    }

    /// W27-R01: a leg's certificate lasts as long as its attempt may (its timeout) and an hour
    /// more, and no workflow's timeout makes it last past a week.
    #[test]
    fn w27_r01_a_legs_certificate_lasts_its_attempt() {
        assert_eq!(leg_lifetime(360), time::Duration::hours(7));
        assert_eq!(leg_lifetime(60), time::Duration::hours(2));
        assert_eq!(leg_lifetime(u32::MAX), time::Duration::days(7));
    }

    #[test]
    fn w27_r02_a_persons_name_in_their_identity() {
        assert_eq!(person_name(None).as_deref(), Ok("admin"), "the owner");
        assert_eq!(person_name(Some("sam")).as_deref(), Ok("sam"));
        assert_eq!(person_name(Some("sam.lee_2-x")).as_deref(), Ok("sam.lee_2-x"));
        // Exactly: `sam-` isn't `sam`.
        assert_eq!(person_name(Some("sam-")).as_deref(), Ok("sam-"));
        // None for a name that would have to change to fit (and could then be someone else's), or
        // that reads as the owner's.
        for name in ["sam@acme", "@", ".", "..", "", "sam o'neil", "Admin", "ADMIN", "owner"] {
            assert!(person_name(Some(name)).is_err(), "{name:?}");
        }
    }

    #[test]
    fn w27_r02_renewed_once_half_its_life_has_gone() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let pki = crate::pki::Pki::open_scratch(&dir.path().join("pki"))?;
        let key = crate::pki::new_key_pem()?;
        let csr = crate::pki::make_csr_with_key("kiln-identity", &key)?;
        let cert = pki.issue_identity(&csr, &Identity::new("hyper-light", Actor::Person { name: "sam".into() }), &[], time::Duration::hours(PERSON_HOURS))?;
        let f = crate::pki::fingerprints(&cert)?;
        let half = f.not_before + (f.not_after - f.not_before) / 2;
        assert!(!renewal_due(Some(&cert), Some(&key), f.not_before + 60));
        assert!(!renewal_due(Some(&cert), Some(&key), half - 1));
        assert!(renewal_due(Some(&cert), Some(&key), half));
        assert!(renewal_due(Some(&cert), Some(&key), f.not_after + 1), "expired");
        assert!(renewal_due(None, Some(&key), f.not_before + 60), "none yet");
        assert!(renewal_due(Some(&cert), None, f.not_before + 60), "its key gone");
        assert!(renewal_due(Some(&cert), Some(&crate::pki::new_key_pem()?), f.not_before + 60), "not for this key");
        Ok(())
    }

    #[test]
    fn w27_r02_the_server_a_url_names() {
        assert_eq!(origin("http://127.0.0.1:7070/api/auth/otp?code=u.1.2"), "http://127.0.0.1:7070");
        assert_eq!(origin("HTTPS://Kiln.Example:443/"), "https://kiln.example");
        assert_eq!(origin("http://x:secret@kiln.home:80"), "http://kiln.home");
        assert_eq!(origin("https://kiln.home"), origin("https://kiln.home/git/acme/app.git"));
        assert_ne!(origin("http://kiln.home:7070"), origin("http://kiln.home:7071"));
    }

    /// W27-R01, R02: a person is certified for a key of their own, for hours, while they're
    /// enabled; never under another's name or for another identity's key, nor for a key revoked;
    /// disabled at T, what their keys sign from T is refused, naming T.
    #[test]
    fn w27_r02_people_certified_while_enabled() -> anyhow::Result<()> {
        use kiln_ci::identity::chain::{Refusal, verify_signed};
        use rcgen::SigningKey as _;
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let store = Store::in_memory()?;
            let pki = crate::pki::Pki::open_scratch(&dir.path().join("pki"))?;
            store
                .call(|c| {
                    c.execute_batch("INSERT INTO users (id, name, created_at, created_by) VALUES ('u1', 'sam', 0, 'admin'), ('u2', 'sam@acme', 0, 'admin'), ('u3', 'Admin', 0, 'admin');")?;
                    Ok(())
                })
                .await?;
            let csr = |key: &str| crate::pki::make_csr_with_key("kiln-identity", key);
            let (owners, laptop) = (crate::pki::new_key_pem()?, crate::pki::new_key_pem()?);
            let owner = certify_person(&store, &pki, None, &csr(&owners)?).await?;
            assert_eq!((owner.identity.as_str(), owner.uri.as_str()), ("admin of hyper-light", "kiln://hyper-light/person/admin"));
            let sam = certify_person(&store, &pki, Some("u1"), &csr(&laptop)?).await?;
            assert_eq!((sam.identity.as_str(), sam.uri.as_str()), ("sam of hyper-light", "kiln://hyper-light/person/sam"));
            assert!(sam.not_after - sam.not_before <= 24 * 3600, "hours");
            assert!(crate::pki::cert_matches_key(&sam.cert_pem, &laptop));
            // Asked again, renewed for the same key.
            let again = certify_person(&store, &pki, Some("u1"), &csr(&laptop)?).await?;
            assert_ne!(crate::pki::fingerprints(&again.cert_pem)?.serial, crate::pki::fingerprints(&sam.cert_pem)?.serial);
            // A name kiln can't give as it is, or the owner's.
            for uid in ["u2", "u3"] {
                assert!(matches!(certify_person(&store, &pki, Some(uid), &csr(&crate::pki::new_key_pem()?)?).await, Err(PersonRefused::Unnamed(_))), "{uid}");
            }
            // One key, one identity: the owner's key isn't sam's too.
            assert!(matches!(certify_person(&store, &pki, Some("u1"), &csr(&owners)?).await, Err(PersonRefused::KeyTaken(who)) if who == "admin of hyper-light"));
            // A key revoked (lost) isn't certified again.
            revoke(&store, Target::Key(crate::pki::fingerprints(&sam.cert_pem)?.key), "key lost", "sam", 1_790_000_000).await?;
            assert!(matches!(certify_person(&store, &pki, Some("u1"), &csr(&laptop)?).await, Err(PersonRefused::KeyRevoked(why)) if why.contains("(key lost, by sam)")));
            assert!(matches!(certify_person(&store, &pki, Some("u1"), "not a request").await, Err(PersonRefused::BadCsr(_))));

            // Disabled at T, on a new key's certificate: signed before T, sam's; at T or after,
            // refused, naming T. None is issued after.
            let desk = crate::pki::new_key_pem()?;
            let before = certify_person(&store, &pki, Some("u1"), &csr(&desk)?).await?;
            let t = crate::util::now_unix() + 60;
            store.call(move |c| Ok(c.execute("UPDATE users SET disabled_at = ?1 WHERE id = 'u1'", [t]).map(|_| ())?)).await?;
            person_disabled(&store, &pki, "sam", "admin", t).await?;
            assert!(matches!(certify_person(&store, &pki, Some("u1"), &csr(&crate::pki::new_key_pem()?)?).await, Err(PersonRefused::Disabled)));
            let (revs, der, msg) = (revocations(&store).await?, crate::pki::der_of(&before.cert_pem)?, b"tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\n");
            let sig = rcgen::KeyPair::from_pem(&desk)?.sign(msg)?;
            assert_eq!(verify_signed(&[&der], &pki.ca_der, &revs, t - 1, msg, &sig)?.to_string(), "sam of hyper-light");
            let named = refusal(t, "person disabled", "admin");
            for at in [t, t + 3600] {
                let got = verify_signed(&[&der], &pki.ca_der, &revs, at, msg, &sig);
                assert!(matches!(&got, Err(e @ Refusal::Revoked { .. }) if e.to_string().contains(&named)), "{got:?}");
            }
            // The owner, disabled by no one, is still certified.
            assert!(verify_signed(&[&crate::pki::der_of(&owner.cert_pem)?], &pki.ca_der, &revs, t + 3600, msg, &rcgen::KeyPair::from_pem(&owners)?.sign(msg)?).is_ok());
            // A name never certified has nothing to revoke.
            person_disabled(&store, &pki, "sam@acme", "admin", t).await?;
            assert_eq!(revocations(&store).await?.len(), revs.len());
            Ok(())
        })
    }

    #[test]
    fn w27_r01_the_person_an_enrollment_names() {
        assert_eq!(person_of("user:ada"), "ada");
        assert_eq!(person_of("pat:7 of user:ada"), "ada");
        assert_eq!(person_of("admin"), "admin");
        assert_eq!(person_of("user:sam o'neil"), "sam-o-neil");
        assert_eq!(person_of("user:"), "admin");
        assert_eq!(person_of("user:.."), "admin");
    }

    #[test]
    fn w27_r01_revocations_recorded_with_when_why_and_who() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let store = Store::in_memory()?;
            let pki = crate::pki::Pki::open_scratch(&dir.path().join("pki"))?;
            let (a1, a2, b) = (cert(&pki, "fedora-2")?, cert(&pki, "fedora-2")?, cert(&pki, "mac-1")?);
            for c in [&a1, &a2] {
                record(&store, "machine", "fedora-2", c).await?;
            }
            record(&store, "machine", "mac-1", &b).await?;
            let keys = revoke(&store, Target::Subject("fedora-2".into()), "runner forgotten", "ada", 1_790_000_000).await?;
            let (fa1, fa2, fb) = (crate::pki::fingerprints(&a1)?, crate::pki::fingerprints(&a2)?, crate::pki::fingerprints(&b)?);
            let mut want = vec![fa1.key.clone(), fa2.key.clone()];
            want.sort();
            assert_eq!(keys, want);
            let stored = revoked_keys(&store).await?;
            assert_eq!(stored.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(), want, "mac-1's key isn't revoked");
            assert!(stored.iter().all(|(_, why)| why == "revoked at 2026-09-21T14:13:20Z (runner forgotten, by ada)"), "{stored:?}");
            let revs = revocations(&store).await?;
            assert_eq!(revs.len(), 2);
            assert!(revs.iter().all(|r| r.at == 1_790_000_000 && r.reason == "runner forgotten" && r.by == "ada"));
            // A later revocation of a revoked key doesn't change when it was revoked.
            revoke(&store, Target::Subject("fedora-2".into()), "key lost", "sam", 1_790_000_050).await?;
            assert!(revoked_keys(&store).await?.iter().all(|(_, why)| why.contains("runner forgotten")));
            // By serial: its key comes from the record.
            revoke(&store, Target::Serial(fb.serial.to_uppercase()), "key lost", "sam", 1_790_000_100).await?;
            assert!(revoked_keys(&store).await?.iter().any(|(k, why)| *k == fb.key && why.contains("key lost, by sam")));
            // A subject with nothing recorded revokes nothing.
            assert!(revoke(&store, Target::Subject("nobody".into()), "x", "ada", 0).await?.is_empty());
            Ok(())
        })
    }

    /// W27-R01: the server and CD sign as themselves, with their own keys ([`sign_own`]): a
    /// signature verifies to kiln's root as kiln://<org>/server, and CD's as kiln://<org>/server/cd,
    /// over that message alone; nothing else signs as them.
    #[test]
    fn w27_r01_the_server_and_cd_sign_as_themselves() -> anyhow::Result<()> {
        use kiln_ci::identity::chain::verify_signed;
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let store = Store::in_memory()?;
            let pki = crate::pki::Pki::open_scratch(&dir.path().join("pki"))?;
            own_identities(&store, &pki).await?;
            let (now, revoked) = (crate::util::now_unix(), revocations(&store).await?);
            for (kind, actor) in [("server", Actor::Server), ("cd", Actor::Cd)] {
                let (signature, certificate) = sign_own(&pki, kind, b"train 7 landed 4c1e2a")?;
                let v = verify_signed(&[&certificate], &pki.ca_der, &revoked, now, b"train 7 landed 4c1e2a", &signature)?;
                assert_eq!(v.identity, Identity::new(pki.organization(), actor.clone()));
                assert_eq!(v.identity.uri()?, Identity::new(pki.organization(), actor).uri()?);
                assert!(verify_signed(&[&certificate], &pki.ca_der, &revoked, now, b"train 8 landed 7d0e1f", &signature).is_err(), "over that message alone");
            }
            assert!(sign_own(&pki, "runner", b"x").is_err(), "the server and CD alone");
            Ok(())
        })
    }

    /// W27-R03: what kiln commits is signed as kiln. A commit CD makes in a hosted repository (a
    /// release) carries a gpgsig, git's x509 form, that verifies to kiln's root as CD over the commit
    /// as git keeps it; the server's signature over the same commit verifies as the server.
    #[test]
    fn w27_r03_kilns_own_commits_sign_as_kiln() -> anyhow::Result<()> {
        use crate::deploy::host::{Author, Change, Committed, Hosted};
        use kiln_ci::identity::gitsig;
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let store = Store::in_memory()?;
            let pki = std::sync::Arc::new(crate::pki::Pki::open_scratch(&dir.path().join("pki"))?);
            own_identities(&store, &pki).await?;
            let (now, revoked) = (crate::util::now_unix(), revocations(&store).await?);
            let hosted = Hosted::new(&dir.path().join("hosted")).signing_as(std::sync::Arc::clone(&pki), "cd");
            let change = Change { path: "app.yaml".into(), content: Some(b"image: kiln:4c1e2a\n".to_vec()) };
            let made = hosted.commit("kiln/releases", "main", None, &[change], "release 7", &Author::default()).map_err(|e| anyhow::anyhow!("{e}"))?;
            let Committed::New(sha) = made else { anyhow::bail!("nothing was committed") };
            let out = std::process::Command::new("git").arg("-C").arg(hosted.path("kiln/releases")?).args(["cat-file", "commit", &sha]).output()?;
            anyhow::ensure!(out.status.success(), "git cat-file: {}", String::from_utf8_lossy(&out.stderr));
            let sig = gitsig::signature_of(&out.stdout).ok_or_else(|| anyhow::anyhow!("CD's commit isn't signed"))?;
            let v = gitsig::verify(&gitsig::payload(&out.stdout), &sig, &pki.ca_der, &revoked, now)?;
            assert_eq!(v.identity, Identity::new(pki.organization(), Actor::Cd));
            assert_eq!(hosted.head("kiln/releases", "main")?.as_deref(), Some(sha.as_str()), "the branch holds the signed commit");
            // The server signs the same commit as itself.
            let unsigned = gitsig::payload(&out.stdout);
            let by_server = signed_commit(&unsigned, |m| sign_own(&pki, "server", m))?;
            let sig = gitsig::signature_of(&by_server).ok_or_else(|| anyhow::anyhow!("not signed"))?;
            let v = gitsig::verify(&gitsig::payload(&by_server), &sig, &pki.ca_der, &revoked, now)?;
            assert_eq!(v.identity, Identity::new(pki.organization(), Actor::Server));
            Ok(())
        })
    }

    /// W27-R05, R06: a leg's record verifies through kiln's records under the server's delegation
    /// of the leg. Under a delegation kiln has no record of, another leg's, one signed by anyone but
    /// the server (CD here, over the very same words), or none, it's refused, saying why.
    #[test]
    fn w27_r05_a_legs_records_verify_under_the_servers_delegation() -> anyhow::Result<()> {
        use kiln_ci::attest::leg;
        use kiln_ci::identity::statement;
        use rcgen::SigningKey as _;
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let store = Store::in_memory()?;
            let pki = crate::pki::Pki::open_scratch(&dir.path().join("pki"))?;
            own_identities(&store, &pki).await?;
            let (org, now) = (pki.organization(), crate::util::now_unix());
            let server = Identity::new(org.clone(), Actor::Server).uri()?;
            let leg_of = |attempt| Identity::new(org.clone(), Actor::Leg { enrolled_by: "ada".into(), machine: "fedora-2".into(), instance: "01a174ed".into(), run: 812, attempt, leg: "e2e".into() });
            // The leg's key, certified as attempt 1 of leg e2e, at commit 4c1e2a.
            const COMMIT: &str = "4c1e2a90d1f3b5a7c9e1f3a5b7c9d1e3f5a7b9c1";
            let facts = [(kiln_ci::identity::chain::fulcio::BUILD_SIGNER_URI, "https://kiln.home/hyper-light/kiln/.kiln/ci.yml@refs/heads/main"), (kiln_ci::identity::chain::fulcio::SOURCE_REPOSITORY_DIGEST, COMMIT)];
            let key = rcgen::KeyPair::generate()?;
            let leaf = crate::pki::der_of(&pki.issue_identity(&crate::pki::make_csr_with_key("kiln-identity", &key.serialize_pem())?, &leg_of(1), &facts, time::Duration::hours(1))?)?;
            // A delegation of the leg `to`, signed as `kind`: its digest and bundle.
            let delegation = |to: &Identity, kind: &str| -> anyhow::Result<(String, serde_json::Value)> {
                let payload = statement::payload(&leg::delegation(&server, &to.uri()?, Some(COMMIT), None, now + 3600))?;
                Ok((statement::digest(statement::PAYLOAD_DELEGATION, &payload), sign_as(&pki, kind, statement::PAYLOAD_DELEGATION, &payload)?))
            };
            let (kilns, by_kiln) = delegation(&leg_of(1), "server")?;
            let (same, by_cd) = delegation(&leg_of(1), "cd")?;
            let (attempt_2s, for_attempt_2) = delegation(&leg_of(2), "server")?;
            assert_eq!(same, kilns, "a delegation's digest is its words', whoever signs them");
            // The leg's results, under `under`, signed with its key.
            let results = |under: Option<&str>| -> anyhow::Result<serde_json::Value> {
                let mut st = leg::statement(&leg::Results::default());
                st.under = under.map(str::to_owned);
                let payload = statement::payload(&st)?;
                let sig = key.sign(&statement::to_sign(leg::PAYLOAD_RESULTS, &payload))?;
                Ok(statement::bundle(leg::PAYLOAD_RESULTS, &payload, &sig, &leaf))
            };
            // Checked as kiln takes it now, kiln's records holding `records` (each taken a second earlier).
            let check = |bundle: &serde_json::Value, records: &[(&str, &serde_json::Value)]| {
                statement::verify_under(bundle, &pki.ca_der, &[], now, |d| records.iter().find(|(k, _)| *k == d).map(|(_, b)| ((*b).clone(), now - 1)))
            };
            let u = check(&results(Some(&kilns))?, &[(&kilns, &by_kiln)])?;
            assert_eq!((leg::under_kilns_delegation(&u, &server), u.through.first().map(|d| d.custodian.as_str())), (Ok(()), Some(server.as_str())));
            // CD's signature over the same delegation, where kiln's should be: the link holds, but it isn't kiln's server's.
            let forged = check(&results(Some(&kilns))?, &[(&kilns, &by_cd)])?;
            assert!(leg::under_kilns_delegation(&forged, &server).is_err_and(|e| e.contains("not by kiln's server")), "{:?}", leg::under_kilns_delegation(&forged, &server));
            // A delegation kiln has no record of.
            assert!(check(&results(Some(&kilns))?, &[]).is_err_and(|e| e.to_string().contains("kiln has no record of it")));
            // Another leg's (attempt 2's) delegation.
            assert!(check(&results(Some(&attempt_2s))?, &[(&attempt_2s, &for_attempt_2)]).is_err_and(|e| e.to_string().contains("it delegates to")));
            // None at all.
            let none = check(&results(None)?, &[(&kilns, &by_kiln)])?;
            assert!(leg::under_kilns_delegation(&none, &server).is_err_and(|e| e.contains("acts under no delegation")));
            Ok(())
        })
    }

    /// Goal 9, plan 01a1a87b2cec step 3: a runner process's identity is certified on the compute pool, its
    /// certificate fingerprinted there, and recorded with those fingerprints: the certificate is the identity's,
    /// for the CSR's key, and its row in `identities` says what the certificate says. Its shard is the hub's
    /// loop's, which waited through the CSR's check and the CA's signature for every ask. And `issue` makes no
    /// certificate of its own: `certify`'s alone.
    #[test]
    fn g9_s3_an_identity_is_certified_off_the_shard_and_recorded_as_made() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let store = Store::in_memory()?;
            let pki = Arc::new(crate::pki::Pki::open_scratch(&dir.path().join("pki"))?);
            let key = crate::pki::new_key_pem()?;
            let csr = crate::pki::make_csr_with_key("kiln-identity", &key)?;
            let identity = Identity::new(pki.organization(), Actor::Runner { enrolled_by: "admin".into(), machine: "box".into(), instance: "main".into() });
            let uri = identity.uri().map_err(|e| anyhow::anyhow!("{e}"))?;
            let (pem, made) = certify(&pki, &csr, &identity, &[], time::Duration::hours(RUNNER_HOURS)).await?;
            anyhow::ensure!(made == crate::pki::fingerprints(&pem)?, "its fingerprints are its certificate's");
            anyhow::ensure!(pki.issued(&crate::pki::der_of(&pem)?), "the CA's");
            anyhow::ensure!(made.key == crate::pki::fingerprints(&pki.issue_identity(&csr, &identity, &[], time::Duration::hours(1))?)?.key, "for the CSR's key");
            record_fingerprinted(&store, "runner", &uri, &pem, made.clone()).await?;
            let row: (String, String, String, i64, i64, String) = store
                .call(|c| Ok(c.query_row("SELECT serial, subject, key_sha256, not_before, not_after, cert_pem FROM identities WHERE kind = 'runner'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?))
                .await?;
            anyhow::ensure!(row == (made.serial, uri, made.key, made.not_before, made.not_after, pem), "{row:?}");
            let code: String = include_str!("identities.rs").split("\n#[cfg(test)]\nmod tests {").next().unwrap_or_default().lines().map(|l| l.split("//").next().unwrap_or_default()).collect::<Vec<_>>().join("\n");
            let issue = code.split("async fn issue(").nth(1).and_then(|rest| rest.split("\nasync fn certify(").next()).unwrap_or_default();
            anyhow::ensure!(!issue.is_empty() && !issue.contains("issue_identity(") && !issue.contains("fingerprints("), "issue makes or reads a certificate on its caller's shard");
            Ok(())
        })
    }

    /// Goal 9, plan 01a1a87b2cec step 3: the revocations read again after one was added are kept from then on, and the list
    /// kept before is let go of by the store, off the shard that read the new one: only its other holders keep it.
    #[test]
    fn g9_s3_the_revocations_kept_before_are_let_go_of_off_the_shard() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let store = Store::in_memory()?;
            let first = revoked_now(&store).await?;
            revoke(&store, Target::Key("ab".repeat(32)), "a test's", "kiln", 1).await?;
            let second = revoked_now(&store).await?;
            anyhow::ensure!(second.list.len() == first.list.len() + 1, "the one added is in the list read again");
            anyhow::ensure!(store.revoked_kept().is_some_and(|k| Arc::ptr_eq(&k, &second)), "kept from then on");
            for _ in 0..500 {
                if Arc::strong_count(&first) == 1 {
                    return Ok(());
                }
                crate::rt::sleep(std::time::Duration::from_millis(10)).await;
            }
            anyhow::bail!("the store still holds the list it kept before: {} holders", Arc::strong_count(&first))
        })
    }

    /// The DB query audit (2026-11-06): a session's identities are read by the agent session and epoch the database
    /// reads in each one's subject, as `Identity::parse` reads them, never by reading every agent's: every epoch's,
    /// whoever the person; at an epoch, the newest naming the runner process holding its key; the newest epoch's
    /// holder; the one issued last. A session is its id, the letters' case and all, whatever it's called (an
    /// organization or a person called `agent`, a session called `epoch`).
    #[test]
    fn dbq_a_sessions_identities_are_read_by_its_session() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let dir = tempfile::tempdir()?;
            let store = Store::in_memory()?;
            let pki = crate::pki::Pki::open_scratch(&dir.path().join("pki"))?;
            let id = |org: &str, person: &str, session: &str, epoch: u64, held: bool| {
                let at = format!("kiln://{org}/person/{person}/agent/{session}/epoch/{epoch}");
                if held { format!("{at}/machine/m/instance/i{epoch}") } else { at }
            };
            let s1 = |epoch: u64, held: bool| id("acme", "ada", "s1", epoch, held);
            let recorded = [
                s1(0, false),
                s1(0, true),
                s1(1, true),
                s1(10, false),
                s1(10, true),
                id("acme", "bob", "s1", 2, true),
                id("acme", "ada", "S1", 3, true),
                id("acme", "ada", "s11", 4, true),
                id("agent", "epoch", "x1", 0, true),
                id("acme", "agent", "epoch", 5, true),
            ];
            for subject in &recorded {
                record(&store, "agent", subject, &cert(&pki, "kiln-identity")?).await?;
            }
            record(&store, "runner", "kiln://acme/person/ada/machine/m/instance/i0", &cert(&pki, "kiln-identity")?).await?;
            // Each identity's session and epoch are what Identity::parse reads in its subject; a runner's has none.
            let read: Vec<(String, String, Option<String>, Option<i64>)> =
                store.call(|c| Ok(c.prepare("SELECT kind, subject, session, epoch FROM identities")?.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<Vec<_>, _>>()?)).await?;
            assert_eq!(read.len(), recorded.len() + 1);
            for (kind, subject, session, epoch) in &read {
                let parsed = Identity::parse(subject).ok().filter(|_| kind == "agent").and_then(|i| match i.actor {
                    Actor::Agent { agent, epoch, .. } => Some((agent, i64::try_from(epoch).unwrap_or(i64::MAX))),
                    _ => None,
                });
                assert_eq!(session.clone().zip(*epoch), parsed, "{subject}");
            }
            let mut epochs = epochs_of(&store, "s1").await?;
            epochs.sort();
            let mut want = vec![(s1(0, false), 0), (s1(0, true), 0), (s1(1, true), 1), (s1(10, false), 10), (s1(10, true), 10), (id("acme", "bob", "s1", 2, true), 2)];
            want.sort();
            assert_eq!(epochs, want, "every epoch's, whoever the person");
            assert_eq!(holder_at(&store, "s1", 0).await?, Some(s1(0, true)), "the one naming its holder");
            assert_eq!(holder_at(&store, "s1", 10).await?, Some(s1(10, true)));
            assert_eq!(holder_at(&store, "s1", 3).await?, None, "S1's isn't s1's");
            assert_eq!(holder_at(&store, "S1", 3).await?, Some(id("acme", "ada", "S1", 3, true)));
            assert_eq!(holder_at(&store, "x1", 0).await?, Some(id("agent", "epoch", "x1", 0, true)), "an organization called agent, a person called epoch");
            assert_eq!(holder_at(&store, "epoch", 5).await?, Some(id("acme", "agent", "epoch", 5, true)), "a person called agent, a session called epoch");
            assert_eq!(newest_holder(&store, "s1").await?, Some((10, s1(10, true))));
            assert_eq!(newest_holder(&store, "s11").await?, Some((4, id("acme", "ada", "s11", 4, true))));
            assert_eq!(agent_uri(&store, "s1").await?, Some(id("acme", "bob", "s1", 2, true)), "the one issued last");
            assert_eq!(agent_uri(&store, "S1").await?, Some(id("acme", "ada", "S1", 3, true)));
            for nobody in ["agent", "person", "machine", "%", "s_1", "", "s1/epoch/1"] {
                assert!(epochs_of(&store, nobody).await?.is_empty() && agent_uri(&store, nobody).await?.is_none() && newest_holder(&store, nobody).await?.is_none(), "{nobody:?}");
            }
            for sql in [EPOCHS, AT_EPOCH, NEWEST, LAST_ISSUED] {
                let plan: Vec<String> = store
                    .call(move |c| {
                        let mut q = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
                        let n = q.parameter_count();
                        let args: [rusqlite::types::Value; 2] = [rusqlite::types::Value::Text("s1".into()), rusqlite::types::Value::Integer(1)];
                        let plan = q.query_map(rusqlite::params_from_iter(args.iter().take(n)), |r| r.get(3))?.collect::<Result<Vec<String>, _>>()?;
                        Ok(plan)
                    })
                    .await?;
                assert!(plan.iter().any(|p| p.contains("identities_by_session")) && !plan.iter().any(|p| p.contains("SCAN identities")), "{sql}: {plan:?}");
                // Prepared once, whatever session is bound next: none of its values is one SQLite plans by.
                let again = store
                    .call(move |c| {
                        let mut q = c.prepare(sql)?;
                        let n = q.parameter_count();
                        for s in ["s1", "s2"] {
                            let args: [rusqlite::types::Value; 2] = [rusqlite::types::Value::Text(s.into()), rusqlite::types::Value::Integer(1)];
                            let mut rows = q.query(rusqlite::params_from_iter(args.iter().take(n)))?;
                            while rows.next()?.is_some() {}
                        }
                        Ok(q.get_status(rusqlite::StatementStatus::RePrepare))
                    })
                    .await?;
                assert_eq!(again, 0, "{sql}");
            }
            Ok(())
        })
    }
}
