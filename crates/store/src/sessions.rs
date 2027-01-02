//! 登录会话(refreshToken、网页 cookie)和「应当保持在线」的记录。

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::db::now_iso;
use crate::{Result, Store, account_key};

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
    /// 这个账号的会话存在哪个键下。`session_key` 会把 `player` 和 `player_` 算成一样的,
    /// 那个键已经归别的账号时就换一个带全名的(`~` 不会出现在原来的键里)。
    fn session_place(&self, name: &str) -> Result<String> {
        let (shared, own) = (session_key(name), format!("{}~{}", session_key(name), account_key(name)));
        let owner = |key: &str| {
            let query = "SELECT account_name FROM steam_sessions WHERE session_key = ?";
            self.db.query_row(query, [key], |row| row.get::<_, String>(0)).optional()
        };
        if owner(&own)?.is_some() {
            return Ok(own);
        }
        // 很旧的会话可能没写账号名
        let free = owner(&shared)?.is_none_or(|owner| owner.is_empty() || account_key(&owner) == account_key(name));
        Ok(if free { shared } else { own })
    }

    pub fn session(&self, name: &str) -> Result<Option<Session>> {
        let query = "SELECT data FROM steam_sessions WHERE session_key = ?";
        let sealed: Option<String> =
            self.db.query_row(query, [self.session_place(name)?], |row| row.get(0)).optional()?;
        sealed.map(|sealed| self.open_session(&sealed)).transpose()
    }

    /// 会话上次存的时间(ISO);没有会话为 `None`。
    pub fn session_saved_at(&self, name: &str) -> Result<Option<String>> {
        let query = "SELECT updated_at FROM steam_sessions WHERE session_key = ?";
        Ok(self.db.query_row(query, [self.session_place(name)?], |row| row.get(0)).optional()?)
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
                self.session_place(&session.account_name)?,
                session.account_name,
                session.steam_id,
                self.vault.encrypt(&serde_json::to_string(session)?, PURPOSE)?,
                now_iso(),
            ],
        )?;
        Ok(())
    }

    pub fn remove_session(&self, name: &str) -> Result<()> {
        self.db.execute("DELETE FROM steam_sessions WHERE session_key = ?", [self.session_place(name)?])?;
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

    /// 两个不同的 Steam 账号名各有各的会话,删掉一个不影响另一个。
    #[test]
    fn different_accounts_never_share_a_session() {
        let store = Store::in_memory().unwrap();
        for (name, token) in [("player", "t1"), ("player_", "t2")] {
            let session = Session { account_name: name.into(), refresh_token: token.into(), ..Session::default() };
            store.put_session(&session).unwrap();
        }
        assert_eq!(store.session("player").unwrap().unwrap().refresh_token, "t1");
        assert!(store.session("_player").unwrap().is_none(), "没登录过的不能拿到别人的");
        assert!(store.session_saved_at("_player").unwrap().is_none());
    }

    /// 以前存下的会话照常能读;被别的账号顶掉过的,只归写着名字的那个。
    #[test]
    fn old_sessions_are_still_read() {
        let store = Store::in_memory().unwrap();
        let put = |key: &str, name: &str| {
            let sealed = store.vault.encrypt(r#"{"refreshToken":"old"}"#, PURPOSE).unwrap();
            let insert =
                "INSERT INTO steam_sessions (session_key, account_name, data, updated_at) VALUES (?, ?, ?, '')";
            store.db.execute(insert, [key, name, &sealed]).unwrap();
        };
        put("player", "player_");
        put("nameless", "");
        assert_eq!(store.session("player_").unwrap().unwrap().refresh_token, "old");
        assert_eq!(store.session("nameless").unwrap().unwrap().refresh_token, "old");
        assert!(store.session("player").unwrap().is_none());
    }

    proptest::proptest! {
        /// 随便怎么存、删,每个账号读到的都是自己最后存的。
        #[test]
        fn sessions_match_a_simple_model(steps in proptest::collection::vec((0..5_usize, proptest::option::of("[a-z]{3}")), 1..20)) {
            const NAMES: [&str; 5] = ["player", "player_", "_player", "__player__", "other"];
            let store = Store::in_memory().unwrap();
            let mut model: [Option<String>; 5] = Default::default();
            for (at, token) in steps {
                match &token {
                    Some(token) => store.put_session(&Session {
                        account_name: NAMES[at].into(), refresh_token: token.clone(), ..Session::default()
                    }).unwrap(),
                    None => store.remove_session(NAMES[at]).unwrap(),
                }
                model[at] = token;
                for (name, wanted) in NAMES.iter().zip(&model) {
                    let found = store.session(name).unwrap().map(|session| session.refresh_token);
                    proptest::prop_assert_eq!(&found, wanted);
                }
            }
        }

        /// 名字里只有字母数字、点和横线时,不同的名字一定分开存。
        #[test]
        fn plain_names_have_their_own_session(a in "[a-zA-Z0-9.-]{1,64}", b in "[a-zA-Z0-9.-]{1,64}") {
            proptest::prop_assert_eq!(session_key(&a) == session_key(&b), a == b);
        }
    }
}
