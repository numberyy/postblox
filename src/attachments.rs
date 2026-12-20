//! Attachment persistence, preview, and export helpers.
//!
//! Bridges the parser output ([`crate::mail::parser::ParsedAttachment`])
//! and the on-disk attachment store rooted under the configured data
//! directory. Persists rows through [`crate::db::attachments`], enforces
//! the 25 MiB per-attachment limit from `CLAUDE.md`, and renders bounded
//! UTF-8 previews capped at [`PREVIEW_LIMIT_BYTES`]. Filenames are
//! sanitised before they touch the filesystem so untrusted MIME headers
//! cannot escape the storage root.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::db::{self, DbError};
use crate::mail::parser::{Disposition, ParsedAttachment};
use crate::models::{Attachment, AttachmentDisposition, AttachmentId, MessageId};

/// Maximum bytes returned in an inline attachment preview.
pub const PREVIEW_LIMIT_BYTES: usize = 16 * 1024;
const MAX_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;

/// Error returned by attachment persistence, preview, and export
/// helpers.
#[derive(Debug, Error)]
pub enum AttachmentError {
    /// Attachment exceeded the per-attachment size limit.
    #[error("attachment '{filename}' exceeds {limit} byte limit")]
    TooLarge {
        /// Name of the offending attachment.
        filename: String,
        /// Configured byte limit.
        limit: usize,
    },
    /// Computed storage path could not be resolved on the filesystem.
    #[error("invalid attachment path: {}", path.display())]
    BadPath {
        /// Path that failed to resolve.
        path: PathBuf,
    },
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

/// Bounded, agent-friendly preview of an attachment's contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentPreview {
    /// Database row describing the previewed attachment.
    pub attachment: Attachment,
    /// Inline UTF-8 text payload, when one could be rendered.
    pub inline_text: Option<String>,
    /// Human-readable summary message for the preview.
    pub message: String,
    /// Whether the inline text was truncated to fit the preview cap.
    pub truncated: bool,
    /// Number of bytes returned in `inline_text`.
    pub preview_bytes: usize,
}

/// Result of an attachment export to a caller-supplied destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentExport {
    /// Identifier of the exported attachment.
    pub attachment_id: AttachmentId,
    /// Filesystem path the bytes were written to.
    pub destination_path: String,
    /// Number of bytes copied.
    pub bytes_copied: u64,
}

pub(crate) fn guess_content_type_for_path(path: &Path) -> String {
    mime_guess::from_path(path)
        .first_raw()
        .unwrap_or("application/octet-stream")
        .to_string()
}

/// Persist parsed attachments for `message_id` to the on-disk store and
/// insert the matching rows via [`crate::db::attachments`].
///
/// # Errors
///
/// Returns:
/// - [`AttachmentError::TooLarge`] if any attachment exceeds the 25 MiB
///   per-attachment limit defined by `CLAUDE.md`.
/// - [`AttachmentError::BadPath`] if the computed storage path has no
///   parent directory to create.
/// - [`AttachmentError::Io`] if creating the directory or writing the
///   bytes fails (including the `create_new` collision when a file with
///   the same name already exists).
/// - [`AttachmentError::Db`] wrapping [`crate::db::DbError`] if the row
///   insert or the `PRAGMA database_list` lookup used to derive the
///   storage root fails.
pub async fn persist_parsed_for_message(
    pool: &SqlitePool,
    message_id: MessageId,
    attachments: &[ParsedAttachment],
) -> Result<Vec<Attachment>, AttachmentError> {
    if attachments.is_empty() {
        return Ok(Vec::new());
    }

    let root = attachment_root(pool).await?;
    let mut stored = Vec::with_capacity(attachments.len());
    for (index, attachment) in attachments.iter().enumerate() {
        if attachment.data.len() > MAX_ATTACHMENT_BYTES {
            return Err(AttachmentError::TooLarge {
                filename: attachment.filename.clone(),
                limit: MAX_ATTACHMENT_BYTES,
            });
        }

        let path = stored_attachment_path(&root, message_id, index, &attachment.filename);
        write_new_file(&path, &attachment.data).await?;
        let row = db::attachments::create(
            pool,
            &db::attachments::NewAttachment {
                message_id,
                filename: sanitize_filename(&attachment.filename),
                content_type: attachment.content_type.clone(),
                content_id: attachment.content_id.clone(),
                size_bytes: attachment.data.len() as i64,
                disposition: match attachment.disposition {
                    Disposition::Inline => AttachmentDisposition::Inline,
                    Disposition::Attachment => AttachmentDisposition::Attachment,
                },
                storage_path: path.display().to_string(),
            },
        )
        .await?;
        stored.push(row);
    }
    Ok(stored)
}

/// Render a bounded inline preview for `attachment`, capped at
/// [`PREVIEW_LIMIT_BYTES`].
///
/// # Errors
///
/// Returns [`std::io::Error`] if `attachment.storage_path` cannot be
/// opened or read. Non-text or non-UTF-8 content is reported through
/// the returned [`AttachmentPreview`] (with `inline_text = None`), not
/// as an error.
pub async fn preview_attachment(
    attachment: Attachment,
) -> Result<AttachmentPreview, std::io::Error> {
    if !is_text_like(&attachment.content_type) {
        return Ok(AttachmentPreview {
            message: format!(
                "No inline preview for {} attachment ({} bytes)",
                attachment.content_type, attachment.size_bytes
            ),
            attachment,
            inline_text: None,
            truncated: false,
            preview_bytes: 0,
        });
    }

    let mut file = tokio::fs::File::open(&attachment.storage_path).await?;
    let mut buf = vec![0; PREVIEW_LIMIT_BYTES + 1];
    let read = file.read(&mut buf).await?;
    // The buffer is PREVIEW_LIMIT_BYTES + 1, so reading past the cap is the
    // authoritative "there's more" signal — don't trust the DB size_bytes,
    // which can disagree with the on-disk length.
    let truncated = read > PREVIEW_LIMIT_BYTES;
    buf.truncate(read.min(PREVIEW_LIMIT_BYTES));

    // When we cut at a fixed byte offset a multibyte codepoint can straddle
    // the boundary; that must not make a valid UTF-8 file look non-UTF-8.
    // Keep the longest valid prefix when truncated; only a genuine encoding
    // error on an untruncated read is reported as "not valid UTF-8".
    let inline = match std::str::from_utf8(&buf) {
        Ok(text) => Some(text.to_string()),
        Err(e) if truncated && e.valid_up_to() > 0 => {
            // `..valid_up_to()` is valid UTF-8 by definition, so this never
            // panics and decodes multibyte codepoints correctly.
            Some(
                std::str::from_utf8(&buf[..e.valid_up_to()])
                    .unwrap()
                    .to_string(),
            )
        }
        Err(_) => None,
    };

    match inline {
        Some(text) => Ok(AttachmentPreview {
            attachment,
            preview_bytes: text.len(),
            inline_text: Some(text),
            message: if truncated {
                format!("Inline UTF-8 preview (first {PREVIEW_LIMIT_BYTES} bytes)")
            } else {
                "Inline UTF-8 preview".into()
            },
            truncated,
        }),
        None => Ok(AttachmentPreview {
            message: format!(
                "No inline preview: {} attachment is not valid UTF-8",
                attachment.content_type
            ),
            attachment,
            inline_text: None,
            truncated: false,
            preview_bytes: 0,
        }),
    }
}

/// Copy the stored bytes of `attachment` to `destination_path`,
/// refusing to overwrite an existing file.
///
/// # Errors
///
/// Returns [`std::io::Error`] if:
/// - `destination_path` already exists ([`std::io::ErrorKind::AlreadyExists`]).
/// - The destination's parent directory does not exist
///   ([`std::io::ErrorKind::NotFound`]).
/// - Opening `attachment.storage_path`, creating the destination, or
///   copying/flushing the bytes fails for any other IO reason.
pub async fn export_attachment(
    attachment: &Attachment,
    destination_path: &Path,
) -> Result<AttachmentExport, std::io::Error> {
    // No exists()/parent.exists() pre-checks: `create_new(true)` returns
    // `AlreadyExists` atomically and `open` returns `NotFound` for a
    // missing parent, so the pre-checks only added a TOCTOU window and two
    // redundant syscalls. The caller maps these ErrorKinds to messages.
    let mut source = tokio::fs::File::open(&attachment.storage_path).await?;
    let mut destination = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination_path)
        .await?;
    let bytes_copied = tokio::io::copy(&mut source, &mut destination).await?;
    destination.flush().await?;

    Ok(AttachmentExport {
        attachment_id: attachment.id,
        destination_path: destination_path.display().to_string(),
        bytes_copied,
    })
}

/// Directory that holds attachment files: `POSTBLOX_ATTACHMENTS` when set,
/// otherwise `attachments/` beside the database file.
///
/// An in-memory database has no directory of its own, so the caller must
/// name one. Guessing the user's data directory here once filled it with
/// files from test runs.
async fn attachment_root(pool: &SqlitePool) -> Result<PathBuf, AttachmentError> {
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

fn stored_attachment_path(
    root: &Path,
    message_id: MessageId,
    index: usize,
    filename: &str,
) -> PathBuf {
    root.join(message_id.to_string()).join(format!(
        "{:03}_{}",
        index + 1,
        sanitize_filename(filename)
    ))
}

fn sanitize_filename(filename: &str) -> String {
    let leaf = Path::new(filename)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(filename);
    let mut out = String::new();
    for ch in leaf.chars().take(120) {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | ' ') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let out = out.trim_matches(['.', ' ']).trim();
    if out.is_empty() {
        "attachment.bin".into()
    } else {
        out.to_string()
    }
}

async fn write_new_file(path: &Path, bytes: &[u8]) -> Result<(), AttachmentError> {
    let parent = path.parent().ok_or_else(|| AttachmentError::BadPath {
        path: path.to_path_buf(),
    })?;
    tokio::fs::create_dir_all(parent).await?;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await?;
    file.write_all(bytes).await?;
    file.flush().await?;
    Ok(())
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
    use crate::db::{accounts, folders, messages, test_pool};
    use crate::models::{AddressList, AuthKind, FolderRole, MessageFlags};
    use chrono::Utc;
    use uuid::Uuid;

    async fn message_id_for_test(pool: &SqlitePool) -> MessageId {
        let account = accounts::create(
            pool,
            &accounts::NewAccount {
                email: format!("u-{}@x.com", Uuid::new_v4()),
                display_name: None,
                auth_kind: AuthKind::Password,
                imap_host: "imap.example.com".into(),
                imap_port: 993,
                imap_use_tls: true,
                smtp_host: "smtp.example.com".into(),
                smtp_port: 465,
                smtp_use_tls: true,
                smtp_starttls: false,
            },
        )
        .await
        .unwrap();
        let folder = folders::create(
            pool,
            &folders::NewFolder {
                account_id: account.id,
                name: "INBOX".into(),
                delimiter: "/".into(),
                role: FolderRole::Inbox,
                selectable: true,
            },
        )
        .await
        .unwrap();
        messages::create(
            pool,
            &messages::NewMessage {
                account_id: account.id,
                folder_id: folder.id,
                thread_id: None,
                uid: 1,
                message_id_header: Some("attachment-test@example.com".into()),
                in_reply_to: None,
                references_header: None,
                from_addr: "alice@example.com".into(),
                to_addrs: AddressList::from(vec!["bob@example.com"]),
                cc_addrs: AddressList::default(),
                bcc_addrs: AddressList::default(),
                reply_to: None,
                subject: Some("attached".into()),
                snippet: None,
                text_body: Some("body".into()),
                html_body: None,
                raw_size: 1,
                flags: MessageFlags::default(),
                internal_date: Utc::now(),
                sent_at: None,
            },
        )
        .await
        .unwrap()
        .id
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
    async fn test_preview_text_caps_utf8_and_marks_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("long.txt");
        let content = "a".repeat(PREVIEW_LIMIT_BYTES + 4);
        tokio::fs::write(&path, content.as_bytes()).await.unwrap();
        let attachment = Attachment {
            id: AttachmentId::new(),
            message_id: MessageId::new(),
            filename: "long.txt".into(),
            content_type: "text/plain".into(),
            content_id: None,
            size_bytes: content.len() as i64,
            disposition: AttachmentDisposition::Attachment,
            storage_path: path.display().to_string(),
            created_at: Utc::now(),
        };

        let preview = preview_attachment(attachment).await.unwrap();

        assert_eq!(preview.inline_text.unwrap().len(), PREVIEW_LIMIT_BYTES);
        assert!(preview.truncated);
    }

    #[tokio::test]
    async fn test_preview_text_truncation_split_multibyte_char_stays_valid_utf8() {
        // A valid UTF-8 file whose multibyte char straddles the byte cap
        // must still preview as truncated text, NOT be reported non-UTF-8.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unicode.txt");
        // "é" is 2 bytes; fill exactly to the cap so the next char's first
        // byte lands at the boundary and its continuation byte is cut.
        let mut content = "a".repeat(PREVIEW_LIMIT_BYTES - 1);
        content.push('é');
        content.push('é');
        tokio::fs::write(&path, content.as_bytes()).await.unwrap();
        let attachment = Attachment {
            id: AttachmentId::new(),
            message_id: MessageId::new(),
            filename: "unicode.txt".into(),
            content_type: "text/plain".into(),
            content_id: None,
            size_bytes: content.len() as i64,
            disposition: AttachmentDisposition::Attachment,
            storage_path: path.display().to_string(),
            created_at: Utc::now(),
        };

        let preview = preview_attachment(attachment).await.unwrap();

        let text = preview
            .inline_text
            .expect("valid UTF-8 prefix should preview");
        assert!(preview.truncated);
        // The trailing split codepoint is dropped; the valid prefix remains.
        assert!(text.starts_with(&"a".repeat(PREVIEW_LIMIT_BYTES - 1)));
        assert!(std::str::from_utf8(text.as_bytes()).is_ok());
    }

    #[tokio::test]
    async fn test_preview_binary_refuses_inline_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("img.png");
        tokio::fs::write(&path, [0, 159, 146, 150]).await.unwrap();
        let attachment = Attachment {
            id: AttachmentId::new(),
            message_id: MessageId::new(),
            filename: "img.png".into(),
            content_type: "image/png".into(),
            content_id: None,
            size_bytes: 4,
            disposition: AttachmentDisposition::Attachment,
            storage_path: path.display().to_string(),
            created_at: Utc::now(),
        };

        let preview = preview_attachment(attachment).await.unwrap();

        assert!(preview.inline_text.is_none());
        assert!(preview.message.contains("No inline preview"));
    }

    #[tokio::test]
    async fn test_persist_parsed_for_message_saves_bytes_beside_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let pool = crate::db::connect(&dir.path().join("postblox.db"))
            .await
            .unwrap();
        let message_id = message_id_for_test(&pool).await;
        let attachments = vec![ParsedAttachment {
            filename: "../unsafe/name.txt".into(),
            content_type: "text/plain".into(),
            data: b"safe text".to_vec(),
            disposition: Disposition::Attachment,
            content_id: None,
        }];

        let stored = persist_parsed_for_message(&pool, message_id, &attachments)
            .await
            .unwrap();

        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].filename, "name.txt");
        assert!(Path::new(&stored[0].storage_path).starts_with(dir.path().join("attachments")));
        assert_eq!(
            tokio::fs::read_to_string(&stored[0].storage_path)
                .await
                .unwrap(),
            "safe text"
        );
    }

    #[tokio::test]
    async fn test_persist_parsed_for_message_in_memory_database_returns_no_store() {
        let pool = test_pool().await;
        let message_id = message_id_for_test(&pool).await;
        let attachments = vec![ParsedAttachment {
            filename: "name.txt".into(),
            content_type: "text/plain".into(),
            data: b"text".to_vec(),
            disposition: Disposition::Attachment,
            content_id: None,
        }];

        let err = persist_parsed_for_message(&pool, message_id, &attachments)
            .await
            .unwrap_err();

        assert!(matches!(err, AttachmentError::NoStore));
    }

    #[tokio::test]
    async fn test_export_refuses_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.txt");
        let destination = dir.path().join("destination.txt");
        tokio::fs::write(&source, b"source").await.unwrap();
        tokio::fs::write(&destination, b"existing").await.unwrap();
        let attachment = Attachment {
            id: AttachmentId::new(),
            message_id: MessageId::new(),
            filename: "source.txt".into(),
            content_type: "text/plain".into(),
            content_id: None,
            size_bytes: 6,
            disposition: AttachmentDisposition::Attachment,
            storage_path: source.display().to_string(),
            created_at: Utc::now(),
        };

        let err = export_attachment(&attachment, &destination)
            .await
            .unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(
            tokio::fs::read_to_string(&destination).await.unwrap(),
            "existing"
        );
    }
}
