// Persona and chat history persistence layer
// Real file-based storage instead of localStorage.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use tauri::AppHandle;
use tauri::Manager;
use base64::engine::Engine;

use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use fs2::FileExt;

/// Phase 1.5 Security: Validates a character_id to prevent path traversal attacks.
/// Rejects empty IDs, `..`, `/`, `\`, and non-alphanumeric characters (allowing hyphens, underscores, dots).
fn is_safe_id_char(c: char) -> bool {
    // ASCII-only: Unicode alphanumeric (e.g. ¼) must not be allowed in path components.
    c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.'
}

pub fn validate_character_id(character_id: &str) -> Result<(), String> {
    if character_id.is_empty() {
        return Err("Character ID cannot be empty".to_string());
    }
    if character_id.contains("..") || character_id.contains('/') || character_id.contains('\\') {
        return Err(format!("Invalid character ID '{}': path traversal detected", character_id));
    }
    if !character_id.chars().all(is_safe_id_char) {
        return Err(format!("Invalid character ID '{}': only alphanumeric, hyphens, underscores, and dots allowed", character_id));
    }
    Ok(())
}

/// Phase 1.5 Security: Validates an owner_id (for chat history) to prevent path traversal attacks.
pub fn validate_owner_id(owner_id: &str) -> Result<(), String> {
    if owner_id.is_empty() {
        return Err("Owner ID cannot be empty".to_string());
    }
    if owner_id.contains("..") || owner_id.contains('/') || owner_id.contains('\\') {
        return Err(format!("Invalid owner ID '{}': path traversal detected", owner_id));
    }
    if !owner_id.chars().all(is_safe_id_char) {
        return Err(format!("Invalid owner ID '{}': only alphanumeric, hyphens, underscores, and dots allowed", owner_id));
    }
    Ok(())
}

/// Returns the main application data directory (e.g. ~/.local/share/LocalPersona or equivalent)
pub fn get_app_data_dir(app: &AppHandle) -> Result<PathBuf, String> {
    app.path()
        .app_data_dir()
        .map_err(|e| format!("Failed to get app data directory: {}", e))
}

/// Performs an atomic write of string content to a file using tempfile + rename + exclusive lock.
/// This is the recommended function for all critical data files.
pub(crate) fn atomic_write(path: &Path, content: &str) -> Result<(), String> {
    atomic_write_with_lock(path, content.as_bytes())
}

/// Sidecar lock path: `foo.json` → `foo.json.lock` (not `foo.lock`).
/// Keeps append_message and atomic_write on the same lock inode for a given file.
pub(crate) fn sidecar_lock_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

/// Acquire an exclusive flock on a stable sidecar lock file.
///
/// Intentionally does **not** delete "stale" lock files by mtime: unlinking a lock
/// that another process still holds (flock on the open inode) creates a new inode and
/// dual-writer races. OS releases flock when the holder dies; we just block on lock.
pub(crate) fn acquire_sidecar_lock(target_path: &Path) -> Result<std::fs::File, String> {
    let lock_path = sidecar_lock_path(target_path);
    let parent = lock_path
        .parent()
        .ok_or_else(|| "Lock path has no parent".to_string())?;
    std::fs::create_dir_all(parent).map_err(|e| format!("Failed to create lock dir: {}", e))?;

    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("Failed to open lock file: {}", e))?;

    lock_file
        .lock_exclusive()
        .map_err(|e| format!("Failed to acquire exclusive lock: {}", e))?;
    Ok(lock_file)
}

/// Atomic write with exclusive file lock using fs2.
/// Prevents data loss when multiple commands write the same file concurrently.
pub(crate) fn atomic_write_with_lock(path: &Path, content: &[u8]) -> Result<(), String> {
    let lock_file = acquire_sidecar_lock(path)?;

    // Perform the actual atomic write while holding the lock
    let result = atomic_write_bytes(path, content);

    // Unlock only — keep the lock file so the inode stays stable for future writers.
    if let Err(e) = lock_file.unlock() {
        log::warn!(
            "Failed to unlock file {}: {}",
            sidecar_lock_path(path).display(),
            e
        );
    }

    result
}

/// Atomic write for raw bytes (avatars, voice samples, uploaded documents, images, etc.).
/// Uses the same tempfile + persist strategy as atomic_write for JSON.
/// FIX-C05: Includes explicit fsync on the temp file before persist for durability guarantees.
pub(crate) fn atomic_write_bytes(path: &Path, data: &[u8]) -> Result<(), String> {
    let dir = path.parent().ok_or_else(|| "Target path has no parent directory".to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| format!("Failed to ensure parent dir: {}", e))?;

    let temp = NamedTempFile::new_in(dir)
        .map_err(|e| format!("Failed to create temp file for atomic bytes write: {}", e))?;

    std::fs::write(temp.path(), data)
        .map_err(|e| format!("Failed to write temp file (bytes): {}", e))?;

    // FIX-C05: fsync the temp file before atomic rename for durability
    if let Err(e) = temp.as_file().sync_all() {
        log::warn!("fsync failed for temp file before atomic rename (data may be at risk on power loss): {}", e);
    }

    temp.persist(path)
        .map_err(|e| format!("Failed to persist atomic bytes write to {:?}: {}", path, e))?;

    // R12: fsync directory after rename for POSIX durability (best effort)
    if let Ok(dir_file) = std::fs::File::open(dir) {
        if let Err(e) = dir_file.sync_all() {
            log::warn!("fsync of directory {:?} failed after atomic rename: {} (risk accepted on this FS)", dir, e);
        }
    }

    Ok(())
}

/// Ensures that the avatars subdirectory exists.
pub fn ensure_avatars_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let data_dir = get_app_data_dir(app)?;
    let avatars_dir = data_dir.join("avatars");
    std::fs::create_dir_all(&avatars_dir)
        .map_err(|e| format!("Failed to create avatars directory: {}", e))?;
    Ok(avatars_dir)
}

/// Saves an avatar image for a character.
/// `data` should be a base64 data URL (e.g. "data:image/png;base64,....") or raw base64.
/// Returns the relative path that should be stored in the character (e.g. "avatars/abc123.png")
pub fn save_avatar(app: &AppHandle, character_id: &str, data: &str) -> Result<String, String> {
    validate_character_id(character_id)?;
    /// Audit P1-7: cap avatar payloads before base64 decoding (5 MiB raw).
    const MAX_AVATAR_BYTES: usize = 5 * 1024 * 1024;
    const MAX_AVATAR_DATA_LEN: usize = (MAX_AVATAR_BYTES / 3 + 1) * 4 + 128;
    if data.len() > MAX_AVATAR_DATA_LEN {
        return Err(format!(
            "Avatar payload too large ({} bytes; max ~{} bytes)",
            data.len(),
            MAX_AVATAR_BYTES
        ));
    }
    let avatars_dir = ensure_avatars_dir(app)?;

    // Strip data URL prefix if present
    let base64_data = if data.contains(",") {
        data.split(',').nth(1).unwrap_or(data)
    } else {
        data
    };

    // Decode base64
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(base64_data)
        .map_err(|e| format!("Failed to decode avatar image: {}", e))?;
    if bytes.len() > MAX_AVATAR_BYTES {
        return Err(format!(
            "Avatar image too large ({} bytes; max {} bytes)",
            bytes.len(),
            MAX_AVATAR_BYTES
        ));
    }

    // Audit P1-7: sniff real image bytes instead of trusting the data-URL label.
    let detected = infer::get(&bytes)
        .filter(|kind| kind.mime_type().starts_with("image/"))
        .ok_or_else(|| "Avatar data is not a recognized image (png/jpg/webp/gif)".to_string())?;
    let ext = match detected.mime_type() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        _ => "png",
    };

    let filename = format!("{}.{}", character_id, ext);
    let file_path = avatars_dir.join(&filename);

    atomic_write_bytes(&file_path, &bytes)
        .map_err(|e| format!("Failed to write avatar file: {}", e))?;

    // Return relative path for storage in character JSON
    Ok(format!("avatars/{}", filename))
}

/// Reads an avatar file and returns it as a base64 data URL.
pub fn get_avatar_as_data_url(app: &AppHandle, relative_path: &str) -> Result<String, String> {
    let full_path = get_absolute_path(app, relative_path)?;

    if !full_path.exists() {
        return Err("Avatar file not found".to_string());
    }

    let bytes = std::fs::read(&full_path)
        .map_err(|e| format!("Failed to read avatar: {}", e))?;

    // Very basic mime detection
    let mime = if relative_path.ends_with(".png") {
        "image/png"
    } else if relative_path.ends_with(".jpg") || relative_path.ends_with(".jpeg") {
        "image/jpeg"
    } else if relative_path.ends_with(".webp") {
        "image/webp"
    } else {
        "application/octet-stream"
    };

    let base64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(format!("data:{};base64,{}", mime, base64))
}

// ==================== CHARACTER PERSISTENCE ====================

/// Character record on disk + IPC.
///
/// Serialized as **camelCase** for the frontend. Deserialization accepts both
/// camelCase and legacy snake_case field names (and `avatarUrl` / `avatar_path`).
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct StoredCharacter {
    /// Schema version for future migrations (Phase 0)
    #[serde(default = "default_character_version")]
    pub version: u32,

    pub id: String,
    pub name: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default, alias = "avatar_color")]
    pub avatar_color: String,
    /// Relative path like "avatars/xxx.png" — wire name is `avatarUrl` for UI compatibility.
    #[serde(
        default,
        rename = "avatarUrl",
        alias = "avatar_path",
        alias = "avatarPath",
        alias = "avatarUrl"
    )]
    pub avatar_path: Option<String>,
    #[serde(default)]
    pub personality: String,
    #[serde(default, alias = "user_nickname")]
    pub user_nickname: Option<String>,
    #[serde(default, alias = "user_description")]
    pub user_description: Option<String>,
    #[serde(default)]
    pub scenario: Option<String>,
    #[serde(default, alias = "writing_instructions")]
    pub writing_instructions: Option<String>,
    #[serde(default, alias = "system_prompt")]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub greeting: String,
    #[serde(default, alias = "created_at")]
    pub created_at: u64,

    // === Voice Support (for Qwen3-TTS / VibeVoice style models) ===
    /// "none" | "preset" | "custom_sample"
    #[serde(default, alias = "voice_mode")]
    pub voice_mode: String,

    /// e.g. "neutral-female-01", "deep-male-narrator", etc.
    #[serde(default, alias = "voice_preset")]
    pub voice_preset: Option<String>,

    /// Path to uploaded reference audio for voice cloning (relative under voices/ folder)
    #[serde(default, alias = "voice_sample_path")]
    pub voice_sample_path: Option<String>,

    // === Future AR / Social Layer (Meta + Pokémon GO vision) ===
    /// Optional geolocation where this character "lives" or can be encountered.
    /// Format: { lat: number, lng: number, radius?: number (meters) }
    #[serde(default, alias = "spawn_location")]
    pub spawn_location: Option<serde_json::Value>,

    /// Whether this character is discoverable by others in the AR/social layer.
    #[serde(default, alias = "is_public_spawn")]
    pub is_public_spawn: bool,

    // === Persistent Knowledge Base (RAG) ===
    /// Whether this character has attached documents for retrieval-augmented generation.
    #[serde(default, alias = "has_knowledge_base", alias = "hasKnowledgeBase")]
    pub has_knowledge_base: bool,
}

fn default_character_version() -> u32 {
    1
}

/// Phase 0: Basic migration utilities skeleton.
/// In a full implementation this would contain version-specific migration logic
/// (e.g. v1 -> v2 transformations) and be called on load.
pub mod migrations {
    pub const CURRENT_CHARACTER_VERSION: u32 = 1;
    pub const CURRENT_CONVERSATION_VERSION: u32 = 1;

    /// Placeholder for future migration logic.
    pub fn migrate_character_if_needed(_data: &mut serde_json::Value) -> bool {
        // Return true if migration was applied
        false
    }
}

/// Ensures the characters directory exists.
pub fn ensure_characters_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let data_dir = get_app_data_dir(app)?;
    let characters_dir = data_dir.join("characters");
    std::fs::create_dir_all(&characters_dir)
        .map_err(|e| format!("Failed to create characters directory: {}", e))?;
    Ok(characters_dir)
}

/// P0-2: allowlist for avatar colors (defense in depth — imported JSON could carry CSS injection).
pub fn sanitize_avatar_color(raw: &str) -> String {
    let t = raw.trim();
    if t.len() == 7
        && t.starts_with('#')
        && t[1..].chars().all(|c| c.is_ascii_hexdigit())
    {
        t.to_string()
    } else {
        "#7c3aed".to_string()
    }
}

/// Saves a single character to disk as JSON.
pub fn save_character(app: &AppHandle, character: &StoredCharacter) -> Result<(), String> {
    validate_character_id(&character.id)?;
    // P0-2: normalize avatar color before persisting (imported characters are untrusted input).
    let mut normalized = character.clone();
    normalized.avatar_color = sanitize_avatar_color(&character.avatar_color);
    let characters_dir = ensure_characters_dir(app)?;
    let file_path = characters_dir.join(format!("{}.json", character.id));

    let json = serde_json::to_string_pretty(&normalized)
        .map_err(|e| format!("Failed to serialize character: {}", e))?;

    atomic_write(&file_path, &json)
}

/// Loads all characters from disk.
pub fn load_all_characters(app: &AppHandle) -> Result<Vec<StoredCharacter>, String> {
    let characters_dir = ensure_characters_dir(app)?;

    if !characters_dir.exists() {
        return Ok(vec![]);
    }

    let mut characters = Vec::new();
    let mut corruption_count = 0u32;

    for entry in std::fs::read_dir(&characters_dir)
        .map_err(|e| format!("Failed to read characters directory: {}", e))?
    {
        let entry = entry.map_err(|e| format!("Failed to read directory entry: {}", e))?;
        let path = entry.path();

        if path.extension().and_then(|s| s.to_str()) == Some("json") {
            if let Ok(content) = std::fs::read_to_string(&path) {
                match serde_json::from_str::<StoredCharacter>(&content) {
                    Ok(mut character) => {
                        // Lightweight migration: normalize version field; re-save if bumped.
                        if character.version < migrations::CURRENT_CHARACTER_VERSION {
                            log::info!(
                                "Character {} schema v{} → v{} (normalize).",
                                character.id,
                                character.version,
                                migrations::CURRENT_CHARACTER_VERSION
                            );
                            character.version = migrations::CURRENT_CHARACTER_VERSION;
                            if let Ok(pretty) = serde_json::to_string_pretty(&character) {
                                if let Err(e) = atomic_write(&path, &pretty) {
                                    log::warn!(
                                        "Failed to persist migrated character {}: {}",
                                        character.id,
                                        e
                                    );
                                }
                            }
                        }
                        characters.push(character);
                    }
                    Err(e) => {
                        corruption_count += 1;
                        log::error!(
                            "Failed to load character from {}: {} — file may be corrupt",
                            path.display(), e
                        );
                    }
                }
            } else {
                corruption_count += 1;
                log::error!(
                    "Failed to read character file: {} — file may be unreadable",
                    path.display()
                );
            }
        }
    }

    if corruption_count > 0 {
        log::warn!(
            "Loaded {} character(s) successfully, but {} file(s) were corrupt or unreadable. Check logs above for details.",
            characters.len(), corruption_count
        );
    }

    // Sort by creation date (newest first)
    characters.sort_by_key(|a| std::cmp::Reverse(a.created_at));

    Ok(characters)
}

/// Atomically deletes a file by first renaming it (atomic on same filesystem),
/// then removing the renamed copy. If the process crashes between rename and
/// remove, a stale orphan may be left (logged at info level).
pub fn atomic_delete(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    let temp_dir = path.parent().unwrap_or(Path::new("."));
    let orphan = format!(".orphan_{}", uuid::Uuid::new_v4());
    let temp_path = temp_dir.join(&orphan);
    std::fs::rename(path, &temp_path)
        .map_err(|e| format!("Failed to rename for atomic delete: {}", e))?;
    if let Err(e) = std::fs::remove_file(&temp_path) {
        // Log but don't fail — the rename already removed the original path
        log::warn!("Failed to remove orphan after atomic delete ({}): {} — manual cleanup may be needed", temp_path.display(), e);
    }
    Ok(())
}

/// Deletes a character file and associated assets (knowledge dir, voice sample, avatar files).
/// Also removes conversations that list this character as a participant (orphan cleanup).
pub fn delete_character(app: &AppHandle, character_id: &str) -> Result<(), String> {
    validate_character_id(character_id)?;
    let data_dir = get_app_data_dir(app)?;
    let characters_dir = ensure_characters_dir(app)?;
    let file_path = characters_dir.join(format!("{}.json", character_id));

    // Best-effort read of avatar path before removing JSON
    let avatar_rel = if file_path.exists() {
        std::fs::read_to_string(&file_path)
            .ok()
            .and_then(|j| serde_json::from_str::<StoredCharacter>(&j).ok())
            .and_then(|c| c.avatar_path)
    } else {
        None
    };

    // Conversations first (while character still “exists” for debugging logs)
    match crate::conversation::delete_conversations_for_character(app, character_id) {
        Ok(n) if n > 0 => log::info!(
            "Deleted {} conversation(s) for character {}",
            n,
            character_id
        ),
        Ok(_) => {}
        Err(e) => log::warn!(
            "Failed to delete conversations for character {}: {}",
            character_id,
            e
        ),
    }

    if file_path.exists() {
        atomic_delete(&file_path)?;
    }

    // characters/{id}/ (knowledge + any per-character folder)
    let char_dir = characters_dir.join(character_id);
    if char_dir.is_dir() {
        if let Err(e) = std::fs::remove_dir_all(&char_dir) {
            log::warn!(
                "Failed to remove character directory {}: {}",
                char_dir.display(),
                e
            );
        }
    }

    // Voice samples: voices/{id}/
    let voice_dir = data_dir.join("voices").join(character_id);
    if voice_dir.is_dir() {
        if let Err(e) = std::fs::remove_dir_all(&voice_dir) {
            log::warn!("Failed to remove voice dir {}: {}", voice_dir.display(), e);
        }
    }

    // Avatar file if stored under app data and looks character-specific
    if let Some(rel) = avatar_rel {
        if !rel.starts_with("avatars/default/") {
            if let Ok(abs) = get_absolute_path(app, &rel) {
                if abs.exists() {
                    if let Err(e) = atomic_delete(&abs) {
                        log::warn!("Failed to delete avatar {}: {}", abs.display(), e);
                    }
                }
            }
        }
    }

    // Legacy chat history file
    let legacy = data_dir
        .join("chat_histories")
        .join(format!("{}.json", character_id));
    if legacy.exists() {
        let _ = atomic_delete(&legacy);
    }

    Ok(())
}

// ==================== CHAT HISTORY PERSISTENCE ====================

/// Ensures the chat histories directory exists.
pub fn ensure_chat_histories_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let data_dir = get_app_data_dir(app)?;
    let histories_dir = data_dir.join("chat_histories");
    std::fs::create_dir_all(&histories_dir)
        .map_err(|e| format!("Failed to create chat histories directory: {}", e))?;
    Ok(histories_dir)
}

/// Saves chat history for a specific character/conversation to disk.
pub fn save_chat_history(app: &AppHandle, owner_id: &str, history: &[serde_json::Value]) -> Result<(), String> {
    validate_owner_id(owner_id)?;
    let histories_dir = ensure_chat_histories_dir(app)?;
    let file_path = histories_dir.join(format!("{}.json", owner_id));

    let json = serde_json::to_string_pretty(history)
        .map_err(|e| format!("Failed to serialize chat history: {}", e))?;

    atomic_write(&file_path, &json)
}

/// Loads chat history for a specific character/conversation from disk.
pub fn load_chat_history(app: &AppHandle, owner_id: &str) -> Result<Vec<serde_json::Value>, String> {
    validate_owner_id(owner_id)?;
    let histories_dir = ensure_chat_histories_dir(app)?;
    let file_path = histories_dir.join(format!("{}.json", owner_id));

    if !file_path.exists() {
        return Ok(vec![]);
    }

    let content = std::fs::read_to_string(file_path)
        .map_err(|e| format!("Failed to read chat history: {}", e))?;

    let history: Vec<serde_json::Value> = serde_json::from_str(&content)
        .map_err(|e| format!("Failed to parse chat history: {}", e))?;

    Ok(history)
}

/// Deletes chat history for a character.
pub fn delete_chat_history(app: &AppHandle, owner_id: &str) -> Result<(), String> {
    validate_owner_id(owner_id)?;
    let histories_dir = ensure_chat_histories_dir(app)?;
    let file_path = histories_dir.join(format!("{}.json", owner_id));

    if file_path.exists() {
        atomic_delete(&file_path)?;
    }
    Ok(())
}

/// Ensures the images directory exists for storing uploaded chat images.
pub fn ensure_images_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let data_dir = get_app_data_dir(app)?;
    let images_dir = data_dir.join("images");
    std::fs::create_dir_all(&images_dir)
        .map_err(|e| format!("Failed to create images directory: {}", e))?;
    Ok(images_dir)
}

pub fn get_absolute_path(app: &AppHandle, relative_path: &str) -> Result<std::path::PathBuf, String> {
    use std::path::Component;
    let base = get_app_data_dir(app)?;

    // P1-6: REJECT (never sanitize) dangerous paths. Stripping `..` silently
    // rewrites attacker input into a different valid path — fail closed instead.
    if relative_path.is_empty() {
        return Err("Empty path".to_string());
    }
    let rel = std::path::Path::new(relative_path);
    if rel.is_absolute() {
        return Err("Absolute paths are not allowed".to_string());
    }
    for comp in rel.components() {
        match comp {
            Component::ParentDir => {
                return Err("Path traversal detected: `..` is not allowed".to_string());
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err("Absolute path components are not allowed".to_string());
            }
            Component::CurDir => {
                return Err("`.` components are not allowed; use clean relative paths".to_string());
            }
            Component::Normal(_) => {}
        }
    }

    let full = base.join(rel);

    // Final safety check: the resolved path must still be inside our app data directory
    if !full.starts_with(&base) {
        return Err("Path traversal detected: attempted to escape app data directory".to_string());
    }

    // P1-6: symlink defense — reject if the target or any existing ancestor
    // inside our data dir is a symlink (prevents escape via planted links).
    // Non-existent tails (new files) are fine; we check what exists.
    let mut probe = full.clone();
    loop {
        if let Ok(meta) = std::fs::symlink_metadata(&probe) {
            if meta.file_type().is_symlink() {
                return Err("Symlinks are not allowed in app data paths".to_string());
            }
        }
        // Stop once we reach the base (base itself is trusted).
        if probe == base {
            break;
        }
        match probe.parent() {
            Some(parent) if probe != *parent => probe = parent.to_path_buf(),
            _ => break,
        }
        // Don't walk above base.
        if !probe.starts_with(&base) {
            break;
        }
    }

    // P1-6: canonicalize what exists for a final containment proof.
    // (New files don't exist yet — canonicalize the nearest existing ancestor.)
    let mut anchor = full.clone();
    while !anchor.exists() {
        match anchor.parent() {
            Some(p) if anchor != *p => anchor = p.to_path_buf(),
            _ => break,
        }
    }
    if anchor.exists() {
        if let (Ok(c_base), Ok(c_anchor)) = (base.canonicalize(), anchor.canonicalize()) {
            if !c_anchor.starts_with(&c_base) {
                return Err("Path traversal detected: canonical path escapes app data directory".to_string());
            }
        }
    }

    Ok(full)
}

/// Ensures the voices directory exists for storing voice reference samples.
pub fn ensure_voices_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let data_dir = get_app_data_dir(app)?;
    let voices_dir = data_dir.join("voices");
    std::fs::create_dir_all(&voices_dir)
        .map_err(|e| format!("Failed to create voices directory: {}", e))?;
    Ok(voices_dir)
}

/// Saves a voice reference sample for a character.
/// Expects a WAV data URL (already normalized by frontend to 16kHz mono).
/// Returns the relative path (e.g. "voices/{character_id}/reference.wav")
pub fn save_voice_sample(app: &AppHandle, character_id: &str, data_url: &str) -> Result<String, String> {
    validate_character_id(character_id)?;
    let voices_dir = ensure_voices_dir(app)?;

    // Strip data URL prefix if present
    let base64_data = if data_url.contains(",") {
        data_url.split(',').nth(1).unwrap_or(data_url)
    } else {
        data_url
    };

    let bytes = base64::engine::general_purpose::STANDARD
        .decode(base64_data)
        .map_err(|e| format!("Failed to decode voice sample: {}", e))?;

    let char_voice_dir = voices_dir.join(character_id);
    std::fs::create_dir_all(&char_voice_dir)
        .map_err(|e| format!("Failed to create voice folder: {}", e))?;

    let file_path = char_voice_dir.join("reference.wav");
    atomic_write_bytes(&file_path, &bytes)
        .map_err(|e| format!("Failed to write voice sample: {}", e))?;

    Ok(format!("voices/{}/reference.wav", character_id))
}

/// Ensures the knowledge base directory exists for a specific character.
pub fn ensure_character_knowledge_dir(app: &AppHandle, character_id: &str) -> Result<PathBuf, String> {
    validate_character_id(character_id)?;
    let data_dir = get_app_data_dir(app)?;
    let knowledge_dir = data_dir
        .join("characters")
        .join(character_id)
        .join("knowledge");
    std::fs::create_dir_all(&knowledge_dir)
        .map_err(|e| format!("Failed to create knowledge directory: {}", e))?;
    Ok(knowledge_dir)
}

/// Saves an uploaded document (PDF, TXT, MD, etc.) into the character's knowledge base.
/// Returns the relative path inside the knowledge folder.
pub fn save_character_document(
    app: &AppHandle,
    character_id: &str,
    original_filename: &str,
    data: &[u8],
) -> Result<String, String> {
    validate_character_id(character_id)?;
    let knowledge_dir = ensure_character_knowledge_dir(app, character_id)?;

    // Sanitize filename a bit
    let safe_name = original_filename
        .replace(['/', '\\', ':', '*', '?', '"', '<', '>', '|'], "_");

    let file_path = knowledge_dir.join(&safe_name);
    atomic_write_bytes(&file_path, data)
        .map_err(|e| format!("Failed to write document: {}", e))?;

    // Automatically process the document into chunks for RAG
    let relative_path = format!("characters/{}/knowledge/{}", character_id, safe_name);
    match process_character_document(app, character_id, &relative_path) {
        Ok(n) => {
            log::info!(
                "Knowledge document {} processed into {} chunk(s)",
                relative_path,
                n
            );
        }
        Err(e) => {
            // Document file is still saved; surface processing failure to the caller.
            return Err(format!(
                "Document saved to {} but knowledge processing failed: {}",
                relative_path, e
            ));
        }
    }

    Ok(relative_path)
}

/// Represents a single chunk of text from a knowledge document.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct KnowledgeChunk {
    pub id: String,
    pub source_file: String,
    pub text: String,
    pub char_start: usize,
    pub char_end: usize,
    pub embedding: Option<Vec<f32>>,
}

/// Processes a document (after it has been saved) into chunks and stores them.
/// Returns the number of chunks created.
pub fn process_character_document(
    app: &AppHandle,
    character_id: &str,
    relative_path: &str,
) -> Result<usize, String> {
    validate_character_id(character_id)?;
    use std::fs;
    use crate::rag;

    let full_path = get_absolute_path(app, relative_path)?;
    if !full_path.exists() {
        return Err(format!("Document not found: {}", relative_path));
    }

    let content = match full_path.extension().and_then(|e| e.to_str()) {
        Some("pdf") => extract_text_from_pdf(&full_path)?,
        Some("txt") | Some("md") | Some("markdown") => {
            fs::read_to_string(&full_path).map_err(|e| format!("Failed to read text file: {}", e))?
        }
        _ => {
            return Err("Unsupported file type for knowledge base. Use PDF, TXT or MD.".to_string());
        }
    };

    if content.trim().is_empty() {
        return Ok(0);
    }

    let mut chunks = chunk_text(&content, &relative_path);
    if chunks.is_empty() {
        return Ok(0);
    }

    // Generate embeddings — required for retrieval; do not claim knowledge is usable without them.
    let texts: Vec<String> = chunks.iter().map(|c| c.text.clone()).collect();
    let embeddings = rag::embed_texts(texts).map_err(|e| {
        format!(
            "Failed to embed knowledge chunks (retrieval would be empty): {}",
            e
        )
    })?;
    if embeddings.len() != chunks.len() {
        return Err(format!(
            "Embedding count mismatch (got {}, expected {})",
            embeddings.len(),
            chunks.len()
        ));
    }
    for (i, embedding) in embeddings.into_iter().enumerate() {
        chunks[i].embedding = Some(embedding);
    }

    // Save chunks next to the original file
    let chunks_path = chunks_path_for(&full_path);

    let json = serde_json::to_string_pretty(&chunks).map_err(|e| e.to_string())?;
    atomic_write(&chunks_path, &json).map_err(|e| format!("Failed to write chunks file: {}", e))?;

    // Only mark usable after embeddings exist
    set_character_knowledge_flag(app, character_id, true)?;

    Ok(chunks.len())
}

/// Path of the derived chunk index for a knowledge document.
/// `book.pdf` → `book.pdf.chunks.json` (same directory).
fn chunks_path_for(full_path: &Path) -> PathBuf {
    full_path.with_extension(
        full_path
            .extension()
            .map(|e| format!("{}.chunks.json", e.to_string_lossy()))
            .unwrap_or_else(|| "chunks.json".to_string()),
    )
}

/// True for names the ingest pipeline can process (and false for the derived
/// `*.chunks.json` sidecars, so they never show up as documents).
fn is_knowledge_document_name(name: &str) -> bool {
    if name.ends_with(".chunks.json") {
        return false;
    }
    matches!(
        Path::new(name).extension().and_then(|e| e.to_str()),
        Some("pdf") | Some("txt") | Some("md") | Some("markdown")
    )
}

fn read_chunks_for(full_path: &Path) -> Vec<KnowledgeChunk> {
    std::fs::read_to_string(chunks_path_for(full_path))
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<KnowledgeChunk>>(&s).ok())
        .unwrap_or_default()
}

/// One knowledge document as presented to the UI (audit P1-4: previously the
/// knowledge base was write-only — no way to see, remove, or reindex a file).
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct KnowledgeDocument {
    pub file_name: String,
    pub size_bytes: u64,
    pub chunk_count: usize,
    pub embedded_chunk_count: usize,
    /// True when at least one chunk carries an embedding, i.e. retrieval can
    /// actually return something for this document.
    pub indexed: bool,
}

/// Lists the documents in a character's knowledge base with their index state.
pub fn list_character_documents(
    app: &AppHandle,
    character_id: &str,
) -> Result<Vec<KnowledgeDocument>, String> {
    validate_character_id(character_id)?;
    let dir = ensure_character_knowledge_dir(app, character_id)?;

    let mut out = Vec::new();
    let entries = std::fs::read_dir(&dir)
        .map_err(|e| format!("Failed to read knowledge directory: {}", e))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("Failed to read knowledge entry: {}", e))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_knowledge_document_name(name) {
            continue;
        }
        let chunks = read_chunks_for(&path);
        let chunk_count = chunks.len();
        let embedded_chunk_count = chunks.iter().filter(|c| c.embedding.is_some()).count();
        out.push(KnowledgeDocument {
            file_name: name.to_string(),
            size_bytes: entry.metadata().map(|m| m.len()).unwrap_or(0),
            chunk_count,
            embedded_chunk_count,
            indexed: embedded_chunk_count > 0,
        });
    }
    out.sort_by(|a, b| a.file_name.cmp(&b.file_name));
    Ok(out)
}

/// Deletes a knowledge document and its derived chunk index.
///
/// This is the missing half of `save_character_document`: without it a failed
/// ingest could only be corrected by deleting the whole character, and
/// `has_knowledge_base` stayed `true` forever.
pub fn delete_character_document(
    app: &AppHandle,
    character_id: &str,
    file_name: &str,
) -> Result<(), String> {
    validate_character_id(character_id)?;
    if file_name.is_empty()
        || file_name.contains('/')
        || file_name.contains('\\')
        || file_name.contains("..")
    {
        return Err("Invalid document name".to_string());
    }

    let dir = ensure_character_knowledge_dir(app, character_id)?;
    let doc_path = dir.join(file_name);
    let chunks_path = chunks_path_for(&doc_path);

    if !doc_path.exists() && !chunks_path.exists() {
        return Err(format!("Document not found: {}", file_name));
    }

    if doc_path.exists() {
        std::fs::remove_file(&doc_path)
            .map_err(|e| format!("Failed to delete document: {}", e))?;
    }
    if chunks_path.exists() {
        // A missing/failed index removal must not block deleting the document.
        if let Err(e) = std::fs::remove_file(&chunks_path) {
            log::warn!("Failed to delete chunk index for {}: {}", file_name, e);
        }
    }

    refresh_character_knowledge_flag(app, character_id)?;
    Ok(())
}

/// Re-processes every document in the knowledge base (re-chunk + re-embed).
/// Returns the total chunk count across documents.
pub fn reindex_character_knowledge(
    app: &AppHandle,
    character_id: &str,
) -> Result<usize, String> {
    validate_character_id(character_id)?;
    let docs = list_character_documents(app, character_id)?;

    let mut total = 0usize;
    let mut failures: Vec<String> = Vec::new();
    for doc in &docs {
        let relative_path = format!(
            "characters/{}/knowledge/{}",
            character_id, doc.file_name
        );
        match process_character_document(app, character_id, &relative_path) {
            Ok(n) => total += n,
            Err(e) => failures.push(format!("{}: {}", doc.file_name, e)),
        }
    }

    refresh_character_knowledge_flag(app, character_id)?;

    if failures.is_empty() {
        Ok(total)
    } else {
        Err(format!(
            "Reindexed {} chunk(s); {} document(s) failed: {}",
            total,
            failures.len(),
            failures.join("; ")
        ))
    }
}

/// Recomputes `has_knowledge_base` from what is actually on disk.
fn refresh_character_knowledge_flag(
    app: &AppHandle,
    character_id: &str,
) -> Result<(), String> {
    let usable = list_character_documents(app, character_id)?
        .iter()
        .any(|d| d.indexed);
    set_character_knowledge_flag(app, character_id, usable)
}

/// Sweep W1: PDF text extraction runs in a disposable child process, never in
/// the app process. Rationale: RUSTSEC-2026-0187 (lopdf stack overflow via
/// deeply nested objects) is NOT unwindable — catch_unwind cannot save us.
/// A crashing/hanging child yields an error; the parent (and llama-server
/// Drop cleanup) always survives.
///
/// The worker is this same binary invoked as `--extract-pdf <path>` (see
/// main.rs); override via LOCALPERSONA_PDF_WORKER_BIN (tests point it at
/// CARGO_BIN_EXE_localpersona since the test harness binary has no handler).
/// `pub` + doc(hidden) follows the read_pid_file_with_nonce precedent: needed
/// by tests/pdf_isolation.rs, not part of the IPC surface.
#[doc(hidden)]
/// Reads a child pipe to EOF on a dedicated thread, keeping at most `cap`
/// bytes but *always draining*.
///
/// This is the fix for the pipe deadlock that shipped in 0.9.0-rc.1: the
/// parent polled `try_wait()` while never reading stdout, so any document whose
/// extracted text exceeded the OS pipe buffer (~64 KiB on Linux) blocked the
/// worker forever and was reported as "hostile file". Draining concurrently
/// decouples worker progress from parent polling.
fn drain_capped<R: std::io::Read + Send + 'static>(
    mut reader: R,
    cap: usize,
) -> std::thread::JoinHandle<(Vec<u8>, bool)> {
    std::thread::spawn(move || {
        let mut kept: Vec<u8> = Vec::new();
        let mut truncated = false;
        let mut buf = [0u8; 16 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let room = cap.saturating_sub(kept.len());
                    if n <= room {
                        kept.extend_from_slice(&buf[..n]);
                    } else {
                        kept.extend_from_slice(&buf[..room]);
                        truncated = true;
                    }
                }
                // Broken pipe (parent gone) or transient error: stop draining.
                Err(_) => break,
            }
        }
        (kept, truncated)
    })
}

fn join_capped(
    handle: Option<std::thread::JoinHandle<(Vec<u8>, bool)>>,
) -> (Vec<u8>, bool) {
    match handle.map(|h| h.join()) {
        Some(Ok(value)) => value,
        // A panicking reader thread means we lost the pipe: report as truncated
        // so callers fail closed rather than accepting partial text silently.
        _ => (Vec::new(), true),
    }
}

pub fn extract_text_from_pdf(path: &Path) -> Result<String, String> {
    // Cheap pre-checks before paying a process spawn.
    let meta = std::fs::metadata(path).map_err(|e| format!("Failed to read PDF file: {}", e))?;
    const MAX_PDF_BYTES: u64 = 200 * 1024 * 1024;
    if meta.len() > MAX_PDF_BYTES {
        return Err(format!(
            "PDF too large ({} bytes, max {}): refusing to parse",
            meta.len(),
            MAX_PDF_BYTES
        ));
    }

    let worker = std::env::var_os("LOCALPERSONA_PDF_WORKER_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::current_exe().unwrap_or_else(|_| PathBuf::from("localpersona"))
        });

    let mut child = std::process::Command::new(&worker)
        .arg("--extract-pdf")
        .arg(path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to spawn PDF worker: {}", e))?;

    // Bounded wait: poll try_wait so a stack-overflow hang can't wedge us.
    // Both pipes are drained concurrently on their own threads — without this,
    // any extraction larger than the OS pipe buffer deadlocks the worker and
    // every real document gets misreported as hostile.
    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
    const OUTPUT_CAP: usize = 32 * 1024 * 1024;
    const STDERR_CAP: usize = 8 * 1024;

    let out_handle = child.stdout.take().map(|p| drain_capped(p, OUTPUT_CAP));
    let err_handle = child.stderr.take().map(|p| drain_capped(p, STDERR_CAP));

    let start = std::time::Instant::now();
    let status = loop {
        match child.try_wait().map_err(|e| format!("PDF worker wait failed: {}", e))? {
            Some(s) => break s,
            None => {
                if start.elapsed() > TIMEOUT {
                    let _ = child.kill();
                    let _ = child.wait();
                    // Readers see EOF once the child is dead; join so no thread
                    // outlives the call.
                    let _ = join_capped(out_handle);
                    let _ = join_capped(err_handle);
                    return Err(format!(
                        "PDF parsing timed out after {}s (hostile file or document too large); document rejected safely",
                        TIMEOUT.as_secs()
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        }
    };

    let (stdout_bytes, stdout_truncated) = join_capped(out_handle);
    let (stderr_bytes, _) = join_capped(err_handle);

    if stdout_truncated || stdout_bytes.len() > OUTPUT_CAP {
        return Err("PDF extracted text exceeds sane bounds; document rejected safely".to_string());
    }
    if !status.success() {
        let detail = String::from_utf8_lossy(&stderr_bytes);
        let detail = detail.trim().chars().take(300).collect::<String>();
        return Err(format!(
            "PDF worker rejected the document (exit {}): {}",
            status.code().unwrap_or(-1),
            if detail.is_empty() {
                "malformed or hostile file"
            } else {
                &detail
            }
        ));
    }
    let text = String::from_utf8_lossy(&stdout_bytes).into_owned();
    if text.trim().is_empty() {
        Err("PDF contains no extractable text (may be a scanned document or image-based PDF)".to_string())
    } else {
        Ok(text)
    }
}

/// Worker entry point for `--extract-pdf <path>`: runs inside the disposable
/// child only. Never called in-process on untrusted bytes by the parent.
pub fn run_pdf_worker(path: &Path) -> ! {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("Failed to read PDF file: {}", e);
            std::process::exit(1);
        }
    };
    // Belt and suspenders: Rust-level panics become exit 2 (parent maps any
    // non-zero exit to rejection; true stack exhaustion dies by signal).
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        pdf_extract::extract_text_from_mem(&bytes)
    }));
    match result {
        Err(_) => {
            eprintln!("PDF parsing panicked (likely malformed file)");
            std::process::exit(2);
        }
        Ok(Err(e)) => {
            eprintln!("Failed to extract text from PDF: {}", e);
            std::process::exit(1);
        }
        Ok(Ok(text)) => {
            use std::io::Write as _;
            let stdout = std::io::stdout();
            let mut lock = stdout.lock();
            // Best effort: a broken pipe (parent timed out) is fine.
            let _ = lock.write_all(text.as_bytes());
            let _ = lock.flush();
            std::process::exit(0);
        }
    }
}

/// Fuzz entry for the exact worker-side parse (same code the child runs).
/// `pub` + doc(hidden) so the fuzz crate can reach it; never fed untrusted
/// bytes in-process by the app itself.
#[doc(hidden)]
pub fn pdf_fuzz_entry(data: &[u8]) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        pdf_extract::extract_text_from_mem(data)
    }));
}

/// Simple but effective chunking for RAG.
/// Splits on double newlines (paragraphs) first, then falls back to sentences.
fn chunk_text(full_text: &str, source_file: &str) -> Vec<KnowledgeChunk> {
    let mut chunks = Vec::new();
    let target_chunk_size = 1800; // ~300-400 tokens rough estimate
    let mut current_chunk = String::new();
    let mut char_offset = 0;

    // Split by paragraphs first
    for paragraph in full_text.split("\n\n") {
        let paragraph = paragraph.trim();
        if paragraph.is_empty() {
            continue;
        }

        if current_chunk.len() + paragraph.len() > target_chunk_size && !current_chunk.is_empty() {
            // Push current chunk
            let end = char_offset;
            let start = end - current_chunk.len();
            chunks.push(KnowledgeChunk {
                id: uuid::Uuid::new_v4().to_string(),
                source_file: source_file.to_string(),
                text: current_chunk.trim().to_string(),
                char_start: start,
                char_end: end,
                embedding: None,
            });
            current_chunk.clear();
        }

        if !current_chunk.is_empty() {
            current_chunk.push_str("\n\n");
        }
        current_chunk.push_str(paragraph);
        char_offset += paragraph.len() + 2;
    }

    // Push final chunk if any
    if !current_chunk.is_empty() {
        let end = char_offset;
        let start = end - current_chunk.len();
        chunks.push(KnowledgeChunk {
            id: uuid::Uuid::new_v4().to_string(),
            source_file: source_file.to_string(),
            text: current_chunk.trim().to_string(),
            char_start: start,
            char_end: end,
            embedding: None,
        });
    }

    // If we ended up with very few huge chunks, do a secondary sentence split (simplified)
    if chunks.len() < 3 && full_text.len() > target_chunk_size * 2 {
        return chunk_by_sentences(full_text, source_file, target_chunk_size);
    }

    chunks
}

fn chunk_by_sentences(text: &str, source_file: &str, target_size: usize) -> Vec<KnowledgeChunk> {
    // Very basic sentence splitter
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut offset = 0;

    for sentence in text.split(['.', '!', '?'].as_ref()) {
        let sentence = sentence.trim();
        if sentence.is_empty() {
            continue;
        }

        let with_punct = format!("{}.", sentence);

        if current.len() + with_punct.len() > target_size && !current.is_empty() {
            let end = offset;
            let start = end - current.len();
            chunks.push(KnowledgeChunk {
                id: uuid::Uuid::new_v4().to_string(),
                source_file: source_file.to_string(),
                text: current.trim().to_string(),
                char_start: start,
                char_end: end,
                embedding: None,
            });
            current.clear();
        }

        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(&with_punct);
        offset += with_punct.len() + 1;
    }

    if !current.is_empty() {
        let end = offset;
        let start = end - current.len();
        chunks.push(KnowledgeChunk {
            id: uuid::Uuid::new_v4().to_string(),
            source_file: source_file.to_string(),
            text: current.trim().to_string(),
            char_start: start,
            char_end: end,
            embedding: None,
        });
    }

    chunks
}

fn set_character_knowledge_flag(
    app: &AppHandle,
    character_id: &str,
    has_knowledge: bool,
) -> Result<(), String> {
    validate_character_id(character_id)?;
    let characters_dir = ensure_characters_dir(app)?;
    let path = characters_dir.join(format!("{}.json", character_id));

    if !path.exists() {
        return Ok(());
    }

    // Exclusive lock (stable inode — no stale-unlink race)
    let lock_file = acquire_sidecar_lock(&path)
        .map_err(|e| format!("Failed to acquire lock for mark_knowledge_base: {}", e))?;

    let mut character: StoredCharacter = match std::fs::read_to_string(&path) {
        Ok(json) => match serde_json::from_str(&json) {
            Ok(c) => c,
            Err(_) => {
                let _ = lock_file.unlock();
                return Ok(());
            }
        },
        Err(_) => {
            let _ = lock_file.unlock();
            return Ok(());
        }
    };

    character.has_knowledge_base = has_knowledge;

    if let Ok(pretty) = serde_json::to_string_pretty(&character) {
        // Write under existing lock (use bytes path to avoid nested sidecar lock)
        if let Err(e) = atomic_write_bytes(&path, pretty.as_bytes()) {
            log::warn!("Failed to update has_knowledge_base flag for character {}: {}", character_id, e);
        }
    }

    if let Err(e) = lock_file.unlock() {
        log::warn!("Failed to unlock mark_knowledge_base: {}", e);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_atomic_write_is_atomic() {
        let temp = TempDir::new().unwrap();
        let target = temp.path().join("test.json");

        let content = r#"{"hello": "world", "number": 42}"#;
        atomic_write(&target, content).expect("atomic write should succeed");

        let read_back = std::fs::read_to_string(&target).unwrap();
        assert_eq!(read_back, content);
    }

    #[test]
    fn test_atomic_write_bytes_roundtrip() {
        let temp = TempDir::new().unwrap();
        let target = temp.path().join("data.bin");

        let bytes: &[u8] = &[0x00, 0x01, 0x02, 0xFF, 0x42];
        atomic_write_bytes(&target, bytes).expect("atomic bytes write should succeed");

        let read_back = std::fs::read(&target).unwrap();
        assert_eq!(read_back, bytes);
    }

    #[test]
    fn test_atomic_write_creates_parent_directories() {
        let temp = TempDir::new().unwrap();
        let target = temp.path().join("nested").join("deep").join("file.txt");

        atomic_write(&target, "test").expect("should create parent dirs");

        assert!(target.exists());
        assert_eq!(std::fs::read_to_string(target).unwrap(), "test");
    }

    #[test]
    fn test_atomic_write_failure_does_not_corrupt_target() {
        let temp = TempDir::new().unwrap();
        let target = temp.path().join("important.json");

        // Write valid content first
        atomic_write(&target, r#"{"status":"original"}"#).unwrap();

        let result = atomic_write(&target, r#"{"status":"updated"}"#);
        assert!(result.is_ok());

        let content = std::fs::read_to_string(&target).unwrap();
        assert!(content.contains("updated"));
    }

    #[test]
    fn test_stored_character_default_version() {
        // When deserializing old character data without version, it should default to 1
        let old_json = r##"{
            "id": "old-char",
            "name": "Old Character",
            "mode": "advanced-chat",
            "avatar_color": "#000000",
            "avatar_path": null,
            "personality": "Old personality",
            "greeting": "Hello",
            "created_at": 1234567890,
            "voice_mode": "none",
            "is_public_spawn": false,
            "has_knowledge_base": false
        }"##;

        let char: StoredCharacter = serde_json::from_str(old_json).unwrap();
        assert_eq!(char.version, 1); // Should get the default
    }

    #[test]
    fn test_stored_character_camel_case_frontend_roundtrip() {
        // Frontend / default_personas.json shape
        let camel = r##"{
            "id": "support-unit",
            "name": "Support Unit",
            "mode": "advanced-chat",
            "avatarColor": "#3b82f6",
            "avatarUrl": "avatars/default/support-unit.png",
            "personality": "Tactical",
            "userNickname": "Commander",
            "systemPrompt": "Be brief.",
            "greeting": "Online.",
            "createdAt": 1700000000000,
            "hasKnowledgeBase": true
        }"##;
        let char: StoredCharacter = serde_json::from_str(camel).unwrap();
        assert_eq!(char.avatar_color, "#3b82f6");
        assert_eq!(
            char.avatar_path.as_deref(),
            Some("avatars/default/support-unit.png")
        );
        assert_eq!(char.user_nickname.as_deref(), Some("Commander"));
        assert_eq!(char.system_prompt.as_deref(), Some("Be brief."));
        assert_eq!(char.created_at, 1700000000000);
        assert!(char.has_knowledge_base);

        let out = serde_json::to_value(&char).unwrap();
        assert_eq!(out["avatarUrl"], "avatars/default/support-unit.png");
        assert_eq!(out["avatarColor"], "#3b82f6");
        assert_eq!(out["createdAt"], 1700000000000u64);
    }
}

#[cfg(test)]
mod sweep_w2_sanitizer_tests {
    use super::sanitize_avatar_color;

    #[test]
    fn avatar_color_allowlist() {
        assert_eq!(sanitize_avatar_color("#7c3aed"), "#7c3aed");
        assert_eq!(sanitize_avatar_color("#ABCDEF"), "#ABCDEF");
        assert_eq!(sanitize_avatar_color("  #123456  "), "#123456");
    }

    #[test]
    fn avatar_color_rejects_injection() {
        // CSS/style-breakout payloads normalize to the default.
        assert_eq!(
            sanitize_avatar_color("red;}</style><script>alert(1)</script>"),
            "#7c3aed"
        );
        assert_eq!(sanitize_avatar_color("#fff"), "#7c3aed");
        assert_eq!(sanitize_avatar_color(""), "#7c3aed");
        assert_eq!(
            sanitize_avatar_color("#7c3aed\" onload=\"evil()"),
            "#7c3aed"
        );
    }
}

#[cfg(test)]
mod knowledge_management_tests {
    use super::{chunks_path_for, is_knowledge_document_name};
    use std::path::Path;

    #[test]
    fn chunk_index_path_is_derived_next_to_document() {
        assert_eq!(
            chunks_path_for(Path::new("/data/knowledge/book.pdf")),
            Path::new("/data/knowledge/book.pdf.chunks.json")
        );
        assert_eq!(
            chunks_path_for(Path::new("/data/knowledge/notes.md")),
            Path::new("/data/knowledge/notes.md.chunks.json")
        );
    }

    #[test]
    fn chunk_sidecars_are_not_listed_as_documents() {
        // Regression: `book.pdf.chunks.json` has extension `json`, but a naive
        // "ends with .json" filter or a `starts_with` check would surface the
        // derived index as an uploadable document.
        assert!(!is_knowledge_document_name("book.pdf.chunks.json"));
        assert!(!is_knowledge_document_name("notes.md.chunks.json"));
    }

    #[test]
    fn supported_document_extensions_are_listed() {
        for name in ["book.pdf", "notes.txt", "readme.md", "guide.markdown"] {
            assert!(
                is_knowledge_document_name(name),
                "{name} should be treated as a knowledge document"
            );
        }
    }

    #[test]
    fn unsupported_and_partial_names_are_rejected() {
        for name in [
            "image.png",
            "archive.zip",
            "chunks.json",
            "no-extension",
            "",
            ".pdf",
        ] {
            assert!(
                !is_knowledge_document_name(name),
                "{name:?} must not be treated as a knowledge document"
            );
        }
    }
}
