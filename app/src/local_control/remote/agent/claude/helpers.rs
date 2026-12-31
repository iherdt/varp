//! How many agents a Claude Code session has at work for it right now.
//!
//! A session can start agents of its own and hand them work. Claude Code keeps what they do
//! beside the session's file, in a folder of the same name:
//!
//! - `subagents/agent-<id>.meta.json` and `agent-<id>.jsonl` for every agent the session
//!   started. The first one gets `"finished": true` when the agent has ended.
//! - `subagents/workflows/<run>/journal.jsonl` for every workflow: a row `started` for each
//!   of its agents and a row `result` when one has answered. When the run is over, Claude Code
//!   writes `workflows/<run>.json`.
//!
//! Nothing is counted that the session's process did not start itself: what an earlier process
//! left unfinished is over. An agent that has written nothing for [`QUIET_MOST`] is not counted
//! either, since nobody can say that it still works.

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

/// An agent writes with every step it takes, and no step of it takes longer than this.
const QUIET_MOST: Duration = Duration::from_secs(15 * 60);

/// A journal is read up to this size: a run with thousands of agents is told by its newest part.
const JOURNAL_MOST: u64 = 4 * 1024 * 1024;

fn changed(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// Whether it changed since the session's process began and not too long ago.
fn fresh(changed: Option<SystemTime>, since: SystemTime, now: SystemTime) -> bool {
    changed.is_some_and(|changed| {
        changed >= since && now.duration_since(changed).unwrap_or_default() <= QUIET_MOST
    })
}

/// The agents of the session with the file `file` (`<id>.jsonl`) that are at work. `since`: when
/// the session's process began, in milliseconds since 1970 (0 when not known: then nothing is
/// counted). `None` when the session has started none, ever.
pub(super) fn working(file: &Path, since: u64, now: SystemTime) -> Option<u32> {
    if since == 0 {
        return None;
    }
    let since = UNIX_EPOCH + Duration::from_millis(since);
    let folder = file.with_extension("");
    let agents = folder.join("subagents");
    let entries = std::fs::read_dir(&agents).ok()?;
    let mut count = 0u32;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(agent) = name.strip_suffix(".meta.json") else {
            continue;
        };
        // What the agent wrote last says whether it is still there; its record alone is written
        // when it begins and when it ends.
        let wrote = changed(&agents.join(format!("{agent}.jsonl"))).or_else(|| changed(&path));
        if !fresh(wrote, since, now) {
            continue;
        }
        let Some(meta) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        else {
            continue;
        };
        if meta["finished"] == true || meta["inWorkflowRun"] == true {
            continue;
        }
        count += 1;
    }
    let runs = std::fs::read_dir(agents.join("workflows"))
        .into_iter()
        .flatten()
        .flatten();
    for run in runs {
        let run = run.path();
        let Some(name) = run.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        // The run has ended.
        if folder
            .join("workflows")
            .join(format!("{name}.json"))
            .exists()
        {
            continue;
        }
        let journal = run.join("journal.jsonl");
        if !fresh(newest_in(&run), since, now) {
            continue;
        }
        count += under_way(&journal);
    }
    Some(count)
}

/// When something in a run's folder last changed: its agents write there.
fn newest_in(run: &Path) -> Option<SystemTime> {
    std::fs::read_dir(run)
        .ok()?
        .flatten()
        .filter_map(|entry| entry.metadata().ok()?.modified().ok())
        .max()
}

/// The agents a journal says were started and have not answered.
fn under_way(journal: &Path) -> u32 {
    use std::io::{Read as _, Seek as _, SeekFrom};

    let Ok(mut file) = std::fs::File::open(journal) else {
        return 0;
    };
    let length = file.metadata().map_or(0, |meta| meta.len());
    if length > JOURNAL_MOST && file.seek(SeekFrom::Start(length - JOURNAL_MOST)).is_err() {
        return 0;
    }
    let mut text = Vec::new();
    if file.read_to_end(&mut text).is_err() {
        return 0;
    }
    let mut started = HashSet::new();
    for line in text.split(|byte| *byte == b'\n') {
        let Ok(row) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let Some(agent) = row["agentId"].as_str() else {
            continue;
        };
        match row["type"].as_str() {
            Some("started") => {
                started.insert(agent.to_owned());
            }
            Some(_) => {
                started.remove(agent);
            }
            None => {}
        }
    }
    u32::try_from(started.len()).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session's folder with what its agents left, all written just now.
    struct Kept {
        home: tempfile::TempDir,
    }

    impl Kept {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(home.path().join("fern/subagents/workflows")).unwrap();
            std::fs::create_dir_all(home.path().join("fern/workflows")).unwrap();
            Self { home }
        }

        fn file(&self) -> std::path::PathBuf {
            self.home.path().join("fern.jsonl")
        }

        fn agent(&self, id: &str, meta: &str) {
            let agents = self.home.path().join("fern/subagents");
            std::fs::write(agents.join(format!("agent-{id}.meta.json")), meta).unwrap();
            std::fs::write(agents.join(format!("agent-{id}.jsonl")), "{}\n").unwrap();
        }

        fn run(&self, name: &str, journal: &str) {
            let run = self.home.path().join("fern/subagents/workflows").join(name);
            std::fs::create_dir_all(&run).unwrap();
            std::fs::write(run.join("journal.jsonl"), journal).unwrap();
        }

        fn ended(&self, name: &str) {
            let record = self
                .home
                .path()
                .join("fern/workflows")
                .join(format!("{name}.json"));
            std::fs::write(record, r#"{"status":"completed"}"#).unwrap();
        }
    }

    fn millis(time: SystemTime) -> u64 {
        time.duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
    }

    const MINUTE: Duration = Duration::from_secs(60);

    #[test]
    fn agents_that_have_not_finished_are_counted() {
        let kept = Kept::new();
        kept.agent(
            "a1",
            r#"{"agentType":"general-purpose","requestShape":"background"}"#,
        );
        kept.agent("a2", r#"{"agentType":"Explore","finished":true}"#);
        kept.agent("a3", r#"{"agentType":"fork","finished":false}"#);
        let now = SystemTime::now();
        assert_eq!(working(&kept.file(), millis(now - MINUTE), now), Some(2));
    }

    #[test]
    fn what_an_earlier_process_left_is_over() {
        let kept = Kept::new();
        kept.agent("a1", r#"{"agentType":"general-purpose"}"#);
        let now = SystemTime::now();
        // The session's process began after the agent last wrote.
        assert_eq!(
            working(&kept.file(), millis(now + MINUTE), now + 2 * MINUTE),
            Some(0)
        );
        // And a start that is not known counts nothing.
        assert_eq!(working(&kept.file(), 0, now), None);
    }

    #[test]
    fn an_agent_that_has_been_quiet_for_long_is_not_counted() {
        let kept = Kept::new();
        kept.agent("a1", r#"{"agentType":"general-purpose"}"#);
        let now = SystemTime::now();
        let since = millis(now - MINUTE);
        assert_eq!(
            working(&kept.file(), since, now + QUIET_MOST - MINUTE),
            Some(1)
        );
        assert_eq!(
            working(&kept.file(), since, now + QUIET_MOST + MINUTE),
            Some(0)
        );
    }

    #[test]
    fn a_workflow_counts_those_that_have_not_answered() {
        let kept = Kept::new();
        // Its agents carry no mark of their own: the journal says who is done.
        kept.agent(
            "w0",
            r#"{"agentType":"workflow-subagent","inWorkflowRun":true}"#,
        );
        kept.run(
            "wf_maple",
            concat!(
                "{\"type\":\"launched\",\"inputSha256\":\"00\"}\n",
                "{\"type\":\"started\",\"agentId\":\"a1\",\"label\":\"one\"}\n",
                "{\"type\":\"started\",\"agentId\":\"a2\",\"label\":\"two\"}\n",
                "{\"type\":\"started\",\"agentId\":\"a3\",\"label\":\"three\"}\n",
                "{\"type\":\"result\",\"agentId\":\"a2\",\"result\":\"done\"}\n",
                "not a row\n",
            ),
        );
        kept.run(
            "wf_ash",
            "{\"type\":\"started\",\"agentId\":\"b1\"}\n{\"type\":\"started\",\"agentId\":\"b2\"}\n",
        );
        kept.ended("wf_ash");
        let now = SystemTime::now();
        assert_eq!(working(&kept.file(), millis(now - MINUTE), now), Some(2));
    }

    #[test]
    fn a_session_that_never_started_one_says_nothing() {
        let home = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        assert_eq!(
            working(&home.path().join("pine.jsonl"), millis(now - MINUTE), now),
            None
        );
    }
}
