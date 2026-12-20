//! Tells the terminal that an agent waits for the person, with the Program
//! Status Protocol (OSC 7501). A terminal that knows it can mark the tab or
//! show a notification. All others must ignore it.

use base64::{engine::general_purpose::STANDARD, Engine};

use crate::models::Approval;

/// Takes back the report of [`waiting`].
pub(super) const CLEAR: &str = "\x1b]7501;state=clear\x1b\\";

/// The report about the requests that wait, if there are any. It does not say
/// what they want, because other people can see a notification.
pub(super) fn waiting<'a>(mut requests: impl Iterator<Item = &'a Approval>) -> Option<String> {
    let first = requests.next()?;
    let text = match requests.count() {
        0 => format!("{} waits for your approval", first.agent),
        others => format!("{} requests wait for your approval", others + 1),
    };
    let text = STANDARD.encode(text);
    Some(format!(
        "\x1b]7501;state=blocked:kind=permission:app=postblox:msg={text}\x1b\\"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::tests::approval;

    fn message(report: &str) -> String {
        let start = "\x1b]7501;state=blocked:kind=permission:app=postblox:msg=";
        let text = report.strip_prefix(start).unwrap();
        let text = STANDARD.decode(text.strip_suffix("\x1b\\").unwrap());
        String::from_utf8(text.unwrap()).unwrap()
    }

    #[test]
    fn test_waiting_names_the_agent_or_the_number_and_not_the_content() {
        assert_eq!(waiting([].into_iter()), None);
        let one = approval("codex", "Salary of Ann");
        let report = waiting([&one].into_iter()).unwrap();
        assert_eq!(message(&report), "codex waits for your approval");
        let report = waiting([&one, &one, &one].into_iter()).unwrap();
        assert_eq!(message(&report), "3 requests wait for your approval");
    }

    #[test]
    fn test_waiting_stays_below_the_limit_of_the_protocol() {
        let agent = "ü".repeat(64);
        let report = waiting([&approval(&agent, "x")].into_iter()).unwrap();
        assert!(report.len() < 4096);
        assert!(message(&report).starts_with(&agent));
    }
}
