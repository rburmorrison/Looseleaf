use std::path::{Component, Path, PathBuf};

/// Failure returned when validating untrusted archive paths or symlink targets.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathSafetyError {
    /// Entry path normalized to empty or `.`.
    #[error("archive entry path is empty")]
    EmptyPath,
    /// Entry or symlink target uses an absolute path or Windows prefix.
    #[error("archive entry uses an absolute path")]
    AbsolutePath,
    /// Entry path contains `..` parent traversal.
    #[error("archive entry escapes via parent traversal")]
    ParentTraversal,
    /// Path component contains a NUL byte or invalid control data.
    #[error("archive entry contains invalid characters")]
    InvalidComponent,
    /// Relative symlink target escapes above the package root.
    #[error("symlink target escapes the package root")]
    SymlinkEscapesRoot,
}

/// Validates and normalizes a relative path from an archive or `SquashFS` image.
///
/// # Errors
///
/// Returns [`PathSafetyError`] if the path is empty, absolute, contains `..` traversal,
/// or contains NUL bytes.
pub fn sanitize_archive_relpath(raw: &Path) -> Result<PathBuf, PathSafetyError> {
    let mut normalized = PathBuf::new();

    for component in raw.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                if part.as_encoded_bytes().contains(&0) {
                    return Err(PathSafetyError::InvalidComponent);
                }
                normalized.push(part);
            }
            Component::ParentDir => return Err(PathSafetyError::ParentTraversal),
            Component::RootDir | Component::Prefix(_) => return Err(PathSafetyError::AbsolutePath),
        }
    }

    if normalized.as_os_str().is_empty() {
        return Err(PathSafetyError::EmptyPath);
    }

    Ok(normalized)
}

pub(crate) fn parent_normal_components(rel: &Path) -> Vec<PathBuf> {
    rel.parent()
        .into_iter()
        .flat_map(Path::components)
        .filter_map(|component| match component {
            Component::Normal(part) => Some(PathBuf::from(part)),
            _ => None,
        })
        .collect()
}

pub(crate) fn walk_relative_target<E: From<PathSafetyError>>(
    stack: &mut Vec<PathBuf>,
    target: &Path,
    mut on_normal: impl FnMut(&mut Vec<PathBuf>) -> Result<(), E>,
) -> Result<(), E> {
    if target.as_os_str().is_empty() {
        return Err(PathSafetyError::EmptyPath.into());
    }

    if target.is_absolute() {
        return Err(PathSafetyError::AbsolutePath.into());
    }

    for component in target.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                if part.as_encoded_bytes().contains(&0) {
                    return Err(PathSafetyError::InvalidComponent.into());
                }
                stack.push(PathBuf::from(part));
                on_normal(stack)?;
            }
            Component::ParentDir => {
                if stack.pop().is_none() {
                    return Err(PathSafetyError::SymlinkEscapesRoot.into());
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(PathSafetyError::AbsolutePath.into());
            }
        }
    }

    Ok(())
}

/// Lexically resolves a symlink target relative to `link_relpath` and ensures it stays inside root.
///
/// # Errors
///
/// Returns [`PathSafetyError`] if `target` is empty, absolute, contains NUL bytes, or resolves
/// above the package root.
pub fn validate_symlink_target(
    link_relpath: &Path,
    target: &Path,
) -> Result<PathBuf, PathSafetyError> {
    let mut stack = parent_normal_components(link_relpath);
    walk_relative_target(&mut stack, target, |_| Ok::<(), PathSafetyError>(()))?;

    if stack.is_empty() {
        return Ok(PathBuf::from("."));
    }

    Ok(stack.into_iter().collect())
}

/// Checks whether `key` is a valid POSIX environment variable identifier (`[A-Za-z_][A-Za-z0-9_]*`).
#[must_use]
pub fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };

    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }

    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_zip_slip_and_absolute_paths() {
        assert_eq!(
            sanitize_archive_relpath(Path::new("/etc/passwd")),
            Err(PathSafetyError::AbsolutePath)
        );
        assert_eq!(
            sanitize_archive_relpath(Path::new("../escape")),
            Err(PathSafetyError::ParentTraversal)
        );
        assert_eq!(
            sanitize_archive_relpath(Path::new("foo/../../bar")),
            Err(PathSafetyError::ParentTraversal)
        );
        assert_eq!(
            sanitize_archive_relpath(Path::new("./.")),
            Err(PathSafetyError::EmptyPath)
        );
        assert_eq!(
            sanitize_archive_relpath(Path::new("./Antigravity-x64/antigravity")),
            Ok(PathBuf::from("Antigravity-x64/antigravity"))
        );
    }

    #[test]
    fn validates_symlink_targets_within_package_root() {
        assert_eq!(
            validate_symlink_target(Path::new("usr/bin/app"), Path::new("../lib/app/main")),
            Ok(PathBuf::from("usr/lib/app/main"))
        );
        assert_eq!(
            validate_symlink_target(Path::new("bin/app"), Path::new("../../etc/passwd")),
            Err(PathSafetyError::SymlinkEscapesRoot)
        );
        assert_eq!(
            validate_symlink_target(Path::new("bin/app"), Path::new("/usr/bin/python3")),
            Err(PathSafetyError::AbsolutePath)
        );
    }
}
