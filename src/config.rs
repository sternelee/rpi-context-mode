//! Paths, project scoping and local filesystem safety policy.

use crate::util::{path_contains_root, sha256_hex};
use serde_json::Value;
use std::fs;
use std::path::{Component, Path, PathBuf};

pub const DEFAULT_MAX_INDEX_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub const DEFAULT_MAX_INDEX_TOTAL_BYTES: u64 = 16 * 1024 * 1024;
pub const DEFAULT_MAX_INDEX_FILES: usize = 200;
pub const DEFAULT_MAX_INDEX_DEPTH: usize = 5;

pub const DEFAULT_IGNORED_DIRS: &[&str] = &[
    "node_modules",
    ".git",
    "dist",
    "build",
    ".next",
    "coverage",
    ".venv",
    "__pycache__",
    ".DS_Store",
    "target",
];

pub const DEFAULT_INDEX_EXTENSIONS: &[&str] = &[
    ".md", ".mdx", ".txt", ".json", ".yaml", ".yml", ".ts", ".tsx", ".js", ".jsx", ".py", ".rs",
    ".go", ".sh",
];

/// Sensitive file names / suffixes that are never read by index/execute_file
/// unless the caller explicitly enables `RPI_CONTEXT_MODE_ALLOW_SENSITIVE=1`.
const SENSITIVE_BASENAMES: &[&str] = &[
    ".env",
    ".git-credentials",
    ".netrc",
    ".npmrc",
    ".pypirc",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    "credentials",
    "credentials.json",
    "secrets.json",
];

const SENSITIVE_COMPONENTS: &[&str] = &[".ssh", ".aws", ".gnupg", ".kube", ".docker"];

pub fn state_dir() -> PathBuf {
    if let Some(value) = std::env::var_os("RPI_CONTEXT_MODE_DIR") {
        if !value.is_empty() {
            return PathBuf::from(value);
        }
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    home.join(".rpi").join("context-mode")
}

pub fn project_root(params: &Value) -> PathBuf {
    if let Some(cwd) = params
        .get(rpi_plugin_sdk::HOST_CONTEXT_KEY)
        .and_then(|context| context.get("cwd"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
    {
        return PathBuf::from(cwd);
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

pub fn canonical_project_root(root: &Path) -> PathBuf {
    fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
}

pub fn store_path(root: &Path) -> PathBuf {
    if let Some(value) = std::env::var_os("RPI_CONTEXT_MODE_DB") {
        if !value.is_empty() {
            return PathBuf::from(value);
        }
    }
    let canonical = canonical_project_root(root);
    let key = sha256_hex(&canonical.to_string_lossy());
    state_dir()
        .join("projects")
        .join(format!("{}.db", &key[..16]))
}

pub fn ensure_parent(path: &Path) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() || parent.exists() {
        return Ok(());
    }
    fs::create_dir_all(parent)
        .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

pub fn allow_sensitive_paths() -> bool {
    matches!(
        std::env::var("RPI_CONTEXT_MODE_ALLOW_SENSITIVE").as_deref(),
        Ok("1") | Ok("true") | Ok("yes")
    )
}

/// Built-in sensitive-path policy. Returns a human-readable reason when denied.
pub fn sensitive_path_reason(path: &Path) -> Option<String> {
    if allow_sensitive_paths() {
        return None;
    }
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    let lower = name.to_ascii_lowercase();
    if name == ".env"
        || lower.starts_with(".env.")
        || lower.ends_with(".pem")
        || lower.ends_with(".key")
    {
        return Some(format!("path matches sensitive file pattern `{name}`"));
    }
    if SENSITIVE_BASENAMES.iter().any(|item| lower == *item) {
        return Some(format!("path matches sensitive file name `{name}`"));
    }
    for component in path.components() {
        if let Component::Normal(part) = component {
            let part = part.to_string_lossy();
            if SENSITIVE_COMPONENTS
                .iter()
                .any(|item| *item == part.as_ref())
            {
                return Some(format!("path is inside sensitive directory `{part}`"));
            }
        }
    }
    None
}

/// Resolve a user path against the project root. Absolute paths win.
pub fn resolve_path(root: &Path, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

/// Resolve and verify that a path stays inside the project root. Symlinks are
/// canonicalized best-effort so a workspace-local symlink cannot escape.
pub fn resolve_project_contained(root: &Path, raw: &str) -> Result<PathBuf, String> {
    if raw.trim().is_empty() {
        return Err("path must not be empty".into());
    }
    if raw.len() > 4096 {
        return Err("path is too long (max 4096 bytes)".into());
    }
    let candidate = resolve_path(root, raw);
    let lexical = normalize_lexical(&candidate);
    let root_lexical = normalize_lexical(root);
    if !path_contains_root(&root_lexical, &lexical) {
        return Err(format!(
            "file access blocked: `{raw}` resolves outside the project root ({})",
            root.display()
        ));
    }
    let canonical_root = fs::canonicalize(root).unwrap_or(root_lexical);
    let canonical = match fs::canonicalize(&lexical) {
        Ok(path) => Ok(path),
        Err(error) => match (lexical.parent(), lexical.file_name()) {
            (Some(parent), Some(name)) => fs::canonicalize(parent).map(|parent| parent.join(name)),
            _ => Err(error),
        },
    };
    if let Ok(canonical) = canonical {
        if !path_contains_root(&canonical_root, &canonical) {
            return Err(format!(
                "file access blocked: `{raw}` escapes the project root through a symlink"
            ));
        }
    }
    Ok(lexical)
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub fn check_index_path(path: &Path, root: &Path) -> Result<(), String> {
    if let Some(reason) = sensitive_path_reason(path) {
        return Err(format!(
            "file access blocked by security policy: {} ({reason})",
            path.display()
        ));
    }
    if path.exists() {
        if let Ok(canonical) = fs::canonicalize(path) {
            if let Some(reason) = sensitive_path_reason(&canonical) {
                return Err(format!(
                    "file access blocked by security policy: {} -> {} ({reason})",
                    path.display(),
                    canonical.display()
                ));
            }
            if path != canonical && path.is_symlink() && !path_contains_root(root, &canonical) {
                // Indexing may read absolute files, but a symlink escape to a
                // sensitive target is still checked above.
                let _ = root;
            }
        }
    }
    Ok(())
}

/// Guardrail for obviously destructive shell commands. This is deliberately
/// token/segment based (not substring based) so `rm -rf /tmp/build` is allowed
/// while `rm -rf /` is denied. It is a guardrail, not a sandbox.
pub fn check_shell_command(command: &str) -> Result<(), String> {
    let lowered = command.to_ascii_lowercase();
    if lowered.contains(":(){ :|:& };:") {
        return Err("command blocked by security policy: matches fork-bomb pattern".into());
    }
    for segment in command.split(['&', '|', ';', '\n']) {
        let tokens: Vec<&str> = segment.split_whitespace().collect();
        if tokens.is_empty() {
            continue;
        }
        let mut index = 0usize;
        if tokens[0] == "sudo" || tokens[0] == "doas" {
            index = 1;
        }
        let Some(head) = tokens.get(index).copied() else {
            continue;
        };
        let head_lower = head.to_ascii_lowercase();
        if head_lower == "mkfs" || head_lower.starts_with("mkfs.") {
            return Err("command blocked by security policy: matches deny pattern `mkfs`".into());
        }
        if matches!(
            head_lower.as_str(),
            "shutdown" | "reboot" | "poweroff" | "halt"
        ) {
            return Err(format!(
                "command blocked by security policy: matches deny pattern `{}`",
                head_lower
            ));
        }
        if head_lower == "rm" {
            let recursive = tokens[index + 1..].iter().any(|token| {
                if *token == "--recursive" {
                    return true;
                }
                token.starts_with('-')
                    && !token.starts_with("--")
                    && token.chars().any(|ch| matches!(ch, 'r' | 'R'))
            });
            let root_target = tokens[index + 1..].iter().any(|token| {
                !token.is_empty()
                    && token.chars().all(|ch| ch == '/' || ch == '*')
                    && token.contains('/')
            });
            if recursive && root_target {
                return Err(
                    "command blocked by security policy: recursive removal of / is not allowed"
                        .into(),
                );
            }
        }
        if head_lower == "dd" {
            let zero_input = tokens.contains(&"if=/dev/zero");
            let device_output = tokens.iter().any(|token| token.starts_with("of=/dev/"));
            if zero_input && device_output {
                return Err(
                    "command blocked by security policy: overwriting a block device with zeros is not allowed"
                        .into(),
                );
            }
        }
    }
    Ok(())
}

pub fn workspace_relative(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .map(|rel| rel.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| path.to_string_lossy().replace('\\', "/"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(tag: &str) -> PathBuf {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "rpi-context-mode-test-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn contained_resolution_rejects_traversal() {
        let root = temp_root("contain");
        let inside = resolve_project_contained(&root, "docs/a.md").unwrap();
        assert!(inside.ends_with("docs/a.md"));
        assert!(resolve_project_contained(&root, "../outside.txt").is_err());
        assert!(resolve_project_contained(&root, "/etc/passwd").is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn sensitive_paths_are_blocked() {
        assert!(sensitive_path_reason(Path::new("/project/.env")).is_some());
        assert!(sensitive_path_reason(Path::new("/home/u/.ssh/id_rsa")).is_some());
        assert!(sensitive_path_reason(Path::new("/project/docs/readme.md")).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn ensure_parent_does_not_chmod_existing_directories() {
        use std::os::unix::fs::PermissionsExt;
        let root = temp_root("perms");
        let nested = root.join("shared");
        fs::create_dir_all(&nested).unwrap();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o755)).unwrap();
        ensure_parent(&nested.join("store.db")).unwrap();
        let mode = fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn shell_deny_blocks_disk_wipe() {
        assert!(check_shell_command("rm -rf /").is_err());
        assert!(check_shell_command("sudo rm -fr /*").is_err());
        assert!(check_shell_command("echo ok && rm -rf /").is_err());
        assert!(check_shell_command("mkfs.ext4 /dev/sda1").is_err());
        assert!(check_shell_command("dd if=/dev/zero of=/dev/disk0").is_err());
        assert!(check_shell_command("shutdown -h now").is_err());
        assert!(check_shell_command("rm -rf /tmp/build-output").is_ok());
        assert!(check_shell_command("echo hello").is_ok());
    }
}
