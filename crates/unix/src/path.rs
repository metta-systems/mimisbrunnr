//! What a `unix-path` value may be (UNIX-DESIGN§1).

use std::path::PathBuf;

use crate::error::UnixError;

/// Reject empty / absolute / parent-traversing / NUL-bearing paths.
///
/// Pure helper — does not touch the filesystem.
pub(crate) fn validate_relative_path(path: &str) -> Result<(), UnixError> {
    if path.is_empty() {
        return Err(UnixError::EmptyPath);
    }
    if path.starts_with('/') {
        return Err(UnixError::AbsolutePath(PathBuf::from(path)));
    }
    if path.contains('\0') {
        return Err(UnixError::NulInPath(PathBuf::from(path)));
    }
    for component in path.split('/') {
        if component == ".." {
            return Err(UnixError::ParentTraversal(PathBuf::from(path)));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_relative_paths_without_traversal_or_nul_are_accepted() {
        assert!(validate_relative_path("src/main.rs").is_ok());
        assert!(matches!(validate_relative_path("/etc/passwd"), Err(UnixError::AbsolutePath(_))));
        assert!(matches!(validate_relative_path(""), Err(UnixError::EmptyPath)));
        assert!(matches!(validate_relative_path("a/../b"), Err(UnixError::ParentTraversal(_))));
        assert!(matches!(validate_relative_path("a\0b"), Err(UnixError::NulInPath(_))));
    }
}
