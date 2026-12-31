//! # theater-store
//!
//! Content-addressed storage for Theater, split out of the core runtime crate.
//!
//! Two concerns live here:
//! - [`ContentRef`] / [`Label`] — the **addressing** primitive. The runtime's
//!   chain is content-addressed (`ContentRef::from_content`), so core depends on
//!   this.
//! - [`ContentStore`] — the filesystem-backed **blob store**. It's a capability
//!   reached through the `theater:simple/store` handler, not baked into the
//!   runtime's own paths.
//!
//! **Hashes.** A content ref says which hash made it: `sha256:<64 hex>`, or 40 bare hex for SHA-1
//! (every ref before sha256, kept as it was). Each store hashes new content with one algorithm,
//! recorded in its `hash` file on its first write: sha256 for a new store, SHA-1 for one that
//! already holds SHA-1 content. A store reads refs of either kind. The chain's own refs
//! (`ContentRef::from_content`) are SHA-1, unchanged.
//!
//! **Writes.** A file in a store is whole or not there. Each is written under the store's `tmp/`,
//! then renamed into place, so no reader sees part of one and a write cut short leaves nothing at
//! its path.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use sha2::Sha256;
use std::fs as std_fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use tokio::fs;
use tracing::debug;

/// Base directory for Theater's on-disk state, from `$THEATER_HOME` (or
/// `$HOME/.theater`). The store roots its content under here.
pub fn get_theater_home() -> String {
    std::env::var("THEATER_HOME").unwrap_or_else(|_| {
        format!(
            "{}/{}",
            std::env::var("HOME").unwrap_or_default(),
            ".theater"
        )
    })
}

// ── what may name a file under a store ───────────────────────────────────────
//
// Content refs, labels and store ids come from actors (theater-handler-store passes them through)
// and become paths. `Path::join` doesn't normalise `..`, and an absolute path replaces the base
// outright, so each is checked before any file is touched: a ref is a hash, a store id one plain
// name, a label a relative path of plain segments (labels nest: "a/b").

fn lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// ── writing a file whole ─────────────────────────────────────────────────────

/// Write `content` to `path`, in the store at `base`, so that `path` only ever holds a whole file:
/// into `base/tmp/`, then renamed. Not next to `path`, where a label's temp file would be listed
/// as a label; `tmp/` is in the same store, so on the same filesystem, as a rename needs.
fn write_whole_sync(base: &Path, path: &Path, content: &[u8]) -> Result<()> {
    let tmp_dir = base.join("tmp");
    std_fs::create_dir_all(&tmp_dir).context("Failed to create the store's tmp directory")?;
    if let Some(parent) = path.parent() {
        std_fs::create_dir_all(parent).context("Failed to create parent directories")?;
    }

    let tmp = tmp_dir.join(uuid::Uuid::new_v4().to_string());
    let written = std_fs::write(&tmp, content).and_then(|()| std_fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std_fs::remove_file(&tmp);
    }
    written.with_context(|| format!("Failed to write {:?}", path))
}

/// `write_whole_sync`, off the async threads. The file is in place when this returns.
async fn write_whole(base: &Path, path: &Path, content: &[u8]) -> Result<()> {
    let (base, path, content) = (base.to_owned(), path.to_owned(), content.to_owned());
    tokio::task::spawn_blocking(move || write_whole_sync(&base, &path, &content))
        .await
        .context("The write did not finish")?
}

/// The hash a store makes content refs with
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashAlg {
    /// 40 bare hex: every ref made before sha256, and the chain's
    Sha1,
    /// `sha256:<64 hex>`
    Sha256,
}

impl HashAlg {
    /// Its name, as a store's `hash` file holds it
    pub fn name(self) -> &'static str {
        match self {
            HashAlg::Sha1 => "sha1",
            HashAlg::Sha256 => "sha256",
        }
    }

    /// From a `hash` file's name
    pub fn from_name(name: &str) -> Result<Self> {
        match name.trim() {
            "sha1" => Ok(HashAlg::Sha1),
            "sha256" => Ok(HashAlg::Sha256),
            other => Err(anyhow::anyhow!("unknown hash {:?}: sha1 or sha256", other)),
        }
    }
}

/// A content ref names a file in `data/`: `sha256:` and 64 lowercase hex, or 40 lowercase hex
/// (SHA-1).
pub fn check_content_ref(hash: &str) -> Result<()> {
    let ok = match hash.strip_prefix("sha256:") {
        Some(hex) => lower_hex(hex, 64),
        None => lower_hex(hash, 40),
    };
    if ok {
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "invalid content ref {:?}: sha256:<64 lowercase hex>, or 40 lowercase hex (sha1)",
            hash
        ))
    }
}

/// A store id names one directory: 1 to 128 of `A-Za-z0-9._-`, and not `.` or `..`.
pub fn check_store_id(id: &str) -> Result<()> {
    let plain = id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b'-');
    if !id.is_empty() && id.len() <= 128 && plain && id != "." && id != ".." {
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "invalid store id {:?}: 1-128 of A-Za-z0-9._- (not . or ..)",
            id
        ))
    }
}

/// A label is a relative path under `labels/`: segments joined by `/`, each non-empty and not
/// `.` or `..`, no NUL or backslash, at most 1024 bytes.
pub fn check_label(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 1024
        && !name.contains('\0')
        && !name.contains('\\')
        && name
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..");
    if ok {
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "invalid label {:?}: a relative path of non-empty segments, none . or ..",
            name
        ))
    }
}

/// A reference to content in the store
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ContentRef {
    hash: String,
}

// implement display for ContentRef
impl std::fmt::Display for ContentRef {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}", self.hash)
    }
}

impl ContentRef {
    /// Create a new ContentRef from a hash
    pub fn new(hash: String) -> Self {
        Self { hash }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(hash: &str) -> Self {
        Self::new(hash.to_string())
    }

    /// Get the hash as a string
    pub fn hash(&self) -> &str {
        &self.hash
    }

    /// Create a ContentRef by hashing content with SHA-1: the chain's refs. A store makes its own
    /// with its algorithm (`from_content_with`)
    pub fn from_content(content: &[u8]) -> Self {
        Self::from_content_with(HashAlg::Sha1, content)
    }

    /// Create a ContentRef by hashing content with `alg`
    pub fn from_content_with(alg: HashAlg, content: &[u8]) -> Self {
        let hash = match alg {
            HashAlg::Sha1 => hex::encode(Sha1::digest(content)),
            HashAlg::Sha256 => format!("sha256:{}", hex::encode(Sha256::digest(content))),
        };
        Self { hash }
    }

    /// The hash that made this ref, if it is a well-formed one
    pub fn alg(&self) -> Option<HashAlg> {
        check_content_ref(&self.hash).ok()?;
        Some(if self.hash.starts_with("sha256:") {
            HashAlg::Sha256
        } else {
            HashAlg::Sha1
        })
    }

    /// Convert to a path for storage within a base directory: `data/<hex>` for SHA-1 (where it
    /// always was), `data/sha256/<hex>` for sha256. Unchecked: a ref from outside may name any
    /// path; `checked_path` is what the store's own reads and writes use.
    pub fn to_path(&self, base_path: &Path) -> PathBuf {
        match self.hash.strip_prefix("sha256:") {
            Some(hex) => base_path.join("data").join("sha256").join(hex),
            None => base_path.join("data").join(&self.hash),
        }
    }

    /// The path in `data/`, if this ref is a well-formed hash (`check_content_ref`)
    pub fn checked_path(&self, base_path: &Path) -> Result<PathBuf> {
        check_content_ref(&self.hash)?;
        Ok(self.to_path(base_path))
    }

    /// Check if content exists in the store
    pub async fn exists(&self, base_path: &Path) -> bool {
        let Ok(path) = self.checked_path(base_path) else {
            return false;
        };
        fs::try_exists(&path).await.unwrap_or(false)
    }

    /// Check if content exists in the store (synchronous version)
    pub fn exists_sync(&self, base_path: &Path) -> bool {
        let Ok(path) = self.checked_path(base_path) else {
            return false;
        };
        std_fs::exists(&path).unwrap_or(false)
    }

    /// Store content in the filesystem and ensure it exists
    pub async fn store_content(&self, base_path: &Path, content: &[u8]) -> Result<()> {
        let path = self.checked_path(base_path)?;

        // Already there, and whole: one cut short (from before writes were atomic) is written again
        let len = fs::metadata(&path).await.map(|m| m.len()).ok();
        if len != Some(content.len() as u64) {
            write_whole(base_path, &path, content).await?;
            debug!("Stored content with hash: {}", self.hash());
        } else {
            debug!("Content already exists: {}", self.hash());
        }

        Ok(())
    }

    /// Store content in the filesystem synchronously
    pub fn store_content_sync(&self, base_path: &Path, content: &[u8]) -> Result<()> {
        let path = self.checked_path(base_path)?;

        // Already there, and whole: as in `store_content`
        let len = std_fs::metadata(&path).map(|m| m.len()).ok();
        if len != Some(content.len() as u64) {
            write_whole_sync(base_path, &path, content)?;
            debug!("Stored content with hash: {}", self.hash());
        } else {
            debug!("Content already exists: {}", self.hash());
        }

        Ok(())
    }

    /// Retrieve content from the filesystem
    pub async fn get_content(&self, base_path: &Path) -> Result<Vec<u8>> {
        debug!("Base path: {:?}", base_path);
        let path = self.checked_path(base_path)?;
        debug!("Getting content at path: {:?}", path);
        fs::read(&path)
            .await
            .with_context(|| format!("Failed to read content at path: {:?}", path))
    }
}

/// A label that references content in the store
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Label {
    name: String,
}

impl Label {
    /// Create a new label
    pub fn new(name: String) -> Self {
        Self { name }
    }

    /// Create a label from a string
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(name: &str) -> Self {
        Self::new(name.to_string())
    }

    /// Get the label name
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Convert to a path for storage within a base directory. Unchecked: a label from outside may
    /// name any path; `checked_path` is what the store's own reads and writes use.
    pub fn to_path(&self, base_path: &Path) -> PathBuf {
        base_path.join("labels").join(&self.name)
    }

    /// The path in `labels/`, if this label is a relative path of plain segments (`check_label`)
    pub fn checked_path(&self, base_path: &Path) -> Result<PathBuf> {
        check_label(&self.name)?;
        Ok(self.to_path(base_path))
    }

    /// Check if the label exists
    pub async fn exists(&self, base_path: &Path) -> bool {
        let Ok(path) = self.checked_path(base_path) else {
            return false;
        };
        fs::try_exists(&path).await.unwrap_or(false)
    }

    /// Get the ContentRef associated with this label, if any
    pub async fn get_content_ref(&self, base_path: &Path) -> Result<Option<ContentRef>> {
        let path = self.checked_path(base_path)?;

        // If label doesn't exist, return None
        if !fs::try_exists(&path).await.unwrap_or(false) {
            return Ok(None);
        }

        // Read and parse label file
        let content = fs::read_to_string(&path)
            .await
            .context("Failed to read label file")?;

        let content_hash = content.trim();
        if content_hash.is_empty() {
            return Ok(None);
        }

        // Return a single content reference
        let content_ref = ContentRef::new(content_hash.to_string());
        Ok(Some(content_ref))
    }

    /// Set the ContentRef for this label
    pub async fn set_content_ref(&self, base_path: &Path, content_ref: &ContentRef) -> Result<()> {
        let path = self.checked_path(base_path)?;
        // the label file holds the ref, so only a well-formed one is written
        check_content_ref(content_ref.hash())?;

        // Write the content ref hash to the label file
        write_whole(base_path, &path, content_ref.hash().as_bytes())
            .await
            .context("Failed to write label file")?;

        debug!(
            "Set content {} for label '{}'",
            content_ref.hash(),
            self.name
        );

        Ok(())
    }

    /// Remove this label
    pub async fn remove(&self, base_path: &Path) -> Result<()> {
        let path = self.checked_path(base_path)?;

        // If label doesn't exist, do nothing
        if !fs::try_exists(&path).await.unwrap_or(false) {
            debug!("Label does not exist: {}", self.name);
            return Ok(());
        }

        // Remove label file
        fs::remove_file(&path)
            .await
            .context("Failed to remove label file")?;

        debug!("Removed label: {}", self.name);
        Ok(())
    }
}

// display for Label
impl std::fmt::Display for Label {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "{}", self.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ContentStore {
    pub id: String,
    /// Custom base path for the store. If None, uses the default theater home location.
    #[serde(skip)]
    custom_base_path: Option<PathBuf>,
}

impl Default for ContentStore {
    fn default() -> Self {
        Self::new()
    }
}

impl ContentStore {
    /// Create a new store with the default base path
    pub fn new() -> Self {
        let id = uuid::Uuid::new_v4().to_string();
        Self {
            id,
            custom_base_path: None,
        }
    }

    /// Create a new store with a custom base path
    pub fn new_with_base_path(base_path: PathBuf) -> Self {
        let id = uuid::Uuid::new_v4().to_string();
        Self {
            id,
            custom_base_path: Some(base_path),
        }
    }

    pub fn new_named_store(id: &str) -> Self {
        ContentStore::from_id(id)
    }

    pub fn from_id(id: &str) -> Self {
        Self {
            id: id.to_string(),
            custom_base_path: None,
        }
    }

    /// Create a store from ID with a custom base path
    pub fn from_id_with_base_path(id: &str, base_path: PathBuf) -> Self {
        Self {
            id: id.to_string(),
            custom_base_path: Some(base_path),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// The store's directory, if its id is one plain name (`check_store_id`). Every read and write
    /// below goes through this; `base_path` is the unchecked form.
    pub fn checked_base_path(&self) -> Result<PathBuf> {
        check_store_id(&self.id)?;
        Ok(self.base_path())
    }

    pub fn base_path(&self) -> PathBuf {
        if let Some(ref custom) = self.custom_base_path {
            custom.join(&self.id)
        } else {
            let theater_home = get_theater_home();
            PathBuf::from(&theater_home).join("store").join(&self.id)
        }
    }

    /// The hash this store makes refs with: the one its `hash` file names; else, for a store that
    /// already holds SHA-1 content (made before the file), SHA-1; else, for a new store, sha256.
    /// The first write records it, so a store never changes algorithm on its own.
    pub async fn hash_alg(&self) -> Result<HashAlg> {
        let base = self.checked_base_path()?;
        let file = base.join("hash");
        if let Ok(name) = fs::read_to_string(&file).await {
            return HashAlg::from_name(&name);
        }
        let alg = if self.holds_sha1(&base).await {
            HashAlg::Sha1
        } else {
            HashAlg::Sha256
        };
        write_whole(&base, &file, alg.name().as_bytes())
            .await
            .context("Failed to write the store's hash file")?;
        Ok(alg)
    }

    /// `hash_alg`, synchronously
    pub fn hash_alg_sync(&self) -> Result<HashAlg> {
        let base = self.checked_base_path()?;
        let file = base.join("hash");
        if let Ok(name) = std_fs::read_to_string(&file) {
            return HashAlg::from_name(&name);
        }
        let sha1 = std_fs::read_dir(base.join("data"))
            .map(|entries| {
                entries.flatten().any(|e| {
                    e.file_type().map(|t| t.is_file()).unwrap_or(false)
                        && e.file_name().to_str().is_some_and(|n| lower_hex(n, 40))
                })
            })
            .unwrap_or(false);
        let alg = if sha1 { HashAlg::Sha1 } else { HashAlg::Sha256 };
        write_whole_sync(&base, &file, alg.name().as_bytes())
            .context("Failed to write the store's hash file")?;
        Ok(alg)
    }

    /// Whether `data/` holds any SHA-1 content (a store from before the `hash` file)
    async fn holds_sha1(&self, base: &Path) -> bool {
        let Ok(mut entries) = fs::read_dir(base.join("data")).await else {
            return false;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let is_file = entry
                .file_type()
                .await
                .map(|t| t.is_file())
                .unwrap_or(false);
            if is_file && entry.file_name().to_str().is_some_and(|n| lower_hex(n, 40)) {
                return true;
            }
        }
        false
    }

    /// Store content and return its ContentRef
    pub async fn store(&self, content: Vec<u8>) -> ContentRef {
        let alg = self.hash_alg().await.unwrap_or(HashAlg::Sha256);
        let content_ref = ContentRef::from_content_with(alg, &content);
        if let Ok(base) = self.checked_base_path() {
            let _ = content_ref.store_content(&base, &content).await;
        }
        content_ref
    }

    /// Store content synchronously and return its ContentRef
    pub fn store_sync(&self, content: Vec<u8>) -> Result<ContentRef> {
        let content_ref = ContentRef::from_content_with(self.hash_alg_sync()?, &content);
        content_ref.store_content_sync(&self.checked_base_path()?, &content)?;
        Ok(content_ref)
    }

    /// Retrieve content by its reference
    pub async fn get(&self, content_ref: &ContentRef) -> Result<Vec<u8>> {
        debug!("Getting content with hash: {}", content_ref.hash());
        content_ref.get_content(&self.checked_base_path()?).await
    }

    /// Check if content exists
    pub async fn exists(&self, content_ref: &ContentRef) -> bool {
        match self.checked_base_path() {
            Ok(base) => content_ref.exists(&base).await,
            Err(_) => false,
        }
    }

    /// Attach a label to content (replaces any existing content at that label)
    pub async fn label(&self, label: &Label, content_ref: &ContentRef) -> Result<()> {
        // Ensure content exists before labeling
        if !content_ref.exists(&self.checked_base_path()?).await {
            return Err(anyhow::anyhow!(
                "Content does not exist: {}",
                content_ref.hash()
            ));
        }

        label
            .set_content_ref(&self.checked_base_path()?, content_ref)
            .await
    }

    pub async fn replace_content_at_label(
        &self,
        label: &Label,
        content: Vec<u8>,
    ) -> Result<ContentRef> {
        let content_ref = ContentRef::from_content_with(self.hash_alg().await?, &content);

        // Store the content
        content_ref
            .store_content(&self.checked_base_path()?, &content)
            .await?;

        // Update the label
        label
            .set_content_ref(&self.checked_base_path()?, &content_ref)
            .await?;

        debug!("Replaced content in label '{}'", label);

        Ok(content_ref)
    }

    pub async fn replace_at_label(&self, label: &Label, content_ref: &ContentRef) -> Result<()> {
        // Ensure content exists before labeling
        if !content_ref.exists(&self.checked_base_path()?).await {
            return Err(anyhow::anyhow!(
                "Content does not exist: {}",
                content_ref.hash()
            ));
        }

        label
            .set_content_ref(&self.checked_base_path()?, content_ref)
            .await?;

        debug!("Replaced content in label '{}'", label);

        Ok(())
    }

    /// Get content reference by label
    pub async fn get_by_label(&self, label: &Label) -> Result<Option<ContentRef>> {
        label.get_content_ref(&self.checked_base_path()?).await
    }

    /// Get content by label
    pub async fn get_content_by_label(&self, label: &Label) -> Result<Option<Vec<u8>>> {
        if let Some(content_ref) = label.get_content_ref(&self.checked_base_path()?).await? {
            let content = content_ref.get_content(&self.checked_base_path()?).await?;
            Ok(Some(content))
        } else {
            Ok(None)
        }
    }

    pub async fn store_at_label(&self, label: &Label, content: Vec<u8>) -> Result<ContentRef> {
        let content_ref = ContentRef::from_content_with(self.hash_alg().await?, &content);

        // Store the content
        content_ref
            .store_content(&self.checked_base_path()?, &content)
            .await?;

        // Create and set the label
        label
            .set_content_ref(&self.checked_base_path()?, &content_ref)
            .await?;

        Ok(content_ref)
    }

    /// Remove a label
    pub async fn remove_label(&self, label: &Label) -> Result<()> {
        label.remove(&self.checked_base_path()?).await
    }

    /// Remove a specific content reference from a label
    /// If the content reference matches the one at the label, the label is removed
    pub async fn remove_from_label(&self, label: &Label, content_ref: &ContentRef) -> Result<()> {
        // If label doesn't exist, do nothing
        if !label.exists(&self.checked_base_path()?).await {
            debug!("Label does not exist: {}", label);
            return Ok(());
        }

        // Get the current content ref from the label
        if let Some(current_ref) = label.get_content_ref(&self.checked_base_path()?).await? {
            // If the current content ref matches the one we want to remove, remove the label
            if current_ref.hash() == content_ref.hash() {
                label.remove(&self.checked_base_path()?).await?;
                debug!(
                    "Removed label '{}' that pointed to content {}",
                    label,
                    content_ref.hash()
                );
            } else {
                debug!(
                    "Label '{}' does not point to content {}",
                    label,
                    content_ref.hash()
                );
            }
        }

        Ok(())
    }

    /// List all labels recursively, including nested directories
    /// Returns paths relative to the labels directory
    pub async fn list_labels(&self) -> Result<Vec<String>> {
        let labels_dir = self.checked_base_path()?.join("labels");

        // Ensure labels directory exists
        if !fs::try_exists(&labels_dir).await.unwrap_or(false) {
            return Ok(Vec::new());
        }

        let mut result = Vec::new();
        self.collect_labels_recursive(&labels_dir, &labels_dir, &mut result)
            .await?;

        Ok(result)
    }

    /// Helper method to recursively collect labels
    #[allow(clippy::only_used_in_recursion)]
    fn collect_labels_recursive<'a>(
        &'a self,
        base_path: &'a Path,
        current_path: &'a Path,
        result: &'a mut Vec<String>,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            let mut entries = fs::read_dir(current_path)
                .await
                .with_context(|| format!("Failed to read directory: {:?}", current_path))?;

            while let Some(entry) = entries.next_entry().await? {
                let path = entry.path();

                if let Ok(file_type) = entry.file_type().await {
                    if file_type.is_file() {
                        // It's a file/label, so add it to our results
                        if let Ok(rel_path) = path.strip_prefix(base_path) {
                            if let Some(rel_path_str) = rel_path.to_str() {
                                result.push(rel_path_str.to_string());
                            }
                        }
                    } else if file_type.is_dir() {
                        // It's a directory, so recursively collect labels from it
                        self.collect_labels_recursive(base_path, &path, result)
                            .await?;
                    }
                }
            }

            Ok(())
        })
    }

    /// List all content references in the store
    pub async fn list_all_content(&self) -> Result<Vec<ContentRef>> {
        let data_dir = self.checked_base_path()?.join("data");

        // Ensure data directory exists
        if !fs::try_exists(&data_dir).await.unwrap_or(false) {
            return Ok(Vec::new());
        }

        let mut entries = fs::read_dir(&data_dir)
            .await
            .context("Failed to read data directory")?;

        // SHA-1 content in data/ itself, sha256 in data/sha256/
        let mut refs = Vec::new();
        while let Some(entry) = entries.next_entry().await? {
            if let Ok(file_type) = entry.file_type().await {
                if file_type.is_file() {
                    if let Some(name) = entry.file_name().to_str() {
                        if lower_hex(name, 40) {
                            refs.push(ContentRef::new(name.to_string()));
                        }
                    }
                }
            }
        }
        if let Ok(mut entries) = fs::read_dir(data_dir.join("sha256")).await {
            while let Some(entry) = entries.next_entry().await? {
                let is_file = entry
                    .file_type()
                    .await
                    .map(|t| t.is_file())
                    .unwrap_or(false);
                if let Some(name) = entry.file_name().to_str() {
                    if is_file && lower_hex(name, 64) {
                        refs.push(ContentRef::new(format!("sha256:{}", name)));
                    }
                }
            }
        }

        Ok(refs)
    }

    /// Calculate total size of all content in the store
    pub async fn calculate_total_size(&self) -> Result<u64> {
        let refs = self.list_all_content().await?;
        let mut total_size = 0;

        for content_ref in refs {
            let Ok(path) = content_ref.checked_path(&self.checked_base_path()?) else {
                continue;
            };
            if let Ok(metadata) = fs::metadata(&path).await {
                total_size += metadata.len();
            }
        }

        Ok(total_size)
    }

    pub async fn label_exists(&self, label: Label) -> Result<bool> {
        let path = label.checked_path(&self.checked_base_path()?)?;
        debug!("Checking if label exists at path: {:?}", path);
        if fs::try_exists(&path).await.unwrap_or(false) {
            Ok(true)
        } else {
            Ok(false)
        }
    }
}
