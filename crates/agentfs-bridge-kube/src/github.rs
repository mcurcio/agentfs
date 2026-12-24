//! The GitHub `Forge` (docs/bridge.md, "The forge"): GitHub's
//! REST API over ureq with the App installation token read from
//! `forge.tokenFile` at every request (whatever mints it rewrites the
//! file), and the repository's git over HTTPS with the same token, in the
//! bridge's own repository. Every read is a conditional GET
//! (`If-None-Match`, answered `304` from the copy kept with its tag); every
//! write is a create of an immutable record (a completed Check Run, a
//! comment) or a push leased on the files branch's previous tip.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agentfs_contracts::apply::ObjectId;
use agentfs_contracts::bridge::{
    BindingDigest, CheckInput, CheckVerdict, Forge, MAX_RUNS, Preview, PreviewKey, Previewed,
    ROOT_TRAILER, Request, RequestId, Review, ReviewState, ReviewerId, Runs,
};
use agentfs_contracts::replication::CommitId;
use agentfs_transport::inbox::Producer;
use serde_json::{Value, json};

use crate::config::ForgeConfig;
use crate::metrics::Metrics;

/// The name of a preview's Check Run.
pub const PREVIEW_RUN: &str = "agentfs-bridge/preview";
/// The name of a check's Check Run.
pub const CHECK_RUN: &str = "agentfs-bridge/check";
/// Where the bridge fetches a request's head.
const PULL_REF: &str = "refs/bridge/pull";
/// Where the bridge fetches the files branch.
pub const FILES_REF: &str = "refs/bridge/files";
/// A Check Run's text is cut here, saying so.
const MAX_TEXT: usize = 64 << 10;
/// One page of a listing.
const PER_PAGE: usize = 100;
/// The longest answer read.
const MAX_BODY: u64 = 16 << 20;
/// How long one request may take.
const TIMEOUT: Duration = Duration::from_secs(60);

/// The forge failed: no answer, an answer other than the call's success,
/// or `git`.
#[derive(Debug, thiserror::Error)]
pub enum ForgeError {
    #[error("{0}: no answer: {1}")]
    Unreached(String, String),
    #[error("{what} answered {status}: {message}")]
    Refused {
        what: String,
        status: u16,
        message: String,
    },
    #[error("{0}")]
    Format(String),
    #[error("the token file {0}: {1}")]
    Token(PathBuf, String),
    #[error(transparent)]
    Git(#[from] agentfs_transport::inbox::InboxError),
}

/// A kept answer: its tag and its body.
struct Kept {
    etag: String,
    body: Value,
}

/// GitHub, as one bridge reads and writes one repository.
pub struct GitHub {
    config: ForgeConfig,
    api: String,
    agent: ureq::Agent,
    git: Producer,
    kept: HashMap<String, Kept>,
    /// The requests returned before: each is read again by number until it
    /// is closed, so a closed or retargeted request is seen once more.
    seen: BTreeSet<RequestId>,
    app_id: Option<u64>,
    bot: Option<ReviewerId>,
    skew: i64,
    metrics: Arc<Metrics>,
}

impl fmt::Debug for GitHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitHub")
            .field("api", &self.api)
            .field("repository", &self.config.repository)
            .finish_non_exhaustive()
    }
}

impl GitHub {
    /// GitHub for `config`, its git run in the bridge's repository `repo`,
    /// whose configuration this sets: the token as the credential of the
    /// forge's host, and `forge.caFile` as its CA.
    ///
    /// # Errors
    ///
    /// [`ForgeError`]: the CA file, or `git config`.
    pub fn new(
        config: ForgeConfig,
        repo: &Path,
        metrics: Arc<Metrics>,
    ) -> Result<Self, ForgeError> {
        let mut builder = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .https_only(true)
            .max_redirects(0)
            .timeout_global(Some(TIMEOUT));
        builder = builder.tls_config(tls(config.ca_file.as_deref())?);
        let agent = builder.build().new_agent();
        let git = Producer::new(repo);
        let host = config.url.trim_end_matches('/').to_owned();
        let token = shell_quote(&config.token_file.display().to_string());
        let helper = format!(
            "!f() {{ test \"$1\" = get && printf 'username=x-access-token\\npassword=%s\\n' \"$(cat {token})\"; }}; f"
        );
        git.git(
            &["config", &format!("credential.{host}.helper"), &helper],
            None,
            b"",
        )?;
        if let Some(ca) = &config.ca_file {
            git.git(
                &[
                    "config",
                    &format!("http.{host}/.sslCAInfo"),
                    &ca.display().to_string(),
                ],
                None,
                b"",
            )?;
        }
        Ok(Self {
            api: config.api(),
            config,
            agent,
            git,
            kept: HashMap::new(),
            seen: BTreeSet::new(),
            app_id: None,
            bot: None,
            skew: 0,
            metrics,
        })
    }

    /// The App's id and its bot's account id, read once from the forge.
    ///
    /// # Errors
    ///
    /// [`ForgeError`].
    pub fn discover(&mut self) -> Result<(), ForgeError> {
        let app = self.config.app.clone();
        let found = self
            .get(&format!("/apps/{app}"))?
            .ok_or_else(|| ForgeError::Format(format!("the App {app} is not on the forge")))?;
        self.app_id = found.get("id").and_then(Value::as_u64);
        let bot = self
            .get(&format!("/users/{app}%5Bbot%5D"))?
            .ok_or_else(|| ForgeError::Format(format!("the App {app} has no bot account")))?;
        self.bot = bot.get("id").and_then(Value::as_u64).map(ReviewerId);
        if self.app_id.is_none() || self.bot.is_none() {
            return Err(ForgeError::Format(format!(
                "the App {app}: no id in the forge's answer"
            )));
        }
        Ok(())
    }

    /// The bridge's bot account.
    pub fn bot(&self) -> ReviewerId {
        self.bot.unwrap_or(ReviewerId(0))
    }

    /// The forge's clock less the bridge's, in seconds, as last measured.
    pub fn skew_seconds(&self) -> i64 {
        self.skew
    }

    /// The request's head and the files branch fetched into the bridge's
    /// repository.
    ///
    /// # Errors
    ///
    /// [`ForgeError::Git`].
    pub fn fetch(&mut self, request: Option<RequestId>) -> Result<(), ForgeError> {
        let url = self.config.git_url();
        let files = format!("+refs/heads/{}:{FILES_REF}", self.config.branch);
        let out = self
            .git
            .output(&["fetch", "--quiet", "--no-tags", &url, &files], None, b"")?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        // A files branch not made yet is no failure: the first projection
        // makes it.
        if !out.status.success() && !stderr.contains("couldn't find remote ref") {
            return Err(agentfs_transport::inbox::InboxError::Git {
                command: "fetch".to_owned(),
                stderr: stderr.trim().to_owned(),
            }
            .into());
        }
        if let Some(request) = request {
            let head = format!("+refs/pull/{request}/head:{PULL_REF}/{request}");
            self.git
                .git(&["fetch", "--quiet", "--no-tags", &url, &head], None, b"")?;
        }
        Ok(())
    }

    /// The root a projection names (its `Agentfs-Root` trailer), from the
    /// bridge's repository.
    ///
    /// # Errors
    ///
    /// [`ForgeError::Git`].
    pub fn projected_root(&self, tip: CommitId) -> Result<Option<CommitId>, ForgeError> {
        let out = self.git.git(
            &[
                "log",
                "-1",
                &format!("--format=%(trailers:key={ROOT_TRAILER},valueonly)"),
                &tip.to_string(),
            ],
            None,
            b"",
        )?;
        Ok(out.lines().next().and_then(|l| l.trim().parse().ok()))
    }

    fn token(&self) -> Result<String, ForgeError> {
        let file = &self.config.token_file;
        let token = std::fs::read_to_string(file)
            .map_err(|e| ForgeError::Token(file.clone(), e.to_string()))?;
        let token = token.trim().to_owned();
        if token.is_empty() {
            return Err(ForgeError::Token(file.clone(), "empty".to_owned()));
        }
        Ok(token)
    }

    /// One request: its status, headers' tag and date, and body.
    fn send(
        &mut self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        etag: Option<&str>,
    ) -> Result<(u16, Option<String>, Value), ForgeError> {
        let url = format!("{}{path}", self.api);
        let token = self.token()?;
        let unreached = |e: ureq::Error| ForgeError::Unreached(url.clone(), e.to_string());
        let result = match method {
            "GET" => {
                let mut request = self
                    .agent
                    .get(&url)
                    .header("authorization", format!("Bearer {token}"))
                    .header("accept", "application/vnd.github+json")
                    .header("x-github-api-version", "2022-11-28")
                    .header("user-agent", "agentfs-bridge");
                if let Some(etag) = etag {
                    request = request.header("if-none-match", etag);
                }
                request.call()
            }
            _ => self
                .agent
                .post(&url)
                .header("authorization", format!("Bearer {token}"))
                .header("accept", "application/vnd.github+json")
                .header("x-github-api-version", "2022-11-28")
                .header("user-agent", "agentfs-bridge")
                .content_type("application/json")
                .send(body.map(Value::to_string).unwrap_or_default()),
        };
        let mut response = match result {
            Ok(response) => response,
            Err(e) => {
                self.metrics.forge_read("error");
                return Err(unreached(e));
            }
        };
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned)
        };
        let tag = header("etag");
        if let Some(date) = header("date").and_then(|d| http_date(&d)) {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
            self.skew = date - now;
            self.metrics.forge_skew(self.skew);
        }
        self.metrics.forge_read(match status {
            200..=299 => "ok",
            304 => "not_modified",
            404 => "not_found",
            _ => "refused",
        });
        let text = response
            .body_mut()
            .with_config()
            .limit(MAX_BODY)
            .read_to_string()
            .map_err(unreached)?;
        let body = serde_json::from_str(&text).unwrap_or(Value::Null);
        Ok((status, tag, body))
    }

    /// A conditional GET: the kept body on `304`; none on `404`.
    fn get(&mut self, path: &str) -> Result<Option<Value>, ForgeError> {
        let etag = self.kept.get(path).map(|k| k.etag.clone());
        let (status, tag, body) = self.send("GET", path, None, etag.as_deref())?;
        match status {
            200 => {
                if let Some(etag) = tag {
                    self.kept.insert(
                        path.to_owned(),
                        Kept {
                            etag,
                            body: body.clone(),
                        },
                    );
                }
                Ok(Some(body))
            }
            304 => Ok(self.kept.get(path).map(|k| k.body.clone())),
            404 => Ok(None),
            _ => Err(refused("GET", path, status, &body)),
        }
    }

    fn post(&mut self, path: &str, body: &Value) -> Result<Value, ForgeError> {
        let (status, _, answer) = self.send("POST", path, Some(body), None)?;
        match status {
            200..=299 => Ok(answer),
            _ => Err(refused("POST", path, status, &answer)),
        }
    }

    /// Every item of a paged listing at `path` (which carries a query),
    /// up to `bound` items: `key` names the items' array, else the answer is
    /// the array. The total the first page names, when it names one.
    fn pages(
        &mut self,
        path: &str,
        key: Option<&str>,
        bound: usize,
    ) -> Result<(Vec<Value>, Option<u64>), ForgeError> {
        let mut items = Vec::new();
        let mut total = None;
        for page in 1.. {
            let join = if path.contains('?') { '&' } else { '?' };
            let Some(body) = self.get(&format!("{path}{join}per_page={PER_PAGE}&page={page}"))?
            else {
                break;
            };
            if total.is_none() {
                total = body.get("total_count").and_then(Value::as_u64);
            }
            let list = match key {
                Some(key) => body.get(key).cloned().unwrap_or(Value::Null),
                None => body,
            };
            let list = list.as_array().cloned().unwrap_or_default();
            let n = list.len();
            items.extend(list);
            if n < PER_PAGE || items.len() >= bound {
                break;
            }
        }
        Ok((items, total))
    }

    fn repo(&self) -> &str {
        &self.config.repository
    }

    /// The runs named `name` of the bridge's own suite on `head`.
    fn runs(&mut self, head: CommitId, name: &str) -> Result<Runs<Value>, ForgeError> {
        let app = self.app_id.unwrap_or(0);
        let repo = self.repo().to_owned();
        let (suites, total) = self.pages(
            &format!("/repos/{repo}/commits/{head}/check-suites?app_id={app}"),
            Some("check_suites"),
            MAX_RUNS,
        )?;
        let ours: Vec<u64> = suites
            .iter()
            .filter(|s| s.pointer("/app/id").and_then(Value::as_u64) == Some(app))
            .filter_map(|s| s.get("id").and_then(Value::as_u64))
            .collect();
        let listed = u64::try_from(suites.len()).unwrap_or(u64::MAX);
        let at_bound = total.unwrap_or(listed) >= MAX_RUNS as u64;
        if ours.is_empty() {
            return Ok(Runs {
                runs: Vec::new(),
                complete: !at_bound,
            });
        }
        let mut runs = Vec::new();
        for suite in ours {
            let (found, _) = self.pages(
                &format!(
                    "/repos/{repo}/check-suites/{suite}/check-runs?check_name={}&filter=all",
                    name.replace('/', "%2F")
                ),
                Some("check_runs"),
                MAX_RUNS,
            )?;
            runs.extend(found);
        }
        Ok(Runs {
            runs,
            complete: true,
        })
    }

    /// A completed run of `name` on `head`, never updated.
    fn post_run(&mut self, head: CommitId, run: &Run<'_>) -> Result<(), ForgeError> {
        let Run {
            name,
            conclusion,
            external_id,
            title,
            summary,
            text,
        } = run;
        let repo = self.repo().to_owned();
        self.post(
            &format!("/repos/{repo}/check-runs"),
            &json!({
                "name": name,
                "head_sha": head.to_string(),
                "status": "completed",
                "conclusion": conclusion,
                "external_id": external_id,
                "output": {
                    "title": title,
                    "summary": cut(summary),
                    "text": cut(text),
                },
            }),
        )?;
        Ok(())
    }
}

/// A completed run's fields.
struct Run<'a> {
    name: &'a str,
    conclusion: &'a str,
    external_id: &'a str,
    title: &'a str,
    summary: &'a str,
    text: &'a str,
}

/// The TLS settings: `ca`'s certificates, else the system's.
fn tls(ca: Option<&Path>) -> Result<ureq::tls::TlsConfig, ForgeError> {
    use ureq::tls::{PemItem, RootCerts, TlsConfig, TlsProvider, parse_pem};
    let roots = match ca {
        Some(ca) => {
            let unreadable =
                |why: String| ForgeError::Format(format!("forge.caFile {}: {why}", ca.display()));
            let pem = std::fs::read(ca).map_err(|e| unreadable(e.to_string()))?;
            let certs: Vec<_> = parse_pem(&pem)
                .filter_map(|item| match item {
                    Ok(PemItem::Certificate(cert)) => Some(cert),
                    _ => None,
                })
                .collect();
            if certs.is_empty() {
                return Err(unreadable("no certificate".into()));
            }
            RootCerts::Specific(Arc::new(certs))
        }
        None => RootCerts::PlatformVerifier,
    };
    Ok(TlsConfig::builder()
        .provider(TlsProvider::NativeTls)
        .root_certs(roots)
        .build())
}

fn refused(method: &str, path: &str, status: u16, body: &Value) -> ForgeError {
    ForgeError::Refused {
        what: format!("{method} {path}"),
        status,
        message: body
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    }
}

/// `text` within a Check Run's bound, saying so when it is cut.
fn cut(text: &str) -> String {
    if text.len() <= MAX_TEXT {
        return text.to_owned();
    }
    let mut end = MAX_TEXT - 64;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n\n(cut at {} of {} bytes)",
        &text[..end],
        end,
        text.len()
    )
}

/// `text` in single quotes for `sh`.
fn shell_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// Seconds since the epoch of an RFC 3339 time (`2026-12-24T01:02:03Z`).
pub fn rfc3339(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.timestamp())
}

/// Seconds since the epoch of an HTTP date (`Thu, 24 Dec 2026 01:02:03 GMT`).
pub fn http_date(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc2822(text)
        .ok()
        .map(|t| t.timestamp())
}

fn commit_of(value: Option<&Value>) -> Option<CommitId> {
    value?.as_str()?.parse().ok()
}

fn object_of(text: &str) -> Option<ObjectId> {
    let commit: CommitId = text.parse().ok()?;
    Some(ObjectId::from_bytes(*commit.as_bytes()))
}

/// A pull request's JSON as a [`Request`]; `branch` is the files branch.
pub fn request_of(pull: &Value, branch: &str) -> Option<Request> {
    Some(Request {
        id: RequestId(pull.get("number")?.as_u64()?),
        author: ReviewerId(pull.pointer("/user/id")?.as_u64()?),
        head: commit_of(pull.pointer("/head/sha"))?,
        on_files_branch: pull.pointer("/base/ref")?.as_str()? == branch,
        open: pull.get("state")?.as_str()? == "open",
    })
}

/// A review's JSON as a [`Review`]: by an App when its author is a bot or
/// an App made it for its author (`performed_via_github_app`).
pub fn review_of(review: &Value) -> Option<Review> {
    let state = match review.get("state")?.as_str()? {
        "APPROVED" => ReviewState::Approved,
        "CHANGES_REQUESTED" => ReviewState::ChangesRequested,
        "COMMENTED" => ReviewState::Commented,
        "DISMISSED" => ReviewState::Dismissed,
        _ => ReviewState::Pending,
    };
    let by_app = review.pointer("/user/type").and_then(Value::as_str) == Some("Bot")
        || review
            .get("performed_via_github_app")
            .is_some_and(|app| !app.is_null());
    Some(Review {
        id: review.get("id")?.as_u64()?,
        user: ReviewerId(review.pointer("/user/id")?.as_u64()?),
        state,
        commit_id: commit_of(review.get("commit_id"))?,
        submitted_at: review
            .get("submitted_at")
            .and_then(Value::as_str)
            .and_then(rfc3339)
            .unwrap_or(i64::MAX),
        by_app,
    })
}

/// A preview run's record: `external_id` `<binding>:<input>`.
pub fn preview_of(run: &Value) -> Option<Preview> {
    let (binding, input) = run.get("external_id")?.as_str()?.split_once(':')?;
    Some(Preview {
        key: PreviewKey {
            binding: BindingDigest(object_of(binding)?),
            input: CheckInput(object_of(input)?),
        },
        started_at: rfc3339(run.get("started_at")?.as_str()?)?,
    })
}

/// A check run's record: `external_id` `<input>`, passed on `success`.
pub fn check_of(run: &Value) -> Option<CheckVerdict> {
    Some(CheckVerdict {
        input: CheckInput(object_of(run.get("external_id")?.as_str()?)?),
        passed: run.get("conclusion")?.as_str()? == "success",
    })
}

impl Forge for GitHub {
    type Error = ForgeError;

    fn requests(&mut self) -> Result<Vec<Request>, ForgeError> {
        let repo = self.repo().to_owned();
        let branch = self.config.branch.clone();
        let (pulls, _) = self.pages(
            &format!("/repos/{repo}/pulls?state=open&base={branch}"),
            None,
            usize::MAX,
        )?;
        let mut requests: Vec<Request> = pulls
            .iter()
            .filter_map(|p| request_of(p, &branch))
            .collect();
        let listed: BTreeSet<RequestId> = requests.iter().map(|r| r.id).collect();
        for id in self.seen.clone() {
            if listed.contains(&id) {
                continue;
            }
            let read = self.get(&format!("/repos/{repo}/pulls/{id}"))?;
            match read.as_ref().and_then(|p| request_of(p, &branch)) {
                Some(request) => {
                    if !request.open {
                        self.seen.remove(&id);
                    }
                    requests.push(request);
                }
                None => {
                    self.seen.remove(&id);
                }
            }
        }
        for request in &requests {
            if request.open {
                self.seen.insert(request.id);
            }
        }
        Ok(requests)
    }

    fn reviews(&mut self, request: RequestId) -> Result<Vec<Review>, ForgeError> {
        let repo = self.repo().to_owned();
        let (reviews, _) = self.pages(
            &format!("/repos/{repo}/pulls/{request}/reviews"),
            None,
            usize::MAX,
        )?;
        Ok(reviews.iter().filter_map(review_of).collect())
    }

    fn previews(&mut self, head: CommitId) -> Result<Runs<Preview>, ForgeError> {
        let runs = self.runs(head, PREVIEW_RUN)?;
        Ok(Runs {
            runs: runs.runs.iter().filter_map(preview_of).collect(),
            complete: runs.complete,
        })
    }

    fn checks(&mut self, head: CommitId) -> Result<Runs<CheckVerdict>, ForgeError> {
        let runs = self.runs(head, CHECK_RUN)?;
        Ok(Runs {
            runs: runs.runs.iter().filter_map(check_of).collect(),
            complete: runs.complete,
        })
    }

    fn post_preview(&mut self, head: CommitId, preview: &Previewed) -> Result<(), ForgeError> {
        let key = preview.key;
        let summary = format!(
            "What an approval of this commit lands in the volume: each file's entry \
             before (the volume now) and after (this request), and the check input.\n\n\
             ```\n{}```\n\nCheck input: `{}`",
            preview.binding.canonical(),
            key.input.0
        );
        self.post_run(
            head,
            &Run {
                name: PREVIEW_RUN,
                conclusion: "neutral",
                external_id: &format!("{}:{}", key.binding.0, key.input.0),
                title: "What this request changes",
                summary: &summary,
                text: &format!("```diff\n{}\n```", preview.diff),
            },
        )
    }

    fn post_check(
        &mut self,
        head: CommitId,
        verdict: CheckVerdict,
        output: &str,
    ) -> Result<(), ForgeError> {
        let (conclusion, title) = if verdict.passed {
            ("success", "The check passed")
        } else {
            ("failure", "The check failed")
        };
        self.post_run(
            head,
            &Run {
                name: CHECK_RUN,
                conclusion,
                external_id: &verdict.input.0.to_string(),
                title,
                summary: &format!("Check input: `{}`", verdict.input.0),
                text: &format!("```\n{output}\n```"),
            },
        )
    }

    fn comment(&mut self, request: RequestId, text: &str) -> Result<(), ForgeError> {
        let repo = self.repo().to_owned();
        self.post(
            &format!("/repos/{repo}/issues/{request}/comments"),
            &json!({ "body": text }),
        )?;
        Ok(())
    }

    fn files_tip(&mut self) -> Result<Option<CommitId>, ForgeError> {
        let repo = self.repo().to_owned();
        let branch = self.config.branch.clone();
        Ok(self
            .get(&format!("/repos/{repo}/git/ref/heads/{branch}"))?
            .and_then(|r| commit_of(r.pointer("/object/sha"))))
    }

    fn push_files(&mut self, to: CommitId, from: Option<CommitId>) -> Result<bool, ForgeError> {
        let target = format!("refs/heads/{}", self.config.branch);
        let lease = format!(
            "--force-with-lease={target}:{}",
            from.map(|c| c.to_string()).unwrap_or_default()
        );
        let url = self.config.git_url();
        let refspec = format!("{to}:{target}");
        let out = self
            .git
            .output(&["push", "--porcelain", &lease, &url, &refspec], None, b"")?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        if out.status.success() {
            return Ok(true);
        }
        if stdout.lines().any(|l| l.starts_with('!')) {
            return Ok(false);
        }
        Err(agentfs_transport::inbox::InboxError::Git {
            command: "push".to_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        }
        .into())
    }
}

impl agentfs_service::bridge::driver::ForgeObjects for GitHub {
    fn fetch(&mut self, request: Option<RequestId>) -> Result<(), ForgeError> {
        GitHub::fetch(self, request)
    }

    fn projected_root(&mut self, tip: CommitId) -> Result<Option<CommitId>, ForgeError> {
        GitHub::projected_root(self, tip)
    }

    fn bot(&self) -> ReviewerId {
        GitHub::bot(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const SHA2: &str = "89abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn a_pull_request_reads_as_a_request() {
        let pull = json!({
            "number": 7, "state": "open", "user": {"id": 11},
            "head": {"sha": SHA}, "base": {"ref": "files"},
        });
        let request = request_of(&pull, "files").unwrap();
        assert_eq!(request.id, RequestId(7));
        assert_eq!(request.author, ReviewerId(11));
        assert!(request.open && request.on_files_branch);
        assert!(!request_of(&pull, "main").unwrap().on_files_branch);
    }

    /// A review by a bot, or one an App made for its author, is by an App;
    /// a comment stays a comment.
    ///
    /// Mutation: ignore `performed_via_github_app` → red.
    #[test]
    fn a_review_made_by_an_app_reads_as_one() {
        let review = |user_type: &str, app: Value| {
            review_of(&json!({
                "id": 3, "user": {"id": 5, "type": user_type}, "state": "APPROVED",
                "commit_id": SHA, "submitted_at": "2026-12-24T01:02:03Z",
                "performed_via_github_app": app,
            }))
            .unwrap()
        };
        let plain = review("User", Value::Null);
        assert!(!plain.by_app);
        assert_eq!(plain.state, ReviewState::Approved);
        assert_eq!(plain.submitted_at, rfc3339("2026-12-24T01:02:03Z").unwrap());
        assert!(review("Bot", Value::Null).by_app);
        assert!(review("User", json!({"id": 9})).by_app);
    }

    #[test]
    fn runs_read_their_external_ids() {
        let preview = preview_of(&json!({
            "external_id": format!("{SHA}:{SHA2}"),
            "started_at": "2026-12-24T00:00:10Z",
        }))
        .unwrap();
        assert_eq!(preview.key.binding.0.to_string(), SHA);
        assert_eq!(preview.key.input.0.to_string(), SHA2);
        let check = check_of(&json!({"external_id": SHA2, "conclusion": "success"})).unwrap();
        assert!(check.passed);
        assert!(
            !check_of(&json!({"external_id": SHA2, "conclusion": "failure"}))
                .unwrap()
                .passed
        );
        assert!(preview_of(&json!({"external_id": "x", "started_at": "now"})).is_none());
    }

    #[test]
    fn times_read_as_seconds() {
        assert_eq!(
            http_date("Thu, 24 Dec 2026 01:02:03 GMT"),
            rfc3339("2026-12-24T01:02:03Z")
        );
    }

    #[test]
    fn a_long_text_is_cut_saying_so() {
        let text = "a".repeat(MAX_TEXT + 10);
        let cut = cut(&text);
        assert!(cut.len() <= MAX_TEXT);
        assert!(
            cut.ends_with(&format!("of {} bytes)", text.len())),
            "{}",
            &cut[cut.len() - 40..]
        );
        assert_eq!(super::cut("short"), "short");
    }
}
