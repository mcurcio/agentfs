//! The git program's binding and its login, against real `git` and an HTTP
//! front over `git http-backend` (agentfs-test-home). The fronts are plain
//! `http://`, which [`GitProgram::bind`] refuses a login over, so these
//! tests open the program past that check ([`GitProgram::open`]); the check
//! itself is `login_over_http_refused`.

use std::path::Path;

use agentfs_contracts::name::RemoteName;
use agentfs_contracts::replication::CredentialFiles;
use agentfs_test_home::{HttpHome, TestHome};

use super::*;

fn spec(url: &str, credentials: Option<&Path>) -> RemoteSpec {
    RemoteSpec {
        name: RemoteName::parse("home").unwrap(),
        push_url: url.to_owned(),
        published: None,
        branch: None,
        push_interval: None,
        max_blob: None,
        max_push: None,
        files: CredentialFiles {
            credentials: credentials.map(Path::to_path_buf),
            ..CredentialFiles::default()
        },
        proxy: None,
    }
}

/// A node's directory: its state area (`state`, bare) and the login file.
struct Node {
    dir: tempfile::TempDir,
}

impl Node {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        agentfs_test_home::git(dir.path(), &["init", "--quiet", "--bare", "state"]).unwrap();
        std::fs::write(
            dir.path().join("login"),
            "username=agent\npassword=s3cret\n",
        )
        .unwrap();
        Self { dir }
    }

    fn login(&self) -> PathBuf {
        self.dir.path().join("login")
    }

    /// The program for `url`, opened past bind's check of the URL.
    fn open(&self, url: &str) -> GitProgram {
        GitProgram::open(
            &spec(url, Some(&self.login())),
            &self.dir.path().join("remotes/home.git"),
            &self.dir.path().join("state"),
            Arc::new(PushStop::default()),
        )
        .unwrap()
    }
}

/// A commit of `program`'s kept repository (the empty tree), to push.
fn a_commit(program: &GitProgram, message: &str) -> CommitId {
    let tree = program
        .checked(
            &program.kept,
            &["hash-object", "-t", "tree", "-w", "--stdin"],
        )
        .unwrap();
    let out = program
        .run_with(
            &program.kept,
            &["commit-tree", &tree, "-m", message],
            &[
                ("GIT_AUTHOR_NAME", AUTHOR.0),
                ("GIT_AUTHOR_EMAIL", AUTHOR.1),
                ("GIT_COMMITTER_NAME", AUTHOR.0),
                ("GIT_COMMITTER_EMAIL", AUTHOR.1),
            ],
            true,
        )
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
}

/// `user:password`'s `Basic` header.
fn basic(user: &str, password: &str) -> String {
    use base64::Engine as _;
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"))
    )
}

/// A login on an `http://` URL is refused at bind; on `https://` and on a
/// path it is not; an ssh remote needs its known hosts and a key, and
/// `git://` is not served. Mutation: drop bind's check → red.
#[test]
fn login_over_http_refused() {
    let node = Node::new();
    let bind = |url: &str, login: bool| {
        GitProgram::bind(
            &spec(url, login.then(|| node.login()).as_deref()),
            &node.dir.path().join("remotes/home.git"),
            &node.dir.path().join("state"),
            Arc::new(PushStop::default()),
        )
    };
    assert!(matches!(
        bind("http://127.0.0.1:1/home.git", true),
        Err(BindError::LoginOverHttp { .. })
    ));
    assert!(bind("http://127.0.0.1:1/home.git", false).is_ok());
    assert!(bind("https://127.0.0.1:1/home.git", true).is_ok());
    assert!(matches!(
        bind("ssh://git@127.0.0.1/home.git", false),
        Err(BindError::Connection(_))
    ));
    assert!(matches!(
        bind("git://127.0.0.1/home.git", false),
        Err(BindError::Protocol { .. })
    ));
    assert!(matches!(
        bind("https://agent@127.0.0.1:1/home.git", false),
        Err(BindError::Userinfo { .. })
    ));
}

/// The home answers a redirect, which is never followed: the call fails as
/// `Redirected`, and its target never sees a request, so never the login
/// (F8). Mutation: follow redirects → red.
#[test]
fn redirect_is_a_failure() {
    let home = TestHome::new().unwrap();
    let target = home.http(Some(("agent", "s3cret"))).unwrap();
    let redirect = HttpHome::redirecting_to(&target).unwrap();
    let node = Node::new();
    let mut program = node.open(redirect.url());
    let refused = program.list(&["refs/*"]).unwrap_err();
    assert!(
        matches!(
            refused,
            RemoteFailure::NotSent {
                label: AlarmLabel::Redirected,
                ..
            }
        ),
        "{refused:?}"
    );
    assert_eq!(target.requests_seen(), 0);
    assert!(target.logins_seen().is_empty());
    assert!(redirect.logins_seen().is_empty());
}

/// With a directory for the copies, the login is written there, apart for
/// each repository of the remote, and nothing of it beside the repository.
#[test]
fn the_logins_copy_goes_where_it_is_told() {
    let home = TestHome::new().unwrap();
    let front = home.http(Some(("agent", "s3cret"))).unwrap();
    let node = Node::new();
    let copies = node.dir.path().join("node/logins");
    let mut spec = spec(front.url(), Some(&node.login()));
    spec.files.copies = Some(copies.clone());
    for kept in ["remotes/home.git", "inbox/home.git"] {
        let mut program = GitProgram::open(
            &spec,
            &node.dir.path().join(kept),
            &node.dir.path().join("state"),
            Arc::new(PushStop::default()),
        )
        .unwrap();
        program.list(&["refs/*"]).unwrap();
        assert!(!node.dir.path().join(kept).join(LOGIN_FILE).exists());
    }
    for dir in ["remotes-home.git", "inbox-home.git"] {
        assert!(copies.join(dir).join(LOGIN_FILE).is_file(), "{dir}");
    }
}

/// The login goes to the remote's own URL, and git never offers it to
/// another repository on the same host and port (F8, D7). Mutation: an
/// unscoped credential helper (`credential.helper`, matching by host) →
/// red.
#[test]
fn login_only_for_its_url() {
    let home = TestHome::new().unwrap();
    let root = home.path().parent().unwrap();
    agentfs_test_home::git(root, &["init", "--quiet", "--bare", "other.git"]).unwrap();
    let front = home.http(Some(("agent", "s3cret"))).unwrap();
    let node = Node::new();
    let mut program = node.open(front.url());
    program.list(&["refs/*"]).unwrap();
    let sent = front.logins_seen();
    assert!(!sent.is_empty());
    assert!(
        sent.iter().all(|l| *l == basic("agent", "s3cret")),
        "{sent:?}"
    );
    // Another repository behind the same front, asked with this program's
    // settings: no helper answers it, so no login is sent.
    let before = front.logins_seen().len();
    let other = front.url().replace("home.git", "other.git");
    let out = program
        .run(&program.kept, &["ls-remote", "--", &other])
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(
        label_of(&String::from_utf8_lossy(&out.stderr)),
        AlarmLabel::Auth
    );
    assert_eq!(front.logins_seen().len(), before);
    // The login file is the helper's, 0400, outside every repository's refs.
    let mode = std::fs::metadata(node.dir.path().join("remotes/home.git").join(LOGIN_FILE))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o400);
}

/// D7: the get-only helper answers its URL, answers no other, and survives
/// a `reject` (which would erase a plain `credential-store`'s line). Its
/// own negation: a plain `credential-store` helper loses the line.
#[test]
fn facts_d7_a_get_only_helper_survives_reject() {
    let home = TestHome::new().unwrap();
    let front = home.http(None).unwrap();
    let node = Node::new();
    let program = node.open(front.url());
    let store = node.dir.path().join("remotes/home.git").join(LOGIN_FILE);
    let line = std::fs::read_to_string(&store).unwrap();
    let credential = |action: &str, url: &str| {
        let mut cmd = agentfs_git::git_cli::command(&program.git, &program.kept);
        let config = program.config();
        cmd.env("GIT_CONFIG_COUNT", config.len().to_string());
        for (i, (key, value)) in config.iter().enumerate() {
            cmd.env(format!("GIT_CONFIG_KEY_{i}"), key)
                .env(format!("GIT_CONFIG_VALUE_{i}"), value);
        }
        let mut child = cmd
            .args(["credential", action])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let input = format!("url={url}\npassword=s3cret\nusername=agent\n\n");
        let input = if action == "fill" {
            format!("url={url}\n\n")
        } else {
            input
        };
        std::io::Write::write_all(child.stdin.as_mut().unwrap(), input.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    };
    let filled = credential("fill", front.url());
    assert!(filled.status.success());
    assert!(String::from_utf8_lossy(&filled.stdout).contains("password=s3cret"));
    let other = front.url().replace("home.git", "other.git");
    assert!(!credential("fill", &other).status.success());
    assert!(credential("reject", front.url()).status.success());
    assert_eq!(std::fs::read_to_string(&store).unwrap(), line);
    // The negation: a plain credential-store erases its line on reject.
    let plain = node.dir.path().join("plain");
    std::fs::write(&plain, &line).unwrap();
    let out = agentfs_git::git_cli::command(&program.git, &program.kept)
        .args([
            "-c",
            &format!("credential.helper=store --file={}", plain.display()),
            "-c",
            "credential.useHttpPath=true",
            "credential",
            "reject",
        ])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            std::io::Write::write_all(
                child.stdin.as_mut().unwrap(),
                format!("url={}\nusername=agent\npassword=s3cret\n\n", front.url()).as_bytes(),
            )?;
            child.wait()
        })
        .unwrap();
    assert!(out.success());
    assert_eq!(std::fs::read_to_string(&plain).unwrap(), "");
}

/// A login whose user and password need escaping reaches the front intact.
#[test]
fn a_login_is_percent_encoded_in_its_store() {
    assert_eq!(percent_encode("a b:c@d/e%"), "a%20b%3Ac%40d%2Fe%25");
    assert_eq!(percent_encode("Az09-._~"), "Az09-._~");
}

/// A listing's names are the patterns' exactly.
#[test]
fn patterns_match_exactly_or_under() {
    assert!(matches("refs/a/*", "refs/a/b/c"));
    assert!(!matches("refs/a/*", "refs/ab"));
    assert!(matches("refs/a/line", "refs/a/line"));
    assert!(!matches("refs/a/line", "refs/x/refs/a/line"));
}

mod inbox;
mod shallow;
mod ssh;
mod steps;
mod stop;
