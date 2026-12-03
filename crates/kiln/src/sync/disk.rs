//! Where a machine's sync groups are kept: one hyper-log file, one group of it for each synced repo
//! (the server) or copy (a runner), so that one flush makes every group's writes durable.

use std::path::Path;

use hyper_block::buf::Alignment;
use hyper_block::file::{CachingRequest, DeviceFile};
use hyper_log::{Config, Facts, Log};

pub use hyper_durable::GroupStore;
pub use hyper_log::{QuarantineRecovery, QuarantinedGroup};

/// A machine's sync log.
pub type SyncLog = Log<DeviceFile>;
/// One group's part of it.
pub type Store = GroupStore<DeviceFile>;

/// The log's id, the same in every kiln's file.
const LOG_ID: u128 = u128::from_be_bytes(*b"kiln-repo-sync-1");
/// The block the file is written in.
pub(crate) const BLOCK: usize = 4096;
/// Groups one log holds at most: repos on the server, copies on a runner.
pub const GROUPS: usize = 32;
/// Bytes the file may take (it grows as it is used).
pub(crate) const DISK: u64 = 2 << 30;
/// Entries between a group's checkpoints the log is laid out for.
pub(crate) const CADENCE_ENTRIES: u64 = 2048;
/// Uncommitted entry and byte headroom past cadence.
pub(crate) const UNCOMMITTED_ENTRIES: u64 = 512;
pub(crate) const UNCOMMITTED_BYTES: u64 = 4 << 20;
/// Recent entries the log keeps in memory, shared evenly by its groups: one append a group (goal 11, plan
/// 01a1a87b2e56 step 5), 8 MiB, as it was. A replica keeps past its share whatever it has yet to apply and
/// whatever a copy in step has yet to acknowledge (hyper-durable's `Replica::keep`, through
/// `LogStore::keep_after`), so the share serves only a copy out of step, one that dropped and probes or one the
/// apply point has passed: its next append, at most [`super::group::APPEND`], comes from memory, and one further
/// behind takes an append's entries from the file at a time.
pub(crate) const CACHE_BYTES: u64 = GROUPS as u64 * super::group::APPEND;

/// What the log is laid out by. Every value is fixed: a log reopens with the facts it was made with.
fn config(align: Alignment) -> anyhow::Result<Config> {
    Config::derive(&Facts {
        align,
        sealed: false,
        // A step is at most `STEP_CHANGES` changes; one with long paths stays under this.
        largest_entry: 1 << 20,
        disk_bytes: DISK,
        max_groups: GROUPS,
        // An owner compacts a group well within this ([`due`]).
        cadence_entries: CADENCE_ENTRIES,
        cadence_bytes: CADENCE_BYTES,
        uncommitted_entries: UNCOMMITTED_ENTRIES,
        uncommitted_bytes: UNCOMMITTED_BYTES,
        cache_bytes: CACHE_BYTES,
    })
    .map_err(|e| anyhow::anyhow!("the sync log's settings: {e:?}"))
}

/// Opens the log at `path` with per-group inner-CRC quarantine, or makes it there.
pub fn open(path: &Path) -> anyhow::Result<(SyncLog, QuarantineRecovery)> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let fresh = std::fs::metadata(path).map_or(true, |m| m.len() == 0);
    let align = Alignment::new(BLOCK).map_err(|e| anyhow::anyhow!("{e:?}"))?;
    let file = DeviceFile::open(path, true, CachingRequest::PreferDirect, align).map_err(|e| anyhow::anyhow!("{}: {e:?}", path.display()))?;
    let config = config(file.layout_block())?;
    if fresh {
        let log = Log::create(file, config, LOG_ID).map_err(|e| anyhow::anyhow!("making the sync log at {}: {e:?}", path.display()))?;
        Ok((log, QuarantineRecovery::default()))
    } else {
        let (log, qr) = Log::open_quarantining(file, config, LOG_ID).map_err(|e| anyhow::anyhow!("opening the sync log at {}: {e:?}", path.display()))?;
        if qr.transient_reads > 0 || !qr.quarantined.is_empty() || !qr.recovery.damaged.is_empty() || !qr.recovery.restored.is_empty() {
            tracing::warn!(
                path = %path.display(),
                frames = qr.recovery.frames,
                transient_reads = qr.transient_reads,
                quarantined = ?qr.quarantined,
                damaged = ?qr.recovery.damaged,
                restored = ?qr.recovery.restored,
                "sync log opened with recovery/quarantine findings"
            );
        }
        Ok((log, qr))
    }
}

/// Group `id` of `log`, its records as the log holds them.
pub fn claim(log: &SyncLog, id: u128) -> anyhow::Result<Store> {
    GroupStore::claim(log, id).map_err(|e| anyhow::anyhow!("group {id} of the sync log: {e:?}"))
}

/// Removes group `id`'s records from `log`.
pub fn remove(log: &SyncLog, id: u128) -> anyhow::Result<()> {
    GroupStore::remove(log, id).map_err(|e| anyhow::anyhow!("removing group {id} of the sync log: {e:?}"))
}

/// Bytes of entries between a group's checkpoints the log is laid out for: it retains two of these
/// and what is uncommitted, and refuses a group's writes past that until the group compacts.
pub(crate) const CADENCE_BYTES: u64 = 16 << 20;
/// Entries and bytes a compaction leaves for copies a little behind, at the most: whatever is
/// kept stays within the log's room, so a compaction always frees some.
const KEEP_ENTRIES: u64 = 256;
const KEEP_BYTES: u64 = 2 << 20;

/// Whether a group's log is due to be compacted: by the thesis's rule weighed against its last
/// image, at the latest once it holds half of what the log retains for a group, and at once when
/// it is stalled for room.
pub fn due<L: hyper_durable::LogStore, M: hyper_durable::StateMachine, B: hyper_durable::Budget>(r: &hyper_durable::Replica<L, M, B>, since: u64) -> bool {
    r.is_stalled()
        || r.compaction_due(hyper_durable::Compaction { expansion: 4 })
        || r.applied().index.saturating_sub(since) >= CADENCE_ENTRIES / 2
        || r.compactable_bytes() >= CADENCE_BYTES / 2
}

/// How many applied entries a compaction keeps for copies a little behind (`since`: where the log
/// was last compacted to): as many as fit [`KEEP_BYTES`] at the entries' mean size, none when the
/// group is stalled for room, then they take an image.
pub fn keep<L: hyper_durable::LogStore, M: hyper_durable::StateMachine, B: hyper_durable::Budget>(r: &hyper_durable::Replica<L, M, B>, since: u64) -> u64 {
    if r.is_stalled() {
        return 0;
    }
    let entries = r.applied().index.saturating_sub(since).max(1);
    let mean = (r.compactable_bytes() / entries).max(1);
    (KEEP_BYTES / mean).min(KEEP_ENTRIES)
}

/// Test helper: corrupts the inner `entry_crc` of one `Owned::Entries` record belonging to
/// `target_group` inside a real `hyper-log` file while recomputing the outer `FrameHeader` CRC
/// cleanly. Default `Log::open` fails closed on the resulting file; `Log::open_quarantining`
/// isolates `target_group` and preserves sibling groups intact.
#[cfg(test)]
pub(crate) fn corrupt_group_inner_crc(path: &Path, target_group: u128) -> anyhow::Result<()> {
    let mut bytes = std::fs::read(path)?;
    let mut patched = 0usize;
    let mut off = 0usize;
    while off + hyper_log::format::FRAME_HEADER_LEN <= bytes.len() {
        let Some(hdr) = bytes.get(off..).and_then(hyper_log::format::FrameHeader::decode) else {
            off += BLOCK;
            continue;
        };
        let Some(frame_len) = hdr.frame_len() else {
            off += BLOCK;
            continue;
        };
        let payload_start = off + hyper_log::format::FRAME_HEADER_LEN;
        let payload_end = payload_start + hdr.payload_len as usize;
        if payload_end > bytes.len() || off + frame_len > bytes.len() {
            off += BLOCK;
            continue;
        }
        let frame_meta = hyper_log::format::Frame {
            log: hdr.log,
            incarnation: hdr.incarnation,
            nonce: hdr.nonce,
            sequence: hdr.sequence,
            tail: hdr.tail,
            records: hdr.records,
            sealed: hdr.sealed,
        };
        let valid_outer = bytes
            .get(payload_start..payload_end)
            .zip(bytes.get(off..payload_start))
            .is_some_and(|(payload, header)| {
                frame_meta
                    .header(payload)
                    .is_some_and(|expected| expected.as_slice() == header)
            });
        if !valid_outer {
            off += BLOCK;
            continue;
        }
        if let Some(decoded) = bytes
            .get(payload_start..payload_end)
            .and_then(|payload| hyper_log::format::records(payload, hdr.records))
        {
            let entry_crc_rel = decoded.iter().find_map(|rec| match rec {
                hyper_log::format::Owned::Entries { group, entries, .. }
                    if *group == target_group =>
                {
                    // Inside `ENTRY_HEADER_LEN` (16 bytes): [0..8] term, [8..12] len, [12..16] crc.
                    entries.first().map(|e| e.at + 12)
                }
                _ => None,
            });
            if let Some(rel) = entry_crc_rel {
                let crc_byte = bytes
                    .get_mut(payload_start + rel)
                    .ok_or_else(|| anyhow::anyhow!("corrupt offset out of bounds"))?;
                *crc_byte ^= 0x3c;
                let updated = bytes
                    .get(payload_start..payload_end)
                    .and_then(|payload| frame_meta.header(payload))
                    .ok_or_else(|| anyhow::anyhow!("recomputing outer frame CRC failed"))?;
                let hdr_slice = bytes
                    .get_mut(off..payload_start)
                    .ok_or_else(|| anyhow::anyhow!("frame header slice out of bounds"))?;
                hdr_slice.copy_from_slice(&updated);
                patched += 1;
            }
        }
        let step = frame_len.div_ceil(BLOCK).max(1) * BLOCK;
        off += step;
    }
    anyhow::ensure!(patched > 0, "no valid Entries frame found for group {target_group} in {}", path.display());
    std::fs::write(path, &bytes)?;
    Ok(())
}

/// Test helper: corrupts one payload byte inside the last valid `hyper-log` frame WITHOUT
/// updating the outer frame header CRC, simulating an unrecoverable damaged tail frame so
/// `Log::open_quarantining` isolates the affected group via `recovery.damaged` with empty `quarantined`.
#[cfg(test)]
pub(crate) fn corrupt_last_frame_body(path: &Path) -> anyhow::Result<()> {
    let mut bytes = std::fs::read(path)?;
    let mut best: Option<(u64, u64, usize)> = None;
    let mut off = 0usize;
    while off + hyper_log::format::FRAME_HEADER_LEN <= bytes.len() {
        let Some(hdr) = bytes.get(off..).and_then(hyper_log::format::FrameHeader::decode) else {
            off += BLOCK;
            continue;
        };
        let Some(frame_len) = hdr.frame_len() else {
            off += BLOCK;
            continue;
        };
        let payload_start = off + hyper_log::format::FRAME_HEADER_LEN;
        let payload_end = payload_start + hdr.payload_len as usize;
        if payload_end <= bytes.len() && off + frame_len <= bytes.len() && hdr.payload_len > 0 {
            let frame_meta = hyper_log::format::Frame {
                log: hdr.log,
                incarnation: hdr.incarnation,
                nonce: hdr.nonce,
                sequence: hdr.sequence,
                tail: hdr.tail,
                records: hdr.records,
                sealed: hdr.sealed,
            };
            let valid_outer = bytes
                .get(payload_start..payload_end)
                .zip(bytes.get(off..payload_start))
                .is_some_and(|(payload, header)| {
                    frame_meta
                        .header(payload)
                        .is_some_and(|expected| expected.as_slice() == header)
                });
            if valid_outer
                && best.is_none_or(|(b_inc, b_seq, _)| (hdr.incarnation, hdr.sequence) > (b_inc, b_seq))
            {
                best = Some((hdr.incarnation, hdr.sequence, payload_start));
            }
        }
        off += BLOCK;
    }
    let (_, _, idx) = best.ok_or_else(|| anyhow::anyhow!("no valid frame found in {}", path.display()))?;
    let byte = bytes
        .get_mut(idx)
        .ok_or_else(|| anyhow::anyhow!("corrupt offset out of bounds"))?;
    *byte ^= 0x5a;
    std::fs::write(path, &bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Wake, Waker};
    use std::time::{Duration, Instant};

    use hyper_durable::{Output, Replica, Unbounded};

    use super::*;
    use crate::sync::group::{self, Index, SERVER};
    use crate::sync::{Change, Step, Version};

    struct Flag(AtomicBool);
    impl Wake for Flag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// Drives `r` until `done` holds, the log's answers waking it.
    fn until(r: &mut Replica<Store, Index>, done: impl Fn(&Replica<Store, Index>) -> bool) -> anyhow::Result<()> {
        let flag = Arc::new(Flag(AtomicBool::new(false)));
        let waker = Waker::from(flag.clone());
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            flag.0.store(false, Ordering::SeqCst);
            let now = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
            group::pump(r, now, &waker, &mut Output::default(), &mut Vec::new()).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            if done(r) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        anyhow::bail!("the replica never got there")
    }

    /// The sync log keeps one append of each group's recent entries in memory: 8 MiB for its 32 groups, as it had
    /// (goal 11, plan 01a1a87b2e56 step 5).
    #[test]
    fn g11_s5_the_sync_log_keeps_one_append_a_group_in_memory() -> anyhow::Result<()> {
        let config = config(Alignment::new(BLOCK).map_err(|e| anyhow::anyhow!("{e:?}"))?)?;
        assert_eq!(config.max_groups, GROUPS);
        assert_eq!(config.group_cache, group::APPEND, "an append a group");
        assert_eq!(CACHE_BYTES, 8 << 20, "the log's cache as it was");
        Ok(())
    }

    #[test]
    fn a_group_on_the_disk_log_keeps_what_it_committed() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sync.log");
        let step =
            Step { by: "m".into(), member: 2, seq: 1, at: 1, changes: vec![Change { path: "a.txt".into(), to: Some(Version::File { hash: "ab".repeat(32), exec: false }), base: None, bundle: None }] };
        {
            let (log, _) = open(&path)?;
            let store = claim(&log, 7)?;
            let depth = hyper_durable::LogStore::depth(&store);
            let mut r = Replica::open(&group::settings(SERVER, depth)?, store, Index::open(None)?, Unbounded).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            r.campaign().map_err(|e| anyhow::anyhow!("{e:?}"))?;
            until(&mut r, Replica::is_leader)?;
            r.propose(Vec::new(), group::entry(&step)).map_err(|e| anyhow::anyhow!("{e:?}"))?;
            until(&mut r, |r| r.machine().tree.files.contains_key("a.txt"))?;
            until(&mut r, |r| r.in_flight() == 0)?;
        }
        // Reopened from the file alone (the tree kept in memory only): the log gives it back.
        let (log, _) = open(&path)?;
        let store = claim(&log, 7)?;
        let depth = hyper_durable::LogStore::depth(&store);
        let mut r = Replica::open(&group::settings(SERVER, depth)?, store, Index::open(None)?, Unbounded).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        r.campaign().map_err(|e| anyhow::anyhow!("{e:?}"))?;
        until(&mut r, |r| r.is_leader() && r.machine().tree.files.contains_key("a.txt"))?;
        assert_eq!(r.machine().tree.seqs.get(&2), Some(&1));
        Ok(())
    }

    #[test]
    fn k3_sync_disk_open_quarantining_isolates_corrupt_group() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("sync.log");
        let step = |name: &str| Step {
            by: "m".into(),
            member: 2,
            seq: 1,
            at: 1,
            changes: vec![Change { path: name.into(), to: Some(Version::File { hash: "ab".repeat(32), exec: false }), base: None, bundle: None }],
        };
        {
            let (log, _) = open(&path)?;
            for (gid, file) in [(7u128, "healthy.txt"), (9u128, "corrupt.txt")] {
                let store = claim(&log, gid)?;
                let depth = hyper_durable::LogStore::depth(&store);
                let mut r = Replica::open(&group::settings(SERVER, depth)?, store, Index::open(None)?, Unbounded).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                r.campaign().map_err(|e| anyhow::anyhow!("{e:?}"))?;
                until(&mut r, Replica::is_leader)?;
                r.propose(Vec::new(), group::entry(&step(file))).map_err(|e| anyhow::anyhow!("{e:?}"))?;
                until(&mut r, |r| r.machine().tree.files.contains_key(file))?;
                until(&mut r, |r| r.in_flight() == 0)?;
            }
        }
        corrupt_group_inner_crc(&path, 9)?;

        let (log, qr) = open(&path)?;
        assert!(qr.quarantined.iter().any(|q| q.group == 9), "group 9 must be quarantined: {:?}", qr.quarantined);
        assert!(qr.quarantined.iter().all(|q| q.group != 7), "healthy sibling group 7 must not be quarantined");
        assert!(claim(&log, 9).is_err(), "quarantined group 9 must fail closed on claim");

        let store7 = claim(&log, 7)?;
        let depth = hyper_durable::LogStore::depth(&store7);
        let mut r7 = Replica::open(&group::settings(SERVER, depth)?, store7, Index::open(None)?, Unbounded).map_err(|e| anyhow::anyhow!("{e:?}"))?;
        r7.campaign().map_err(|e| anyhow::anyhow!("{e:?}"))?;
        until(&mut r7, |r| r.is_leader() && r.machine().tree.files.contains_key("healthy.txt"))?;
        Ok(())
    }
}
