//! The functions' generated TypeScript, kept current as `rayfin dev` keeps it: `src/types.ts`, whose
//! `AppFunctionsSchema` types `client.functions.<name>.invoke(...)` in the frontend, and
//! `src/secrets.generated.ts`, which types `ctx.Secrets`. [`FunctionsService`] generates them
//! when the functions start and again whenever their sources or secrets change, with the
//! project's own Rayfin CLI (`js/functions-types.mjs`): what they hold depends on its version.
//! The CLI leaves a file whose content stays the same as it is.
//!
//! A stamp in the cache folder remembers what each generation read and wrote: while none of it
//! changed, generating again would change nothing, so it is skipped. What it read is the CLI,
//! `rayfin/rayfin.yml` and `rayfin/.env`, the environment variables the CLI reads and, for the
//! types, the functions' sources and the installed packages.
//!
//! [`FunctionsService`]: crate::FunctionsService

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use ring::digest::{Context, SHA256};
use rl_node::{Helper, LineSink, NodeError, NodeRuntime};
use serde::{Deserialize, Serialize};

use crate::metadata::{newest_input_except, node_path};

const HELPER: Helper = Helper::new(
    "functions-types",
    include_str!("../../../js/functions-types.mjs"),
);

/// The stamps of the last generation of the types and of the secrets only, in the cache folder.
const TYPES_STAMP: &str = "functions-types.stamp.json";
const SECRETS_STAMP: &str = "functions-secrets.stamp.json";
/// Bump when what a stamp holds changes meaning.
const STAMP_VERSION: u32 = 1;
/// The package with the generator, as the helper finds it.
const CLI_PACKAGE: [&str; 2] = ["@microsoft", "rayfin-cli"];
/// What the CLI reads from the environment while it generates.
const CLI_ENV: [&str; 2] = ["RAYFIN_ENV_FILE", "RAYFIN_FEATURE_FLAGS"];
/// The files in `node_modules` that npm, pnpm and yarn rewrite when they install packages.
const INSTALL_MARKERS: [&str; 4] = [
    ".package-lock.json",
    ".modules.yaml",
    ".yarn-state.yml",
    ".yarn-integrity",
];

/// What a generation changed.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Generated {
    /// The version of the Rayfin CLI that generated the files.
    pub cli_version: String,
    /// The files it changed, relative to the functions package, such as `src/types.ts`.
    pub written: Vec<String>,
}

/// The generated types could not be regenerated; the files keep what they had.
#[derive(Debug, thiserror::Error)]
pub enum TypegenError {
    #[error(
        "could not regenerate the functions' generated types (src/types.ts) in {}: {message}",
        dir.display()
    )]
    Generate { dir: PathBuf, message: String },
    #[error(
        "could not regenerate the functions' generated types (src/types.ts) in {}: {source}",
        dir.display()
    )]
    Node {
        dir: PathBuf,
        #[source]
        source: NodeError,
    },
}

/// How a generation went, for hosts ([`FunctionsConfig::on_typegen`]).
///
/// [`FunctionsConfig::on_typegen`]: crate::FunctionsConfig::on_typegen
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypegenOutcome {
    /// The generated files are current; `written` are those that changed.
    Current { written: Vec<String> },
    /// They could not be regenerated, for this reason.
    Failed { message: String },
}

/// Receives the outcome of each generation.
pub type TypegenObserver = Arc<dyn Fn(&TypegenOutcome) + Send + Sync>;

/// Regenerates the generated types of the functions in `functions_dir` with the Rayfin CLI that
/// Node resolves from there, as `rayfin dev` does, unless the last generation (stamped in
/// `cache_dir`, which also holds the helper) read and wrote what is there now.
pub async fn generate(
    node: &NodeRuntime,
    functions_dir: &Path,
    cache_dir: &Path,
    sink: LineSink,
) -> Result<Generated, TypegenError> {
    run(node, functions_dir, cache_dir, sink, false).await
}

/// Regenerates only `src/secrets.generated.ts`, as `rayfin dev` does before it builds the
/// functions: a build of handlers that read `ctx.Secrets.<NAME>` fails without the names. Skipped
/// as [`generate`] is.
pub async fn generate_secrets(
    node: &NodeRuntime,
    functions_dir: &Path,
    cache_dir: &Path,
    sink: LineSink,
) -> Result<Generated, TypegenError> {
    run(node, functions_dir, cache_dir, sink, true).await
}

async fn run(
    node: &NodeRuntime,
    functions_dir: &Path,
    cache_dir: &Path,
    sink: LineSink,
    secrets_only: bool,
) -> Result<Generated, TypegenError> {
    let dir = node_path(functions_dir);
    // Taken first: a file saved while the CLI generates makes the next generation run.
    let fingerprint = Fingerprint::of(&dir, secrets_only);
    if let Some(cli_version) = fingerprint
        .as_ref()
        .and_then(|fingerprint| fingerprint.current(cache_dir))
    {
        tracing::debug!(
            "the functions' generated {} are current",
            if secrets_only { "secrets" } else { "types" }
        );
        return Ok(Generated {
            cli_version,
            written: Vec::new(),
        });
    }
    let input = serde_json::json!({ "functionsDir": dir, "secretsOnly": secrets_only });
    let generated: Generated = rl_node::run_helper(node, &HELPER, cache_dir, &dir, &input, sink)
        .await
        .map_err(|error| match error {
            NodeError::Helper { message, .. } => TypegenError::Generate {
                dir: dir.clone(),
                message,
            },
            source => TypegenError::Node {
                dir: dir.clone(),
                source,
            },
        })?;
    if let Some(fingerprint) = fingerprint {
        fingerprint.save(cache_dir, &generated.cli_version);
    }
    Ok(generated)
}

/// What a generation reads, and the files it writes.
struct Fingerprint {
    /// Where its stamp is kept, in the cache folder.
    stamp_file: &'static str,
    /// A digest of what it reads.
    key: String,
    outputs: Vec<PathBuf>,
}

/// What the last generation read ([`Fingerprint::key`]) and what its files held after it.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Stamp {
    key: String,
    cli_version: String,
    /// The digest of each output, in [`Fingerprint::outputs`]' order (`None`: no file).
    outputs: Vec<Option<String>>,
}

impl Fingerprint {
    /// `None` when the CLI isn't installed beside the functions: the generation says why.
    fn of(functions_dir: &Path, secrets_only: bool) -> Option<Self> {
        let cli = find_cli(functions_dir)?;
        let mut digest = Digest::default();
        digest.add(&STAMP_VERSION.to_le_bytes());
        digest.add(HELPER.source.as_bytes());
        digest.add(&[u8::from(secrets_only)]);
        digest.add(functions_dir.as_os_str().as_encoded_bytes());
        digest.add(cli.as_os_str().as_encoded_bytes());
        digest.add_file(&cli.join("package.json"));
        let config_dir = project_root(functions_dir).map(|root| root.join("rayfin"));
        for file in ["rayfin.yml", ".env"] {
            match &config_dir {
                Some(dir) => digest.add_file(&dir.join(file)),
                None => digest.add_optional(None),
            }
        }
        for name in CLI_ENV {
            let value = std::env::var_os(name);
            digest.add_optional(value.as_ref().map(|value| value.as_encoded_bytes()));
        }
        let src = functions_dir.join("src");
        let secrets = src.join("secrets.generated.ts");
        if secrets_only {
            return Some(Self {
                stamp_file: SECRETS_STAMP,
                key: digest.finish(),
                outputs: vec![secrets],
            });
        }
        let types = src.join("types.ts");
        let skipped = [types.clone(), secrets.clone()];
        digest.add_time(newest_input_except(functions_dir, &skipped));
        for dir in functions_dir.ancestors() {
            for marker in INSTALL_MARKERS {
                digest.add_time(modified(&dir.join("node_modules").join(marker)));
            }
        }
        // The CLI 2.0 also writes the contract of the app's dynamic auth claims, in `auth/`
        // beside the functions and in the functions themselves.
        let mut outputs = vec![types, secrets, functions_dir.join("claims.contract.json")];
        if let Some(parent) = functions_dir.parent() {
            let auth = parent.join("auth");
            outputs.push(auth.join("claims.generated.d.ts"));
            outputs.push(auth.join("claims.contract.json"));
        }
        Some(Self {
            stamp_file: TYPES_STAMP,
            key: digest.finish(),
            outputs,
        })
    }

    /// The CLI version of the last generation, when it read what is there now and its files
    /// still hold what it left.
    fn current(&self, cache_dir: &Path) -> Option<String> {
        let bytes = fs::read(cache_dir.join(self.stamp_file)).ok()?;
        let stamp: Stamp = serde_json::from_slice(&bytes).ok()?;
        (stamp.key == self.key && stamp.outputs == self.outputs_now()).then_some(stamp.cli_version)
    }

    fn outputs_now(&self) -> Vec<Option<String>> {
        self.outputs
            .iter()
            .map(|path| {
                fs::read(path).ok().map(|bytes| {
                    let mut digest = Digest::default();
                    digest.add(&bytes);
                    digest.finish()
                })
            })
            .collect()
    }

    /// Remembers a generation that succeeded.
    fn save(&self, cache_dir: &Path, cli_version: &str) {
        let stamp = Stamp {
            key: self.key.clone(),
            cli_version: cli_version.to_owned(),
            outputs: self.outputs_now(),
        };
        let saved = serde_json::to_vec(&stamp)
            .map_err(std::io::Error::other)
            .and_then(|bytes| {
                fs::create_dir_all(cache_dir)?;
                fs::write(cache_dir.join(self.stamp_file), bytes)
            });
        if let Err(error) = saved {
            tracing::debug!("could not save the stamp of the functions' generated types: {error}");
        }
    }
}

/// SHA-256 over length-prefixed parts, so that their boundaries count.
struct Digest(Context);

impl Default for Digest {
    fn default() -> Self {
        Self(Context::new(&SHA256))
    }
}

impl Digest {
    fn add(&mut self, part: &[u8]) {
        self.0.update(&(part.len() as u64).to_le_bytes());
        self.0.update(part);
    }

    fn add_optional(&mut self, part: Option<&[u8]>) {
        match part {
            Some(part) => {
                self.0.update(&[1]);
                self.add(part);
            }
            None => self.0.update(&[0]),
        }
    }

    fn add_file(&mut self, path: &Path) {
        self.add_optional(fs::read(path).ok().as_deref());
    }

    fn add_time(&mut self, time: Option<SystemTime>) {
        let nanos = time
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|since| since.as_nanos().to_le_bytes());
        self.add_optional(nanos.as_ref().map(|nanos| nanos.as_slice()));
    }

    fn finish(self) -> String {
        hex::encode(self.0.finish())
    }
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|meta| meta.modified()).ok()
}

/// The Rayfin CLI's package folder, as Node finds it from the functions (the helper's `findCli`).
fn find_cli(functions_dir: &Path) -> Option<PathBuf> {
    functions_dir.ancestors().find_map(|dir| {
        let cli = CLI_PACKAGE
            .iter()
            .fold(dir.join("node_modules"), |path, part| path.join(part));
        cli.join("package.json").is_file().then_some(cli)
    })
}

/// The nearest folder with `rayfin/rayfin.yml`, from the functions up, as the CLI finds the
/// project.
fn project_root(functions_dir: &Path) -> Option<&Path> {
    functions_dir
        .ancestors()
        .find(|dir| dir.join("rayfin").join("rayfin.yml").is_file())
}
