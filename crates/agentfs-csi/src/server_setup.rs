//! The chart's git server's setup (`agentfs-csi server-setup`, docs/helm.md
//! "The git server"): the server pod's init step, and the only holder of
//! its Kubernetes token. At every start it makes what is missing on the
//! server's claim and publishes what the nodes need, so nothing is made by
//! Helm's `lookup` and a GitOps render stays stable:
//!
//! - with the default certificate source, a certificate for the Service's
//!   names and the operator's extra names, signed by a throwaway CA whose
//!   key is never written: `tls/tls.crt`, `tls/tls.key` and `tls/ca.crt`,
//!   made again when the names change; the CA is published in the
//!   ConfigMap `agentfs-git-server-ca` (`ca.crt`), which the nodes mount;
//! - every ref lock a killed receive-pack left in a repository removed,
//!   each printed ([`ServerRoot::clear_stale_locks`]): the server is one
//!   replica and has not started, so no push holds one;
//! - this install's login, random, its install added when missing, in the
//!   Secret `agentfs-git-server-install` (`username`, `password`), which
//!   csi-provisioner hands to CreateVolume and DeleteVolume. The server
//!   keeps only its hash; the Secret's login is kept while the server holds
//!   its hash, and made again when the Secret is lost
//!   ([`Admin::setup_install_login`]).

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::kube::Kube;
use crate::server_admin::{Admin, AdminError, ServerRoot, write_atomic};
use agentfs_contracts::identity::InstallId;

use crate::server_home::{CA_CONFIGMAP, INSTALL_SECRET, Login};

/// Where the server's certificate comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum TlsSource {
    /// The setup makes it (the default source).
    Generated,
    /// A Secret the operator or cert-manager keeps, mounted into the
    /// server: the setup makes no certificate and publishes no CA.
    External,
}

/// What the setup is given.
#[derive(Debug, Clone)]
pub struct Setup {
    pub root: ServerRoot,
    pub namespace: String,
    pub install: InstallId,
    pub tls: TlsSource,
    /// The certificate's DNS names (the Service's, then the operator's).
    pub names: Vec<String>,
    pub git: PathBuf,
}

/// The setup's failure.
#[derive(Debug, thiserror::Error)]
pub enum SetupError {
    #[error(transparent)]
    Admin(#[from] AdminError),
    #[error("the certificate: {0}")]
    Certificate(String),
    #[error(transparent)]
    Kube(#[from] crate::kube::KubeError),
}

/// The default certificate's files, made when missing or made for other
/// names. Its CA's certificate is returned; its key is dropped here.
///
/// # Errors
///
/// [`SetupError`].
pub fn certificate(root: &ServerRoot, names: &[String]) -> Result<String, SetupError> {
    let dir = root.tls();
    let names_file = dir.join("names");
    let wanted = names.join("\n") + "\n";
    let have = |file: &str| dir.join(file).is_file();
    if have("tls.crt")
        && have("tls.key")
        && have("ca.crt")
        && std::fs::read_to_string(&names_file).ok().as_deref() == Some(wanted.as_str())
    {
        return std::fs::read_to_string(dir.join("ca.crt")).map_err(|e| {
            SetupError::Certificate(format!("reading {}: {e}", dir.join("ca.crt").display()))
        });
    }
    let made = make_certificate(names)?;
    std::fs::create_dir_all(&dir)
        .map_err(|e| SetupError::Certificate(format!("making {}: {e}", dir.display())))?;
    // The key first, the CA last: a crash in between leaves files that
    // do not all exist, and the next start makes them again.
    std::fs::remove_file(dir.join("ca.crt")).ok();
    write_atomic(&dir.join("tls.key"), made.key.as_bytes(), 0o640)?;
    write_atomic(&dir.join("tls.crt"), made.cert.as_bytes(), 0o644)?;
    write_atomic(&names_file, wanted.as_bytes(), 0o644)?;
    write_atomic(&dir.join("ca.crt"), made.ca.as_bytes(), 0o644)?;
    eprintln!(
        "server-setup: made a certificate for {} (its CA's key is not kept)",
        names.join(", ")
    );
    Ok(made.ca)
}

/// A leaf certificate and key (PEM) for `names`, and its CA's certificate.
pub struct MadeCertificate {
    pub cert: String,
    pub key: String,
    pub ca: String,
}

/// A throwaway CA, and a server certificate for `names` signed by it.
///
/// # Errors
///
/// [`SetupError::Certificate`].
pub fn make_certificate(names: &[String]) -> Result<MadeCertificate, SetupError> {
    use rcgen::{
        BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer,
        KeyPair, KeyUsagePurpose,
    };
    let bad = |e: rcgen::Error| SetupError::Certificate(e.to_string());
    let mut ca = CertificateParams::new(Vec::<String>::new()).map_err(bad)?;
    ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    ca.distinguished_name
        .push(DnType::CommonName, "agentfs git server CA");
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_key = KeyPair::generate().map_err(bad)?;
    let ca_cert = ca.self_signed(&ca_key).map_err(bad)?;
    let issuer = Issuer::new(ca, ca_key);
    let mut leaf = CertificateParams::new(names.to_vec()).map_err(bad)?;
    if let Some(first) = names.first() {
        leaf.distinguished_name
            .push(DnType::CommonName, first.as_str());
    }
    leaf.use_authority_key_identifier_extension = true;
    leaf.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let leaf_key = KeyPair::generate().map_err(bad)?;
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer).map_err(bad)?;
    Ok(MadeCertificate {
        cert: leaf_cert.pem(),
        key: leaf_key.serialize_pem(),
        ca: ca_cert.pem(),
    })
}

/// The labels the setup's objects carry.
fn labels() -> BTreeMap<String, String> {
    BTreeMap::from([(
        "app.kubernetes.io/name".to_owned(),
        "agentfs-git-server".to_owned(),
    )])
}

/// Runs the setup (the module's docs).
///
/// # Errors
///
/// [`SetupError`].
pub async fn run(setup: &Setup, kube: &Kube) -> Result<(), SetupError> {
    setup.root.prepare()?;
    for lock in setup.root.clear_stale_locks()? {
        eprintln!(
            "server-setup: removed {}, a ref lock a stopped push left",
            lock.display()
        );
    }
    if setup.tls == TlsSource::Generated {
        let ca = certificate(&setup.root, &setup.names)?;
        kube.apply(
            "configmaps",
            &setup.namespace,
            CA_CONFIGMAP,
            &BTreeMap::from([("ca.crt".to_owned(), ca)]),
            &labels(),
        )
        .await?;
        eprintln!("server-setup: the CA is in ConfigMap {CA_CONFIGMAP}");
    }
    let admin = Admin::open(setup.root.clone(), setup.git.clone())?;
    let current = kube
        .secret_data(&setup.namespace, INSTALL_SECRET)
        .await?
        .and_then(|data| {
            Some(Login {
                username: data.get("username")?.clone(),
                password: data.get("password")?.clone(),
            })
        });
    let login = admin.setup_install_login(&setup.install, current.as_ref())?;
    kube.apply(
        "secrets",
        &setup.namespace,
        INSTALL_SECRET,
        &BTreeMap::from([
            ("username".to_owned(), login.username),
            ("password".to_owned(), login.password),
        ]),
        &labels(),
    )
    .await?;
    eprintln!(
        "server-setup: install {}'s login is in Secret {INSTALL_SECRET}",
        setup.install
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_certificate_is_made_once_per_set_of_names() {
        let dir = tempfile::tempdir().unwrap();
        let root = ServerRoot(dir.path().to_path_buf());
        let names = vec!["agentfs-git-server.ns.svc".to_owned(), "extra".to_owned()];
        let ca = certificate(&root, &names).unwrap();
        assert!(ca.contains("BEGIN CERTIFICATE"));
        let crt = std::fs::read_to_string(root.tls().join("tls.crt")).unwrap();
        assert_eq!(certificate(&root, &names).unwrap(), ca, "kept");
        assert_eq!(
            std::fs::read_to_string(root.tls().join("tls.crt")).unwrap(),
            crt
        );
        let other = certificate(&root, &names[..1]).unwrap();
        assert_ne!(other, ca, "other names: made again");
        // No CA key is written.
        let mut files: Vec<String> = std::fs::read_dir(root.tls())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        files.sort();
        assert_eq!(files, ["ca.crt", "names", "tls.crt", "tls.key"]);
    }

    /// The certificate's chain verifies under its CA for each of its names
    /// and no other.
    #[test]
    fn the_certificate_verifies_for_its_names() {
        use rustls::client::danger::ServerCertVerifier as _;
        use rustls::pki_types::{CertificateDer, ServerName, UnixTime, pem::PemObject as _};
        let made = make_certificate(&["a.ns.svc".into(), "b.example".into()]).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_slice(made.ca.as_bytes()).unwrap())
            .unwrap();
        let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
            std::sync::Arc::new(roots),
            std::sync::Arc::new(rustls::crypto::ring::default_provider()),
        )
        .build()
        .unwrap();
        let leaf = CertificateDer::from_pem_slice(made.cert.as_bytes()).unwrap();
        for (name, ok) in [
            ("a.ns.svc", true),
            ("b.example", true),
            ("c.example", false),
        ] {
            let result = verifier.verify_server_cert(
                &leaf,
                &[],
                &ServerName::try_from(name).unwrap(),
                &[],
                UnixTime::now(),
            );
            assert_eq!(result.is_ok(), ok, "{name}: {result:?}");
        }
    }
}
