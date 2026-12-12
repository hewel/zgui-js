use crate::bounded_fs::{self, BoundedReadError};
use crate::runtime_paths::{canonical_absolute, path_name, template};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::{
    cell::{OnceCell, RefCell},
    collections::BTreeMap,
    error::Error,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

type Result<T, E = Box<dyn Error>> = std::result::Result<T, E>;
const MAX_RESOURCE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CHUNKS: usize = 256;
const MAX_WORKERS: usize = 32;
pub(crate) const PREFLIGHT_CHUNK_MODULE: &str = "<package-preflight>";

crate::schema::object_struct! {
/// One sealed lazy/shared JS chunk and its paired source map.
#[derive(PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ChunkEntry {
    pub path: String,
    pub source_map: String,
}
}

crate::schema::object_struct! {
/// One sealed isolated compute worker entrypoint and its paired source map.
#[derive(PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkerEntry {
    pub name: String,
    pub path: String,
    pub source_map: String,
}
}

pub const HOST_API_VERSION: u32 = 1;
pub const SCHEMA_VERSION: u32 = 2;

/// Coarse-grained resource budget tier declared by a sealed base package.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResourceProfile {
    #[default]
    Standard,
    Extended,
}

impl ResourceProfile {
    #[must_use]
    pub const fn is_standard(&self) -> bool {
        matches!(self, Self::Standard)
    }

    #[must_use]
    pub const fn memory_limit_bytes(self) -> usize {
        match self {
            Self::Standard => js_runtime::STANDARD_MEMORY_LIMIT_BYTES,
            Self::Extended => js_runtime::EXTENDED_MEMORY_LIMIT_BYTES,
        }
    }

    #[must_use]
    pub const fn stack_limit_bytes(self) -> usize {
        match self {
            Self::Standard => js_runtime::STANDARD_STACK_LIMIT_BYTES,
            Self::Extended => js_runtime::EXTENDED_STACK_LIMIT_BYTES,
        }
    }

    #[must_use]
    pub const fn turn_timeout(self) -> std::time::Duration {
        match self {
            Self::Standard => js_runtime::STANDARD_TURN_TIMEOUT,
            Self::Extended => js_runtime::EXTENDED_TURN_TIMEOUT,
        }
    }

    #[must_use]
    pub const fn mount_timeout(self) -> std::time::Duration {
        match self {
            Self::Standard => js_runtime::STANDARD_MOUNT_TIMEOUT,
            Self::Extended => js_runtime::EXTENDED_MOUNT_TIMEOUT,
        }
    }

    #[must_use]
    pub const fn default_worker_heap_bytes(self) -> usize {
        match self {
            Self::Standard => host_services::compute_worker::DEFAULT_WORKER_HEAP_BYTES,
            Self::Extended => host_services::compute_worker::EXTENDED_DEFAULT_WORKER_HEAP_BYTES,
        }
    }

    #[must_use]
    pub const fn default_worker_turn_timeout(self) -> std::time::Duration {
        match self {
            Self::Standard => host_services::compute_worker::STANDARD_WORKER_TURN_TIMEOUT,
            Self::Extended => host_services::compute_worker::EXTENDED_WORKER_TURN_TIMEOUT,
        }
    }

    #[must_use]
    pub const fn worker_mailbox_bytes(self) -> usize {
        match self {
            Self::Standard => host_services::compute_worker::DEFAULT_STANDARD_MAILBOX_BYTES,
            Self::Extended => host_services::compute_worker::DEFAULT_EXTENDED_MAILBOX_BYTES,
        }
    }

    pub(crate) fn dev_leak_warning_threshold(self, limit_bytes: u64) -> u64 {
        let cap = match self {
            Self::Standard => 16 * 1024 * 1024,
            Self::Extended => 32 * 1024 * 1024,
        };
        (limit_bytes / 4).min(cap)
    }

    #[must_use]
    pub const fn max_worker_heap_bytes(self) -> usize {
        match self {
            Self::Standard => host_services::compute_worker::STANDARD_MAX_WORKER_HEAP_BYTES,
            Self::Extended => host_services::compute_worker::EXTENDED_MAX_WORKER_HEAP_BYTES,
        }
    }

    #[must_use]
    pub const fn max_worker_binary_message_bytes(self) -> usize {
        match self {
            Self::Standard => host_services::compute_worker::STANDARD_MAX_BINARY_MESSAGE_BYTES,
            Self::Extended => host_services::compute_worker::EXTENDED_MAX_BINARY_MESSAGE_BYTES,
        }
    }

    #[must_use]
    pub fn worker_session_budget(self) -> host_services::compute_worker::WorkerSessionMemoryBudget {
        match self {
            Self::Standard => host_services::compute_worker::WorkerSessionMemoryBudget::standard(),
            Self::Extended => host_services::compute_worker::WorkerSessionMemoryBudget::extended(),
        }
    }
}

crate::schema::object_struct! {
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Manifest {
    pub schema_version: u32,
    pub id: String,
    pub host_api_version: u32,
    pub entry: String,
    pub source_map: String,
    /// Optional source-inclusive V8 code cache format (`"v8-codecache-v1"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytecode_format: Option<String>,
    /// Optional exact code cache ABI tag matching the linked V8 engine and its flags.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine_abi: Option<String>,
    /// Optional closed graph of additional JS chunks sealed into `artifactDigests`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chunks: Vec<ChunkEntry>,
    /// Optional sealed isolated compute workers declared by the package.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub workers: Vec<WorkerEntry>,
    pub styles: Vec<String>,
    pub assets: Vec<String>,
    pub fonts: Vec<Font>,
    /// Optional primary window configuration sealed into the package manifest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowConfig>,
    /// Base-package resource budget tier (`"standard"` default, omitted when canonical).
    #[serde(default, skip_serializing_if = "ResourceProfile::is_standard")]
    pub resource_profile: ResourceProfile,
    /// Host authority sealed into the package identity; omitted declarations grant nothing.
    #[serde(default, skip_serializing_if = "Capabilities::is_empty")]
    pub capabilities: Capabilities,
    pub style_system: StyleSystem,
    #[serde(deserialize_with = "unique_digests")]
    pub artifact_digests: BTreeMap<String, String>,
    pub build_id: String,
}
}

crate::schema::object_struct! {
/// Clipboard capability flags; writes are allowed by default, reads require declaration or user gesture.
#[derive(Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct ClipboardCapabilities {
    /// Allows reading the clipboard outside an active user-gesture turn.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub read: bool,
}
}

impl ClipboardCapabilities {
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        !self.read
    }
}

crate::schema::object_struct! {
/// App-scoped SQLite database declarations.
#[derive(Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct SqliteCapabilities {
    /// Named SQLite databases this application may open.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub databases: Vec<String>,
}
}

impl SqliteCapabilities {
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.databases.is_empty()
    }
}

crate::schema::object_struct! {
/// One pre-declared directory allowlist grant.
#[derive(PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FileDirectoryGrant {
    pub path: String,
    pub mode: host_services::fs::FileMode,
}
}

crate::schema::object_struct! {
/// Directory allowlists and the ceiling for persisted workspace grants.
#[derive(PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FilesCapabilities {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub directories: Vec<FileDirectoryGrant>,
    #[serde(default = "default_allow_bookmarks", skip_serializing_if = "is_true")]
    pub allow_bookmarks: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only_grants: bool,
}
}

crate::schema::object_struct! {
/// Desktop filesystem capabilities, independent of confined workspace files.
#[derive(Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct SystemFilesCapabilities {
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub read: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub write: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub trash: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub volumes: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub thumbnails: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub open_external: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub directories: Vec<FileDirectoryGrant>,
}
}

impl SystemFilesCapabilities {
    fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    fn covers(&self, other: &Self) -> bool {
        (!other.read || self.read)
            && (!other.write || self.write)
            && (!other.trash || self.trash)
            && (!other.volumes || self.volumes)
            && (!other.thumbnails || self.thumbnails)
            && (!other.open_external || self.open_external)
            && other.directories.iter().all(|wanted| {
                self.directories.iter().any(|grant| {
                    grant.path == wanted.path
                        && (grant.mode == wanted.mode
                            || grant.mode == host_services::fs::FileMode::ReadWrite)
                })
            })
    }
}

fn is_true(value: &bool) -> bool {
    *value
}

fn default_allow_bookmarks() -> bool {
    true
}

impl Default for FilesCapabilities {
    fn default() -> Self {
        Self {
            directories: Vec::new(),
            allow_bookmarks: true,
            read_only_grants: false,
        }
    }
}

impl FilesCapabilities {
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.directories.is_empty() && self.allow_bookmarks && !self.read_only_grants
    }

    pub(crate) fn workspace_grant_ceiling(
        &self,
    ) -> host_services::fs::WorkspaceGrantCeiling {
        use host_services::fs::WorkspaceGrantCeiling;
        if !self.allow_bookmarks {
            WorkspaceGrantCeiling::Disabled
        } else if self.read_only_grants {
            WorkspaceGrantCeiling::ReadOnly
        } else {
            WorkspaceGrantCeiling::ReadWrite
        }
    }
}

crate::schema::object_struct! {
/// Lossless per-origin network transport rule (prevents global flags from polluting other origins).
#[derive(Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct NetworkOriginRule {
    pub origin: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub allow_insecure_http: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub allow_private_networks: bool,
}
}

crate::schema::object_struct! {
/// Origin-allowlisted outbound network capability declarations.
#[derive(Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct NetworkCapabilities {
    /// Exact normalized origins (`scheme://host[:port]`) governed by top-level boolean flags.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub origins: Vec<String>,
    /// Per-origin transport rules that isolate `allowInsecureHttp` and `allowPrivateNetworks`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub origin_rules: Vec<NetworkOriginRule>,
    /// Explicitly permits `http://` and `ws://` origins when listed in legacy `origins`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub allow_insecure_http: bool,
    /// Explicitly permits loopback, link-local, and RFC1918/ULA private destinations for legacy `origins`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub allow_private_networks: bool,
}
}

fn parse_canonical_network_origin(
    entry: &str,
    field: &str,
) -> std::result::Result<host_services::network::Origin, String> {
    let origin = host_services::network::Origin::parse_manifest_entry(entry)
        .map_err(|e| format!("invalid {field} entry {entry:?}: {e}"))?;
    if origin.to_string() != *entry {
        return Err(format!(
            "{field} entry {entry:?} must be in canonical form {:?}",
            origin.to_string()
        ));
    }
    Ok(origin)
}

impl NetworkCapabilities {
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.origins.is_empty()
            && self.origin_rules.is_empty()
            && !self.allow_insecure_http
            && !self.allow_private_networks
    }

    pub(crate) fn to_origin_rules(
        &self,
    ) -> std::result::Result<Vec<host_services::network::OriginRule>, String> {
        let mut rules = Vec::with_capacity(self.origins.len() + self.origin_rules.len());
        let mut seen = std::collections::BTreeSet::new();
        for entry in &self.origins {
            let origin = parse_canonical_network_origin(entry, "capabilities.network.origins")?;
            if !seen.insert(origin.clone()) {
                return Err(format!(
                    "duplicate capabilities.network.origins entry: {entry:?}"
                ));
            }
            rules.push(host_services::network::OriginRule {
                origin,
                allow_insecure_http: self.allow_insecure_http,
                allow_private_networks: self.allow_private_networks,
            });
        }
        for rule in &self.origin_rules {
            let origin =
                parse_canonical_network_origin(&rule.origin, "capabilities.network.originRules")?;
            if !seen.insert(origin.clone()) {
                return Err(format!(
                    "duplicate capabilities.network origin rule: {:?}",
                    rule.origin
                ));
            }
            rules.push(host_services::network::OriginRule {
                origin,
                allow_insecure_http: rule.allow_insecure_http,
                allow_private_networks: rule.allow_private_networks,
            });
        }
        Ok(rules)
    }

    pub(crate) fn to_origin_policy(
        &self,
    ) -> std::result::Result<host_services::network::OriginPolicy, String> {
        let rules = self.to_origin_rules()?;
        host_services::network::OriginPolicy::from_rules(rules)
            .map_err(|e| format!("invalid capabilities.network policy: {e}"))
    }
}

pub(crate) fn valid_file_directory_path(path: &str) -> bool {
    if canonical_absolute(path) {
        return true;
    }
    let (root, tail) = match path.split_once('/') {
        Some((root, tail)) => (root, Some(tail)),
        None => (path, None),
    };
    if !matches!(root, "$HOME" | "$XDG_DATA_HOME" | "$XDG_DOCUMENTS_DIR") {
        return false;
    }
    tail.is_none_or(|t| {
        t.split('/')
            .all(|part| crate::runtime_paths::safe_segment(part) && !part.contains('$'))
    })
}

crate::schema::object_struct! {
/// Base-package recipients trusted to receive scoped descriptors.
#[derive(Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct DescriptorHandoffCapabilities {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unix_sockets: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub named_sockets: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<String>,
}
}

impl DescriptorHandoffCapabilities {
    fn is_empty(&self) -> bool {
        self.unix_sockets.is_empty() && self.named_sockets.is_empty() && self.commands.is_empty()
    }

    fn covers(&self, other: &Self) -> bool {
        [
            (&self.unix_sockets, &other.unix_sockets),
            (&self.named_sockets, &other.named_sockets),
            (&self.commands, &other.commands),
        ]
        .into_iter()
        .all(|(allowed, requested)| requested.iter().all(|entry| allowed.contains(entry)))
    }
}

crate::schema::object_struct! {
/// Host privileges requested by the package, all denied by default.
#[derive(Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct Capabilities {
    /// Allows the session to create desktop shell surfaces.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub shell_surfaces: bool,
    /// Allows the session to request a compositor session lock.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub session_lock: bool,
    /// Allows runtime offscreen PNG capture of live nodes via `captureNodePng`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub offscreen_capture: bool,
    /// Literal or templated directory prefixes for read-only `file://` images.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub image_prefixes: Vec<String>,
    /// Names of read-only image directory prefixes that may be bound at launch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub named_image_prefixes: Vec<String>,
    /// Literal or templated exact Unix socket paths.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unix_sockets: Vec<String>,
    /// Names of sockets that may be bound by the host at launch.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub named_sockets: Vec<String>,
    /// Exact command names the session may invoke.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<String>,
    /// Explicit recipients for descriptor handoff, also authorized as endpoints or commands.
    #[serde(skip_serializing_if = "DescriptorHandoffCapabilities::is_empty")]
    pub descriptor_handoff: DescriptorHandoffCapabilities,
    /// Allows the session to expose a host control channel.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub control_channel: bool,
    /// Coordinates launch invocations with the already-running application.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub single_instance: bool,
    /// Clipboard read authorization outside user gestures.
    #[serde(skip_serializing_if = "ClipboardCapabilities::is_empty")]
    pub clipboard: ClipboardCapabilities,
    /// App-scoped SQLite database declarations.
    #[serde(skip_serializing_if = "SqliteCapabilities::is_empty")]
    pub sqlite: SqliteCapabilities,
    /// Pre-declared local directory allowlist grants.
    #[serde(skip_serializing_if = "FilesCapabilities::is_empty")]
    pub files: FilesCapabilities,
    /// Base-package desktop filesystem authority.
    #[serde(skip_serializing_if = "SystemFilesCapabilities::is_empty")]
    pub system_files: SystemFilesCapabilities,
    /// Origin-allowlisted outbound network declarations.
    #[serde(skip_serializing_if = "NetworkCapabilities::is_empty")]
    pub network: NetworkCapabilities,
}
}

impl Capabilities {
    /// Whether the package requests no host authority.
    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        !self.shell_surfaces
            && !self.session_lock
            && !self.offscreen_capture
            && self.image_prefixes.is_empty()
            && self.named_image_prefixes.is_empty()
            && self.unix_sockets.is_empty()
            && self.named_sockets.is_empty()
            && self.commands.is_empty()
            && self.descriptor_handoff.is_empty()
            && !self.control_channel
            && !self.single_instance
            && self.clipboard.is_empty()
            && self.sqlite.is_empty()
            && self.files.is_empty()
            && self.system_files.is_empty()
            && self.network.is_empty()
    }

    pub(crate) fn validate(&self) -> Result<()> {
        if !self.network.is_empty() {
            self.network
                .to_origin_policy()
                .map_err(Box::<dyn Error>::from)?;
        }
        let mut seen_dbs = std::collections::BTreeSet::new();
        for name in &self.sqlite.databases {
            if !host_services::sqlite::is_valid_database_name(name) || !seen_dbs.insert(name) {
                return Err(format!(
                    "invalid or duplicate capabilities.sqlite.databases entry: {name:?}"
                )
                .into());
            }
        }
        let mut seen_dirs = std::collections::BTreeSet::new();
        for grant in &self.files.directories {
            if !valid_file_directory_path(&grant.path) || !seen_dirs.insert(&grant.path) {
                return Err(format!(
                    "invalid or duplicate capabilities.files.directories entry: {:?}",
                    grant.path
                )
                .into());
            }
        }
        let mut seen_system_dirs = std::collections::BTreeSet::new();
        for grant in &self.system_files.directories {
            if !valid_file_directory_path(&grant.path) || !seen_system_dirs.insert(&grant.path) {
                return Err(format!(
                    "invalid or duplicate capabilities.systemFiles.directories entry: {:?}",
                    grant.path
                )
                .into());
            }
        }
        for (name, entries) in [
            ("imagePrefixes", &self.image_prefixes),
            ("namedImagePrefixes", &self.named_image_prefixes),
            ("unixSockets", &self.unix_sockets),
            ("namedSockets", &self.named_sockets),
            ("commands", &self.commands),
        ] {
            let mut seen = std::collections::BTreeSet::new();
            for entry in entries {
                let valid = match name {
                    "commands" => {
                        !entry.trim_matches(' ').is_empty() && !entry.chars().any(char::is_control)
                    }
                    "namedImagePrefixes" | "namedSockets" => path_name(entry),
                    _ => canonical_absolute(entry) || template(entry).is_some(),
                };
                if !valid || !seen.insert(entry) {
                    return Err(format!(
                        "invalid or duplicate capabilities.{name} entry: {entry:?}"
                    )
                    .into());
                }
            }
        }
        for (field, recipients, allowed) in [
            (
                "unixSockets",
                &self.descriptor_handoff.unix_sockets,
                &self.unix_sockets,
            ),
            (
                "namedSockets",
                &self.descriptor_handoff.named_sockets,
                &self.named_sockets,
            ),
            (
                "commands",
                &self.descriptor_handoff.commands,
                &self.commands,
            ),
        ] {
            let mut seen = std::collections::BTreeSet::new();
            for entry in recipients {
                if !seen.insert(entry)
                    || !allowed.contains(entry)
                    || (field == "commands"
                        && host_services::command::validate_program(entry).is_err())
                {
                    return Err(format!(
                        "invalid, duplicate, or unauthorized capabilities.descriptorHandoff.{field} entry: {entry:?}"
                    ).into());
                }
            }
        }
        Ok(())
    }

    /// Whether `self` grants every authority requested by `other`.
    #[must_use]
    #[allow(dead_code)]
    pub(crate) fn covers(&self, other: &Self) -> bool {
        (!other.shell_surfaces || self.shell_surfaces)
            && (!other.session_lock || self.session_lock)
            && (!other.offscreen_capture || self.offscreen_capture)
            && (!other.control_channel || self.control_channel)
            && (!other.single_instance || self.single_instance)
            && (!other.clipboard.read || self.clipboard.read)
            && other
                .image_prefixes
                .iter()
                .all(|entry| self.image_prefixes.contains(entry))
            && other
                .named_image_prefixes
                .iter()
                .all(|entry| self.named_image_prefixes.contains(entry))
            && other
                .unix_sockets
                .iter()
                .all(|entry| self.unix_sockets.contains(entry))
            && other
                .named_sockets
                .iter()
                .all(|entry| self.named_sockets.contains(entry))
            && other.commands.iter().all(|entry| self.commands.contains(entry))
            && other
                .sqlite
                .databases
                .iter()
                .all(|db| self.sqlite.databases.contains(db))
            && (!other.files.allow_bookmarks || self.files.allow_bookmarks)
            && (other.files.read_only_grants || !self.files.read_only_grants)
            && other.files.directories.iter().all(|wanted| {
                self.files.directories.iter().any(|grant| {
                    grant.path == wanted.path
                        && (grant.mode == wanted.mode
                            || grant.mode == host_services::fs::FileMode::ReadWrite)
                })
            })
            && self.descriptor_handoff.covers(&other.descriptor_handoff)
            && self.system_files.covers(&other.system_files)
    }

    /// Losslessly combines base capabilities with an extension overlay's effective capabilities.
    /// Never escalates `sessionLock`, `shellSurfaces`, `offscreenCapture`, or `singleInstance`, or widens per-origin flags.
    pub(crate) fn merge_overlay(&self, overlay: &Self) -> std::result::Result<Self, String> {
        self.validate().map_err(|e| e.to_string())?;
        overlay.validate().map_err(|e| e.to_string())?;
        if overlay.session_lock && !self.session_lock {
            return Err("overlay cannot grant capabilities.sessionLock".into());
        }
        if overlay.shell_surfaces && !self.shell_surfaces {
            return Err("overlay cannot grant capabilities.shellSurfaces".into());
        }
        if overlay.offscreen_capture && !self.offscreen_capture {
            return Err("overlay cannot grant capabilities.offscreenCapture".into());
        }
        if overlay.single_instance && !self.single_instance {
            return Err("overlay cannot grant capabilities.singleInstance".into());
        }
        if !self.system_files.covers(&overlay.system_files) {
            return Err("overlay cannot grant capabilities.systemFiles".into());
        }
        if !self.descriptor_handoff.covers(&overlay.descriptor_handoff) {
            return Err("overlay cannot grant capabilities.descriptorHandoff".into());
        }
        let merge_vec = |a: &[String], b: &[String]| -> Vec<String> {
            let mut set = std::collections::BTreeSet::new();
            set.extend(a.iter().cloned());
            set.extend(b.iter().cloned());
            set.into_iter().collect()
        };
        let mut file_dirs = BTreeMap::new();
        for grant in self
            .files
            .directories
            .iter()
            .chain(&overlay.files.directories)
        {
            let entry = file_dirs.entry(grant.path.clone()).or_insert(grant.mode);
            if matches!(grant.mode, host_services::fs::FileMode::ReadWrite) {
                *entry = host_services::fs::FileMode::ReadWrite;
            }
        }
        let network = if overlay.network.is_empty() {
            self.network.clone()
        } else if self.network.is_empty()
            && self.network.origin_rules.is_empty()
            && overlay.network.origin_rules.is_empty()
        {
            overlay.network.clone()
        } else {
            let mut by_origin: BTreeMap<String, (bool, bool)> = BTreeMap::new();
            for rule in self
                .network
                .to_origin_rules()?
                .into_iter()
                .chain(overlay.network.to_origin_rules()?)
            {
                let entry = by_origin
                    .entry(rule.origin.canonical())
                    .or_insert((false, false));
                entry.0 |= rule.allow_insecure_http;
                entry.1 |= rule.allow_private_networks;
            }
            NetworkCapabilities {
                origins: Vec::new(),
                origin_rules: by_origin
                    .into_iter()
                    .map(|(origin, (allow_insecure_http, allow_private_networks))| {
                        NetworkOriginRule {
                            origin,
                            allow_insecure_http,
                            allow_private_networks,
                        }
                    })
                    .collect(),
                allow_insecure_http: false,
                allow_private_networks: false,
            }
        };
        let merged = Self {
            shell_surfaces: self.shell_surfaces,
            session_lock: self.session_lock,
            offscreen_capture: self.offscreen_capture,
            image_prefixes: merge_vec(&self.image_prefixes, &overlay.image_prefixes),
            named_image_prefixes: merge_vec(
                &self.named_image_prefixes,
                &overlay.named_image_prefixes,
            ),
            unix_sockets: merge_vec(&self.unix_sockets, &overlay.unix_sockets),
            named_sockets: merge_vec(&self.named_sockets, &overlay.named_sockets),
            commands: merge_vec(&self.commands, &overlay.commands),
            descriptor_handoff: self.descriptor_handoff.clone(),
            control_channel: self.control_channel || overlay.control_channel,
            single_instance: self.single_instance,
            clipboard: ClipboardCapabilities {
                read: self.clipboard.read || overlay.clipboard.read,
            },
            sqlite: SqliteCapabilities {
                databases: merge_vec(&self.sqlite.databases, &overlay.sqlite.databases),
            },
            files: FilesCapabilities {
                directories: file_dirs
                    .into_iter()
                    .map(|(path, mode)| FileDirectoryGrant { path, mode })
                    .collect(),
                allow_bookmarks: self.files.allow_bookmarks && overlay.files.allow_bookmarks,
                read_only_grants: self.files.read_only_grants || overlay.files.read_only_grants,
            },
            system_files: self.system_files.clone(),
            network,
        };
        merged.validate().map_err(|e| e.to_string())?;
        Ok(merged)
    }
}

crate::schema::object_struct! {
/// Optional primary window dimensions and metadata declared in `package.json` (`zgui.window`).
#[derive(Default, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct WindowConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_height: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resizable: Option<bool>,
}
}

impl WindowConfig {
    pub(crate) fn validate(&self) -> Result<()> {
        if let Some(title) = &self.title
            && (title.is_empty()
                || title.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}') != title
                || title.chars().any(char::is_control))
        {
            return Err("manifest window.title must be a non-empty, trimmed string without control characters".into());
        }
        for (name, value) in [
            ("width", self.width),
            ("height", self.height),
            ("minWidth", self.min_width),
            ("minHeight", self.min_height),
        ] {
            if let Some(px) = value
                && !(1..=16384).contains(&px)
            {
                return Err(format!("manifest window.{name} must be between 1 and 16384").into());
            }
        }
        Ok(())
    }
}

crate::schema::object_struct! {
#[derive(PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Font {
    pub family: String,
    pub path: String,
}
}

crate::schema::object_struct! {
#[derive(PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StyleSystem {
    pub name: String,
    pub profile: String,
    pub config_digest: String,
}
}

#[derive(Clone)]
pub struct Stylesheet {
    pub path: Arc<str>,
    pub css: Arc<str>,
}

struct VerifiedChunk {
    relative_path: String,
    canonical_name: String,
    digest: String,
    source_map_path: String,
    source_map_digest: String,
    source_map: OnceCell<Option<sourcemap::DecodedMap>>,
}

/// Verified initial entry module payload (either UTF-8 ESM source or ABI-verified bytecode).
#[derive(Clone, Debug)]
pub(crate) enum EntryPayload {
    Source(Arc<str>),
    Bytecode(Arc<[u8]>),
}

/// Logical `.mjs` origin embedded in a packaged V8 code cache.
pub(crate) fn logical_js_path(rel_path: &str) -> String {
    rel_path
        .strip_suffix(".v8bc")
        .map_or_else(|| rel_path.to_owned(), |stem| format!("{stem}.mjs"))
}

// The runtime validates the cache payload; the package additionally binds its
// ZGV8 origin to the manifest path used to resolve imports.
fn sealed_bytecode_origin(bytes: &[u8]) -> Result<&str, &'static str> {
    const HEADER_BYTES: usize = 28;
    let header = bytes
        .first_chunk::<HEADER_BYTES>()
        .ok_or("invalid ZGV8 header")?;
    let field = |offset| {
        u32::from_le_bytes(
            header[offset..offset + 4]
                .try_into()
                .expect("four-byte ZGV8 field"),
        )
    };
    if &header[..4] != b"ZGV8" || field(4) != 1 || field(12) != 0 {
        return Err("invalid ZGV8 header");
    }
    if field(8) != js_runtime::v8::script_compiler::cached_data_version_tag() {
        return Err("incompatible ZGV8 ABI tag");
    }
    let (name_len, source_len, cache_len) = (field(16), field(20), field(24));
    let name_end = HEADER_BYTES
        .checked_add(name_len as usize)
        .ok_or("invalid ZGV8 origin length")?;
    if name_len == 0
        || cache_len == 0
        || cache_len > i32::MAX as u32
        || name_end
            .checked_add(source_len as usize)
            .and_then(|end| end.checked_add(cache_len as usize))
            != Some(bytes.len())
    {
        return Err("invalid ZGV8 field lengths");
    }
    let name = std::str::from_utf8(&bytes[HEADER_BYTES..name_end])
        .map_err(|_| "invalid ZGV8 origin UTF-8")?;
    if name.contains('\0') {
        return Err("NUL in ZGV8 origin");
    }
    Ok(name)
}

pub struct Package {
    pub directory: PathBuf,
    pub manifest: Manifest,
    pub entry_digest: String,
    entry_payload: RefCell<Option<EntryPayload>>,
    pub styles: Arc<[Stylesheet]>,
    pub source_map_digest: String,
    source_map: OnceCell<Option<sourcemap::DecodedMap>>,
    generated_entry: String,
    chunks: BTreeMap<String, VerifiedChunk>,
    workers: BTreeMap<String, VerifiedChunk>,
    status_path: Option<PathBuf>,
    assets: BTreeMap<String, Arc<[u8]>>,
}

impl Package {
    /// Returns true strictly when `next` preserves identical JS entry, chunks,
    /// workers, assets, fonts, window declaration, resource profile, capabilities,
    /// and style system, differing only in packaged stylesheet assets.
    pub(crate) fn is_css_only_successor(&self, next: &Self) -> bool {
        let a = &self.manifest;
        let b = &next.manifest;
        if a.schema_version != b.schema_version
            || a.host_api_version != b.host_api_version
            || a.id != b.id
            || a.entry != b.entry
            || a.source_map != b.source_map
            || a.bytecode_format != b.bytecode_format
            || a.engine_abi != b.engine_abi
            || a.chunks != b.chunks
            || a.workers != b.workers
            || a.assets != b.assets
            || a.fonts != b.fonts
            || a.window != b.window
            || a.resource_profile != b.resource_profile
            || a.capabilities != b.capabilities
            || a.style_system != b.style_system
        {
            return false;
        }
        let same_digest = |key: &str| a.artifact_digests.get(key) == b.artifact_digests.get(key);
        if !same_digest(&a.entry) {
            return false;
        }
        for chunk in &a.chunks {
            if !same_digest(&chunk.path) {
                return false;
            }
        }
        for worker in &a.workers {
            if !same_digest(&worker.path) {
                return false;
            }
        }
        for asset in &a.assets {
            if !same_digest(asset) {
                return false;
            }
        }
        if a.styles != b.styles {
            return true;
        }
        a.styles.iter().any(|style| !same_digest(style))
    }

    /// Resolve the publication symlink once. Every read then belongs to that
    /// immutable generation, even if the builder replaces dist concurrently.
    pub fn load(path: &Path) -> Result<Self> {
        let directory = path.canonicalize()?;
        let status_path = if fs::symlink_metadata(path)?.file_type().is_symlink() {
            Some(
                path.parent()
                    .unwrap_or(Path::new("."))
                    .canonicalize()?
                    .join(".zgui-native-status.json"),
            )
        } else if directory
            .parent()
            .and_then(|parent| parent.file_name())
            .is_some_and(|name| name == ".zgui-generations")
        {
            directory
                .parent()
                .and_then(|parent| parent.parent())
                .map(|root| root.join(".zgui-native-status.json"))
        } else {
            None
        };
        if !directory.is_dir() {
            return Err("bundle root is not a directory".into());
        }
        let manifest: Manifest = serde_json::from_slice(&resource(&directory, "manifest.json")?)?;
        if manifest.schema_version != SCHEMA_VERSION
            || manifest.host_api_version != HOST_API_VERSION
        {
            return Err("unsupported package schema or host API version".into());
        }
        if manifest.id.is_empty()
            || manifest
                .id
                .trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
                != manifest.id
            || manifest.id.chars().any(char::is_control)
        {
            return Err(
                "package ID must be a non-empty, trimmed string without control characters".into(),
            );
        }
        if let Some(window) = &manifest.window {
            window.validate()?;
        }
        manifest.capabilities.validate()?;
        if manifest.style_system.name != "lightningcss"
            || manifest.style_system.profile != "lightningcss-v1"
            || !valid_digest(&manifest.style_system.config_digest)
        {
            return Err("unsupported style system/profile or invalid config digest".into());
        }
        let is_bytecode = match (manifest.bytecode_format.as_deref(), manifest.engine_abi.as_deref()) {
            (None, None) => false,
            (Some(fmt), Some(abi)) => {
                if cfg!(feature = "ibex") {
                    return Err("Ibex requires source packages, not V8 bytecode".into());
                }
                if fmt != js_runtime::BYTECODE_FORMAT {
                    return Err(format!(
                        "unsupported bytecodeFormat {fmt:?}; expected {:?}",
                        js_runtime::BYTECODE_FORMAT
                    )
                    .into());
                }
                let expected_abi = js_runtime::engine_abi_tag();
                if abi != expected_abi {
                    return Err(format!(
                        "incompatible engineAbi {abi:?}; host expects {expected_abi:?}"
                    )
                    .into());
                }
                true
            }
            _ => {
                return Err(
                    "manifest must specify both bytecodeFormat and engineAbi together".into(),
                );
            }
        };
        let module_ext = if is_bytecode { ".v8bc" } else { ".mjs" };
        if !valid_digest(&manifest.build_id) {
            return Err("invalid package buildId".into());
        }
        if manifest.chunks.len() > MAX_CHUNKS {
            return Err(format!("package exceeds maximum chunk count ({MAX_CHUNKS})").into());
        }
        if manifest.workers.len() > MAX_WORKERS {
            return Err(format!("package exceeds maximum worker count ({MAX_WORKERS})").into());
        }
        let mut files = BTreeMap::new();
        let modules = std::iter::once(manifest.entry.as_str())
            .chain(manifest.chunks.iter().map(|chunk| chunk.path.as_str()))
            .chain(manifest.workers.iter().map(|worker| worker.path.as_str()));
        let resources = std::iter::once(manifest.source_map.as_str())
            .chain(manifest.chunks.iter().map(|chunk| chunk.source_map.as_str()))
            .chain(manifest.workers.iter().map(|worker| worker.source_map.as_str()))
            .chain(manifest.styles.iter().map(String::as_str))
            .chain(manifest.assets.iter().map(String::as_str))
            .chain(std::iter::once("build-info.json"));
        for (name, limit) in modules
            .map(|name| (name, module_resource_limit(name, is_bytecode)))
            .chain(resources.map(|name| (name, MAX_RESOURCE_BYTES)))
        {
            if name == "manifest.json" || files.contains_key(name) {
                return Err(format!("duplicate or reserved resource: {name}").into());
            }
            let expected = manifest
                .artifact_digests
                .get(name)
                .ok_or_else(|| format!("missing artifact digest: {name}"))?;
            if !valid_digest(expected) {
                return Err(format!("invalid artifact digest: {name}").into());
            }
            let bytes = read_resource(&directory, name, limit)?;
            let actual = digest(&bytes);
            if &actual != expected {
                return Err(format!(
                    "artifact integrity mismatch for {name}: expected {expected}, got {actual}"
                )
                .into());
            }
            files.insert(name.to_owned(), bytes);
        }
        if files.len() != manifest.artifact_digests.len() {
            return Err("artifact digests contain undeclared resources".into());
        }
        verify_inventory(&directory, &directory, &files)?;
        let mut identity = serde_json::to_value(&manifest)?;
        identity
            .as_object_mut()
            .ok_or("manifest must be an object")?
            .remove("buildId");
        let actual = digest(&canonical_bytes(&identity)?);
        if actual != manifest.build_id {
            return Err(format!(
                "package integrity mismatch: expected {}, got {actual}",
                manifest.build_id
            )
            .into());
        }
        let mut families = std::collections::BTreeSet::new();
        let mut font_bytes = 0;
        if manifest.fonts.len() > 16 {
            return Err("package exceeds 16 font mappings".into());
        }
        for font in &manifest.fonts {
            if font.family.trim().is_empty()
                || font.family.len() > 128
                || font.family.chars().any(char::is_control)
                || !families.insert(font.family.to_lowercase())
                || !manifest.assets.contains(&font.path)
            {
                return Err(format!(
                    "invalid, duplicate or undeclared font mapping: {}",
                    font.family
                )
                .into());
            }
            let bytes = &files[&font.path];
            font_bytes += bytes.len();
            if bytes.len() > 32 * 1024 * 1024 || font_bytes > 64 * 1024 * 1024 {
                return Err("package font byte budget exceeded".into());
            }
        }
        let style_identity = serde_json::to_value(&manifest.style_system)?;
        {
            let name = "build-info.json";
            let bytes = files
                .remove(name)
                .ok_or_else(|| format!("missing metadata: {name}"))?;
            let value: serde_json::Value = serde_json::from_slice(&bytes)?;
            drop(bytes);
            if !value.is_object() {
                return Err(format!("{name} must be a JSON object").into());
            }
            if value.get("styleSystem") != Some(&style_identity) {
                return Err(format!(
                    "{name} styleSystem identity is missing or differs from manifest"
                )
                .into());
            }
        }
        if !manifest.entry.ends_with(module_ext) {
            return Err(format!(
                "manifest entry {} must end with {module_ext}",
                manifest.entry
            )
            .into());
        }
        let entry_bytes = files.remove(&manifest.entry).ok_or("missing entry")?;
        let entry_digest = digest(&entry_bytes);
        let entry_payload = if is_bytecode {
            if entry_bytes.is_empty() {
                return Err("bytecode entry payload must be non-empty".into());
            }
            EntryPayload::Bytecode(Arc::from(entry_bytes))
        } else {
            EntryPayload::Source(Arc::from(String::from_utf8(entry_bytes)?))
        };
        let map_bytes = files
            .remove(&manifest.source_map)
            .ok_or("missing source map")?;
        let source_map_digest = digest(&map_bytes);
        // The decoder defaults missing fields, accepting even `{}`; require a
        // recognized map document and validate its mappings eagerly, then drop
        // the decoded table until a diagnostic stack trace actually needs it.
        if !sourcemap::is_sourcemap_slice(&map_bytes) {
            return Err(format!(
                "invalid source map {}: unrecognized source map document",
                manifest.source_map
            )
            .into());
        }
        let validated_map = sourcemap::DecodedMap::from_reader(map_bytes.as_slice())
            .map_err(|error| format!("invalid source map {}: {error}", manifest.source_map))?;
        drop(validated_map);
        drop(map_bytes);
        let mut chunks = BTreeMap::new();
        for chunk in &manifest.chunks {
            if !chunk.path.ends_with(module_ext) || !chunk.source_map.ends_with(".map") {
                return Err(format!(
                    "invalid chunk declaration: {} / {}",
                    chunk.path, chunk.source_map
                )
                .into());
            }
            let chunk_bytes = files
                .remove(&chunk.path)
                .ok_or_else(|| format!("missing chunk: {}", chunk.path))?;
            let chunk_digest = digest(&chunk_bytes);
            if is_bytecode {
                if chunk_bytes.is_empty() {
                    return Err(format!("bytecode chunk {} must be non-empty", chunk.path).into());
                }
            } else {
                // Validate UTF-8 eagerly, then release bytes until V8 lazily loads this chunk.
                let _ = std::str::from_utf8(&chunk_bytes)?;
            }
            drop(chunk_bytes);
            let chunk_map_bytes = files
                .remove(&chunk.source_map)
                .ok_or_else(|| format!("missing chunk source map: {}", chunk.source_map))?;
            let chunk_map_digest = digest(&chunk_map_bytes);
            if !sourcemap::is_sourcemap_slice(&chunk_map_bytes) {
                return Err(format!(
                    "invalid source map {}: unrecognized source map document",
                    chunk.source_map
                )
                .into());
            }
            let validated = sourcemap::DecodedMap::from_reader(chunk_map_bytes.as_slice())
                .map_err(|error| format!("invalid source map {}: {error}", chunk.source_map))?;
            drop(validated);
            drop(chunk_map_bytes);
            let canonical_name = directory.join(&chunk.path).to_string_lossy().into_owned();
            chunks.insert(
                chunk.path.clone(),
                VerifiedChunk {
                    relative_path: chunk.path.clone(),
                    canonical_name,
                    digest: chunk_digest,
                    source_map_path: chunk.source_map.clone(),
                    source_map_digest: chunk_map_digest,
                    source_map: OnceCell::new(),
                },
            );
        }
        let mut workers = BTreeMap::new();
        for worker in &manifest.workers {
            if !valid_worker_name(&worker.name)
                || !worker.path.ends_with(module_ext)
                || !worker.source_map.ends_with(".map")
            {
                return Err(format!(
                    "invalid worker declaration: {} ({})",
                    worker.name, worker.path
                )
                .into());
            }
            if workers.contains_key(&worker.name) {
                return Err(format!("duplicate worker declaration: {}", worker.name).into());
            }
            let worker_bytes = files
                .remove(&worker.path)
                .ok_or_else(|| format!("missing worker: {}", worker.path))?;
            let worker_digest = digest(&worker_bytes);
            if is_bytecode {
                if worker_bytes.is_empty() {
                    return Err(format!("bytecode worker {} must be non-empty", worker.path).into());
                }
            } else {
                let _ = std::str::from_utf8(&worker_bytes)?;
            }
            drop(worker_bytes);
            let worker_map_bytes = files
                .remove(&worker.source_map)
                .ok_or_else(|| format!("missing worker source map: {}", worker.source_map))?;
            let worker_map_digest = digest(&worker_map_bytes);
            if !sourcemap::is_sourcemap_slice(&worker_map_bytes) {
                return Err(format!(
                    "invalid source map {}: unrecognized source map document",
                    worker.source_map
                )
                .into());
            }
            let validated = sourcemap::DecodedMap::from_reader(worker_map_bytes.as_slice())
                .map_err(|error| format!("invalid source map {}: {error}", worker.source_map))?;
            drop(validated);
            drop(worker_map_bytes);
            let canonical_name = directory.join(&worker.path).to_string_lossy().into_owned();
            workers.insert(
                worker.name.clone(),
                VerifiedChunk {
                    relative_path: worker.path.clone(),
                    canonical_name,
                    digest: worker_digest,
                    source_map_path: worker.source_map.clone(),
                    source_map_digest: worker_map_digest,
                    source_map: OnceCell::new(),
                },
            );
        }
        let styles: Arc<[Stylesheet]> = manifest
            .styles
            .iter()
            .map(|name| {
                Ok(Stylesheet {
                    path: Arc::from(name.as_str()),
                    css: Arc::from(String::from_utf8(
                        files.remove(name).ok_or("missing stylesheet")?,
                    )?),
                })
            })
            .collect::<Result<Vec<_>>>()?
            .into();
        let generated_entry = directory
            .join(&manifest.entry)
            .to_string_lossy()
            .into_owned();
        let assets = manifest
            .assets
            .iter()
            .map(|name| {
                (
                    name.clone(),
                    Arc::from(files.remove(name).expect("verified declared asset")),
                )
            })
            .collect();
        Ok(Self {
            directory,
            manifest,
            entry_digest,
            entry_payload: RefCell::new(Some(entry_payload)),
            styles,
            source_map_digest,
            source_map: OnceCell::new(),
            generated_entry,
            chunks,
            workers,
            status_path,
            assets,
        })
    }

    /// Canonical identifier used by the verified module provider for the package entry.
    #[must_use]
    pub fn generated_entry(&self) -> &str {
        &self.generated_entry
    }

    /// Returns whether this package ships `.v8bc` payloads for the host's engine ABI.
    #[must_use]
    pub fn is_bytecode(&self) -> bool {
        self.manifest.bytecode_format.is_some()
    }

    /// Consume the initial entry payload buffer so steady-state sessions do not retain
    /// full JS/bytecode buffers in Rust heap after V8 evaluation; retries reload from the
    /// verified immutable package directory on demand.
    pub(crate) fn take_or_load_entry(&self) -> Result<EntryPayload> {
        if let Some(cached) = self.entry_payload.borrow_mut().take() {
            return Ok(cached);
        }
        self.read_verified_entry()
    }

    fn read_verified_entry(&self) -> Result<EntryPayload> {
        let bytes = self.read_module_resource(&self.manifest.entry)?;
        let actual = digest(&bytes);
        if actual != self.entry_digest {
            return Err(format!(
                "artifact integrity mismatch for {}: expected {}, got {actual}",
                self.manifest.entry, self.entry_digest
            )
            .into());
        }
        if self.is_bytecode() {
            Ok(EntryPayload::Bytecode(Arc::from(bytes)))
        } else {
            Ok(EntryPayload::Source(Arc::from(String::from_utf8(bytes)?)))
        }
    }

    fn read_module_resource(&self, name: &str) -> Result<Vec<u8>> {
        read_resource(&self.directory, name, module_resource_limit(name, self.is_bytecode()))
    }

    /// Read and digest-verify a declared JSON metadata artifact (e.g., `build-info.json`)
    /// on demand so live desktop sessions never retain parsed trees.
    pub fn read_verified_json(&self, name: &str) -> Result<serde_json::Value> {
        let expected = self
            .manifest
            .artifact_digests
            .get(name)
            .ok_or_else(|| format!("undeclared package metadata resource: {name}"))?;
        let bytes = resource(&self.directory, name)?;
        let actual = digest(&bytes);
        if &actual != expected {
            return Err(format!(
                "artifact integrity mismatch for {name}: expected {expected}, got {actual}"
            )
            .into());
        }
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;
        if !value.is_object() {
            return Err(format!("{name} must be a JSON object").into());
        }
        Ok(value)
    }

    fn decoded_source_map(&self) -> Option<&sourcemap::DecodedMap> {
        self.source_map
            .get_or_init(|| {
                let bytes = resource(&self.directory, &self.manifest.source_map).ok()?;
                if digest(&bytes) != self.source_map_digest
                    || !sourcemap::is_sourcemap_slice(&bytes)
                {
                    return None;
                }
                sourcemap::DecodedMap::from_reader(bytes.as_slice()).ok()
            })
            .as_ref()
    }

    fn decoded_chunk_source_map<'a>(
        &'a self,
        chunk: &'a VerifiedChunk,
    ) -> Option<&'a sourcemap::DecodedMap> {
        chunk
            .source_map
            .get_or_init(|| {
                let bytes = resource(&self.directory, &chunk.source_map_path).ok()?;
                if digest(&bytes) != chunk.source_map_digest
                    || !sourcemap::is_sourcemap_slice(&bytes)
                {
                    return None;
                }
                sourcemap::DecodedMap::from_reader(bytes.as_slice()).ok()
            })
            .as_ref()
    }

    /// Build a closed-graph V8 module provider backed strictly by verified
    /// package chunk digests (never reading mutable dist, cwd, or network).
    pub(crate) fn module_provider(self: &Rc<Self>) -> Rc<dyn js_runtime::VerifiedModuleProvider> {
        Rc::new(PackageModuleProvider {
            package: Rc::clone(self),
        })
    }

    /// Declaring these static imports resolves every chunk in the current
    /// context, reusing modules already loaded by entry evaluation.
    pub(crate) fn chunk_preflight_source(&self) -> String {
        use std::fmt::Write as _;

        let mut source = String::new();
        for chunk in &self.manifest.chunks {
            let specifier = serde_json::Value::String(format!("./{}", chunk.path));
            writeln!(source, "import {specifier};").expect("write to String");
        }
        source
    }

    fn relative_module_path<'a>(&'a self, referrer: &'a str) -> Option<&'a str> {
        if referrer == self.generated_entry
            || referrer == self.manifest.entry
            || (self.is_bytecode() && referrer == logical_js_path(&self.manifest.entry))
        {
            return Some(self.manifest.entry.as_str());
        }
        if let Some(chunk) = self.chunks.values().find(|c| {
            c.canonical_name == referrer
                || c.relative_path == referrer
                || (self.is_bytecode() && logical_js_path(&c.relative_path) == referrer)
        }) {
            return Some(chunk.relative_path.as_str());
        }
        None
    }

    fn resolve_sealed_import(
        &self,
        referrer: &str,
        specifier: &str,
    ) -> std::result::Result<String, String> {
        if !specifier.starts_with("./") && !specifier.starts_with("../") {
            return Err(format!(
                "non-relative module specifier is forbidden: {specifier:?}"
            ));
        }
        let base_dir = if referrer == PREFLIGHT_CHUNK_MODULE {
            ""
        } else {
            let base_rel = self
                .relative_module_path(referrer)
                .ok_or_else(|| format!("unknown module referrer: {referrer:?}"))?;
            base_rel.rsplit_once('/').map_or("", |(dir, _)| dir)
        };
        let normalized = normalize_posix_relative(base_dir, specifier).ok_or_else(|| {
            format!("module specifier escapes sealed package root: {specifier:?}")
        })?;
        let bytecode_path;
        let artifact = if self.is_bytecode()
            && let Some(stem) = normalized.strip_suffix(".mjs")
        {
            bytecode_path = format!("{stem}.v8bc");
            &bytecode_path
        } else {
            &normalized
        };
        if artifact == &self.manifest.entry {
            return Ok(self.generated_entry.clone());
        }
        if let Some(chunk) = self.chunks.get(artifact) {
            return Ok(chunk.canonical_name.clone());
        }
        Err(format!(
            "module specifier is not in the sealed chunk graph: {specifier:?} -> {normalized:?}"
        ))
    }

    fn load_sealed_module(
        &self,
        canonical_name: &str,
    ) -> std::result::Result<js_runtime::VerifiedModulePayload, String> {
        if canonical_name == self.generated_entry {
            return match self.read_verified_entry().map_err(|err| err.to_string())? {
                EntryPayload::Source(src) => {
                    Ok(js_runtime::VerifiedModulePayload::Source(src.to_string()))
                }
                EntryPayload::Bytecode(bytes) => {
                    Ok(js_runtime::VerifiedModulePayload::Bytecode(bytes.to_vec()))
                }
            };
        }
        let chunk = self
            .chunks
            .values()
            .find(|c| c.canonical_name == canonical_name)
            .ok_or_else(|| format!("undeclared sealed chunk: {canonical_name:?}"))?;
        let bytes = self.read_module_resource(&chunk.relative_path).map_err(|err| err.to_string())?;
        let actual = digest(&bytes);
        if actual != chunk.digest {
            return Err(format!(
                "artifact integrity mismatch for {}: expected {}, got {actual}",
                chunk.relative_path, chunk.digest
            ));
        }
        if self.is_bytecode() {
            let origin = sealed_bytecode_origin(&bytes)
                .map_err(|error| format!("{}: {error}", chunk.relative_path))?;
            let expected = logical_js_path(&chunk.relative_path);
            if origin != expected {
                return Err(format!(
                    "{}: bytecode origin mismatch: expected {expected:?}, got {origin:?}",
                    chunk.relative_path
                ));
            }
            Ok(js_runtime::VerifiedModulePayload::Bytecode(bytes))
        } else {
            String::from_utf8(bytes)
                .map(js_runtime::VerifiedModulePayload::Source)
                .map_err(|err| err.to_string())
        }
    }

    /// Reads and SHA-256-verifies a declared compute worker module (source or bytecode)
    /// from the immutable package generation on demand.
    pub(crate) fn load_worker_payload(
        &self,
        name: &str,
    ) -> std::result::Result<(String, js_runtime::VerifiedModulePayload), String> {
        let worker = self
            .workers
            .get(name)
            .ok_or_else(|| format!("undeclared compute worker: {name:?}"))?;
        let bytes = self.read_module_resource(&worker.relative_path).map_err(|err| err.to_string())?;
        let actual = digest(&bytes);
        if actual != worker.digest {
            return Err(format!(
                "artifact integrity mismatch for {}: expected {}, got {actual}",
                worker.relative_path, worker.digest
            ));
        }
        if self.is_bytecode() {
            Ok((
                logical_js_path(&worker.relative_path),
                js_runtime::VerifiedModulePayload::Bytecode(bytes),
            ))
        } else {
            let source = String::from_utf8(bytes).map_err(|err| err.to_string())?;
            Ok((
                worker.canonical_name.clone(),
                js_runtime::VerifiedModulePayload::Source(source),
            ))
        }
    }

    #[cfg(test)]
    pub(crate) fn load_worker_source(
        &self,
        name: &str,
    ) -> std::result::Result<(String, String), String> {
        let (module_id, payload) = self.load_worker_payload(name)?;
        match payload {
            js_runtime::VerifiedModulePayload::Source(source) => Ok((module_id, source)),
            js_runtime::VerifiedModulePayload::Bytecode(_) => Err(format!(
                "worker {name:?} is compiled bytecode, not UTF-8 source"
            )),
            js_runtime::VerifiedModulePayload::CachedSource { .. } => {
                Err(format!("sealed worker {name:?} cannot use a runtime code cache"))
            }
        }
    }

    /// Immutable manifest-declared bytes from the integrity-verified package generation.
    pub fn asset_bytes(&self, name: &str) -> Option<&[u8]> {
        self.assets.get(name).map(AsRef::as_ref)
    }

    pub(crate) fn asset_data(&self, name: &str) -> Option<Arc<[u8]>> {
        self.assets.get(name).map(Arc::clone)
    }

    pub(crate) fn record_acceptance(&self, record: &serde_json::Value) -> Result<()> {
        let Some(path) = &self.status_path else {
            return Ok(());
        };
        let temporary = path.with_file_name(format!(
            ".zgui-native-status.json.{}.tmp",
            std::process::id()
        ));
        fs::write(&temporary, serde_json::to_vec(record)?)?;
        if let Err(error) = fs::rename(&temporary, path) {
            let _ = fs::remove_file(temporary);
            return Err(error.into());
        }
        Ok(())
    }

    pub(crate) fn image_assets(&self) -> impl Iterator<Item = (String, Arc<[u8]>)> + '_ {
        self.assets
            .iter()
            .map(|(name, bytes)| (name.clone(), Arc::clone(bytes)))
    }

    /// Remap this package's generated entry frames to one-based original locations.
    /// Messages, frame names, and frames without a matching source token are retained.
    pub fn remap_diagnostic(
        &self,
        mut diagnostic: js_runtime::Diagnostic,
    ) -> js_runtime::Diagnostic {
        let Some(stack) = &diagnostic.stack else {
            return diagnostic;
        };
        let mut remapped = None::<String>;
        let mut offset = 0;
        for frame in stack.split_inclusive('\n') {
            // V8 uses bare and parenthesized locations (including async frames).
            // Parse coordinates from the right: the location can contain colons.
            let location = (|| {
                let body = frame.strip_suffix('\n').unwrap_or(frame).strip_prefix("    at ")?;
                let named = body.ends_with(')');
                let body = body.strip_suffix(')').unwrap_or(body);
                let (file_line, column) = body.rsplit_once(':')?;
                let (file, line) = file_line.rsplit_once(':')?;
                let line = line.parse::<u32>().ok()?.checked_sub(1)?;
                let column = column.parse::<u32>().ok()?.checked_sub(1)?;
                let match_prefix = |name: &str| {
                    file.strip_suffix(name)
                        .filter(|prefix| {
                            if named {
                                prefix.ends_with(" (")
                            } else {
                                matches!(*prefix, "" | "async ")
                            }
                        })
                        .map(str::len)
                };
                let entry_logical = self.is_bytecode().then(|| logical_js_path(&self.manifest.entry));
                let (prefix_len, decoded_map) = if let Some(prefix) = [
                    self.generated_entry.as_str(),
                    self.manifest.entry.as_str(),
                    entry_logical.as_deref().unwrap_or(&self.manifest.entry),
                ]
                .into_iter()
                .find_map(match_prefix) {
                    (prefix, self.decoded_source_map()?)
                } else {
                    let (chunk, prefix) = self.chunks.values().chain(self.workers.values()).find_map(|chunk| {
                        match_prefix(&chunk.canonical_name)
                            .or_else(|| match_prefix(&chunk.relative_path))
                            .or_else(|| self.is_bytecode().then(|| logical_js_path(&chunk.relative_path))
                                .and_then(|logical| match_prefix(&logical)))
                            .map(|prefix| (chunk, prefix))
                    })?;
                    (prefix, self.decoded_chunk_source_map(chunk)?)
                };
                let start = "    at ".len() + prefix_len;
                let length = body.len() - prefix_len;
                let token = decoded_map.lookup_token(line, column)?;
                if token.get_dst_line() != line {
                    return None;
                }
                let source = token.get_source()?;
                let original_line = token.get_src_line().checked_add(1)?;
                let original_column = token.get_src_col().checked_add(1)?;
                Some((start, length, source, original_line, original_column))
            })();
            if let Some((start, length, source, line, column)) = location {
                let output = remapped.get_or_insert_with(|| {
                    let mut output = String::with_capacity(stack.len());
                    output.push_str(&stack[..offset]);
                    output
                });
                output.push_str(&frame[..start]);
                write!(output, "{source}:{line}:{column}")
                    .expect("writing to a String cannot fail");
                output.push_str(&frame[start + length..]);
            } else if let Some(output) = &mut remapped {
                output.push_str(frame);
            }
            offset += frame.len();
        }
        if let Some(stack) = remapped {
            if diagnostic.generated_stack.is_none() {
                diagnostic.generated_stack = diagnostic.stack.take();
            }
            diagnostic.stack = Some(stack);
        }
        diagnostic
    }
}

struct PackageModuleProvider {
    package: Rc<Package>,
}

impl js_runtime::VerifiedModuleProvider for PackageModuleProvider {
    fn resolve(&self, referrer: &str, specifier: &str) -> std::result::Result<String, String> {
        self.package.resolve_sealed_import(referrer, specifier)
    }

    fn load(
        &self,
        canonical_name: &str,
    ) -> std::result::Result<js_runtime::VerifiedModulePayload, String> {
        self.package.load_sealed_module(canonical_name)
    }
}

fn normalize_posix_relative(base_dir: &str, specifier: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in base_dir.split('/').chain(specifier.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            segment => {
                if segment.contains('\\') || segment.contains('\0') {
                    return None;
                }
                parts.push(segment);
            }
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

fn valid_worker_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_alphabetic()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
}

fn valid_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    })
}

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn canonical_bytes(value: &serde_json::Value) -> Result<Vec<u8>> {
    fn append(value: &serde_json::Value, bytes: &mut Vec<u8>) -> Result<()> {
        match value {
            serde_json::Value::Object(object) => {
                let mut entries: Vec<_> = object.iter().collect();
                entries.sort_unstable_by(|(left, _), (right, _)| {
                    left.encode_utf16().cmp(right.encode_utf16())
                });
                bytes.push(b'{');
                for (index, (key, value)) in entries.into_iter().enumerate() {
                    if index != 0 {
                        bytes.push(b',');
                    }
                    serde_json::to_writer(&mut *bytes, key)?;
                    bytes.push(b':');
                    append(value, bytes)?;
                }
                bytes.push(b'}');
            }
            serde_json::Value::Array(array) => {
                bytes.push(b'[');
                for (index, value) in array.iter().enumerate() {
                    if index != 0 {
                        bytes.push(b',');
                    }
                    append(value, bytes)?;
                }
                bytes.push(b']');
            }
            other => serde_json::to_writer(bytes, other)?,
        }
        Ok(())
    }
    let mut bytes = Vec::new();
    append(value, &mut bytes)?;
    Ok(bytes)
}

fn verify_inventory(
    root: &Path,
    directory: &Path,
    files: &BTreeMap<String, Vec<u8>>,
) -> Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            verify_inventory(root, &path, files)?;
        } else {
            let relative = path
                .strip_prefix(root)?
                .to_str()
                .ok_or("package resource path is not UTF-8")?
                .to_owned();
            if !kind.is_file() || (relative != "manifest.json" && !files.contains_key(&relative)) {
                return Err(
                    format!("undeclared or non-regular package resource: {relative}").into(),
                );
            }
        }
    }
    Ok(())
}

fn unique_digests<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, String>, D::Error> {
    struct Digests;
    impl<'de> serde::de::Visitor<'de> for Digests {
        type Value = BTreeMap<String, String>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("unique artifact digest entries")
        }
        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> std::result::Result<Self::Value, M::Error> {
            let mut digests = BTreeMap::new();
            while let Some((name, digest)) = map.next_entry::<String, String>()? {
                if digests.insert(name, digest).is_some() {
                    return Err(serde::de::Error::custom("duplicate artifact digest"));
                }
            }
            Ok(digests)
        }
    }
    deserializer.deserialize_map(Digests)
}

fn resource(root: &Path, name: &str) -> Result<Vec<u8>> {
    read_resource(root, name, MAX_RESOURCE_BYTES)
}

fn module_resource_limit(name: &str, is_bytecode: bool) -> u64 {
    if is_bytecode && name.ends_with(".v8bc") {
        js_runtime::MAX_CODE_CACHE_CONTAINER_BYTES as u64
    } else {
        MAX_RESOURCE_BYTES
    }
}

fn read_resource(root: &Path, name: &str, limit: u64) -> Result<Vec<u8>> {
    bounded_fs::read_contained(root, name, limit).map_err(|error| match error {
        BoundedReadError::InvalidPath => {
            format!("resource must be a canonical package-relative path: {name}").into()
        }
        BoundedReadError::Symlink => format!("symlink resource rejected: {name}").into(),
        BoundedReadError::NotRegularFile | BoundedReadError::TooLarge { .. } => {
            format!("invalid or oversized resource: {name}").into()
        }
        BoundedReadError::Io(io) => io.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    const EMPTY_MAP: &[u8] = br#"{"version":3,"sources":[],"names":[],"mappings":""}"#;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("zgui-package-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            fs::create_dir(&dir).unwrap();
            Self(dir)
        }
        fn publish(&self, source: &[u8], map: &[u8]) {
            fs::write(self.0.join("app.mjs"), source).unwrap();
            fs::write(self.0.join("app.mjs.map"), map).unwrap();
            let style_system = serde_json::json!({"name":"lightningcss","profile":"lightningcss-v1","configDigest":digest(b"test")});
            fs::write(self.0.join("build-info.json"), serde_json::to_vec(&serde_json::json!({"styleSystem":style_system})).unwrap()).unwrap();
            self.save(serde_json::json!({"schemaVersion":2,"id":"test","hostApiVersion":1,"entry":"app.mjs","sourceMap":"app.mjs.map","styles":[],"assets":[],"fonts":[],"styleSystem":style_system,"artifactDigests":{}}));
        }
        fn publish_empty(&self) { self.publish(b"export {};", EMPTY_MAP); }
        fn manifest(&self) -> serde_json::Value {
            serde_json::from_slice(&fs::read(self.0.join("manifest.json")).unwrap()).unwrap()
        }
        fn write_manifest(&self, value: &serde_json::Value) {
            fs::write(self.0.join("manifest.json"), serde_json::to_vec(value).unwrap()).unwrap();
        }
        fn save(&self, mut manifest: serde_json::Value) {
            let pairs = |key: &str| {
                manifest.get(key).and_then(|v| v.as_array()).into_iter().flatten()
                    .flat_map(|c| [c["path"].as_str().unwrap().to_owned(), c["sourceMap"].as_str().unwrap().to_owned()])
                    .collect::<Vec<_>>()
            };
            let names: Vec<_> = ["entry", "sourceMap"].into_iter().map(|k| manifest[k].as_str().unwrap().to_owned())
                .chain(["styles", "assets"].into_iter().flat_map(|k| manifest[k].as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_owned())))
                .chain(pairs("chunks")).chain(pairs("workers")).chain(std::iter::once("build-info.json".into()))
                .collect();
            manifest["artifactDigests"] = names.into_iter()
                .map(|n| (n.clone(), serde_json::json!(digest(&fs::read(self.0.join(&n)).unwrap()))))
                .collect::<serde_json::Map<_, _>>().into();
            manifest.as_object_mut().unwrap().remove("buildId");
            manifest["buildId"] = serde_json::json!(digest(&canonical_bytes(&manifest).unwrap()));
            self.write_manifest(&manifest);
        }
    }
    impl Drop for Fixture { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

    #[test]
    fn capability_manifest_defaults_closed_and_binds_authority_to_build_id() {
        let fx = Fixture::new();
        fx.publish_empty();
        let old = Package::load(&fx.0).unwrap();
        assert!(old.manifest.capabilities.is_empty());
        assert!(serde_json::to_value(&old.manifest).unwrap().get("capabilities").is_none());

        let mut value = fx.manifest();
        value["capabilities"] = serde_json::json!({
            "imagePrefixes": ["$XDG_RUNTIME_DIR/z-shell/media"],
            "unixSockets": ["$XDG_RUNTIME_DIR/z-shell/host-${WAYLAND_DISPLAY}.sock", "$HOME/$WAYLAND_DISPLAY", "/run/literal-$UNKNOWN"],
            "namedSockets": ["niri"], "sessionLock": true
        });
        fx.save(value.clone());
        let loaded = Package::load(&fx.0).expect("portable manifest loads");
        assert!(loaded.manifest.capabilities.session_lock);
        assert_ne!(old.manifest.build_id, loaded.manifest.build_id);
        assert_eq!(serde_json::to_value(&loaded.manifest.capabilities).unwrap(), value["capabilities"]);

        // Tampering with capabilities without resealing buildId fails integrity check.
        let sealed = fx.manifest();
        for mut tampered in [sealed.clone(), sealed.clone()] {
            tampered["capabilities"]["namedSockets"] = serde_json::json!(["other"]);
            fx.write_manifest(&tampered);
            assert!(Package::load(&fx.0).err().unwrap().to_string().contains("package integrity mismatch"));
        }
        fx.save(sealed);

        for invalid in [
            serde_json::json!({"imagePrefixes":["/var/../media"]}),
            serde_json::json!({"imagePrefixes":["/media","/media"]}),
            serde_json::json!({"unixSockets":["$HOME/../service"]}),
            serde_json::json!({"unixSockets":["$HOME/host-${OTHER}.sock"]}),
            serde_json::json!({"unixSockets":["$HOME/host-$WAYLAND_DISPLAY.sock"]}),
            serde_json::json!({"namedSockets":["niri","niri"]}),
            serde_json::json!({"namedSockets":["2socket"]}),
            serde_json::json!({"sessionLock":"true"}),
            serde_json::json!({"filesystem":true}),
            serde_json::json!([]),
        ] {
            let mut bad = fx.manifest();
            bad["capabilities"] = invalid.clone();
            fx.save(bad);
            assert!(Package::load(&fx.0).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn integrity_digests_metadata_confinement_symlinks_and_source_map_validation() {
        let fx = Fixture::new();
        fx.publish_empty();
        let original = fx.manifest();

        // Missing, wrong, undeclared digests + duplicate digest keys + ambient disk files + metadata tampering.
        for (resource, mutation) in [
            ("app.mjs", serde_json::Value::Null),
            ("app.mjs.map", serde_json::json!(digest(b"wrong"))),
            ("build-info.json", serde_json::json!(digest(b"wrong"))),
            ("undeclared", serde_json::json!(digest(b"extra"))),
        ] {
            let mut v = original.clone();
            if mutation.is_null() { v["artifactDigests"].as_object_mut().unwrap().remove(resource); }
            else { v["artifactDigests"][resource] = mutation; }
            fx.write_manifest(&v);
            assert!(Package::load(&fx.0).is_err(), "accepted altered {resource}");
        }
        let raw = String::from_utf8(serde_json::to_vec(&original).unwrap()).unwrap();
        let dup = raw.replace("\"artifactDigests\":{", &format!("\"artifactDigests\":{{\"build-info.json\":{},", original["artifactDigests"]["build-info.json"]));
        fs::write(fx.0.join("manifest.json"), dup).unwrap();
        assert!(Package::load(&fx.0).err().unwrap().to_string().contains("duplicate artifact digest"));

        let mut meta_tamper = original.clone();
        meta_tamper["id"] = serde_json::json!("changed");
        fx.write_manifest(&meta_tamper);
        assert!(Package::load(&fx.0).err().unwrap().to_string().contains("package integrity mismatch"));

        // Mixed styleSystem identity in build-info.json fails even when resealed.
        let orig_info = fs::read(fx.0.join("build-info.json")).unwrap();
        for info in [serde_json::json!({}), serde_json::json!({"styleSystem":{"name":"lightningcss","profile":"other","configDigest":digest(b"other")}})] {
            fs::write(fx.0.join("build-info.json"), serde_json::to_vec(&info).unwrap()).unwrap();
            fx.save(original.clone());
            assert!(Package::load(&fx.0).err().unwrap().to_string().contains("styleSystem identity"));
        }
        fs::write(fx.0.join("build-info.json"), &orig_info).unwrap();
        fx.save(original.clone());

        // Invalid IDs, traversal/escaped paths, unknown fields, and symlink confinement.
        for id in ["", " test", "test\u{feff}", "test\nname", "test\u{009f}name"] {
            let mut v = original.clone();
            v["id"] = serde_json::json!(id);
            fx.save(v);
            assert!(Package::load(&fx.0).err().unwrap().to_string().contains("package ID"), "{id:?}");
        }
        for path in ["../outside", "/etc/passwd", "a/../app.mjs", "a//b", "a\\\\b"] {
            let mut v = original.clone();
            v["entry"] = serde_json::json!(path);
            v["artifactDigests"][path] = serde_json::json!(digest(b"unused"));
            fx.write_manifest(&v);
            assert!(Package::load(&fx.0).err().unwrap().to_string().contains("package-relative"), "{path}");
        }
        assert!(resource(&fx.0, "../outside").is_err());
        assert!(resource(&fx.0, "/etc/passwd").is_err());
        std::os::unix::fs::symlink("/etc", fx.0.join("outside")).unwrap();
        assert!(resource(&fx.0, "outside/passwd").is_err());
        fs::remove_file(fx.0.join("outside")).unwrap();

        fx.save(original.clone());
        fs::write(fx.0.join("ambient.txt"), b"not declared").unwrap();
        assert!(Package::load(&fx.0).err().unwrap().to_string().contains("undeclared"));
        fs::remove_file(fx.0.join("ambient.txt")).unwrap();

        // Malformed integrity-verified source maps rejected.
        for map in [b"not JSON".as_slice(), b"{}", br#"{"version":3,"sources":["main.tsx"],"names":[],"mappings":"!"}"#] {
            fx.publish(b"export {};", map);
            assert!(Package::load(&fx.0).err().unwrap().to_string().contains("invalid source map app.mjs.map"));
        }
    }

    #[test]
    fn canonical_utf16_identity_sheet_order_assets_and_atomic_acceptance() {
        // Canonical JSON ordering matches JS UTF-16 code-unit order.
        let value = serde_json::json!({"\u{e000}":[{"z":1,"a":2}],"\u{1f600}":"astral"});
        assert_eq!(String::from_utf8(canonical_bytes(&value).unwrap()).unwrap(), "{\"😀\":\"astral\",\"\u{e000}\":[{\"a\":2,\"z\":1}]}");

        // Sheet order, declared fonts, verified entry reload, and isolated asset bytes.
        let fx = Fixture::new();
        let src = b"export const hostApiVersion = 1; export function mount() { return () => {}; }";
        fx.publish(src, EMPTY_MAP);
        fs::write(fx.0.join("base.css"), b".base{color:red}").unwrap();
        fs::write(fx.0.join("app.css"), b".app{color:blue}").unwrap();
        fs::write(fx.0.join("font.ttf"), b"font-bytes").unwrap();
        let mut m = fx.manifest();
        m["styles"] = serde_json::json!(["base.css", "app.css"]);
        m["assets"] = serde_json::json!(["font.ttf"]);
        m["fonts"] = serde_json::json!([{"family":"App Sans","path":"font.ttf"}]);
        fx.save(m.clone());
        let pkg = Package::load(&fx.0).unwrap();
        assert_eq!(pkg.styles.iter().map(|s| &*s.path).collect::<Vec<_>>(), ["base.css", "app.css"]);
        assert_eq!(pkg.asset_bytes("font.ttf"), Some(b"font-bytes".as_slice()));
        for forbidden in ["ambient.bin", "app.mjs", "manifest.json", "../font.ttf"] {
            assert_eq!(pkg.asset_bytes(forbidden), None);
        }
        assert!(matches!(pkg.take_or_load_entry().unwrap(), EntryPayload::Source(s) if s.as_bytes() == src));
        assert!(pkg.entry_payload.borrow().is_none());
        assert!(matches!(pkg.take_or_load_entry().unwrap(), EntryPayload::Source(s) if s.as_bytes() == src));
        fs::write(fx.0.join("app.mjs"), b"tampered").unwrap();
        assert!(pkg.take_or_load_entry().err().unwrap().to_string().contains("integrity mismatch"));
        fs::write(fx.0.join("app.mjs"), src).unwrap();

        m["styles"] = serde_json::json!(["app.css", "base.css"]);
        fx.save(m.clone());
        assert_ne!(pkg.manifest.build_id, Package::load(&fx.0).unwrap().manifest.build_id);
        m["fonts"][0]["path"] = serde_json::json!("app.css");
        fx.save(m);
        assert!(Package::load(&fx.0).err().unwrap().to_string().contains("undeclared font"));

        // Atomic acceptance status shared via symlinked dist and resolved generation path.
        let pub_dir = Fixture::new();
        let gen_dir = pub_dir.0.join(".zgui-generations/cand");
        fs::create_dir_all(&gen_dir).unwrap();
        let gen_fx = Fixture::new();
        gen_fx.publish_empty();
        for name in ["app.mjs", "app.mjs.map", "build-info.json", "manifest.json"] {
            fs::copy(gen_fx.0.join(name), gen_dir.join(name)).unwrap();
        }
        std::os::unix::fs::symlink(&gen_dir, pub_dir.0.join("dist")).unwrap();
        let linked = Package::load(&pub_dir.0.join("dist")).unwrap();
        linked.record_acceptance(&serde_json::json!({"status":"accepted","generation":1})).unwrap();
        let resolved = Package::load(&gen_dir).unwrap();
        resolved.record_acceptance(&serde_json::json!({"status":"accepted","generation":2})).unwrap();
        let status: serde_json::Value = serde_json::from_slice(&fs::read(pub_dir.0.join(".zgui-native-status.json")).unwrap()).unwrap();
        assert_eq!(status["generation"], 2);
        assert!(!fs::read_dir(&pub_dir.0).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().ends_with(".tmp")));
    }

    #[test]
    fn capability_manifest_conformance() {
        use host_services::network::Origin;
        use serde::Deserialize;
        use serde_json::{Value, json};

        #[derive(Deserialize)] struct Case<T> { value: T, valid: bool }
        #[derive(Deserialize)] struct NetworkCase { value: NetworkCapabilities, expected: Option<NetworkCapabilities>, error: Option<String> }
        #[derive(Deserialize)] struct OverlayCase { base: Capabilities, extra: Option<Capabilities>, file: Option<Capabilities>, expected: Option<Capabilities>, error: Option<String> }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Corpus {
            manifest_text: Vec<Case<String>>, worker_names: Vec<Case<String>>, worker_counts: Vec<Case<usize>>,
            host_paths: Vec<Case<String>>, directories: Vec<Case<Value>>,
            network: Vec<NetworkCase>, overlays: Vec<OverlayCase>,
        }

        let cases: Corpus = serde_json::from_str(include_str!("../../../tests/fixtures/capability-conformance.json")).unwrap();
        let fx = Fixture::new();
        fx.publish_empty();
        let base = fx.manifest();
        for Case { value, valid } in cases.manifest_text {
            let mut raw = base.clone();
            raw["id"] = json!(value);
            fx.save(raw);
            assert_eq!(Package::load(&fx.0).is_ok(), valid, "id {value:?}");
            let win: WindowConfig = serde_json::from_value(json!({ "title": value })).unwrap();
            assert_eq!(win.validate().is_ok(), valid, "window {win:?}");
        }
        for Case { value, valid } in cases.worker_names {
            assert_eq!(valid_worker_name(&value), valid, "worker name {value:?}");
        }
        for Case { value, valid } in cases.worker_counts {
            let wfx = Fixture::new();
            wfx.publish_empty();
            let workers: Vec<_> = (0..value).map(|i| {
                let name = format!("Worker{i:02}");
                let path = format!("{name}.mjs");
                let map = format!("{path}.map");
                fs::write(wfx.0.join(&path), "export {};").unwrap();
                fs::write(wfx.0.join(&map), EMPTY_MAP).unwrap();
                json!({ "name": name, "path": path, "sourceMap": map })
            }).collect();
            let mut raw = base.clone();
            raw["workers"] = json!(workers);
            wfx.save(raw);
            assert_eq!(Package::load(&wfx.0).is_ok(), valid, "{value} workers");
        }

        let validate = |raw: Value| -> Result<()> { serde_json::from_value::<Capabilities>(raw)?.validate() };
        for Case { value, valid } in cases.host_paths {
            for field in ["imagePrefixes", "unixSockets"] {
                assert_eq!(validate(json!({ (field): [value] })).is_ok(), valid, "{field} {value:?}");
            }
        }
        for Case { value, valid } in cases.directories {
            assert_eq!(validate(json!({ "files": { "directories": [value] } })).is_ok(), valid, "dir {value}");
        }
        for NetworkCase { mut value, expected, error } in cases.network {
            match (expected, error) {
                (Some(expected), None) => {
                    let raw = value.to_origin_policy();
                    let mut changed = false;
                    for entry in value.origins.iter_mut().chain(value.origin_rules.iter_mut().map(|r| &mut r.origin)) {
                        let canonical = Origin::parse_manifest_entry(entry).unwrap().canonical();
                        changed |= canonical != *entry;
                        *entry = canonical;
                    }
                    let policy = if changed {
                        assert!(raw.expect_err("unsealed spelling rejected").contains("canonical form"));
                        value.to_origin_policy()
                    } else { raw }.unwrap();
                    assert_eq!(policy, expected.to_origin_policy().unwrap());
                }
                (None, Some(error)) => {
                    let needle = match error.as_str() { "invalid origin" => "invalid network origin", "userinfo" => "credentials", other => other };
                    assert!(value.to_origin_policy().unwrap_err().contains(needle), "{value:?}");
                }
                _ => panic!("invalid network case"),
            }
        }
        for case in cases.overlays {
            case.base.validate().unwrap();
            let overlay = case.extra.or(case.file).unwrap();
            overlay.validate().unwrap();
            let runtime = case.base.merge_overlay(&overlay);
            match (case.expected, case.error) {
                (Some(sealed), None) => {
                    sealed.validate().unwrap();
                    if sealed.shell_surfaces && !case.base.shell_surfaces {
                        assert!(runtime.unwrap_err().contains("shellSurfaces"));
                    } else {
                        assert_eq!(runtime.unwrap(), sealed);
                    }
                }
                (None, Some(_)) => assert!(runtime.unwrap_err().contains("sessionLock")),
                _ => panic!("invalid overlay case"),
            }
        }
    }

    #[test]
    fn sealed_chunks_workers_and_lazy_source_map_remapping() {
        let fx = Fixture::new();
        let entry_src = "function fail() {\n  throw new Error('module failure');\n}\nexport function runSmoke() {\n  return fail();\n}\n";
        let mut builder = sourcemap::SourceMapBuilder::new(Some("app.mjs"));
        builder.add(1, 0, 0, 0, None, None, false);
        builder.add(1, 8, 41, 7, Some("src/Counter.tsx"), None, false);
        builder.add(4, 9, 51, 3, Some("src/Counter.tsx"), None, false);
        let mut entry_map = Vec::new();
        builder.into_sourcemap().to_writer(&mut entry_map).unwrap();
        fx.publish(entry_src.as_bytes(), &entry_map);

        fs::create_dir_all(fx.0.join("chunks")).unwrap();
        fs::create_dir_all(fx.0.join("workers")).unwrap();
        let chunk_src = b"export function boom() { throw new Error('lazy boom'); }\n";
        let worker_src = b"export function onMessage(x) { postMessage(x); }\n";
        fs::write(fx.0.join("chunks/lazy:frame.mjs"), chunk_src).unwrap();
        fs::write(fx.0.join("chunks/lazy:frame.mjs.map"), br#"{"version":3,"sources":["src/lazy.tsx"],"names":[],"mappings":"AAAA"}"#).unwrap();
        fs::write(fx.0.join("workers/compute.mjs"), worker_src).unwrap();
        fs::write(fx.0.join("workers/compute.mjs.map"), br#"{"version":3,"sources":["src/compute.ts"],"names":[],"mappings":"AAAA"}"#).unwrap();
        let mut m = fx.manifest();
        m["chunks"] = serde_json::json!([{"path":"chunks/lazy:frame.mjs","sourceMap":"chunks/lazy:frame.mjs.map"}]);
        m["workers"] = serde_json::json!([{"name":"compute","path":"workers/compute.mjs","sourceMap":"workers/compute.mjs.map"}]);
        fx.save(m);

        let pkg = Rc::new(Package::load(&fx.0).unwrap());
        assert!(pkg.source_map.get().is_none(), "source map must load lazily");
        let provider = pkg.module_provider();
        let resolved = provider.resolve(pkg.generated_entry(), "./chunks/lazy:frame.mjs").unwrap();
        assert!(matches!(provider.load(&resolved).unwrap(), js_runtime::VerifiedModulePayload::Source(s) if s.as_bytes() == chunk_src));
        for bad in ["../outside.mjs", "node:fs", "./chunks/other.mjs"] {
            assert!(provider.resolve(pkg.generated_entry(), bad).is_err(), "{bad}");
        }
        let (worker_path, worker_loaded) = pkg.load_worker_source("compute").unwrap();
        assert_eq!(worker_loaded.as_bytes(), worker_src);
        assert!(pkg.load_worker_source("undeclared").unwrap_err().contains("undeclared"));

        // Entry, chunk, and worker stack remapping + tamper rejection.
        let mut engine = js_runtime::JsRuntime::new(Default::default()).unwrap();
        let diag = engine.run_smoke_module("app.mjs", entry_src).unwrap_err();
        let mapped = pkg.remap_diagnostic(diag.clone());
        assert!(pkg.source_map.get().is_some());
        assert!(mapped.stack.as_deref().unwrap().contains("src/Counter.tsx:42:8"));
        assert_eq!(mapped.generated_stack, diag.stack);
        assert_eq!(pkg.remap_diagnostic(mapped.clone()), mapped);
        let generated = format!(
            "Error: boom\n    at fn ({resolved}:1:1)\n    at async fn ({resolved}:1:2)\n    at {worker_path}:1:1\n    at async {worker_path}:1:1\n    at zgui-ext://acme/addon/dist/app.mjs:1:1"
        );
        let remapped = pkg.remap_diagnostic(js_runtime::Diagnostic {
            kind: js_runtime::DiagnosticKind::Exception,
            phase: "test",
            message: "boom".into(),
            stack: Some(generated.clone()),
            generated_stack: None,
        });
        assert_eq!(remapped.generated_stack.as_deref(), Some(generated.as_str()));
        assert_eq!(
            remapped.stack.as_deref(),
            Some("Error: boom\n    at fn (src/lazy.tsx:1:1)\n    at async fn (src/lazy.tsx:1:1)\n    at src/compute.ts:1:1\n    at async src/compute.ts:1:1\n    at zgui-ext://acme/addon/dist/app.mjs:1:1"),
        );

        // Post-load disk tampering fails closed on chunk, worker, and lazy source map.
        let fresh = Package::load(&fx.0).unwrap();
        fs::write(fx.0.join("app.mjs.map"), b"{}").unwrap();
        assert_eq!(fresh.remap_diagnostic(diag.clone()), diag);
        fs::write(fx.0.join("chunks/lazy:frame.mjs"), b"hacked").unwrap();
        assert!(provider.load(&resolved).unwrap_err().contains("integrity mismatch"));
        fs::write(fx.0.join("workers/compute.mjs"), b"hacked").unwrap();
        assert!(pkg.load_worker_source("compute").unwrap_err().contains("integrity mismatch"));
    }

    #[test]
    fn bytecode_package_verifies_abi_digests_chunks_workers_and_remaps_stacks() {
        let fx = Fixture::new();
        let entry_src = "export const hostApiVersion = 1;\nexport function fail() { throw new Error('bc-fail'); }\nexport function mount() { return () => {}; }\n";
        let entry_bc = js_runtime::compile_module_bytecode("app.mjs", entry_src).unwrap();
        let chunk_bc = js_runtime::compile_module_bytecode("chunks/lazy.mjs", "export const v = 1;\n").unwrap();
        let worker_bc = js_runtime::compile_module_bytecode("workers/calc.mjs", "export function onMessage(x) { postMessage(x); }\n").unwrap();

        let mut builder = sourcemap::SourceMapBuilder::new(Some("app.mjs"));
        builder.add(1, 0, 19, 0, Some("src/Main.tsx"), None, false);
        builder.add(1, 25, 19, 10, Some("src/Main.tsx"), None, false);
        let mut entry_map = Vec::new();
        builder.into_sourcemap().to_writer(&mut entry_map).unwrap();

        fx.publish(b"placeholder", &entry_map);
        let _ = fs::remove_file(fx.0.join("app.mjs"));
        fs::write(fx.0.join("app.v8bc"), &entry_bc).unwrap();
        fs::create_dir_all(fx.0.join("chunks")).unwrap();
        fs::write(fx.0.join("chunks/lazy.v8bc"), &chunk_bc).unwrap();
        fs::write(fx.0.join("chunks/lazy.mjs.map"), EMPTY_MAP).unwrap();
        fs::create_dir_all(fx.0.join("workers")).unwrap();
        fs::write(fx.0.join("workers/calc.v8bc"), &worker_bc).unwrap();
        fs::write(fx.0.join("workers/calc.mjs.map"), EMPTY_MAP).unwrap();

        let mut m = fx.manifest();
        m["entry"] = serde_json::json!("app.v8bc");
        m["bytecodeFormat"] = serde_json::json!(js_runtime::BYTECODE_FORMAT);
        m["engineAbi"] = serde_json::json!(js_runtime::engine_abi_tag());
        m["chunks"] = serde_json::json!([{"path":"chunks/lazy.v8bc","sourceMap":"chunks/lazy.mjs.map"}]);
        m["workers"] = serde_json::json!([{"name":"calc","path":"workers/calc.v8bc","sourceMap":"workers/calc.mjs.map"}]);
        fx.save(m.clone());

        let pkg = Rc::new(Package::load(&fx.0).unwrap());
        assert!(pkg.is_bytecode());
        let resolved_chunk = pkg.resolve_sealed_import("app.mjs", "./chunks/lazy.mjs").unwrap();
        assert!(matches!(pkg.load_sealed_module(&resolved_chunk).unwrap(), js_runtime::VerifiedModulePayload::Bytecode(b) if b == chunk_bc));
        let (worker_id, worker_payload) = pkg.load_worker_payload("calc").unwrap();
        assert_eq!(worker_id, "workers/calc.mjs");
        assert!(matches!(worker_payload, js_runtime::VerifiedModulePayload::Bytecode(b) if b == worker_bc));

        let mut engine = js_runtime::JsRuntime::new(Default::default()).unwrap();
        engine.set_module_provider(pkg.module_provider());
        let EntryPayload::Bytecode(loaded_entry) = pkg.take_or_load_entry().unwrap() else { panic!("expected bytecode") };
        engine.load_named_bytecode_module(pkg.generated_entry(), "app.mjs", &loaded_entry).unwrap();
        let err = engine.with_module(|s, namespace| {
            use js_runtime::{PendingException, v8, v8_helpers};
            let fail = v8_helpers::get_prop(s, namespace, "fail")?;
            let fail = v8::Local::<v8::Function>::try_from(fail).expect("fixture exports fail");
            let receiver = v8::undefined(s);
            fail.call(s, receiver.into(), &[]).ok_or(PendingException)?;
            Ok(())
        }).unwrap_err();
        assert!(pkg.remap_diagnostic(err).stack.as_deref().unwrap().contains("src/Main.tsx:20:"));

        for missing in ["engineAbi", "bytecodeFormat"] {
            let mut incomplete = m.clone();
            incomplete.as_object_mut().unwrap().remove(missing);
            fx.save(incomplete);
            let error = Package::load(&fx.0).err().unwrap().to_string();
            assert!(error.contains("manifest must specify both bytecodeFormat and engineAbi together"), "{error}");
        }
        let previous_abi = m["engineAbi"].as_str().unwrap().strip_suffix(":ptrcomp").unwrap();
        for (field, invalid, expected) in [
            ("bytecodeFormat", "qjs-bytecode-v1", "unsupported bytecodeFormat"),
            ("engineAbi", previous_abi, "incompatible engineAbi"),
        ] {
            let mut bad = m.clone();
            bad[field] = serde_json::json!(invalid);
            fx.save(bad);
            let error = Package::load(&fx.0).err().unwrap().to_string();
            assert!(error.contains(expected), "{error}");
        }
        fx.save(m);
        let mut corrupted = entry_bc;
        corrupted[0] ^= 0xff;
        fs::write(fx.0.join("app.v8bc"), &corrupted).unwrap();
        assert!(Package::load(&fx.0).err().unwrap().to_string().contains("integrity mismatch"));
    }

    #[test]
    fn declared_bytecode_size_limit_applies_to_initial_reads_and_entry_reloads() {
        const MIB: u64 = 1024 * 1024;
        let fx = Fixture::new();
        fx.publish_empty();
        fs::remove_file(fx.0.join("app.mjs")).unwrap();
        let entry = js_runtime::compile_module_bytecode("app.mjs", "export {};").unwrap();
        fs::write(fx.0.join("app.v8bc"), &entry).unwrap();
        let mut manifest = fx.manifest();
        manifest["entry"] = serde_json::json!("app.v8bc");
        manifest["bytecodeFormat"] = serde_json::json!(js_runtime::BYTECODE_FORMAT);
        manifest["engineAbi"] = serde_json::json!(js_runtime::engine_abi_tag());
        // An asset does not get the larger limit merely by having a .v8bc suffix.
        manifest["assets"] = serde_json::json!(["asset.v8bc"]);
        fs::write(fx.0.join("asset.v8bc"), b"asset").unwrap();
        fx.save(manifest);
        let pkg = Package::load(&fx.0).unwrap();
        pkg.take_or_load_entry().unwrap();

        let resize = |name, bytes| {
            fs::OpenOptions::new()
                .write(true)
                .open(fx.0.join(name))
                .unwrap()
                .set_len(bytes)
                .unwrap();
        };
        for (size, expected) in [
            (96 * MIB, "artifact integrity mismatch for app.v8bc"),
            (96 * MIB + 1, "invalid or oversized resource: app.v8bc"),
        ] {
            // At the cap the tampered file reaches verification; beyond it no bytes are read.
            resize("app.v8bc", size);
            let initial = Package::load(&fx.0).err().unwrap().to_string();
            let reload = pkg.take_or_load_entry().err().unwrap().to_string();
            assert!(initial.contains(expected), "{initial}");
            assert!(reload.contains(expected), "{reload}");
        }
        resize("app.v8bc", entry.len() as u64);
        resize("asset.v8bc", 64 * MIB + 1);
        let error = Package::load(&fx.0).err().unwrap().to_string();
        assert_eq!(error, "invalid or oversized resource: asset.v8bc");
    }

    #[test]
    fn sealed_bytecode_chunk_rejects_wrong_origin_and_malformed_header() {
        let fx = Fixture::new();
        fx.publish_empty();
        fs::remove_file(fx.0.join("app.mjs")).unwrap();
        let entry = js_runtime::compile_module_bytecode("app.mjs", "export {};").unwrap();
        fs::write(fx.0.join("app.v8bc"), entry).unwrap();
        fs::create_dir(fx.0.join("chunks")).unwrap();
        fs::write(fx.0.join("chunks/lazy.mjs.map"), EMPTY_MAP).unwrap();
        let mut manifest = fx.manifest();
        manifest["entry"] = serde_json::json!("app.v8bc");
        manifest["bytecodeFormat"] = serde_json::json!(js_runtime::BYTECODE_FORMAT);
        manifest["engineAbi"] = serde_json::json!(js_runtime::engine_abi_tag());
        manifest["chunks"] = serde_json::json!([
            {"path": "chunks/lazy.v8bc", "sourceMap": "chunks/lazy.mjs.map"}
        ]);
        let wrong_origin =
            js_runtime::compile_module_bytecode("chunks/other.mjs", "export {};").unwrap();
        for (bytes, expected) in [
            (wrong_origin.as_slice(), "bytecode origin mismatch"),
            (&wrong_origin[..27], "invalid ZGV8 header"),
        ] {
            fs::write(fx.0.join("chunks/lazy.v8bc"), bytes).unwrap();
            fx.save(manifest.clone());
            let package = Package::load(&fx.0).unwrap();
            let id = package.resolve_sealed_import("app.mjs", "./chunks/lazy.mjs").unwrap();
            let error = package.load_sealed_module(&id).unwrap_err();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn overlay_capability_merge_blocks_privilege_escalations() {
        use serde_json::json;
        let base = Capabilities {
            shell_surfaces: true,
            named_image_prefixes: vec!["common".into(), "wallpapers".into()],
            network: NetworkCapabilities { origins: vec!["https://public.example.com".into()], ..Default::default() },
            ..Default::default()
        };
        let overlay = Capabilities {
            named_image_prefixes: vec!["thumbnails".into(), "common".into()],
            network: NetworkCapabilities {
                origin_rules: vec![NetworkOriginRule { origin: "http://127.0.0.1:8080".into(), allow_insecure_http: true, allow_private_networks: true }],
                ..Default::default()
            },
            sqlite: SqliteCapabilities { databases: vec!["ext_db".into()] },
            ..Default::default()
        };
        let merged = base.merge_overlay(&overlay).unwrap();
        assert_eq!(merged.named_image_prefixes, ["common", "thumbnails", "wallpapers"]);
        let policy = merged.network.to_origin_policy().unwrap();
        let public = host_services::network::Origin::parse_manifest_entry("https://public.example.com").unwrap();
        let local = host_services::network::Origin::parse_manifest_entry("http://127.0.0.1:8080").unwrap();
        assert!(!policy.allows_insecure_http(&public) && !policy.allows_private_networks(&public));
        assert!(policy.allows_insecure_http(&local) && policy.allows_private_networks(&local));
        assert!(base.merge_overlay(&Capabilities { session_lock: true, ..Default::default() }).unwrap_err().contains("sessionLock"));

        // Extensions cannot escalate systemFiles or descriptorHandoff.
        let decode = |v| serde_json::from_value::<Capabilities>(v).unwrap();
        let sys_base = decode(json!({ "systemFiles": { "read": true, "directories": [{"path": "$HOME", "mode": "read"}] } }));
        assert_eq!(sys_base.merge_overlay(&decode(json!({ "systemFiles": { "read": true } }))).unwrap(), sys_base);
        for esc in [
            json!({ "write": true }), json!({ "volumes": true }),
            json!({ "directories": [{"path": "$HOME", "mode": "readwrite"}] }),
            json!({ "directories": [{"path": "/", "mode": "read"}] }),
        ] {
            assert!(sys_base.merge_overlay(&decode(json!({ "systemFiles": esc }))).unwrap_err().contains("systemFiles"));
        }

        let handoff = decode(json!({
            "unixSockets":["$XDG_RUNTIME_DIR/peer.sock"], "namedSockets":["media"], "commands":["/usr/bin/cat"],
            "descriptorHandoff":{"unixSockets":["$XDG_RUNTIME_DIR/peer.sock"],"namedSockets":["media"],"commands":["/usr/bin/cat"]}
        }));
        handoff.validate().unwrap();
        assert_eq!(handoff.merge_overlay(&handoff).unwrap(), handoff);
        assert!(Capabilities::default().merge_overlay(&handoff).unwrap_err().contains("descriptorHandoff"));
        for bad in [
            json!({"descriptorHandoff":{"namedSockets":["media"]}}),
            json!({"namedSockets":["media"],"descriptorHandoff":{"namedSockets":["media","media"]}}),
            json!({"commands":["./local"],"descriptorHandoff":{"commands":["./local"]}}),
        ] {
            assert!(decode(bad.clone()).validate().is_err(), "{bad}");
        }
    }
}
