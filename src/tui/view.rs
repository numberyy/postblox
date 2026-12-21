//! Draws the state on the screen.

use std::ops::Range;

use chrono::{DateTime, Datelike, Local, Utc};
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};
use ratatui::Frame;
use serde::Deserialize;

use super::app::{App, FileLook, FileView, Overlay, Page, Picker, Prompt};
use super::commands::{self, Place, TABLE};
use super::composer::{Composer, Field};
use super::mail_list::{has_flag, Conversation, Source, State, FLAGGED, SEEN};
use super::rows::Rows;
use super::rules;
use super::text::{self, cut, fit, width, wrap};
use super::theme::Theme;
use crate::mail::unsubscribe::Unsubscribe;
use crate::models::{Approval, ApprovalState, AttachmentDisposition, AuditEntry, FolderRole};
use crate::ops::{DraftView, MessageView, Preview};

/// Text without an account.
pub(super) const NO_ACCOUNT: &str =
    "There is no account yet. Quit and run: postblox account add you@example.com";

/// Widest line of text that is easy to read.
const READING_COLUMNS: usize = 96;

/// From this width on, the list stays beside an open conversation.
const WIDE_COLUMNS: u16 = 150;

const LIST_COLUMNS: u16 = 56;

const FIELD_COLUMNS: u16 = 10;

/// Files that the head of a message names.
const FILES_IN_HEAD: usize = 5;

pub(super) fn draw(frame: &mut Frame<'_>, app: &mut App) {
    let theme = app.theme.theme();
    let area = frame.area();
    frame.render_widget(Block::new().style(theme.text), area);
    if area.height < 5 || area.width < 20 {
        app.look_away();
        let text = Paragraph::new("The window is too small").style(theme.text);
        frame.render_widget(text, area);
        return;
    }
    let bottom = bottom_lines(app, &theme, area.width as usize);
    let (top, rest) = split_top(area, 1);
    let (body, foot) = split_top(rest, rest.height - bottom.len() as u16);
    draw_top(frame, top, app, &theme);
    frame.render_widget(Paragraph::new(bottom).style(theme.status), foot);

    if app.composer.is_some() {
        draw_composer(frame, body, app, &theme);
    } else if app.file.is_some() {
        draw_file(frame, body, app, &theme);
    } else {
        match app.page {
            Page::Mail => draw_mail(frame, body, app, &theme),
            Page::Approvals => draw_approvals(frame, body, app, &theme),
            Page::Senders | Page::Drafts | Page::Rules | Page::Activity => {
                draw_list(frame, body, app, &theme);
            }
        }
    }
    draw_overlay(frame, area, app, &theme);
    if app.overlay.is_some() || app.place() != Place::Approvals {
        app.look_away();
    }
}

fn split_top(area: Rect, height: u16) -> (Rect, Rect) {
    let height = height.min(area.height);
    let top = Rect { height, ..area };
    let rest = Rect {
        y: area.y + height,
        height: area.height - height,
        ..area
    };
    (top, rest)
}

fn split_left(area: Rect, columns: u16) -> (Rect, Rect) {
    let width = columns.min(area.width);
    let left = Rect { width, ..area };
    let rest = Rect {
        x: area.x + width,
        width: area.width - width,
        ..area
    };
    (left, rest)
}

// ----------------------------------------------------------------------
// First and last line
// ----------------------------------------------------------------------

fn draw_top(frame: &mut Frame<'_>, area: Rect, app: &App, theme: &Theme) {
    let title = match app.place() {
        Place::Inbox | Place::Conversations | Place::Reader => mail_title(app),
        place => place.title().into(),
    };
    let mut right = Vec::new();
    let mut add = |text: String, style: Style| {
        right.push(Span::styled(text, style));
        right.push(Span::styled(" ", theme.status));
    };
    if !app.is_connected {
        add(" connecting to the daemon ... ".into(), theme.error);
    }
    match app.waiting_approvals() {
        0 => {}
        1 => add(" 1 approval: A ".into(), theme.command),
        number => add(format!(" {number} approvals: A "), theme.command),
    }
    if let Some(account) = app.broken_accounts().next() {
        let error = account.sync_error.as_deref().unwrap_or("the sync failed");
        add(
            format!(" {}: {} ", account.email, cut(error, 40)),
            theme.error,
        );
    }
    match app.senders.items.len() {
        0 => {}
        1 => add("1 new sender".into(), theme.status),
        number => add(format!("{number} new senders"), theme.status),
    }
    let columns = area.width as usize;
    let right_columns: usize = right.iter().map(|span| width(&span.content)).sum();
    let left = format!(" {title}");
    let left = fit(&left, columns.saturating_sub(right_columns));
    let mut spans = vec![Span::styled(left, theme.status_key())];
    spans.extend(right);
    frame.render_widget(Paragraph::new(Line::from(spans)).style(theme.status), area);
}

fn mail_title(app: &App) -> String {
    let folders = app.folders.iter().filter(|view| match &app.mail.source {
        Source::Inbox => view.folder.role == FolderRole::Inbox,
        Source::Folder { id, .. } => view.folder.id == *id,
        Source::Search(_) => false,
    });
    let unread: i64 = folders.map(|view| view.counts.unread).sum();
    let mut title = app.mail.source.title();
    if unread > 0 {
        title.push_str(&format!("  {unread} unread"));
    }
    match app.mail.selected() {
        0 => {}
        number => title.push_str(&format!("  {number} selected")),
    }
    title
}

fn bottom_lines(app: &App, theme: &Theme, columns: usize) -> Vec<Line<'static>> {
    let held = app.held().map(|(seconds, title)| {
        let key = match app.place() {
            Place::Composer => "ctrl-z",
            _ => "z",
        };
        let text = format!(" {key} stops it, {seconds} s: {title}");
        Line::styled(fit(&text, columns), theme.command)
    });
    let mut lines = match &app.notice {
        None if held.is_some() => Vec::new(),
        _ => notice_or_keys(app, theme, columns),
    };
    lines.extend(held);
    lines
}

fn notice_or_keys(app: &App, theme: &Theme, columns: usize) -> Vec<Line<'static>> {
    if let Some(notice) = &app.notice {
        let style = if notice.is_error {
            theme.error
        } else {
            theme.status
        };
        let rows = wrap(&notice.text, columns.saturating_sub(2));
        let lines = rows.into_iter().take(3).map(|row| {
            let text = fit(&format!(" {}", &notice.text[row]), columns);
            Line::styled(text, style)
        });
        return lines.collect();
    }
    let mut spans = vec![Span::raw(" ")];
    for entry in commands::at(app.place()).filter(|entry| !entry.hint.is_empty()) {
        spans.push(Span::styled(entry.keys[0], theme.status_key()));
        spans.push(Span::raw(format!(" {}  ", entry.hint)));
    }
    vec![Line::from(spans)]
}

// ----------------------------------------------------------------------
// Mail
// ----------------------------------------------------------------------

fn draw_mail(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    if app.reader.is_none() {
        return draw_conversations(frame, area, app, theme);
    }
    if area.width < WIDE_COLUMNS {
        return draw_reader(frame, area, app, theme);
    }
    let (left, right) = split_left(area, LIST_COLUMNS);
    draw_conversations(frame, left, app, theme);
    let (line, right) = split_left(right, 2);
    let lines = vec![Line::styled("│", theme.pane); line.height as usize];
    frame.render_widget(Paragraph::new(lines), line);
    draw_reader(frame, right, app, theme);
}

fn draw_conversations(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    app.height = area.height as usize;
    let rows = &app.mail.rows;
    if rows.items.is_empty() {
        let text = match app.mail.state {
            _ if !app.is_connected => "Loading ...",
            State::New => "Loading ...",
            State::Failed => "The list did not load. Try again: ctrl-r",
            State::Loaded if app.accounts.is_none() => "Loading ...",
            State::Loaded if app.has_no_account() => NO_ACCOUNT,
            State::Loaded if app.mail.source.is_search() => {
                "Nothing found. Trash and spam are not searched without in:anywhere."
            }
            State::Loaded => "There is no mail here.",
        };
        return draw_empty(frame, area, text, theme);
    }
    let today = Local::now();
    let lines = rows.window(app.height).map(|index| {
        let row = &rows.items[index];
        conversation_line(
            app,
            row,
            area.width as usize,
            &today,
            theme,
            index == rows.cursor,
        )
    });
    let lines: Vec<Line<'_>> = lines.collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn conversation_line(
    app: &App,
    row: &Conversation,
    columns: usize,
    today: &DateTime<Local>,
    theme: &Theme,
    is_current: bool,
) -> Line<'static> {
    let hit = row.newest();
    let message = &hit.message;
    let mut folders = app.folders.iter();
    let folder = folders.find(|view| view.folder.id == message.folder_id);
    let is_sent = folder.is_some_and(|view| view.folder.role == FolderRole::Sent);
    let person = match is_sent {
        true => format!("To {}", message.to_addrs.as_slice().join(", ")),
        false => message
            .from_name
            .clone()
            .unwrap_or_else(|| message.from_addr.clone()),
    };
    let is_unread = row.messages().any(|message| !has_flag(message, SEEN));
    let is_flagged = row.messages().any(|message| has_flag(message, FLAGGED));
    let text = match is_unread {
        true => theme.unread,
        false => theme.text,
    };
    let is_selected = app.mail.is_selected(row);

    let date = short_date(message.internal_date, today);
    let files: i64 = row.hits.iter().map(|hit| hit.attachment_count).sum();
    let mut end = String::new();
    if files > 0 {
        end.push_str(&format!(" +{files}"));
    }
    end.push_str(&format!(" {date:>6} "));
    let person_columns = if columns < 70 { 16 } else { 22 };
    let count = match row.hits.len() {
        1 => String::new(),
        number => format!(" {number}"),
    };
    let name = fit(&person, person_columns - width(&count));
    let mut middle = columns.saturating_sub(4 + person_columns + 1 + width(&end));

    let mut spans = vec![
        Span::styled(if is_selected { "x" } else { " " }, theme.active_pane),
        Span::styled(if is_unread { "●" } else { " " }, theme.unread),
        Span::styled(if is_flagged { "★ " } else { "  " }, theme.flagged),
        Span::styled(name, text),
        Span::styled(count, theme.muted),
        Span::raw(" "),
    ];
    let tag = if app.mail.source.is_search() {
        format!("[{}] ", hit.folder_name)
    } else if hit.sender_warning.is_some() {
        "[check] ".into()
    } else if hit.is_new_sender {
        "[new] ".into()
    } else {
        String::new()
    };
    let tag = cut(&tag, middle);
    middle -= width(&tag);
    let tag_style = match hit.sender_warning {
        Some(_) => theme.error,
        None => theme.active_pane,
    };
    spans.push(Span::styled(tag, tag_style));
    let subject = subject_of(message.subject.as_deref());
    let subject = cut(subject, middle);
    let rest = middle - width(&subject);
    spans.push(Span::styled(subject, text));
    let snippet = message.snippet.as_deref().unwrap_or_default();
    let snippet = match snippet.is_empty() {
        true => String::new(),
        false => format!("  {snippet}"),
    };
    spans.push(Span::styled(fit(&snippet, rest), theme.muted));
    spans.push(Span::styled(end, theme.muted));
    let mut line = Line::from(spans);
    if is_current {
        line = line.patch_style(theme.cursor());
        for span in &mut line.spans {
            span.style = span.style.patch(theme.cursor());
        }
    }
    line
}

fn subject_of(subject: Option<&str>) -> &str {
    match subject {
        None | Some("") => "(no subject)",
        Some(subject) => subject,
    }
}

fn draw_reader(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    let Some(reader) = &mut app.reader else {
        return;
    };
    let (title, body) = split_top(area, 2);
    let subject = reader.messages.last();
    let subject = subject.and_then(|view| view.message.head.subject.as_deref());
    let text = cut(&format!(" {}", subject_of(subject)), title.width as usize);
    frame.render_widget(Paragraph::new(text).style(theme.heading()), title);

    let columns = (body.width as usize).saturating_sub(2).min(READING_COLUMNS);
    let height = body.height as usize;
    app.height = height;
    let today = Local::now();
    let mut messages = Vec::with_capacity(reader.messages.len());
    for index in 0..reader.messages.len() {
        let is_open = reader.is_open[index];
        let mut rows = message_rows(&reader.messages[index], is_open, columns, &today, theme);
        if is_open {
            rows.text = reader.text_rows(index, columns).1.len();
        }
        messages.push(rows);
    }
    let mut starts = Vec::with_capacity(messages.len());
    let mut total = 0;
    for rows in &messages {
        starts.push(total);
        total += rows.len();
    }
    let last_scroll = total.saturating_sub(height);
    if std::mem::take(&mut reader.must_show_focus) {
        reader.scroll = starts[reader.focus];
    }
    reader.scroll = reader.scroll.min(last_scroll);
    let visible = reader.scroll..reader.scroll + height;
    // A reply answers the focused message, so that one must be visible.
    let end_of = |index: usize| starts.get(index + 1).copied().unwrap_or(total);
    if end_of(reader.focus) <= visible.start || starts[reader.focus] >= visible.end {
        let first = starts.iter().rposition(|start| *start <= visible.start);
        reader.focus = first.unwrap_or(0);
    }
    let mut shown = Vec::with_capacity(height);
    for (index, rows) in messages.into_iter().enumerate() {
        let start = starts[index];
        if start + rows.len() <= visible.start || start >= visible.end {
            continue;
        }
        let wanted = visible.start.saturating_sub(start)..(visible.end - start).min(rows.len());
        let is_marked = index == reader.focus && reader.messages.len() > 1;
        let mark = if is_marked { "▌" } else { " " };
        let (text, text_rows) = match reader.is_open[index] {
            true => reader.text_rows(index, columns),
            false => ("", &[][..]),
        };
        for mut line in rows.lines(wanted, text, text_rows, theme) {
            line.spans.insert(0, Span::styled(mark, theme.active_pane));
            shown.push(line);
        }
    }
    frame.render_widget(Paragraph::new(shown), body);
}

/// The rows of one message in the reader. Only the visible rows of its text
/// become lines, because a text can have 2 MB.
struct MessageRows {
    /// The sender, then the recipients and files or the start of the text.
    head: Vec<Line<'static>>,
    /// The number of rows of the text.
    text: usize,
    tail: Vec<Line<'static>>,
}

impl MessageRows {
    fn len(&self) -> usize {
        self.head.len() + self.text + self.tail.len()
    }

    /// The lines of the rows in `wanted`, which count from the first row of
    /// the message. `text_rows` are the rows of `text`.
    fn lines(
        &self,
        wanted: Range<usize>,
        text: &str,
        text_rows: &[Range<usize>],
        theme: &Theme,
    ) -> Vec<Line<'static>> {
        let tail_start = self.head.len() + self.text;
        let line = |row: usize| match row.checked_sub(self.head.len()) {
            None => self.head[row].clone(),
            Some(_) if row >= tail_start => self.tail[row - tail_start].clone(),
            Some(row) => {
                let row = &text[text_rows[row].clone()];
                let style = match row.starts_with('>') {
                    true => theme.muted,
                    false => theme.text,
                };
                Line::styled(row.replace('\t', " "), style)
            }
        };
        wanted.map(line).collect()
    }
}

/// The rows of a message, with only the number of the rows of its text.
fn message_rows(
    view: &MessageView,
    is_open: bool,
    columns: usize,
    today: &DateTime<Local>,
    theme: &Theme,
) -> MessageRows {
    let head = &view.message.head;
    let date = long_date(head.internal_date, today);
    let star = if has_flag(head, FLAGGED) { "★ " } else { "" };
    let left = columns.saturating_sub(width(&date) + width(star) + 1);
    let sender = sender(head.from_name.as_deref(), &head.from_addr, left);
    let mut rows = MessageRows {
        head: vec![Line::from(vec![
            Span::styled(fit(&sender, left), theme.heading()),
            Span::styled(format!(" {star}"), theme.flagged),
            Span::styled(date, theme.muted),
        ])],
        text: 0,
        tail: Vec::new(),
    };
    if is_open {
        rows.head.extend(head_lines(view, columns, theme));
        if view.is_cut {
            let note = "(The rest of this very long message is not shown.)";
            rows.tail.push(Line::styled(note, theme.muted));
        }
    } else {
        let snippet = head.snippet.as_deref().unwrap_or_default();
        let text = format!("  {}", cut(snippet, columns.saturating_sub(2)));
        rows.head.push(Line::styled(text, theme.muted));
    }
    rows.tail.push(Line::raw(""));
    rows
}

/// Name and address. Senders choose their name, so a long one is cut and the
/// address is not.
fn sender(name: Option<&str>, address: &str, columns: usize) -> String {
    match (name, columns.checked_sub(width(address) + 3)) {
        (Some(name), Some(left)) if left > 0 => format!("{} <{address}>", cut(name, left)),
        _ => address.into(),
    }
}

/// The lines between the sender and the text: recipients, files, links and
/// warnings.
fn head_lines(view: &MessageView, columns: usize, theme: &Theme) -> Vec<Line<'static>> {
    let head = &view.message.head;
    let mut lines = Vec::new();
    let mut add = |label: &str, text: &str| {
        for (index, row) in wrap(text, columns.saturating_sub(7))
            .into_iter()
            .enumerate()
        {
            let label = if index == 0 { label } else { "" };
            let text = format!("{label:<6} {}", &text[row]);
            lines.push(Line::styled(text, theme.muted));
        }
    };
    add("To", &head.to_addrs.as_slice().join(", "));
    if !head.cc_addrs.as_slice().is_empty() {
        add("Cc", &head.cc_addrs.as_slice().join(", "));
    }
    if head
        .reply_to
        .as_ref()
        .is_some_and(|to| *to != head.from_addr)
    {
        add("Reply", head.reply_to.as_deref().unwrap_or_default());
    }
    let files = &view.attachments;
    for (index, file) in files.iter().take(FILES_IN_HEAD).enumerate() {
        let place = match file.disposition {
            AttachmentDisposition::Inline => ", in the text",
            AttachmentDisposition::Attachment => "",
        };
        let keys = if files.len() == 1 { "  see it: o" } else { "" };
        add(
            if index == 0 { "Files" } else { "" },
            &format!("{} ({}{place}){keys}", file.filename, size(file.size_bytes)),
        );
    }
    if files.len() > 1 {
        let more = match files.len().saturating_sub(FILES_IN_HEAD) {
            0 => String::new(),
            more => format!("and {more} more  "),
        };
        add("", &format!("{more}see them: o  save all: S"));
    }
    add("Links", "open: l");
    if view.is_new_sender {
        add(
            "",
            "This address is new. Accept or block it: g, New senders",
        );
    }
    if let Some(warning) = &view.sender_warning {
        let text = format!("! This can be a false sender: {warning}");
        let rows = wrap(&text, columns).into_iter();
        lines.extend(rows.map(|row| Line::styled(text[row].to_string(), theme.error)));
    }
    lines.push(Line::raw(""));
    lines
}

/// One row of text, with a space before it. A tab is one column here, as in
/// [`wrap`].
fn text_line(row: &str, style: Style) -> Line<'static> {
    Line::styled(format!(" {}", row.replace('\t', " ")), style)
}

// ----------------------------------------------------------------------
// Other pages
// ----------------------------------------------------------------------

fn draw_empty(frame: &mut Frame<'_>, area: Rect, text: &str, theme: &Theme) {
    let columns = (area.width as usize).saturating_sub(4);
    let mut lines = vec![Line::raw("")];
    let rows = wrap(text, columns).into_iter();
    lines.extend(rows.map(|row| Line::styled(format!("  {}", &text[row]), theme.muted)));
    frame.render_widget(Paragraph::new(lines), area);
}

/// Draw one line for each item, with the cursor.
fn draw_rows<T>(
    frame: &mut Frame<'_>,
    area: Rect,
    rows: &Rows<T>,
    theme: &Theme,
    text: impl Fn(&T) -> String,
) {
    let columns = area.width as usize;
    let lines = rows.window(area.height as usize).map(|index| {
        let text = fit(&format!(" {}", text(&rows.items[index])), columns);
        let style = match index == rows.cursor {
            true => theme.text.patch(theme.cursor()),
            false => theme.text,
        };
        Line::styled(text, style)
    });
    let lines: Vec<Line<'_>> = lines.collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn draw_list(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    app.height = area.height as usize;
    let today = Local::now();
    let date = |time| short_date(time, &today);
    match app.page {
        Page::Senders if app.senders.items.is_empty() => draw_empty(
            frame,
            area,
            "Nobody new wrote to you. New addresses appear here: accept them, or send their mail to spam.",
            theme,
        ),
        Page::Senders => draw_rows(frame, area, &app.senders, theme, |sender| {
            let text = match &sender.warning {
                Some(warning) => format!("! {warning}"),
                None => subject_of(sender.subject.as_deref()).to_string(),
            };
            let address = fit(&sender.address, 34);
            format!("{:>6}  {address}  {text}", date(sender.since))
        }),
        Page::Drafts if app.drafts.items.is_empty() => {
            draw_empty(frame, area, "There are no drafts.", theme);
        }
        Page::Drafts => draw_rows(frame, area, &app.drafts, theme, |view| {
            draft_text(view, &date(view.draft.updated_at))
        }),
        Page::Rules if app.rules.items.is_empty() => draw_empty(
            frame,
            area,
            "There are no rules. Agents can read mail and write drafts. They ask you before they send, mark, move or delete.",
            theme,
        ),
        Page::Rules => draw_rows(frame, area, &app.rules, theme, |rule| {
            rules::describe(rule, app.accounts())
        }),
        Page::Activity if app.activity.items.is_empty() => {
            draw_empty(frame, area, "Nothing was changed yet.", theme);
        }
        Page::Activity => draw_rows(frame, area, &app.activity, theme, |entry| {
            activity_text(entry, &date(entry.created_at))
        }),
        Page::Mail | Page::Approvals => {}
    }
}

fn draft_text(view: &DraftView, date: &str) -> String {
    let draft = &view.draft;
    let writer = draft.created_by.strip_prefix("agent:").unwrap_or("you");
    let state = match draft.send_state {
        Some(state) => format!("[{state}] "),
        None => String::new(),
    };
    format!(
        "{date:>6}  {}  {}  {state}{}",
        fit(writer, 14),
        fit(&draft.to_addrs.as_slice().join(", "), 28),
        subject_of(draft.subject.as_deref()),
    )
}

fn activity_text(entry: &AuditEntry, date: &str) -> String {
    let who = match entry.details["requested_by"].as_str() {
        Some(agent) => format!("{agent}, approved by you"),
        None if entry.actor == "user" => "you".into(),
        None => entry.actor.clone(),
    };
    format!(
        "{date:>6}  {}  {}",
        fit(&who.replace("agent:", ""), 28),
        entry.details["what"].as_str().unwrap_or(&entry.action),
    )
}

fn draw_approvals(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    let Some(current) = app.approvals.current() else {
        app.height = area.height as usize;
        app.look_away();
        return draw_empty(
            frame,
            area,
            "No agent waits for you. A request to send or to change mail appears here.",
            theme,
        );
    };
    let list_height = app
        .approvals
        .items
        .len()
        .min(area.height as usize / 4)
        .max(1);
    let (list, rest) = split_top(area, list_height as u16);
    let (line, detail) = split_top(rest, 1);
    let today = Local::now();
    draw_rows(frame, list, &app.approvals, theme, |approval| {
        format!(
            "{:>6}  {}  {}  {}",
            short_date(approval.created_at, &today),
            fit(state_text(approval.state), 9),
            fit(&approval.agent, 14),
            approval_title(approval)
        )
    });
    let separator = "─".repeat(line.width as usize);
    frame.render_widget(Paragraph::new(separator).style(theme.pane), line);
    let columns = (detail.width as usize)
        .saturating_sub(2)
        .min(READING_COLUMNS);
    let lines = approval_lines(current, columns, theme);
    let id = current.id;
    app.height = detail.height as usize;
    let last_scroll = lines.len().saturating_sub(app.height);
    let scroll = app.look_at(id);
    *scroll = (*scroll).min(last_scroll);
    let start = *scroll;
    let shown = lines.into_iter().skip(start);
    let mut shown: Vec<Line<'_>> = shown.take(app.height).collect();
    if start == last_scroll {
        app.see_end();
    } else if let Some(last) = shown.last_mut() {
        *last = Line::styled(" More: space", theme.command);
    }
    frame.render_widget(Paragraph::new(shown), detail);
}

fn state_text(state: ApprovalState) -> &'static str {
    match state {
        ApprovalState::Pending => "waiting",
        state => state.as_str(),
    }
}

fn approval_title(approval: &Approval) -> String {
    match Preview::deserialize(&approval.preview) {
        Ok(preview) => preview.title(),
        Err(_) => "a request of another version".into(),
    }
}

/// What an unsubscribe does.
pub(super) fn way(way: &Unsubscribe) -> String {
    match way {
        Unsubscribe::Request { url } => format!("It sends one request to {url}"),
        Unsubscribe::Page { url } => url.clone(),
        Unsubscribe::Mail { to, subject, text } => {
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            format!("It sends a message to {to}: {subject} {text}")
                .trim_end()
                .into()
        }
    }
}

fn approval_lines(approval: &Approval, columns: usize, theme: &Theme) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut add = |label: &str, text: &str, style: Style| {
        for (index, row) in wrap(text, columns.saturating_sub(9))
            .into_iter()
            .enumerate()
        {
            let label = if index == 0 { label } else { "" };
            lines.push(Line::from(vec![
                Span::styled(format!(" {label:<8} "), theme.muted),
                Span::styled(text[row].to_string(), style),
            ]));
        }
    };
    if let Some(result) = &approval.result {
        match result["message"].as_str() {
            Some(error) if approval.state == ApprovalState::Failed => {
                add("Failed", error, theme.error);
            }
            _ => {}
        }
        if let Some(warning) = result["warning"].as_str() {
            add("Warning", warning, theme.error);
        }
    }
    let preview = match serde_json::from_value(approval.preview.clone()) {
        Ok(preview) => preview,
        Err(_) => {
            add("Request", &approval.change.to_string(), theme.text);
            return lines;
        }
    };
    match preview {
        Preview::Send {
            from,
            to,
            cc,
            bcc,
            subject,
            text,
            links,
            attachments,
            warnings,
        } => {
            for warning in &warnings {
                add("Check", warning, theme.error);
            }
            add("To", &to.join(", "), theme.heading());
            for (label, list) in [("Cc", cc), ("Bcc", bcc)] {
                if !list.is_empty() {
                    add(label, &list.join(", "), theme.heading());
                }
            }
            add("From", &from, theme.text);
            add("Subject", subject_of(Some(&subject)), theme.text);
            for (name, bytes) in &attachments {
                add("File", &format!("{name} ({})", size(*bytes)), theme.text);
            }
            for link in &links {
                add("Link", link, theme.text);
            }
            lines.push(Line::raw(""));
            let rows = wrap(&text, columns).into_iter();
            lines.extend(rows.map(|row| text_line(&text[row], theme.text)));
        }
        Preview::Unsubscribe {
            from,
            subject,
            way: how,
            warnings,
        } => {
            for warning in &warnings {
                add("Check", warning, theme.error);
            }
            add(
                "Request",
                &format!("unsubscribe from {from}"),
                theme.heading(),
            );
            add("Subject", subject_of(Some(&subject)), theme.text);
            add("How", &way(&how), theme.text);
        }
        Preview::Messages { what, messages, .. } => {
            let count = text::messages(messages.len());
            add("Request", &format!("{what}: {count}"), theme.heading());
            lines.push(Line::raw(""));
            for (from, subject) in &messages {
                let text = format!(" {}  {}", fit(from, 28), subject_of(Some(subject)));
                lines.push(Line::styled(cut(&text, columns + 1), theme.text));
            }
        }
    }
    lines
}

fn draw_file(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    let place = match app.file_place() {
        Some((index, count)) if count > 1 => format!("{} of {count}  ", index + 1),
        _ => String::new(),
    };
    let is_covered = app.overlay.is_some();
    let Some(FileView { view, look, scroll }) = &mut app.file else {
        return;
    };
    let file = &view.attachment;
    let (head, body) = split_top(area, 2);
    let title = format!(
        " {place}{}  {}  {}",
        file.filename,
        size(file.size_bytes),
        file.content_type
    );
    let title = cut(&title, head.width as usize);
    frame.render_widget(Paragraph::new(title).style(theme.heading()), head);
    app.height = body.height as usize;
    let text = match look {
        FileLook::Text(text) => &*text,
        FileLook::Loading => return draw_empty(frame, body, "Loading ...", theme),
        // Some terminals draw a picture over everything.
        FileLook::Picture(_) if is_covered => return,
        FileLook::Picture(picture) => {
            let (_, body) = split_left(body, 1);
            if let Err(error) = picture.draw(frame, body) {
                *look = FileLook::Nothing(format!("There is no picture to show: {error}."));
            }
            return;
        }
        FileLook::Nothing(reason) => {
            let text = format!("{reason} Open it with another program (o), or save a copy (s).");
            return draw_empty(frame, body, &text, theme);
        }
    };
    let rows = wrap(text, (body.width as usize).saturating_sub(2));
    let note = " (This is the first part of the file.)";
    let note = view.is_cut.then(|| Line::styled(note, theme.muted));
    let count = rows.len() + note.iter().len();
    *scroll = (*scroll).min(count.saturating_sub(app.height));
    let lines = rows
        .into_iter()
        .map(|row| text_line(&text[row], theme.text));
    let lines = lines.chain(note).skip(*scroll).take(app.height);
    frame.render_widget(Paragraph::new(lines.collect::<Vec<_>>()), body);
}

// ----------------------------------------------------------------------
// Writing
// ----------------------------------------------------------------------

fn draw_composer(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    let Some(composer) = &app.composer else {
        return;
    };
    let has_cursor = app.overlay.is_none();
    let (head, body) = split_top(area, 7);
    let from = app.email(composer.account);
    let mut lines = vec![field_line("From", from, theme, false)];
    let columns = (head.width.saturating_sub(FIELD_COLUMNS + 1)) as usize;
    for (index, &field) in Field::LINES.iter().enumerate() {
        let editor = composer.line(field);
        let is_current = composer.field == field;
        // A long line shows the part around the cursor.
        let rows = wrap(editor.text(), columns);
        let (row, column) = match is_current {
            true => editor.position(&rows),
            false => (0, 0),
        };
        let text = &editor.text()[rows[row].clone()];
        lines.push(field_line(field.label(), text, theme, is_current));
        if is_current && has_cursor {
            let x = head.x + FIELD_COLUMNS + column.min(columns) as u16;
            frame.set_cursor_position(Position::new(x, head.y + 1 + index as u16));
        }
    }
    let files = cut(&files_text(composer), columns);
    lines.push(field_line("Files", &files, theme, false));
    lines.push(Line::styled("─".repeat(head.width as usize), theme.pane));
    frame.render_widget(Paragraph::new(lines), head);

    let columns = (body.width as usize).saturating_sub(2).min(READING_COLUMNS);
    let text = composer.text.text();
    let rows = wrap(text, columns);
    let (row, column) = composer.text.position(&rows);
    let height = body.height as usize;
    let start = (row + 1).saturating_sub(height.max(1));
    let shown = rows.iter().skip(start).take(height);
    let shown: Vec<Line<'_>> = shown
        .map(|row| {
            let row = &text[row.clone()];
            let style = match row.starts_with('>') {
                true => theme.muted,
                false => theme.text,
            };
            text_line(row, style)
        })
        .collect();
    frame.render_widget(Paragraph::new(shown), body);
    if composer.field == Field::Text && has_cursor {
        let x = body.x + 1 + column.min(columns) as u16;
        frame.set_cursor_position(Position::new(x, body.y + (row - start) as u16));
    }
    app.height = height;
    app.columns = columns;
}

fn field_line<'a>(label: &str, text: &str, theme: &Theme, is_current: bool) -> Line<'a> {
    let style = match is_current {
        true => theme.active_pane,
        false => theme.muted,
    };
    let label = format!(" {label:<width$}", width = FIELD_COLUMNS as usize - 1);
    Line::from(vec![
        Span::styled(label, style),
        Span::styled(text.to_string(), theme.text),
    ])
}

fn files_text(composer: &Composer) -> String {
    let files: Vec<String> = composer
        .files
        .iter()
        .map(|file| match file.size {
            Some(bytes) => format!("{} ({})", file.name, size(bytes)),
            None => file.name.clone(),
        })
        .collect();
    match files.len() {
        0 | 1 => files.concat(),
        number => format!("{number}: {}", files.join(", ")),
    }
}

// ----------------------------------------------------------------------
// Questions and help
// ----------------------------------------------------------------------

fn draw_overlay(frame: &mut Frame<'_>, area: Rect, app: &mut App, theme: &Theme) {
    let place = app.place();
    match &mut app.overlay {
        None => {}
        Some(Overlay::Help { scroll }) => {
            app.height = draw_help(frame, area, place, scroll, theme);
        }
        Some(Overlay::Picker(picker)) => draw_picker(frame, area, picker, theme),
        Some(Overlay::Prompt(prompt)) => app.columns = draw_prompt(frame, area, prompt, theme),
        Some(Overlay::Confirm { text, .. }) => {
            let columns = (area.width as usize).saturating_sub(8).clamp(10, 72);
            let mut lines = Vec::new();
            for text in text {
                let rows = wrap(text, columns).into_iter();
                lines.extend(rows.map(|row| text_line(&text[row], theme.text)));
            }
            let height = lines.len() as u16;
            let title = "Please confirm: y yes, n no";
            let inner = draw_box(frame, area, title, columns as u16 + 2, height, theme);
            frame.render_widget(Paragraph::new(lines), inner);
        }
    }
}

/// Draw an empty box in the middle and return its inside.
fn draw_box(
    frame: &mut Frame<'_>,
    area: Rect,
    title: &str,
    columns: u16,
    rows: u16,
    theme: &Theme,
) -> Rect {
    let width = (columns + 2).min(area.width);
    let height = (rows + 2).min(area.height);
    let outer = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 3,
        width,
        height,
    };
    let block = Block::bordered()
        .title(format!(" {title} "))
        .border_style(theme.active_pane)
        .style(theme.text);
    let inner = block.inner(outer);
    frame.render_widget(Clear, outer);
    frame.render_widget(block, outer);
    inner
}

fn draw_help(
    frame: &mut Frame<'_>,
    area: Rect,
    place: Place,
    scroll: &mut usize,
    theme: &Theme,
) -> usize {
    let lines: Vec<Line<'_>> = TABLE
        .iter()
        .filter(|entry| entry.places.contains(&place))
        .map(|entry| {
            Line::from(vec![
                Span::styled(format!(" {:<18}", entry.keys.join(" ")), theme.heading()),
                Span::styled(entry.text, theme.text),
            ])
        })
        .collect();
    let rows = (lines.len() as u16).min(area.height.saturating_sub(2));
    let title = match lines.len() > rows as usize {
        true => format!("Keys: {} (more: j)", place.title()),
        false => format!("Keys: {}", place.title()),
    };
    let inner = draw_box(frame, area, &title, 70, rows, theme);
    *scroll = (*scroll).min(lines.len().saturating_sub(inner.height as usize));
    let lines: Vec<Line<'_>> = lines.into_iter().skip(*scroll).collect();
    frame.render_widget(Paragraph::new(lines), inner);
    inner.height as usize
}

fn draw_picker(frame: &mut Frame<'_>, area: Rect, picker: &Picker, theme: &Theme) {
    let rows = Rows {
        items: picker.shown(),
        cursor: picker.cursor,
    };
    let height = picker.len().min(area.height as usize) as u16 + 1;
    let height = height.min(area.height.saturating_sub(2));
    let inner = draw_box(frame, area, picker.title, 70, height, theme);
    let (top, list) = split_top(inner, 1);
    let filter = picker.filter.text();
    let text = match filter.is_empty() {
        true => Line::styled(" Type a part of the name", theme.muted),
        false => Line::styled(format!(" {filter}"), theme.text),
    };
    frame.render_widget(Paragraph::new(text), top);
    let x = top.x + 1 + width(filter) as u16;
    frame.set_cursor_position(Position::new(x.min(top.right()), top.y));
    let columns = (list.width as usize).saturating_sub(2);
    draw_rows(frame, list, &rows, theme, |item| {
        let text = fit(&item.text, columns.saturating_sub(width(&item.detail) + 1));
        format!("{text} {}", item.detail)
    });
}

fn draw_prompt(frame: &mut Frame<'_>, area: Rect, prompt: &Prompt, theme: &Theme) -> usize {
    let columns = (area.width as usize).saturating_sub(8).clamp(10, 76);
    let help: Vec<Line<'_>> = wrap(prompt.help, columns)
        .into_iter()
        .map(|row| text_line(&prompt.help[row], theme.muted))
        .collect();
    let text = prompt.editor.text();
    let items = wrap(text, columns);
    let (cursor, column) = prompt.editor.position(&items);
    let rows = Rows { items, cursor };
    let others = 1 + help.len();
    let shown = rows.window((area.height as usize).saturating_sub(2 + others).max(1));
    let row = (cursor - shown.start) as u16;
    let height = (shown.len() + others) as u16;
    let inner = draw_box(frame, area, prompt.title, columns as u16 + 2, height, theme);
    let shown = rows.items[shown].iter();
    let mut lines: Vec<Line<'_>> = shown
        .map(|row| text_line(&text[row.clone()], theme.text))
        .collect();
    lines.push(Line::raw(""));
    lines.extend(help);
    frame.render_widget(Paragraph::new(lines), inner);
    let x = inner.x + 1 + column.min(columns) as u16;
    frame.set_cursor_position(Position::new(x, inner.y + row));
    columns
}

// ----------------------------------------------------------------------
// Numbers
// ----------------------------------------------------------------------

/// The time today, the day this year, else the month.
fn short_date(time: DateTime<Utc>, today: &DateTime<Local>) -> String {
    let time = time.with_timezone(&today.timezone());
    let format = if time.date_naive() == today.date_naive() {
        "%H:%M"
    } else if time.year() == today.year() {
        "%-d %b"
    } else {
        "%b %y"
    };
    time.format(format).to_string()
}

fn long_date(time: DateTime<Utc>, today: &DateTime<Local>) -> String {
    let time = time.with_timezone(&today.timezone());
    let format = match time.year() == today.year() {
        true => "%a %-d %b %H:%M",
        false => "%-d %b %Y %H:%M",
    };
    time.format(format).to_string()
}

pub(super) fn size(bytes: i64) -> String {
    match bytes {
        ..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{} KB", (bytes + 500) / 1_000),
        _ => format!("{:.1} MB", bytes as f64 / 1_000_000.0),
    }
}
