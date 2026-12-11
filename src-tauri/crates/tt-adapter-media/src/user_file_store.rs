use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use tokio::fs;
use tt_domain::errors::DomainError;
use tt_domain::models::user_directory::UserDirectory;
use tt_ports::user_files::UserFileStore;

pub struct FilesystemUserFileStore {
    root: PathBuf,
}

impl FilesystemUserFileStore {
    pub fn from_data_root(data_root: impl AsRef<Path>) -> Self {
        Self {
            root: UserDirectory::default_user(data_root.as_ref()).files,
        }
    }

    async fn target(&self, relative: &Path) -> Result<PathBuf, DomainError> {
        fs::create_dir_all(&self.root).await.map_err(|error| {
            DomainError::InternalError(format!("Failed to ensure files directory: {error}"))
        })?;
        let root = fs::canonicalize(&self.root).await.map_err(|error| {
            DomainError::InternalError(format!("Failed to resolve files directory: {error}"))
        })?;
        let target = root.join(relative);
        // Check existing components, including symlinks, before touching user-controlled paths.
        let parent = target
            .parent()
            .ok_or_else(|| DomainError::InvalidData("Invalid path".into()))?;
        let parent = fs::canonicalize(parent)
            .await
            .map_err(|error| match error.kind() {
                ErrorKind::NotFound => DomainError::NotFound("File not found".into()),
                _ => {
                    DomainError::InternalError(format!("Failed to resolve file directory: {error}"))
                }
            })?;
        if !parent.starts_with(&root) {
            return Err(DomainError::InvalidData("Invalid path".into()));
        }
        let target = parent.join(
            relative
                .file_name()
                .ok_or_else(|| DomainError::InvalidData("Invalid path".into()))?,
        );
        match fs::symlink_metadata(&target).await {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let resolved =
                    fs::canonicalize(&target)
                        .await
                        .map_err(|error| match error.kind() {
                            ErrorKind::NotFound => DomainError::InvalidData("Invalid path".into()),
                            _ => DomainError::InternalError(format!(
                                "Failed to resolve file: {error}"
                            )),
                        })?;
                if !resolved.starts_with(&root) {
                    return Err(DomainError::InvalidData("Invalid path".into()));
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(DomainError::InternalError(format!(
                    "Failed to stat file: {error}"
                )));
            }
        }
        Ok(target)
    }
}

#[async_trait]
impl UserFileStore for FilesystemUserFileStore {
    async fn write_file(&self, relative_path: &Path, bytes: Vec<u8>) -> Result<(), DomainError> {
        let target = self.target(relative_path).await?;
        fs::write(target, bytes)
            .await
            .map_err(|error| DomainError::InternalError(format!("Failed to save file: {error}")))
    }

    async fn delete_file(&self, relative_path: &Path) -> Result<(), DomainError> {
        let target = self.target(relative_path).await?;
        let metadata = fs::metadata(&target)
            .await
            .map_err(|error| match error.kind() {
                ErrorKind::NotFound => DomainError::NotFound("File not found".into()),
                _ => DomainError::InternalError(format!("Failed to stat file: {error}")),
            })?;
        if !metadata.is_file() {
            return Err(DomainError::NotFound("File not found".into()));
        }
        fs::remove_file(target)
            .await
            .map_err(|error| match error.kind() {
                ErrorKind::NotFound => DomainError::NotFound("File not found".into()),
                _ => DomainError::InternalError(format!("Failed to delete file: {error}")),
            })
    }

    async fn is_file(&self, relative_path: &Path) -> Result<bool, DomainError> {
        let target = match self.target(relative_path).await {
            Ok(path) => path,
            Err(DomainError::NotFound(_) | DomainError::InvalidData(_)) => return Ok(false),
            Err(error) => return Err(error),
        };
        match fs::metadata(target).await {
            Ok(metadata) => Ok(metadata.is_file()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
            Err(error) => Err(DomainError::InternalError(format!(
                "Failed to stat file: {error}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn filesystem_store_writes_finds_and_deletes_files() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let store = FilesystemUserFileStore::from_data_root(temp.path());
        let relative = Path::new("notes.txt");

        assert!(!store.is_file(relative).await.expect("look up missing file"));
        store
            .write_file(relative, b"ok".to_vec())
            .await
            .expect("write file");
        assert!(store.is_file(relative).await.expect("look up written file"));

        store.delete_file(relative).await.expect("delete file");
        assert!(matches!(
            store.delete_file(relative).await,
            Err(DomainError::NotFound(_))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn linked_files_and_directories_cannot_redirect_user_file_operations() {
        let temp = tempfile::tempdir().unwrap();
        let store = FilesystemUserFileStore::from_data_root(temp.path());
        let outside = temp.path().join("private.txt");
        fs::write(&outside, b"unchanged").await.unwrap();
        fs::create_dir_all(&store.root).await.unwrap();
        std::os::unix::fs::symlink(&outside, store.root.join("linked.txt")).unwrap();
        std::os::unix::fs::symlink(temp.path(), store.root.join("linked-dir")).unwrap();

        for relative in [Path::new("linked.txt"), Path::new("linked-dir/private.txt")] {
            assert!(!store.is_file(relative).await.unwrap());
            assert!(matches!(
                store.write_file(relative, vec![]).await,
                Err(DomainError::InvalidData(_))
            ));
            assert!(matches!(
                store.delete_file(relative).await,
                Err(DomainError::InvalidData(_))
            ));
        }
        assert_eq!(fs::read(outside).await.unwrap(), b"unchanged");
    }

    #[tokio::test]
    async fn a_lookup_that_fails_is_an_error_not_a_missing_file() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let store = FilesystemUserFileStore::from_data_root(temp.path());

        let path_with_nul = Path::new("notes\0.txt");

        assert!(matches!(
            store.is_file(path_with_nul).await,
            Err(DomainError::InternalError(_))
        ));
        assert!(matches!(
            store.delete_file(path_with_nul).await,
            Err(DomainError::InternalError(_))
        ));
    }
}
