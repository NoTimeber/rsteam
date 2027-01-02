//! CS2 Major 代币:余额、激活买来的代币、贴纸价格、用代币换贴纸。
//!
//! 激活和兑换是按公开的消息定义写的;兑换真实换成过一张。

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use serde::{Deserialize, Serialize};
use steam_vent_proto::csgo::base_gcmessages::{CMsgUseItem, CSOEconItem};
use steam_vent_proto::csgo::cstrike15_gcmessages::CSOAccountSeasonalOperation;
use steam_vent_proto::csgo::gcsdk_gcmessages::{CMsgClientWelcome, CMsgSOMultipleObjects, CMsgSOSingleObject};
use steam_vent_proto::protobuf::Message;
use tokio::time::{Instant, timeout_at};

use super::{Line, REPLY_TIMEOUT};
use crate::cs2::WELCOME;
use crate::gc::{CS2_APP_ID, Game, GcPacket, JOB_NONE};
use crate::lzma;
use crate::volatile::{
    REDEEM_MISSION_REWARD, RedeemRequest, STICKER_DEF_INDEX, ShopSubscribe, VOLATILE_SHOP_SUBSCRIBE, parse_price_sheet,
    sticker_key,
};

/// 当前 Major。换届时照游戏里 items_event_current_generated_store.js 的 g_ActiveTournamentInfo 改。
pub const NAME: &str = "新加坡 2026";
/// credits_id:余额记在哪个赛季
const SEASON: u32 = 13;
/// itemid_charge:代币商品
pub const TOKEN: u32 = 5409;
/// itemid_dynamic_stickers、itemid_champion_stickers:贴纸价格所在的容器
const STICKER_CONTAINERS: [u32; 2] = [5416, 5425];

const SO_CREATE: u32 = 21;
const SO_UPDATE: u32 = 22;
const SO_DESTROY: u32 = 23;
const SO_UPDATE_MULTIPLE: u32 = 26;
const USE_ITEM: u32 = 1025;
const ITEM_TYPE: i32 = 1;
/// CSOAccountSeasonalOperation 登记了两个类型号
const SEASONAL_TYPES: [i32; 2] = [40, 41];
/// 一份代币有多少枚;物品上没写时是 100
const ATTRIBUTE_AMOUNT: u32 = 268;
const DEFAULT_AMOUNT: u32 = 100;
/// 价目表里的代币价是这么多枚的价,游戏里最少也买这么多
pub const TOKENS_PER_ITEM: u32 = DEFAULT_AMOUNT;
/// 贴纸物品上记印花编号的属性
const ATTRIBUTE_STICKER: u32 = 113;
/// 一次最多换几张同样的,和游戏购物车一样
pub const MAX_REDEEM: u32 = 10;
/// 物品消失和余额更新是两条消息,先后不定
const SETTLE: Duration = Duration::from_secs(2);

/// 一个账号的代币,跟着 GC 的消息更新。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Tokens {
    /// 激活过、能用的;`None` 是还没读到
    pub balance: Option<u32>,
    /// 买了还没激活的:物品编号 → 枚数
    pub unused: BTreeMap<u64, u32>,
}

impl Tokens {
    /// 看一条 GC 消息;有变化时返回 true。
    pub fn follow(&mut self, packet: &GcPacket) -> bool {
        if packet.app_id != CS2_APP_ID {
            return false;
        }
        let before = self.clone();
        // 解不开的当没收到
        let _ = self.read(packet);
        *self != before
    }

    fn read(&mut self, packet: &GcPacket) -> steam_vent_proto::protobuf::Result<()> {
        match packet.msg_type {
            WELCOME => {
                let welcome = CMsgClientWelcome::parse_from_bytes(&packet.body)?;
                let kinds = welcome.outofdate_subscribed_caches.iter().flat_map(|cache| &cache.objects);
                let mut objects = kinds
                    .flat_map(|kind| kind.object_data.iter().map(|data| (kind.type_id(), data.as_slice())))
                    .peekable();
                if objects.peek().is_some() {
                    // 欢迎消息带的是全部:没有这届的记录就是没有代币
                    *self = Self { balance: Some(0), unused: BTreeMap::new() };
                }
                for (kind, data) in objects {
                    self.put(kind, data)?;
                }
            }
            SO_CREATE | SO_UPDATE => {
                let object = CMsgSOSingleObject::parse_from_bytes(&packet.body)?;
                self.put(object.type_id(), object.object_data())?;
            }
            SO_DESTROY => {
                let object = CMsgSOSingleObject::parse_from_bytes(&packet.body)?;
                if object.type_id() == ITEM_TYPE {
                    self.unused.remove(&CSOEconItem::parse_from_bytes(object.object_data())?.id());
                }
            }
            SO_UPDATE_MULTIPLE => {
                for object in CMsgSOMultipleObjects::parse_from_bytes(&packet.body)?.objects_modified {
                    self.put(object.type_id(), object.object_data())?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn put(&mut self, kind: i32, data: &[u8]) -> steam_vent_proto::protobuf::Result<()> {
        if SEASONAL_TYPES.contains(&kind) {
            let season = CSOAccountSeasonalOperation::parse_from_bytes(data)?;
            if season.season_value() == SEASON {
                self.balance = Some(season.redeemable_balance());
            }
        } else if kind == ITEM_TYPE {
            let item = CSOEconItem::parse_from_bytes(data)?;
            if item.def_index() == TOKEN {
                let amount = item.attribute.iter().find(|attribute| attribute.def_index() == ATTRIBUTE_AMOUNT);
                let amount = amount.and_then(|attribute| attribute.value_bytes().first_chunk().copied());
                self.unused.insert(item.id(), amount.map_or(DEFAULT_AMOUNT, u32::from_le_bytes));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Activated {
    /// 看到代币从库存消失或余额变多了;false 是发出去了但没等到变化,不能直接重试
    pub confirmed: bool,
    pub balance: Option<u32>,
}

/// 激活一份代币。不能撤销,激活后不能退款。
pub async fn activate(line: &impl Line, mut tokens: Tokens, item: u64) -> Result<Activated, String> {
    if !tokens.unused.contains_key(&item) {
        return Err("库存里没有这份未激活的代币，请重新读取".to_owned());
    }
    let had = tokens.balance.unwrap_or(0);
    let mut request = CMsgUseItem::new();
    request.set_item_id(item);
    let request = request.write_to_bytes().map_err(|error| error.to_string())?;
    let mut packets = line.packets();
    line.send(Game::Cs2, USE_ITEM, JOB_NONE, request).await?;

    let richer = |tokens: &Tokens| tokens.balance.unwrap_or(0) > had;
    let gone = |tokens: &Tokens| richer(tokens) || !tokens.unused.contains_key(&item);
    let confirmed = watch(&mut packets, &mut tokens, REPLY_TIMEOUT, gone).await;
    if confirmed {
        watch(&mut packets, &mut tokens, SETTLE, richer).await;
    }
    Ok(Activated { confirmed, balance: tokens.balance })
}

/// 跟着消息更新,直到符合或超时。
async fn watch(
    packets: &mut BoxStream<'static, GcPacket>,
    tokens: &mut Tokens,
    limit: Duration,
    done: impl Fn(&Tokens) -> bool,
) -> bool {
    let deadline = Instant::now() + limit;
    while !done(tokens) {
        let Ok(Some(packet)) = timeout_at(deadline, packets.next()).await else { return false };
        tokens.follow(&packet);
    }
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StickerPrice {
    pub id: u32,
    pub name: String,
    /// 现价(枚);打折时比原价低
    pub price: u32,
    pub regular: u32,
}

/// 全部贴纸的价格,便宜的在前;第二个值说明哪些没查全(都查到时为空)。
pub async fn sticker_prices(line: &impl Line) -> Result<(Vec<StickerPrice>, String), String> {
    let mut packets = line.packets();
    for container in STICKER_CONTAINERS {
        let request = ShopSubscribe::request(container).map_err(|error| error.to_string())?;
        line.send(Game::Cs2, VOLATILE_SHOP_SUBSCRIBE, JOB_NONE, request).await?;
    }
    let mut replies: HashMap<u32, Vec<u8>> = HashMap::new();
    let deadline = Instant::now() + REPLY_TIMEOUT;
    while !STICKER_CONTAINERS.iter().all(|container| replies.contains_key(container)) {
        let Ok(Some(packet)) = timeout_at(deadline, packets.next()).await else { break };
        if packet.app_id == CS2_APP_ID
            && packet.msg_type == VOLATILE_SHOP_SUBSCRIBE
            && let Ok(reply) = ShopSubscribe::parse(&packet.body)
            && !reply.payload.is_empty()
        {
            replies.insert(reply.defidx, reply.payload);
        }
    }

    let (mut found, mut problems) = (BTreeMap::new(), Vec::new());
    for container in STICKER_CONTAINERS {
        let Some(payload) = replies.get(&container) else {
            problems.push(format!("容器 {container} 没有返回价格"));
            continue;
        };
        let prices = read_prices(payload);
        if prices.is_empty() {
            problems.push(format!("容器 {container} 的价格格式认不出来"));
        }
        found.extend(prices.into_iter().map(|(id, price, regular)| (id, (price, regular))));
    }
    let problems = problems.join("；");
    if found.is_empty() {
        return Err(format!("没有查到贴纸价格：{problems}"));
    }
    let mut names = super::items::sticker_names(&found.keys().copied().collect::<Vec<_>>());
    let mut stickers: Vec<(usize, StickerPrice)> = found
        .into_iter()
        .map(|(id, (price, regular))| {
            let (at, name) = names.remove(&id).unwrap_or_else(|| (usize::MAX, "不认得的印花".to_owned()));
            (at, StickerPrice { id, name, price, regular })
        })
        .collect();
    stickers.sort_by_key(|(at, sticker)| (sticker.price, *at, sticker.id));
    Ok((stickers.into_iter().map(|(_, sticker)| sticker).collect(), problems))
}

/// 要换的贴纸,单价是用户确认过的。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redemption {
    pub sticker: u32,
    pub name: String,
    pub quantity: u32,
    /// 一张多少枚
    pub price: u32,
}

impl Redemption {
    pub fn cost(&self) -> u32 {
        self.price.saturating_mul(self.quantity)
    }
}

/// 兑换请求发出去之后看到的变化。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Redeemed {
    /// 余额刚好少了该花的,贴纸也都到了;false 是不知道换没换成,不能直接重试
    pub confirmed: bool,
    /// 到了几张要的贴纸
    pub arrived: u32,
    /// 到了别的贴纸:印花编号
    pub others: Vec<u32>,
    pub balance: Option<u32>,
    /// 发送时出的错
    pub error: String,
}

/// 用代币换贴纸。不能撤销。返回错误时一定没有发出去;发出去之后的情况都在 [`Redeemed`] 里。
pub async fn redeem(line: &impl Line, mut tokens: Tokens, order: &Redemption) -> Result<Redeemed, String> {
    let cost = order.cost();
    if order.price == 0 || !(1..=MAX_REDEEM).contains(&order.quantity) {
        return Err(format!("一次只能换 1 到 {MAX_REDEEM} 张"));
    }
    let had = tokens.balance.ok_or("还没读到代币余额")?;
    let left = had.checked_sub(cost).ok_or_else(|| format!("代币不够：要 {cost} 枚，只有 {had} 枚"))?;
    let items = vec![sticker_key(order.sticker); order.quantity as usize];
    let request = RedeemRequest { campaign_id: SEASON, balance: had, cost, items };
    let request = request.encode().map_err(|error| error.to_string())?;

    let mut packets = line.packets();
    let error = line.send(Game::Cs2, REDEEM_MISSION_REWARD, JOB_NONE, request).await.err().unwrap_or_default();
    let mut stickers: BTreeMap<u64, u32> = BTreeMap::new();
    let count = |stickers: &BTreeMap<u64, u32>| stickers.values().filter(|id| **id == order.sticker).count() as u32;
    let deadline = Instant::now() + REPLY_TIMEOUT;
    let mut confirmed = false;
    while !confirmed {
        let Ok(Some(packet)) = timeout_at(deadline, packets.next()).await else { break };
        tokens.follow(&packet);
        stickers.extend(new_stickers(&packet));
        confirmed = tokens.balance == Some(left) && count(&stickers) >= order.quantity;
    }
    let others = stickers.values().copied().filter(|id| *id != order.sticker).collect();
    Ok(Redeemed { confirmed, arrived: count(&stickers), others, balance: tokens.balance, error })
}

/// 一条 GC 消息里新到的贴纸:(物品编号, 印花编号)。
fn new_stickers(packet: &GcPacket) -> Vec<(u64, u32)> {
    if packet.app_id != CS2_APP_ID {
        return Vec::new();
    }
    let objects: Vec<(i32, Vec<u8>)> = match packet.msg_type {
        SO_CREATE => CMsgSOSingleObject::parse_from_bytes(&packet.body)
            .map(|mut object| vec![(object.type_id(), object.take_object_data())])
            .unwrap_or_default(),
        SO_UPDATE_MULTIPLE => CMsgSOMultipleObjects::parse_from_bytes(&packet.body)
            .map(|objects| objects.objects_modified)
            .unwrap_or_default()
            .into_iter()
            .map(|mut object| (object.type_id(), object.take_object_data()))
            .collect(),
        _ => return Vec::new(),
    };
    let items = objects.iter().filter(|(kind, _)| *kind == ITEM_TYPE);
    items
        .filter_map(|(_, data)| {
            let item = CSOEconItem::parse_from_bytes(data).ok()?;
            let sticker = item.attribute.iter().find(|attribute| attribute.def_index() == ATTRIBUTE_STICKER)?;
            let sticker = u32::from_le_bytes(*sticker.value_bytes().first_chunk()?);
            (u64::from(item.def_index()) == STICKER_DEF_INDEX).then_some((item.id(), sticker))
        })
        .collect()
}

/// (印花编号, 现价, 原价);格式不对时为空。取法和游戏商店一致:high 是原价,low 比它低就是打折价。
fn read_prices(payload: &[u8]) -> Vec<(u32, u32, u32)> {
    let plain = if lzma::is_valve_lzma(payload) { lzma::decompress(payload).ok() } else { None };
    let entries = parse_price_sheet(plain.as_deref().unwrap_or(payload)).unwrap_or_default();
    let prices = entries.iter().filter_map(|entry| {
        let regular = if entry.high > 0 { entry.high } else { entry.cost };
        let price = if entry.low > 0 && entry.low < regular { entry.low } else { regular };
        (regular > 0).then_some((entry.sticker_id()?, price, regular))
    });
    prices.collect()
}

#[cfg(test)]
mod tests {
    use steam_vent_proto::csgo::base_gcmessages::CSOEconItemAttribute;
    use steam_vent_proto::csgo::gcsdk_gcmessages::{CMsgSOCacheSubscribed, cmsg_socache_subscribed::SubscribedType};
    use steam_vent_proto::protobuf::CodedOutputStream;

    use super::super::tests::Fake;
    use super::*;

    fn token(id: u64, amount: Option<u32>) -> Vec<u8> {
        let mut item = CSOEconItem::new();
        item.set_id(id);
        item.set_def_index(TOKEN);
        if let Some(amount) = amount {
            let mut attribute = CSOEconItemAttribute::new();
            attribute.set_def_index(ATTRIBUTE_AMOUNT);
            attribute.set_value_bytes(amount.to_le_bytes().to_vec());
            item.attribute.push(attribute);
        }
        item.write_to_bytes().unwrap()
    }

    fn season(season: u32, balance: u32) -> Vec<u8> {
        let mut record = CSOAccountSeasonalOperation::new();
        record.set_season_value(season);
        record.set_redeemable_balance(balance);
        record.write_to_bytes().unwrap()
    }

    fn single(type_id: i32, data: Vec<u8>) -> CMsgSOSingleObject {
        let mut object = CMsgSOSingleObject::new();
        object.set_type_id(type_id);
        object.set_object_data(data);
        object
    }

    fn packet(msg_type: u32, message: &impl Message) -> GcPacket {
        GcPacket { app_id: 730, msg_type, job_target: 0, body: message.write_to_bytes().unwrap() }
    }

    fn welcome(objects: Vec<(i32, Vec<Vec<u8>>)>) -> GcPacket {
        let mut cache = CMsgSOCacheSubscribed::new();
        for (type_id, data) in objects {
            let mut kind = SubscribedType::new();
            kind.set_type_id(type_id);
            kind.object_data = data;
            cache.objects.push(kind);
        }
        let mut welcome = CMsgClientWelcome::new();
        welcome.outofdate_subscribed_caches.push(cache);
        packet(WELCOME, &welcome)
    }

    #[test]
    fn tokens_follow_the_gc() {
        let mut tokens = Tokens::default();
        assert!(!tokens.follow(&welcome(vec![])) && tokens.balance.is_none(), "空的欢迎消息不算读到");
        tokens.follow(&welcome(vec![(1, vec![token(5, Some(300)), token(6, None)]), (41, vec![season(12, 9)])]));
        assert_eq!(tokens, Tokens { balance: Some(0), unused: [(5, 300), (6, 100)].into() });
        assert!(tokens.follow(&packet(SO_UPDATE, &single(40, season(SEASON, 300)))));
        assert!(tokens.follow(&packet(SO_DESTROY, &single(1, token(5, None)))));
        assert_eq!(tokens, Tokens { balance: Some(300), unused: [(6, 100)].into() });
        assert!(!tokens.follow(&GcPacket { app_id: 440, ..packet(SO_DESTROY, &single(1, token(6, None))) }));
    }

    #[tokio::test(start_paused = true)]
    async fn activation_waits_for_the_change() {
        let tokens = Tokens { balance: Some(50), unused: [(5, 100)].into() };
        let fake = Fake::new(|fake, kind, body| {
            assert_eq!((kind, CMsgUseItem::parse_from_bytes(body).unwrap().item_id()), (USE_ITEM, 5));
            fake.reply(730, SO_DESTROY, &single(1, token(5, None)));
            fake.reply(730, SO_UPDATE, &single(41, season(SEASON, 150)));
        });
        let done = activate(&fake, tokens.clone(), 5).await.unwrap();
        assert_eq!(done, Activated { confirmed: true, balance: Some(150) });

        let silent = Fake::new(|_, _, _| {});
        assert!(!activate(&silent, tokens.clone(), 5).await.unwrap().confirmed);
        assert_eq!(silent.sent.lock().unwrap().len(), 1, "不能重试");
        assert!(activate(&silent, tokens, 6).await.is_err());
        assert_eq!(silent.sent.lock().unwrap().len(), 1);
    }

    fn price_sheet(entries: &[(u32, u32, u32, u32)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut stream = CodedOutputStream::vec(&mut out);
        for (id, cost, low, high) in entries {
            let mut entry = Vec::new();
            let mut inner = CodedOutputStream::vec(&mut entry);
            inner.write_fixed64(1, 0xF << 60 | u64::from(*id) << 16 | 1209).unwrap();
            inner.write_uint32(2, *cost).unwrap();
            inner.write_uint32(4, *low).unwrap();
            inner.write_uint32(5, *high).unwrap();
            inner.flush().unwrap();
            drop(inner);
            stream.write_bytes(2, &entry).unwrap();
        }
        stream.flush().unwrap();
        drop(stream);
        out
    }

    fn container(id: u32, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut stream = CodedOutputStream::vec(&mut out);
        stream.write_uint32(1, id).unwrap();
        stream.write_bytes(5, payload).unwrap();
        stream.flush().unwrap();
        drop(stream);
        out
    }

    fn sticker(id: u64, kit: u32) -> CMsgSOSingleObject {
        let mut item = CSOEconItem::new();
        item.set_id(id);
        item.set_def_index(1209);
        let mut attribute = CSOEconItemAttribute::new();
        attribute.set_def_index(ATTRIBUTE_STICKER);
        attribute.set_value_bytes(kit.to_le_bytes().to_vec());
        item.attribute.push(attribute);
        single(ITEM_TYPE, item.write_to_bytes().unwrap())
    }

    fn wanted(quantity: u32) -> Redemption {
        Redemption { sticker: 12188, name: "印花".into(), quantity, price: 20 }
    }

    fn rich() -> Tokens {
        Tokens { balance: Some(50), unused: BTreeMap::new() }
    }

    /// 字节照公开的字段号手写;不是真实抓包。
    #[tokio::test(start_paused = true)]
    async fn redeeming_needs_both_the_spend_and_the_stickers() {
        let fake = Fake::new(|fake, kind, body| {
            assert_eq!(kind, 9209);
            let key = [0xB9, 0x89, 0xF0, 0xFC, 0x82, 0x80, 0x80, 0x80, 0xF0, 0x01];
            let mut expected = vec![0x08, 13, 0x18, 50, 0x20, 40];
            for _ in 0..2 {
                expected.push(0x30);
                expected.extend(key);
            }
            assert_eq!(body, expected);
            fake.reply(730, SO_CREATE, &sticker(1, 12188));
            fake.reply(730, SO_CREATE, &sticker(1, 12188));
            fake.reply(730, SO_UPDATE, &single(41, season(SEASON, 10)));
            fake.reply(730, SO_CREATE, &sticker(2, 12188));
        });
        let done = redeem(&fake, rich(), &wanted(2)).await.unwrap();
        assert_eq!(done, Redeemed { confirmed: true, arrived: 2, balance: Some(10), ..Redeemed::default() });
    }

    #[tokio::test(start_paused = true)]
    async fn unclear_redemptions_are_not_retried() {
        let silent = Fake::new(|_, _, _| {});
        let done = redeem(&silent, rich(), &wanted(1)).await.unwrap();
        assert_eq!(done, Redeemed { balance: Some(50), ..Redeemed::default() });
        assert_eq!(silent.sent.lock().unwrap().len(), 1, "不能重试");

        let wrong = Fake::new(|fake, _, _| {
            fake.reply(730, SO_CREATE, &sticker(1, 9405));
            fake.reply(730, SO_UPDATE, &single(41, season(SEASON, 30)));
        });
        let done = redeem(&wrong, rich(), &wanted(1)).await.unwrap();
        assert_eq!((done.confirmed, done.arrived, done.others, done.balance), (false, 0, vec![9405], Some(30)));
    }

    #[tokio::test(start_paused = true)]
    async fn impossible_redemptions_send_nothing() {
        let silent = Fake::new(|_, _, _| {});
        for (tokens, quantity) in [(rich(), 0), (rich(), 3), (rich(), 11), (Tokens::default(), 1)] {
            assert!(redeem(&silent, tokens, &wanted(quantity)).await.is_err());
        }
        assert!(silent.sent.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn sticker_prices_come_from_both_containers() {
        let fake = Fake::new(|fake, kind, body| {
            let id = ShopSubscribe::parse(body).unwrap().defidx;
            let sheet = if id == 5416 {
                price_sheet(&[(12188, 90, 0, 0), (4_000_000, 40, 40, 100)])
            } else {
                price_sheet(&[(9405, 10, 20, 20)])
            };
            fake.push(730, kind, container(id, &sheet));
        });
        let (stickers, problems) = sticker_prices(&fake).await.unwrap();
        let rows: Vec<(u32, u32, u32)> = stickers.iter().map(|one| (one.id, one.price, one.regular)).collect();
        assert_eq!(rows, [(9405, 20, 20), (4_000_000, 40, 100), (12188, 90, 90)]);
        assert_eq!((stickers[1].name.as_str(), problems.as_str()), ("不认得的印花", ""));

        let half = Fake::new(|fake, kind, body| {
            if ShopSubscribe::parse(body).unwrap().defidx == 5425 {
                fake.push(730, kind, container(5425, &price_sheet(&[(9405, 10, 0, 0)])));
            }
        });
        let (stickers, problems) = sticker_prices(&half).await.unwrap();
        assert!(stickers.len() == 1 && problems.contains("5416"));
        assert!(sticker_prices(&Fake::new(|_, _, _| {})).await.unwrap_err().contains("5425"));
    }

    proptest::proptest! {
        /// 随便什么余额、价钱、张数:发出去的总价一定对、不超过余额、最多 10 张;不合适的一条都不发。
        #[test]
        fn redemptions_never_cost_more_than_the_balance(balance: u32, price: u32, quantity in 0..14_u32, small: bool) {
            let (balance, price) = if small { (balance % 500, price % 60) } else { (balance, price) };
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
            let fake = Fake::new(|_, _, _| {});
            let order = Redemption { sticker: 7, name: String::new(), quantity, price };
            let tokens = Tokens { balance: Some(balance), ..Tokens::default() };
            let done = runtime.block_on(redeem(&fake, tokens, &order));
            let cost = u64::from(price) * u64::from(quantity);
            let fits = price > 0 && (1..=10).contains(&quantity) && cost <= u64::from(balance);
            let sent = fake.sent.lock().unwrap();
            if fits {
                let request = RedeemRequest {
                    campaign_id: SEASON,
                    balance,
                    cost: cost as u32,
                    items: vec![sticker_key(7); quantity as usize],
                };
                proptest::prop_assert_eq!(&*sent, &[(REDEEM_MISSION_REWARD, request.encode().unwrap())]);
                proptest::prop_assert!(!done.unwrap().confirmed, "没看到变化不能说换好了");
            } else {
                // 唯一的例外:总价正好顶到 u32 的上限,余额也是上限
                proptest::prop_assume!(balance != u32::MAX);
                proptest::prop_assert!(done.is_err() && sent.is_empty());
            }
        }
    }
}
