//! The declaration of an environment: how to reach it, and the fingerprint that names it.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::time::Duration;

use serde::Serialize;
use sha2::{Digest, Sha256};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    /// The executor confines calls with the controller's session policy.
    #[default]
    Inherit,
    /// The environment is its own sandbox (a container); calls run in it as they are.
    None,
}

#[derive(Clone, Debug)]
pub struct Launch {
    /// The whole launcher command, ending in the executor's invocation.
    pub argv: Vec<String>,
    /// The working directory on the target.
    pub cwd: String,
    pub sandbox: SandboxMode,
    /// The launcher's declared environment, on top of `base_env`.
    pub env: BTreeMap<String, String>,
    /// What the launcher's environment starts from. The caller scrubs its own environment into
    /// this; nothing else of it reaches the launcher. Not part of the declaration.
    pub base_env: Vec<(OsString, OsString)>,
    /// How long the launcher and the handshake may take.
    pub connect_timeout: Duration,
}

impl Launch {
    pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

    /// SHA-256 over the canonical JSON of the declaration, hex. It changes when the declaration
    /// does and at no other time. Environment values go in hashed: they may be secrets.
    pub fn generation(&self) -> String {
        // Fields in alphabetical order: this is the canonical form.
        #[derive(Serialize)]
        struct Declaration<'a> {
            argv: &'a [String],
            cwd: &'a str,
            env: BTreeMap<&'a str, String>,
            sandbox: SandboxMode,
        }
        let env = self.env.iter().map(|(name, value)| (name.as_str(), hex::encode(Sha256::digest(value)))).collect();
        let declaration = Declaration { argv: &self.argv, cwd: &self.cwd, env, sandbox: self.sandbox };
        let json = serde_json::to_vec(&declaration).expect("strings serialize to JSON");
        hex::encode(Sha256::digest(json))
    }
}
