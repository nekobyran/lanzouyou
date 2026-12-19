//! Account and checkout contracts observed in the official desktop client.

use scraper::{Html, Selector};
use serde::Deserialize;
use serde_json::{json, Value};

use super::account_pages::PremiumAccountSection;
use super::client::{PremiumHttpClient, API_ORIGIN};
use crate::error::{CoreError, CoreResult};
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum PremiumSettingsAction {
    ReadPage {
        section: PremiumAccountSection,
    },
    SubmitForm {
        section: PremiumAccountSection,
        #[serde(rename = "formId")]
        form_id: String,
        fields: BTreeMap<String, String>,
    },
    Profile,
    SetNickname {
        name: String,
    },
    ChangePassword {
        #[serde(rename = "oldPassword")]
        old_password: String,
        #[serde(rename = "newPassword")]
        new_password: String,
        confirmation: String,
    },
    VipPackages,
    PaymentWays,
    OrderHistory {
        page: u32,
        #[serde(rename = "pageSize")]
        page_size: u32,
    },
    CreateOrder {
        #[serde(rename = "packageId")]
        package_id: String,
        #[serde(rename = "paymentWayId")]
        payment_way_id: String,
    },
    QueryOrder {
        #[serde(rename = "orderId")]
        order_id: String,
    },
}

impl super::PremiumClient {
    pub fn settings_action(&self, action: PremiumSettingsAction) -> CoreResult<Value> {
        self.http
            .account_action(self.require_session()?, &self.user_id, action)
    }
}

impl PremiumHttpClient {
    pub fn account_action(
        &self,
        token: &str,
        user_id: &str,
        action: PremiumSettingsAction,
    ) -> CoreResult<Value> {
        match action {
            PremiumSettingsAction::ReadPage { section } => {
                self.read_account_page(token, user_id, section)
            }
            PremiumSettingsAction::SubmitForm {
                section,
                form_id,
                fields,
            } => self.submit_account_form(token, user_id, section, &form_id, &fields),
            PremiumSettingsAction::Profile => {
                let profile = api_request(self, "GET", "/proved/user/info/map", None, token)?;
                let capacity = api_request(self, "GET", "/proved/user/account/map", None, token)?;
                Ok(
                    json!({"profile": response_map(&profile)?, "capacity": response_map(&capacity)?}),
                )
            }
            PremiumSettingsAction::SetNickname { name } => api_request(
                self,
                "POST",
                "/proved/user/setUserName",
                Some(&nickname_request(&name)?),
                token,
            ),
            PremiumSettingsAction::ChangePassword {
                old_password,
                new_password,
                confirmation,
            } => api_request(
                self,
                "POST",
                "/proved/user/chgPwd",
                Some(&password_request(
                    &old_password,
                    &new_password,
                    &confirmation,
                )?),
                token,
            ),
            PremiumSettingsAction::VipPackages => self.vip_packages(token, user_id),
            PremiumSettingsAction::PaymentWays => api_request(
                self,
                "POST",
                "/proved/wallet/recharge/way/list",
                None,
                token,
            ),
            PremiumSettingsAction::OrderHistory { page, page_size } => {
                if page == 0 || !(1..=100).contains(&page_size) {
                    return Err(CoreError::invalid("订单页码或每页数量无效"));
                }
                let path = query_path(
                    "/proved/buy/list",
                    &[
                        ("offset", &page.to_string()),
                        ("limit", &page_size.to_string()),
                    ],
                )?;
                let response = api_request(self, "GET", &path, None, token)?;
                order_history_page(&response, page, page_size)
            }
            PremiumSettingsAction::CreateOrder {
                package_id,
                payment_way_id,
            } => {
                let plans = self.vip_packages(token, user_id)?;
                let ways = api_request(
                    self,
                    "POST",
                    "/proved/wallet/recharge/way/list",
                    None,
                    token,
                )?;
                let body = order_request(&plans, &ways, &package_id, &payment_way_id)?;
                let root = api_request(
                    self,
                    "POST",
                    "/proved/wallet/recharge/submit",
                    Some(&body),
                    token,
                )?;
                parse_checkout(&root)
            }
            PremiumSettingsAction::QueryOrder { order_id } => {
                if order_id.is_empty() {
                    return Err(CoreError::invalid("订单编号不能为空"));
                }
                let raw = self.raw_request(
                    "POST",
                    "/proved/wallet/recharge/query",
                    Some(&json!({"orderId": order_id})),
                    token,
                )?;
                let root: Value = serde_json::from_str(&raw)
                    .map_err(|_| CoreError::parse("支付查询响应不是 JSON"))?;
                parse_payment_query(&root)
            }
        }
    }

    fn vip_packages(&self, token: &str, user_id: &str) -> CoreResult<Value> {
        let path = query_path(
            "/unproved/buy/vip/list",
            &[("userId", user_id), ("extra", "1")],
        )?;
        api_request(self, "POST", &path, None, token)
    }
}

fn query_path(path: &str, pairs: &[(&str, &str)]) -> CoreResult<String> {
    let mut url = reqwest::Url::parse(&format!("{API_ORIGIN}{path}"))
        .map_err(|_| CoreError::invalid("优享接口路径无效"))?;
    url.query_pairs_mut().extend_pairs(pairs.iter().copied());
    Ok(format!("{}?{}", url.path(), url.query().unwrap_or("")))
}

fn api_request(
    http: &PremiumHttpClient,
    method: &str,
    path: &str,
    body: Option<&Value>,
    token: &str,
) -> CoreResult<Value> {
    let raw = http.raw_request(method, path, body, token)?;
    let root: Value =
        serde_json::from_str(&raw).map_err(|_| CoreError::parse("优享接口响应不是 JSON"))?;
    let code = response_code(&root)?;
    match code {
        200 => Ok(root),
        -2 => Err(CoreError::session_expired()),
        _ => Err(CoreError::remote(
            root["msg"].as_str().unwrap_or("优享操作失败"),
            false,
        )),
    }
}

fn response_code(root: &Value) -> CoreResult<i64> {
    root["code"]
        .as_i64()
        .ok_or_else(|| CoreError::parse("优享接口响应缺少状态码"))
}

fn response_map(root: &Value) -> CoreResult<&Value> {
    root.get("map")
        .filter(|value| value.is_object())
        .ok_or_else(|| CoreError::parse("优享接口响应缺少数据"))
}

fn nickname_request(name: &str) -> CoreResult<Value> {
    let name = name.trim();
    if !(2..=24).contains(&name.chars().count()) {
        return Err(CoreError::invalid("昵称长度须为 2 至 24 个字符"));
    }
    Ok(json!({"userName": name}))
}

fn password_request(old: &str, new: &str, confirmation: &str) -> CoreResult<Value> {
    if old.is_empty()
        || !(6..=18).contains(&new.chars().count())
        || new.chars().any(char::is_whitespace)
    {
        return Err(CoreError::invalid(
            "请输入当前密码及 6 至 18 位无空格的新密码",
        ));
    }
    if new != confirmation {
        return Err(CoreError::invalid("两次输入的新密码不一致"));
    }
    Ok(json!({"oldPwd": old, "loginPwd1": new, "loginPwd2": confirmation}))
}

fn id_matches(value: &Value, requested: &str) -> bool {
    match value {
        Value::String(value) => value == requested,
        Value::Number(value) => value.to_string() == requested,
        _ => false,
    }
}

fn order_request(plans: &Value, ways: &Value, package_id: &str, way_id: &str) -> CoreResult<Value> {
    let tiers = plans["list"]
        .as_array()
        .ok_or_else(|| CoreError::parse("会员套餐响应缺少列表"))?;
    let package = tiers
        .iter()
        .filter_map(|tier| tier["packages"].as_array())
        .flatten()
        .find(|package| id_matches(&package["pkgId"], package_id))
        .ok_or_else(|| CoreError::invalid("所选会员套餐已失效，请刷新套餐"))?;
    let price = package
        .get("price")
        .filter(|value| value.is_number())
        .ok_or_else(|| CoreError::parse("会员套餐缺少价格"))?;
    let payment_ways = ways["list"]
        .as_array()
        .ok_or_else(|| CoreError::parse("支付方式响应缺少列表"))?;
    let way = payment_ways
        .iter()
        .find(|way| id_matches(&way["wayId"], way_id))
        .ok_or_else(|| CoreError::invalid("所选支付方式已失效，请刷新支付方式"))?;
    Ok(json!({"buyType": 2, "buyId": package["pkgId"], "wayId": way["wayId"], "amt": price}))
}

fn payment_url(value: &str) -> CoreResult<String> {
    let url = reqwest::Url::parse(value).map_err(|_| CoreError::parse("支付地址无效"))?;
    if !matches!(url.scheme(), "https" | "http") || url.host_str().is_none() {
        return Err(CoreError::parse("支付地址须使用 HTTP 或 HTTPS"));
    }
    Ok(url.to_string())
}

fn parse_checkout(root: &Value) -> CoreResult<Value> {
    let map = response_map(root)?;
    let order_id = map
        .get("orderId")
        .filter(|id| id.is_string() || id.is_number())
        .ok_or_else(|| CoreError::parse("充值响应缺少订单编号"))?;
    let pay_url = map["payUrl"]
        .as_str()
        .ok_or_else(|| CoreError::parse("充值响应缺少支付地址"))?;
    let payment = if pay_url.trim_start().starts_with('<') {
        let document = Html::parse_fragment(pay_url);
        let form_selector = Selector::parse("form").unwrap();
        let input_selector = Selector::parse("input[name]").unwrap();
        let form = document
            .select(&form_selector)
            .next()
            .ok_or_else(|| CoreError::parse("充值响应缺少支付表单"))?;
        let url = payment_url(
            form.value()
                .attr("action")
                .ok_or_else(|| CoreError::parse("支付表单缺少地址"))?,
        )?;
        let method = form
            .value()
            .attr("method")
            .ok_or_else(|| CoreError::parse("支付表单缺少方法"))?
            .to_ascii_uppercase();
        if !matches!(method.as_str(), "GET" | "POST") {
            return Err(CoreError::parse("支付表单的方法无效"));
        }
        let fields: Vec<Value> = form.select(&input_selector)
            .filter(|input| input.value().attr("disabled").is_none())
            .map(|input| json!({"name": input.value().attr("name").unwrap(), "value": input.value().attr("value").unwrap_or("")}))
            .collect();
        json!({"kind": "form", "url": url, "method": method, "fields": fields})
    } else {
        if pay_url.starts_with("weixin://wxpay/") {
            json!({"kind":"qr","content":pay_url})
        } else {
            json!({"kind": "url", "url": payment_url(pay_url)?})
        }
    };
    Ok(json!({"orderId": order_id, "payment": payment}))
}

fn order_history_page(root: &Value, page: u32, page_size: u32) -> CoreResult<Value> {
    let rows = root["list"]
        .as_array()
        .ok_or_else(|| CoreError::parse("订单响应缺少列表"))?;
    let mut orders = Vec::with_capacity(rows.len());
    for row in rows {
        let row = row
            .as_object()
            .ok_or_else(|| CoreError::parse("订单条目无效"))?;
        let id = match row.get("orderId") {
            Some(Value::String(value)) => value.clone(),
            Some(Value::Number(value)) => value.to_string(),
            None | Some(Value::Null) => String::new(),
            _ => return Err(CoreError::parse("订单编号无效")),
        };
        let mut details = Vec::new();
        for (key, label) in [
            ("pkgName", "套餐名称"),
            ("pkgId", "套餐编号"),
            ("wayId", "支付方式编号"),
            ("price", "价格"),
            ("amt", "金额"),
        ] {
            if let Some(value @ (Value::String(_) | Value::Number(_))) = row.get(key) {
                let text = value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.to_string());
                details.push(json!({"label":label,"value":text}));
            }
        }
        orders.push(json!({"id":id,"details":details}));
    }
    Ok(
        json!({"page":page,"pageSize":page_size,"hasMore":rows.len() == page_size as usize,"orders":orders}),
    )
}

fn parse_payment_query(root: &Value) -> CoreResult<Value> {
    match response_code(root)? {
        200 => Ok(json!({"paid": true})),
        -1 => Ok(json!({"paid": false})),
        -2 => Err(CoreError::session_expired()),
        _ => Err(CoreError::remote("查询支付结果失败", true)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn order_history_exposes_validated_page_and_preserves_request_parameters() {
        let (base, worker) = super::super::client::tests::official_api(vec![
            r#"{"code":200,"list":[{"orderId":7,"pkgName":"Plan","amt":29.9}]}"#,
            r#"{"code":200,"list":[]}"#,
            r#"{"code":200,"list":[false]}"#,
        ]);
        let client = PremiumHttpClient::for_test(base);
        let action = |page| PremiumSettingsAction::OrderHistory { page, page_size: 1 };
        let first = client.account_action("synthetic", "42", action(1)).unwrap();
        let second = client.account_action("synthetic", "42", action(2)).unwrap();
        let invalid_entry = client.account_action("synthetic", "42", action(3));
        let invalid_page = client.account_action("synthetic", "42", action(0));
        let requests = worker.join().unwrap();
        assert_eq!(first["orders"][0]["id"], "7");
        assert_eq!(first["orders"][0]["details"][0]["label"], "套餐名称");
        assert_eq!(first["hasMore"], true);
        assert_eq!(second["page"], 2);
        assert_eq!(second["hasMore"], false);
        assert!(invalid_entry.is_err());
        assert!(invalid_page.is_err());
        assert!(requests[0].starts_with("GET /proved/buy/list?offset=1&limit=1"));
        assert!(requests[1].starts_with("GET /proved/buy/list?offset=2&limit=1"));
    }

    #[test]
    fn account_orders_page_uses_the_same_normalized_history() {
        let (base, worker) = super::super::client::tests::official_api(vec![
            r#"{"code":200,"list":[{"orderId":"item-1","pkgName":"Plan","token":"secret"}]}"#,
        ]);
        let client = PremiumHttpClient::for_test(base);
        let page = client
            .account_action(
                "synthetic",
                "42",
                PremiumSettingsAction::ReadPage {
                    section: PremiumAccountSection::Orders,
                },
            )
            .unwrap();
        assert_eq!(page["facts"][0]["label"], "订单 item-1");
        assert!(page["facts"][0]["value"]
            .as_str()
            .unwrap()
            .contains("套餐名称：Plan"));
        assert!(!page.to_string().contains("secret"));
        assert!(worker.join().unwrap()[0].starts_with("GET /proved/buy/list?offset=1&limit=100"));
    }

    #[test]
    fn order_history_rejects_missing_list_and_does_not_expose_sensitive_fields() {
        let (base, worker) = super::super::client::tests::official_api(vec![
            r#"{"code":200}"#,
            r#"{"code":200,"list":[{"orderId":"fixture","token":"secret"}]}"#,
        ]);
        let client = PremiumHttpClient::for_test(base);
        let action = || PremiumSettingsAction::OrderHistory {
            page: 1,
            page_size: 20,
        };
        let missing = client.account_action("synthetic", "42", action());
        let page = client.account_action("synthetic", "42", action()).unwrap();
        worker.join().unwrap();
        assert!(missing.is_err());
        assert!(!page.to_string().contains("secret"));
    }

    #[test]
    fn membership_page_and_order_creation_use_official_post_contract() {
        let packages = r#"{"code":200,"list":[{"vipId":1,"packages":[{"pkgId":11,"pkgName":"Monthly","price":29.9}]}]}"#;
        let payment_ways = r#"{"code":200,"list":[{"wayId":2,"name":"WeChat"}]}"#;
        let order = r#"{"code":200,"map":{"orderId":"synthetic-order","payUrl":"https://pay.example.test/checkout"}}"#;
        let (base, worker) = super::super::client::tests::official_api(vec![
            packages,
            payment_ways,
            packages,
            payment_ways,
            order,
        ]);
        let client = PremiumHttpClient::for_test(base);
        let page = client
            .account_action(
                "synthetic-token",
                "42",
                PremiumSettingsAction::ReadPage {
                    section: PremiumAccountSection::Membership,
                },
            )
            .unwrap();
        assert_eq!(page["forms"][0]["id"], "membership");
        assert_eq!(page["forms"][0]["fields"][0]["value"], "11");
        assert_eq!(page["forms"][0]["fields"][1]["value"], "2");

        let checkout = client
            .account_action(
                "synthetic-token",
                "42",
                PremiumSettingsAction::SubmitForm {
                    section: PremiumAccountSection::Membership,
                    form_id: "membership".to_owned(),
                    fields: BTreeMap::from([
                        ("packageId".to_owned(), "11".to_owned()),
                        ("paymentWayId".to_owned(), "2".to_owned()),
                    ]),
                },
            )
            .unwrap();
        assert_eq!(checkout["state"], "payment_required");
        assert_eq!(checkout["orderId"], "synthetic-order");
        assert_eq!(
            checkout["payment"]["url"],
            "https://pay.example.test/checkout"
        );

        let requests = worker.join().unwrap();
        for (index, endpoint) in [
            "/unproved/buy/vip/list",
            "/proved/wallet/recharge/way/list",
            "/unproved/buy/vip/list",
            "/proved/wallet/recharge/way/list",
            "/proved/wallet/recharge/submit",
        ]
        .into_iter()
        .enumerate()
        {
            assert!(
                requests[index].starts_with(&format!("POST {endpoint}?")),
                "request {index} used the wrong method or endpoint"
            );
        }
        for index in [0, 2] {
            assert!(requests[index].contains("userId=42&extra=1"));
        }
        let submitted: Value =
            serde_json::from_str(requests[4].split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(
            submitted,
            json!({"buyType":2,"buyId":11,"wayId":2,"amt":29.9})
        );
    }

    #[test]
    fn checkout_uses_the_selected_official_package_price() {
        let plans = json!({"list": [{"vipId": 1, "packages": [
            {"pkgId": 11, "price": 29.9}, {"pkgId": 12, "price": 99}
        ]}]});
        let ways = json!({"list": [{"wayId": 1}, {"wayId": 2}]});
        assert_eq!(
            order_request(&plans, &ways, "11", "2").unwrap(),
            json!({"buyType": 2, "buyId": 11, "wayId": 2, "amt": 29.9})
        );
        assert!(order_request(&plans, &ways, "99", "2").is_err());
        assert!(order_request(&plans, &ways, "11", "99").is_err());
    }

    #[test]
    fn checkout_preserves_the_payment_form_without_executing_scripts() {
        let root = json!({"map": {"orderId": "test-order", "payUrl":
            "<form method='post' action='https://example.test/pay'><input name='order' value='a&amp;b'><input name='product' value='one'></form><script>alert(1)</script>"}});
        let checkout = parse_checkout(&root).unwrap();
        assert_eq!(
            checkout,
            json!({"orderId": "test-order", "payment": {
                "kind": "form", "url": "https://example.test/pay", "method": "POST",
                "fields": [{"name": "order", "value": "a&b"}, {"name": "product", "value": "one"}]
            }})
        );
        assert!(!checkout.to_string().contains("<script>"));
    }

    #[test]
    fn official_wechat_checkout_keeps_qr_content_in_the_app() {
        let result = parse_checkout(&json!({"code":200,"map":{
            "orderId":"synthetic-order","payUrl":"weixin://wxpay/bizpayurl?pr=synthetic"
        }}))
        .unwrap();
        assert_eq!(result["payment"]["kind"], "qr");
        assert_eq!(
            result["payment"]["content"],
            "weixin://wxpay/bizpayurl?pr=synthetic"
        );
    }

    #[test]
    fn common_internal_page_contract_reaches_premium_profile() {
        let (base, worker) = super::super::client::tests::official_api(vec![
            r#"{"code":200,"map":{"userName":"Synthetic name","userId":42}}"#,
            r#"{"code":200,"map":{"usedSize":128,"totalSize":512}}"#,
        ]);
        let client = PremiumHttpClient::for_test(base);
        let action =
            serde_json::from_value(json!({"action":"read_page","section":"profile"})).unwrap();
        let result = client
            .account_action("synthetic-token", "42", action)
            .unwrap();
        assert_eq!(result["forms"][0]["fields"][0]["value"], "Synthetic name");
        assert!(!result.to_string().contains("synthetic-token"));
        assert!(!result.to_string().contains("userId"));
        assert_eq!(worker.join().unwrap().len(), 2);
    }

    #[test]
    fn checkout_supports_a_direct_payment_link_and_rejects_missing_data() {
        assert_eq!(
            parse_checkout(&json!({"map": {"orderId": 7, "payUrl": "https://example.test/pay/7"}}))
                .unwrap(),
            json!({"orderId": 7, "payment": {"kind": "url", "url": "https://example.test/pay/7"}})
        );
        assert!(parse_checkout(&json!({"map": {"orderId": 7}})).is_err());
        assert!(
            parse_checkout(&json!({"map": {"orderId": 7, "payUrl": "javascript:alert(1)"}}))
                .is_err()
        );
    }

    #[test]
    fn payment_query_distinguishes_pending_paid_and_expired_sessions() {
        assert_eq!(
            parse_payment_query(&json!({"code": 200})).unwrap()["paid"],
            true
        );
        assert_eq!(
            parse_payment_query(&json!({"code": -1, "msg": "待支付"})).unwrap()["paid"],
            false
        );
        assert_eq!(
            parse_payment_query(&json!({"code": -2})).unwrap_err().code,
            "session_expired"
        );
        assert!(parse_payment_query(&json!({"msg": "bad response"})).is_err());
    }

    #[test]
    fn profile_contract_uses_unicode_name_length_and_exact_password_fields() {
        assert_eq!(
            nickname_request(" 测试账号 ").unwrap(),
            json!({"userName": "测试账号"})
        );
        assert!(nickname_request("猫").is_err());
        assert!(nickname_request(&"猫".repeat(25)).is_err());
        assert_eq!(
            password_request("old-secret", "new-secret", "new-secret").unwrap(),
            json!({"oldPwd": "old-secret", "loginPwd1": "new-secret", "loginPwd2": "new-secret"})
        );
        assert!(password_request("old-secret", "new-secret", "other-secret").is_err());
    }
}
