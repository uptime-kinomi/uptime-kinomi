//! `signal`: Signal messages through a signal-cli REST server
//! (bbernhard/signal-cli-rest-api, SPEC.md §5.3): `POST /v2/send` with the
//! sender's number and the recipients. kinomi does not speak the Signal
//! protocol itself; the REST server holds the registered account.

use serde::Deserialize;

use super::{Context, Json, Message, Target, check_url, json, post_json};
use crate::config::FileProblems;

const MAX_RECIPIENTS: usize = 20;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignalFile {
    url: String,
    number: String,
    recipients: Vec<String>,
}

pub struct Signal {
    url: String,
    number: String,
    recipients: Vec<String>,
}

/// `+` and 7 to 15 digits (E.164).
fn is_number(n: &str) -> bool {
    n.strip_prefix('+').is_some_and(|digits| {
        (7..=15).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
    })
}

/// A phone number, a group (`group.` and its base64 ID, as the REST
/// server lists it) or an account's UUID.
fn is_recipient(r: &str) -> bool {
    let uuid = r.len() == 36
        && r.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        });
    let group = r.strip_prefix("group.").is_some_and(|id| {
        !id.is_empty()
            && id.len() <= 200
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
    });
    is_number(r) || uuid || group
}

pub fn build(file: SignalFile, _ctx: &Context, p: &mut FileProblems) -> Option<Signal> {
    check_url("signal.url", &file.url, p);
    if file.url.contains(['?', '#']) {
        p.error("signal.url must be the server's base URL, without ? or #");
    }
    if !is_number(&file.number) {
        p.error(
            "signal.number must be the sender's number in international format (+491701234567)",
        );
    }
    if file.recipients.is_empty() || file.recipients.len() > MAX_RECIPIENTS {
        p.error(format!(
            "signal.recipients must list 1 to {MAX_RECIPIENTS} recipients"
        ));
    }
    for r in &file.recipients {
        if !is_recipient(r) {
            p.error(format!(
                "signal.recipients: '{r}' is not a number (+491701234567), group (group.…) or UUID"
            ));
        }
    }
    Some(Signal {
        url: format!("{}/v2/send", file.url.trim_end_matches('/')),
        number: file.number,
        recipients: file.recipients,
    })
}

impl Target for Signal {
    fn send(&self, agent: &ureq::Agent, m: &Message) -> Result<(), super::Failure> {
        let text = m.text();
        let recipients: Vec<&str> = self.recipients.iter().map(String::as_str).collect();
        let body = json(&[
            ("message", Json::Str(&text)),
            ("number", Json::Str(&self.number)),
            ("recipients", Json::StrList(&recipients)),
        ]);
        post_json(agent, &self.url, &[], &body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notifiers::Kind;
    use crate::notifiers::tests::{agent, capture_server, message};

    #[test]
    fn validation() {
        for ok in [
            "+491701234567",
            "group.ZmFrZS1ncm91cC1pZA==",
            "3f2b8c1e-1234-4abc-9def-0123456789ab",
        ] {
            assert!(is_recipient(ok), "{ok}");
        }
        for bad in [
            "",
            "0170 1234567",
            "491701234567",
            "+49",
            "group.",
            "group.a b",
            "3f2b8c1e-1234-4abc-9def-0123456789",
        ] {
            assert!(!is_recipient(bad), "{bad}");
        }
    }

    #[test]
    fn sends_message() {
        let (url, rx) = capture_server("201 Created");
        let signal = Signal {
            url: format!("{url}/v2/send"),
            number: "+491701234567".into(),
            recipients: vec!["+491709876543".into(), "group.abc=".into()],
        };
        signal.send(&agent(), &message(Kind::Up)).unwrap();
        let got = rx.recv().unwrap();
        assert_eq!(got.request_line, "POST /v2/send HTTP/1.1");
        assert!(
            got.body.starts_with(r#"{"message":"UP: "#)
                && got.body.ends_with(
                    r#","number":"+491701234567","recipients":["+491709876543","group.abc="]}"#
                ),
            "{}",
            got.body
        );
    }
}
