//! Major 贴纸的价格(VolatileShopSubscribe,9228)和兑换(ClientRedeemMissionReward,9209)。
//! steam-vent 的消息定义里还没有这些字段,自己编解码。

use steam_vent_proto::protobuf::{self, CodedInputStream, CodedOutputStream, rt};

pub const VOLATILE_SHOP_SUBSCRIBE: u32 = 9228;
pub const REDEEM_MISSION_REWARD: u32 = 9209;
/// 贴纸物品的 defindex(价格键的低 16 位)
pub const STICKER_DEF_INDEX: u64 = 1209;

/// CMsgVolatileShopSubscribe 里用到的字段。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShopSubscribe {
    /// 容器编号
    pub defidx: u32,
    /// 价格表,Valve LZMA 压缩
    pub payload: Vec<u8>,
}

impl ShopSubscribe {
    /// 订阅请求:只带容器编号。
    pub fn request(defidx: u32) -> protobuf::Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut stream = CodedOutputStream::vec(&mut out);
        stream.write_uint32(1, defidx)?;
        stream.flush()?;
        drop(stream);
        Ok(out)
    }

    pub fn parse(bytes: &[u8]) -> protobuf::Result<Self> {
        let mut message = Self::default();
        let mut input = CodedInputStream::from_bytes(bytes);
        while let Some(tag) = input.read_raw_tag_or_eof()? {
            match tag {
                8 => message.defidx = input.read_uint32()?,
                42 => message.payload = input.read_bytes()?,
                _ => rt::skip_field_for_tag(tag, &mut input)?,
            }
        }
        Ok(message)
    }
}

/// 贴纸在商店里的编号,价格表的键就是它。
pub fn sticker_key(sticker: u32) -> u64 {
    0xF << 60 | u64::from(sticker) << 16 | STICKER_DEF_INDEX
}

/// CMsgGCCstrike15_v2_ClientRedeemMissionReward 里兑换贴纸用到的字段。
///
/// 字段号来自公开的消息定义,填法照游戏界面兑换时传的 (credits_id, 余额, 总价, 物品编号列表)。
/// 2026-12-29 真实换成过一张;一次换多张还没有真实样本。redeem_id 是军械库用的,这里不填。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RedeemRequest {
    pub campaign_id: u32,
    pub balance: u32,
    pub cost: u32,
    /// 每张一个,同一种换几张就重复几次
    pub items: Vec<u64>,
}

impl RedeemRequest {
    pub fn encode(&self) -> protobuf::Result<Vec<u8>> {
        let mut out = Vec::new();
        let mut stream = CodedOutputStream::vec(&mut out);
        stream.write_uint32(1, self.campaign_id)?;
        stream.write_uint32(3, self.balance)?;
        stream.write_uint32(4, self.cost)?;
        for item in &self.items {
            stream.write_uint64(6, *item)?;
        }
        stream.flush()?;
        drop(stream);
        Ok(out)
    }
}

/// 一条价格。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PriceEntry {
    pub key: u64,
    /// 现价(枚)
    pub cost: u32,
    /// 折扣,千分之一百分点(-60000 = -60%)
    pub trend: i32,
    pub low: u32,
    /// 原价(枚)
    pub high: u32,
}

impl PriceEntry {
    /// 印花编号;不是贴纸时为 None。键 = 0xF<<60 | 印花编号<<16 | 1209。
    pub fn sticker_id(&self) -> Option<u32> {
        (self.key >> 60 == 0xF && self.key & 0xFFFF == STICKER_DEF_INDEX).then_some((self.key >> 16) as u32)
    }
}

/// 解码解压后的 CMsgVolatileContainerPricesheet。
pub fn parse_price_sheet(bytes: &[u8]) -> protobuf::Result<Vec<PriceEntry>> {
    let mut entries = Vec::new();
    let mut input = CodedInputStream::from_bytes(bytes);
    while let Some(tag) = input.read_raw_tag_or_eof()? {
        if tag == 18 {
            entries.push(parse_entry(&input.read_bytes()?)?);
        } else {
            rt::skip_field_for_tag(tag, &mut input)?;
        }
    }
    Ok(entries)
}

fn parse_entry(bytes: &[u8]) -> protobuf::Result<PriceEntry> {
    let mut entry = PriceEntry::default();
    let mut input = CodedInputStream::from_bytes(bytes);
    while let Some(tag) = input.read_raw_tag_or_eof()? {
        match tag {
            9 => entry.key = input.read_fixed64()?,
            16 => entry.cost = input.read_uint32()?,
            24 => entry.trend = input.read_sint32()?,
            32 => entry.low = input.read_uint32()?,
            40 => entry.high = input.read_uint32()?,
            _ => rt::skip_field_for_tag(tag, &mut input)?,
        }
    }
    Ok(entry)
}

#[cfg(test)]
mod tests {
    use super::*;

    proptest::proptest! {
        /// 印花编号和商店里的键来回都对得上。
        #[test]
        fn sticker_keys_come_back(sticker: u32) {
            let entry = PriceEntry { key: sticker_key(sticker), ..PriceEntry::default() };
            proptest::prop_assert_eq!(entry.sticker_id(), Some(sticker));
        }

        /// 随便什么字节都不会让它崩溃。
        #[test]
        fn garbage_is_refused_quietly(bytes in proptest::collection::vec(0..=255_u8, 0..64)) {
            let _ = (ShopSubscribe::parse(&bytes), parse_price_sheet(&bytes));
        }
    }
}
