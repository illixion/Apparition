//! What an agent may not do by itself: requests to remove an app or its data, held until the
//! person at this computer answers in the Apparition app. No answer means no.
//!
//! Everything that drives the Store (agents with the token in developer.json, paired computers,
//! password sessions) can ask, and can read the list. None of them can answer: an answer takes
//! the answer token, which only the program that hosts or starts the Store has. That program
//! makes it (`AnswerToken::new`) and hands it over in memory, or down a pipe to a Store in a process of
//! its own (`AnswerToken::read`); a Store the system starts at login makes it itself and gives it to
//! the app alone (`answers.rs`). It is never written to a file, an argument or the environment.
//! A Store started without one can't be answered at all, so its requests expire as refused.

use serde::Serialize;
use std::{io::BufRead, sync::Mutex, time::Duration};
use subtle::ConstantTimeEq;

/// The request header an answer carries its token in. The companion channel drops
/// `X-Apparition-*` headers from other computers.
pub const ANSWER_HEADER: &str = "x-apparition-answer";
/// How long a request waits for the person.
const PENDING_MS: u64 = 5 * 60_000;
/// How long a yes stays good for the agent that asked to come back and use it.
const ALLOWED_MS: u64 = 10 * 60_000;
const MAX_PENDING: usize = 20;
const KEEP: usize = 50;

/// The right to answer.
#[derive(Clone)]
pub struct AnswerToken(String);

impl std::fmt::Debug for AnswerToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AnswerToken(hidden)")
    }
}

impl Default for AnswerToken {
    fn default() -> Self {
        AnswerToken::new()
    }
}

impl AnswerToken {
    pub fn new() -> AnswerToken {
        AnswerToken(crate::auth::new_token())
    }

    /// The first line of `from`: the pipe the app that starts a Store process holds the other end of.
    pub fn read(from: impl BufRead) -> Result<AnswerToken, String> {
        let mut line = String::new();
        from.take(256).read_line(&mut line).map_err(|e| format!("couldn't read the answer token: {e}"))?;
        let token = line.trim();
        let valid = token.len() == 43 && token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if valid { Ok(AnswerToken(token.into())) } else { Err("the answer token isn't one Apparition makes".into()) }
    }

    /// For the `X-Apparition-Answer` header, or the pipe.
    pub fn expose(&self) -> &str {
        &self.0
    }

    fn matches(&self, presented: &str) -> bool {
        presented.len() == self.0.len() && bool::from(presented.as_bytes().ct_eq(self.0.as_bytes()))
    }
}

/// What is asked for, and by whom.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Ask {
    /// The MCP client's name, as it gives it ("claude-code"). Not proof of anything.
    pub client: String,
    /// The paired computer it runs on, None for this one.
    pub computer: Option<String>,
    /// "uninstall" or "wipe-data".
    pub action: String,
    pub app: String,
    pub bundle_id: String,
    /// The device's name, and its UDID.
    pub device: String,
    pub udid: String,
    /// What can't be brought back.
    pub loses: Vec<String>,
    /// What stays, or how to get the app back.
    pub keeps: Vec<String>,
}

impl Ask {
    /// The yes is for exactly this: another app, device, action or computer has to ask again.
    fn same_as(&self, other: &Ask) -> bool {
        (&self.action, &self.bundle_id, &self.udid, &self.computer, &self.client) == (&other.action, &other.bundle_id, &other.udid, &other.computer, &other.client)
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Approval {
    pub id: String,
    #[serde(flatten)]
    pub ask: Ask,
    /// "pending", "allowed", "refused", "expired" (nobody answered: also a no) or "used".
    pub status: &'static str,
    pub asked_at: u64,
    pub expires_at: u64,
    pub answered_at: Option<u64>,
}

pub struct Approvals {
    token: Option<AnswerToken>,
    list: Mutex<Vec<Approval>>,
    changed: tokio::sync::Notify,
}

impl Approvals {
    pub fn new(token: Option<AnswerToken>) -> Approvals {
        Approvals { token, list: Mutex::default(), changed: tokio::sync::Notify::new() }
    }

    /// Whether anything can answer: an app holds the token.
    pub fn answerable(&self) -> bool {
        self.token.is_some()
    }

    /// Whether `presented` is the token that answers.
    pub fn accepts(&self, presented: &str) -> bool {
        self.token.as_ref().is_some_and(|t| t.matches(presented))
    }

    /// Requests waiting for an answer. They are kept in memory only, so a Store that stops loses them.
    pub fn pending(&self, now: u64) -> usize {
        self.with(now, |l| l.iter().filter(|a| a.status == "pending").count())
    }

    fn with<R>(&self, now: u64, job: impl FnOnce(&mut Vec<Approval>) -> R) -> R {
        let mut list = self.list.lock().unwrap();
        for a in list.iter_mut().filter(|a| matches!(a.status, "pending" | "allowed") && now >= a.expires_at) {
            a.status = "expired";
        }
        job(&mut list)
    }

    /// Newest first.
    pub fn list(&self, now: u64) -> Vec<Approval> {
        self.with(now, |l| l.iter().rev().cloned().collect())
    }

    pub fn get(&self, id: &str, now: u64) -> Option<Approval> {
        self.with(now, |l| l.iter().find(|a| a.id == id).cloned())
    }

    /// A new request, or the one already waiting for the same thing.
    pub fn ask(&self, ask: Ask, now: u64) -> Result<Approval, String> {
        let made = self.with(now, |list| {
            if let Some(same) = list.iter().find(|a| matches!(a.status, "pending" | "allowed") && a.ask.same_as(&ask)) {
                return Ok(same.clone());
            }
            if list.iter().filter(|a| a.status == "pending").count() >= MAX_PENDING {
                return Err(format!("{MAX_PENDING} requests are already waiting for an answer"));
            }
            let id = crate::auth::new_token()[..12].to_string();
            let approval = Approval { id, ask, status: "pending", asked_at: now, expires_at: now + PENDING_MS, answered_at: None };
            list.push(approval.clone());
            while list.len() > KEEP {
                let Some(old) = list.iter().position(|a| !matches!(a.status, "pending" | "allowed")) else { break };
                list.remove(old);
            }
            Ok(approval)
        });
        self.changed.notify_waiters();
        made
    }

    /// The person's answer, from the app. The error carries the HTTP status.
    pub fn answer(&self, id: &str, allow: bool, presented: &str, now: u64) -> Result<Approval, (u16, String)> {
        if !self.accepts(presented) {
            return Err((403, "Only the Apparition app on this computer can answer.".into()));
        }
        let answered = self.with(now, |list| {
            let a = list.iter_mut().find(|a| a.id == id).ok_or((404, "That request is gone.".to_string()))?;
            if a.status != "pending" {
                return Err((409, format!("That request is already {}.", a.status)));
            }
            a.status = if allow { "allowed" } else { "refused" };
            a.answered_at = Some(now);
            if allow { a.expires_at = now + ALLOWED_MS }
            Ok(a.clone())
        });
        self.changed.notify_waiters();
        answered
    }

    /// Settles when the request is answered or expires, or after `limit`.
    pub async fn wait(&self, id: &str, limit: Duration) -> Option<Approval> {
        let deadline = tokio::time::Instant::now() + limit;
        loop {
            // Listening before looking, so an answer between the two isn't missed.
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let now = crate::auth::system_ms();
            let current = self.get(id, now)?;
            if current.status != "pending" || tokio::time::Instant::now() >= deadline {
                return Some(current);
            }
            let expiry = tokio::time::Instant::now() + Duration::from_millis(current.expires_at.saturating_sub(now) + 1);
            tokio::select! { _ = changed => {}, _ = tokio::time::sleep_until(deadline.min(expiry)) => {} }
        }
    }

    /// Uses up a yes, for exactly what was asked. Only an Ok permits the act, once.
    pub fn take(&self, id: &str, ask: &Ask, now: u64) -> Result<(), String> {
        self.with(now, |list| {
            let a = list.iter_mut().find(|a| a.id == id).ok_or("there is no such request")?;
            if !a.ask.same_as(ask) {
                return Err("that approval is for something else".to_string());
            }
            match a.status {
                "allowed" => { a.status = "used"; Ok(()) }
                other => Err(format!("that request is {other}")),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(bundle: &str) -> Ask {
        Ask { client: "agent".into(), action: "uninstall".into(), app: "App".into(), bundle_id: bundle.into(), device: "Phone".into(), udid: "U1".into(), ..Ask::default() }
    }

    #[test]
    fn only_the_answer_token_answers_and_a_yes_is_good_once_for_what_was_asked() {
        let token = AnswerToken::new();
        let approvals = Approvals::new(Some(token.clone()));
        let a = approvals.ask(ask("com.x"), 1_000).unwrap();
        assert_eq!(approvals.ask(ask("com.x"), 1_001).unwrap().id, a.id, "asked twice, one request");
        for wrong in ["", "x", AnswerToken::new().expose()] {
            assert_eq!(approvals.answer(&a.id, true, wrong, 1_002).unwrap_err().0, 403);
        }
        assert!(approvals.take(&a.id, &ask("com.x"), 1_003).unwrap_err().contains("pending"));
        assert_eq!(approvals.answer(&a.id, true, token.expose(), 1_004).unwrap().status, "allowed");
        assert_eq!(approvals.answer(&a.id, false, token.expose(), 1_005).unwrap_err().0, 409);
        assert!(approvals.take(&a.id, &ask("com.y"), 1_006).unwrap_err().contains("something else"));
        let from_elsewhere = Ask { computer: Some("PC".into()), ..ask("com.x") };
        assert!(approvals.take(&a.id, &from_elsewhere, 1_006).is_err());
        approvals.take(&a.id, &ask("com.x"), 1_007).unwrap();
        assert!(approvals.take(&a.id, &ask("com.x"), 1_008).unwrap_err().contains("used"));
    }

    #[test]
    fn no_answer_is_a_no_and_an_old_yes_runs_out() {
        let token = AnswerToken::new();
        let approvals = Approvals::new(Some(token.clone()));
        let a = approvals.ask(ask("com.x"), 0).unwrap();
        assert_eq!(approvals.get(&a.id, PENDING_MS).unwrap().status, "expired");
        assert_eq!(approvals.answer(&a.id, true, token.expose(), PENDING_MS).unwrap_err().0, 409, "too late to allow it");
        let b = approvals.ask(ask("com.x"), PENDING_MS).unwrap();
        assert_ne!(a.id, b.id);
        approvals.answer(&b.id, true, token.expose(), PENDING_MS + 1).unwrap();
        assert!(approvals.take(&b.id, &ask("com.x"), PENDING_MS + 1 + ALLOWED_MS).unwrap_err().contains("expired"));
    }

    #[test]
    fn a_store_without_a_token_can_not_be_answered() {
        let approvals = Approvals::new(None);
        let a = approvals.ask(ask("com.x"), 0).unwrap();
        assert!(!approvals.answerable());
        assert_eq!(approvals.answer(&a.id, true, "", 1).unwrap_err().0, 403);
    }

    #[test]
    fn requests_can_not_pile_up() {
        let approvals = Approvals::new(None);
        for i in 0..MAX_PENDING { approvals.ask(ask(&format!("com.x{i}")), 0).unwrap(); }
        assert!(approvals.ask(ask("com.last"), 0).is_err());
    }

    #[tokio::test]
    async fn a_waiter_hears_the_answer() {
        let token = AnswerToken::new();
        let approvals = std::sync::Arc::new(Approvals::new(Some(token.clone())));
        let a = approvals.ask(ask("com.x"), crate::auth::system_ms()).unwrap();
        assert_eq!(approvals.wait(&a.id, Duration::from_millis(20)).await.unwrap().status, "pending");
        let (waiting, id) = (approvals.clone(), a.id.clone());
        let waiter = tokio::spawn(async move { waiting.wait(&id, Duration::from_secs(20)).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        approvals.answer(&a.id, false, token.expose(), crate::auth::system_ms()).unwrap();
        assert_eq!(waiter.await.unwrap().unwrap().status, "refused");
    }

    #[test]
    fn the_token_crosses_a_pipe_and_stays_out_of_debug_output() {
        let token = AnswerToken::new();
        let read = AnswerToken::read(std::io::Cursor::new(format!("{}\nrest", token.expose()))).unwrap();
        assert!(read.matches(token.expose()));
        assert!(!format!("{token:?}").contains(token.expose()));
        assert!(AnswerToken::read(std::io::Cursor::new("short\n")).is_err());
        assert!(AnswerToken::read(std::io::Cursor::new("")).is_err());
    }
}
