//! What became of a files branch's changes, shown on GitHub
//! (docs/branches.md, "On GitHub"): the one module that calls GitHub's API.
//! Each change is a Deployment to the environment the operator names
//! (`remote.<name>.agentfsGithubEnvironment`), `queued` until it is live,
//! then `success`, or `failure` with the reason. It is made for the newest
//! commit of the pull request that merged the change, the only commit whose
//! Deployment GitHub shows on the pull request's page, else for the change's
//! own commit.
//!
//! Nothing here is a record: GitHub is asked what it shows and told only
//! what differs, so a start, a move to another node or a lost answer is made
//! good by the next call. What was asked is kept in memory to ask less.
//! GitHub keeps no Deployment unique, so each one a commit has in the
//! environment, whoever made it, gets the status. A `failure` there is final,
//! as a refusal is: the refused change of a pull request of several may be
//! older than those shown.

use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use agentfs_contracts::branch::{Change, ChangeStatus, HostStatus, HostUntold};
use agentfs_contracts::replication::{CommitId, RemoteSpec};
use serde_json::{Value, json};

use crate::credentials::CredentialFile;
use crate::program::percent_encode;
use crate::remote_url::{self, Transport};

/// The longest one request takes.
const TIMEOUT: Duration = Duration::from_secs(15);

/// GitHub may know late which pull request a commit came from: it is asked
/// again after this long, then after twice as long each time.
const SOON: Duration = Duration::from_secs(5);

/// How often it is asked until a commit still with no pull request was pushed
/// without one: over 35 seconds.
const ASKS: u32 = 4;

/// The longest wait GitHub is granted; its limits are by the hour.
const LONGEST_WAIT: Duration = Duration::from_secs(3600);

/// The most Deployments one page lists.
const PAGE: usize = 100;

/// The longest description GitHub takes, in characters.
const DESCRIPTION: usize = 140;

/// Why no status can be shown for a remote.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct NoGitHub(String);

/// One repository's Deployments in one environment.
pub struct GitHub {
    agent: ureq::Agent,
    /// `<owner>/<name>`.
    repository: String,
    /// Its page.
    site: String,
    branch: String,
    environment: String,
    login: Login,
    /// Where each change is shown, once asked.
    shown_on: HashMap<CommitId, ShownOn>,
    /// [`SOON`], but in a test.
    soon: Duration,
    /// What each commit was last told, or already said.
    told: HashMap<String, State>,
}

/// The API's URL and the token for it, read again for each request.
type Login = Box<dyn Fn() -> Result<(String, String), String> + Send>;

enum ShownOn {
    Commit(String),
    /// No pull request was known, when last asked and how often.
    NoneAt(Instant, u32),
}

/// A Deployment's state, worst first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum State {
    Failure,
    Queued,
    Success,
}

impl State {
    fn name(self) -> &'static str {
        match self {
            Self::Failure => "failure",
            Self::Queued => "queued",
            Self::Success => "success",
        }
    }
}

/// Why a call came to nothing.
enum Failed {
    /// GitHub refused this one change; another may pass.
    Change(String),
    /// Nothing more is asked for now.
    All(HostUntold),
}

impl From<String> for Failed {
    fn from(why: String) -> Self {
        Self::All(HostUntold {
            why,
            retry_after: None,
        })
    }
}

impl GitHub {
    /// The status of `spec`'s files branch, none where its settings name no
    /// environment. Talks to nobody.
    ///
    /// # Errors
    ///
    /// [`NoGitHub`]: a remote that is no `https://<host>/<owner>/<name>`, has
    /// no login, or whose client cannot be made.
    pub fn bind(spec: &RemoteSpec) -> Option<Result<Self, NoGitHub>> {
        let files = spec.branch.as_ref()?;
        let environment = files.github_environment.as_ref()?;
        Some(Self::bound(spec, files.branch.as_str(), environment))
    }

    fn bound(spec: &RemoteSpec, branch: &str, environment: &str) -> Result<Self, NoGitHub> {
        let url = spec.push_url.as_str();
        if remote_url::transport(url) != Transport::Https {
            return Err(NoGitHub("the remote's url is not https://".into()));
        }
        let Some(file) = &spec.files.credentials else {
            return Err(NoGitHub("the remote has no agentfsCredentials".into()));
        };
        let path = repository(url).ok_or_else(|| {
            NoGitHub("the remote's url is not https://<host>/<owner>/<repository>".into())
        })?;
        let Some(host) = remote_url::authority(url) else {
            return Err(NoGitHub("the remote's url names no host".into()));
        };
        let agent = crate::http::agent(spec, TIMEOUT).map_err(|e| NoGitHub(e.to_string()))?;
        let file = CredentialFile::new(file, url);
        let remote = url.to_owned();
        Ok(Self {
            agent,
            site: format!("https://{host}/{path}"),
            repository: path,
            branch: branch.to_owned(),
            environment: environment.to_owned(),
            login: Box::new(move || file.github(&remote).map_err(|e| e.to_string())),
            shown_on: HashMap::new(),
            soon: SOON,
            told: HashMap::new(),
        })
    }

    /// One request of the repository's `path`, a `POST` with a `body`.
    fn call(&self, path: &str, body: Option<&Value>) -> Result<Value, Failed> {
        let (api, token) = (self.login)()?;
        let url = format!("{api}/repos/{}/{path}", self.repository);
        let failed = |e: &dyn std::fmt::Display| format!("{url}: {e}");
        let headers = [
            ("Authorization", format!("Bearer {token}")),
            ("Accept", "application/vnd.github+json".to_owned()),
            ("X-GitHub-Api-Version", "2022-11-28".to_owned()),
            ("User-Agent", "agentfs".to_owned()),
        ];
        let answer = match body {
            None => headers
                .iter()
                .fold(self.agent.get(&url), |r, (k, v)| r.header(*k, v))
                .call(),
            Some(body) => headers
                .iter()
                .fold(self.agent.post(&url), |r, (k, v)| r.header(*k, v))
                .header("Content-Type", "application/json")
                .send(body.to_string()),
        };
        let mut answer = answer.map_err(|e| failed(&e))?;
        let status = answer.status().as_u16();
        let header = |name: &str| -> Option<u64> {
            let value = answer.headers().get(name)?;
            value.to_str().ok()?.trim().parse().ok()
        };
        let asked = header("retry-after").map(Duration::from_secs);
        let spent = (header("x-ratelimit-remaining") == Some(0))
            .then(|| header("x-ratelimit-reset"))
            .flatten()
            .map(until);
        let text = answer.body_mut().read_to_string().map_err(|e| failed(&e))?;
        let read: Result<Value, _> = serde_json::from_str(&text);
        if (200..300).contains(&status) {
            return Ok(read.map_err(|e| failed(&e))?);
        }
        let said = read.ok();
        let said = match status {
            300..400 => Some("moved: the remote's url has to name where it is now"),
            _ => said.as_ref().and_then(|said| said["message"].as_str()),
        };
        let why = failed(&format!("{status}: {}", said.unwrap_or("no reason given")));
        Err(match status {
            409 | 422 => Failed::Change(why),
            _ => Failed::All(HostUntold {
                why,
                retry_after: asked.or(spent).map(|wait| wait.min(LONGEST_WAIT)),
            }),
        })
    }

    /// The commit whose Deployment shows `change`: the newest one of the
    /// pull request that merged it into the branch, else its own. While
    /// GitHub may still come to know of a pull request, or the change waits
    /// with none, how long until it is asked again.
    fn shown_on(&mut self, change: &Change) -> Result<Result<String, Duration>, Failed> {
        let soon = self.soon;
        let wait = |asks: u32| soon * (1 << (asks.clamp(1, ASKS - 1) - 1));
        let asks = match self.shown_on.get(&change.commit) {
            Some(ShownOn::Commit(commit)) => return Ok(Ok(commit.clone())),
            Some(ShownOn::NoneAt(at, asks)) => {
                let left = wait(*asks).saturating_sub(at.elapsed());
                if !left.is_zero() {
                    return Ok(Err(left));
                }
                asks.saturating_add(1)
            }
            None => 1,
        };
        let pulls = self.call(&format!("commits/{}/pulls", change.commit), None)?;
        let merged = pulls.as_array().into_iter().flatten().find(|pull| {
            pull["merged_at"].is_string() && pull["base"]["ref"] == self.branch.as_str()
        });
        let commit = match merged.and_then(|pull| pull["head"]["sha"].as_str()) {
            Some(head) => head.to_owned(),
            None if asks >= ASKS && change.status != ChangeStatus::Waiting => {
                change.commit.to_string()
            }
            None => {
                let none = ShownOn::NoneAt(Instant::now(), asks);
                self.shown_on.insert(change.commit, none);
                return Ok(Err(wait(asks)));
            }
        };
        let known = ShownOn::Commit(commit.clone());
        self.shown_on.insert(change.commit, known);
        Ok(Ok(commit))
    }

    /// The Deployments of `commit` in the environment.
    fn deployments(&self, commit: &str) -> Result<Vec<u64>, Failed> {
        let found = self.call(
            &format!(
                "deployments?sha={commit}&environment={}&per_page={PAGE}",
                percent_encode(&self.environment)
            ),
            None,
        )?;
        let ids = found.as_array().into_iter().flatten();
        Ok(ids.filter_map(|one| one["id"].as_u64()).collect())
    }

    fn deploy(&self, commit: &str) -> Result<u64, Failed> {
        let made = self.call(
            "deployments",
            Some(&json!({
                "ref": commit,
                "environment": self.environment,
                "description": "A change to the live files",
                "auto_merge": false,
                "required_contexts": [],
            })),
        )?;
        let id = made["id"].as_u64();
        Ok(id.ok_or_else(|| format!("{}: a deployment with no id", self.repository))?)
    }

    /// `status` shown on `commit`; the state GitHub shows now.
    fn tell(
        &self,
        commit: &str,
        state: State,
        status: &ChangeStatus,
        stopped: &dyn Fn() -> bool,
    ) -> Result<State, Failed> {
        let path = |id: u64| format!("deployments/{id}/statuses");
        let deployments = self.deployments(commit)?;
        if deployments.is_empty() && !stopped() {
            let id = self.deploy(commit)?;
            self.call(&path(id), Some(&self.status(state, status)))?;
            return Ok(state);
        }
        let mut shown = state;
        for id in deployments {
            if stopped() {
                break;
            }
            let newest = self.call(&format!("{}?per_page=1", path(id)), None)?;
            let newest = &newest[0]["state"];
            if *newest == State::Failure.name() {
                shown = State::Failure;
            } else if *newest != state.name() {
                self.call(&path(id), Some(&self.status(state, status)))?;
            }
        }
        Ok(shown)
    }

    fn status(&self, state: State, status: &ChangeStatus) -> Value {
        let (description, told_by) = match status {
            ChangeStatus::Waiting => ("Not live yet".to_owned(), None),
            ChangeStatus::Live { told_by } => ("Live".to_owned(), Some(told_by)),
            ChangeStatus::Refused { told_by, why } => {
                (short(format!("Not live: {why}")), Some(told_by))
            }
        };
        let mut body = json!({
            "state": state.name(),
            "description": description,
            // Every landed change stays live: a newer one retires none.
            "auto_inactive": false,
        });
        if let Some(commit) = told_by {
            body["log_url"] = format!("{}/commit/{commit}", self.site).into();
        }
        body
    }
}

impl HostStatus for GitHub {
    fn show(
        &mut self,
        changes: &[Change],
        stopped: &dyn Fn() -> bool,
    ) -> Result<Option<Duration>, HostUntold> {
        let (mut again, mut untold) = (None::<Duration>, None);
        self.shown_on
            .retain(|commit, _| changes.iter().any(|change| change.commit == *commit));
        // Rebased, one pull request is several changes: the worst speaks
        // for it, the newest of those as bad.
        let mut wanted: Vec<(String, State, &ChangeStatus)> = Vec::new();
        // The publishes that refused a change not known to be any pull
        // request's yet: it may be one they say landed.
        let mut unsure = Vec::new();
        for change in changes {
            if stopped() {
                return Ok(None);
            }
            let commit = match self.shown_on(change) {
                Ok(Ok(commit)) => commit,
                Ok(Err(wait)) => {
                    if let ChangeStatus::Refused { told_by, .. } = change.status {
                        unsure.push(told_by);
                    }
                    again = Some(again.map_or(wait, |again| again.min(wait)));
                    continue;
                }
                // The host no longer has the commit: there is nothing to
                // show it on.
                Err(Failed::Change(_)) => continue,
                Err(Failed::All(why)) => return Err(why),
            };
            let state = match change.status {
                ChangeStatus::Waiting => State::Queued,
                ChangeStatus::Live { .. } => State::Success,
                ChangeStatus::Refused { .. } => State::Failure,
            };
            match wanted.iter_mut().find(|(at, ..)| *at == commit) {
                Some(known) if state <= known.1 => *known = (commit, state, &change.status),
                Some(_) => {}
                None => wanted.push((commit, state, &change.status)),
            }
        }
        wanted.retain(|(.., status)| match status {
            ChangeStatus::Live { told_by } => !unsure.contains(told_by),
            _ => true,
        });
        self.told
            .retain(|commit, _| wanted.iter().any(|(at, ..)| at == commit));
        for (commit, state, status) in wanted {
            let told = self.told.get(&commit).copied();
            if told == Some(state) || told == Some(State::Failure) {
                continue;
            }
            if stopped() {
                return Ok(None);
            }
            match self.tell(&commit, state, status, stopped) {
                Ok(shown) => {
                    self.told.insert(commit, shown);
                }
                Err(Failed::Change(why)) => {
                    untold.get_or_insert(HostUntold {
                        why,
                        retry_after: None,
                    });
                }
                Err(Failed::All(why)) => return Err(why),
            }
        }
        untold.map_or(Ok(again), Err)
    }
}

/// `<owner>/<name>` of a repository's URL; none for any other path.
fn repository(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let (_, path) = rest.split_once('/')?;
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.split_once('/')?;
    let word = |word: &str| {
        !word.is_empty()
            && !matches!(word, "." | "..")
            && word
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    (word(owner) && word(name)).then(|| path.to_owned())
}

/// `text`, its end cut where it is longer than GitHub takes.
fn short(text: String) -> String {
    if text.chars().count() <= DESCRIPTION {
        return text;
    }
    text.chars().take(DESCRIPTION - 1).chain(['…']).collect()
}

/// How long until `at`, in Unix seconds.
fn until(at: u64) -> Duration {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    Duration::from_secs(at).saturating_sub(now.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead as _, Read as _, Write as _};
    use std::sync::{Arc, Mutex};

    fn c(n: u8) -> CommitId {
        CommitId::from_bytes([n; 20])
    }

    /// GitHub as far as these calls go: what it holds and was asked.
    #[derive(Default)]
    struct Fake {
        /// The pull requests of each commit.
        pulls: HashMap<String, Value>,
        /// Each Deployment: its commit, environment and states, newest last.
        deployments: Vec<(String, String, Vec<Value>)>,
        /// Each request: its method and path.
        asked: Vec<String>,
        tokens: Vec<String>,
        /// Answered instead, to every request whose path holds the text.
        refuse: Option<(&'static str, &'static str)>,
    }

    impl Fake {
        fn answer(&mut self, method: &str, path: &str, body: &str) -> (String, Value) {
            self.asked.push(format!("{method} {path}"));
            if let Some((at, answer)) = self.refuse
                && path.contains(at)
            {
                return (answer.to_owned(), json!({ "message": "refused here" }));
            }
            let ok = |value| ("200 OK".to_owned(), value);
            let path = path.strip_prefix("/repos/o/r/").unwrap();
            if let Some(commit) = path.strip_prefix("commits/") {
                let commit = commit.strip_suffix("/pulls").unwrap();
                return ok(self.pulls.get(commit).cloned().unwrap_or(json!([])));
            }
            let body: Value = serde_json::from_str(body).unwrap_or_default();
            if method == "POST" && path == "deployments" {
                assert_eq!(body["auto_merge"], false);
                assert_eq!(body["required_contexts"], json!([]));
                let text = |key: &str| body[key].as_str().unwrap().to_owned();
                self.deployments
                    .push((text("ref"), text("environment"), vec![]));
                return ok(json!({ "id": self.deployments.len() - 1 }));
            }
            if let Some(query) = path.strip_prefix("deployments?") {
                let found = self.deployments.iter().enumerate().filter(|(_, one)| {
                    query == format!("sha={}&environment=live%20site&per_page=100", one.0)
                        && one.1 == "live site"
                });
                return ok(found.map(|(id, _)| json!({ "id": id })).collect());
            }
            let id = path.strip_prefix("deployments/").unwrap();
            let (id, rest) = id.split_once('/').unwrap();
            let states = &mut self.deployments[id.parse::<usize>().unwrap()].2;
            if method == "POST" {
                assert_eq!(rest, "statuses");
                assert_eq!(body["auto_inactive"], false);
                states.push(body);
                return ok(json!({}));
            }
            assert_eq!(rest, "statuses?per_page=1");
            ok(states.last().map_or(json!([]), |last| json!([last])))
        }

        /// What `commit`'s Deployments say: state and description, oldest
        /// first.
        fn says(&self, commit: &str) -> Vec<Vec<(&str, &str)>> {
            fn said(one: &Value) -> (&str, &str) {
                (
                    one["state"].as_str().unwrap_or_default(),
                    one["description"].as_str().unwrap_or_default(),
                )
            }
            self.deployments
                .iter()
                .filter(|(at, ..)| at == commit)
                .map(|(.., states)| states.iter().map(said).collect())
                .collect()
        }
    }

    fn serve(fake: &Arc<Mutex<Fake>>) -> GitHub {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let host = format!("http://{}", listener.local_addr().unwrap());
        let served = Arc::clone(fake);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let stream = stream.unwrap();
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let (mut head, mut line) = (Vec::new(), String::new());
                while reader.read_line(&mut line).unwrap() > 2 {
                    head.push(line.trim().to_owned());
                    line.clear();
                }
                let value = |name: &str| {
                    head.iter().find_map(|line| {
                        let (key, value) = line.split_once(": ")?;
                        key.eq_ignore_ascii_case(name).then(|| value.to_owned())
                    })
                };
                let length = value("content-length").map_or(0, |n| n.parse().unwrap());
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let mut words = head[0].split(' ');
                let (method, path) = (words.next().unwrap(), words.next().unwrap());
                let mut fake = served.lock().unwrap();
                fake.tokens.push(value("authorization").unwrap());
                let body = String::from_utf8(body).unwrap();
                let (status, answer) = fake.answer(method, path, &body);
                let answer = answer.to_string();
                write!(
                    &stream,
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .unwrap();
            }
        });
        GitHub {
            agent: ureq::Agent::config_builder()
                .http_status_as_error(false)
                .max_redirects(0)
                .build()
                .new_agent(),
            repository: "o/r".into(),
            site: "https://github.com/o/r".into(),
            branch: "main".into(),
            environment: "live site".into(),
            login: Box::new(move || Ok((host.clone(), "a-token".into()))),
            shown_on: HashMap::new(),
            soon: Duration::ZERO,
            told: HashMap::new(),
        }
    }

    fn change(commit: u8, status: ChangeStatus) -> Change {
        Change {
            commit: c(commit),
            status,
        }
    }

    fn live(by: u8) -> ChangeStatus {
        ChangeStatus::Live { told_by: c(by) }
    }

    fn refused(by: u8, why: &str) -> ChangeStatus {
        ChangeStatus::Refused {
            told_by: c(by),
            why: why.into(),
        }
    }

    fn pull(head: &str, base: &str, merged: Option<&str>) -> Value {
        json!({ "merged_at": merged, "base": { "ref": base }, "head": { "sha": head } })
    }

    /// `commit` came from a merged pull request whose newest commit is
    /// `head`.
    fn merged(fake: &Arc<Mutex<Fake>>, commit: u8, head: &str) {
        let pulls = json!([pull(head, "main", Some("2027-01-01"))]);
        let mut fake = fake.lock().unwrap();
        fake.pulls.insert(c(commit).to_string(), pulls);
    }

    const GO_ON: &dyn Fn() -> bool = &|| false;

    /// A merged pull request's newest commit shows the change, whatever other
    /// pull request names it; a commit pushed with none shows its own.
    #[test]
    fn a_change_is_shown_on_the_pull_request_that_merged_it() {
        let fake = Arc::new(Mutex::new(Fake::default()));
        fake.lock().unwrap().pulls.insert(
            c(1).to_string(),
            json!([
                pull("still-open", "main", None),
                pull("elsewhere", "other", Some("2027-01-01")),
                pull("head", "main", Some("2027-01-01")),
            ]),
        );
        let mut github = serve(&fake);
        let waiting = [change(1, ChangeStatus::Waiting)];
        github.show(&waiting, GO_ON).unwrap();
        let why = "x".repeat(200);
        let changes = [change(1, live(7)), change(2, refused(8, &why))];
        // GitHub may yet know of a pull request the second came from.
        for _ in 1..ASKS {
            assert!(github.show(&changes, GO_ON).unwrap().is_some());
            assert_eq!(fake.lock().unwrap().deployments.len(), 1);
        }
        assert_eq!(github.show(&changes, GO_ON), Ok(None));
        let fake = fake.lock().unwrap();
        assert_eq!(
            fake.says("head"),
            [[("queued", "Not live yet"), ("success", "Live")]]
        );
        let own = fake.says(&c(2).to_string());
        assert_eq!(own[0][0].0, "failure");
        assert_eq!(own[0][0].1.chars().count(), DESCRIPTION);
        assert_eq!(fake.deployments.len(), 2);
        let log = &fake.deployments[1].2[0]["log_url"];
        assert_eq!(*log, format!("https://github.com/o/r/commit/{}", c(8)));
        assert!(fake.tokens.iter().all(|token| token == "Bearer a-token"));
    }

    /// A pull request GitHub knows of late still shows the change, and it is
    /// asked no sooner than it may know more; a waiting change that has none
    /// is shown nowhere.
    #[test]
    fn a_pull_request_known_late_still_shows_the_change() {
        let fake = Arc::new(Mutex::new(Fake::default()));
        let mut github = serve(&fake);
        let waiting = [change(1, ChangeStatus::Waiting)];
        for _ in 0..=ASKS {
            assert!(github.show(&waiting, GO_ON).unwrap().is_some());
        }
        github.soon = SOON;
        let asked = fake.lock().unwrap().asked.len();
        merged(&fake, 1, "head");
        let now = [change(1, live(7))];
        let wait = github.show(&now, GO_ON).unwrap().unwrap();
        assert!(wait > SOON * 3 && wait <= SOON * 4, "{wait:?}");
        assert_eq!(fake.lock().unwrap().asked.len(), asked);
        github.soon = Duration::ZERO;
        assert_eq!(github.show(&now, GO_ON), Ok(None));
        let fake = fake.lock().unwrap();
        assert_eq!(fake.says("head"), [[("success", "Live")]]);
        assert_eq!(fake.deployments.len(), 1);
    }

    /// A pull request's refused commit that GitHub knows of late keeps the
    /// others from showing it live meanwhile; another publish's are shown.
    #[test]
    fn a_pull_request_is_not_live_while_a_refusal_has_no_place() {
        let fake = Arc::new(Mutex::new(Fake::default()));
        merged(&fake, 2, "head");
        merged(&fake, 3, "another");
        let mut github = serve(&fake);
        let changes = [
            change(1, refused(7, "no")),
            change(2, live(7)),
            change(3, live(8)),
        ];
        assert!(github.show(&changes, GO_ON).unwrap().is_some());
        assert!(fake.lock().unwrap().says("head").is_empty());
        assert_eq!(
            fake.lock().unwrap().says("another"),
            [[("success", "Live")]]
        );
        merged(&fake, 1, "head");
        assert_eq!(github.show(&changes, GO_ON), Ok(None));
        let fake = fake.lock().unwrap();
        assert_eq!(fake.says("head"), [[("failure", "Not live: no")]]);
    }

    /// A refusal stays shown once the refused change is older than those
    /// told, whether this or an earlier host showed it.
    #[test]
    fn a_refusal_is_final() {
        let fake = Arc::new(Mutex::new(Fake::default()));
        for n in [1, 2] {
            merged(&fake, n, "head");
        }
        let mut github = serve(&fake);
        let both = [change(1, refused(7, "no")), change(2, live(7))];
        github.show(&both, GO_ON).unwrap();
        github.show(&both[1..], GO_ON).unwrap();
        serve(&fake).show(&both[1..], GO_ON).unwrap();
        let fake = fake.lock().unwrap();
        assert_eq!(fake.says("head"), [[("failure", "Not live: no")]]);
    }

    /// Rebased, a pull request is several changes: the worst speaks for it,
    /// whichever of them was told last.
    #[test]
    fn the_worst_of_a_pull_requests_changes_speaks_for_it() {
        let fake = Arc::new(Mutex::new(Fake::default()));
        for n in [1, 2] {
            merged(&fake, n, "head");
        }
        let mut github = serve(&fake);
        let second = |status| [change(1, live(7)), change(2, status)];
        github.show(&second(ChangeStatus::Waiting), GO_ON).unwrap();
        github.show(&second(refused(8, "no")), GO_ON).unwrap();
        for n in [3, 4, 5] {
            merged(&fake, n, "another");
        }
        let three = [
            change(3, refused(8, "older")),
            change(4, refused(8, "newer")),
            change(5, live(8)),
        ];
        github.show(&three, GO_ON).unwrap();
        let fake = fake.lock().unwrap();
        assert_eq!(
            fake.says("head"),
            [[("queued", "Not live yet"), ("failure", "Not live: no")]]
        );
        assert_eq!(fake.says("another"), [[("failure", "Not live: newer")]]);
    }

    /// Every Deployment of the commit gets the status, one that says it
    /// already gets none, and what was told is asked no more.
    #[test]
    fn what_github_shows_already_is_left_and_every_deployment_agrees() {
        let fake = Arc::new(Mutex::new(Fake::default()));
        let at = c(1).to_string();
        let shown = json!({ "state": "success", "description": "by another" });
        for states in [vec![shown], vec![]] {
            let one = (at.clone(), "live site".to_owned(), states);
            fake.lock().unwrap().deployments.push(one);
        }
        merged(&fake, 1, &at);
        let mut github = serve(&fake);
        github.show(&[change(1, live(7))], GO_ON).unwrap();
        let asked = fake.lock().unwrap().asked.len();
        github.show(&[change(1, live(7))], GO_ON).unwrap();
        let fake = fake.lock().unwrap();
        assert_eq!(fake.asked.len(), asked, "{:?}", fake.asked);
        assert_eq!(
            fake.says(&at),
            [[("success", "by another")], [("success", "Live")]]
        );
    }

    /// A change GitHub refuses keeps no other from being told; a login it
    /// refuses, or a limit, ends the attempt with the wait it asks.
    #[test]
    fn a_refusal_costs_what_it_is_about() {
        let fake = Arc::new(Mutex::new(Fake::default()));
        for n in [1, 2] {
            merged(&fake, n, &c(n).to_string());
        }
        let mut github = serve(&fake);
        let changes = [change(1, live(7)), change(2, live(7))];
        let refuse = |refusal| fake.lock().unwrap().refuse = refusal;
        refuse(Some(("deployments?sha=0101", "422 Unprocessable Entity")));
        let untold = github.show(&changes, GO_ON).unwrap_err();
        assert!(untold.why.ends_with("422: refused here"), "{untold}");
        let said = |n: u8| !fake.lock().unwrap().says(&c(n).to_string()).is_empty();
        assert!(said(2) && !said(1));

        refuse(Some(("", "429 Too Many Requests\r\nRetry-After: 7")));
        let untold = github.show(&changes, GO_ON).unwrap_err();
        assert_eq!(untold.retry_after, Some(Duration::from_secs(7)));
        let reset =
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap() + Duration::from_secs(600);
        let limit: &'static str = Box::leak(
            format!(
                "403 Forbidden\r\nX-RateLimit-Remaining: 0\r\nX-RateLimit-Reset: {}",
                reset.as_secs()
            )
            .into_boxed_str(),
        );
        refuse(Some(("", limit)));
        let wait = github.show(&changes, GO_ON).unwrap_err().retry_after;
        assert!(wait > Some(Duration::from_secs(500)), "{wait:?}");

        refuse(Some(("", "429 Too Many Requests\r\nRetry-After: 86400")));
        let wait = github.show(&changes, GO_ON).unwrap_err().retry_after;
        assert_eq!(wait, Some(LONGEST_WAIT));
        refuse(Some(("", "301 Moved Permanently\r\nLocation: /else")));
        let untold = github.show(&changes, GO_ON).unwrap_err();
        assert!(untold.why.contains("the remote's url"), "{untold}");

        refuse(None);
        let asked = fake.lock().unwrap().asked.len();
        github.show(&changes, &|| true).unwrap();
        assert_eq!(
            fake.lock().unwrap().asked.len(),
            asked,
            "asked once stopped"
        );
        github.show(&changes, GO_ON).unwrap();
        assert!(said(1));
    }

    #[test]
    fn only_an_https_repository_with_a_login_is_bound() {
        use agentfs_contracts::branch::FilesBranch;
        use agentfs_contracts::name::{PublishedName, RemoteName};
        use agentfs_contracts::paths::TreeName;
        let bind = |url: &str, login: bool| {
            let files = FilesBranch {
                branch: PublishedName::parse("main").unwrap(),
                folder: TreeName::new("config").unwrap(),
                check: Duration::from_secs(1),
                patterns: vec![],
                github_environment: Some("live".into()),
            };
            let spec = RemoteSpec {
                name: RemoteName::parse("origin").unwrap(),
                push_url: url.to_owned(),
                published: None,
                branch: Some(files),
                push_interval: None,
                max_blob: None,
                max_push: None,
                files: agentfs_contracts::replication::CredentialFiles {
                    credentials: login.then(|| "/none".into()),
                    ..Default::default()
                },
                proxy: None,
            };
            GitHub::bind(&spec).unwrap().map(|github| github.site)
        };
        for (url, login) in [
            ("ssh://git@github.com/o/r.git", true),
            ("http://github.com/o/r.git", true),
            ("/srv/git/r.git", true),
            ("https://github.com/o", true),
            ("https://github.com/o/../r", true),
            ("https://github.com/o/r.git", false),
        ] {
            assert!(bind(url, login).is_err(), "{url}");
        }
        if cfg!(feature = "https") {
            let site = bind("https://git.example:8443/o/r.git/", true).unwrap();
            assert_eq!(site, "https://git.example:8443/o/r");
        }
    }

    /// The token goes to the API of its own host and to no other.
    #[test]
    fn a_token_goes_to_its_own_hosts_api_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("login");
        std::fs::write(&path, "username=x-access-token\npassword=tok\n").unwrap();
        for (host, api) in [
            ("github.com", "https://api.github.com"),
            ("octo.ghe.com", "https://api.octo.ghe.com"),
            ("git.example:8443", "https://git.example:8443/api/v3"),
        ] {
            let remote = format!("https://{host}/o/r.git");
            let file = CredentialFile::new(&path, &remote);
            assert_eq!(file.github(&remote).unwrap(), (api.into(), "tok".into()));
            assert!(file.github("https://else.example/o/r.git").is_err());
        }
    }
}
