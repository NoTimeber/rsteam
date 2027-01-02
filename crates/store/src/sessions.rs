//! 登录会话(refreshToken、网页 cookie)和「应当保持在线」的记录。

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::db::now_iso;
use crate::{Result, Store};

const PURPOSE: &str = "steam_session";

/// 字段名和 Node 版的会话 JSON 相同,不认识的字段原样留着。
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Session {
    #[serde(deserialize_with = "text")]
    pub account_name: String,
    #[serde(rename = "steamID", deserialize_with = "text")]
    pub steam_id: String,
    #[serde(deserialize_with = "text")]
    pub persona_name: String,
    #[serde(deserialize_with = "text")]
    pub refresh_token: String,
    #[serde(deserialize_with = "text")]
    pub cookie_header: String,
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// Node 版里这些字段可能是 null。
fn text<'de, D: serde::Deserializer<'de>>(input: D) -> std::result::Result<String, D::Error> {
    Ok(match Value::deserialize(input)? {
        Value::String(text) => text,
        Value::Null => String::new(),
        other => other.to_string(),
    })
}

/// 会话的键,规则和 Node 版的 safeName 相同。
pub fn session_key(name: &str) -> String {
    let mut key = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-') {
            key.push(ch);
        } else if !key.ends_with('\u{1}') {
            // 一串别的字符合成一个 _
            key.push('\u{1}');
        }
    }
    let key = key.replace('\u{1}', "_");
    let key: String = key.trim_matches('_').chars().take(80).collect();
    if key.is_empty() { "session".to_owned() } else { key }
}

impl Store {
    pub fn session(&self, name: &str) -> Result<Option<Session>> {
        let sealed: Option<String> = self
            .db
            .query_row("SELECT data FROM steam_sessions WHERE session_key = ?", [session_key(name)], |row| row.get(0))
            .optional()?;
        sealed.map(|sealed| self.open_session(&sealed)).transpose()
    }

    /// 会话上次存的时间(ISO);没有会话为 `None`。
    pub fn session_saved_at(&self, name: &str) -> Result<Option<String>> {
        let query = "SELECT updated_at FROM steam_sessions WHERE session_key = ?";
        Ok(self.db.query_row(query, [session_key(name)], |row| row.get(0)).optional()?)
    }

    fn open_session(&self, sealed: &str) -> Result<Session> {
        Ok(serde_json::from_str(&self.vault.decrypt(sealed, PURPOSE)?)?)
    }

    pub fn put_session(&self, session: &Session) -> Result<()> {
        self.db.execute(
            "INSERT INTO steam_sessions (session_key, account_name, steam_id, data, updated_at) VALUES (?, ?, ?, ?, ?)
             ON CONFLICT(session_key) DO UPDATE SET account_name = excluded.account_name,
                steam_id = excluded.steam_id, data = excluded.data, updated_at = excluded.updated_at",
            params![
                session_key(&session.account_name),
                session.account_name,
                session.steam_id,
                self.vault.encrypt(&serde_json::to_string(session)?, PURPOSE)?,
                now_iso(),
            ],
        )?;
        Ok(())
    }

    pub fn remove_session(&self, name: &str) -> Result<()> {
        self.db.execute("DELETE FROM steam_sessions WHERE session_key = ?", [session_key(name)])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_keeps_unknown_fields() {
        let store = Store::in_memory().unwrap();
        let json = r#"{"accountName":"Alice","steamID":null,"refreshToken":"t","cookies":["a=1"],"balance":3}"#;
        let session: Session = serde_json::from_str(json).unwrap();
        store.put_session(&session).unwrap();
        let back = store.session("Alice").unwrap().unwrap();
        assert_eq!((back.refresh_token.as_str(), back.steam_id.as_str()), ("t", ""));
        assert_eq!(back.other["cookies"][0], "a=1");
    }

    /// 反例(还没修):两个不同的 Steam 账号名共用一份会话,后登录的会顶掉先登录的,
    /// 用前一个名字取到的是后一个账号的令牌。修好后把 `ignore` 去掉。
    #[test]
    #[ignore = "已知反例,等用户决定怎么修"]
    fn different_accounts_never_share_a_session() {
        let store = Store::in_memory().unwrap();
        for (name, token) in [("player", "t1"), ("player_", "t2")] {
            let session = Session { account_name: name.into(), refresh_token: token.into(), ..Session::default() };
            store.put_session(&session).unwrap();
        }
        assert_eq!(store.session("player").unwrap().unwrap().refresh_token, "t1");
    }

    proptest::proptest! {
        /// 名字里只有字母数字、点和横线时,不同的名字一定分开存。
        #[test]
        fn plain_names_have_their_own_session(a in "[a-zA-Z0-9.-]{1,64}", b in "[a-zA-Z0-9.-]{1,64}") {
            proptest::prop_assert_eq!(session_key(&a) == session_key(&b), a == b);
        }
    }
}
