//! The files of received messages: one directory per message below one root.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use sqlx::{Sqlite, SqlitePool, Transaction};
use thiserror::Error;
use tokio::io::AsyncReadExt;

use crate::db::{self, DbError};
use crate::mail::parser::{Disposition, ParsedAttachment};
use crate::mail::text::{clean, clean_line};
use crate::models::{Attachment, AttachmentDisposition, MessageId};

/// Text of a file that a person or an agent sees without opening it.
const PREVIEW_LIMIT_BYTES: usize = 16 * 1024;

/// Longest file name. File systems allow 255 bytes.
const MAX_NAME_BYTES: usize = 200;

/// Files with one name in a directory of the person.
const MAX_COPIES: usize = 1000;

/// Why a file could not be stored or found.
#[derive(Debug, Error)]
pub enum AttachmentError {
    /// The database is in memory and `POSTBLOX_ATTACHMENTS` is not set, so
    /// there is no directory to write to.
    #[error("no attachment directory: in-memory database and POSTBLOX_ATTACHMENTS is not set")]
    NoStore,
    /// Underlying database error.
    #[error("db: {0}")]
    Db(#[from] DbError),
    /// Underlying filesystem I/O error.
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// First part of a text file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextPreview {
    /// The text, without control characters.
    pub text: String,
    /// Whether the file is longer.
    pub is_cut: bool,
}

pub(crate) fn guess_content_type_for_path(path: &Path) -> String {
    mime_guess::from_path(path)
        .first_raw()
        .unwrap_or("application/octet-stream")
        .to_string()
}

/// Save the attachments of a message and insert their rows.
///
/// When this fails, the caller drops the transaction and calls
/// [`remove_for_messages`].
///
/// # Errors
///
/// Returns [`AttachmentError::Io`] if a file can not be written and
/// [`AttachmentError::Db`] if a row can not be inserted.
pub async fn store(
    tx: &mut Transaction<'_, Sqlite>,
    root: &Path,
    message_id: MessageId,
    attachments: &[ParsedAttachment],
) -> Result<(), AttachmentError> {
    for (index, attachment) in attachments.iter().enumerate() {
        let filename = file_name(&attachment.filename);
        // Relative, so that the person can move the directory.
        let storage_path = format!("{message_id}/{:03}_{filename}", index + 1);
        write(&root.join(&storage_path), &attachment.data).await?;
        db::attachments::create(
            &mut **tx,
            &db::attachments::NewAttachment {
                message_id,
                filename,
                content_type: attachment.content_type.clone(),
                content_id: attachment.content_id.clone(),
                size_bytes: attachment.data.len() as i64,
                disposition: match attachment.disposition {
                    Disposition::Inline => AttachmentDisposition::Inline,
                    Disposition::Attachment => AttachmentDisposition::Attachment,
                },
                storage_path,
            },
        )
        .await?;
    }
    Ok(())
}

/// Delete the stored files of messages that are gone.
pub async fn remove_for_messages(root: &Path, ids: &[MessageId]) {
    for id in ids {
        let directory = root.join(id.to_string());
        if let Err(error) = tokio::fs::remove_dir_all(&directory).await {
            if error.kind() != ErrorKind::NotFound {
                tracing::warn!(path = %directory.display(), %error, "could not delete attachments");
            }
        }
    }
}

/// Read the start of an attachment. Returns `None` for a file that is not
/// UTF-8 text.
///
/// # Errors
///
/// Returns [`std::io::Error`] if the file can not be read.
pub async fn read_text(attachment: &Attachment) -> std::io::Result<Option<TextPreview>> {
    let file = tokio::fs::File::open(&attachment.storage_path).await?;
    if !is_text_like(&attachment.content_type) {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.take(PREVIEW_LIMIT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    let is_cut = bytes.len() > PREVIEW_LIMIT_BYTES;
    bytes.truncate(PREVIEW_LIMIT_BYTES);
    let valid = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(error) if is_cut && error.error_len().is_none() => {
            std::str::from_utf8(&bytes[..error.valid_up_to()]).unwrap_or_default()
        }
        Err(_) => return Ok(None),
    };
    Ok(Some(TextPreview {
        text: clean(valid),
        is_cut,
    }))
}

/// Copy an attachment to a new file.
///
/// # Errors
///
/// Returns [`ErrorKind::AlreadyExists`] when the file exists, and
/// any other error of reading or writing.
pub async fn export(attachment: &Attachment, destination: &Path) -> std::io::Result<()> {
    let mut source = tokio::fs::File::open(&attachment.storage_path).await?;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .await?;
    let copied = async {
        tokio::io::copy(&mut source, &mut file).await?;
        file.sync_all().await
    };
    if let Err(error) = copied.await {
        tokio::fs::remove_file(destination).await?;
        return Err(error);
    }
    Ok(())
}

/// Copy an attachment to a directory, under its name or, when that is taken,
/// with a number in it. Returns the new path.
///
/// # Errors
///
/// The same as [`export`], but only when many names are taken.
pub async fn export_into(attachment: &Attachment, directory: &Path) -> std::io::Result<PathBuf> {
    let name = file_name(&attachment.filename);
    let (stem, ending) = match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name.as_str(), ""),
    };
    let mut path = directory.join(&name);
    let mut number = 1;
    loop {
        match export(attachment, &path).await {
            Err(error) if error.kind() == ErrorKind::AlreadyExists && number < MAX_COPIES => {
                number += 1;
                path = directory.join(format!("{stem} ({number}){ending}"));
            }
            result => return result.map(|()| path),
        }
    }
}

/// Directory that holds attachment files: `POSTBLOX_ATTACHMENTS` when set,
/// otherwise `attachments/` beside the database file.
///
/// An in-memory database has no directory of its own, so the caller must
/// name one. Guessing the user's data directory here once filled it with
/// files from test runs.
///
/// # Errors
///
/// Returns [`AttachmentError::NoStore`] for an in-memory database without
/// `POSTBLOX_ATTACHMENTS`.
pub async fn attachment_root(pool: &SqlitePool) -> Result<PathBuf, AttachmentError> {
    if let Some(path) = std::env::var_os("POSTBLOX_ATTACHMENTS").filter(|value| !value.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    let (file,): (String,) =
        sqlx::query_as("SELECT file FROM pragma_database_list WHERE name = 'main'")
            .fetch_one(pool)
            .await
            .map_err(DbError::from)?;
    match Path::new(&file).parent() {
        Some(parent) if !file.is_empty() => Ok(parent.join("attachments")),
        _ => Err(AttachmentError::NoStore),
    }
}

/// The name of a file without directories, characters that nobody sees, and
/// characters that file systems do not have.
fn file_name(name: &str) -> String {
    let name = clean_line(name);
    let leaf = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let leaf = leaf.trim_matches(['.', ' ']);
    let end = leaf.floor_char_boundary(MAX_NAME_BYTES);
    match &leaf[..end] {
        "" => "attachment.bin".into(),
        leaf => leaf.into(),
    }
}

/// Write a file under another name first, so that a file with the right name
/// is always complete.
///
/// # Errors
///
/// Returns [`std::io::Error`] if a directory or the file can not be written.
pub async fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let mut part = path.as_os_str().to_os_string();
    part.push(".part");
    tokio::fs::write(&part, bytes).await?;
    tokio::fs::rename(&part, path).await
}

fn is_text_like(content_type: &str) -> bool {
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or(content_type)
        .trim()
        .to_ascii_lowercase();
    media_type.starts_with("text/")
        || matches!(
            media_type.as_str(),
            "application/json"
                | "application/xml"
                | "application/csv"
                | "application/x-ndjson"
                | "image/svg+xml"
        )
        || media_type.ends_with("+json")
        || media_type.ends_with("+xml")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::messages::test_message_id;
    use crate::db::test_pool;
    use crate::models::AttachmentId;
    use chrono::Utc;

    fn file(dir: &Path, name: &str, content_type: &str, content: &[u8]) -> Attachment {
        let path = dir.join(name);
        std::fs::write(&path, content).unwrap();
        Attachment {
            id: AttachmentId::new(),
            message_id: MessageId::new(),
            filename: name.into(),
            content_type: content_type.into(),
            content_id: None,
            size_bytes: content.len() as i64,
            disposition: AttachmentDisposition::Attachment,
            storage_path: path.display().to_string(),
            created_at: Utc::now(),
        }
    }

    #[test]
    fn test_is_text_like_allows_json_svg_and_text() {
        assert!(is_text_like("text/plain; charset=utf-8"));
        assert!(is_text_like("application/json"));
        assert!(is_text_like("application/problem+json"));
        assert!(is_text_like("image/svg+xml"));
        assert!(!is_text_like("image/png"));
        assert!(!is_text_like("application/octet-stream"));
    }

    #[test]
    fn test_guess_content_type_for_path_uses_extension_and_fallback() {
        assert_eq!(
            guess_content_type_for_path(Path::new("message.txt")),
            "text/plain"
        );
        assert_eq!(
            guess_content_type_for_path(Path::new("message.unknown-extension")),
            "application/octet-stream"
        );
    }

    #[tokio::test]
    async fn test_read_text_cuts_long_text_between_characters() {
        let dir = tempfile::tempdir().unwrap();
        let exact = "a".repeat(PREVIEW_LIMIT_BYTES);
        let split = format!("{}éé", "a".repeat(PREVIEW_LIMIT_BYTES - 1));
        for (content, length, is_cut) in [
            ("", 0, false),
            ("é", 2, false),
            (exact.as_str(), PREVIEW_LIMIT_BYTES, false),
            (split.as_str(), PREVIEW_LIMIT_BYTES - 1, true),
        ] {
            let attachment = file(dir.path(), "a.txt", "text/plain", content.as_bytes());
            let preview = read_text(&attachment).await.unwrap().unwrap();
            assert_eq!((preview.text.len(), preview.is_cut), (length, is_cut));
        }
    }

    #[tokio::test]
    async fn test_read_text_refuses_bytes_and_removes_escape_codes() {
        let dir = tempfile::tempdir().unwrap();
        for (content_type, content) in [
            ("image/png", &b"text"[..]),
            ("text/plain", &[0, 159, 146, 150][..]),
            ("text/plain", &b"cut \xc3"[..]),
        ] {
            let attachment = file(dir.path(), "a", content_type, content);
            assert_eq!(read_text(&attachment).await.unwrap(), None);
        }
        let attachment = file(dir.path(), "a", "text/plain", b"red\x1b[31m");
        let preview = read_text(&attachment).await.unwrap().unwrap();
        assert!(!preview.text.contains('\x1b'));
    }

    #[tokio::test]
    async fn test_read_text_reports_a_missing_file_of_any_type() {
        let dir = tempfile::tempdir().unwrap();
        let attachment = file(dir.path(), "a.png", "image/png", b"x");
        std::fs::remove_file(&attachment.storage_path).unwrap();
        let error = read_text(&attachment).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn test_store_then_remove_keeps_files_beside_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::connect(&dir.path().join("postblox.db"))
            .await
            .unwrap();
        let message_id = test_message_id(&pool).await;
        let attachments = [ParsedAttachment {
            filename: "../unsafe/name.txt".into(),
            content_type: "text/plain".into(),
            data: b"safe text".to_vec(),
            disposition: Disposition::Attachment,
            content_id: None,
        }];
        let root = attachment_root(&pool).await.unwrap();
        // SQLite gives the path without links, and on macOS the temporary
        // directory is behind one.
        let real = dir.path().canonicalize().unwrap();
        assert_eq!(root, real.join("attachments"));

        let mut tx = pool.begin().await.unwrap();
        store(&mut tx, &root, message_id, &attachments)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let stored = db::attachments::list_for_message(&pool, message_id)
            .await
            .unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].filename, "name.txt");
        assert_eq!(stored[0].storage_path, format!("{message_id}/001_name.txt"));
        let path = root.join(&stored[0].storage_path);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "safe text");
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1
        );

        remove_for_messages(&root, &[message_id, MessageId::new()]).await;
        assert!(!path.exists());
    }

    #[test]
    fn test_file_name_keeps_every_script_and_no_path() {
        for (name, expected) in [
            ("Rechnung März 2026.pdf", "Rechnung März 2026.pdf"),
            ("請求書.pdf", "請求書.pdf"),
            ("/etc/passwd", "passwd"),
            ("C:\\x\\a.txt", "a.txt"),
            ("..", "attachment.bin"),
            ("a/", "attachment.bin"),
            ("", "attachment.bin"),
            (".bashrc", "bashrc"),
            ("a\u{202e}b\n.txt", "ab .txt"),
        ] {
            assert_eq!(file_name(name), expected, "{name:?}");
        }
        let long = file_name(&"é".repeat(300));
        assert_eq!(long.len(), MAX_NAME_BYTES);
    }

    #[tokio::test]
    async fn test_attachment_root_in_memory_database_returns_no_store() {
        let pool = test_pool().await;
        let error = attachment_root(&pool).await.unwrap_err();
        assert!(matches!(error, AttachmentError::NoStore));
    }

    #[tokio::test]
    async fn test_export_copies_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let attachment = file(dir.path(), "source.txt", "text/plain", b"source");
        let destination = dir.path().join("destination.txt");
        export(&attachment, &destination).await.unwrap();
        assert_eq!(std::fs::read(&destination).unwrap(), b"source");

        let error = export(&attachment, &destination).await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
    }
}
