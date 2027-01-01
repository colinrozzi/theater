//! Permission hierarchy with “parent ≥ child” semantics.
//!
//! **Rule of thumb**
//! * `None` in a **parent** ⇒ capability is **denied** → child must also be `None`.
//! * `None` in a **child**  ⇒ it requests nothing extra → always allowed.
//!
//! For every permission struct `PartialOrd` is implemented such that
//! `parent >= child` **iff** the child does not exceed the authority of the parent.
//!
//! The top-level `HandlerPermission` aggregates all capability types and enforces the
//! rule field-by-field.

use serde::{Deserialize, Serialize};
use std::{cmp::Ordering, collections::HashSet, hash::Hash};

/// Trait for applying restrictions to permission types
pub trait RestrictWith<T> {
    fn restrict_with(&self, restriction: &T) -> Self;
}

/* ─────────────────────────────────────────────────────────────────────────── */
/*  Helper functions                                                          */
/* ─────────────────────────────────────────────────────────────────────────── */

/// Returns `true` when `candidate` is *totally* covered by `parent`.
pub fn permits(parent: &HandlerPermission, candidate: &HandlerPermission) -> bool {
    matches!(
        parent.partial_cmp(candidate),
        Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal)
    )
}

/// Generic helper: returns `true` when the **child** request is allowed under
/// the **parent** capability, according to the comparator `cmp` on concrete
/// values.
///
/// * `parent == None` and `child == Some(_)` → **false** (capability denied).
/// * `child  == None`                        → **true**  (child silent).
fn option_subset<P, F>(parent: &Option<P>, child: &Option<P>, cmp: F) -> bool
where
    F: Fn(&P, &P) -> bool,
{
    match (parent, child) {
        (_, None) => true,
        (None, Some(_)) => false,
        (Some(p), Some(c)) => cmp(p, c),
    }
}

/// Like [`option_subset`], for a field where `None` means **unrestricted** (an
/// allow-list or a limit that is unset): an unrestricted parent admits any
/// child, and an unrestricted child is wider than any restricted parent.
/// [`option_subset`] is right where `None` means the capability is absent.
fn option_within<P, F>(parent: &Option<P>, child: &Option<P>, cmp: F) -> bool
where
    F: Fn(&P, &P) -> bool,
{
    match (parent, child) {
        (None, _) => true,
        (Some(_), None) => false,
        (Some(p), Some(c)) => cmp(p, c),
    }
}

/// Convenience: is `parent` a **superset** of `child` for `Vec`s?
#[allow(clippy::ptr_arg)]
fn vec_superset<T: Eq + Hash>(parent: &Vec<T>, child: &Vec<T>) -> bool {
    parent
        .iter()
        .collect::<HashSet<_>>()
        .is_superset(&child.iter().collect::<HashSet<_>>())
}

/// Convenience: numeric ≤ (child ≤ parent).
fn le_num<T: PartialOrd>(parent: &T, child: &T) -> bool {
    child <= parent
}

/// Helper: intersection of two optional vectors, where `None` means
/// unrestricted (as in [`HandlerPermission::root`]): restricting `None` gives
/// the restriction, and restricting by `None` keeps what was there.
fn intersect_options<T: Clone + Eq + std::hash::Hash>(
    first: &Option<Vec<T>>,
    second: &Option<Vec<T>>,
) -> Option<Vec<T>> {
    match (first, second) {
        (Some(first_list), Some(second_list)) => {
            let first_set: HashSet<_> = first_list.iter().collect();
            let intersection: Vec<T> = second_list
                .iter()
                .filter(|item| first_set.contains(item))
                .cloned()
                .collect();
            Some(intersection)
        }
        (Some(first_list), None) => Some(first_list.clone()),
        (None, Some(second_list)) => Some(second_list.clone()),
        (None, None) => None,
    }
}

/// Helper: intersection of path lists with hierarchical logic
/// A path is allowed if it's a subdirectory of any allowed parent path.
/// `None` means unrestricted, as in [`intersect_options`].
fn intersect_path_options(
    parent_paths: &Option<Vec<String>>,
    child_paths: &Option<Vec<String>>,
) -> Option<Vec<String>> {
    match (parent_paths, child_paths) {
        (Some(parent_list), Some(child_list)) => {
            let allowed_paths: Vec<String> = child_list
                .iter()
                .filter(|child_path| {
                    // Check if child_path is a subdirectory of any parent path
                    parent_list.iter().any(|parent_path| {
                        let child_canonical = std::path::Path::new(child_path);
                        let parent_canonical = std::path::Path::new(parent_path);

                        // Check if child path starts with parent path
                        child_canonical.starts_with(parent_canonical)
                    })
                })
                .cloned()
                .collect();
            Some(allowed_paths)
        }
        (Some(parent_list), None) => Some(parent_list.clone()),
        (None, Some(child_list)) => Some(child_list.clone()),
        (None, None) => None,
    }
}

/* ─────────────────────────────────────────────────────────────────────────── */
/*  File-system permissions                                                   */
/* ─────────────────────────────────────────────────────────────────────────── */

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileSystemPermissions {
    pub read: bool,
    pub write: bool,
    pub execute: bool,
    pub allowed_commands: Option<Vec<String>>, // ⊇
    pub new_dir: Option<bool>,                 // ≥
    pub allowed_paths: Option<Vec<String>>,    // ⊇
    /// Where a write may land, within `allowed_paths`; `None` means anywhere
    /// they allow. Lets an actor read a path (another service's sessions, say)
    /// that it must not write.
    #[serde(default)]
    pub write_paths: Option<Vec<String>>, // ⊇
}

impl PartialOrd for FileSystemPermissions {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        if (!self.read & other.read)
            || (!self.write & other.write)
            || (!self.execute & other.execute)
        {
            return None;
        }
        if !option_subset(&self.new_dir, &other.new_dir, |p, c| p >= c) {
            return None;
        }
        if !option_within(
            &self.allowed_commands,
            &other.allowed_commands,
            vec_superset,
        ) {
            return None;
        }
        if !option_within(&self.allowed_paths, &other.allowed_paths, vec_superset) {
            return None;
        }
        if !option_within(&self.write_paths, &other.write_paths, vec_superset) {
            return None;
        }
        Some(if self == other {
            Ordering::Equal
        } else {
            Ordering::Greater
        })
    }
}

/* ─────────────────────────────────────────────────────────────────────────── */
/*  HTTP-client permissions                                                   */
/* ─────────────────────────────────────────────────────────────────────────── */

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HttpClientPermissions {
    pub allowed_methods: Option<Vec<String>>, // subset
    pub allowed_hosts: Option<Vec<String>>,   // subset
    pub max_redirects: Option<usize>,         // ≤
    pub timeout: Option<u64>,                 // ≤ (milliseconds)
    /// The most response-body bytes one request may read; unset takes the
    /// handler's default.
    #[serde(default)]
    pub max_response_bytes: Option<u64>, // ≤
}

impl PartialOrd for HttpClientPermissions {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        if !option_within(&self.allowed_methods, &other.allowed_methods, vec_superset) {
            return None;
        }
        if !option_within(&self.allowed_hosts, &other.allowed_hosts, vec_superset) {
            return None;
        }
        if !option_within(&self.max_redirects, &other.max_redirects, le_num) {
            return None;
        }
        if !option_within(&self.timeout, &other.timeout, le_num) {
            return None;
        }
        if !option_within(&self.max_response_bytes, &other.max_response_bytes, le_num) {
            return None;
        }
        Some(if self == other {
            Ordering::Equal
        } else {
            Ordering::Greater
        })
    }
}

/* ─────────────────────────────────────────────────────────────────────────── */
/*  HTTP-framework permissions                                               */
/* ─────────────────────────────────────────────────────────────────────────── */

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HttpFrameworkPermissions {
    pub allowed_routes: Option<Vec<String>>,  // subset
    pub allowed_methods: Option<Vec<String>>, // subset
    pub max_request_size: Option<usize>,      // ≤ (bytes)
}

impl PartialOrd for HttpFrameworkPermissions {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        if !option_within(&self.allowed_routes, &other.allowed_routes, vec_superset) {
            return None;
        }
        if !option_within(&self.allowed_methods, &other.allowed_methods, vec_superset) {
            return None;
        }
        if !option_within(&self.max_request_size, &other.max_request_size, le_num) {
            return None;
        }
        Some(if self == other {
            Ordering::Equal
        } else {
            Ordering::Greater
        })
    }
}

/* ─────────────────────────────────────────────────────────────────────────── */
/*  Process permissions                                                       */
/* ─────────────────────────────────────────────────────────────────────────── */

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcessPermissions {
    pub max_processes: usize,                  // ≥
    pub max_output_buffer: usize,              // ≥
    pub allowed_programs: Option<Vec<String>>, // subset
    pub allowed_paths: Option<Vec<String>>,    // subset
}

impl PartialOrd for ProcessPermissions {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        if self.max_processes < other.max_processes {
            return None;
        }
        if self.max_output_buffer < other.max_output_buffer {
            return None;
        }
        if !option_within(
            &self.allowed_programs,
            &other.allowed_programs,
            vec_superset,
        ) {
            return None;
        }
        if !option_within(&self.allowed_paths, &other.allowed_paths, vec_superset) {
            return None;
        }
        Some(if self == other {
            Ordering::Equal
        } else {
            Ordering::Greater
        })
    }
}

/* ─────────────────────────────────────────────────────────────────────────── */
/*  Environment permissions                                                   */
/* ─────────────────────────────────────────────────────────────────────────── */

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EnvironmentPermissions {
    pub allowed_vars: Option<Vec<String>>,     // subset
    pub denied_vars: Option<Vec<String>>,      // ⊆ (a child denies at least the parent's)
    pub allow_list_all: bool,                  // ≥ (true is more permissive)
    pub allowed_prefixes: Option<Vec<String>>, // subset
}

impl PartialOrd for EnvironmentPermissions {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        if !option_within(&self.allowed_vars, &other.allowed_vars, vec_superset) {
            return None;
        }
        // a deny list narrows by denying more: within the parent if it denies at
        // least everything the parent does (unset denies nothing, so is widest)
        if !option_within(&self.denied_vars, &other.denied_vars, |p, c| {
            vec_superset(c, p)
        }) {
            return None;
        }
        if !self.allow_list_all & other.allow_list_all {
            return None;
        }
        if !option_within(
            &self.allowed_prefixes,
            &other.allowed_prefixes,
            vec_superset,
        ) {
            return None;
        }
        Some(if self == other {
            Ordering::Equal
        } else {
            Ordering::Greater
        })
    }
}

/* ─────────────────────────────────────────────────────────────────────────── */
/*  Random permissions                                                        */
/* ─────────────────────────────────────────────────────────────────────────── */

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RandomPermissions {
    pub max_bytes: usize,          // ≥ (parent must allow at least as many)
    pub max_int: u64,              // ≥
    pub allow_crypto_secure: bool, // ≥
}

impl PartialOrd for RandomPermissions {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        if self.max_bytes < other.max_bytes {
            return None;
        }
        if self.max_int < other.max_int {
            return None;
        }
        if !self.allow_crypto_secure & other.allow_crypto_secure {
            return None;
        }
        Some(if self == other {
            Ordering::Equal
        } else {
            Ordering::Greater
        })
    }
}

/* ─────────────────────────────────────────────────────────────────────────── */
/*  Timing permissions                                                        */
/* ─────────────────────────────────────────────────────────────────────────── */

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TimingPermissions {
    pub max_sleep_duration: u64, // ms – greater value = more freedom
    pub min_sleep_duration: u64, // ms – smaller value = more freedom
}

impl PartialOrd for TimingPermissions {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        if self.max_sleep_duration < other.max_sleep_duration {
            return None;
        }
        if self.min_sleep_duration > other.min_sleep_duration {
            // parent enforces a higher minimum → child cannot go below it
            return None;
        }
        Some(if self == other {
            Ordering::Equal
        } else {
            Ordering::Greater
        })
    }
}

/* ─────────────────────────────────────────────────────────────────────────── */
/*  Simple capability types that are always “equal”                           */
/* ─────────────────────────────────────────────────────────────────────────── */

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MessageServerPermissions;
impl PartialOrd for MessageServerPermissions {
    fn partial_cmp(&self, _other: &Self) -> Option<Ordering> {
        Some(Ordering::Equal)
    }
}

/// Capability to drive the runtime-wide CONTROL interface (`theater:simple/runtime`):
/// managing/inspecting *any* actor by id, not just one's own children. Granular so a
/// read-only monitor (`inspect`) is distinct from a full controller (`inspect` + `mutate`).
/// The plain per-actor handle (`theater:simple/self`: log/self/shutdown) is ungated and
/// does NOT require this. An empty `runtime = {}` grants nothing (safe default).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct RuntimePermissions {
    /// Read-only control: list-actors, get-actor-status/state/manifest,
    /// subscribe-to-spawns.
    #[serde(default)]
    pub inspect: bool,
    /// Mutating control: spawn / spawn-and-wait / spawn-with / stop / kill any actor, and
    /// shut the runtime down.
    #[serde(default)]
    pub mutate: bool,
    /// Control over its own children only (0284): spawn / spawn-and-wait / spawn-with, and
    /// stop / kill / get-actor-* / list-actors for the actors this actor
    /// spawned, which its runtime handler remembers. Never another actor, never
    /// shutdown-runtime. `mutate` includes it.
    #[serde(default)]
    pub children: bool,
    /// A restriction, not a capability: spawn only the host's built-in
    /// packages (`RuntimeHandler::with_built_in`), by name. A spawn that brings
    /// its own wasm bytes, or names any other package (a file, a URL), is
    /// refused. Once set it holds for every actor below: a child may not drop it.
    #[serde(default)]
    pub built_in_only: bool,
}
impl PartialOrd for RuntimePermissions {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        // parent (self) must grant everything the child (other) requests; the child
        // exceeds the parent if it wants a capability the parent lacks.
        if (other.inspect && !self.inspect)
            || (other.mutate && !self.mutate)
            || (other.children && !(self.children || self.mutate))
            || (self.built_in_only && !other.built_in_only)
        {
            return None;
        }
        Some(if self == other {
            Ordering::Equal
        } else {
            Ordering::Greater
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StorePermissions;
impl PartialOrd for StorePermissions {
    fn partial_cmp(&self, _other: &Self) -> Option<Ordering> {
        Some(Ordering::Equal)
    }
}

/* ─────────────────────────────────────────────────────────────────────────── */
/*  Top-level aggregation                                                     */
/* ─────────────────────────────────────────────────────────────────────────── */

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct HandlerPermission {
    pub message_server: Option<MessageServerPermissions>,
    pub file_system: Option<FileSystemPermissions>,
    pub http_client: Option<HttpClientPermissions>,
    pub http_framework: Option<HttpFrameworkPermissions>,
    pub runtime: Option<RuntimePermissions>,
    pub store: Option<StorePermissions>,
    pub timing: Option<TimingPermissions>,
    pub process: Option<ProcessPermissions>,
    pub environment: Option<EnvironmentPermissions>,
    pub random: Option<RandomPermissions>,
}

impl HandlerPermission {
    /// Create a root permission set that allows all capabilities
    pub fn root() -> Self {
        HandlerPermission {
            message_server: Some(MessageServerPermissions),
            file_system: Some(FileSystemPermissions {
                read: true,
                write: true,
                execute: true,
                allowed_commands: None, // None means all commands allowed
                new_dir: Some(true),
                allowed_paths: Some(vec!["/".to_string()]), // Root can access all paths
                write_paths: None,
            }),
            http_client: Some(HttpClientPermissions {
                allowed_methods: None,    // None means all methods allowed
                allowed_hosts: None,      // None means all hosts allowed
                max_redirects: None,      // None means unlimited
                timeout: None,            // None means no timeout restriction
                max_response_bytes: None, // None means the handler's default
            }),
            http_framework: Some(HttpFrameworkPermissions {
                allowed_routes: None,
                allowed_methods: None,
                max_request_size: None,
            }),
            runtime: Some(RuntimePermissions {
                inspect: true,
                mutate: true,
                children: true,
                built_in_only: false,
            }),
            store: Some(StorePermissions),
            timing: Some(TimingPermissions {
                max_sleep_duration: u64::MAX,
                min_sleep_duration: 0,
            }),
            process: Some(ProcessPermissions {
                max_processes: usize::MAX,
                max_output_buffer: usize::MAX,
                allowed_programs: None,
                allowed_paths: None,
            }),
            environment: Some(EnvironmentPermissions {
                allowed_vars: None,
                denied_vars: None,
                allow_list_all: true,
                allowed_prefixes: None,
            }),
            random: Some(RandomPermissions {
                max_bytes: usize::MAX,
                max_int: u64::MAX,
                allow_crypto_secure: true,
            }),
        }
    }

    /// Calculate effective permissions from parent permissions and inheritance policy
    pub fn calculate_effective(
        parent_permissions: &HandlerPermission,
        policy: &crate::config::inheritance::HandlerPermissionPolicy,
    ) -> HandlerPermission {
        use crate::config::inheritance::apply_inheritance_policy;

        HandlerPermission {
            message_server: apply_inheritance_policy(
                &parent_permissions.message_server,
                &policy.message_server,
            ),
            file_system: apply_inheritance_policy(
                &parent_permissions.file_system,
                &policy.file_system,
            ),
            http_client: apply_inheritance_policy(
                &parent_permissions.http_client,
                &policy.http_client,
            ),
            http_framework: apply_inheritance_policy(
                &parent_permissions.http_framework,
                &policy.http_framework,
            ),
            runtime: apply_inheritance_policy(&parent_permissions.runtime, &policy.runtime),
            store: apply_inheritance_policy(&parent_permissions.store, &policy.store),
            timing: apply_inheritance_policy(&parent_permissions.timing, &policy.timing),
            process: apply_inheritance_policy(&parent_permissions.process, &policy.process),
            environment: apply_inheritance_policy(
                &parent_permissions.environment,
                &policy.environment,
            ),
            random: apply_inheritance_policy(&parent_permissions.random, &policy.random),
        }
    }
}

impl PartialOrd for HandlerPermission {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        use Ordering::*;
        // Check every field with `option_subset` and capability-specific `>=`.
        let checks = [
            option_subset(&self.message_server, &other.message_server, |p, c| p >= c),
            option_subset(&self.file_system, &other.file_system, |p, c| p >= c),
            option_subset(&self.http_client, &other.http_client, |p, c| p >= c),
            option_subset(&self.http_framework, &other.http_framework, |p, c| p >= c),
            option_subset(&self.runtime, &other.runtime, |p, c| p >= c),
            option_subset(&self.store, &other.store, |p, c| p >= c),
            option_subset(&self.timing, &other.timing, |p, c| p >= c),
            option_subset(&self.process, &other.process, |p, c| p >= c),
            option_subset(&self.environment, &other.environment, |p, c| p >= c),
            option_subset(&self.random, &other.random, |p, c| p >= c),
        ];
        if !checks.iter().all(|&ok| ok) {
            return None;
        }
        let strictly = [
            self.message_server != other.message_server,
            self.file_system != other.file_system,
            self.http_client != other.http_client,
            self.http_framework != other.http_framework,
            self.runtime != other.runtime,
            self.store != other.store,
            self.timing != other.timing,
            self.process != other.process,
            self.environment != other.environment,
            self.random != other.random,
        ]
        .iter()
        .any(|&d| d);
        Some(if strictly { Greater } else { Equal })
    }
}

/* ─────────────────────────────────────────────────────────────────────────── */
/*  RestrictWith implementations                                               */
/* ─────────────────────────────────────────────────────────────────────────── */

impl RestrictWith<FileSystemPermissions> for FileSystemPermissions {
    fn restrict_with(&self, restriction: &FileSystemPermissions) -> Self {
        FileSystemPermissions {
            read: self.read && restriction.read,
            write: self.write && restriction.write,
            execute: self.execute && restriction.execute,
            allowed_commands: intersect_options(
                &self.allowed_commands,
                &restriction.allowed_commands,
            ),
            new_dir: self
                .new_dir
                .and_then(|p| restriction.new_dir.map(|r| p && r)),
            allowed_paths: intersect_path_options(&self.allowed_paths, &restriction.allowed_paths),
            write_paths: intersect_path_options(&self.write_paths, &restriction.write_paths),
        }
    }
}

impl RestrictWith<HttpClientPermissions> for HttpClientPermissions {
    fn restrict_with(&self, restriction: &HttpClientPermissions) -> Self {
        HttpClientPermissions {
            allowed_methods: intersect_options(&self.allowed_methods, &restriction.allowed_methods),
            allowed_hosts: intersect_options(&self.allowed_hosts, &restriction.allowed_hosts),
            max_redirects: match (self.max_redirects, restriction.max_redirects) {
                (Some(parent), Some(restrict)) => Some(parent.min(restrict)),
                (Some(parent), None) => Some(parent),
                (None, _) => None,
            },
            timeout: match (self.timeout, restriction.timeout) {
                (Some(parent), Some(restrict)) => Some(parent.min(restrict)),
                (Some(parent), None) => Some(parent),
                (None, _) => None,
            },
            max_response_bytes: match (self.max_response_bytes, restriction.max_response_bytes) {
                (Some(parent), Some(restrict)) => Some(parent.min(restrict)),
                (parent, restrict) => parent.or(restrict),
            },
        }
    }
}

impl RestrictWith<HttpFrameworkPermissions> for HttpFrameworkPermissions {
    fn restrict_with(&self, restriction: &HttpFrameworkPermissions) -> Self {
        HttpFrameworkPermissions {
            allowed_routes: intersect_options(&self.allowed_routes, &restriction.allowed_routes),
            allowed_methods: intersect_options(&self.allowed_methods, &restriction.allowed_methods),
            max_request_size: match (self.max_request_size, restriction.max_request_size) {
                (Some(parent), Some(restrict)) => Some(parent.min(restrict)),
                (Some(parent), None) => Some(parent),
                (None, _) => None,
            },
        }
    }
}

impl RestrictWith<ProcessPermissions> for ProcessPermissions {
    fn restrict_with(&self, restriction: &ProcessPermissions) -> Self {
        ProcessPermissions {
            max_processes: self.max_processes.min(restriction.max_processes),
            max_output_buffer: self.max_output_buffer.min(restriction.max_output_buffer),
            allowed_programs: intersect_options(
                &self.allowed_programs,
                &restriction.allowed_programs,
            ),
            allowed_paths: intersect_path_options(&self.allowed_paths, &restriction.allowed_paths),
        }
    }
}

impl RestrictWith<EnvironmentPermissions> for EnvironmentPermissions {
    fn restrict_with(&self, restriction: &EnvironmentPermissions) -> Self {
        EnvironmentPermissions {
            allowed_vars: intersect_options(&self.allowed_vars, &restriction.allowed_vars),
            denied_vars: match (&self.denied_vars, &restriction.denied_vars) {
                (Some(parent), Some(restrict)) => {
                    let mut combined = parent.clone();
                    combined.extend_from_slice(restrict);
                    combined.dedup();
                    Some(combined)
                }
                (Some(parent), None) => Some(parent.clone()),
                (None, Some(restrict)) => Some(restrict.clone()),
                (None, None) => None,
            },
            allow_list_all: self.allow_list_all && restriction.allow_list_all,
            allowed_prefixes: intersect_options(
                &self.allowed_prefixes,
                &restriction.allowed_prefixes,
            ),
        }
    }
}

impl RestrictWith<RandomPermissions> for RandomPermissions {
    fn restrict_with(&self, restriction: &RandomPermissions) -> Self {
        RandomPermissions {
            max_bytes: self.max_bytes.min(restriction.max_bytes),
            max_int: self.max_int.min(restriction.max_int),
            allow_crypto_secure: self.allow_crypto_secure && restriction.allow_crypto_secure,
        }
    }
}

impl RestrictWith<TimingPermissions> for TimingPermissions {
    fn restrict_with(&self, restriction: &TimingPermissions) -> Self {
        TimingPermissions {
            max_sleep_duration: self.max_sleep_duration.min(restriction.max_sleep_duration),
            min_sleep_duration: self.min_sleep_duration.max(restriction.min_sleep_duration),
        }
    }
}

// Simple permissions that don't restrict
impl RestrictWith<MessageServerPermissions> for MessageServerPermissions {
    fn restrict_with(&self, _restriction: &MessageServerPermissions) -> Self {
        self.clone()
    }
}

impl RestrictWith<RuntimePermissions> for RuntimePermissions {
    fn restrict_with(&self, restriction: &RuntimePermissions) -> Self {
        // Intersect: a restricted grant keeps a capability only if BOTH allow it.
        // `mutate` includes `children`, on either side.
        RuntimePermissions {
            inspect: self.inspect && restriction.inspect,
            mutate: self.mutate && restriction.mutate,
            children: (self.children || self.mutate)
                && (restriction.children || restriction.mutate),
            // a restriction: either side's holds
            built_in_only: self.built_in_only || restriction.built_in_only,
        }
    }
}

impl RestrictWith<StorePermissions> for StorePermissions {
    fn restrict_with(&self, _restriction: &StorePermissions) -> Self {
        self.clone()
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn test_unset_lists_and_limits_mean_unrestricted() {
        let http = |hosts: Option<Vec<&str>>, redirects: Option<usize>| HttpClientPermissions {
            allowed_methods: None,
            allowed_hosts: hosts.map(|v| v.into_iter().map(String::from).collect()),
            max_redirects: redirects,
            timeout: None,
            max_response_bytes: None,
        };
        // an unrestricted parent admits a restricted child, never the reverse
        assert!(http(None, None) >= http(Some(vec!["a.example"]), Some(3)));
        assert!(!(http(Some(vec!["a.example"]), None) >= http(None, None)));
        assert!(!(http(None, Some(3)) >= http(None, None)));
        assert!(
            http(Some(vec!["a.example", "b.example"]), Some(5))
                >= http(Some(vec!["a.example"]), Some(3))
        );
        // max_response_bytes: a child may lower it, never raise or unset it;
        // restricting an unset one gives the restriction.
        let body = |n: Option<u64>| HttpClientPermissions {
            max_response_bytes: n,
            ..http(None, None)
        };
        assert!(body(Some(10)) >= body(Some(5)));
        assert!(!(body(Some(5)) >= body(Some(10))));
        assert!(!(body(Some(5)) >= body(None)));
        assert_eq!(body(None).restrict_with(&body(Some(5))), body(Some(5)));
        assert_eq!(body(Some(3)).restrict_with(&body(Some(5))), body(Some(3)));
        assert_eq!(body(Some(3)).restrict_with(&body(None)), body(Some(3)));
        // a capability that is absent is still narrower than one that is present
        let mut with = HandlerPermission::root();
        let mut without = HandlerPermission::root();
        without.http_client = None;
        assert!(with >= without);
        with.http_client = None;
        assert!(with >= without);
    }

    #[test]
    fn test_denied_vars_narrow_by_denying_more() {
        let env = |denied: Option<Vec<&str>>| EnvironmentPermissions {
            allowed_vars: None,
            denied_vars: denied.map(|v| v.into_iter().map(String::from).collect()),
            allow_list_all: false,
            allowed_prefixes: None,
        };
        let parent = env(Some(vec!["SECRET"]));
        assert!(parent >= env(Some(vec!["SECRET", "TOKEN"])));
        assert!(!(parent >= env(Some(vec!["TOKEN"]))));
        assert!(!(parent >= env(None)));
        assert!(env(None) >= parent);
    }

    #[test]
    fn test_write_paths_narrow_and_intersect() {
        let fs = |write_paths: Option<Vec<&str>>| FileSystemPermissions {
            read: true,
            write: true,
            execute: false,
            allowed_commands: None,
            new_dir: None,
            allowed_paths: Some(vec!["/".to_string()]),
            write_paths: write_paths.map(|v| v.into_iter().map(String::from).collect()),
        };
        let parent = fs(Some(vec!["/data", "/logs"]));
        // a child may narrow write_paths (compared as sets, like allowed_paths),
        // never widen or drop them
        assert!(parent >= fs(Some(vec!["/data"])));
        assert!(!(parent >= fs(Some(vec!["/private"]))));
        // a child without write_paths may write anywhere: wider, not narrower
        assert!(!(parent >= fs(None)));
        assert!(fs(None) >= parent);
        // restricting intersects them, as allowed_paths, and a child without
        // write_paths keeps its parent's: this is what narrows a spawn
        assert_eq!(
            parent.restrict_with(&fs(None)).write_paths,
            parent.write_paths
        );
        let r = fs(Some(vec!["/data"])).restrict_with(&fs(Some(vec!["/data/sub", "/private"])));
        assert_eq!(r.write_paths, Some(vec!["/data/sub".to_string()]));
        assert_eq!(
            fs(None).restrict_with(&fs(Some(vec!["/data"]))).write_paths,
            Some(vec!["/data".to_string()])
        );
        // the root grant writes anywhere its allowed_paths allow
        assert_eq!(
            HandlerPermission::root().file_system.unwrap().write_paths,
            None
        );
        // an older manifest without the key still parses
        let old: FileSystemPermissions = serde_json::from_str(
            r#"{"read":true,"write":true,"execute":false,"allowed_commands":null,"new_dir":null,"allowed_paths":["/"]}"#,
        )
        .unwrap();
        assert_eq!(old.write_paths, None);
    }

    use super::*;

    #[test]
    fn test_runtime_permissions_hierarchy() {
        let full = RuntimePermissions {
            inspect: true,
            mutate: true,
            children: false,
            built_in_only: false,
        };
        let inspect_only = RuntimePermissions {
            inspect: true,
            mutate: false,
            children: false,
            built_in_only: false,
        };
        let none = RuntimePermissions::default();

        // Parent covers child -> Some(Greater/Equal); child exceeds parent -> None.
        assert_eq!(full.partial_cmp(&full), Some(std::cmp::Ordering::Equal));
        assert_eq!(
            full.partial_cmp(&inspect_only),
            Some(std::cmp::Ordering::Greater)
        );
        assert_eq!(full.partial_cmp(&none), Some(std::cmp::Ordering::Greater));
        assert_eq!(
            inspect_only.partial_cmp(&none),
            Some(std::cmp::Ordering::Greater)
        );
        // inspect-only cannot grant mutate; none cannot grant inspect.
        assert_eq!(inspect_only.partial_cmp(&full), None);
        assert_eq!(none.partial_cmp(&inspect_only), None);
    }

    #[test]
    fn test_runtime_permissions_restrict_with_intersects() {
        let full = RuntimePermissions {
            inspect: true,
            mutate: true,
            children: false,
            built_in_only: false,
        };
        let inspect_only = RuntimePermissions {
            inspect: true,
            mutate: false,
            children: false,
            built_in_only: false,
        };
        let mutate_only = RuntimePermissions {
            inspect: false,
            mutate: true,
            children: false,
            built_in_only: false,
        };
        // Restricting full by inspect-only yields inspect-only.
        assert_eq!(full.restrict_with(&inspect_only), inspect_only);
        // Restricting inspect-only by mutate-only yields nothing (disjoint).
        assert_eq!(
            inspect_only.restrict_with(&mutate_only),
            RuntimePermissions::default()
        );
    }

    /// `built_in_only` narrows: a child keeps it, and may take it on
    #[test]
    fn test_runtime_built_in_only() {
        let children = RuntimePermissions {
            children: true,
            ..Default::default()
        };
        let built_in = RuntimePermissions {
            children: true,
            built_in_only: true,
            ..Default::default()
        };
        // a parent held to built-ins may not grant a child free of them
        assert_eq!(built_in.partial_cmp(&children), None);
        assert!(built_in.partial_cmp(&built_in).is_some());
        // a free parent may hold a child to them
        assert!(children.partial_cmp(&built_in).is_some());
        // restricting either way keeps the restriction
        assert_eq!(children.restrict_with(&built_in), built_in);
        assert_eq!(built_in.restrict_with(&children), built_in);
    }

    /// 0284: `children` is its own grant, which `mutate` includes.
    #[test]
    fn test_runtime_children_grant() {
        let mutate = RuntimePermissions {
            mutate: true,
            ..Default::default()
        };
        let children = RuntimePermissions {
            children: true,
            ..Default::default()
        };
        let inspect = RuntimePermissions {
            inspect: true,
            ..Default::default()
        };
        // a mutate parent may grant children; a children parent may not grant
        // mutate; an inspect parent may grant neither
        assert!(mutate.partial_cmp(&children).is_some());
        assert_eq!(children.partial_cmp(&mutate), None);
        assert_eq!(inspect.partial_cmp(&children), None);
        assert_eq!(
            children.partial_cmp(&children),
            Some(std::cmp::Ordering::Equal)
        );
        // a mutate grant restricted to children keeps children, not mutate
        assert_eq!(mutate.restrict_with(&children), children);
        // a children grant restricted by mutate stays children
        assert_eq!(children.restrict_with(&mutate), children);
        // and restricted by inspect it is gone
        assert_eq!(
            children.restrict_with(&inspect),
            RuntimePermissions::default()
        );
    }

    // Helper function to create a full-capability filesystem permission
    fn full_filesystem_permissions() -> FileSystemPermissions {
        FileSystemPermissions {
            read: true,
            write: true,
            execute: true,
            allowed_commands: Some(vec![
                "ls".to_string(),
                "cat".to_string(),
                "echo".to_string(),
            ]),
            new_dir: Some(true),
            allowed_paths: Some(vec![
                "/home".to_string(),
                "/tmp".to_string(),
                "/data".to_string(),
            ]),
            write_paths: None,
        }
    }

    #[test]
    fn test_filesystem_restrict_with_boolean_flags() {
        let parent = full_filesystem_permissions();
        let restriction = FileSystemPermissions {
            read: false,
            write: true,
            execute: false,
            allowed_commands: None,
            new_dir: None,
            allowed_paths: None,
            write_paths: None,
        };

        let result = parent.restrict_with(&restriction);

        assert!(!result.read);
        assert!(result.write);
        assert!(!result.execute);
    }

    #[test]
    fn test_security_property_child_cannot_exceed_parent() {
        let parent = FileSystemPermissions {
            read: true,
            write: false,
            execute: true,
            allowed_commands: Some(vec!["ls".to_string()]),
            new_dir: Some(false),
            allowed_paths: Some(vec!["/home".to_string()]),
            write_paths: None,
        };

        let greedy_restriction = FileSystemPermissions {
            read: true,
            write: true, // Child wants write but parent doesn't have it
            execute: true,
            allowed_commands: Some(vec!["ls".to_string(), "rm".to_string()]),
            new_dir: Some(true),
            allowed_paths: Some(vec!["/home".to_string(), "/root".to_string()]),
            write_paths: None,
        };

        let result = parent.restrict_with(&greedy_restriction);

        assert!(result.read);
        assert!(!result.write); // Parent doesn't have it
        assert!(result.execute);
        assert_eq!(result.allowed_commands, Some(vec!["ls".to_string()]));
        assert_eq!(result.new_dir, Some(false));
        assert_eq!(result.allowed_paths, Some(vec!["/home".to_string()]));
    }

    #[test]
    fn test_root_permissions_comprehensive() {
        let root = HandlerPermission::root();

        assert!(root.file_system.is_some());
        assert!(root.http_client.is_some());
        assert!(root.process.is_some());

        let fs = root.file_system.unwrap();
        assert!(fs.read && fs.write && fs.execute);
        assert_eq!(fs.allowed_commands, None);
        assert_eq!(fs.allowed_paths, Some(vec!["/".to_string()]));
    }
}
