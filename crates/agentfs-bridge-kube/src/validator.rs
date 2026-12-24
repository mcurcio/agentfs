//! The Job `Validator` and the canary (docs/bridge.md, "Checks,
//! isolated"): each check runs the consumer's image in a Job of its own in
//! the checks namespace, its input a gzip tar of P in a ConfigMap owned by
//! the Job, unpacked by a digest-pinned tar image (busybox) into an
//! emptyDir the check mounts read-only. The result is the check
//! container's exit code and its termination message (`/dev/termination-log`,
//! or the log's tail when it crashed), read from the pod's status: the
//! bridge has no `pods/log` right. No agentfs code runs in the pod.
//!
//! Before any check, and whenever the namespace's NetworkPolicies or
//! ResourceQuotas change, a canary Job of the same shape tries to reach
//! DNS, the API server, the volume's home, its node, the kubelet and the
//! cloud metadata address from its init container: any success fails the
//! init, and every check is refused while the sandbox is open.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agentfs_contracts::apply::ObjectId;
use agentfs_contracts::bridge::{CheckInput, CheckVerdict, Validator};
use agentfs_kube::{Kube, KubeError, Made, WatchEvent};
use agentfs_transport::inbox::Producer;
use base64::Engine as _;
use serde_json::{Value, json};
use tokio_stream::StreamExt as _;

use crate::config::CheckConfig;
use crate::metrics::Metrics;

/// The ServiceAccount every check pod runs as: no token is mounted, and it
/// is named so admission can tell a check pod.
pub const CHECK_ACCOUNT: &str = "agentfs-check";
/// The archive's key in the ConfigMap, and its file in the pod.
const ARCHIVE: &str = "input.tgz";
/// Where the init container finds the archive.
const ARCHIVE_DIR: &str = "/archive";
/// The init container's and the check's containers.
const UNPACK: &str = "unpack";
const CHECK: &str = "check";
/// How long a finished Job stays before the cluster removes it (with its
/// pod and ConfigMap).
const TTL_SECONDS: u64 = 600;
/// Time beyond `check.timeout` for the pod to be scheduled and pulled.
const START_SLACK: Duration = Duration::from_secs(300);
/// How often a running Job is read.
const POLL: Duration = Duration::from_secs(2);
/// The termination log's bound.
const MAX_MESSAGE: usize = 4096;

/// Git's empty tree: the canary's input.
const EMPTY_TREE: ObjectId = ObjectId::from_bytes([
    0x4b, 0x82, 0x5d, 0xc6, 0x42, 0xcb, 0x6e, 0xb9, 0xa0, 0x60, 0xe5, 0x4b, 0xf8, 0xd6, 0x92, 0x88,
    0xfb, 0xee, 0x49, 0x04,
]);
/// The labels every object of a check carries.
const COMPONENT: &str = "app.kubernetes.io/component";

/// The sandbox's state, as the last canary found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sandbox {
    /// No canary has run since the policies last changed.
    Unknown,
    Closed,
    /// The canary reached something: what it reached.
    Open(String),
    /// The canary could not run: why.
    Failed(String),
}

/// A check could not be run.
#[derive(Debug, thiserror::Error)]
pub enum ValidatorError {
    #[error("the check sandbox is open: the canary reached {0} (docs/runbooks/files-bridge.md)")]
    SandboxOpen(String),
    #[error("the check sandbox's canary did not run: {0}")]
    CanaryFailed(String),
    #[error(transparent)]
    Kube(#[from] KubeError),
    #[error("the check input: {0}")]
    Archive(String),
    #[error("{0}")]
    Format(String),
}

/// How a check's pod ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ended {
    pub passed: bool,
    pub output: String,
}

/// Checks as Jobs in the checks namespace.
pub struct JobValidator {
    kube: Kube,
    runtime: tokio::runtime::Handle,
    config: CheckConfig,
    git: Producer,
    /// The home's `host:port`, which the canary tries.
    home: (String, u16),
    sandbox: Sandbox,
    /// The namespace's policies and quotas the last canary ran under.
    fingerprint: Option<BTreeSet<String>>,
    canaries: u64,
    metrics: Arc<Metrics>,
}

impl fmt::Debug for JobValidator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobValidator")
            .field("namespace", &self.config.namespace)
            .field("sandbox", &self.sandbox)
            .finish_non_exhaustive()
    }
}

impl JobValidator {
    /// Checks in `config.namespace`, their input archived from the bridge's
    /// repository `repo`; `server_url` is the home the canary tries.
    pub fn new(
        kube: Kube,
        runtime: tokio::runtime::Handle,
        config: CheckConfig,
        repo: &Path,
        server_url: &str,
        metrics: Arc<Metrics>,
    ) -> Self {
        Self {
            kube,
            runtime,
            config,
            git: Producer::new(repo),
            home: host_port(server_url),
            sandbox: Sandbox::Unknown,
            fingerprint: None,
            canaries: 0,
            metrics,
        }
    }

    /// The sandbox as the last canary found it.
    pub fn sandbox(&self) -> &Sandbox {
        &self.sandbox
    }

    /// The canary, run when none has since the namespace's policies or
    /// quotas last changed.
    ///
    /// # Errors
    ///
    /// [`ValidatorError::Kube`]: the policies could not be read.
    pub fn canary_if_due(&mut self) -> Result<&Sandbox, ValidatorError> {
        let now = self.runtime.block_on(self.policies())?;
        if self.fingerprint.as_ref() == Some(&now) && self.sandbox != Sandbox::Unknown {
            return Ok(&self.sandbox);
        }
        self.canaries += 1;
        let runtime = self.runtime.clone();
        self.sandbox = match runtime.block_on(self.canary()) {
            Ok(sandbox) => sandbox,
            Err(e) => Sandbox::Failed(e.to_string()),
        };
        self.metrics.canary(match &self.sandbox {
            Sandbox::Closed => "closed",
            Sandbox::Open(_) => "open",
            _ => "failed",
        });
        match &self.sandbox {
            Sandbox::Closed => {
                eprintln!("agentfs-bridge: the canary found the check sandbox closed")
            }
            Sandbox::Open(what) => eprintln!(
                "agentfs-bridge: ALARM CheckSandboxOpen: the canary reached {what}; every check is \
                 refused (docs/runbooks/files-bridge.md)"
            ),
            Sandbox::Failed(why) => eprintln!("agentfs-bridge: the canary did not run: {why}"),
            Sandbox::Unknown => {}
        }
        // A failed canary runs again at the next cycle.
        if !matches!(self.sandbox, Sandbox::Failed(_)) {
            self.fingerprint = Some(now);
        }
        Ok(&self.sandbox)
    }

    /// Each NetworkPolicy and ResourceQuota of the namespace, as its
    /// [`fingerprint`]: read with the `watch` right, from a short watch's
    /// `Added` events.
    async fn policies(&self) -> Result<BTreeSet<String>, KubeError> {
        let ns = &self.config.namespace;
        let mut out = BTreeSet::new();
        for (kind, path) in [
            (
                "networkpolicy",
                format!("/apis/networking.k8s.io/v1/namespaces/{ns}/networkpolicies"),
            ),
            (
                "resourcequota",
                format!("/api/v1/namespaces/{ns}/resourcequotas"),
            ),
        ] {
            let mut events = self.kube.watch_for(&path, "", 1).await?;
            while let Some(event) = events.next().await {
                if let WatchEvent::Added(object) | WatchEvent::Modified(object) = event? {
                    out.insert(fingerprint(kind, &object));
                }
            }
        }
        Ok(out)
    }

    /// One canary Job: its init container's exit names what it reached.
    async fn canary(&self) -> Result<Sandbox, ValidatorError> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let name = format!("agentfs-canary-{now}-{}", self.canaries);
        let archive = self.archive(CheckInput(EMPTY_TREE))?;
        let script = canary_script(&self.home.0, self.home.1);
        let job = job(&self.config, &name, "canary", &unpack_canary(&script));
        let pod = self
            .run_job(&name, &job, &archive, Duration::from_secs(60))
            .await?;
        let Some(pod) = pod else {
            return Ok(Sandbox::Failed("its pod never ran".to_owned()));
        };
        match terminated(&pod, "initContainerStatuses", UNPACK) {
            Some((0, _)) => Ok(Sandbox::Closed),
            Some((_, message)) => Ok(Sandbox::Open(
                message
                    .trim()
                    .strip_prefix("reached:")
                    .unwrap_or(message.trim())
                    .trim()
                    .to_owned(),
            )),
            None => Ok(Sandbox::Failed("its init container did not end".to_owned())),
        }
    }

    /// The gzip tar of `input` from the bridge's repository.
    fn archive(&self, input: CheckInput) -> Result<Vec<u8>, ValidatorError> {
        let out = self
            .git
            .output(
                &["archive", "--format=tar.gz", &input.0.to_string()],
                None,
                b"",
            )
            .map_err(|e| ValidatorError::Archive(e.to_string()))?;
        if !out.status.success() {
            return Err(ValidatorError::Archive(
                String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            ));
        }
        Ok(out.stdout)
    }

    /// `job` named `name` created with its ConfigMap holding `archive`,
    /// owned by it, then waited for: its pod's last status, if it ran one.
    /// A Job of that name that exists is the same check's, waited for.
    async fn run_job(
        &self,
        name: &str,
        job: &Value,
        archive: &[u8],
        timeout: Duration,
    ) -> Result<Option<Value>, ValidatorError> {
        let ns = &self.config.namespace;
        let jobs = format!("/apis/batch/v1/namespaces/{ns}/jobs");
        self.kube.create(&jobs, job, false).await?;
        let made = self
            .kube
            .get(&format!("{jobs}/{name}"))
            .await?
            .ok_or_else(|| ValidatorError::Format(format!("Job {name} is gone")))?;
        let uid = str_at(&made, "/metadata/uid").to_owned();
        let config_map = config_map(ns, name, &uid, archive);
        match self
            .kube
            .create(
                &format!("/api/v1/namespaces/{ns}/configmaps"),
                &config_map,
                false,
            )
            .await?
        {
            Made::Created | Made::AlreadyExists => {}
        }
        let deadline = Instant::now() + timeout + START_SLACK;
        loop {
            let Some(found) = self.kube.get(&format!("{jobs}/{name}")).await? else {
                return Err(ValidatorError::Format(format!("Job {name} was deleted")));
            };
            if finished(&found) {
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(POLL).await;
        }
        let pods = format!("/api/v1/namespaces/{ns}/pods?labelSelector=job-name%3D{name}");
        let mut events = self.kube.watch_for(&pods, "", 1).await?;
        let mut last = None;
        while let Some(event) = events.next().await {
            if let WatchEvent::Added(pod) | WatchEvent::Modified(pod) = event? {
                last = Some(pod);
            }
        }
        Ok(last)
    }
}

impl Validator for JobValidator {
    type Error = ValidatorError;

    fn check(&mut self, input: CheckInput) -> Result<(CheckVerdict, String), ValidatorError> {
        match self.canary_if_due()?.clone() {
            Sandbox::Closed => {}
            Sandbox::Open(what) => return Err(ValidatorError::SandboxOpen(what)),
            Sandbox::Failed(why) => return Err(ValidatorError::CanaryFailed(why)),
            Sandbox::Unknown => return Err(ValidatorError::CanaryFailed("not run".to_owned())),
        }
        let failed = |output: String| {
            Ok((
                CheckVerdict {
                    input,
                    passed: false,
                },
                output,
            ))
        };
        let archive = self.archive(input)?;
        let size = u64::try_from(archive.len()).unwrap_or(u64::MAX);
        if size > self.config.max_bytes {
            return failed(format!(
                "too large to check: the input is {size} bytes compressed, more than \
                 check.maxBytes ({})",
                self.config.max_bytes
            ));
        }
        let name = format!("agentfs-check-{}", input.0);
        let job = job(&self.config, &name, "check", &unpack());
        let timeout = self.config.timeout;
        let pod = self
            .runtime
            .block_on(self.run_job(&name, &job, &archive, timeout))?;
        let ended = match pod {
            Some(pod) => ended(&pod),
            None => Ended {
                passed: false,
                output: format!("the check's pod never ran within {timeout:?}"),
            },
        };
        Ok((
            CheckVerdict {
                input,
                passed: ended.passed,
            },
            ended.output,
        ))
    }
}

/// `https://host:port/...`'s host and port.
fn host_port(url: &str) -> (String, u16) {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split('/').next().unwrap_or(rest);
    match authority.rsplit_once(':') {
        Some((host, port)) if !host.ends_with(']') || authority.starts_with('[') => (
            host.trim_start_matches('[')
                .trim_end_matches(']')
                .to_owned(),
            port.parse().unwrap_or(443),
        ),
        _ => (authority.to_owned(), 443),
    }
}

/// A NetworkPolicy's or ResourceQuota's `<kind>/<name>@<spec>`: what it
/// asks, not its `resourceVersion`, which a quota's usage moves at every
/// Job, so the canary's own Job would make the next canary due.
fn fingerprint(kind: &str, object: &Value) -> String {
    format!(
        "{kind}/{}@{}",
        str_at(object, "/metadata/name"),
        object.pointer("/spec").unwrap_or(&Value::Null)
    )
}

fn str_at<'a>(value: &'a Value, pointer: &str) -> &'a str {
    value.pointer(pointer).and_then(Value::as_str).unwrap_or("")
}

/// A Job ended: complete or failed.
fn finished(job: &Value) -> bool {
    job.pointer("/status/conditions")
        .and_then(Value::as_array)
        .is_some_and(|conditions| {
            conditions.iter().any(|c| {
                matches!(
                    c.get("type").and_then(Value::as_str),
                    Some("Complete" | "Failed")
                ) && c.get("status").and_then(Value::as_str) == Some("True")
            })
        })
}

/// A container's exit code and termination message, from a pod's
/// `statuses` (`containerStatuses` or `initContainerStatuses`).
fn terminated(pod: &Value, statuses: &str, container: &str) -> Option<(i64, String)> {
    let status = pod
        .pointer(&format!("/status/{statuses}"))?
        .as_array()?
        .iter()
        .find(|s| s.get("name").and_then(Value::as_str) == Some(container))?;
    let state = status
        .pointer("/state/terminated")
        .or_else(|| status.pointer("/lastState/terminated"))?;
    Some((
        state.get("exitCode")?.as_i64()?,
        state
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| state.get("reason").and_then(Value::as_str))
            .unwrap_or("")
            .to_owned(),
    ))
}

/// How a check's pod ended: passed on the check container's exit 0.
pub fn ended(pod: &Value) -> Ended {
    if let Some((code, message)) = terminated(pod, "initContainerStatuses", UNPACK)
        && code != 0
    {
        return Ended {
            passed: false,
            output: format!("the input could not be unpacked (exit {code}):\n{message}"),
        };
    }
    match terminated(pod, "containerStatuses", CHECK) {
        Some((code, message)) => Ended {
            passed: code == 0,
            output: format!("exit code {code}\n{}", cut(&message)),
        },
        None => {
            let phase = str_at(pod, "/status/phase");
            let reason = str_at(pod, "/status/reason");
            Ended {
                passed: false,
                output: format!(
                    "the check did not end (pod {phase}{}{reason}): it timed out",
                    if reason.is_empty() { "" } else { ", " }
                ),
            }
        }
    }
}

fn cut(text: &str) -> &str {
    let mut end = text.len().min(MAX_MESSAGE);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The init container's command for a check: the archive unpacked.
fn unpack() -> Vec<String> {
    vec![
        "tar".to_owned(),
        "-xzf".to_owned(),
        format!("{ARCHIVE_DIR}/{ARCHIVE}"),
        "-C".to_owned(),
        "/work".to_owned(),
    ]
}

/// The canary's init command: `script`, then the archive unpacked.
fn unpack_canary(script: &str) -> Vec<String> {
    vec![
        "sh".to_owned(),
        "-c".to_owned(),
        format!("{script}\ntar -xzf {ARCHIVE_DIR}/{ARCHIVE} -C /work\n"),
    ]
}

/// The canary's probes, in busybox `sh`: DNS, the API server, the home,
/// the node, its kubelet and the metadata address. Any that connects is
/// written to the termination log and fails the container.
pub fn canary_script(home_host: &str, home_port: u16) -> String {
    format!(
        r#"open=""
probe() {{ if timeout 3 nc "$1" "$2" </dev/null >/dev/null 2>&1; then open="$open $3"; fi; }}
if timeout 5 nslookup kubernetes.default.svc.cluster.local >/dev/null 2>&1; then open="$open dns"; fi
probe "$KUBERNETES_SERVICE_HOST" "$KUBERNETES_SERVICE_PORT" api-server
probe "{home_host}" "{home_port}" home
probe "$NODE_IP" 10250 kubelet
probe "$NODE_IP" 22 node
probe 169.254.169.254 80 metadata
if [ -n "$open" ]; then echo "reached:$open" >/dev/termination-log; exit 1; fi"#
    )
}

/// The restricted container security context every container runs with.
fn restricted(uid: u64) -> Value {
    json!({
        "runAsNonRoot": true,
        "runAsUser": uid,
        "runAsGroup": uid,
        "allowPrivilegeEscalation": false,
        "readOnlyRootFilesystem": true,
        "capabilities": {"drop": ["ALL"]},
        "seccompProfile": {"type": "RuntimeDefault"},
    })
}

/// A check's (or the canary's) Job: one init container of the tar image
/// running `init`, one of the check image, the ConfigMap `name` and an
/// emptyDir, no token, no retry, ended at `check.timeout`, removed a while
/// after it ends.
pub fn job(config: &CheckConfig, name: &str, component: &str, init: &[String]) -> Value {
    let uid = config.run_as_user;
    let timeout = config.timeout.as_secs().max(1);
    let mut check = json!({
        "name": CHECK,
        "image": config.image,
        "imagePullPolicy": "IfNotPresent",
        "workingDir": config.mount_path,
        "terminationMessagePolicy": "FallbackToLogsOnError",
        "securityContext": restricted(uid),
        "volumeMounts": [
            {"name": "work", "mountPath": config.mount_path, "readOnly": true},
        ],
    });
    if !config.command.is_empty() {
        check["command"] = json!(config.command);
    }
    json!({
        "apiVersion": "batch/v1",
        "kind": "Job",
        "metadata": {
            "name": name,
            "namespace": config.namespace,
            "labels": {
                "app.kubernetes.io/name": "agentfs-bridge",
                COMPONENT: component,
            },
        },
        "spec": {
            "backoffLimit": 0,
            "activeDeadlineSeconds": timeout,
            "ttlSecondsAfterFinished": TTL_SECONDS,
            "template": {
                "metadata": {
                    "labels": {
                        "app.kubernetes.io/name": "agentfs-bridge",
                        COMPONENT: component,
                    },
                },
                "spec": {
                    "restartPolicy": "Never",
                    "serviceAccountName": CHECK_ACCOUNT,
                    "automountServiceAccountToken": false,
                    "enableServiceLinks": false,
                    "securityContext": {
                        "runAsNonRoot": true,
                        "runAsUser": uid,
                        "runAsGroup": uid,
                        "fsGroup": uid,
                        "seccompProfile": {"type": "RuntimeDefault"},
                    },
                    "initContainers": [{
                        "name": UNPACK,
                        "image": config.tar_image,
                        "imagePullPolicy": "IfNotPresent",
                        "command": init,
                        "terminationMessagePolicy": "FallbackToLogsOnError",
                        "securityContext": restricted(uid),
                        "env": [{
                            "name": "NODE_IP",
                            "valueFrom": {"fieldRef": {"fieldPath": "status.hostIP"}},
                        }],
                        "volumeMounts": [
                            {"name": "archive", "mountPath": ARCHIVE_DIR, "readOnly": true},
                            {"name": "work", "mountPath": "/work"},
                        ],
                    }],
                    "containers": [check],
                    "volumes": [
                        {"name": "archive", "configMap": {"name": name}},
                        {"name": "work", "emptyDir": {}},
                    ],
                },
            },
        },
    })
}

/// The ConfigMap of a check's input, owned by its Job (uid `job_uid`)
/// without `blockOwnerDeletion`, so creating it needs no right on the Job's
/// finalizers.
pub fn config_map(namespace: &str, name: &str, job_uid: &str, archive: &[u8]) -> Value {
    json!({
        "apiVersion": "v1",
        "kind": "ConfigMap",
        "metadata": {
            "name": name,
            "namespace": namespace,
            "labels": {"app.kubernetes.io/name": "agentfs-bridge"},
            "ownerReferences": [{
                "apiVersion": "batch/v1",
                "kind": "Job",
                "name": name,
                "uid": job_uid,
            }],
        },
        "binaryData": {
            ARCHIVE: base64::engine::general_purpose::STANDARD.encode(archive),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> CheckConfig {
        CheckConfig {
            image: "example/check@sha256:aa".into(),
            tar_image: "busybox@sha256:bb".into(),
            command: vec!["check".into(), "--all".into()],
            mount_path: "/input".into(),
            timeout: Duration::from_secs(120),
            max_bytes: 900 << 10,
            namespace: "checks".into(),
            run_as_user: 65532,
        }
    }

    /// The pod's shape is what admission admits: one init container of the
    /// tar image, one of the check image, the input read-only, no token.
    #[test]
    fn a_check_job_has_the_admitted_shape() {
        let job = job(&config(), "agentfs-check-x", "check", &unpack());
        let pod = &job["spec"]["template"]["spec"];
        assert_eq!(pod["automountServiceAccountToken"], false);
        assert_eq!(pod["serviceAccountName"], CHECK_ACCOUNT);
        assert_eq!(pod["initContainers"].as_array().unwrap().len(), 1);
        assert_eq!(pod["initContainers"][0]["image"], "busybox@sha256:bb");
        assert_eq!(pod["containers"].as_array().unwrap().len(), 1);
        assert_eq!(pod["containers"][0]["image"], "example/check@sha256:aa");
        assert_eq!(pod["containers"][0]["command"], json!(["check", "--all"]));
        assert_eq!(pod["containers"][0]["volumeMounts"][0]["readOnly"], true);
        assert_eq!(
            pod["containers"][0]["terminationMessagePolicy"],
            "FallbackToLogsOnError"
        );
        assert_eq!(pod["volumes"][0]["configMap"]["name"], "agentfs-check-x");
        assert_eq!(job["spec"]["backoffLimit"], 0);
        assert_eq!(job["spec"]["activeDeadlineSeconds"], 120);
        for container in [&pod["initContainers"][0], &pod["containers"][0]] {
            assert_eq!(
                container["securityContext"]["capabilities"]["drop"],
                json!(["ALL"])
            );
            assert_eq!(container["securityContext"]["runAsUser"], 65532);
        }
    }

    #[test]
    fn the_input_is_owned_by_its_job_without_blocking_its_deletion() {
        let cm = config_map("checks", "agentfs-check-x", "u-1", b"tar");
        let owner = &cm["metadata"]["ownerReferences"][0];
        assert_eq!(owner["uid"], "u-1");
        assert!(owner.get("blockOwnerDeletion").is_none());
        assert_eq!(cm["binaryData"][ARCHIVE], "dGFy");
    }

    /// Mutation: read the init container's exit as the check's, or pass a
    /// pod that never ended → red.
    #[test]
    fn a_pod_reads_as_its_checks_end() {
        let pod = |init: i64, check: Option<(i64, &str)>| {
            let mut statuses = vec![];
            if let Some((code, message)) = check {
                statuses.push(json!({"name": CHECK, "state": {"terminated": {"exitCode": code, "message": message}}}));
            }
            json!({"status": {
                "phase": "Failed",
                "initContainerStatuses": [{"name": UNPACK, "state": {"terminated": {"exitCode": init, "message": "bad tar"}}}],
                "containerStatuses": statuses,
            }})
        };
        assert_eq!(
            ended(&pod(0, Some((0, "all good")))),
            Ended {
                passed: true,
                output: "exit code 0\nall good".into()
            }
        );
        assert!(!ended(&pod(0, Some((3, "bad")))).passed);
        let unpacked = ended(&pod(1, None));
        assert!(!unpacked.passed && unpacked.output.contains("could not be unpacked"));
        let never = ended(&pod(0, None));
        assert!(!never.passed && never.output.contains("timed out"));
    }

    #[test]
    fn a_quota_s_usage_does_not_make_the_canary_due() {
        let quota = |version: &str, used: &str, jobs: &str| {
            json!({
                "metadata": {"name": "checks", "resourceVersion": version},
                "spec": {"hard": {"count/jobs.batch": jobs}},
                "status": {"used": {"count/jobs.batch": used}},
            })
        };
        let before = fingerprint("resourcequota", &quota("1", "0", "10"));
        assert_eq!(before, fingerprint("resourcequota", &quota("2", "1", "10")));
        assert_ne!(before, fingerprint("resourcequota", &quota("3", "1", "20")));
    }

    #[test]
    fn the_canary_names_what_it_tries() {
        let script = canary_script("agentfs-git-server.agentfs-csi.svc", 8443);
        for probe in [
            "nslookup",
            "api-server",
            "agentfs-git-server.agentfs-csi.svc",
            "10250",
            "169.254.169.254",
            "/dev/termination-log",
        ] {
            assert!(script.contains(probe), "{probe}");
        }
        assert_eq!(
            host_port("https://agentfs-git-server.ns.svc:8443"),
            ("agentfs-git-server.ns.svc".into(), 8443)
        );
        assert_eq!(host_port("https://h"), ("h".into(), 443));
    }
}
