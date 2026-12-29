//! 用代币换贴纸的记录,新的在前。发出去之前就写下,所以中途关了软件也查得到。

use serde::{Deserialize, Serialize};

use crate::{Result, Store};

const KEY: &str = "desktop.major.redemptions";
/// 最多留这么多条,再多就丢最旧的
const CAPACITY: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// 余额扣对了,贴纸也到了
    Done,
    /// 发出去了,不知道换没换成
    Unsure,
    /// 用户说已经核实过了
    Checked,
    /// 没有发出去,代币没动
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedemptionRecord {
    /// 和待核实里的是同一个编号
    pub id: String,
    /// 秒
    pub at: i64,
    /// 账号名
    pub name: String,
    /// 印花编号
    pub sticker: u32,
    pub sticker_name: String,
    pub quantity: u32,
    /// 一共多少枚
    pub cost: u32,
    pub outcome: Outcome,
    /// 换完剩多少枚,或者为什么没换成
    pub note: String,
}

impl Store {
    pub fn redemptions(&self) -> Result<Vec<RedemptionRecord>> {
        Ok(self.setting(KEY)?.unwrap_or_default())
    }

    /// 同一个编号再存一次就是换结果。
    pub fn save_redemption(&self, record: RedemptionRecord) -> Result<()> {
        let mut records = self.redemptions()?;
        match records.iter_mut().find(|known| known.id == record.id) {
            Some(known) => *known = record,
            None => records.insert(0, record),
        }
        records.truncate(CAPACITY);
        self.set_setting(KEY, &records)
    }

    /// 待核实的改成已核实。
    pub fn check_redemption(&self, id: &str) -> Result<()> {
        let mut records = self.redemptions()?;
        let known = records.iter_mut().find(|known| known.id == id && known.outcome == Outcome::Unsure);
        let Some(known) = known else { return Ok(()) };
        known.outcome = Outcome::Checked;
        self.set_setting(KEY, &records)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redemptions_are_kept_newest_first() {
        let store = Store::in_memory().unwrap();
        let record = |id: usize, outcome| RedemptionRecord {
            id: id.to_string(),
            at: 0,
            name: "Fake".into(),
            sticker: 7,
            sticker_name: "甲".into(),
            quantity: 1,
            cost: 5,
            outcome,
            note: String::new(),
        };
        store.save_redemption(record(1, Outcome::Unsure)).unwrap();
        store.save_redemption(record(2, Outcome::Unsure)).unwrap();
        store.save_redemption(record(2, Outcome::Done)).unwrap();
        store.check_redemption("1").unwrap();
        store.check_redemption("2").unwrap();
        assert_eq!(store.redemptions().unwrap(), [record(2, Outcome::Done), record(1, Outcome::Checked)]);
        for id in 3..CAPACITY + 3 {
            store.save_redemption(record(id, Outcome::Done)).unwrap();
        }
        let known = store.redemptions().unwrap();
        assert_eq!((known.len(), known[CAPACITY - 1].id.as_str()), (CAPACITY, "3"));
    }
}
