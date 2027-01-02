//! 付款发出去了、还不知道结果的交易。付款前就写下,有了明确结果才删,所以中途关了软件也还在。

use serde::{Deserialize, Serialize};

use crate::{Result, Store, account_key};

/// 哪一种付款;两种分开记,互不拦。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Paying {
    /// 商店里买整款游戏
    Game,
    /// 游戏内购
    InGame,
    /// 用 Major 代币换贴纸;余额是代币枚数
    Tokens,
}

impl Paying {
    fn key(self) -> &'static str {
        match self {
            Self::Game => "desktop.buygame.unsure",
            Self::InGame => "desktop.purchase.unsure",
            Self::Tokens => "desktop.major.unsure",
        }
    }
}

/// Steam 推来的一次余额。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pushed {
    /// 最小单位
    pub cents: i64,
    /// 什么时候收到的,秒
    pub at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsurePayment {
    /// 账号名
    pub name: String,
    /// 交易号;内购的是自己编的编号
    pub transaction: String,
    /// 为什么不知道结果
    pub reason: String,
    /// 下面三个只有内购记;旧版本存的没有。余额的币种,ISO 代码
    #[serde(default)]
    pub currency: String,
    /// 下单前的余额,最小单位;说不准的不记
    #[serde(default)]
    pub before: Option<i64>,
    /// 下单后 Steam 最近一次推来的余额
    #[serde(default)]
    pub pushed: Option<Pushed>,
}

impl Store {
    pub fn unsure_payments(&self, paying: Paying) -> Result<Vec<UnsurePayment>> {
        Ok(self.setting(paying.key())?.unwrap_or_default())
    }

    /// 这个账号有没有还没核实的付款。
    pub fn has_unsure_payment(&self, paying: Paying, name: &str) -> Result<bool> {
        let key = account_key(name);
        Ok(self.unsure_payments(paying)?.iter().any(|payment| account_key(&payment.name) == key))
    }

    /// 同一笔交易再存一次就是换原因;已经收到的余额留着。
    pub fn save_unsure_payment(&self, paying: Paying, payment: UnsurePayment) -> Result<()> {
        let mut payments = self.unsure_payments(paying)?;
        match payments.iter_mut().find(|known| known.transaction == payment.transaction) {
            Some(known) => *known = UnsurePayment { pushed: payment.pushed.or(known.pushed), ..payment },
            None => payments.push(payment),
        }
        self.set_setting(paying.key(), &payments)
    }

    /// 把推来的余额记到这个账号还没核实的内购上。
    pub(crate) fn note_pushed_balance(&self, name: &str, cents: i64) -> Result<()> {
        let key = account_key(name);
        let mut payments = self.unsure_payments(Paying::InGame)?;
        let mut noted = false;
        for payment in payments.iter_mut().filter(|payment| account_key(&payment.name) == key) {
            payment.pushed = Some(Pushed { cents, at: chrono::Utc::now().timestamp() });
            noted = true;
        }
        if noted { self.set_setting(Paying::InGame.key(), &payments) } else { Ok(()) }
    }

    pub fn remove_unsure_payment(&self, paying: Paying, transaction: &str) -> Result<()> {
        let mut payments = self.unsure_payments(paying)?;
        payments.retain(|payment| payment.transaction != transaction);
        self.set_setting(paying.key(), &payments)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pushed_balances_are_noted() {
        let store = Store::in_memory().unwrap();
        let old = serde_json::json!([{"name": "Fake", "transaction": "1", "reason": "旧版本存的"}]);
        store.set_setting(Paying::InGame.key(), &old).unwrap();
        let payment = |name: &str, transaction: &str, reason: &str| UnsurePayment {
            name: name.into(),
            transaction: transaction.into(),
            reason: reason.into(),
            currency: "CNY".into(),
            before: Some(1000),
            pushed: None,
        };
        store.save_unsure_payment(Paying::InGame, payment("fake", "2", "a")).unwrap();
        store.save_unsure_payment(Paying::InGame, payment("other", "3", "a")).unwrap();
        store.save_unsure_payment(Paying::Game, payment("fake", "4", "a")).unwrap();
        store.update_wallet("FAKE", true, Some(8.1), Some(23)).unwrap();
        store.update_wallet("fake", false, None, None).unwrap();
        // 结果比余额后到,不能把余额冲掉
        store.save_unsure_payment(Paying::InGame, payment("fake", "2", "b")).unwrap();
        let known = store.unsure_payments(Paying::InGame).unwrap();
        let cents: Vec<_> = known.iter().map(|one| one.pushed.map(|pushed| pushed.cents)).collect();
        assert_eq!(cents, [Some(810), Some(810), None]);
        assert_eq!((known[1].reason.as_str(), known[1].before), ("b", Some(1000)));
        assert_eq!(store.unsure_payments(Paying::Game).unwrap()[0].pushed, None);
    }

    #[test]
    fn unsure_payments_stay_until_removed() {
        let store = Store::in_memory().unwrap();
        let payment = |transaction: &str, reason: &str| UnsurePayment {
            name: "Fake".into(),
            transaction: transaction.into(),
            reason: reason.into(),
            ..UnsurePayment::default()
        };
        assert!(!store.has_unsure_payment(Paying::Game, "fake").unwrap());
        store.save_unsure_payment(Paying::Game, payment("1", "a")).unwrap();
        store.save_unsure_payment(Paying::Game, payment("2", "b")).unwrap();
        store.save_unsure_payment(Paying::Game, payment("1", "c")).unwrap();
        assert_eq!(store.unsure_payments(Paying::Game).unwrap(), [payment("1", "c"), payment("2", "b")]);
        store.remove_unsure_payment(Paying::Game, "1").unwrap();
        assert!(store.has_unsure_payment(Paying::Game, "FAKE").unwrap());
        assert!(!store.has_unsure_payment(Paying::InGame, "fake").unwrap(), "两种分开记");
        store.remove_unsure_payment(Paying::Game, "2").unwrap();
        assert!(!store.has_unsure_payment(Paying::Game, "fake").unwrap());
        store.set_setting(Paying::Game.key(), &"坏的").unwrap();
        assert!(store.has_unsure_payment(Paying::Game, "fake").is_err(), "读不出来不能当成没有");
    }

    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// 随便怎么记、删、推余额,待核实的都不会自己消失,也不会拦错账号(e577aa1、b21f723)。
        #[test]
        fn unsure_payments_match_a_simple_model(
            steps in prop::collection::vec((0..4_u8, 0..3_usize, 0..4_u8, 0..3_usize), 0..25),
        ) {
            const KINDS: [Paying; 3] = [Paying::Game, Paying::InGame, Paying::Tokens];
            const NAMES: [&str; 3] = ["Alice", "bob", "carol"];
            let store = Store::in_memory().unwrap();
            // (种类, 交易号) → 账号
            let mut model: Vec<(usize, String, usize)> = Vec::new();
            for (step, kind, id, name) in steps {
                let id = id.to_string();
                match step {
                    0 | 1 => {
                        let payment = UnsurePayment {
                            name: NAMES[name].into(),
                            transaction: id.clone(),
                            reason: "超时".into(),
                            ..UnsurePayment::default()
                        };
                        store.save_unsure_payment(KINDS[kind], payment).unwrap();
                        model.retain(|known| (known.0, &known.1) != (kind, &id));
                        model.push((kind, id, name));
                    }
                    2 => {
                        store.remove_unsure_payment(KINDS[kind], &id).unwrap();
                        model.retain(|known| (known.0, &known.1) != (kind, &id));
                    }
                    _ => store.note_pushed_balance(NAMES[name], 1).unwrap(),
                }
                for (kind, paying) in KINDS.into_iter().enumerate() {
                    let count = model.iter().filter(|known| known.0 == kind).count();
                    prop_assert_eq!(store.unsure_payments(paying).unwrap().len(), count);
                    for (name, text) in NAMES.iter().enumerate() {
                        let blocked = model.iter().any(|known| (known.0, known.2) == (kind, name));
                        let text = text.to_uppercase();
                        prop_assert_eq!(store.has_unsure_payment(paying, &text).unwrap(), blocked);
                    }
                }
            }
        }
    }
}
