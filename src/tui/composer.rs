//! The page for writing a message.

use crossterm::event::KeyEvent;

use super::text::Editor;
use crate::mail::{parse_addresses, Prefill};
use crate::models::{AccountId, Attachment, DraftId, SendState};
use crate::ops::{AttachmentSource, DraftPatch, DraftView, Op, ReplySource};

/// A field of the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Field {
    To,
    Cc,
    Bcc,
    Subject,
    Text,
}

impl Field {
    const ALL: [Self; 5] = [Self::To, Self::Cc, Self::Bcc, Self::Subject, Self::Text];

    /// The fields with one line.
    pub(super) const LINES: &[Self] = Self::ALL.split_at(4).0;

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::To => "To",
            Self::Cc => "Cc",
            Self::Bcc => "Bcc",
            Self::Subject => "Subject",
            Self::Text => "Text",
        }
    }
}

/// A file of the message.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct File {
    pub(super) name: String,
    /// Not known before the daemon read the file.
    pub(super) size: Option<i64>,
    source: AttachmentSource,
}

#[derive(Debug, Clone, PartialEq)]
struct Content {
    lines: [String; 4],
    text: String,
    files: Vec<File>,
}

/// What happens after a draft is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AfterSave {
    Stay,
    Close,
    Send,
}

/// A message in work.
#[derive(Debug)]
pub(super) struct Composer {
    /// Known after the first save.
    pub(super) draft: Option<DraftId>,
    pub(super) account: AccountId,
    reply: Option<ReplySource>,
    lines: [Editor; 4],
    pub(super) text: Editor,
    pub(super) files: Vec<File>,
    pub(super) field: Field,
    /// What the daemon has, or the first content.
    saved: Content,
    /// What the daemon is storing now. The person can write on.
    saving: Option<(Content, AfterSave)>,
    /// A draft that was sent, or may have been sent, does not change.
    locked: Option<Box<DraftView>>,
}

impl Composer {
    fn open(
        account: AccountId,
        lines: [String; 4],
        text: String,
        files: Vec<File>,
        field: Field,
    ) -> Self {
        Self {
            draft: None,
            account,
            reply: None,
            saved: Content {
                lines: lines.clone(),
                text: text.clone(),
                files: files.clone(),
            },
            lines: lines.map(Editor::line),
            text: Editor::lines(text),
            files,
            field,
            saving: None,
            locked: None,
        }
    }

    /// An empty message.
    pub(super) fn new(account: AccountId) -> Self {
        let lines = Default::default();
        Self::open(account, lines, String::new(), Vec::new(), Field::To)
    }

    /// A reply or forward. The cursor is above the original text.
    pub(super) fn answer(
        account: AccountId,
        source: ReplySource,
        prefill: Prefill,
        files: Vec<Attachment>,
    ) -> Self {
        let field = match prefill.to.is_empty() {
            true => Field::To,
            false => Field::Text,
        };
        let files = files.into_iter().map(|file| File {
            name: file.filename,
            size: Some(file.size_bytes),
            source: AttachmentSource::Id(file.id.0),
        });
        let lines = [
            prefill.to.join(", "),
            prefill.cc.join(", "),
            String::new(),
            prefill.subject,
        ];
        let text = format!("\n\n{}", prefill.quote);
        Self {
            reply: Some(ReplySource {
                include_original: false,
                ..source
            }),
            ..Self::open(account, lines, text, files.collect(), field)
        }
    }

    /// A stored draft.
    pub(super) fn edit(view: DraftView) -> Self {
        let draft = &view.draft;
        let lines = [
            draft.to_addrs.as_slice().join(", "),
            draft.cc_addrs.as_slice().join(", "),
            draft.bcc_addrs.as_slice().join(", "),
            draft.subject.clone().unwrap_or_default(),
        ];
        let text = draft.text_body.clone().unwrap_or_default();
        let files = stored_files(&view);
        Self {
            draft: Some(draft.id),
            ..Self::open(draft.account_id, lines, text, files, Field::Text)
        }
        .lock(view)
    }

    fn lock(mut self, view: DraftView) -> Self {
        self.locked = view.draft.send_state.is_some().then(|| view.into());
        self
    }

    /// The stored draft, if it can not change, and the reason for that.
    pub(super) fn locked(&self) -> Option<(&DraftView, &'static str)> {
        let view = self.locked.as_deref()?;
        let reason = match view.draft.send_state? {
            SendState::Unknown => {
                "The result of the last sending is not known, so this message does not change. \
                 Look in Sent. Then send it again (ctrl-x) or delete it (ctrl-d)"
            }
            SendState::Sent => {
                "This message was sent, but the server has no copy. Delete it (ctrl-d) when you \
                 do not need it"
            }
            SendState::Sending => "This message is being sent",
        };
        Some((view, reason))
    }

    pub(super) fn line(&self, field: Field) -> &Editor {
        self.lines.get(field as usize).unwrap_or(&self.text)
    }

    fn editor(&mut self) -> &mut Editor {
        let line = self.lines.get_mut(self.field as usize);
        line.unwrap_or(&mut self.text)
    }

    pub(super) fn key(&mut self, key: KeyEvent, columns: usize) {
        let is_used = self.editor().key(key, columns);
        if !is_used && key.code == crossterm::event::KeyCode::Enter {
            self.next_field(1);
        }
    }

    pub(super) fn paste(&mut self, text: &str) {
        self.editor().insert(text);
    }

    pub(super) fn next_field(&mut self, step: usize) {
        let all = Field::ALL;
        self.field = all[(self.field as usize + step) % all.len()];
    }

    pub(super) fn previous_field(&mut self) {
        self.next_field(Field::LINES.len());
    }

    pub(super) fn attach(&mut self, path: std::path::PathBuf) {
        let name = path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        self.files.push(File {
            name,
            size: None,
            source: AttachmentSource::Path(path),
        });
    }

    fn content(&self) -> Content {
        Content {
            lines: std::array::from_fn(|index| self.lines[index].text().into()),
            text: self.text.text().into(),
            files: self.files.clone(),
        }
    }

    /// Whether the daemon does not have the newest content.
    pub(super) fn is_changed(&self) -> bool {
        self.content() != self.saved
    }

    pub(super) fn is_saving(&self) -> bool {
        self.saving.is_some()
    }

    /// Say what happens after the save that runs now.
    pub(super) fn then(&mut self, after: AfterSave) {
        if let Some((_, planned)) = &mut self.saving {
            *planned = after;
        }
    }

    /// Whether a mail server can read the recipients. A draft can be stored
    /// before that.
    pub(super) fn check_recipients(&self) -> Result<(), String> {
        for field in [Field::To, Field::Cc, Field::Bcc] {
            if parse_addresses(self.line(field).text()).is_none() {
                let label = field.label();
                return Err(format!("{label} has text that is not an address"));
            }
        }
        Ok(())
    }

    /// The request that stores the message.
    pub(super) fn save(&mut self, after: AfterSave) -> Op {
        let content = self.content();
        let [to, cc, bcc, subject] = content.lines.clone();
        let patch = DraftPatch {
            to: Some(vec![to]),
            cc: Some(vec![cc]),
            bcc: Some(vec![bcc]),
            subject: Some(subject),
            text: Some(content.text.clone()),
            attachments: Some(self.files.iter().map(|file| file.source.clone()).collect()),
        };
        self.saving = Some((content, after));
        match self.draft {
            Some(id) => Op::DraftUpdate { id, content: patch },
            None => Op::DraftCreate {
                account: Some(self.account.to_string()),
                reply: self.reply,
                content: patch,
            },
        }
    }

    /// The daemon stored the message. Returns what happens now.
    pub(super) fn saved(&mut self, view: &DraftView) -> AfterSave {
        self.draft = Some(view.draft.id);
        let Some((content, after)) = self.saving.take() else {
            return AfterSave::Stay;
        };
        let stored = stored_files(view);
        let sent = content.files.iter().zip(&stored);
        for (file, (sent, stored)) in self.files.iter_mut().zip(sent) {
            if file == sent {
                *file = stored.clone();
            }
        }
        self.saved = Content {
            files: stored,
            ..content
        };
        after
    }

    pub(super) fn save_failed(&mut self) {
        self.saving = None;
    }
}

fn stored_files(view: &DraftView) -> Vec<File> {
    let file = |file: &crate::models::DraftAttachment| File {
        name: file.filename.clone(),
        size: Some(file.size_bytes),
        source: AttachmentSource::Id(file.id),
    };
    view.attachments.iter().map(file).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::ReplyKind;
    use crate::models::{DraftAttachment, MessageId};
    use crate::tui::tests::draft;
    use crossterm::event::KeyCode;

    fn type_text(composer: &mut Composer, text: &str) {
        for c in text.chars() {
            composer.key(KeyEvent::from(KeyCode::Char(c)), 80);
        }
    }

    #[test]
    fn test_new_message_moves_through_the_fields() {
        let mut composer = Composer::new(AccountId::new());
        assert!(!composer.is_changed());
        type_text(
            &mut composer,
            "\"Ann, Lee\" <ann@example.com>, bob@example.com",
        );
        composer.key(KeyEvent::from(KeyCode::Enter), 80);
        assert_eq!(composer.field, Field::Cc);
        composer.previous_field();
        composer.previous_field();
        assert_eq!(composer.field, Field::Text);
        type_text(&mut composer, "Hi");
        composer.key(KeyEvent::from(KeyCode::Enter), 80);
        assert_eq!(composer.text.text(), "Hi\n");
        assert!(composer.is_changed());
        assert_eq!(composer.check_recipients(), Ok(()));
        let Op::DraftCreate { content, .. } = composer.save(AfterSave::Stay) else {
            panic!("expected a new draft");
        };
        let to = "\"Ann, Lee\" <ann@example.com>, bob@example.com";
        assert_eq!(content.to.unwrap(), [to]);
    }

    #[test]
    fn test_recipient_without_an_address_is_stored_but_not_sent() {
        let mut composer = Composer::new(AccountId::new());
        type_text(&mut composer, "ann@example.com, bob");
        let error = composer.check_recipients().unwrap_err();
        assert!(error.starts_with("To "), "{error}");
        let Op::DraftCreate { content, .. } = composer.save(AfterSave::Close) else {
            panic!("expected a new draft");
        };
        assert_eq!(content.to.unwrap(), ["ann@example.com, bob"]);
    }

    #[test]
    fn test_saved_keeps_what_came_during_the_save() {
        let mut composer = Composer::new(AccountId::new());
        composer.attach("/a/one.txt".into());
        type_text(&mut composer, "ann@example.com");
        composer.save(AfterSave::Stay);
        composer.then(AfterSave::Close);
        composer.attach("/a/two.txt".into());
        composer.previous_field();
        composer.paste("late");

        let mut view = draft(composer.account, "ann@example.com");
        view.attachments = vec![DraftAttachment {
            id: uuid::Uuid::new_v4(),
            draft_id: view.draft.id,
            filename: "one.txt".into(),
            content_type: "text/plain".into(),
            size_bytes: 5,
            source_path: None,
            created_at: chrono::Utc::now(),
        }];
        assert_eq!(composer.saved(&view), AfterSave::Close);
        assert!(composer.is_changed());
        let Op::DraftUpdate { id, content } = composer.save(AfterSave::Close) else {
            panic!("expected the same draft");
        };
        assert_eq!(id, view.draft.id);
        assert_eq!(content.text.unwrap(), "late");
        assert_eq!(
            content.attachments.unwrap(),
            [
                AttachmentSource::Id(view.attachments[0].id),
                AttachmentSource::Path("/a/two.txt".into())
            ]
        );
    }

    #[test]
    fn test_save_without_later_changes_leaves_nothing_to_save() {
        let mut composer = Composer::new(AccountId::new());
        type_text(&mut composer, "ann@example.com");
        composer.save(AfterSave::Send);
        let view = draft(composer.account, "ann@example.com");
        assert_eq!(composer.saved(&view), AfterSave::Send);
        assert!(!composer.is_changed() && !composer.is_saving());
        type_text(&mut composer, "x");
        composer.save(AfterSave::Stay);
        composer.save_failed();
        assert!(composer.is_changed() && !composer.is_saving());
    }

    #[test]
    fn test_draft_with_a_send_result_is_locked() {
        let mut view = draft(AccountId::new(), "ann@example.com");
        assert!(Composer::edit(view.clone()).locked().is_none());
        for state in [SendState::Unknown, SendState::Sent, SendState::Sending] {
            view.draft.send_state = Some(state);
            let composer = Composer::edit(view.clone());
            assert_eq!(composer.locked().unwrap().0, &view);
        }
    }

    #[test]
    fn test_answer_starts_above_the_original_text() {
        let source = ReplySource {
            message_id: MessageId::new(),
            kind: ReplyKind::Reply,
            include_original: true,
        };
        let prefill = Prefill {
            to: vec!["ann@example.com".into()],
            cc: Vec::new(),
            subject: "Re: Plan".into(),
            quote: "> old".into(),
            in_reply_to: None,
            references: None,
        };
        let mut composer = Composer::answer(AccountId::new(), source, prefill, Vec::new());
        assert_eq!(composer.field, Field::Text);
        assert!(!composer.is_changed());
        type_text(&mut composer, "new");
        assert_eq!(composer.text.text(), "new\n\n> old");
        let Op::DraftCreate { reply, .. } = composer.save(AfterSave::Stay) else {
            panic!("expected a new draft");
        };
        assert!(!reply.unwrap().include_original);
    }
}
