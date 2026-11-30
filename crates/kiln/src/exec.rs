//! The runner's uplink (`Up`, `Uplink`) and orphan process-group reaper (`reap_orphans`).
//!
//! Legacy CI v1 `Exec` / `FileLock` were retired with unified Kiln CI (`runner::runtime` executes
//! all CI legs).

use std::path::Path;

use crate::proto::{AgentMsg, LogChunk};

/// What the runner sends upstream; the agent's uplink buffers it across reconnects.
#[derive(Debug)]
pub enum Up {
    Msg(AgentMsg),
    Log(LogChunk),
    /// Interactive terminal traffic: never buffered across a disconnect.
    Term(AgentMsg),
    /// Repo sync, on its own lane: never buffered across a disconnect (it says it all again).
    Sync(AgentMsg),
    /// Reach links (`crate::reach`), on their own lane: never buffered across a disconnect (a link
    /// does not outlive the connection; its runs resume on the next one).
    Reach(AgentMsg),
    /// The observe group (`crate::observe`), on its own lane: never buffered across a disconnect
    /// (Raft sends again, and a write is sent again until answered).
    Observe(AgentMsg),
    /// The conversation feed (`crate::convo::feed`), on its own lane: never buffered across a
    /// disconnect (the feed goes on from what the server says it has, on the next connection).
    Convo(AgentMsg),
    /// Files read for the people viewing an agent session (`crate::harness::files`), on their own
    /// lane: never buffered across a disconnect (whoever asked has given up by then).
    File(AgentMsg),
    /// A streamed page's chunks and events (`crate::browser::stream`), on their own lane: never
    /// buffered across a disconnect (a viewer wants what's now, from the next key frame).
    Stream(AgentMsg),
    /// Connections to the machine's ports (`crate::browser::ports`), on their own lane: never
    /// buffered across a disconnect (a connection doesn't outlive it).
    Port(AgentMsg),
}

/// The runner's uplink: what its jobs, sessions, feeds and loop send the server, in order. A lock-free
/// queue (`crate::memory::queue`; goal 5, plan 01a1a59c2aae, its top goal): an async-channel's wait took
/// event-listener's `Mutex`, each sender's shard and the runner's loop taking it.
#[derive(Clone)]
pub struct Uplink(pub crate::memory::queue::Sender<Up>);

/// Messages a runner's uplink holds at the most, whatever each carries: as many as the channel it was
/// held. Past them a sender waits for room ([`Uplink::msg`], [`Uplink::log`]), or ([`Uplink::say`]) its
/// message is let go.
pub const UPLINK_PLACES: usize = 8192;

impl Uplink {
    /// A runner's uplink, and what its loop takes from it (goal 5, plan 01a1a59c2aae).
    pub fn new() -> (Uplink, crate::memory::queue::Receiver<Up>) {
        let (tx, rx) = crate::memory::queue::places(&crate::memory::owners::CHANNELS, UPLINK_PLACES);
        (Uplink(tx), rx)
    }

    pub async fn msg(&self, m: AgentMsg) {
        let _ = self.0.send(Up::Msg(m)).await;
    }

    /// A message that's only said along the way (an upgrade's progress): sent without waiting, so
    /// what's doing it never waits on the connection; dropped when the uplink is full.
    pub fn say(&self, m: AgentMsg) {
        let _ = self.0.try_send(Up::Msg(m));
    }

    pub async fn log(&self, job: &str, idx: u32, data: Vec<u8>) {
        let _ = self.0.send(Up::Log(LogChunk { job: job.to_owned(), idx, data })).await;
    }

    pub async fn note(&self, job: &str, idx: u32, text: &str) {
        self.log(job, idx, format!("\x1b[2m[kiln] {text}\x1b[0m\r\n").into_bytes()).await;
    }
}

/// Kill process groups left behind by a previous incarnation of this agent. A group is only
/// killed when its leader still carries `KILN_JOB_ID=<job>` in its environment, so a recycled pid
/// is never touched, and its parent isn't a kiln still running: another runner process of this
/// machine (an upgrade's new build beside the old one shares the work directory) runs it.
pub fn reap_orphans(work_dir: &Path) -> usize {
    let dir = work_dir.join("pgids");
    let Ok(entries) = std::fs::read_dir(&dir) else { return 0 };
    let mut killed = 0;
    for e in entries.flatten() {
        let path = e.path();
        let pgid: i32 = e.file_name().to_string_lossy().parse().unwrap_or(0);
        if u32::try_from(pgid).is_ok_and(parent_is_another_kiln) {
            continue;
        }
        let job = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(&path);
        if pgid <= 0 || job.is_empty() {
            continue;
        }
        if crate::proc::kill_orphan_group(pgid, &format!("KILN_JOB_ID={job}")) {
            killed += 1;
        }
    }
    killed
}

/// Whether process `pid` was started by a kiln that still runs, other than this process.
fn parent_is_another_kiln(pid: u32) -> bool {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
    let mut sys = System::new();
    let p = Pid::from_u32(pid);
    sys.refresh_processes_specifics(ProcessesToUpdate::Some(&[p]), false, ProcessRefreshKind::nothing());
    let Some(parent) = sys.process(p).and_then(sysinfo::Process::parent) else { return false };
    if parent.as_u32() <= 1 || parent.as_u32() == std::process::id() {
        return false;
    }
    sys.refresh_processes_specifics(ProcessesToUpdate::Some(&[parent]), false, ProcessRefreshKind::nothing());
    sys.process(parent).is_some_and(|pp| pp.name().to_string_lossy().starts_with("kiln"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Goal 5, plan 01a1a59c2aae (its top goal), the runner's side: the uplink is a lock-free queue of
    /// [`UPLINK_PLACES`] messages. Full, it's told so and a word said along the way ([`Uplink::say`]) is let
    /// go at once; jobs on every shard logging past its places while its loop takes slowly each have every
    /// chunk taken once, in the order sent; it never holds more than its places; and its loop sees its end
    /// once every sender has gone.
    #[test]
    fn g5_the_uplink_keeps_each_senders_order_within_its_places_and_ends() -> anyhow::Result<()> {
        crate::rt::block_on(async {
            let (up, rx) = Uplink::new();
            let chunk = |job: &str, idx: u32| Up::Log(LogChunk { job: job.to_owned(), idx, data: Vec::new() });
            // Its places, and not one more.
            for n in 0..UPLINK_PLACES {
                anyhow::ensure!(up.0.try_send(chunk("fill", u32::try_from(n)?)).is_ok(), "place {n} refused");
            }
            anyhow::ensure!(matches!(up.0.try_send(chunk("fill", 0)), Err(async_channel::TrySendError::Full(_))), "one past its places went in");
            up.say(AgentMsg::UpgradeLog { job: "j".into(), line: "along the way".into() });
            anyhow::ensure!(rx.len() == UPLINK_PLACES, "{} held of {UPLINK_PLACES}", rx.len());
            for n in 0..UPLINK_PLACES {
                match rx.try_recv() {
                    Ok(Up::Log(c)) if c.job == "fill" && usize::try_from(c.idx)? == n => {}
                    other => anyhow::bail!("place {n}: {other:?}"),
                }
            }
            // Jobs on every shard, past its places, a slow loop taking.
            let (senders, per) = (8usize, 2 * UPLINK_PLACES / 8 + 100);
            let mut sending = Vec::new();
            for s in 0..senders {
                let up = up.clone();
                sending.push(crate::rt::spawn_spread_joined(async move {
                    for n in 0..per {
                        up.log(&format!("job-{s}"), u32::try_from(n).unwrap_or(u32::MAX), Vec::new()).await;
                    }
                }));
            }
            drop(up);
            let (mut got, mut most, mut taken) = (vec![Vec::<u32>::new(); senders], 0usize, 0usize);
            loop {
                most = most.max(rx.len());
                let next = crate::rt::timeout(std::time::Duration::from_secs(30), rx.recv()).await.map_err(|_| anyhow::anyhow!("the uplink's end never came"))?;
                let Ok(up) = next else { break };
                let Up::Log(c) = up else { anyhow::bail!("not a job's chunk: {up:?}") };
                let s: usize = c.job.trim_start_matches("job-").parse()?;
                got.get_mut(s).ok_or_else(|| anyhow::anyhow!("no job {s}"))?.push(c.idx);
                taken += 1;
                // Slower than its senders now and then, so they wait for room.
                if taken % 1000 == 0 {
                    crate::rt::sleep(std::time::Duration::from_millis(2)).await;
                }
            }
            for t in sending {
                t.await.map_err(|_| anyhow::anyhow!("a sender ended early"))?;
            }
            for (s, theirs) in got.iter().enumerate() {
                anyhow::ensure!(theirs.iter().map(|i| usize::try_from(*i).unwrap_or(usize::MAX)).eq(0..per), "job {s}'s: {} of {per}, in order: {}", theirs.len(), theirs.windows(2).all(|w| w.first() < w.get(1)));
            }
            anyhow::ensure!(most <= UPLINK_PLACES, "it held {most}, past its {UPLINK_PLACES} places");
            Ok(())
        })
    }
}
