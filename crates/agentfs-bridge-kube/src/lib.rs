//! The files bridge in a cluster (docs/bridge.md): the binary
//! `agentfs-bridge run --config FILE`, which follows one forge repository's
//! requests on its files branch and turns each approved one into a live
//! patch of one volume. It runs the service's loop
//! (`agentfs_service::bridge::driver`) on its adapters: the GitHub `Forge`
//! ([`github`]), the Job `Validator` and the canary ([`validator`]), the
//! volume as its PV and Secret name it ([`volume`]), and the loop's signals
//! as metrics ([`metrics`]); it polls the forge every 60 seconds.

pub mod config;
pub mod github;
pub mod metrics;
pub mod validator;
pub mod volume;
