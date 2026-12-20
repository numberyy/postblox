//! The text that a person added to a conversation, without the messages that
//! the mail program repeated and without the signature.

/// Most lines of a signature. A longer text below `--` belongs to the message.
const MAX_SIGNATURE_LINES: usize = 10;

/// Return only the newly written portion of a reply body: the text above,
/// between and below the quoted messages.
///
/// # Examples
///
/// ```
/// use postblox_mail::reply_extract::extract_reply;
///
/// let reply = "Sounds good.\n\nOn Mon, Alice wrote:\n> Lunch?";
/// assert_eq!(extract_reply(reply), "Sounds good.");
/// ```
pub fn extract_reply(text: &str) -> String {
    let text = text.replace("\r\n", "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let mut kept = Vec::new();
    let mut at = 0;
    while at < lines.len() {
        if is_quote_line(lines[at]) {
            at += 1;
            continue;
        }
        if is_outlook_header_block(&lines, at) {
            break;
        }
        if let Some(length) = attribution_length(&lines[at..]) {
            let (attribution, rest) = lines[at..].split_at(length);
            let next = rest.iter().find(|line| !line.trim().is_empty());
            if next.is_some_and(|line| is_quote_line(line)) {
                at += length;
                continue;
            }
            // Some programs repeat the message without marks. Without a date
            // or an address this is only a sentence.
            let is_data = |line: &&str| line.contains(|c: char| c == '@' || c.is_ascii_digit());
            if attribution.iter().any(is_data) {
                break;
            }
        }
        kept.push(lines[at]);
        at += 1;
    }

    if let Some(start) = kept.iter().position(|line| is_signature_separator(line)) {
        let signature = kept[start + 1..].iter();
        if signature.filter(|line| !line.trim().is_empty()).count() <= MAX_SIGNATURE_LINES {
            kept.truncate(start);
        }
    }
    kept.join("\n").trim().to_string()
}

fn is_signature_separator(line: &str) -> bool {
    matches!(line.trim(), "--" | "\u{2014}") // em dash
}

/// Number of lines of an `On ... wrote:` at the start of `lines`. Some
/// programs break it into several lines, and then it must have an address.
fn attribution_length(lines: &[&str]) -> Option<usize> {
    if !lines.first()?.trim().starts_with("On ") {
        return None;
    }
    let near = &lines[..lines.len().min(4)];
    let end = near
        .iter()
        .position(|line| line.trim().ends_with("wrote:"))?;
    let has_address = near[..=end].iter().any(|line| line.contains('@'));
    (end == 0 || has_address).then_some(end + 1)
}

fn is_outlook_header_block(lines: &[&str], i: usize) -> bool {
    if i + 3 >= lines.len() {
        return false;
    }
    let l0 = lines[i].trim();
    let l1 = lines[i + 1].trim();
    let l2 = lines[i + 2].trim();
    let l3 = lines[i + 3].trim();
    l0.starts_with("From:")
        && l1.starts_with("Sent:")
        && l2.starts_with("To:")
        && l3.starts_with("Subject:")
}

fn is_quote_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with('>')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_reply_quoted_text_stripped() {
        let text = "New content here.\n\n> Old quoted text.\n> More old text.";
        let result = extract_reply(text);
        assert_eq!(result, "New content here.");
    }

    #[test]
    fn test_extract_reply_signature_stripped() {
        let text = "My message.\n\n-- \nJohn Doe\nCEO, Acme Corp";
        let result = extract_reply(text);
        assert_eq!(result, "My message.");
    }

    #[test]
    fn test_extract_reply_on_wrote_pattern() {
        let text = "Sounds good!\n\nOn Mon, 1 Jan 2026 at 10:00 AM, Foo Bar <foo@bar.com> wrote:\n> original message";
        let result = extract_reply(text);
        assert_eq!(result, "Sounds good!");
    }

    #[test]
    fn test_extract_reply_keeps_prose_starting_with_on_without_address() {
        // Starts with "On " and a later line ends in "wrote:" but there is
        // no address token, so it is real content, not an attribution line.
        let text = "On vacation I read your note.\nNothing else to add, but I wrote:\nthe rest of my actual reply.";
        let result = extract_reply(text);
        assert_eq!(result, text);
    }

    #[test]
    fn test_extract_reply_outlook_pattern() {
        let text = "Approved.\n\nFrom: colleague@example.com\nSent: Thursday, January 4, 2026\nTo: me@example.com\nSubject: Budget\n\nOriginal message here.";
        let result = extract_reply(text);
        assert_eq!(result, "Approved.");
    }

    #[test]
    fn test_extract_reply_keeps_answers_below_and_between_quotes() {
        let below = "On Mon, Ann <ann@x.com> wrote:\n\n> Lunch?\n> Ann\n\nYes, at noon.";
        assert_eq!(extract_reply(below), "Yes, at noon.");
        let between = "On 1 May Ann wrote:\n> Lunch?\nYes.\n> Where?\nAt home.";
        assert_eq!(extract_reply(between), "Yes.\nAt home.");
    }

    #[test]
    fn test_extract_reply_quote_without_marks_is_cut() {
        let text = "Yes.\n\nOn 1 May 2026, Ann wrote:\n\nLunch?";
        assert_eq!(extract_reply(text), "Yes.");
        let story = "On that day she wrote:\nthe best book.";
        assert_eq!(extract_reply(story), story);
    }

    #[test]
    fn test_extract_reply_long_text_below_dashes_is_not_a_signature() {
        let long = format!("Part one.\n--\n{}", "Part two.\n".repeat(11));
        assert_eq!(extract_reply(&long), long.trim());
        let short = format!("Part one.\n--\n{}", "Street 1\n".repeat(10));
        assert_eq!(extract_reply(&short), "Part one.");
    }

    #[test]
    fn test_extract_reply_nested_quotes() {
        let text = "My reply.\n\n> Level 1 quote\n>> Level 2 quote\n>>> Level 3 quote";
        let result = extract_reply(text);
        assert_eq!(result, "My reply.");
    }

    #[test]
    fn test_extract_reply_no_quotes_no_sig_unchanged() {
        let text = "Just a regular email with no quotes or signatures.";
        let result = extract_reply(text);
        assert_eq!(result, "Just a regular email with no quotes or signatures.");
    }

    #[test]
    fn test_extract_reply_only_quotes_returns_empty() {
        let text = "> All quoted\n> Nothing new\n>> Deeper quote";
        let result = extract_reply(text);
        assert_eq!(result, "");
    }

    #[test]
    fn test_extract_reply_mixed_content_keeps_original() {
        let text = "First paragraph.\n\nSecond paragraph.\n\n> Quoted text.\n\n-- \nSig";
        let result = extract_reply(text);
        assert_eq!(result, "First paragraph.\n\nSecond paragraph.");
    }

    #[test]
    fn test_extract_reply_windows_line_endings() {
        let text = "Content here.\r\n\r\n> Quoted.\r\n\r\n-- \r\nSig";
        let result = extract_reply(text);
        assert_eq!(result, "Content here.");
    }

    #[test]
    fn test_extract_reply_multiple_signatures_strip_from_first() {
        let text = "Content.\n\n-- \nFirst sig.\n\n-- \nSecond sig.";
        let result = extract_reply(text);
        assert_eq!(result, "Content.");
    }

    #[test]
    fn test_extract_reply_gt_in_content_not_stripped() {
        let text = "The salary > 100k is required.\nWe need x > y to hold.";
        let result = extract_reply(text);
        assert_eq!(
            result,
            "The salary > 100k is required.\nWe need x > y to hold."
        );
    }

    #[test]
    fn test_extract_reply_unicode_preserved() {
        let text = "こんにちは\n\n> 以前のメッセージ";
        let result = extract_reply(text);
        assert_eq!(result, "こんにちは");
    }

    #[test]
    fn test_extract_reply_empty_input() {
        assert_eq!(extract_reply(""), "");
    }

    #[test]
    fn test_extract_reply_em_dash_signature() {
        let text = "My message.\n\n\u{2014}\nName\nTitle";
        let result = extract_reply(text);
        assert_eq!(result, "My message.");
    }

    #[test]
    fn test_extract_reply_multiline_on_wrote_marker() {
        let text = "Sounds good!\n\nOn Monday, January 6, 2026 at 10:00 AM,\nJohn Doe <john@example.com> wrote:\n> original message";
        let result = extract_reply(text);
        assert_eq!(result, "Sounds good!");
    }

    #[test]
    fn test_extract_reply_quote_with_leading_whitespace() {
        let text = "Reply.\n\n  > Quoted with indent.";
        let result = extract_reply(text);
        assert_eq!(result, "Reply.");
    }
}
