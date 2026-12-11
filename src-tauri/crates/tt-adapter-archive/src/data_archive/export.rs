use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Seek, Write};
use std::path::{Component, Path, PathBuf};
use zip::write::SimpleFileOptions as FileOptions;
use zip::{CompressionMethod, ZipWriter};

use crate::zipkit::export_file_options;
use tt_contracts::settings::{CORE_FILE, USER_SETTINGS_FILES};
use tt_domain::errors::DomainError;
use tt_domain::json_document::JsonDocument;
use tt_domain::models::persona::{Personas, insert_personas};
use tt_domain::models::settings::repair::repair_prompt_manager_settings;

type ReadPersonas = fn(&Path) -> Result<Personas, DomainError>;

use super::DataArchiveExportResult;
use super::shared::{
    ByteProgress, COPY_BUFFER_BYTES, FILE_IO_BUFFER_BYTES, copy_stream_with_cancel,
    ensure_not_cancelled, internal_error, normalize_archive_entry_path, path_components,
    read_directory_sorted,
};

/// A backup may start only at a real user directory, never at host state or a symlink.
pub fn user_backup_root(data_root: &Path, handle: &str) -> Result<PathBuf, DomainError> {
    let mut components = Path::new(handle).components();
    let single =
        matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none();
    if handle.is_empty()
        || handle.contains(['/', '\\'])
        || !single
        || handle.starts_with(['_', '.'])
    {
        return Err(DomainError::InvalidData(format!(
            "Invalid user handle for backup: {handle}"
        )));
    }

    let root = data_root.join(handle);
    let not_found = || DomainError::NotFound(format!("User directory not found: {handle}"));
    if !fs::symlink_metadata(&root).is_ok_and(|metadata| metadata.is_dir()) {
        return Err(not_found());
    }
    let canonical_data_root = fs::canonicalize(data_root).map_err(|error| {
        DomainError::InternalError(format!("Failed to resolve data root: {error}"))
    })?;
    let canonical_root = fs::canonicalize(&root).map_err(|_| not_found())?;
    if canonical_root.parent() != Some(canonical_data_root.as_path()) {
        return Err(not_found());
    }
    Ok(canonical_root)
}

pub(crate) fn run_export_data_archive(
    data_root: &Path,
    output_path: &Path,
    include_secrets: bool,
    report_progress: &mut dyn FnMut(&str, f32, &str),
    is_cancelled: &dyn Fn() -> bool,
    read_personas: ReadPersonas,
) -> Result<DataArchiveExportResult, DomainError> {
    run_export_archive(
        data_root,
        output_path,
        "data",
        &|relative_path| {
            let components = path_components(relative_path);
            should_include_entry(&components, include_secrets)
                && should_include_entry(&components[1..], include_secrets)
        },
        report_progress,
        is_cancelled,
        read_personas,
    )
}

pub(crate) fn run_export_user_backup_archive(
    user_root: &Path,
    output_path: &Path,
    include_secrets: bool,
    report_progress: &mut dyn FnMut(&str, f32, &str),
    is_cancelled: &dyn Fn() -> bool,
    read_personas: ReadPersonas,
) -> Result<DataArchiveExportResult, DomainError> {
    run_export_archive(
        user_root,
        output_path,
        "",
        &|relative_path| should_include_entry(&path_components(relative_path), include_secrets),
        report_progress,
        is_cancelled,
        read_personas,
    )
}

fn run_export_archive(
    source_root: &Path,
    output_path: &Path,
    archive_root_prefix: &str,
    include_entry: &dyn Fn(&Path) -> bool,
    report_progress: &mut dyn FnMut(&str, f32, &str),
    is_cancelled: &dyn Fn() -> bool,
    read_personas: ReadPersonas,
) -> Result<DataArchiveExportResult, DomainError> {
    report_progress("preparing", 0.0, "Preparing export");
    ensure_not_cancelled(is_cancelled)?;

    if !source_root.is_dir() {
        return Err(DomainError::NotFound(format!(
            "Export source directory not found: {}",
            source_root.display()
        )));
    }

    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| internal_error("Failed to create export output directory", error))?;
    }

    let normalized_archive_root_prefix = archive_root_prefix.trim_matches('/');
    let total_bytes = total_export_bytes(source_root, source_root, include_entry, is_cancelled)?;
    let mut progress = ByteProgress::new(total_bytes, 3.0, 96.0);
    report_progress("zipping", 3.0, "Writing archive data");

    let dir_options = FileOptions::default()
        .compression_method(CompressionMethod::Stored)
        .unix_permissions(0o755);

    let output_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output_path)
        .map_err(|error| internal_error("Failed to create export archive file", error))?;
    let buffered_output = BufWriter::with_capacity(FILE_IO_BUFFER_BYTES, output_file);
    let mut writer = ZipWriter::new(buffered_output);

    if !normalized_archive_root_prefix.is_empty() {
        writer
            .add_directory(format!("{}/", normalized_archive_root_prefix), dir_options)
            .map_err(|error| internal_error("Failed to add archive root directory", error))?;
    }

    let mut copy_buffer = vec![0u8; COPY_BUFFER_BYTES];
    write_export_entries(
        &mut writer,
        source_root,
        source_root,
        normalized_archive_root_prefix,
        include_entry,
        dir_options,
        &mut progress,
        &mut copy_buffer,
        report_progress,
        is_cancelled,
        read_personas,
    )?;
    progress.complete("zipping", "Archive data written", report_progress);

    let mut buffered_output = writer
        .finish()
        .map_err(|error| internal_error("Failed to finalize export archive", error))?;
    buffered_output
        .flush()
        .map_err(|error| internal_error("Failed to flush export archive", error))?;

    ensure_not_cancelled(is_cancelled)?;
    report_progress("finalizing", 100.0, "Archive ready");

    Ok(DataArchiveExportResult {
        archive_path: output_path.to_path_buf(),
    })
}

fn total_export_bytes(
    root: &Path,
    current: &Path,
    include_entry: &dyn Fn(&Path) -> bool,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<u64, DomainError> {
    let mut total_bytes = 0u64;

    for entry in read_directory_sorted(current)? {
        ensure_not_cancelled(is_cancelled)?;

        let file_type = entry
            .file_type()
            .map_err(|error| internal_error("Failed to read export entry type", error))?;
        let path = entry.path();
        let relative_path = path
            .strip_prefix(root)
            .map_err(|error| internal_error("Failed to resolve export relative path", error))?;
        if !include_entry(relative_path) {
            continue;
        }

        if file_type.is_dir() {
            total_bytes = total_bytes.saturating_add(total_export_bytes(
                root,
                &path,
                include_entry,
                is_cancelled,
            )?);
            continue;
        }

        if file_type.is_file() {
            let file_size = entry
                .metadata()
                .map_err(|error| internal_error("Failed to read export file metadata", error))?
                .len();
            total_bytes = total_bytes.saturating_add(file_size);
        }
    }

    Ok(total_bytes)
}

#[allow(clippy::too_many_arguments)]
fn write_export_entries(
    writer: &mut ZipWriter<impl Write + Seek>,
    root: &Path,
    current: &Path,
    archive_root_prefix: &str,
    include_entry: &dyn Fn(&Path) -> bool,
    dir_options: FileOptions,
    progress: &mut ByteProgress,
    copy_buffer: &mut [u8],
    report_progress: &mut dyn FnMut(&str, f32, &str),
    is_cancelled: &dyn Fn() -> bool,
    read_personas: ReadPersonas,
) -> Result<(), DomainError> {
    for entry in read_directory_sorted(current)? {
        ensure_not_cancelled(is_cancelled)?;

        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|error| internal_error("Failed to read export entry type", error))?;
        let relative_path = path
            .strip_prefix(root)
            .map_err(|error| internal_error("Failed to resolve export relative path", error))?;
        if !include_entry(relative_path) {
            continue;
        }

        let archive_relative_path = normalize_archive_entry_path(relative_path);
        let entry_path = archive_entry_path(archive_root_prefix, &archive_relative_path);

        if file_type.is_dir() {
            writer
                .add_directory(format!("{}/", entry_path), dir_options)
                .map_err(|error| internal_error("Failed to add directory to archive", error))?;

            write_export_entries(
                writer,
                root,
                &path,
                archive_root_prefix,
                include_entry,
                dir_options,
                progress,
                copy_buffer,
                report_progress,
                is_cancelled,
                read_personas,
            )?;
            continue;
        }

        if !file_type.is_file() {
            continue;
        }

        let file_options = export_file_options(&path);
        writer
            .start_file(&entry_path, file_options)
            .map_err(|error| internal_error("Failed to add file to archive", error))?;

        if matches!(
            archive_relative_path.as_str(),
            "settings.json" | "default-user/settings.json"
        ) {
            let source_bytes = write_export_settings(writer, &path, read_personas)?;
            progress.advance(
                source_bytes,
                "zipping",
                "Writing archive data",
                report_progress,
            );
            continue;
        }

        let mut source_file = File::open(&path)
            .map_err(|error| internal_error("Failed to open export source file", error))?;
        let mut on_bytes_copied = |bytes| {
            progress.advance(bytes, "zipping", "Writing archive data", report_progress);
        };
        copy_stream_with_cancel(
            &mut source_file,
            writer,
            copy_buffer,
            is_cancelled,
            &mut on_bytes_copied,
            "Failed to read export source file",
            "Failed to write file to archive",
        )?;
    }

    Ok(())
}

fn write_export_settings(
    writer: &mut impl Write,
    path: &Path,
    read_personas: ReadPersonas,
) -> Result<u64, DomainError> {
    let user_root = path.parent().expect("settings file parent");
    let mut settings = JsonDocument::default();
    let mut source_bytes = 0;
    for &name in USER_SETTINGS_FILES {
        let section_path = user_root.join(name);
        let bytes = match fs::read(&section_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && name != CORE_FILE => {
                continue;
            }
            Err(error) => {
                return Err(internal_error(
                    &format!("Failed to read {}", section_path.display()),
                    error,
                ));
            }
        };
        // Progress uses scanned source sizes; the section files are also archived.
        if name == CORE_FILE {
            source_bytes = bytes.len() as u64;
        }
        JsonDocument::parse(&bytes)
            .and_then(|section| settings.merge(section))
            .map_err(|error| {
                DomainError::InvalidData(format!(
                    "Invalid settings {}: {error}",
                    section_path.display()
                ))
            })?;
    }
    repair_prompt_manager_settings(&mut settings);
    insert_personas(&mut settings, &read_personas(user_root)?)?;
    writer
        .write_all(&settings.to_pretty_vec())
        .map_err(|error| internal_error("Failed to write settings to archive", error))?;
    Ok(source_bytes)
}

fn archive_entry_path(archive_root_prefix: &str, archive_relative_path: &str) -> String {
    if archive_root_prefix.is_empty() {
        return archive_relative_path.to_string();
    }

    format!("{}/{}", archive_root_prefix, archive_relative_path)
}

fn should_include_entry(components: &[String], include_secrets: bool) -> bool {
    if is_transient_entry(components) {
        return false;
    }

    if include_secrets {
        return true;
    }

    match components {
        // Prune the credential store itself, including any incomplete registration writes.
        [state, mcp, registrations] => {
            !(state.eq_ignore_ascii_case("_tauritavern")
                && mcp.eq_ignore_ascii_case("mcp")
                && registrations.eq_ignore_ascii_case("registrations"))
        }
        [file_name] => file_name != "secrets.json",
        [directory, file_name] if directory == "backups" => {
            !(file_name.starts_with("secrets_migration_") && file_name.ends_with(".json"))
        }
        _ => true,
    }
}

fn is_chat_backup_staging_entry(components: &[String]) -> bool {
    const PREFIX: &str = ".tmp-chat-backup-";

    components.windows(2).any(|pair| {
        let [directory, file_name] = pair else {
            return false;
        };
        let Some(identifier) = file_name.strip_prefix(PREFIX) else {
            return false;
        };
        directory == "backups"
            && identifier.len() == 32
            && uuid::Uuid::parse_str(identifier).is_ok()
    })
}

fn is_document_staging_entry(components: &[String]) -> bool {
    matches!(
        components,
        [default_user, staging, ..]
            if default_user == "default-user" && staging == ".staging"
    ) || matches!(components, [staging, ..] if staging == ".staging")
}

fn is_transient_entry(components: &[String]) -> bool {
    is_chat_backup_staging_entry(components)
        || is_document_staging_entry(components)
        || components.iter().any(|part| part == ".chat-commit-staging")
        || matches!(components, [state, staging, ..]
            if state == "_tauritavern" && (staging == "archive-imports" || staging == "archive-exports"))
        || matches!(components, [staging, ..]
            if staging == ".server-upload-staging" || staging == ".server-security")
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn handles_must_be_one_existing_user_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir(root.join("default-user")).unwrap();
        fs::create_dir_all(root.join("_tauritavern/mcp/registrations")).unwrap();
        fs::create_dir(root.join(".server-upload-staging")).unwrap();
        assert!(user_backup_root(root, "default-user").is_ok());
        for bad in [
            "",
            "..",
            "../etc",
            "a/b",
            "_tauritavern",
            ".server-upload-staging",
            "missing",
        ] {
            assert!(
                user_backup_root(root, bad).is_err(),
                "{bad} must be rejected"
            );
        }

        #[cfg(unix)]
        {
            let outside = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(outside.path(), root.join("linked-user")).unwrap();
            assert!(user_backup_root(root, "linked-user").is_err());
        }
    }

    #[test]
    fn archives_exclude_staging_files_and_apply_the_user_backup_secrets_policy() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let data_root = temp.path().join("source");
        let user_root = data_root.join("default-user");
        fs::create_dir_all(user_root.join("backups")).unwrap();
        let registration =
            "_tauritavern/mcp/registrations/550e8400-e29b-41d4-a716-446655440000.json";
        fs::create_dir_all(user_root.join(registration).parent().unwrap()).unwrap();
        fs::write(
            user_root.join(registration),
            br#"{"headers":{"Authorization":"secret"}}"#,
        )
        .unwrap();
        let staging = format!("backups/.tmp-chat-backup-{}", uuid::Uuid::nil().simple());
        let kept = "backups/.tmp-chat-backup-not-a-uuid";
        for path in [
            "secrets.json",
            "backups/secrets_migration_123.json",
            &staging,
            kept,
        ] {
            fs::write(user_root.join(path), b"{}").unwrap();
        }

        for (index, include_secrets) in [None, Some(false), Some(true)].into_iter().enumerate() {
            let output_path = temp.path().join(format!("export-{index}.zip"));
            let prefix = if let Some(include_secrets) = include_secrets {
                run_export_user_backup_archive(
                    &user_root,
                    &output_path,
                    include_secrets,
                    &mut |_, _, _| {},
                    &|| false,
                    |_| Ok(Personas::new()),
                )
                .unwrap();
                ""
            } else {
                run_export_data_archive(
                    &data_root,
                    &output_path,
                    true,
                    &mut |_, _, _| {},
                    &|| false,
                    |_| Ok(Personas::new()),
                )
                .unwrap();
                "data/default-user/"
            };
            let archive = zip::ZipArchive::new(File::open(output_path).unwrap()).unwrap();
            let names = archive
                .file_names()
                .map(|name| name.unwrap().into_owned())
                .collect::<Vec<_>>();
            for secret in [
                "secrets.json",
                "backups/secrets_migration_123.json",
                registration,
            ] {
                assert_eq!(
                    names.contains(&format!("{prefix}{secret}")),
                    include_secrets != Some(false)
                );
            }
            assert!(!names.contains(&format!("{prefix}{staging}")));
            assert!(names.contains(&format!("{prefix}{kept}")));
        }
    }

    #[test]
    fn export_refuses_to_overwrite_existing_archive() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let source_root = temp.path().join("source");
        let output_path = temp.path().join("export.zip");
        fs::create_dir_all(&source_root).expect("create source root");
        fs::write(source_root.join("settings.json"), b"{}").expect("write source file");
        fs::write(&output_path, b"keep me").expect("write existing output");

        let mut report_progress = |_stage: &str, _progress_percent: f32, _message: &str| {};
        let result = run_export_data_archive(
            &source_root,
            &output_path,
            true,
            &mut report_progress,
            &|| false,
            |_| Ok(Personas::new()),
        );

        assert!(result.is_err());
        assert_eq!(
            fs::read(&output_path).expect("read existing output"),
            b"keep me"
        );
    }

    #[test]
    fn export_settings_repairs_the_projection_without_rewriting_sources() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let source_root = temp.path().join("source");
        let output_path = temp.path().join("export.zip");
        fs::create_dir_all(source_root.join("settings")).unwrap();
        fs::write(source_root.join(CORE_FILE), br#"{"zeta":1,"alpha":2}"#).unwrap();
        let presets_path = source_root.join(tt_contracts::settings::PRESETS_FILE);
        let presets = br#"{"oai_settings":{"prompts":[null,{"identifier":"main"}]}}"#;
        fs::write(&presets_path, presets).unwrap();

        run_export_user_backup_archive(
            &source_root,
            &output_path,
            false,
            &mut |_, _, _| {},
            &|| false,
            |_| Ok(Personas::new()),
        )
        .unwrap();
        let mut archive = zip::ZipArchive::new(File::open(&output_path).unwrap()).unwrap();
        let settings = std::io::read_to_string(archive.by_name(CORE_FILE).unwrap()).unwrap();
        assert!(
            settings.starts_with("{\n    \"zeta\": 1,\n    \"alpha\": 2,\n    \"oai_settings\""),
            "{settings}"
        );
        let settings: serde_json::Value = serde_json::from_str(&settings).unwrap();
        assert_eq!(
            settings["oai_settings"]["prompts"],
            serde_json::json!([{"identifier": "main"}]),
        );
        assert_eq!(fs::read(presets_path).unwrap(), presets);
    }

    #[test]
    fn export_progress_is_weighted_by_file_bytes() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let source_root = temp.path().join("source");
        let output_path = temp.path().join("export.zip");
        fs::create_dir_all(&source_root).expect("create source root");
        fs::write(source_root.join("a.json"), b"a").expect("write small source file");
        fs::write(source_root.join("b.json"), vec![b'b'; 99]).expect("write large source file");

        let mut reports = Vec::new();
        let mut report_progress = |stage: &str, percent: f32, _message: &str| {
            if stage == "zipping" {
                reports.push(percent);
            }
        };
        run_export_data_archive(
            &source_root,
            &output_path,
            true,
            &mut report_progress,
            &|| false,
            |_| Ok(Personas::new()),
        )
        .expect("export archive");

        assert!(reports.iter().any(|percent| (3.8..4.1).contains(percent)));
        assert_eq!(reports.last().copied(), Some(96.0));
    }
}

#[cfg(test)]
mod server_export_tests {
    use super::*;

    #[test]
    fn full_exports_apply_secret_policy_to_every_user_and_exclude_host_staging() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let source = root.join("data");
        for relative in [
            "default-user/secrets.json",
            "second-user/secrets.json",
            "second-user/backups/secrets_migration_1.json",
            "second-user/settings.json",
            "_tauritavern/mcp/registrations/550e8400-e29b-41d4-a716-446655440000.json",
            "_tauritavern/mcp/registrations/.tauritavern-unfinished.tmp",
            "_tauritavern/mcp/catalogs/550e8400-e29b-41d4-a716-446655440000.json",
            "default-user/.staging/chats/partial",
            "second-user/.chat-commit-staging/partial",
            "_tauritavern/archive-imports/partial.zip",
            "_tauritavern/archive-exports/partial.zip",
            ".server-upload-staging/partial",
            ".server-security/user-endpoint-grants.json",
        ] {
            let path = source.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"{}").unwrap();
        }
        for include_secrets in [false, true] {
            let output = root.join(format!("export-{include_secrets}.zip"));
            run_export_data_archive(
                &source,
                &output,
                include_secrets,
                &mut |_, _, _| {},
                &|| false,
                |_| Ok(Personas::new()),
            )
            .unwrap();
            let archive = zip::ZipArchive::new(File::open(output).unwrap()).unwrap();
            let names = archive
                .file_names()
                .map(|name| name.expect("archive entry name").into_owned())
                .collect::<Vec<_>>();
            assert!(
                names
                    .iter()
                    .any(|name| name == "data/second-user/settings.json")
            );
            for secret in [
                "data/default-user/secrets.json",
                "data/second-user/secrets.json",
                "data/second-user/backups/secrets_migration_1.json",
                "data/_tauritavern/mcp/registrations/550e8400-e29b-41d4-a716-446655440000.json",
                "data/_tauritavern/mcp/registrations/.tauritavern-unfinished.tmp",
            ] {
                assert_eq!(names.iter().any(|name| name == secret), include_secrets);
            }
            let catalog =
                "data/_tauritavern/mcp/catalogs/550e8400-e29b-41d4-a716-446655440000.json";
            assert!(names.iter().any(|name| name == catalog));
            assert!(!names.iter().any(|name| name.contains("partial")
                || name.contains(".staging/")
                || name.contains(".server-upload-staging")
                || name.contains(".server-security")));
        }
    }
}
