//! Reviewed grants (0310): a table the host fixes, so the actor it starts can
//! give each child exactly that child's reviewed manifest grants, not a share
//! of its own.
//!
//! `theater spawn --grants FILE` hands a table to the one actor that command
//! starts. Each line names a reviewed manifest by the sha256 of its exact
//! bytes:
//!
//! ```text
//! <64 hex>  <name>
//! ```
//!
//! When that actor spawns a child whose manifest text hashes to a listed line,
//! the child is **reviewed**: it is built the way a host-started actor is, from
//! the host's handlers, but from an empty base. It gets each permission its
//! manifest restricts to and nothing it leaves out, only the handlers its
//! manifest lists, and none of a list a handler reads as "any" when absent. It
//! stays its spawner's child. Any other spawn narrows from the spawner as
//! before. A child never holds a table: only the host passes one.
//!
//! The table must be the host's: not a symlink, owned by uid 0 and writable by
//! no one else, checked at each spawn (so a deploy needs no restart). A
//! reviewed manifest's package must be in the nix store, so the hash pins the
//! code as well as the grants.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::actor_manifest::{HandlerConfig, ManifestConfig};
use super::inheritance::{HandlerInheritance, HandlerPermissionPolicy};
use super::permissions::HandlerPermission;

/// The host's grant table: where it is, and what a trusted one looks like.
#[derive(Debug, Clone)]
pub struct GrantTable {
    path: PathBuf,
    owner: u32,
    store: String,
}

impl GrantTable {
    /// The table at `path`, which must be owned by uid 0, and whose reviewed
    /// packages must be under `/nix/store/`.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            owner: 0,
            store: "/nix/store/".to_string(),
        }
    }

    /// Tests only: CI can't make a uid-0 file or write into the nix store.
    /// Behind `test-support`, so no shipped build can make a table that skips
    /// the uid-0 or store checks (lux, #283).
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_tests(path: impl Into<PathBuf>, owner: u32, store: &str) -> Self {
        Self {
            path: path.into(),
            owner,
            store: store.to_string(),
        }
    }

    /// Is `manifest` reviewed? `Ok(Some(name))` if its source text's hash is
    /// listed (and its package is in the store), `Ok(None)` if it isn't
    /// listed, and an error if the table can't be trusted or a listed
    /// manifest's package is outside the store.
    pub fn reviewed(&self, manifest: &ManifestConfig) -> Result<Option<String>, String> {
        let Some(sha) = manifest.source_sha256 else {
            return Ok(None); // built in code, not parsed from text
        };
        let listed = self.lookup(&hex(&sha))?;
        let Some(name) = listed else {
            return Ok(None);
        };
        if !in_store(&manifest.package, &self.store) {
            return Err(format!(
                "reviewed manifest {} names a package outside {}: {}",
                name, self.store, manifest.package
            ));
        }
        Ok(Some(name))
    }

    /// The name listed for `sha` (64 lowercase hex), after checking the file.
    fn lookup(&self, sha: &str) -> Result<Option<String>, String> {
        let shown = self.path.display();
        let meta = std::fs::symlink_metadata(&self.path)
            .map_err(|e| format!("grant table {}: {}", shown, e))?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(format!("grant table {} is not a regular file", shown));
        }
        if meta.uid() != self.owner {
            return Err(format!(
                "grant table {} is owned by uid {}, not {}",
                shown,
                meta.uid(),
                self.owner
            ));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(format!(
                "grant table {} is writable by its group or others",
                shown
            ));
        }
        let text = std::fs::read_to_string(&self.path)
            .map_err(|e| format!("grant table {}: {}", shown, e))?;
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split_whitespace();
            let (Some(hash), Some(name), None) = (parts.next(), parts.next(), parts.next()) else {
                return Err(format!(
                    "grant table {} line {}: expected <sha256> <name>",
                    shown,
                    n + 1
                ));
            };
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(format!(
                    "grant table {} line {}: not a sha256",
                    shown,
                    n + 1
                ));
            }
            if hash.eq_ignore_ascii_case(sha) {
                return Ok(Some(name.to_string()));
            }
        }
        Ok(None)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// Is `package` a path inside `store` (no `..` stepping out)?
fn in_store(package: &str, store: &str) -> bool {
    package.starts_with(store)
        && !Path::new(package)
            .components()
            .any(|c| c.as_os_str() == "..")
}

/// A reviewed child's permissions: what its manifest restricts to, and nothing
/// it leaves out. An omitted or `inherit` policy is `disallow`, and an
/// allow-list a `restrict` leaves unset (which would read as "any") is empty.
/// Two unset lists keep their meaning, because the rest of the block states
/// it: a filesystem's `write_paths` (the readable paths, when `write` is on)
/// and an environment's `denied_vars` (a deny list).
pub fn reviewed_permissions(policy: &HandlerPermissionPolicy) -> HandlerPermission {
    let mut effective = stated_permissions(policy);
    fn none_when_unset(list: &mut Option<Vec<String>>, stated: &Option<Vec<String>>) {
        if stated.is_none() {
            *list = Some(Vec::new());
        }
    }
    if let (Some(e), HandlerInheritance::Restrict(s)) =
        (&mut effective.file_system, &policy.file_system)
    {
        none_when_unset(&mut e.allowed_paths, &s.allowed_paths);
        none_when_unset(&mut e.allowed_commands, &s.allowed_commands);
    }
    if let (Some(e), HandlerInheritance::Restrict(s)) =
        (&mut effective.http_client, &policy.http_client)
    {
        none_when_unset(&mut e.allowed_hosts, &s.allowed_hosts);
        none_when_unset(&mut e.allowed_methods, &s.allowed_methods);
    }
    if let (Some(e), HandlerInheritance::Restrict(s)) =
        (&mut effective.http_framework, &policy.http_framework)
    {
        none_when_unset(&mut e.allowed_routes, &s.allowed_routes);
        none_when_unset(&mut e.allowed_methods, &s.allowed_methods);
    }
    if let (Some(e), HandlerInheritance::Restrict(s)) = (&mut effective.process, &policy.process) {
        none_when_unset(&mut e.allowed_programs, &s.allowed_programs);
        none_when_unset(&mut e.allowed_paths, &s.allowed_paths);
    }
    if let (Some(e), HandlerInheritance::Restrict(s)) =
        (&mut effective.environment, &policy.environment)
    {
        none_when_unset(&mut e.allowed_vars, &s.allowed_vars);
        none_when_unset(&mut e.allowed_prefixes, &s.allowed_prefixes);
    }
    effective
}

/// Each permission the manifest restricts to, from the host's (unbounded) set;
/// every other permission disallowed.
fn stated_permissions(policy: &HandlerPermissionPolicy) -> HandlerPermission {
    fn only_stated<T: Clone>(p: &HandlerInheritance<T>) -> HandlerInheritance<T> {
        match p {
            HandlerInheritance::Restrict(t) => HandlerInheritance::Restrict(t.clone()),
            HandlerInheritance::Inherit | HandlerInheritance::Disallow => {
                HandlerInheritance::Disallow
            }
        }
    }
    let stated = HandlerPermissionPolicy {
        message_server: only_stated(&policy.message_server),
        file_system: only_stated(&policy.file_system),
        http_client: only_stated(&policy.http_client),
        http_framework: only_stated(&policy.http_framework),
        runtime: only_stated(&policy.runtime),
        store: only_stated(&policy.store),
        timing: only_stated(&policy.timing),
        process: only_stated(&policy.process),
        environment: only_stated(&policy.environment),
        random: only_stated(&policy.random),
    };
    HandlerPermission::calculate_effective(&HandlerPermission::root(), &stated)
}

/// The lists a handler reads as "any" when a config leaves them out. For a
/// reviewed child, left out means none.
const ANY_WHEN_ABSENT: &[(&str, &[&str])] = &[
    ("tcp", &["allowed_listen", "allowed_connect"]),
    (
        "udp",
        &[
            "allowed_bind_ports",
            "allowed_peers",
            "allowed_multicast_groups",
        ],
    ),
    ("process", &["allowed_programs"]),
    ("message-server", &["senders"]),
    ("rpc", &["callers"]),
];

/// A reviewed child's handler configs: each "any when absent" list it leaves
/// out filled in as empty.
pub fn reviewed_handler_configs(configs: &[HandlerConfig]) -> Vec<HandlerConfig> {
    configs
        .iter()
        .map(|config| {
            let keys = ANY_WHEN_ABSENT
                .iter()
                .find(|(ty, _)| *ty == config.type_name())
                .map(|(_, keys)| *keys)
                .unwrap_or(&[]);
            let mut config = config.clone();
            for key in keys {
                config.set_default(key, toml::Value::Array(Vec::new()));
            }
            config
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn table(dir: &Path, body: &str) -> GrantTable {
        let path = dir.join("grants");
        let _ = std::fs::remove_file(&path); // read-only from an earlier call
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        let uid = std::fs::metadata(&path).unwrap().uid();
        GrantTable::for_tests(path, uid, "/nix/store/")
    }

    const A: &str = "aa00000000000000000000000000000000000000000000000000000000000000";

    #[test]
    fn finds_a_listed_hash_skipping_comments_and_blank_lines() {
        let dir = tempfile::tempdir().unwrap();
        let t = table(
            dir.path(),
            &format!("# reviewed manifests\n\n{}  gate\n", A.to_uppercase()),
        );
        assert_eq!(t.lookup(A), Ok(Some("gate".to_string())));
        assert_eq!(t.lookup(&"b".repeat(64)), Ok(None));
    }

    #[test]
    fn refuses_a_malformed_line() {
        let dir = tempfile::tempdir().unwrap();
        for body in [
            "gate\n",
            &format!("{A}\n"),
            &format!("{A} gate extra\n"),
            "abc gate\n",
        ] {
            let t = table(dir.path(), body);
            assert!(t.lookup(A).is_err(), "{body:?}");
        }
    }

    #[test]
    fn a_package_must_be_inside_the_store() {
        assert!(in_store("/nix/store/abc-gate/gate.wasm", "/nix/store/"));
        assert!(!in_store("/nix/store/../tmp/gate.wasm", "/nix/store/"));
        assert!(!in_store("/tmp/gate.wasm", "/nix/store/"));
        assert!(!in_store("/nix/storex/gate.wasm", "/nix/store/"));
    }

    #[test]
    fn unset_lists_mean_none_for_a_reviewed_child() {
        let configs = vec![
            HandlerConfig::unit("tcp"),
            HandlerConfig::unit("message-server"),
            HandlerConfig::unit("timer"),
        ];
        let reviewed = reviewed_handler_configs(&configs);
        let tcp: toml::Table = reviewed[0].parse().unwrap();
        assert_eq!(tcp.get("allowed_listen"), Some(&toml::Value::Array(vec![])));
        assert_eq!(
            tcp.get("allowed_connect"),
            Some(&toml::Value::Array(vec![]))
        );
        let ms: toml::Table = reviewed[1].parse().unwrap();
        assert_eq!(ms.get("senders"), Some(&toml::Value::Array(vec![])));
        assert_eq!(reviewed[2], configs[2]);
    }
}
