//! The agents a Claude Code session has started for itself: how many are at work right now,
//! and which there are.
//!
//! A session can start agents of its own and hand them work. Claude Code keeps what they do
//! beside the session's file, in a folder of the same name:
//!
//! - `subagents/agent-<id>.meta.json` and `agent-<id>.jsonl` for every agent the session
//!   started. The first one gets `"finished": true` when the agent has ended, and may say what
//!   the agent was asked to do (`description`); the second is the agent's conversation.
//! - `subagents/workflows/<run>/journal.jsonl` for every workflow: a row `started` for each
//!   of its agents and a row `result` when one has answered. The agents of a run have their
//!   files in the run's folder. When the run is over, Claude Code writes `workflows/<run>.json`.
//!
//! Nothing is counted that the session's process did not start itself: what an earlier process
//! left unfinished is over. An agent that has written nothing for [`QUIET_MOST`] is not counted
//! either, since nobody can say that it still works.
//!
//! The count ([`working`]) and the list ([`all`]) come from one look ([`started`]), so that
//! as many are listed as working as are counted.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use super::super::plain;

/// An agent writes with every step it takes, and no step of it takes longer than this.
const QUIET_MOST: Duration = Duration::from_secs(15 * 60);

/// A journal is read up to this size: a run with thousands of agents is told by its newest part.
const JOURNAL_MOST: u64 = 4 * 1024 * 1024;

fn changed(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// When a file was made, where the system keeps that.
fn made(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.created().ok()
}

/// Whether it changed since the session's process began and not too long ago.
fn fresh(changed: Option<SystemTime>, since: SystemTime, now: SystemTime) -> bool {
    changed.is_some_and(|changed| {
        changed >= since && now.duration_since(changed).unwrap_or_default() <= QUIET_MOST
    })
}

/// One agent a session started, as the records beside the session tell it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Helper {
    /// Its id: from the name of its files, or as a workflow's journal names it.
    pub id: String,
    /// The workflow run it belongs to.
    pub run: Option<String>,
    /// It is at work, by the rule of the count.
    pub working: bool,
    /// When it began, as far as the files say, and when it last wrote.
    pub started: SystemTime,
    pub updated: SystemTime,
    /// Its conversation, when it has a file.
    pub file: Option<PathBuf>,
    /// What it was asked to do, in the words of its record or of the journal.
    pub asked: Option<String>,
}

/// How far a look at a session's agents goes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Wanted {
    /// Those at work: all the count needs, and little is read for it.
    Working,
    /// Also those that have ended, when their files changed since the session's process began.
    Since,
}

/// The agents of the session with the file `file` (`<id>.jsonl`) that are at work. `since`: when
/// the session's process began, in milliseconds since 1970 (0 when not known: then nothing is
/// counted). `None` when the session has started none, ever.
pub(super) fn working(file: &Path, since: u64, now: SystemTime) -> Option<u32> {
    let at_work = started(file, since, now, Wanted::Working)?;
    Some(u32::try_from(at_work.len()).unwrap_or(u32::MAX))
}

/// The agents of the session's present run of work: those at work as [`working`] counts them,
/// and those that have ended whose files changed since the session's process began. In no
/// order. `None` as for [`working`].
pub(super) fn all(file: &Path, since: u64, now: SystemTime) -> Option<Vec<Helper>> {
    started(file, since, now, Wanted::Since)
}

fn started(file: &Path, since: u64, now: SystemTime, wanted: Wanted) -> Option<Vec<Helper>> {
    if since == 0 {
        return None;
    }
    let since = UNIX_EPOCH + Duration::from_millis(since);
    let only_working = wanted == Wanted::Working;
    let folder = file.with_extension("");
    let agents = folder.join("subagents");
    let entries = std::fs::read_dir(&agents).ok()?;
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let id = name
            .strip_suffix(".meta.json")
            .and_then(|name| name.strip_prefix("agent-"));
        let Some(id) = id else {
            continue;
        };
        // What the agent wrote last says whether it is still there; its record alone is written
        // when it begins and when it ends.
        let conversation = agents.join(format!("agent-{id}.jsonl"));
        let wrote = changed(&conversation);
        let has_file = wrote.is_some();
        let wrote = wrote.or_else(|| changed(&path));
        let at_work = fresh(wrote, since, now);
        let Some(updated) = wrote.filter(|wrote| *wrote >= since) else {
            continue;
        };
        if only_working && !at_work {
            continue;
        }
        let Some(meta) = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        else {
            continue;
        };
        // The agents of a workflow are told by its journal.
        if meta["inWorkflowRun"] == true {
            continue;
        }
        let working = at_work && meta["finished"] != true;
        if only_working && !working {
            continue;
        }
        let began = match has_file {
            true => made(&conversation),
            false => made(&path),
        };
        found.push(Helper {
            id: id.to_owned(),
            run: None,
            working,
            started: began.map_or(updated, |began| began.min(updated)),
            updated,
            file: has_file.then_some(conversation),
            asked: meta["description"].as_str().map(str::to_owned),
        });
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
        let ended = folder
            .join("workflows")
            .join(format!("{name}.json"))
            .exists();
        if only_working && ended {
            continue;
        }
        let newest = newest_in(&run);
        let at_work = !ended && fresh(newest, since, now);
        let Some(newest) = newest.filter(|newest| *newest >= since) else {
            continue;
        };
        if only_working && !at_work {
            continue;
        }
        for row in journal(&run.join("journal.jsonl")) {
            let working = at_work && !row.answered;
            if only_working && !working {
                continue;
            }
            // For the count the files of each agent are not looked at.
            let file = match only_working {
                true => None,
                false => written(&run, &row.id).or_else(|| written(&agents, &row.id)),
            };
            let wrote = file.as_deref().and_then(changed);
            let updated = wrote.unwrap_or(newest);
            // It ended before the session's process began, in a run that goes on.
            if !working && updated < since {
                continue;
            }
            let began = file.as_deref().and_then(made);
            found.push(Helper {
                id: row.id,
                run: Some(name.to_owned()),
                working,
                started: began.map_or(updated, |began| began.min(updated)),
                updated,
                file,
                asked: row.label,
            });
        }
    }
    Some(found)
}

/// The conversation of the agent `id` in `folder`: that of the session's own agents, or of a
/// workflow's run. An id comes from a client or out of a journal: no path is made from one that
/// is not plain.
fn written(folder: &Path, id: &str) -> Option<PathBuf> {
    if !plain(id) {
        return None;
    }
    let file = folder.join(format!("agent-{id}.jsonl"));
    file.is_file().then_some(file)
}

/// The conversation of the agent `id` of the session with the file `file`, whenever it was
/// started: among the session's own agents, or in a run of a workflow. `None` when there is no
/// such file, and for an id that is not [`plain`].
pub(super) fn conversation(file: &Path, id: &str) -> Option<PathBuf> {
    let agents = file.with_extension("").join("subagents");
    written(&agents, id).or_else(|| {
        std::fs::read_dir(agents.join("workflows"))
            .into_iter()
            .flatten()
            .flatten()
            .find_map(|run| written(&run.path(), id))
    })
}

/// When something in a run's folder last changed: its agents write there.
fn newest_in(run: &Path) -> Option<SystemTime> {
    std::fs::read_dir(run)
        .ok()?
        .flatten()
        .filter_map(|entry| entry.metadata().ok()?.modified().ok())
        .max()
}

/// An agent a journal names.
struct Row {
    id: String,
    /// What the run calls it.
    label: Option<String>,
    /// It has answered, or ended another way.
    answered: bool,
}

/// The agents a journal says were started, in the order they were started in.
fn journal(journal: &Path) -> Vec<Row> {
    use std::io::{Read as _, Seek as _, SeekFrom};

    let Ok(mut file) = std::fs::File::open(journal) else {
        return Vec::new();
    };
    let length = file.metadata().map_or(0, |meta| meta.len());
    if length > JOURNAL_MOST && file.seek(SeekFrom::Start(length - JOURNAL_MOST)).is_err() {
        return Vec::new();
    }
    let mut text = Vec::new();
    if file.read_to_end(&mut text).is_err() {
        return Vec::new();
    }
    let mut rows: Vec<Row> = Vec::new();
    let mut places: HashMap<String, usize> = HashMap::new();
    for line in text.split(|byte| *byte == b'\n') {
        let Ok(row) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let Some(agent) = row["agentId"].as_str() else {
            continue;
        };
        let place = places.get(agent).copied();
        match (row["type"].as_str(), place) {
            (Some("started"), Some(place)) => rows[place].answered = false,
            (Some("started"), None) => {
                places.insert(agent.to_owned(), rows.len());
                rows.push(Row {
                    id: agent.to_owned(),
                    label: row["label"].as_str().map(str::to_owned),
                    answered: false,
                });
            }
            (Some(_), Some(place)) => rows[place].answered = true,
            _ => {}
        }
    }
    rows
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    /// A session's folder with what its agents left, all written just now.
    pub(in super::super) struct Kept {
        home: tempfile::TempDir,
    }

    impl Kept {
        pub(in super::super) fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(home.path().join("fern/subagents/workflows")).unwrap();
            std::fs::create_dir_all(home.path().join("fern/workflows")).unwrap();
            Self { home }
        }

        pub(in super::super) fn file(&self) -> std::path::PathBuf {
            self.home.path().join("fern.jsonl")
        }

        pub(in super::super) fn agent(&self, id: &str, meta: &str) {
            self.agent_said(id, meta, "{}\n");
        }

        /// An agent with what it wrote.
        pub(in super::super) fn agent_said(&self, id: &str, meta: &str, said: &str) {
            let agents = self.home.path().join("fern/subagents");
            std::fs::write(agents.join(format!("agent-{id}.meta.json")), meta).unwrap();
            std::fs::write(agents.join(format!("agent-{id}.jsonl")), said).unwrap();
        }

        pub(in super::super) fn run(&self, name: &str, journal: &str) {
            let run = self.home.path().join("fern/subagents/workflows").join(name);
            std::fs::create_dir_all(&run).unwrap();
            std::fs::write(run.join("journal.jsonl"), journal).unwrap();
        }

        /// What an agent of a run wrote, in the run's folder.
        pub(in super::super) fn in_run(&self, name: &str, id: &str, said: &str) {
            let run = self.home.path().join("fern/subagents/workflows").join(name);
            let meta = r#"{"agentType":"workflow-subagent","inWorkflowRun":true}"#;
            std::fs::write(run.join(format!("agent-{id}.meta.json")), meta).unwrap();
            std::fs::write(run.join(format!("agent-{id}.jsonl")), said).unwrap();
        }

        /// The files of an agent the session started itself were last written at `time`.
        pub(in super::super) fn wrote_at(&self, id: &str, time: SystemTime) {
            let agents = self.home.path().join("fern/subagents");
            for name in [format!("agent-{id}.meta.json"), format!("agent-{id}.jsonl")] {
                let file = std::fs::File::options()
                    .write(true)
                    .open(agents.join(name))
                    .unwrap();
                file.set_modified(time).unwrap();
            }
        }

        pub(in super::super) fn ended(&self, name: &str) {
            let record = self
                .home
                .path()
                .join("fern/workflows")
                .join(format!("{name}.json"));
            std::fs::write(record, r#"{"status":"completed"}"#).unwrap();
        }
    }

    pub(in super::super) fn millis(time: SystemTime) -> u64 {
        time.duration_since(UNIX_EPOCH).unwrap().as_millis() as u64
    }

    pub(in super::super) const MINUTE: Duration = Duration::from_secs(60);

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

    /// The agents of `kept` by their ids, in the order of the ids.
    fn listed(kept: &Kept, since: u64, now: SystemTime) -> Vec<Helper> {
        let mut found = all(&kept.file(), since, now).unwrap();
        found.sort_by(|a, b| a.id.cmp(&b.id));
        found
    }

    #[test]
    fn as_many_are_listed_at_work_as_are_counted() {
        let kept = Kept::new();
        kept.agent(
            "a1",
            r#"{"agentType":"general-purpose","description":"Count the trees"}"#,
        );
        kept.agent("a2", r#"{"agentType":"Explore","finished":true}"#);
        kept.run(
            "wf_maple",
            concat!(
                "{\"type\":\"started\",\"agentId\":\"m1\",\"label\":\"one\"}\n",
                "{\"type\":\"started\",\"agentId\":\"m2\",\"label\":\"two\"}\n",
                "{\"type\":\"result\",\"agentId\":\"m2\",\"result\":\"done\"}\n",
            ),
        );
        kept.in_run("wf_maple", "m1", "{}\n");
        kept.run("wf_ash", "{\"type\":\"started\",\"agentId\":\"b1\"}\n");
        kept.ended("wf_ash");
        let now = SystemTime::now();
        let since = millis(now - MINUTE);
        let found = listed(&kept, since, now);
        let said: Vec<(&str, Option<&str>, bool)> = found
            .iter()
            .map(|agent| (agent.id.as_str(), agent.run.as_deref(), agent.working))
            .collect();
        assert_eq!(
            said,
            [
                ("a1", None, true),
                ("a2", None, false),
                ("b1", Some("wf_ash"), false),
                ("m1", Some("wf_maple"), true),
                ("m2", Some("wf_maple"), false),
            ]
        );
        let at_work = found.iter().filter(|agent| agent.working).count();
        assert_eq!(working(&kept.file(), since, now), Some(at_work as u32));
        // What each was asked to do, and where its conversation is.
        assert_eq!(found[0].asked.as_deref(), Some("Count the trees"));
        assert_eq!(found[1].asked, None);
        assert_eq!(found[3].asked.as_deref(), Some("one"));
        assert!(
            found[0]
                .file
                .as_deref()
                .is_some_and(|file| file.ends_with("fern/subagents/agent-a1.jsonl"))
        );
        assert!(found[3].file.as_deref().is_some_and(|file| {
            file.ends_with("fern/subagents/workflows/wf_maple/agent-m1.jsonl")
        }));
        // One that a journal names and that has no file of its own.
        assert_eq!(found[4].file, None);
        for agent in &found {
            assert!(agent.started <= agent.updated, "{}", agent.id);
        }
        // An agent that went quiet is not at work, in the list as in the count.
        let later = now + QUIET_MOST + MINUTE;
        assert!(
            listed(&kept, since, later)
                .iter()
                .all(|agent| !agent.working)
        );
        assert_eq!(working(&kept.file(), since, later), Some(0));
    }

    #[test]
    fn what_ended_before_the_process_began_is_not_listed() {
        let kept = Kept::new();
        kept.agent("old", r#"{"agentType":"general-purpose","finished":true}"#);
        kept.agent("new", r#"{"agentType":"general-purpose","finished":true}"#);
        let now = SystemTime::now();
        kept.wrote_at("old", now - 60 * MINUTE);
        let found = listed(&kept, millis(now - MINUTE), now);
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].id.as_str(), found[0].working), ("new", false));
        // A start that is not known lists nothing, and neither does a session without agents.
        assert_eq!(all(&kept.file(), 0, now), None);
        let pine = kept.file().with_file_name("pine.jsonl");
        assert_eq!(all(&pine, millis(now - MINUTE), now), None);
    }

    #[test]
    fn a_conversation_is_looked_for_under_a_plain_id_only() {
        let kept = Kept::new();
        kept.agent("a1", r#"{"agentType":"general-purpose"}"#);
        kept.run("wf_maple", "");
        kept.in_run("wf_maple", "m1", "{}\n");
        // A file outside the folder of the session's agents, which a path with dots would reach.
        std::fs::write(kept.file().with_file_name("agent-out.jsonl"), "{}\n").unwrap();
        let found = |id: &str| conversation(&kept.file(), id);
        assert!(found("a1").is_some_and(|file| file.ends_with("subagents/agent-a1.jsonl")));
        assert!(found("m1").is_some_and(|file| file.ends_with("wf_maple/agent-m1.jsonl")));
        assert_eq!(found("a2"), None);
        for id in [
            "../../agent-out",
            "../agent-a1",
            "workflows/wf_maple/agent-m1",
            "",
        ] {
            assert_eq!(found(id), None, "{id}");
        }
    }
}
