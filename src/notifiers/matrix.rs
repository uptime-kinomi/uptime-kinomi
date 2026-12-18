//! `matrix`: messages to a Matrix room (SPEC.md §5.3), with the
//! client-server API: `PUT /_matrix/client/v3/rooms/{room}/send/
//! m.room.message/{txn}` and an access token in the `Authorization`
//! header. The transaction ID is derived from the message, so a retry
//! after a lost answer is not shown twice.

use std::path::PathBuf;

use serde::Deserialize;

use super::{Context, Json, Message, Target, check_token, check_url, json, put_json};
use crate::config::FileProblems;
use crate::config::secret::Secret;
use crate::encoding::percent_encode;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatrixFile {
    homeserver: String,
    room_id: String,
    access_token: Option<String>,
    access_token_file: Option<PathBuf>,
}

pub struct Matrix {
    homeserver: String,
    room_id: String,
    access_token: Secret,
}

/// `!` and an opaque ID: `!abc:example.org`, or `!abc` (room version 12
/// and later have no server name).
fn is_room_id(id: &str) -> bool {
    id.strip_prefix('!').is_some_and(|rest| {
        !rest.is_empty() && id.len() <= 255 && rest.bytes().all(|b| b.is_ascii_graphic())
    })
}

pub fn build(file: MatrixFile, ctx: &Context, p: &mut FileProblems) -> Option<Matrix> {
    check_url("matrix.homeserver", &file.homeserver, p);
    if file.homeserver.contains(['?', '#']) {
        p.error("matrix.homeserver must be the server's base URL, without ? or #");
    }
    if !is_room_id(&file.room_id) {
        if file.room_id.starts_with('#') {
            p.error(
                "matrix.room_id must be the room's ID (!...), not its address (#...): \
                 see the room's settings, \"Advanced\"",
            );
        } else {
            p.error("matrix.room_id must be a room ID (!...)");
        }
    }
    let token = ctx.secret(
        "matrix.access_token",
        file.access_token.as_deref(),
        file.access_token_file.as_deref(),
        p,
    );
    let Some(access_token) = token else {
        p.error("matrix needs access_token or access_token_file");
        return None;
    };
    check_token(
        "matrix.access_token",
        access_token.expose(),
        &file.homeserver,
        p,
    );
    Some(Matrix {
        homeserver: file.homeserver.trim_end_matches('/').to_string(),
        room_id: file.room_id,
        access_token,
    })
}

/// The same for every attempt of one message, different for others.
fn transaction_id(m: &Message) -> String {
    format!("kinomi.{}.{}.{}", m.time, m.kind.name(), m.monitor_id)
}

impl Target for Matrix {
    fn send(&self, agent: &ureq::Agent, m: &Message) -> Result<(), super::Failure> {
        let url = format!(
            "{}/_matrix/client/v3/rooms/{}/send/m.room.message/{}",
            self.homeserver,
            percent_encode(&self.room_id),
            percent_encode(&transaction_id(m))
        );
        let text = m.text();
        let body = json(&[("msgtype", Json::Str("m.text")), ("body", Json::Str(&text))]);
        let auth = format!("Bearer {}", self.access_token.expose());
        put_json(agent, &url, &[("Authorization", &auth)], &body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::notifiers::Kind;
    use crate::notifiers::tests::{agent, capture_server, message};

    #[test]
    fn room_ids() {
        for ok in ["!abc:example.org", "!AbC123xyz", "!a:matrix.org"] {
            assert!(is_room_id(ok), "{ok}");
        }
        for bad in ["", "!", "#room:example.org", "abc", "!a b", "!a\n"] {
            assert!(!is_room_id(bad), "{bad}");
        }
    }

    #[test]
    fn sends_message() {
        let (url, rx) = capture_server("200 OK");
        let matrix = Matrix {
            homeserver: url,
            room_id: "!room:example.org".into(),
            access_token: Secret::for_tests("syt_abc"),
        };
        let m = message(Kind::Down);
        matrix.send(&agent(), &m).unwrap();
        let got = rx.recv().unwrap();
        assert_eq!(
            got.request_line,
            format!(
                "PUT /_matrix/client/v3/rooms/%21room%3Aexample.org/send/m.room.message/kinomi.{}.down.blog HTTP/1.1",
                m.time
            )
        );
        assert!(
            got.headers
                .iter()
                .any(|h| h == "Authorization: Bearer syt_abc"
                    || h == "authorization: Bearer syt_abc")
        );
        assert!(
            got.body
                .starts_with(r#"{"msgtype":"m.text","body":"DOWN: "#),
            "{}",
            got.body
        );
        // A refused token.
        let (url, _) = capture_server("401 Unauthorized");
        let matrix = Matrix {
            homeserver: url,
            room_id: "!r".into(),
            access_token: Secret::for_tests("x"),
        };
        assert_eq!(matrix.send(&agent(), &m).unwrap_err().msg, "HTTP 401");
    }
}
