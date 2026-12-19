use serde::{Deserialize, Serialize};
use std::fmt::Display;
use std::path::PathBuf;
use tracing::debug;

use super::inheritance::{is_default_permission_policy, HandlerPermissionPolicy};
use super::permissions::HandlerPermission;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackageConfig {
    pub name: String,
    pub package_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestConfig {
    pub name: String,
    pub version: String,
    pub package: String,
    pub description: Option<String>,
    pub long_description: Option<String>,
    /// Initial state to pass to the actor's init function.
    /// Can be a JSON string that will be converted to bytes.
    pub initial_state: Option<String>,
    /// Operator's assertion that `package` is a content-addressed URL
    /// whose bytes will not change for the lifetime of the theater
    /// process. When `true`, the runtime handler's wasm fetch goes through
    /// the runtime's [`crate::utils::ResourceCache`] — the first spawn
    /// pays the round-trip, subsequent spawns hit the cache.
    ///
    /// Default `false`: every spawn refetches. Set `true` for release
    /// assets (`https://github.com/.../releases/download/vX.Y.Z/foo.wasm`)
    /// or operator-controlled CDN paths; leave `false` for branch-tip
    /// URLs even if "main rarely changes."
    #[serde(default)]
    pub static_package: bool,
    #[serde(default, skip_serializing_if = "is_default_permission_policy")]
    pub permission_policy: HandlerPermissionPolicy,
    #[serde(default, rename = "handler")]
    pub handlers: Vec<HandlerConfig>,
}

impl Display for ManifestConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ManifestConfig(name: {}, version: {}, package: {}, description: {:?}, long_description: {:?}, initial_state: {:?}, permission_policy: {:?}, handlers: {:?})",
            self.name,
            self.version,
            self.package,
            self.description,
            self.long_description,
            self.initial_state,
            self.permission_policy,
            self.handlers
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventServerConfig {
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    pub chain_events: bool,
    pub level: String,
    pub output: LogOutput,
    pub log_dir: Option<PathBuf>,
    pub file_path: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogOutput {
    Stdout,
    File,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            chain_events: true,
            level: "info".to_string(),
            output: LogOutput::File,
            log_dir: Some(PathBuf::from("logs")),
            file_path: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct InterfacesConfig {
    #[serde(default)]
    pub implements: String,
    pub requires: Vec<String>,
}

/// One `[[handler]]` block from a manifest, kept as its **raw table** (including
/// the `type` discriminant).
///
/// Handler configs are no longer a closed enum in core. Each handler owns its
/// typed config struct and deserializes it from this raw table via
/// [`HandlerConfig::parse`]; the runtime pairs a config with its handler by
/// [`type_name`](Self::type_name). Adding a handler — including a third-party one
/// — needs no change here.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(transparent)]
pub struct HandlerConfig {
    raw: toml::Table,
}

impl HandlerConfig {
    /// Build a handler config from a `type` tag and a typed config value.
    /// Serializes `config` to a table and stamps the `type` in. Used for
    /// programmatic manifests (tests, embedders).
    pub fn new(type_name: &str, config: impl Serialize) -> Self {
        let mut raw = match toml::Value::try_from(config) {
            Ok(toml::Value::Table(t)) => t,
            _ => toml::Table::new(),
        };
        raw.insert(
            "type".to_string(),
            toml::Value::String(type_name.to_string()),
        );
        Self { raw }
    }

    /// Build a handler config carrying only its `type` (no fields) — for the unit
    /// configs (`self`, `runtime`, `message-server`, …).
    pub fn unit(type_name: &str) -> Self {
        let mut raw = toml::Table::new();
        raw.insert(
            "type".to_string(),
            toml::Value::String(type_name.to_string()),
        );
        Self { raw }
    }

    /// The `type` discriminant — matches the handler's `name()`.
    pub fn type_name(&self) -> &str {
        self.raw
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
    }

    /// A deny block, `deny = true`: the actor gets no handler of this type at
    /// all, so neither do its children (ticket 0352). It must be the only
    /// block for its type and carry no other keys
    /// ([`Self::check_deny`]).
    pub fn denied(&self) -> bool {
        self.raw.contains_key("deny")
    }

    /// Check a block's `deny` key: if present it must be `true`, with no
    /// settings beside `type`.
    pub fn check_deny(&self) -> Result<(), String> {
        match self.raw.get("deny") {
            None => Ok(()),
            Some(toml::Value::Boolean(true)) if self.raw.len() == 2 => Ok(()),
            Some(toml::Value::Boolean(true)) => {
                Err("a deny block takes no other settings".to_string())
            }
            Some(_) => Err("deny must be true (leave the block out to inherit)".to_string()),
        }
    }

    /// Deserialize this handler's typed config from the raw table. The `type` key
    /// is dropped first so configs that `deny_unknown_fields` still parse.
    pub fn parse<T: serde::de::DeserializeOwned>(&self) -> Result<T, toml::de::Error> {
        let mut table = self.raw.clone();
        table.remove("type");
        toml::Value::Table(table).try_into()
    }
}

/// Configuration for the Replay handler
/// This handler replays an actor from a recorded event chain
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReplayHandlerConfig {
    /// Path to the JSON file containing the recorded event chain
    pub chain: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TimingHostConfig {
    #[serde(default = "default_max_sleep_duration")]
    pub max_sleep_duration: u64,
    #[serde(default = "default_min_sleep_duration")]
    pub min_sleep_duration: u64,
}

fn default_max_sleep_duration() -> u64 {
    // Default to 1 hour maximum sleep duration (in milliseconds)
    3600000
}

fn default_min_sleep_duration() -> u64 {
    // Default to 1 millisecond minimum sleep duration
    1
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpServerHandlerConfig {
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebSocketServerHandlerConfig {
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FileSystemHandlerConfig {
    pub path: Option<PathBuf>,
    pub new_dir: Option<bool>,
    pub allowed_commands: Option<Vec<String>>,
}

/// Configuration for the outbound HTTP client handler.
/// `allowed_hosts` is a per-manifest allowlist: an actor may only reach hosts
/// named here. An empty (or absent) allowlist rejects every outbound request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct HttpClientHandlerConfig {
    #[serde(default)]
    pub allowed_hosts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct HttpFrameworkHandlerConfig {}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProcessHostConfig {
    #[serde(default = "default_max_processes")]
    pub max_processes: usize,
    #[serde(default = "default_max_output_buffer")]
    pub max_output_buffer: usize,
    pub allowed_programs: Option<Vec<String>>,
    pub allowed_paths: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnvironmentHandlerConfig {
    /// Optional allowlist of environment variable names that can be accessed
    pub allowed_vars: Option<Vec<String>>,
    /// Optional denylist of environment variable names that cannot be accessed
    pub denied_vars: Option<Vec<String>>,
    /// Whether to allow listing all environment variables (default: false for security)
    #[serde(default)]
    pub allow_list_all: bool,
    /// Optional prefix filter - only allow vars starting with these prefixes
    pub allowed_prefixes: Option<Vec<String>>,
}

impl EnvironmentHandlerConfig {
    pub fn is_variable_allowed(&self, var_name: &str) -> bool {
        // Check denied list first
        if let Some(denied) = &self.denied_vars {
            if denied.contains(&var_name.to_string()) {
                return false;
            }
        }

        // Check allowed list
        if let Some(allowed) = &self.allowed_vars {
            return allowed.contains(&var_name.to_string());
        }

        // Check allowed prefixes
        if let Some(prefixes) = &self.allowed_prefixes {
            return prefixes.iter().any(|prefix| var_name.starts_with(prefix));
        }

        // If no restrictions are configured, allow all except denied
        self.denied_vars.is_none()
            || !self
                .denied_vars
                .as_ref()
                .unwrap()
                .contains(&var_name.to_string())
    }
}

fn default_max_processes() -> usize {
    // Default to 10 processes per actor
    10
}

fn default_max_output_buffer() -> usize {
    // Default to 1MB output buffer
    1024 * 1024
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RandomHandlerConfig {
    /// Optional fixed seed for reproducible random numbers (useful for testing)
    pub seed: Option<u64>,
    /// Maximum number of bytes that can be generated in a single call (default: 1MB)
    #[serde(default = "default_max_random_bytes")]
    pub max_bytes: usize,
    /// Maximum number for random integer generation (default: u64::MAX)
    #[serde(default = "default_max_random_int")]
    pub max_int: u64,
    /// Whether to allow cryptographically secure random numbers (default: false)
    #[serde(default)]
    pub allow_crypto_secure: bool,
}

fn default_max_random_bytes() -> usize {
    1024 * 1024 // 1MB
}

fn default_max_random_int() -> u64 {
    // I don't know why but toml serialization thinks u64::MAX is too large
    // I found this: https://github.com/anoma/anoma/pull/488#r723982322
    // that says that toml cannot handle values larger than i64::MAX - 1
    //
    // sorry if you run into this
    9223372036854775807 // i64::MAX - 1
}

impl ManifestConfig {
    /// Loads a manifest configuration from a TOML file.
    ///
    /// ## Purpose
    ///
    /// This method reads a manifest file from disk, parses it as TOML, and constructs
    /// a ManifestConfig instance. It's the primary way to load actor configurations
    /// from the filesystem.
    ///
    /// ## Parameters
    ///
    /// * `path` - Path to the TOML manifest file
    ///
    /// ## Returns
    ///
    /// * `Ok(ManifestConfig)` - The successfully parsed configuration
    /// * `Err(anyhow::Error)` - If the file cannot be read or contains invalid TOML
    ///
    /// ## Example
    ///
    /// ```rust
    /// use theater::ManifestConfig;
    /// use std::path::Path;
    ///
    /// fn example() -> anyhow::Result<()> {
    ///     let config = ManifestConfig::from_file(Path::new("manifest.toml"))?;
    ///     println!("Loaded actor: {}", config.name);
    ///     Ok(())
    /// }
    /// ```
    pub fn from_file<P: AsRef<std::path::Path>>(path: P) -> anyhow::Result<Self> {
        // Route through `from_str` so the redacted logging + sanitized parse
        // error apply here too.
        let content = std::fs::read_to_string(path)?;
        Self::from_str(&content)
    }

    /// Loads a manifest configuration from a TOML string.
    ///
    /// ## Purpose
    ///
    /// This method parses a string containing TOML data and constructs a ManifestConfig
    /// instance. This is useful when the manifest content is available in memory rather
    /// than in a file.
    ///
    /// ## Parameters
    ///
    /// * `content` - TOML string containing the manifest configuration
    ///
    /// ## Returns
    ///
    /// * `Ok(ManifestConfig)` - The successfully parsed configuration
    /// * `Err(anyhow::Error)` - If the string contains invalid TOML
    ///
    /// ## Example
    ///
    /// ```rust
    /// use theater::ManifestConfig;
    ///
    /// fn example() -> anyhow::Result<()> {
    ///     let toml_content = r#"
    ///         name = "example-actor"
    ///         package = "./example.wasm"
    ///     "#;
    ///     
    ///     let config = ManifestConfig::from_str(toml_content)?;
    ///     println!("Loaded actor: {}", config.name);
    ///     Ok(())
    /// }
    /// ```
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(content: &str) -> anyhow::Result<Self> {
        // SECURITY: never log raw manifest content. `initial_state` can carry
        // secrets (bearer tokens, DKIM seeds, per-tenant keys, anything
        // push-spawned), so a full-content log leaks them to the journal. Log
        // only a redacted fingerprint (byte length).
        tracing::debug!("Parsing manifest TOML ({} bytes)", content.len());

        let config: ManifestConfig = match toml::from_str(content) {
            Ok(config) => {
                tracing::debug!("Successfully parsed manifest TOML");
                config
            }
            Err(e) => {
                // A toml error's first line is "TOML parse error at line L,
                // column C" — the location, with no source content. The
                // remaining lines render the offending source span, which may
                // sit inside a secret-bearing value, so they must NOT be logged
                // OR propagated (an upstream logger would re-leak them). Keep
                // the location only.
                let rendered = e.to_string();
                let location = rendered.lines().next().unwrap_or("TOML parse error");
                tracing::error!(
                    "Failed to parse manifest TOML ({} bytes): {}",
                    content.len(),
                    location
                );
                return Err(anyhow::anyhow!(
                    "failed to parse manifest TOML ({} bytes): {}",
                    content.len(),
                    location
                ));
            }
        };

        // Debug logging to trace permission parsing
        tracing::info!(
            "Parsed manifest permission_policy: {:?}",
            config.permission_policy
        );
        tracing::info!(
            "Parsed manifest file_system inheritance: {:?}",
            config.permission_policy.file_system
        );

        Ok(config)
    }

    /// Loads a manifest configuration from a byte vector.
    ///
    /// ## Purpose
    ///
    /// This method converts a byte vector to a UTF-8 string, parses it as TOML,
    /// and constructs a ManifestConfig instance. This is useful when the manifest
    /// content is available as raw bytes, such as when loaded from a content store.
    ///
    /// ## Parameters
    ///
    /// * `content` - Byte vector containing UTF-8 encoded TOML data
    ///
    /// ## Returns
    ///
    /// * `Ok(ManifestConfig)` - The successfully parsed configuration
    /// * `Err(anyhow::Error)` - If the bytes cannot be converted to valid UTF-8 or contain invalid TOML
    ///
    /// ## Example
    ///
    /// ```rust
    /// use theater::ManifestConfig;
    ///
    /// fn example() -> anyhow::Result<()> {
    ///     let bytes = vec![/* ... */];
    ///     let config = ManifestConfig::from_vec(bytes)?;
    ///     println!("Loaded actor: {}", config.name);
    ///     Ok(())
    /// }
    /// ```
    pub fn from_vec(content: Vec<u8>) -> anyhow::Result<Self> {
        // Route through `from_str` so the redacted logging + sanitized parse
        // error apply here too (this is the push-spawn path).
        Self::from_str(&String::from_utf8(content)?)
    }

    /// Gets the name of the actor.
    ///
    /// ## Purpose
    ///
    /// This method provides access to the actor's name, which is its primary
    /// identifier in logs and diagnostics.
    ///
    /// ## Returns
    ///
    /// A string reference to the actor's name
    ///
    /// ## Example
    ///
    /// ```rust
    /// # use theater::ManifestConfig;
    /// # fn example(config: &ManifestConfig) {
    /// println!("Actor name: {}", config.name());
    /// # }
    /// ```
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Loads a manifest configuration from a TOML string (alias for from_str).
    ///
    /// ## Purpose
    ///
    /// This method parses a string containing TOML data and constructs a ManifestConfig
    /// instance. This is an alias for `from_str` for API clarity.
    ///
    /// ## Parameters
    ///
    /// * `content` - TOML string containing the manifest configuration
    ///
    /// ## Returns
    ///
    /// * `Ok(ManifestConfig)` - The successfully parsed configuration
    /// * `Err(anyhow::Error)` - If the string contains invalid TOML
    pub fn from_toml_str(content: &str) -> anyhow::Result<Self> {
        Self::from_str(content)
    }

    /// Converts the manifest to a fixed byte representation.
    ///
    /// ## Purpose
    ///
    /// This method serializes the manifest to a standardized byte representation
    /// suitable for content-addressed storage. The goal is to ensure that identical
    /// manifests produce identical byte representations, enabling deduplication.
    ///
    /// ## Returns
    ///
    /// A byte vector containing the serialized manifest
    ///
    /// ## Example
    ///
    /// ```rust
    /// # use theater::ManifestConfig;
    /// # fn example(config: ManifestConfig) {
    /// let bytes = config.into_fixed_bytes();
    /// println!("Serialized manifest: {} bytes", bytes.unwrap().len());
    /// # }
    /// ```
    ///
    /// ## Implementation Notes
    ///
    /// This is intended to store a manifest in the content store in such a way that there is only
    /// one representation per possible manifest. The current implementation uses TOML serialization,
    /// but this might be refined in the future to guarantee consistent representations.
    pub fn into_fixed_bytes(self) -> Result<Vec<u8>, anyhow::Error> {
        // SECURITY: do not dump the config or the serialized TOML — both carry
        // `initial_state` (and thus any secret). Log a redacted summary only.
        debug!("Serializing manifest '{}' to fixed bytes", self.name);
        let serialized = toml::to_string(&self)
            .map_err(|e| anyhow::anyhow!("Failed to serialize manifest: {}", e))?;
        debug!(
            "Serialized manifest '{}' ({} bytes)",
            self.name,
            serialized.len()
        );
        Ok(serialized.into_bytes())
    }

    /// Calculate effective permissions based on parent permissions and this manifest's policy
    pub fn calculate_effective_permissions(
        &self,
        parent_permissions: &HandlerPermission,
    ) -> HandlerPermission {
        tracing::info!(
            "Calculating effective permissions from parent: {:?}",
            parent_permissions
        );
        tracing::info!("Using permission policy: {:?}", self.permission_policy);

        let effective =
            HandlerPermission::calculate_effective(parent_permissions, &self.permission_policy);

        tracing::info!("Calculated effective permissions: {:?}", effective);
        tracing::info!(
            "Effective filesystem permissions: {:?}",
            effective.file_system
        );

        effective
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_error_never_leaks_manifest_content() {
        // A manifest whose secret-bearing `initial_state` triggers a parse error
        // (here an unterminated triple-quoted string — the real cutover trigger)
        // must NOT echo the secret in the returned error. The error should carry
        // the location + a byte length, never the raw content. Guards the
        // secrets-in-logs hazard (bearer tokens, DKIM seeds, per-tenant keys).
        let canary = "SECRET-CANARY-123";
        let bad = format!(
            "name = \"x\"\nversion = \"0.1.0\"\npackage = \"p.wasm\"\n\
             initial_state = '''{{\"bearer\":\"{canary}\"\n"
        );

        let err = ManifestConfig::from_str(&bad)
            .expect_err("unterminated triple-quote must fail to parse");
        let msg = err.to_string();

        assert!(
            !msg.contains(canary),
            "parse error leaked the secret: {msg}"
        );
        // Still useful for debugging: it names the failure + the content size.
        assert!(
            msg.contains("parse manifest TOML") && msg.contains("bytes"),
            "error should carry a redacted location/length, got: {msg}"
        );

        // from_vec is the push-spawn path and must be equally safe.
        let err_vec = ManifestConfig::from_vec(bad.into_bytes())
            .expect_err("from_vec must fail on the same input");
        assert!(
            !err_vec.to_string().contains(canary),
            "from_vec leaked the secret: {}",
            err_vec
        );
    }

    #[test]
    fn test_manifest_permission_policy_parsing() {
        // Test the correct permission_policy structure
        let toml_content = r#"
            name = "test-actor"
            version = "0.1.0"
            package = "test.wasm"
            
            [permission_policy.file_system]
            type = "restrict"
            [permission_policy.file_system.config]
            read = true
            write = true
            execute = false
            allowed_paths = ["/tmp/test"]
        "#;

        let manifest = ManifestConfig::from_str(toml_content).unwrap();

        // Check that the permission policy was parsed correctly
        match &manifest.permission_policy.file_system {
            crate::config::inheritance::HandlerInheritance::Restrict(perms) => {
                assert!(perms.read);
                assert!(perms.write);
                assert!(!perms.execute);
                assert_eq!(perms.allowed_paths, Some(vec!["/tmp/test".to_string()]));
            }
            _ => panic!("Expected Restrict variant with FileSystemPermissions"),
        }
    }

    #[test]
    fn test_manifest_wrong_permissions_structure() {
        // Test what happens with your original structure
        let toml_content = r#"
            name = "test-actor"
            version = "0.1.0"
            package = "test.wasm"
            
            [permissions.file_system]
            read = true
            write = true
            execute = false
            allowed_paths = ["/tmp/test"]
        "#;

        let manifest = ManifestConfig::from_str(toml_content).unwrap();

        // This should result in default (Inherit) since the structure is wrong
        match &manifest.permission_policy.file_system {
            crate::config::inheritance::HandlerInheritance::Inherit => {
                println!("As expected, wrong structure results in Inherit");
            }
            other => panic!("Expected Inherit, got: {:?}", other),
        }
    }
}
