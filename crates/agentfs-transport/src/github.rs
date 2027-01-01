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
//! environment, whoever made it, gets the status.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agentfs_contracts::branch::{Change, ChangeStatus, HostStatus, HostUntold};
use agentfs_contracts::replication::{CommitId, RemoteSpec};
use serde_json::{Value, json};

use crate::credentials::{CredentialFile, github_api};
use crate::remote_url::{self, Transport};

/// The longest one request takes.
const TIMEOUT: Duration = Duration::from_secs(15);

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
    /// The repository's API: `https://api.github.com/repos/<owner>/<name>`.
    repo: String,
    /// Its page.
    site: String,
    branch: String,
    environment: String,
    login: Login,
    /// The commit each change is shown on, once known.
    shown_on: HashMap<CommitId, String>,
    /// What each commit was last told, or already said.
    told: HashMap<String, State>,
}

/// Where the token comes from, read again for each request.
type Login = Box<dyn Fn() -> Result<String, String> + Send>;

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
        let (Some(api), Some(host)) = (github_api(url), remote_url::authority(url)) else {
            return Err(NoGitHub("the remote's url names no host".into()));
        };
        let agent = crate::http::agent(spec, TIMEOUT).map_err(|e| NoGitHub(e.to_string()))?;
        let file = CredentialFile::new(file, url);
        let (remote, login_api) = (url.to_owned(), api.clone());
        Ok(Self {
            agent,
            repo: format!("{api}/repos/{path}"),
            site: format!("https://{host}/{path}"),
            branch: branch.to_owned(),
            environment: environment.to_owned(),
            login: Box::new(move || {
                file.github_token(&remote, &login_api)
                    .map_err(|e| e.to_string())
            }),
            shown_on: HashMap::new(),
            told: HashMap::new(),
        })
    }

    /// One request of the repository's `path`, a `POST` with a `body`.
    fn call(&self, path: &str, body: Option<&Value>) -> Result<Value, Failed> {
        let url = format!("{}/{path}", self.repo);
        let failed = |e: &dyn std::fmt::Display| format!("{url}: {e}");
        let token = (self.login)().map_err(|e| failed(&e))?;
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
        let said = said.as_ref().and_then(|said| said["message"].as_str());
        let why = failed(&format!("{status}: {}", said.unwrap_or("no reason given")));
        Err(match status {
            409 | 422 => Failed::Change(why),
            _ => Failed::All(HostUntold {
                why,
                retry_after: asked.or(spent),
            }),
        })
    }

    /// The commit whose Deployment shows `change`: the newest one of the
    /// pull request that merged it into the branch.
    fn shown_on(&mut self, change: &Change) -> Result<String, Failed> {
        if let Some(commit) = self.shown_on.get(&change.commit) {
            return Ok(commit.clone());
        }
        let pulls = self.call(&format!("commits/{}/pulls", change.commit), None)?;
        let merged = pulls.as_array().into_iter().flatten().find(|pull| {
            pull["merged_at"].is_string() && pull["base"]["ref"] == self.branch.as_str()
        });
        let head = merged.and_then(|pull| pull["head"]["sha"].as_str());
        let commit = head.map_or_else(|| change.commit.to_string(), str::to_owned);
        // GitHub may not know a merge's pull request at once.
        if head.is_some() || change.status != ChangeStatus::Waiting {
            self.shown_on.insert(change.commit, commit.clone());
        }
        Ok(commit)
    }

    /// The Deployments of `commit` in the environment.
    fn deployments(&self, commit: &str) -> Result<Vec<u64>, Failed> {
        let found = self.call(
            &format!(
                "deployments?sha={commit}&environment={}&per_page={PAGE}",
                encode(&self.environment)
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
        Ok(id.ok_or_else(|| format!("{}: a deployment with no id", self.repo))?)
    }

    /// `status` shown on `commit`.
    fn tell(&self, commit: &str, state: State, status: &ChangeStatus) -> Result<(), Failed> {
        let mut deployments = self.deployments(commit)?;
        if deployments.is_empty() {
            deployments.push(self.deploy(commit)?);
        }
        for id in deployments {
            let path = format!("deployments/{id}/statuses");
            let newest = self.call(&format!("{path}?per_page=1"), None)?;
            if newest[0]["state"] != state.name() {
                self.call(&path, Some(&self.status(state, status)))?;
            }
        }
        Ok(())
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
    fn show(&mut self, changes: &[Change], stopped: &dyn Fn() -> bool) -> Result<(), HostUntold> {
        let mut untold = None;
        // Rebased, one pull request is several changes: the worst speaks
        // for it, the newest of those as bad.
        let mut wanted: Vec<(String, State, &ChangeStatus)> = Vec::new();
        for change in changes {
            if stopped() {
                return Ok(());
            }
            let commit = match self.shown_on(change) {
                Ok(commit) => commit,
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
        for (commit, state, status) in wanted {
            if self.told.get(&commit) == Some(&state) {
                continue;
            }
            if stopped() {
                return Ok(());
            }
            match self.tell(&commit, state, status) {
                Ok(()) => {
                    self.told.insert(commit, state);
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
        untold.map_or(Ok(()), Err)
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

/// `text` in a URL's query: its unreserved characters, every other byte
/// percent-encoded.
fn encode(text: &str) -> String {
    let byte = |b: u8| match b {
        b'-' | b'_' | b'.' | b'~' => char::from(b).to_string(),
        b if b.is_ascii_alphanumeric() => char::from(b).to_string(),
        b => format!("%{b:02X}"),
    };
    text.bytes().map(byte).collect()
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
                .build()
                .new_agent(),
            repo: format!("{host}/repos/o/r"),
            site: "https://github.com/o/r".into(),
            branch: "main".into(),
            environment: "live site".into(),
            login: Box::new(|| Ok("a-token".into())),
            shown_on: HashMap::new(),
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
        github
            .show(&[change(1, live(7)), change(2, refused(8, &why))], GO_ON)
            .unwrap();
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

    /// Rebased, a pull request is several changes: the worst speaks for it,
    /// whichever of them was told last.
    #[test]
    fn the_worst_of_a_pull_requests_changes_speaks_for_it() {
        let fake = Arc::new(Mutex::new(Fake::default()));
        for n in [1, 2] {
            let pulls = json!([pull("head", "main", Some("2027-01-01"))]);
            fake.lock().unwrap().pulls.insert(c(n).to_string(), pulls);
        }
        let mut github = serve(&fake);
        let second = |status| [change(1, live(7)), change(2, status)];
        github.show(&second(ChangeStatus::Waiting), GO_ON).unwrap();
        github.show(&second(refused(8, "no")), GO_ON).unwrap();
        let fake = fake.lock().unwrap();
        assert_eq!(
            fake.says("head"),
            [[("queued", "Not live yet"), ("failure", "Not live: no")]]
        );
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
            GitHub::bind(&spec).unwrap().map(|github| github.repo)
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
            let github = "https://api.github.com/repos/o/r";
            assert_eq!(bind("https://github.com/o/r.git", true).unwrap(), github);
            let own = "https://git.example:8443/api/v3/repos/o/r";
            assert_eq!(bind("https://git.example:8443/o/r/", true).unwrap(), own);
        }
    }

    /// The token goes to the API of its own host and to no other.
    #[test]
    fn a_token_goes_to_its_own_hosts_api_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("login");
        std::fs::write(&path, "username=x-access-token\npassword=tok\n").unwrap();
        let remote = "https://github.com/o/r.git";
        let file = CredentialFile::new(&path, remote);
        let api = github_api(remote).unwrap();
        assert_eq!(file.github_token(remote, &api).unwrap(), "tok");
        for api in [
            "https://api.github.com.example",
            "https://github.com/api/v3",
        ] {
            assert!(file.github_token(remote, api).is_err(), "{api}");
        }
        let other = "https://git.example/o/r.git";
        let api = github_api(other).unwrap();
        assert!(file.github_token(other, &api).is_err());
    }
}
