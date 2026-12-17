//! What Codex's server has said so far.

use std::collections::HashMap;

use serde_json::Value;
use tokio::sync::mpsc;

use super::super::{Doing, now};
use super::ask::{self, Asked};
use super::items;

#[derive(Default)]
pub(super) struct State {
    threads: HashMap<String, Thread>,
    models: Vec<KnownModel>,
    /// The account's limits, and when they were said.
    limits: Option<(Value, u64)>,
}

/// A conversation the server has loaded.
#[derive(Debug, Default)]
pub(super) struct Thread {
    pub id: String,
    /// When it began, in milliseconds since 1970: its id says so.
    pub begun: u64,
    pub cwd: String,
    pub name: Option<String>,
    /// Codex runs it for itself, or as a helper of another one.
    pub helper: bool,
    pub loaded: bool,
    doing: Option<Doing>,
    /// Since when, if it changed while this app was listening.
    pub since: Option<u64>,
    /// When something last happened in it, as the server said at first.
    pub updated: Option<u64>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub usage: Option<Usage>,
    /// The turn under way.
    pub turn: Option<String>,
    /// The steps under way, the latest last: their ids and labels.
    steps: Vec<(String, String)>,
    /// What each step that changes files is about to change.
    pub edits: HashMap<String, Vec<String>>,
    /// What waits for an answer, the oldest first.
    pub asked: Vec<Asked>,
    listeners: Vec<mpsc::UnboundedSender<News>>,
}

/// The size of the conversation after the last answer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Usage {
    pub tokens: u64,
    /// How much fits, in Codex's own words.
    pub window: Option<u64>,
    pub at: u64,
}

#[derive(Debug, Clone)]
pub(super) struct KnownModel {
    pub id: String,
    pub name: String,
    pub hidden: bool,
    pub efforts: Vec<String>,
    pub default_effort: Option<String>,
}

/// What a followed conversation is told.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum News {
    Items(Vec<Value>),
    /// It went back to an earlier point.
    Reverted,
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Ids are UUIDs of version 7: they start with the time.
pub(super) fn begun(id: &str) -> Option<u64> {
    let digits: String = id.chars().filter(|c| *c != '-').take(12).collect();
    (digits.len() == 12)
        .then(|| u64::from_str_radix(&digits, 16).ok())
        .flatten()
}

impl Thread {
    /// What it is doing. A question that is open counts, whatever the last
    /// status said.
    pub fn doing(&self) -> Option<Doing> {
        if self.asked.is_empty() {
            self.doing
        } else {
            Some(Doing::Asking)
        }
    }

    /// What it is at, while it works.
    pub fn activity(&self) -> Option<String> {
        (self.doing() == Some(Doing::Working)).then(|| match self.steps.last() {
            Some((_, label)) => label.clone(),
            None => "Working".to_owned(),
        })
    }

    pub fn listen(&mut self) -> mpsc::UnboundedReceiver<News> {
        let (tell, told) = mpsc::unbounded_channel();
        self.listeners.push(tell);
        told
    }

    fn tell(&mut self, news: News) {
        self.listeners
            .retain(|listener| listener.send(news.clone()).is_ok());
    }

    fn status(&mut self, status: &Value, at: Option<u64>) {
        let flags = status["activeFlags"].as_array();
        let doing = match status["type"].as_str() {
            Some("active") if flags.is_some_and(|flags| !flags.is_empty()) => Some(Doing::Asking),
            Some("active") => Some(Doing::Working),
            Some("idle" | "systemError") => Some(Doing::Idle),
            Some("notLoaded") => {
                self.loaded = false;
                return;
            }
            _ => None,
        };
        self.loaded = true;
        if doing != self.doing {
            // What it was before is not known at the first look.
            self.since = at;
            self.doing = doing;
        }
        if doing == Some(Doing::Idle) {
            self.turn = None;
            self.steps.clear();
            self.asked.clear();
        }
    }

    fn settings(&mut self, model: &Value, effort: &Value) {
        if let Some(model) = text(model) {
            self.model = Some(model);
        }
        self.effort = text(effort);
    }

    fn started(&mut self, item: &Value, at: Option<u64>) {
        let Some(id) = item["id"].as_str() else {
            return;
        };
        if item["type"] == "fileChange" {
            self.edits.insert(id.to_owned(), items::files(item));
        }
        let news = items::begun(item, at);
        if news.is_empty() {
            return;
        }
        if !self.steps.iter().any(|(known, _)| known == id) {
            self.steps.push((id.to_owned(), items::label(item)));
        }
        self.tell(News::Items(news));
    }

    fn completed(&mut self, item: &Value, at: Option<u64>) {
        let id = item["id"].as_str().unwrap_or_default();
        self.edits.remove(id);
        let steps = self.steps.len();
        self.steps.retain(|(known, _)| known != id);
        let announced = self.steps.len() < steps;
        let news = items::ended(item, at, announced);
        if !news.is_empty() {
            self.tell(News::Items(news));
        }
    }
}

impl State {
    /// Takes a message of the server. Answers with the id of a conversation
    /// it is about that is not known here.
    pub fn take(
        &mut self,
        method: &str,
        request: Option<&Value>,
        params: &Value,
    ) -> Option<String> {
        match method {
            "thread/started" => {
                self.thread(&params["thread"]);
                return None;
            }
            "account/rateLimits/updated" => {
                self.limits(&params["rateLimits"]);
                return None;
            }
            _ => {}
        }
        let id = params["threadId"].as_str()?;
        if method == "thread/closed" {
            self.threads.remove(id);
            return None;
        }
        let Some(thread) = self.threads.get_mut(id) else {
            let gone = params["status"]["type"] == "notLoaded";
            return (!gone).then(|| id.to_owned());
        };
        if let Some(request) = request {
            if let Some(asked) = Asked::new(method, request, params)
                && !thread.asked.iter().any(|known| known.request == *request)
            {
                thread.asked.push(asked);
            }
            return None;
        }
        match method {
            "thread/status/changed" => thread.status(&params["status"], Some(now())),
            "thread/name/updated" => thread.name = text(&params["threadName"]),
            "thread/settings/updated" => {
                let settings = &params["threadSettings"];
                thread.settings(&settings["model"], &settings["effort"]);
            }
            "thread/tokenUsage/updated" => {
                let usage = &params["tokenUsage"];
                if let Some(tokens) = usage["last"]["totalTokens"].as_u64() {
                    thread.usage = Some(Usage {
                        tokens,
                        window: usage["modelContextWindow"].as_u64(),
                        at: now(),
                    });
                }
            }
            "thread/reverted" => thread.tell(News::Reverted),
            "turn/started" => {
                thread.turn = text(&params["turn"]["id"]);
                thread.steps.clear();
            }
            "turn/completed" => {
                thread.turn = None;
                thread.steps.clear();
                thread.asked.clear();
                let news = items::turn_ended(&params["turn"]);
                if !news.is_empty() {
                    thread.tell(News::Items(news));
                }
            }
            "item/started" => thread.started(&params["item"], params["startedAtMs"].as_u64()),
            "item/completed" => thread.completed(&params["item"], params["completedAtMs"].as_u64()),
            "serverRequest/resolved" => {
                thread
                    .asked
                    .retain(|asked| asked.request != params["requestId"]);
            }
            _ => {}
        }
        None
    }

    /// A conversation as the server describes it.
    pub fn thread(&mut self, value: &Value) {
        let Some(id) = text(&value["id"]) else {
            return;
        };
        let thread = self.threads.entry(id.clone()).or_default();
        thread.begun = begun(&id).unwrap_or_default();
        thread.id = id;
        thread.cwd = text(&value["cwd"]).unwrap_or_default();
        thread.name = text(&value["name"]);
        thread.updated = value["updatedAt"].as_u64().map(|at| at * 1000);
        thread.helper = value["ephemeral"] == true || value["parentThreadId"].is_string();
        if thread.model.is_none() {
            thread.settings(&value["model"], &value["reasoningEffort"]);
        }
        thread.status(&value["status"], None);
    }

    /// The answer to joining a conversation.
    pub fn resumed(&mut self, id: &str, answer: &Value) {
        self.thread(&answer["thread"]);
        if let Some(thread) = self.threads.get_mut(id) {
            thread.settings(&answer["model"], &answer["reasoningEffort"]);
        }
    }

    /// The last turn of a conversation that was joined in the middle of it.
    pub fn under_way(&mut self, id: &str, turn: &Value) {
        let Some(thread) = self.threads.get_mut(id) else {
            return;
        };
        if turn["status"] != "inProgress" {
            return;
        }
        thread.turn = text(&turn["id"]);
        for item in turn["items"].as_array().into_iter().flatten() {
            if item["status"] == "inProgress" {
                thread.started(item, None);
            }
        }
    }

    pub fn models(&mut self, answer: &Value) {
        self.models = answer["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|model| {
                let id = text(&model["model"]).or_else(|| text(&model["id"]))?;
                Some(KnownModel {
                    name: text(&model["displayName"]).unwrap_or_else(|| id.clone()),
                    id,
                    hidden: model["hidden"] == true,
                    efforts: model["supportedReasoningEfforts"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|effort| text(&effort["reasoningEffort"]))
                        .collect(),
                    default_effort: text(&model["defaultReasoningEffort"]),
                })
            })
            .collect();
    }

    pub fn known_models(&self) -> &[KnownModel] {
        &self.models
    }

    /// The limits. An update may leave a window out that has not changed.
    pub fn limits(&mut self, limits: &Value) {
        // Other numbers than the account's own are a single model's.
        if !limits.is_object() || limits["limitId"].as_str().is_some_and(|id| id != "codex") {
            return;
        }
        let mut limits = limits.clone();
        if let Some((before, _)) = &self.limits {
            for window in ["primary", "secondary"] {
                if limits[window].is_null() {
                    limits[window] = before[window].clone();
                }
            }
        }
        self.limits = Some((limits, now()));
    }

    pub fn known_limits(&self) -> Option<&(Value, u64)> {
        self.limits.as_ref()
    }

    pub fn get(&self, id: &str) -> Option<&Thread> {
        self.threads.get(id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut Thread> {
        self.threads.get_mut(id)
    }

    /// The conversations a terminal may show.
    pub fn shown(&self) -> impl Iterator<Item = &Thread> {
        self.threads
            .values()
            .filter(|thread| thread.loaded && !thread.helper)
    }

    /// The connection ended: nobody is told anything any more.
    pub fn close(&mut self) {
        self.threads.clear();
    }

    /// The open question with this id, and the conversation's.
    pub fn question(&self, thread: &str, id: &str) -> Option<&Asked> {
        let thread = self.threads.get(thread)?;
        thread
            .asked
            .iter()
            .find(|asked| ask::question(thread, asked).is_some_and(|question| question.id == id))
    }
}
