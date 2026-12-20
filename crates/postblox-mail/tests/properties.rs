use postblox_mail::builder::{build, MimeAttachment, OutgoingMessage};
use postblox_mail::parser::{parse, ParseError};
use postblox_mail::reply_extract::extract_reply;
use proptest::prelude::*;
use proptest::test_runner::Config as ProptestConfig;

fn printable_line() -> impl Strategy<Value = String> {
    "[A-Za-z0-9 .,!?_@<>-]{0,48}"
}

fn reply_text() -> impl Strategy<Value = String> {
    prop::collection::vec(printable_line(), 0..8).prop_map(|lines| lines.join("\r\n"))
}

/// Pieces of mail and noise, so that the parser gets past the first line.
fn damaged_mail() -> impl Strategy<Value = Vec<u8>> {
    let known = prop::sample::select(vec![
        "From: a@x.example\r\n",
        "Subject: =?utf-8?B?w6k",
        "Subject: =?iso-2022-jp?Q?=1B$B",
        "Content-Type: multipart/mixed; boundary=b\r\n",
        "Content-Type: text/html; charset=utf-16\r\n",
        "Content-Type: message/rfc822\r\n",
        "Content-Transfer-Encoding: base64\r\n",
        "Content-Transfer-Encoding: quoted-printable\r\n",
        "Content-Disposition: attachment; filename*0*=utf-8''%e9",
        "References: <a@b <c@d>\r\n",
        "\r\n\r\n",
        "--b\r\n",
        "--b--",
        "<style><div hidden>a</div><table><td>é<br><a href=\"",
        "&#x110000;&nbsp;<!-- <script>",
        "=E9=\r\n=",
    ])
    .prop_map(|text| text.as_bytes().to_vec());
    let noise = prop::collection::vec(any::<u8>(), 0..24);
    prop::collection::vec(prop_oneof![3 => known, 1 => noise], 0..24)
        .prop_map(|pieces| pieces.concat())
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    #[test]
    fn parse_reads_damaged_mail_without_a_panic(raw in damaged_mail()) {
        if let Err(error) = parse(&raw) {
            prop_assert!(matches!(error, ParseError::Empty), "{}", error);
        }
    }

    #[test]
    fn extract_reply_is_idempotent_and_removes_quote_lines(text in reply_text()) {
        let once = extract_reply(&text);
        let twice = extract_reply(&once);

        prop_assert_eq!(&once, &twice);
        prop_assert!(!once.contains('\r'));
        prop_assert!(!once.lines().any(|line| line.trim_start().starts_with('>')));
    }

    #[test]
    fn build_then_parse_mime_preserves_attachment(
        subject in "[A-Za-z0-9é][A-Za-z0-9.,!?_é-]{0,90}",
        body in "[A-Za-z0-9é.][A-Za-z0-9 .,!?_@<>é=-]{0,200}",
        filename in "[a-z]{1,16}\\.bin",
        data in prop::collection::vec(any::<u8>(), 1..128),
    ) {
        let to = vec!["bob@example.com".to_string()];
        let attachment = MimeAttachment {
            filename: filename.clone(),
            content_type: "application/octet-stream".into(),
            data: data.clone(),
        };
        let raw = build(&OutgoingMessage {
            from: "alice@example.com",
            to: &to,
            subject: &subject,
            text: &body,
            message_id: "prop@example.com",
            attachments: &[attachment],
            ..OutgoingMessage::default()
        });

        let parsed = parse(&raw)?;

        prop_assert_eq!(parsed.from, "alice@example.com");
        prop_assert_eq!(parsed.to, to);
        prop_assert_eq!(parsed.subject.as_deref(), Some(subject.as_str()));
        prop_assert_eq!(parsed.text_body.as_deref(), Some(body.as_str()));
        prop_assert_eq!(parsed.attachments.len(), 1);
        prop_assert_eq!(&parsed.attachments[0].filename, &filename);
        prop_assert_eq!(&parsed.attachments[0].data, &data);
    }
}
