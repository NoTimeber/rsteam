//! 提交了、还不知道结果的钱包充值码。提交前就写下,有了明确结果才删,所以中途关了软件也还在。
//! 没核实的码还值钱,加密存。

use serde::{Deserialize, Serialize};

use crate::{Result, Store};

const KEY: &str = "desktop.wallet.unsure";
const PURPOSE: &str = "wallet-code";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsureCode {
    /// 兑到哪个账号
    pub name: String,
    pub code: String,
    /// 为什么不知道结果
    pub reason: String,
    /// 什么时候提交的,秒
    pub at: i64,
}

/// 比较充值码用的:不管大小写、横线和空格。
pub fn code_key(code: &str) -> String {
    code.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_uppercase).collect()
}

impl Store {
    pub fn unsure_codes(&self) -> Result<Vec<UnsureCode>> {
        let mut codes: Vec<UnsureCode> = self.setting(KEY)?.unwrap_or_default();
        for one in &mut codes {
            one.code = self.vault.decrypt(&one.code, PURPOSE)?;
        }
        Ok(codes)
    }

    /// 同一个码再存一次就是换原因。
    pub fn save_unsure_code(&self, code: UnsureCode) -> Result<()> {
        let mut codes = self.unsure_codes()?;
        codes.retain(|known| code_key(&known.code) != code_key(&code.code));
        codes.push(code);
        self.put_codes(codes)
    }

    pub fn remove_unsure_code(&self, code: &str) -> Result<()> {
        let mut codes = self.unsure_codes()?;
        codes.retain(|known| code_key(&known.code) != code_key(code));
        self.put_codes(codes)
    }

    fn put_codes(&self, mut codes: Vec<UnsureCode>) -> Result<()> {
        for one in &mut codes {
            one.code = self.vault.encrypt(&one.code, PURPOSE)?;
        }
        self.set_setting(KEY, &codes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_stay_sealed_until_removed() {
        let store = Store::in_memory().unwrap();
        let code = |code: &str, reason: &str| UnsureCode {
            name: "Fake".into(),
            code: code.into(),
            reason: reason.into(),
            at: 5,
        };
        store.save_unsure_code(code("AAAAA-BBBBB-CCCCC", "a")).unwrap();
        store.save_unsure_code(code("DDDDD-EEEEE-FFFFF", "b")).unwrap();
        store.save_unsure_code(code("aaaaabbbbbccccc", "c")).unwrap();
        let known = store.unsure_codes().unwrap();
        assert_eq!(known, [code("DDDDD-EEEEE-FFFFF", "b"), code("aaaaabbbbbccccc", "c")]);
        let raw = store.setting::<serde_json::Value>(KEY).unwrap().unwrap().to_string();
        assert!(!raw.contains("DDDDD") && !raw.contains("aaaaa"), "不能明文存");
        store.remove_unsure_code("AAAAA BBBBB CCCCC").unwrap();
        assert_eq!(store.unsure_codes().unwrap().len(), 1);
        store.set_setting(KEY, &"坏的").unwrap();
        assert!(store.unsure_codes().is_err(), "读不出来不能当成没有");
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

        /// 同一个码不管怎么写都算同一个:记一条,也删得掉。
        #[test]
        fn a_code_is_the_same_however_it_is_written(code in "[A-Z0-9]{15}", lower: bool, sign in "[ -]") {
            let store = Store::in_memory().unwrap();
            let other = [&code[..5], &code[5..10], &code[10..]].join(&sign);
            let other = if lower { other.to_lowercase() } else { other };
            let one = |code: &str| UnsureCode { code: code.into(), ..UnsureCode::default() };
            store.save_unsure_code(one(&code)).unwrap();
            store.save_unsure_code(one(&other)).unwrap();
            proptest::prop_assert_eq!(store.unsure_codes().unwrap(), [one(&other)]);
            store.remove_unsure_code(&code).unwrap();
            proptest::prop_assert!(store.unsure_codes().unwrap().is_empty());
        }
    }
}
