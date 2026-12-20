//! All commands of the mail program with their keys. Keys, hints, the help
//! and the list of commands come from this one table.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use Command::*;
use Place::*;

/// What the person can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Command {
    Down,
    Up,
    PageDown,
    PageUp,
    First,
    Last,
    Open,
    Back,
    Quit,
    Help,
    Commands,
    Goto,
    Search,
    ShowApprovals,
    Compose,
    Reply,
    ReplyAll,
    Forward,
    Archive,
    Trash,
    MoveTo,
    Spam,
    ToggleRead,
    ToggleStar,
    Select,
    Undo,
    NextConversation,
    PreviousConversation,
    NextMessage,
    PreviousMessage,
    Files,
    NextFile,
    PreviousFile,
    SaveAllFiles,
    Links,
    HideFromAgents,
    Unsubscribe,
    Approve,
    Deny,
    RuleForApproval,
    AcceptSender,
    BlockSender,
    DeleteDraft,
    AddRule,
    DeleteRule,
    SaveFile,
    OpenFile,
    Sync,
    Theme,
    SendDraft,
    SaveDraft,
    CloseDraft,
    DiscardDraft,
    NextField,
    PreviousField,
    AttachFile,
    RemoveFile,
    ChangeSender,
    ExternalEditor,
}

/// Where the keys go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Place {
    Inbox,
    /// Another folder, or a search.
    Conversations,
    Reader,
    File,
    Approvals,
    Senders,
    Drafts,
    Rules,
    Activity,
    Composer,
}

impl Place {
    pub(super) fn title(self) -> &'static str {
        match self {
            Inbox | Conversations => "Mail",
            Reader => "Conversation",
            File => "File",
            Approvals => "Approvals",
            Senders => "New senders",
            Drafts => "Drafts",
            Rules => "Rules for agents",
            Activity => "Activity",
            Composer => "Write",
        }
    }
}

pub(super) struct Entry {
    pub(super) command: Command,
    pub(super) keys: &'static [&'static str],
    pub(super) text: &'static str,
    pub(super) places: &'static [Place],
    /// Short text for the bottom line, if it belongs there.
    pub(super) hint: &'static str,
}

const LISTS: &[Place] = &[Inbox, Conversations];
const MAIL: &[Place] = &[Inbox, Conversations, Reader];
const ALL: &[Place] = &[
    Inbox,
    Conversations,
    Reader,
    File,
    Approvals,
    Senders,
    Drafts,
    Rules,
    Activity,
];
const NOT_ROOT: &[Place] = ALL.split_at(1).1;

const fn entry(
    command: Command,
    keys: &'static [&'static str],
    text: &'static str,
    places: &'static [Place],
    hint: &'static str,
) -> Entry {
    Entry {
        command,
        keys,
        text,
        places,
        hint,
    }
}

/// In the order of the help and of the bottom line.
#[rustfmt::skip]
pub(super) const TABLE: &[Entry] = &[
    entry(Open, &["enter"], "open", LISTS, ""),
    entry(Open, &["enter"], "change or send the draft", &[Drafts], "open"),
    entry(Open, &["enter"], "show or hide the message", &[Reader], ""),
    entry(Open, &["enter"], "show the mail of this address", &[Senders], "mail"),
    entry(Approve, &["y"], "approve the request", &[Approvals], "approve"),
    entry(Deny, &["n"], "deny the request", &[Approvals], "deny"),
    entry(RuleForApproval, &["a"], "always allow requests like this one", &[Approvals], "always allow"),
    entry(AcceptSender, &["y"], "accept the sender", &[Senders], "accept"),
    entry(BlockSender, &["n"], "block the sender; their mail goes to spam", &[Senders], "block"),
    entry(DeleteDraft, &["d"], "delete the draft", &[Drafts], "delete"),
    entry(AddRule, &["a"], "add a rule", &[Rules], "add"),
    entry(DeleteRule, &["d"], "delete the rule", &[Rules], "delete"),
    entry(SaveFile, &["s"], "save a copy of the file", &[File], "save"),
    entry(OpenFile, &["o"], "open the file with another program", &[File], "open"),
    entry(NextFile, &["n"], "next file of the message", &[File], "next"),
    entry(PreviousFile, &["p"], "previous file of the message", &[File], ""),
    entry(Reply, &["r"], "reply", MAIL, "reply"),
    entry(ReplyAll, &["R"], "reply to everybody", MAIL, ""),
    entry(Forward, &["f"], "forward", MAIL, ""),
    entry(Archive, &["e"], "archive", MAIL, "archive"),
    entry(Trash, &["d", "delete"], "move to the trash", MAIL, "trash"),
    entry(MoveTo, &["m"], "move to a folder", MAIL, ""),
    entry(Spam, &["!"], "move to spam", MAIL, ""),
    entry(ToggleRead, &["u"], "mark as unread or read", MAIL, ""),
    entry(ToggleStar, &["s"], "add or remove the star", MAIL, ""),
    entry(Select, &["x"], "select for a command on many conversations", LISTS, ""),
    entry(Files, &["o"], "show the files", &[Reader], ""),
    entry(SaveAllFiles, &["S"], "save all files of the message", &[Reader, File], ""),
    entry(Links, &["l"], "open a link", &[Reader], ""),
    entry(Unsubscribe, &["U"], "unsubscribe from the mailing list", &[Reader], ""),
    entry(HideFromAgents, &["h"], "hide mail with this person from agents", &[Reader], ""),
    entry(NextConversation, &["n"], "next conversation", &[Reader], ""),
    entry(PreviousConversation, &["p"], "previous conversation", &[Reader], ""),
    entry(NextMessage, &["J"], "next message of the conversation", &[Reader], ""),
    entry(PreviousMessage, &["K"], "previous message of the conversation", &[Reader], ""),
    entry(Undo, &["z"], "stop the last message, or undo the last change of mail", ALL, ""),
    entry(Compose, &["c"], "write a message", ALL, "write"),
    entry(Search, &["/"], "search", ALL, "search"),
    entry(Goto, &["g"], "go to a folder or a page", ALL, "go to"),
    entry(ShowApprovals, &["A"], "go to the requests of agents", ALL, ""),
    entry(Down, &["j", "down"], "down", ALL, ""),
    entry(Up, &["k", "up"], "up", ALL, ""),
    entry(PageDown, &["space", "pgdn", "ctrl-d"], "page down", ALL, ""),
    entry(PageUp, &["pgup", "ctrl-u"], "page up", ALL, ""),
    entry(First, &["home"], "to the start", ALL, ""),
    entry(Last, &["G", "end"], "to the end", ALL, ""),
    entry(Sync, &["ctrl-r"], "get new mail now", ALL, ""),
    entry(Theme, &["ctrl-t"], "change the colors", ALL, ""),
    entry(Commands, &[":"], "find a command by name", ALL, ""),
    entry(Help, &["?"], "show or hide this help", ALL, "help"),
    entry(Back, &["esc"], "end the selection", &[Inbox], ""),
    entry(Back, &["q", "esc", "left"], "back", NOT_ROOT, "back"),
    entry(Quit, &["q"], "quit", &[Inbox], "quit"),
    entry(Quit, &["ctrl-c"], "quit", ALL, ""),
    entry(SendDraft, &["ctrl-x"], "send", &[Composer], "send"),
    entry(CloseDraft, &["esc", "ctrl-c"], "save as a draft and close", &[Composer], "save and close"),
    entry(SaveDraft, &["ctrl-s"], "save as a draft", &[Composer], ""),
    entry(DiscardDraft, &["ctrl-d"], "delete the draft", &[Composer], ""),
    entry(NextField, &["tab"], "next field", &[Composer], "next"),
    entry(PreviousField, &["shift-tab"], "previous field", &[Composer], ""),
    entry(AttachFile, &["ctrl-a"], "attach a file", &[Composer], "attach"),
    entry(RemoveFile, &["ctrl-r"], "remove a file", &[Composer], ""),
    entry(ChangeSender, &["ctrl-f"], "send from another account", &[Composer], ""),
    entry(ExternalEditor, &["ctrl-e"], "write the text in $EDITOR", &[Composer], ""),
    entry(Undo, &["ctrl-z"], "stop the last message", &[Composer], ""),
    entry(Commands, &["ctrl-p"], "find a command by name", &[Composer], "commands"),
];

/// The entries that work in a place.
pub(super) fn at(place: Place) -> impl Iterator<Item = &'static Entry> {
    TABLE
        .iter()
        .filter(move |entry| entry.places.contains(&place))
}

/// The command of a key.
pub(super) fn find(place: Place, key: KeyEvent) -> Option<Command> {
    let name = key_name(key)?;
    at(place)
        .find(|entry| entry.keys.contains(&name.as_str()))
        .map(|entry| entry.command)
}

fn key_name(key: KeyEvent) -> Option<String> {
    let name = match key.code {
        KeyCode::Char(' ') => "space",
        KeyCode::Char(c) if key.modifiers.contains(KeyModifiers::CONTROL) => {
            return Some(format!("ctrl-{}", c.to_ascii_lowercase()));
        }
        KeyCode::Char(_) if key.modifiers.contains(KeyModifiers::ALT) => return None,
        KeyCode::Char(c) => return Some(c.into()),
        KeyCode::Enter => "enter",
        KeyCode::Esc => "esc",
        KeyCode::Up => "up",
        KeyCode::Down => "down",
        KeyCode::Left => "left",
        KeyCode::PageUp => "pgup",
        KeyCode::PageDown => "pgdn",
        KeyCode::Home => "home",
        KeyCode::End => "end",
        KeyCode::Tab => "tab",
        KeyCode::BackTab => "shift-tab",
        KeyCode::Delete => "delete",
        _ => return None,
    };
    Some(name.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_every_key_has_one_meaning_in_each_place() {
        for place in [ALL, &[Composer]].concat() {
            let mut seen = Vec::new();
            for key in at(place).flat_map(|entry| entry.keys) {
                assert!(!seen.contains(&key), "{place:?}: {key}");
                seen.push(key);
            }
        }
    }

    #[test]
    fn test_hints_fit_into_80_columns() {
        for place in [ALL, &[Composer]].concat() {
            let columns: usize = at(place)
                .filter(|entry| !entry.hint.is_empty())
                .map(|entry| entry.keys[0].len() + entry.hint.len() + 3)
                .sum();
            assert!(columns <= 80, "{place:?}: {columns}");
        }
    }

    #[test]
    fn test_find_uses_shift_control_and_special_keys() {
        let key = |code, modifiers| KeyEvent::new(code, modifiers);
        for (pressed, expected) in [
            (key(KeyCode::Char('r'), KeyModifiers::NONE), Some(Reply)),
            (key(KeyCode::Char('R'), KeyModifiers::SHIFT), Some(ReplyAll)),
            (key(KeyCode::Char('r'), KeyModifiers::CONTROL), Some(Sync)),
            (key(KeyCode::Char('r'), KeyModifiers::ALT), None),
            (key(KeyCode::Char(' '), KeyModifiers::NONE), Some(PageDown)),
            (key(KeyCode::F(1), KeyModifiers::NONE), None),
        ] {
            assert_eq!(find(Conversations, pressed), expected, "{pressed:?}");
        }
    }

    #[test]
    fn test_every_page_can_be_left_and_moved_in() {
        for place in ALL {
            assert!(at(*place).any(|entry| entry.command == Down));
            assert!(at(*place).any(|entry| matches!(entry.command, Back | Quit)));
        }
    }
}
