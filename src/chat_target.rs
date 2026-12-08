use std::borrow::Cow;
use std::str::FromStr;

use crate::error::{TeleError, TeleResult};

fn canonical_target<'a>(s: &'a str, flag: &str) -> TeleResult<Cow<'a, str>> {
    let t = s.trim();
    match crate::entities::classify_tg_scheme(t) {
        Some(crate::entities::Target::Invalid) => {
            return Err(TeleError::Usage(format!(
                "--{flag} \"{t}\" is not a supported tg:// link; use tg://user?id=<id> or tg://resolve?domain=<username>"
            )));
        }
        Some(crate::entities::Target::Numeric(id)) => return Ok(Cow::Owned(id.to_string())),
        Some(crate::entities::Target::Link(username)) => return Ok(Cow::Owned(username)),
        _ => {}
    }
    let is_bare_me = matches!(
        crate::entities::parse_target(t),
        Ok(target) if target.msg_id.is_none() && target.peer_ref.eq_ignore_ascii_case("me")
    );
    if is_bare_me {
        return Ok(Cow::Borrowed("me"));
    }
    Ok(Cow::Borrowed(t))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ChatTarget(String);

impl ChatTarget {
    pub fn parse(s: &str) -> TeleResult<Self> {
        Self::parse_flag(s, "chat")
    }

    pub fn parse_flag(s: &str, flag: &str) -> TeleResult<Self> {
        if s.trim().is_empty() {
            return Err(TeleError::Usage(format!("--{flag} must not be empty")));
        }
        let s = canonical_target(s, flag)?;
        let s: &str = &s;
        let target = crate::entities::parse_target(s).map_err(|e| {
            TeleError::Usage(format!(
                "--{flag} {s:?} is not a valid target: {}",
                e.message()
            ))
        })?;
        if target.msg_id.is_some() {
            return Err(TeleError::Usage(format!(
                "--{flag} \"{s}\" carries a deep-link message id; deep-link message ids are only accepted by: tele msg get"
            )));
        }
        Ok(Self(s.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }

    pub(crate) fn new_unchecked(s: String) -> Self {
        Self(s)
    }
}

impl FromStr for ChatTarget {
    type Err = TeleError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl std::fmt::Display for ChatTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for ChatTarget {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<ChatTarget> for String {
    fn from(c: ChatTarget) -> Self {
        c.0
    }
}

impl<'de> serde::Deserialize<'de> for ChatTarget {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

impl serde::Serialize for ChatTarget {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.0)
    }
}

impl rmcp::schemars::JsonSchema for ChatTarget {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("ChatTarget")
    }

    fn json_schema(
        generator: &mut rmcp::schemars::generate::SchemaGenerator,
    ) -> rmcp::schemars::Schema {
        String::json_schema(generator)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tg_user_link_maps_to_numeric_id() {
        let t = ChatTarget::parse_flag("tg://user?id=12345", "chat").unwrap();
        assert_eq!(t.as_str(), "12345");
        let t = ChatTarget::parse_flag("TG://USER?ID=12345", "chat").unwrap();
        assert_eq!(t.as_str(), "12345");
    }

    #[test]
    fn tg_resolve_link_maps_to_username() {
        let t = ChatTarget::parse_flag("tg://resolve?domain=durov", "chat").unwrap();
        assert_eq!(t.as_str(), "durov");
    }

    #[test]
    fn tg_scheme_parsers_agree_on_every_input() {
        for raw in [
            "tg://user?id=12345",
            "tg://user?id=0",
            "tg://user?id=",
            "tg://user?id=abc",
            "tg://user?id=-1",
            "tg://user",
            "tg://user?id=9223372036854775807",
            "tg://user?id=9223372036854775808",
            "tg://resolve?domain=durov",
            "tg://resolve?domain=",
            "tg://resolve",
            "tg://topic?id=1",
            "tg://",
            "tg://USER?ID=42",
            "tg://user?ID=42",
            "tg://user?id=042",
            "tg://user?id=007",
            "TG://USER?ID=00042",
            "tg:x",
        ] {
            let via_chat_target = ChatTarget::parse_flag(raw, "chat").map(|t| t.into_string());
            let via_entities = crate::entities::parse_target(raw).and_then(|t| {
                if t.msg_id.is_some() {
                    Err(TeleError::Usage("deep link".to_string()))
                } else {
                    Ok(t.peer_ref)
                }
            });
            assert_eq!(
                via_chat_target.as_ref().ok(),
                via_entities.as_ref().ok(),
                "{raw}: chat_target={via_chat_target:?} entities={via_entities:?}"
            );
        }
        for (raw, canonical) in [
            ("tg://user?id=042", "42"),
            ("tg://user?id=007", "7"),
            ("TG://USER?ID=00042", "42"),
        ] {
            assert_eq!(
                ChatTarget::parse_flag(raw, "chat").unwrap().as_str(),
                canonical,
                "{raw}"
            );
            assert_eq!(
                crate::entities::parse_target(raw).unwrap().peer_ref,
                canonical,
                "{raw}"
            );
        }
    }

    #[test]
    fn unsupported_tg_links_are_rejected_offline() {
        for raw in [
            "tg://user?id=",
            "tg://user?id=abc",
            "tg://user?id=0",
            "tg://resolve?domain=",
            "tg://unknown?x=1",
            "tg://",
        ] {
            let err = ChatTarget::parse_flag(raw, "chat").unwrap_err();
            assert!(matches!(err, TeleError::Usage(_)), "{raw}: {err}");
        }
    }

    #[test]
    fn me_is_case_insensitive_and_canonicalized() {
        for raw in [
            "me",
            "Me",
            "mE",
            "ME",
            "@me",
            "@ME",
            " me ",
            "https://t.me/Me",
            "t.me/ME",
        ] {
            let t = ChatTarget::parse_flag(raw, "chat").unwrap();
            assert_eq!(t.as_str(), "me", "{raw}");
        }
        let err = ChatTarget::parse_flag("https://t.me/Me/42", "chat").unwrap_err();
        assert!(matches!(err, TeleError::Usage(_)), "{err}");
        assert!(err.message().contains("deep-link"), "{err}");
    }

    #[test]
    fn ordinary_targets_are_stored_unchanged() {
        for raw in [
            "@durov",
            "Durov",
            "https://t.me/durov",
            "-1001234567890",
            "+989121234567",
        ] {
            let t = ChatTarget::parse_flag(raw, "chat").unwrap();
            assert_eq!(t.as_str(), raw, "{raw}");
        }
    }
}
