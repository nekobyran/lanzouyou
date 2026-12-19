//! Shared internal settings pages backed by authenticated premium APIs.
use super::{client::PremiumHttpClient, settings::PremiumSettingsAction};
use crate::error::{CoreError, CoreResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PremiumAccountSection {
    Profile,
    Membership,
    Balance,
    FileUpgrade,
    Cashout,
    Orders,
    Password,
    Invite,
}

fn text(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Null => String::new(),
        value => value.to_string(),
    }
}

fn field(name: &str, label: &str, kind: &str, value: &str, options: Vec<Value>) -> Value {
    json!({"name":name,"label":label,"kind":kind,"value":value,"required":true,"options":options})
}

fn form(id: &str, label: &str, fields: Vec<Value>) -> Value {
    json!({"id":id,"submitLabel":label,"fields":fields})
}

fn value<'a>(fields: &'a BTreeMap<String, String>, name: &str) -> CoreResult<&'a str> {
    fields
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| CoreError::invalid("设置表单缺少必填项"))
}

impl PremiumHttpClient {
    pub(super) fn read_account_page(
        &self,
        token: &str,
        user_id: &str,
        section: PremiumAccountSection,
    ) -> CoreResult<Value> {
        let mut facts = Vec::new();
        let mut forms = Vec::new();
        let title = match section {
            PremiumAccountSection::Profile => {
                let result = self.account_action(token, user_id, PremiumSettingsAction::Profile)?;
                for (key, label) in [
                    ("usedSize", "已使用空间（字节）"),
                    ("totalSize", "总空间（字节）"),
                    ("vipSize", "会员空间（字节）"),
                    ("rewardSize", "奖励空间（字节）"),
                ] {
                    if let Some(amount) = result["capacity"].get(key) {
                        facts.push(json!({"label":label,"value":text(amount)}));
                    }
                }
                forms.push(form(
                    "nickname",
                    "修改昵称",
                    vec![field(
                        "name",
                        "昵称",
                        "text",
                        &text(&result["profile"]["userName"]),
                        vec![],
                    )],
                ));
                "优享个人设置"
            }
            PremiumAccountSection::Password => {
                forms.push(form(
                    "password",
                    "修改密码",
                    vec![
                        field("oldPassword", "当前密码", "password", "", vec![]),
                        field("newPassword", "新密码", "password", "", vec![]),
                        field("confirmation", "确认新密码", "password", "", vec![]),
                    ],
                ));
                "优享密码修改"
            }
            PremiumAccountSection::Membership => {
                let packages =
                    self.account_action(token, user_id, PremiumSettingsAction::VipPackages)?;
                let ways =
                    self.account_action(token, user_id, PremiumSettingsAction::PaymentWays)?;
                let tiers = packages["list"]
                    .as_array()
                    .ok_or_else(|| CoreError::parse("会员套餐缺少列表"))?;
                let options: Vec<Value> = tiers.iter().filter_map(|tier| tier["packages"].as_array()).flatten().map(|package| {
                    let id = text(&package["pkgId"]);
                    json!({"value":id,"label":format!("{} ￥{}", text(&package["pkgName"]), text(&package["price"]))})
                }).collect();
                let payment_options: Vec<Value> = ways["list"]
                    .as_array()
                    .ok_or_else(|| CoreError::parse("支付方式缺少列表"))?
                    .iter()
                    .map(|way| json!({"value":text(&way["wayId"]),"label":text(&way["name"])}))
                    .collect();
                if !options.is_empty() && !payment_options.is_empty() {
                    forms.push(form(
                        "membership",
                        "生成支付订单",
                        vec![
                            field(
                                "packageId",
                                "会员套餐与官方报价",
                                "select",
                                options[0]["value"].as_str().unwrap(),
                                options.clone(),
                            ),
                            field(
                                "paymentWayId",
                                "支付方式",
                                "select",
                                payment_options[0]["value"].as_str().unwrap(),
                                payment_options.clone(),
                            ),
                        ],
                    ));
                }
                "优享会员充值"
            }
            PremiumAccountSection::Orders => {
                let history = self.account_action(
                    token,
                    user_id,
                    PremiumSettingsAction::OrderHistory {
                        page: 1,
                        page_size: 100,
                    },
                )?;
                for order in history["orders"].as_array().unwrap() {
                    let details = order["details"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|detail| {
                            format!("{}：{}", text(&detail["label"]), text(&detail["value"]))
                        })
                        .collect::<Vec<_>>()
                        .join(" · ");
                    facts.push(
                        json!({"label":format!("订单 {}", text(&order["id"])),"value":details}),
                    );
                }
                "优享订单记录"
            }
            PremiumAccountSection::Balance
            | PremiumAccountSection::FileUpgrade
            | PremiumAccountSection::Cashout
            | PremiumAccountSection::Invite => {
                return Err(CoreError::new(
                    "unsupported",
                    "优享版没有该普通版账号设置",
                    false,
                ));
            }
        };
        Ok(json!({"title":title,"facts":facts,"forms":forms}))
    }

    pub(super) fn submit_account_form(
        &self,
        token: &str,
        user_id: &str,
        section: PremiumAccountSection,
        form_id: &str,
        fields: &BTreeMap<String, String>,
    ) -> CoreResult<Value> {
        let action = match (section, form_id) {
            (PremiumAccountSection::Profile, "nickname") => PremiumSettingsAction::SetNickname {
                name: value(fields, "name")?.to_owned(),
            },
            (PremiumAccountSection::Password, "password") => {
                PremiumSettingsAction::ChangePassword {
                    old_password: value(fields, "oldPassword")?.to_owned(),
                    new_password: value(fields, "newPassword")?.to_owned(),
                    confirmation: value(fields, "confirmation")?.to_owned(),
                }
            }
            (PremiumAccountSection::Membership, "membership") => {
                let checkout = self.account_action(
                    token,
                    user_id,
                    PremiumSettingsAction::CreateOrder {
                        package_id: value(fields, "packageId")?.to_owned(),
                        payment_way_id: value(fields, "paymentWayId")?.to_owned(),
                    },
                )?;
                return Ok(
                    json!({"state":"payment_required","orderId":checkout["orderId"],"payment":checkout["payment"]}),
                );
            }
            _ => return Err(CoreError::invalid("账号设置表单与页面不匹配")),
        };
        self.account_action(token, user_id, action)?;
        Ok(json!({"state":"succeeded","message":"官方已确认保存"}))
    }
}
