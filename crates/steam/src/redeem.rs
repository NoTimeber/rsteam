//! 兑换 Steam 钱包充值码,请求和网页版(steamstore 库)一样:store/account/ajaxredeemwalletcode。
//!
//! 一个码只能用一次,所以每次调用只提交一次;提交之后没有明确答复的一律算 [`Redeemed::Unsure`]。

use reqwest::StatusCode;
use serde_json::Value;
use url::form_urlencoded::Serializer;

use crate::checkout::{Checkout, number};
use crate::web;

/// Steam 的 EPurchaseResultDetail:被限流
const RATE_LIMITED: i64 = 53;
/// 这几种说的是还没处理完:超时、延迟到账
const PENDING: [i64; 2] = [4, 66];
/// 没给具体原因时,这几个结果码也能肯定没兑换:参数不对、没权限、没登录、太频繁
const REFUSED: [i64; 4] = [8, 15, 21, 84];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Redeemed {
    /// 兑换后的余额,Steam 写好的文字;没给为空
    Done { balance: String },
    /// Steam 明确说没兑换,或者根本没提交出去
    Failed(String),
    /// 同上,原因是太频繁:这个账号先别再试了
    Limited(String),
    /// 提交了,没等到明确的结果
    Unsure(String),
}

/// 文字照网页版。
fn explain(detail: i64) -> String {
    let text = match detail {
        2 => "余额不足或钱包错误",
        3 => "请联系 Steam 客服",
        9 | 15 => "充值码已被使用",
        13 => "受限国家或地区，无法兑换",
        14 => "充值码无效",
        19 => "当前地区不支持",
        20 => "账号被封禁",
        21 => "账号未验证",
        22 => "账号无效",
        23 => "账单国家与商店国家不一致",
        31 => "钱包币种与充值码不一致",
        32 => "邮箱未验证",
        35 => "兑换后会超过钱包上限",
        44 => "账号被锁定",
        46 => "超过 Steam 的兑换次数限制",
        48 => "账号还没有钱包",
        50 => "这个充值码不能在客户端兑换",
        RATE_LIMITED => "操作太频繁，被 Steam 限流了，过一阵再试",
        _ => return format!("Steam 拒绝了这个充值码（代码 {detail}）"),
    };
    format!("{text}（代码 {detail}）")
}

fn verdict(reply: &Value) -> Redeemed {
    let (success, detail) = (number(&reply["success"]), number(&reply["detail"]).unwrap_or(0));
    match success {
        Some(1) => {
            let balance = reply["formattednewwalletbalance"].as_str().unwrap_or_default().trim().to_owned();
            Redeemed::Done { balance }
        }
        _ if detail == RATE_LIMITED => Redeemed::Limited(explain(detail)),
        _ if detail != 0 && !PENDING.contains(&detail) => Redeemed::Failed(explain(detail)),
        Some(84) => Redeemed::Limited(explain(RATE_LIMITED)),
        Some(code) if detail == 0 && REFUSED.contains(&code) => {
            Redeemed::Failed(format!("Steam 没有接受（结果码 {code}）"))
        }
        Some(code) => Redeemed::Unsure(format!("Steam 没说清楚结果（结果码 {code}，代码 {detail}）")),
        None => Redeemed::Unsure("看不懂 Steam 的回复".to_owned()),
    }
}

impl Checkout {
    /// 提交一个充值码,只发一次。先要 [`Checkout::sign_in`]:它会确认登录有效,并拿齐商店要的 cookie。
    pub async fn redeem(&self, code: &str) -> Redeemed {
        let store = &self.sites.store;
        let form = Serializer::new(String::new())
            .extend_pairs([("wallet_code", code), ("sessionid", self.cookie("sessionid"))])
            .finish();
        let request = self
            .client
            .post(format!("{store}/account/ajaxredeemwalletcode/"))
            .header("Accept", "application/json, text/plain, */*")
            .header("Cookie", self.cookie_header())
            .header("Origin", store)
            .header("Referer", format!("{store}/account/redeemwalletcode"))
            .header("Content-Type", "application/x-www-form-urlencoded; charset=UTF-8")
            .body(form);
        let reply = match request.send().await {
            Ok(reply) => reply,
            // 连都没连上,没提交出去
            Err(error) if error.is_connect() => {
                return Redeemed::Failed(format!("没连上 Steam（{}），没有提交", web::explain(&error)));
            }
            Err(error) => return Redeemed::Unsure(web::explain(&error)),
        };
        let status = reply.status();
        if status == StatusCode::TOO_MANY_REQUESTS {
            return Redeemed::Limited(explain(RATE_LIMITED));
        }
        if status.is_redirection() || (status.is_client_error() && status != StatusCode::REQUEST_TIMEOUT) {
            let code = status.as_u16();
            return Redeemed::Failed(format!("Steam 没有接受（HTTP {code}），可能是网页登录失效了"));
        }
        match reply.text().await {
            Ok(text) => match serde_json::from_str(&text) {
                Ok(json) => verdict(&json),
                Err(_) => Redeemed::Unsure(format!("Steam 回了 HTTP {}，看不出结果", status.as_u16())),
            },
            Err(error) => Redeemed::Unsure(web::explain(&error)),
        }
    }

    /// 测试用:商店换成本机的地址。
    #[doc(hidden)]
    pub fn set_store(&mut self, base: &str) {
        base.clone_into(&mut self.sites.store);
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    use super::*;

    /// 本机假商店,只接一个请求;`reply` 为空就直接断开。返回收到的请求。
    async fn store(reply: String) -> (Checkout, JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut checkout = Checkout::new(None, "steamLoginSecure=x%7C%7Cy; sessionid=sid-1").unwrap();
        checkout.set_store(&format!("http://{}", listener.local_addr().unwrap()));
        let seen = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = String::new();
            while !request.contains("sessionid=sid-1&") && !request.ends_with("&sessionid=sid-1") {
                let mut chunk = [0; 4096];
                let count = stream.read(&mut chunk).await.unwrap();
                assert!(count > 0);
                request.push_str(std::str::from_utf8(&chunk[..count]).unwrap());
            }
            stream.write_all(reply.as_bytes()).await.unwrap();
            request
        });
        (checkout, seen)
    }

    fn http(status: &str, body: &str) -> String {
        format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }

    async fn answer(status: &str, body: &str) -> Redeemed {
        let (checkout, seen) = store(http(status, body)).await;
        let result = checkout.redeem("AAAAA-BBBBB-CCCCC").await;
        seen.await.unwrap();
        result
    }

    #[tokio::test]
    async fn the_code_is_sent_like_the_web_version() {
        let body = r#"{"success":1,"detail":0,"formattednewwalletbalance":"¥ 15.00","amount":"500"}"#;
        let (checkout, seen) = store(http("200 OK", body)).await;
        assert_eq!(checkout.redeem("AAAAA-BBBBB-CCCCC").await, Redeemed::Done { balance: "¥ 15.00".into() });
        let request = seen.await.unwrap();
        assert!(request.starts_with("POST /account/ajaxredeemwalletcode/ HTTP/1.1\r\n"), "{request}");
        assert!(request.ends_with("\r\n\r\nwallet_code=AAAAA-BBBBB-CCCCC&sessionid=sid-1"), "{request}");
        assert!(request.to_lowercase().contains("cookie: steamloginsecure=x%7c%7cy; sessionid=sid-1"), "{request}");
    }

    #[tokio::test]
    async fn clear_refusals_are_failures() {
        let failed = async |status: &str, body: &str| match answer(status, body).await {
            Redeemed::Failed(reason) => reason,
            other => panic!("{other:?}"),
        };
        assert_eq!(failed("200 OK", r#"{"success":2,"detail":14}"#).await, "充值码无效（代码 14）");
        assert_eq!(failed("200 OK", r#"{"success":2,"detail":"15"}"#).await, "充值码已被使用（代码 15）");
        assert!(failed("200 OK", r#"{"success":2,"detail":99}"#).await.contains("代码 99"));
        assert!(failed("200 OK", r#"{"success":21}"#).await.contains("结果码 21"));
        assert!(failed("302 Found", "").await.contains("登录失效"));
        assert!(failed("401 Unauthorized", "").await.contains("HTTP 401"));
        for (status, body) in [("200 OK", r#"{"success":2,"detail":53}"#), ("429 Too Many Requests", "")] {
            assert!(matches!(answer(status, body).await, Redeemed::Limited(_)));
        }
        let mut nobody = Checkout::new(None, "").unwrap();
        nobody.set_store("http://127.0.0.1:1");
        assert!(matches!(nobody.redeem("X").await, Redeemed::Failed(reason) if reason.contains("没有提交")));
    }

    /// 提交出去之后没有明确答复的,都不能说成失败。
    #[tokio::test]
    async fn a_lost_answer_is_not_a_failure() {
        for (status, body) in [
            ("200 OK", r#"{"success":2,"detail":0}"#),
            ("200 OK", r#"{"success":2,"detail":4}"#),
            ("200 OK", r#"{"success":16}"#),
            ("200 OK", "{}"),
            ("200 OK", "null"),
            ("200 OK", "<html>"),
            ("502 Bad Gateway", "oops"),
            ("408 Request Timeout", ""),
        ] {
            let result = answer(status, body).await;
            assert!(matches!(result, Redeemed::Unsure(_)), "{status} {body}: {result:?}");
        }
        let (checkout, seen) = store(String::new()).await;
        assert!(matches!(checkout.redeem("X").await, Redeemed::Unsure(_)));
        seen.await.unwrap();
    }

    /// 网页版 edce913 把失败当成功:只有 success 是 1 才算兑好;没有说清楚的都算待核实。
    /// 两个数里有分支的值都在 0..100,再加没写和范围外的,全部查一遍。
    #[test]
    fn success_is_only_said_by_steam() {
        let numbers = || (0..100).chain([-1, 9999]).map(Some).chain([None]);
        for success in numbers() {
            for detail in numbers() {
                let seen = verdict(&serde_json::json!({"success": success, "detail": detail}));
                assert_eq!(matches!(seen, Redeemed::Done { .. }), success == Some(1), "{success:?} {detail:?}");
                let vague = [0, 4, 66].contains(&detail.unwrap_or(0))
                    && !success.is_some_and(|code| {
                        code == 1 || code == 84 || (detail.unwrap_or(0) == 0 && REFUSED.contains(&code))
                    });
                assert_eq!(matches!(seen, Redeemed::Unsure(_)), vague, "{success:?} {detail:?}");
            }
        }
    }
}
