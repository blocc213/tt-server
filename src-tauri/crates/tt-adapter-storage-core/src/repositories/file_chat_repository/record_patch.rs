use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::Path;

use sha2::{Digest, Sha256};
use tt_domain::errors::DomainError;
use tt_ports::repositories::chat_commit_repository::{ChatPayloadVersion, RecordEdit};

use super::chat_commit::{sha256_hex, version_conflict};
use super::integrity::verify_integrity_match;
use super::payload_reader::validate_record;
use crate::chat_jsonl::{RecordPrefix, parse_header_integrity, trim_whitespace};
use crate::file_system::persist_file_blocking;

fn invalid(message: &str) -> DomainError {
    DomainError::InvalidData(format!("Invalid chat record patch: {message}"))
}

fn io_error(error: io::Error) -> DomainError {
    DomainError::InternalError(format!("Chat record patch I/O failed: {error}"))
}

pub(super) fn validate_edits(edits: &[RecordEdit]) -> Result<(), DomainError> {
    let mut end = 0;
    for edit in edits {
        if edit.at < end || (edit.remove == 0 && edit.insert_count == 0) {
            return Err(invalid("overlapping, unordered or empty edit"));
        }
        end = edit
            .at
            .checked_add(edit.remove)
            .ok_or_else(|| invalid("record offset overflow"))?;
    }
    Ok(())
}

#[derive(Default)]
struct DigestBytes {
    size: u64,
    sha: Sha256,
}

impl DigestBytes {
    fn update(&mut self, bytes: &[u8]) {
        self.size += bytes.len() as u64;
        self.sha.update(bytes);
    }

    fn version(self) -> ChatPayloadVersion {
        ChatPayloadVersion {
            byte_len: self.size,
            sha256_hex: sha256_hex(&self.sha.finalize()),
        }
    }
}

/// Preserve original line bytes, including blank lines, BOM and CRLF. A separator
/// is only synthesized when appending after an unterminated last record.
struct Output {
    file: BufWriter<File>,
    digest: DigestBytes,
    needs_separator: bool,
    header: Option<Option<String>>,
}

impl Output {
    fn write(&mut self, bytes: &[u8]) -> Result<(), DomainError> {
        self.file.write_all(bytes).map_err(io_error)?;
        self.digest.update(bytes);
        self.needs_separator = !bytes.ends_with(b"\n");
        Ok(())
    }

    fn line(&mut self, bytes: &[u8], record: &[u8]) -> Result<(), DomainError> {
        if self.header.is_none() && !record.is_empty() {
            self.header = Some(parse_header_integrity(record)?);
        }
        if self.needs_separator {
            self.write(b"\n")?;
        }
        self.write(bytes)
    }
}

pub(super) fn publish(
    path: &Path,
    stage: &Path,
    publish_path: &Path,
    edits: &[RecordEdit],
    base: ChatPayloadVersion,
) -> Result<ChatPayloadVersion, DomainError> {
    let source = File::open(path).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => version_conflict(),
        _ => io_error(e),
    })?;
    let mut source = BufReader::new(source);
    let mut inserts = BufReader::new(File::open(stage).map_err(io_error)?);
    let mut output = Output {
        file: BufWriter::new(File::create_new(publish_path).map_err(io_error)?),
        digest: DigestBytes::default(),
        needs_separator: false,
        header: None,
    };
    let mut original = DigestBytes::default();
    let mut old_header = None;
    let mut prefix = RecordPrefix::default();
    let mut line = Vec::new();
    let mut inserted = Vec::new();
    let mut index = 0;
    let mut edits = edits.iter().peekable();
    let mut skip_until = 0;
    loop {
        line.clear();
        let eof = source.read_until(b'\n', &mut line).map_err(io_error)? == 0;
        original.update(&line);
        let range = prefix.normalize(&line);
        let record = &line[range.clone()];
        if !eof && record.is_empty() {
            output.line(&line, record)?;
            continue;
        }
        // The BOM belongs to the document, even when edit zero replaces its header.
        let bytes = if index == 0 && !eof {
            output.write(&line[..range.start])?;
            output.needs_separator = false;
            &line[range.start..]
        } else {
            &line
        };
        if index == 0 && !eof {
            old_header = parse_header_integrity(record)?;
        }
        while let Some(edit) = edits.next_if(|edit| edit.at == index) {
            skip_until = edit.at + edit.remove;
            for _ in 0..edit.insert_count {
                inserted.clear();
                if inserts.read_until(b'\n', &mut inserted).map_err(io_error)? == 0 {
                    return Err(invalid("missing inserted record"));
                }
                let record = trim_whitespace(&inserted);
                validate_record(record, false).map_err(|e| invalid(&e.to_string()))?;
                output.line(&inserted, record)?;
            }
        }
        if eof {
            break;
        }
        if index >= skip_until {
            output.line(bytes, record)?;
        }
        index += 1;
    }
    if original.version() != base {
        return Err(version_conflict());
    }
    if edits.next().is_some()
        || skip_until > index
        || !inserts.fill_buf().map_err(io_error)?.is_empty()
    {
        return Err(invalid("edit exceeds source or inserted record count"));
    }
    let header = output
        .header
        .ok_or_else(|| invalid("result has no header"))?;
    verify_integrity_match(old_header.as_deref(), header.as_deref())?;
    drop(source);
    let file = output
        .file
        .into_inner()
        .map_err(|e| io_error(e.into_error()))?;
    persist_file_blocking(file, publish_path, path)?;
    Ok(output.digest.version())
}
