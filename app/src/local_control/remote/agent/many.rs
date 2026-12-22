//! One thing asked of many agents (`agent.many`), done here from the first to the last: a phone
//! that is locked or put away halfway learns later what became of it.
//!
//! One such job at a time. What became of the last ones can be asked for until the app ends.

use std::collections::{BTreeSet, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use futures::StreamExt as _;
use serde_json::{Map, Value, json};

use super::super::{BridgeSpawner, OpError, OpResult};
use super::screen::Task;

/// The most sessions of one job.
const MOST_SESSIONS: usize = 500;
/// How many jobs are remembered.
const KEPT: usize = 8;

/// A session that is asked, as the client saw it.
#[derive(Debug, Clone, PartialEq)]
struct Asked {
    tab: String,
    pane: String,
    session: String,
    title: String,
}

#[derive(Debug)]
struct Job {
    id: String,
    of: usize,
    /// Those that were not begun yet are left alone.
    stopped: AtomicBool,
    now: Mutex<Now>,
}

#[derive(Debug, Default)]
struct Now {
    under_way: Vec<String>,
    results: Vec<Value>,
    ended: bool,
}

static JOBS: Mutex<VecDeque<Arc<Job>>> = Mutex::new(VecDeque::new());

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Job {
    fn new(id: &str, of: usize) -> Self {
        Self {
            id: id.to_owned(),
            of,
            stopped: AtomicBool::new(false),
            now: Mutex::default(),
        }
    }

    fn told(&self) -> Value {
        let now = lock(&self.now);
        json!({
            "job": self.id,
            "of": self.of,
            "running": !now.ended,
            "under_way": now.under_way,
            "results": now.results,
        })
    }
}

/// The job has ended, also when what it did broke off.
struct Ends(Arc<Job>);

impl Drop for Ends {
    fn drop(&mut self) {
        let mut now = lock(&self.0.now);
        now.ended = true;
        now.under_way.clear();
    }
}

/// Each session once: it may be shown in two tabs, and is asked in the first of them.
fn sessions(args: &Value) -> Result<Vec<Asked>, OpError> {
    let all = args["sessions"].as_array().ok_or_else(|| {
        OpError::bad_request("sessions: a list of {tab, pane, session, title} is needed")
    })?;
    if all.is_empty() || all.len() > MOST_SESSIONS {
        return Err(OpError::bad_request(format!(
            "sessions: between 1 and {MOST_SESSIONS}"
        )));
    }
    let mut known = BTreeSet::new();
    let all: Result<Vec<Asked>, OpError> = all
        .iter()
        .map(|one| {
            let text = |key: &str| {
                one[key]
                    .as_str()
                    .filter(|text| !text.is_empty() && text.len() <= 400)
                    .map(str::to_owned)
                    .ok_or_else(|| OpError::bad_request(format!("sessions: {key} is needed")))
            };
            Ok(Asked {
                tab: text("tab")?,
                pane: text("pane")?,
                session: text("session")?,
                title: text("title").unwrap_or_default(),
            })
        })
        .collect();
    let mut all = all?;
    all.retain(|one| known.insert(one.session.clone()));
    Ok(all)
}

/// How many are asked at once. A session that starts again reads its whole conversation.
fn at_once(ask: &Value) -> Result<usize, OpError> {
    match Task::from_args(ask)? {
        Task::Restart { .. } => Ok(2),
        Task::Model(_) | Task::Effort(_) => Ok(6),
        _ => Err(OpError::bad_request(
            "ask: a model, an effort or a restart can be asked of many",
        )),
    }
}

/// `agent.many {"job": <a name the client makes up>, "ask": <what agent.do takes, without a tab>,
/// "sessions": [{tab, pane, session, title}]}`: answers at once, as [`state`] does from then on.
/// Asked again under the same name (the answer was lost), it begins nothing a second time.
pub(in super::super) fn start(args: &Value, spawner: BridgeSpawner) -> OpResult {
    let ask = args["ask"]
        .as_object()
        .cloned()
        .ok_or_else(|| OpError::bad_request("ask: what the agents are asked for"))?;
    let at_once = at_once(&Value::Object(ask.clone()))?;
    let sessions = sessions(args)?;
    let id = args["job"]
        .as_str()
        .filter(|id| {
            (8..=64).contains(&id.len())
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
        .ok_or_else(|| OpError::bad_request("job: a name for it, made up by the client"))?;
    let job = match begin(id, sessions.len())? {
        Begun::Now(job) => job,
        Begun::Before(job) => return Ok(job.told()),
    };
    let told = job.told();
    tokio::spawn(work(job, sessions, at_once, move |one: Asked| {
        let (args, spawner) = (request(&ask, &one), spawner.clone());
        async move { super::do_op(&args, spawner).await }
    }));
    Ok(told)
}

#[derive(Debug)]
enum Begun {
    Now(Arc<Job>),
    Before(Arc<Job>),
}

fn begin(id: &str, of: usize) -> Result<Begun, OpError> {
    let mut jobs = lock(&JOBS);
    if let Some(job) = jobs.iter().find(|job| job.id == id) {
        return Ok(Begun::Before(job.clone()));
    }
    if jobs.iter().any(|job| !lock(&job.now).ended) {
        return Err(OpError::new(
            "busy",
            "something is still being done with many sessions there",
        ));
    }
    let job = Arc::new(Job::new(id, of));
    jobs.push_back(job.clone());
    while jobs.len() > KEPT {
        jobs.pop_front();
    }
    Ok(Begun::Now(job))
}

/// What one of them is asked, as `agent.do` takes it. `expect`: another session may have come
/// into the tab since the client saw it.
fn request(ask: &Map<String, Value>, one: &Asked) -> Value {
    let mut args = ask.clone();
    args.insert("tab".to_owned(), json!(one.tab));
    args.insert("pane".to_owned(), json!(one.pane));
    args.insert("expect".to_owned(), json!(one.session));
    Value::Object(args)
}

/// Every session is asked in a task of its own: one that breaks off does not take along another
/// that has just been ended and not started again yet.
async fn work<A>(job: Arc<Job>, sessions: Vec<Asked>, at_once: usize, ask: impl Fn(Asked) -> A)
where
    A: Future<Output = OpResult> + Send + 'static,
{
    let _ends = Ends(job.clone());
    futures::stream::iter(sessions)
        .for_each_concurrent(at_once, |one| {
            let (job, ask) = (&job, &ask);
            async move {
                let result = if job.stopped.load(Ordering::Relaxed) {
                    Err(OpError::new("stopped", "it was not begun"))
                } else {
                    lock(&job.now).under_way.push(one.title.clone());
                    tokio::spawn(ask(one.clone()))
                        .await
                        .unwrap_or_else(|_| Err(OpError::new("failed", "it broke off")))
                };
                let (key, value) = match result {
                    Ok(data) => ("data", data),
                    Err(err) => ("error", json!({ "code": err.code, "message": err.message })),
                };
                let mut said = json!({
                    "title": one.title, "session": one.session, "tab": one.tab, "ok": key == "data",
                });
                said[key] = value;
                let mut now = lock(&job.now);
                if let Some(at) = now.under_way.iter().position(|title| *title == one.title) {
                    now.under_way.remove(at);
                }
                now.results.push(said);
            }
        })
        .await;
}

fn find(args: &Value) -> Result<Arc<Job>, OpError> {
    let jobs = lock(&JOBS);
    match args["job"].as_str() {
        Some(id) => jobs.iter().find(|job| job.id == id),
        None => jobs.back(),
    }
    .cloned()
    .ok_or_else(|| OpError::not_found("no such job: the app may have been started again"))
}

/// `agent.many.state {"job"?}`: how far it is, and what became of each. Without `job` the last.
pub(in super::super) fn state(args: &Value) -> OpResult {
    Ok(find(args)?.told())
}

/// `agent.many.stop {"job"}`: those that were not begun yet are left alone.
pub(in super::super) fn stop(args: &Value) -> OpResult {
    let job = find(args)?;
    job.stopped.store(true, Ordering::Relaxed);
    Ok(job.told())
}

/// Remote Control was turned off, or a phone removed: what was begun ends, the rest is left alone.
pub(in super::super) fn stop_all() {
    for job in lock(&JOBS).iter() {
        job.stopped.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use super::*;

    fn asked(count: usize) -> Vec<Asked> {
        (0..count)
            .map(|at| Asked {
                tab: at.to_string(),
                pane: format!("p{at}"),
                session: format!("s{at}"),
                title: format!("T{at}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn some_at_a_time_and_every_answer_kept() {
        let job = Arc::new(Job::new("a-job-of-nine", 9));
        let count = || Arc::new(AtomicUsize::new(0));
        let (inside, most) = (count(), count());
        work(job.clone(), asked(9), 2, |one| {
            let (inside, most) = (inside.clone(), most.clone());
            async move {
                most.fetch_max(inside.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(5)).await;
                inside.fetch_sub(1, Ordering::SeqCst);
                match one.title.as_str() {
                    "T3" => Err(OpError::new("busy", "it works")),
                    _ => Ok(json!({ "version": "2" })),
                }
            }
        })
        .await;
        assert_eq!(most.load(Ordering::SeqCst), 2);
        let told = job.told();
        assert_eq!((&told["running"], &told["of"]), (&json!(false), &json!(9)));
        assert_eq!(told["under_way"], json!([]));
        let results = told["results"].as_array().unwrap();
        assert_eq!(results.len(), 9);
        let of = |title: &str| results.iter().find(|one| one["title"] == title).unwrap();
        assert_eq!(of("T1")["data"]["version"], "2");
        assert_eq!(of("T1")["ok"], true);
        assert_eq!(of("T3")["error"]["code"], "busy");
        assert_eq!(
            (&of("T3")["ok"], &of("T3")["session"]),
            (&json!(false), &json!("s3"))
        );
    }

    #[tokio::test]
    async fn the_rest_is_left_alone_when_it_is_stopped() {
        let job = Arc::new(Job::new("a-job-of-five", 5));
        let begun = AtomicUsize::new(0);
        work(job.clone(), asked(5), 1, |_| {
            if begun.fetch_add(1, Ordering::SeqCst) == 1 {
                job.stopped.store(true, Ordering::Relaxed);
            }
            async { Ok(json!({})) }
        })
        .await;
        assert_eq!(begun.load(Ordering::SeqCst), 2);
        let told = job.told();
        let stopped = told["results"].as_array().unwrap().iter();
        assert_eq!(
            stopped
                .filter(|one| one["error"]["code"] == "stopped")
                .count(),
            3
        );
    }

    #[tokio::test]
    async fn one_that_breaks_off_leaves_the_others_alone() {
        let job = Arc::new(Job::new("a-job-of-three", 3));
        work(job.clone(), asked(3), 2, |one| async move {
            assert_ne!(one.title, "T1", "on purpose");
            tokio::time::sleep(Duration::from_millis(5)).await;
            Ok(json!({}))
        })
        .await;
        let told = job.told();
        assert_eq!(
            (&told["running"], &told["under_way"]),
            (&json!(false), &json!([]))
        );
        let results = told["results"].as_array().unwrap();
        assert_eq!(results.iter().filter(|one| one["ok"] == true).count(), 2);
        let broken = results.iter().find(|one| one["title"] == "T1").unwrap();
        assert_eq!(broken["error"]["code"], "failed");
    }

    #[test]
    fn what_can_be_asked_of_many() {
        assert_eq!(
            at_once(&json!({ "do": "restart", "one_of_all": true })).unwrap(),
            2
        );
        assert_eq!(
            at_once(&json!({ "do": "model", "id": "opus", "confirm": true })).unwrap(),
            6
        );
        for one_by_one in [
            json!({ "do": "interrupt" }),
            json!({ "do": "say", "text": "hi" }),
            json!({}),
        ] {
            assert_eq!(at_once(&one_by_one).unwrap_err().code, "bad_request");
        }
        let one = json!({ "tab": "1", "pane": "p", "session": "s", "title": "T" });
        let twice = json!({ "tab": "2", "pane": "q", "session": "s", "title": "T" });
        let once = sessions(&json!({ "sessions": [one, twice] })).unwrap();
        assert_eq!((once.len(), once[0].tab.as_str()), (1, "1"));
        for bad in [
            json!({}),
            json!({ "sessions": [] }),
            json!({ "sessions": [{ "tab": "1" }] }),
        ] {
            assert_eq!(sessions(&bad).unwrap_err().code, "bad_request");
        }
        let ask = json!({ "do": "model", "id": "opus", "tab": "not this" });
        let request = request(ask.as_object().unwrap(), &asked(1)[0]);
        assert_eq!(
            request,
            json!({ "do": "model", "id": "opus", "tab": "0", "pane": "p0", "expect": "s0" })
        );
    }

    #[test]
    fn one_job_at_a_time() {
        let begun = |id: &str| match begin(id, 1) {
            Ok(Begun::Now(job)) => job,
            other => panic!("{other:?}"),
        };
        let first = begun("job-first");
        assert_eq!(begin("job-other", 1).map(drop).unwrap_err().code, "busy");
        // The client asks again, because it had no answer.
        assert!(matches!(begin("job-first", 1), Ok(Begun::Before(_))));
        assert_eq!(state(&json!({})).unwrap()["job"], json!("job-first"));
        assert!(!first.stopped.load(Ordering::Relaxed));
        stop_all();
        assert!(first.stopped.load(Ordering::Relaxed));
        drop(Ends(first));
        assert!(matches!(begin("job-first", 1), Ok(Begun::Before(_))));
        for n in 0..KEPT + 2 {
            drop(Ends(begun(&format!("job-number-{n}"))));
        }
        let of = |id: &str| state(&json!({ "job": id })).map(|told| told["running"].clone());
        assert_eq!(of("job-first").unwrap_err().code, "not_found");
        assert_eq!(
            of(&format!("job-number-{}", KEPT + 1)).unwrap(),
            json!(false)
        );
        assert!(lock(&JOBS).len() <= KEPT);
    }
}
