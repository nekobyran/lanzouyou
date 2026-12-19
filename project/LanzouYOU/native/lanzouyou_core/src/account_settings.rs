//! Ordinary-account settings use live official forms and observed AJAX tasks.
//! Hidden form values remain in the core and are refreshed for each submission.

use crate::{
    error::{CoreError, CoreResult},
    parser,
    session::SessionClient,
};
use reqwest::header::LOCATION;
use scraper::{ElementRef, Html, Selector};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrdinaryAccountSection {
    Profile,
    Membership,
    Balance,
    FileUpgrade,
    Cashout,
    Orders,
    Password,
    Invite,
}

impl OrdinaryAccountSection {
    fn path(&self) -> &'static str {
        match self {
            Self::Profile => "mydisk.php?item=profile&action=mypower",
            Self::Membership => "mydisk.php?item=profile&action=huiyuan",
            Self::Balance => "mydisk.php?item=profile&action=goods",
            Self::FileUpgrade => "mydisk.php?item=profile&action=buygoods",
            Self::Cashout => "mydisk.php?item=profile&action=exchange",
            Self::Orders => "mydisk.php?item=profile&action=orders",
            Self::Password => "mydisk.php?item=profile&action=password",
            Self::Invite => "mydisk.php?item=buddy&action=invite",
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum OrdinarySettingsAction {
    ReadPage {
        section: OrdinaryAccountSection,
    },
    SubmitForm {
        section: OrdinaryAccountSection,
        #[serde(rename = "formId")]
        form_id: String,
        fields: BTreeMap<String, String>,
    },
    DomainList,
    SetDomain {
        domain: String,
    },
    SetDefaultDomain {
        #[serde(rename = "domainId")]
        domain_id: String,
    },
    SetSharing {
        enabled: bool,
    },
    PhoneStatus,
    PhoneChangeRequest {
        #[serde(rename = "currentPhone")]
        current_phone: String,
        #[serde(rename = "newPhone")]
        new_phone: String,
    },
    PhoneChangeConfirm {
        #[serde(rename = "currentPhone")]
        current_phone: String,
        #[serde(rename = "newPhone")]
        new_phone: String,
        #[serde(rename = "verificationCode")]
        verification_code: String,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountPage {
    title: String,
    facts: Vec<Value>,
    forms: Vec<AccountForm>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountForm {
    id: String,
    submit_label: String,
    fields: Vec<AccountFormField>,
    #[serde(skip)]
    endpoint: reqwest::Url,
    #[serde(skip)]
    method: String,
    #[serde(skip)]
    hidden: BTreeMap<String, String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountFormField {
    name: String,
    label: String,
    kind: String,
    value: String,
    required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_length: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    checked_value: Option<String>,
    options: Vec<Value>,
}

impl AccountForm {
    fn submission_fields(
        &self,
        supplied: &BTreeMap<String, String>,
    ) -> CoreResult<BTreeMap<String, String>> {
        let mut form = self.hidden.clone();
        for (name, value) in supplied {
            let field = self
                .fields
                .iter()
                .find(|field| &field.name == name)
                .ok_or_else(|| CoreError::invalid("提交项不属于当前官方表单"))?;
            if field.required && value.is_empty() {
                return Err(CoreError::invalid(format!("请填写{}", field.label)));
            }
            if field
                .max_length
                .is_some_and(|limit| value.chars().count() > limit)
            {
                return Err(CoreError::invalid(format!(
                    "{}超过官方长度限制",
                    field.label
                )));
            }
            if !field.options.is_empty()
                && !field.options.iter().any(|option| option["value"] == *value)
            {
                return Err(CoreError::invalid("选项不属于当前官方表单"));
            }
            if field.kind != "checkbox" || !value.is_empty() {
                form.insert(name.clone(), value.clone());
            }
        }
        for field in &self.fields {
            if field.required && !supplied.contains_key(&field.name) {
                return Err(CoreError::invalid(format!("请填写{}", field.label)));
            }
        }
        Ok(form)
    }
}

impl SessionClient {
    fn settings_page(&self, section: &OrdinaryAccountSection) -> CoreResult<(String, AccountPage)> {
        self.require_session()?;
        let url = format!("{}/{}", self.http.bases.pc, section.path());
        let response = self.http.get(&url, &self.cookie, &[])?;
        Ok((url.clone(), parse_account_page(&url, response.text()?)?))
    }

    pub fn settings_action(&self, action: OrdinarySettingsAction) -> CoreResult<Value> {
        self.require_session()?;
        match action {
            OrdinarySettingsAction::ReadPage { section } => {
                let (_, page) = self.settings_page(&section)?;
                serde_json::to_value(page).map_err(|_| CoreError::parse("账号设置页面编码失败"))
            }
            OrdinarySettingsAction::SubmitForm {
                section,
                form_id,
                fields,
            } => {
                let (referer, page) = self.settings_page(&section)?;
                let form = page
                    .forms
                    .iter()
                    .find(|form| form.id == form_id)
                    .ok_or_else(|| CoreError::invalid("当前官方页面已无此表单，请刷新"))?;
                let values = form.submission_fields(&fields)?;
                let response = if form.method == "POST" {
                    self.http.post_form_no_redirect(
                        form.endpoint.as_str(),
                        &self.cookie,
                        &values,
                        &referer,
                    )?
                } else {
                    let pairs = values.into_iter().collect::<Vec<_>>();
                    self.http.get_no_redirect_with_referer(
                        form.endpoint.as_str(),
                        &self.cookie,
                        &pairs,
                        &referer,
                    )?
                };
                if let Some(location) = response.headers.get(LOCATION) {
                    let next = form
                        .endpoint
                        .join(
                            location
                                .to_str()
                                .map_err(|_| CoreError::parse("官方返回的跳转地址无效"))?,
                        )
                        .map_err(|_| CoreError::parse("官方返回的跳转地址无效"))?;
                    if next.origin() != form.endpoint.origin() {
                        if next.host_str() == Some("accounts.woozooo.com") {
                            return Err(CoreError::session_expired());
                        }
                        if !matches!(
                            section,
                            OrdinaryAccountSection::Membership
                                | OrdinaryAccountSection::Balance
                                | OrdinaryAccountSection::FileUpgrade
                        ) {
                            return Err(CoreError::remote(
                                "官方设置返回了本页以外的跳转，请刷新核对",
                                false,
                            ));
                        }
                        if next.scheme() != "https"
                            || !next.username().is_empty()
                            || next.password().is_some()
                        {
                            return Err(CoreError::parse("官方支付入口不是安全的 HTTPS 地址"));
                        }
                        return Ok(
                            json!({"state":"payment_required","payment":{"kind":"url","url":next.as_str()}}),
                        );
                    }
                    let next_response = self.http.get(next.as_str(), &self.cookie, &[])?;
                    return form_submission_result(next.as_str(), next_response.text()?);
                }
                form_submission_result(form.endpoint.as_str(), response.text()?)
            }
            OrdinarySettingsAction::DomainList => self.task(BTreeMap::from([
                ("task".to_owned(), "49".to_owned()),
                ("type".to_owned(), "1".to_owned()),
            ])),
            OrdinarySettingsAction::SetDomain { domain } => {
                self.confirmed_mutation(BTreeMap::from([
                    ("task".to_owned(), "48".to_owned()),
                    ("domain".to_owned(), domain),
                ]))?;
                self.settings_action(OrdinarySettingsAction::DomainList)
            }
            OrdinarySettingsAction::SetDefaultDomain { domain_id } => {
                self.confirmed_mutation(BTreeMap::from([
                    ("task".to_owned(), "49".to_owned()),
                    ("type".to_owned(), "2".to_owned()),
                    ("domainid".to_owned(), domain_id),
                ]))?;
                self.settings_action(OrdinarySettingsAction::DomainList)
            }
            OrdinarySettingsAction::SetSharing { enabled } => {
                let reply = self.confirmed_mutation(BTreeMap::from([
                    ("task".to_owned(), "51".to_owned()),
                    (
                        "share".to_owned(),
                        if enabled { "0" } else { "1" }.to_owned(),
                    ),
                ]))?;
                Ok(reply)
            }
            OrdinarySettingsAction::PhoneStatus => self.phone_status(),
            OrdinarySettingsAction::PhoneChangeRequest {
                current_phone,
                new_phone,
            } => self.change_phone("1", current_phone, new_phone, String::new()),
            OrdinarySettingsAction::PhoneChangeConfirm {
                current_phone,
                new_phone,
                verification_code,
            } => self.change_phone("2", current_phone, new_phone, verification_code),
        }
    }

    fn phone_status(&self) -> CoreResult<Value> {
        let url = format!(
            "{}/{}",
            self.http.bases.pc,
            OrdinaryAccountSection::Profile.path()
        );
        let response = self.http.get(&url, &self.cookie, &[])?;
        let body = response.text()?;
        parser::ensure_session_html(body)?;
        let document = Html::parse_document(body);
        let phone = document
            .select(&selector("#phone_id"))
            .next()
            .map(text)
            .ok_or_else(|| CoreError::parse("当前官方页面未提供接收短信手机号"))?;
        Ok(json!({"phone": phone}))
    }

    /// task 43 uses zt=1 for verification and zt=2 for a completed change.
    fn change_phone(
        &self,
        stage: &str,
        current_phone: String,
        new_phone: String,
        verification_code: String,
    ) -> CoreResult<Value> {
        let reply = self.task(BTreeMap::from([
            ("task".to_owned(), "43".to_owned()),
            ("type".to_owned(), stage.to_owned()),
            ("phoneold".to_owned(), current_phone),
            ("phonenew".to_owned(), new_phone),
            ("phonecode".to_owned(), verification_code),
        ]))?;
        let message = reply
            .get("info")
            .or_else(|| reply.get("inf"))
            .and_then(Value::as_str)
            .unwrap_or("请核对官方手机号变更状态");
        match reply.get("zt").and_then(parser::value_as_i64) {
            Some(1) => Ok(json!({"state":"verification_required", "message":message})),
            Some(2) => {
                let status = self.phone_status()?;
                Ok(json!({"state":"updated", "message":message, "phone":status["phone"]}))
            }
            _ => Err(CoreError::remote(message, false)),
        }
    }

    /// Settings writes are confirmed only by an integer `zt == 1`; other values
    /// (including 2 and 4) are surfaced as remote failures instead of success.
    fn confirmed_mutation(&self, form: BTreeMap<String, String>) -> CoreResult<Value> {
        let reply = self.task(form)?;
        if reply.get("zt").and_then(parser::value_as_i64) != Some(1) {
            return Err(CoreError::remote(
                reply
                    .get("info")
                    .or_else(|| reply.get("inf"))
                    .and_then(Value::as_str)
                    .unwrap_or("官方未确认设置提交"),
                false,
            ));
        }
        Ok(reply)
    }
}

fn selector(value: &str) -> Selector {
    Selector::parse(value).unwrap()
}
fn text(element: ElementRef<'_>) -> String {
    element.text().collect::<String>().trim().to_owned()
}

fn parse_account_page(page_url: &str, body: &str) -> CoreResult<AccountPage> {
    parser::ensure_session_html(body)?;
    let base = reqwest::Url::parse(page_url).map_err(|_| CoreError::parse("官方设置地址无效"))?;
    let document = Html::parse_document(body);
    let title = document
        .select(&selector("h1, h2, title"))
        .map(text)
        .find(|title| !title.is_empty())
        .unwrap_or_else(|| "账号设置".to_owned());
    let facts = document
        .select(&selector(".mf"))
        .filter_map(|row| {
            let label = row.select(&selector(".mf1")).next().map(text)?;
            let value = row.select(&selector(".mf2")).next().map(text)?;
            Some(json!({"label":label,"value":value}))
        })
        .collect();
    let mut forms = Vec::new();
    for (index, element) in document.select(&selector("form")).enumerate() {
        if element
            .value()
            .attr("onsubmit")
            .is_some_and(|script| !script.trim().is_empty())
        {
            continue;
        }
        let endpoint = base
            .join(element.value().attr("action").unwrap_or(page_url))
            .map_err(|_| CoreError::parse("官方设置表单地址无效"))?;
        if endpoint.origin() != base.origin() {
            return Err(CoreError::parse("设置表单需要提交到官方账户服务"));
        }
        let mut hidden = BTreeMap::new();
        let mut fields: Vec<AccountFormField> = Vec::new();
        let mut submit_label = "提交".to_owned();
        let mut has_native_submit = false;
        let mut has_js_only_button = false;
        for input in element.select(&selector("input, select, textarea, button")) {
            let kind = if input.value().name() == "input" {
                input.value().attr("type").unwrap_or("text")
            } else {
                input.value().name()
            };
            if input.value().attr("disabled").is_some() {
                continue;
            }
            let native_submit = kind == "submit"
                || (input.value().name() == "button"
                    && input
                        .value()
                        .attr("type")
                        .is_none_or(|kind| kind.eq_ignore_ascii_case("submit")));
            if native_submit {
                if input
                    .value()
                    .attr("onclick")
                    .is_some_and(|script| !script.trim().is_empty())
                {
                    has_js_only_button = true;
                    continue;
                }
                has_native_submit = true;
                submit_label = input
                    .value()
                    .attr("value")
                    .map(str::to_owned)
                    .unwrap_or_else(|| text(input));
                continue;
            }
            if kind == "button"
                && input
                    .value()
                    .attr("onclick")
                    .is_some_and(|script| !script.trim().is_empty())
            {
                has_js_only_button = true;
            }
            let Some(name) = input.value().attr("name") else {
                continue;
            };
            let value = input.value().attr("value").unwrap_or_default().to_owned();
            if kind == "hidden" || input.value().attr("readonly").is_some() {
                hidden.insert(name.to_owned(), value);
                continue;
            }
            if !matches!(
                kind,
                "text"
                    | "password"
                    | "email"
                    | "tel"
                    | "number"
                    | "select"
                    | "textarea"
                    | "checkbox"
                    | "radio"
            ) {
                continue;
            }
            let label = input
                .value()
                .attr("id")
                .and_then(|id| {
                    document
                        .select(&selector("label"))
                        .find(|label| label.value().attr("for") == Some(id))
                        .map(text)
                })
                .or_else(|| {
                    input
                        .parent()
                        .and_then(ElementRef::wrap)
                        .filter(|parent| parent.value().name() == "label")
                        .map(text)
                })
                .or_else(|| input.value().attr("placeholder").map(str::to_owned))
                .unwrap_or_else(|| name.to_owned());
            let mut options: Vec<Value> = input.select(&selector("option")).map(|option| json!({
                "label":text(option),"value":option.value().attr("value").map(str::to_owned).unwrap_or_else(|| text(option))
            })).collect();
            if kind == "radio" {
                options.push(json!({"label":label,"value":value}));
            }
            let checked_value = (kind == "checkbox")
                .then(|| input.value().attr("value").unwrap_or("on").to_owned());
            let value = match kind {
                "password" => String::new(),
                "radio" | "checkbox" if input.value().attr("checked").is_none() => String::new(),
                "checkbox" => checked_value.clone().unwrap(),
                "textarea" => input.text().collect::<String>(),
                "select" => input
                    .select(&selector("option[selected]"))
                    .next()
                    .or_else(|| input.select(&selector("option")).next())
                    .map(|option| {
                        option
                            .value()
                            .attr("value")
                            .map(str::to_owned)
                            .unwrap_or_else(|| text(option))
                    })
                    .unwrap_or_default(),
                _ => value,
            };
            if kind == "radio" {
                if let Some(group) = fields
                    .iter_mut()
                    .find(|field| field.name == name && field.kind == "radio")
                {
                    group.options.extend(options);
                    if !value.is_empty() {
                        group.value = value;
                    }
                    group.required |= input.value().attr("required").is_some();
                    continue;
                }
            }
            fields.push(AccountFormField {
                name: name.to_owned(),
                label,
                kind: kind.to_owned(),
                value,
                required: input.value().attr("required").is_some(),
                max_length: input
                    .value()
                    .attr("maxlength")
                    .and_then(|limit| limit.parse().ok()),
                checked_value,
                options,
            });
        }
        if !fields.is_empty() && (has_native_submit || !has_js_only_button) {
            forms.push(AccountForm {
                id: index.to_string(),
                submit_label,
                fields,
                endpoint,
                method: element
                    .value()
                    .attr("method")
                    .unwrap_or("GET")
                    .to_ascii_uppercase(),
                hidden,
            });
        }
    }
    Ok(AccountPage {
        title,
        facts,
        forms,
    })
}

fn form_submission_result(url: &str, body: &str) -> CoreResult<Value> {
    if body.trim_start().starts_with('{') {
        let value = parser::api_json(body)?;
        if value["zt"]
            .as_i64()
            .or_else(|| value["zt"].as_str().and_then(|value| value.parse().ok()))
            != Some(1)
        {
            return Err(CoreError::remote("官方未确认设置提交", value["zt"] == 4));
        }
        let message = value["info"].as_str().unwrap_or("官方已确认提交");
        return Ok(json!({"state":"succeeded","message":message}));
    }
    let page = parse_account_page(url, body)?;
    let document = Html::parse_document(body);
    let message = document
        .select(&selector(".success, #w_info, .message"))
        .map(text)
        .find(|message| message.contains("成功"));
    match message {
        Some(message) => Ok(json!({"state":"succeeded","message":message,"page":page})),
        None => Err(CoreError::ambiguous(
            "官方已响应提交，但没有明确确认结果，请刷新核对",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    const PROFILE_FORM: &str = r#"<h2>个人设置</h2>
      <form action="mydisk.php?item=profile" method="post">
        <input type="hidden" name="action" value="mypower">
        <input type="hidden" name="task" value="save">
        <input type="hidden" name="formhash" value="synthetic-csrf">
        <label for="code">默认访问码</label><input id="code" name="code" maxlength="16" value="access">
        <input type="submit" value="保存设置">
      </form>"#;

    #[test]
    fn page_form_exposes_editable_fields_and_keeps_csrf_inside_core() {
        let page = parse_account_page(
            "https://pc.woozooo.com/mydisk.php?item=profile&action=mypower",
            PROFILE_FORM,
        )
        .unwrap();
        let public = serde_json::to_value(&page).unwrap();
        assert_eq!(public["forms"][0]["id"], "0");
        assert_eq!(public["forms"][0]["submitLabel"], "保存设置");
        assert_eq!(public["forms"][0]["fields"][0]["name"], "code");
        assert_eq!(public["forms"][0]["fields"][0]["label"], "默认访问码");
        assert_eq!(public["forms"][0]["fields"][0]["maxLength"], 16);
        assert!(!public.to_string().contains("synthetic-csrf"));
        assert!(!public.to_string().contains("formhash"));
    }

    #[test]
    fn form_submission_refreshes_csrf_and_preserves_official_rejection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            for (index, body) in [PROFILE_FORM, r#"{"zt":0,"info":"官方拒绝保存"}"#]
                .into_iter()
                .enumerate()
            {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 8192];
                let read = stream.read(&mut request).unwrap();
                let request = String::from_utf8_lossy(&request[..read]);
                if index == 1 {
                    assert!(request.starts_with("POST /mydisk.php?item=profile"));
                    assert!(request.contains("formhash=synthetic-csrf"));
                    assert!(request.contains("code=updated"));
                }
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let mut session = crate::session::SessionClient::for_test(base).unwrap();
        session.cookie = "synthetic-session".to_owned();
        session.uid = "101".to_owned();
        let error = session
            .settings_action(OrdinarySettingsAction::SubmitForm {
                section: OrdinaryAccountSection::Profile,
                form_id: "0".to_owned(),
                fields: std::collections::BTreeMap::from([(
                    "code".to_owned(),
                    "updated".to_owned(),
                )]),
            })
            .unwrap_err();
        assert_eq!(error.message, "官方拒绝保存");
        worker.join().unwrap();
    }

    #[test]
    fn form_submission_cannot_replace_core_owned_csrf_fields() {
        let page = parse_account_page(
            "https://pc.woozooo.com/mydisk.php?item=profile",
            PROFILE_FORM,
        )
        .unwrap();
        let supplied =
            std::collections::BTreeMap::from([("formhash".to_owned(), "replaced".to_owned())]);
        assert!(page.forms[0].submission_fields(&supplied).is_err());
    }

    #[test]
    fn radio_choices_are_one_field_and_unchecked_checkbox_is_not_submitted() {
        let html = r#"<form method="post"><input type="radio" name="plan" value="month" checked><input type="radio" name="plan" value="year"><input type="checkbox" name="sharing" value="enabled"></form>"#;
        let page =
            parse_account_page("https://pc.woozooo.com/mydisk.php?item=profile", html).unwrap();
        assert_eq!(page.forms[0].fields.len(), 2);
        assert_eq!(page.forms[0].fields[0].options.len(), 2);
        assert_eq!(page.forms[0].fields[1].value, "");
        let values = page.forms[0]
            .submission_fields(&std::collections::BTreeMap::from([
                ("plan".to_owned(), "year".to_owned()),
                ("sharing".to_owned(), "".to_owned()),
            ]))
            .unwrap();
        assert_eq!(values["plan"], "year");
        assert!(!values.contains_key("sharing"));
    }

    #[test]
    fn password_settings_are_not_misidentified_as_an_expired_login_form() {
        let html = r#"<h2>设置登录密码</h2><form method="post"><input type="password" name="oldPassword"><input type="password" name="newPassword"></form>"#;
        let page = parse_account_page(
            "https://pc.woozooo.com/mydisk.php?item=profile&action=password",
            html,
        )
        .unwrap();
        assert_eq!(page.forms[0].fields.len(), 2);
    }

    #[test]
    fn expired_account_handoff_is_not_offered_as_a_payment() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0_u8; 8192];
                let read = stream.read(&mut request).unwrap();
                assert!(read > 0);
                if index == 0 {
                    write!(stream,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{PROFILE_FORM}", PROFILE_FORM.len()).unwrap();
                } else {
                    write!(stream,"HTTP/1.1 302 Found\r\nLocation: https://accounts.woozooo.com/accounts.php?action=login\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                }
            }
        });
        let mut session = crate::session::SessionClient::for_test(base).unwrap();
        session.cookie = "synthetic-session".to_owned();
        session.uid = "101".to_owned();
        let error = session
            .settings_action(OrdinarySettingsAction::SubmitForm {
                section: OrdinaryAccountSection::Balance,
                form_id: "0".to_owned(),
                fields: std::collections::BTreeMap::from([(
                    "code".to_owned(),
                    "updated".to_owned(),
                )]),
            })
            .unwrap_err();
        assert_eq!(error.code, "session_expired");
        worker.join().unwrap();
    }

    #[test]
    fn settings_command_is_authenticated_and_unavailable_in_parser_abi() {
        let request = r#"{"op":"cloud","provider":"ordinary","command":{"op":"account_settings","command":{"action":"read_page","section":"profile"}}}"#;
        let management: serde_json::Value =
            serde_json::from_str(&crate::management_dispatch_json(request)).unwrap();
        assert_eq!(management["error"]["code"], "unauthenticated");
        let parser: serde_json::Value =
            serde_json::from_str(&crate::parser_dispatch_json(request)).unwrap();
        assert_eq!(parser["error"]["code"], "unsupported_core_command");
    }

    #[test]
    fn page_without_a_real_form_has_no_writable_controls() {
        let page = parse_account_page(
            "https://pc.woozooo.com/mydisk.php?item=profile",
            "<div>暂无可修改设置</div>",
        )
        .unwrap();
        assert!(page.forms.is_empty());
    }

    #[test]
    fn js_onsubmit_cancellation_does_not_expose_a_native_get_form() {
        let html = r#"<form onsubmit="return false;">
          <input type="text" name="alias" value="before">
          <button type="submit">保存</button>
        </form>"#;
        let page =
            parse_account_page("https://pc.woozooo.com/mydisk.php?item=profile", html).unwrap();
        assert!(
            page.forms.is_empty(),
            "a cancelled JavaScript submit must not become a native GET write"
        );
    }

    #[test]
    fn onclick_only_button_does_not_expose_a_generic_get_submission() {
        let html = r#"<form>
          <input type="text" name="domain" value="before.example">
          <button type="button" onclick="saveDomain()">保存</button>
        </form>"#;
        let page =
            parse_account_page("https://pc.woozooo.com/mydisk.php?item=profile", html).unwrap();
        assert!(
            page.forms.is_empty(),
            "a JavaScript-only button must not become a generic GET submit"
        );
    }

    #[test]
    fn normal_implicit_form_and_native_submit_survive_js_helper() {
        let html = r#"<form><input name="plain" value="ready"></form>
          <form><input name="blocked" value="no">
            <input type="submit" onclick="return false" value="JS保存"></form>
          <form><input name="mixed" value="yes">
            <button type="button" onclick="showHelp()">帮助</button>
            <button>原生保存</button></form>"#;
        let page =
            parse_account_page("https://pc.woozooo.com/mydisk.php?item=profile", html).unwrap();
        assert_eq!(page.forms.len(), 2);
        assert_eq!(page.forms[0].id, "0");
        assert_eq!(page.forms[0].method, "GET");
        assert_eq!(page.forms[1].id, "2");
        assert_eq!(page.forms[1].submit_label, "原生保存");
    }

    fn spawn_mock(
        bodies: Vec<String>,
    ) -> (
        String,
        std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        let worker = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut sent = 0;
            while sent < bodies.len() && std::time::Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                            .unwrap();
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut request = Vec::new();
                        let mut content_length = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap() == 0 {
                                break;
                            }
                            if line == "\r\n" || line == "\n" {
                                break;
                            }
                            if let Some(value) =
                                line.to_ascii_lowercase().strip_prefix("content-length:")
                            {
                                content_length = value.trim().parse().unwrap();
                            }
                            request.extend_from_slice(line.as_bytes());
                        }
                        let mut received_body = vec![0_u8; content_length];
                        if content_length > 0 {
                            reader.read_exact(&mut received_body).unwrap();
                        }
                        request.extend_from_slice(&received_body);
                        sink.lock()
                            .unwrap()
                            .push(String::from_utf8_lossy(&request).into_owned());
                        let response_body = &bodies[sent];
                        write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            response_body.len(),
                            body = response_body
                        )
                        .unwrap();
                        sent += 1;
                    }
                    Err(ref error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        (base, seen, worker)
    }

    fn settings_session(base: String) -> crate::session::SessionClient {
        let mut session = crate::session::SessionClient::for_test(base).unwrap();
        session.cookie = "synthetic-session".to_owned();
        session.uid = "101".to_owned();
        session.vei = "fixture".to_owned();
        session
    }

    #[test]
    fn management_settings_mutations_do_not_confirm_on_zt2_or_zt4() {
        let (base, seen, worker) =
            spawn_mock(vec![r#"{"zt":2}"#.to_owned(), r#"{"zt":4}"#.to_owned()]);
        let session = settings_session(base);
        assert!(
            session
                .settings_action(OrdinarySettingsAction::SetSharing { enabled: true })
                .is_err(),
            "zt2 must not confirm a sharing mutation"
        );
        assert!(
            session
                .settings_action(OrdinarySettingsAction::SetSharing { enabled: false })
                .is_err(),
            "zt4 must not confirm a sharing mutation"
        );
        let requests = seen.lock().unwrap().clone();
        worker.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|request| request.contains("task=51")));
    }

    #[test]
    fn management_settings_mutations_domain_write_reads_back_domain_list() {
        let (base, seen, worker) = spawn_mock(vec![
            r#"{"zt":1}"#.to_owned(),
            r#"{"zt":1,"domains":[{"id":"9","domain":"new.example"}]}"#.to_owned(),
        ]);
        let session = settings_session(base);
        let value = session
            .settings_action(OrdinarySettingsAction::SetDomain {
                domain: "new.example".to_owned(),
            })
            .unwrap();
        let requests = seen.lock().unwrap().clone();
        worker.join().unwrap();
        assert_eq!(
            value
                .get("domains")
                .and_then(|domains| domains.get(0))
                .and_then(|entry| entry.get("domain"))
                .and_then(serde_json::Value::as_str),
            Some("new.example"),
            "domain write must return the domain list readback"
        );
        assert_eq!(requests.len(), 2, "write must be followed by one readback");
        assert!(requests[0].contains("task=48"));
        assert!(requests[0].contains("domain=new.example"));
        assert!(requests[1].contains("task=49"));
        assert!(requests[1].contains("type=1"));
    }

    #[test]
    fn management_phone_protocol_submits_two_stages_and_reads_confirmed_phone() {
        let (base, seen, worker) = spawn_mock(vec![
            r#"{"zt":1,"info":"请输入验证码"}"#.to_owned(),
            r#"{"zt":"2","info":"已修改"}"#.to_owned(),
            r#"<span id="phone_id">new masked number</span>"#.to_owned(),
        ]);
        let session = settings_session(base);
        let request: OrdinarySettingsAction = serde_json::from_value(json!({
            "action":"phone_change_request", "currentPhone":" old value ",
            "newPhone":"new+value"
        }))
        .expect("the observed phone request must have a typed core action");
        let sent = session.settings_action(request).unwrap();
        assert_eq!(sent["state"], "verification_required");
        assert_eq!(sent["message"], "请输入验证码");
        let confirmation: OrdinarySettingsAction = serde_json::from_value(json!({
            "action":"phone_change_confirm", "currentPhone":" old value ",
            "newPhone":"new+value", "verificationCode":" code "
        }))
        .unwrap();
        let changed = session.settings_action(confirmation).unwrap();
        worker.join().unwrap();
        assert_eq!(changed["state"], "updated");
        assert_eq!(changed["phone"], "new masked number");
        let requests = seen.lock().unwrap();
        assert_eq!(requests.len(), 3);
        for request in &requests[..2] {
            assert!(request.contains("task=43"));
            assert!(request.contains("phoneold=+old+value+"));
            assert!(request.contains("phonenew=new%2Bvalue"));
        }
        assert!(requests[0].contains("type=1"));
        assert!(requests[0].contains("phonecode="));
        assert!(requests[1].contains("type=2"));
        assert!(requests[1].contains("phonecode=+code+"));
        assert!(requests[2].starts_with("GET /mydisk.php?item=profile&action=mypower"));
    }

    #[test]
    fn management_phone_protocol_confirmation_zt1_still_requires_verification() {
        let (base, seen, worker) = spawn_mock(vec![
            r#"{"zt":1,"info":"仍需验证码"}"#.to_owned(),
            r#"{"zt":4,"info":"请稍后重试"}"#.to_owned(),
        ]);
        let session = settings_session(base);
        let action = || {
            serde_json::from_value::<OrdinarySettingsAction>(json!({
                "action":"phone_change_confirm", "currentPhone":"old", "newPhone":"new",
                "verificationCode":"sample"
            }))
            .expect("phone confirmation must be supported")
        };
        let pending = session.settings_action(action()).unwrap();
        assert_eq!(pending["state"], "verification_required");
        assert!(pending.get("phone").is_none());
        let error = session.settings_action(action()).unwrap_err();
        assert_eq!(error.code, "ambiguous_result");
        assert_eq!(error.message, "服务繁忙且操作结果未知，未自动重放");
        worker.join().unwrap();
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "unconfirmed changes have no readback"
        );
    }

    #[test]
    fn management_phone_protocol_read_uses_the_actual_phone_node() {
        let (base, _, worker) = spawn_mock(vec![
            r#"<div>unrelated number</div><span id="phone_id"> current masked number </span>"#
                .to_owned(),
            "<div>no phone setting on this page</div>".to_owned(),
        ]);
        let session = settings_session(base);
        let action = || {
            serde_json::from_value::<OrdinarySettingsAction>(json!({
                "action":"phone_status"
            }))
            .expect("phone status must use a typed action")
        };
        let status = session.settings_action(action()).unwrap();
        assert_eq!(status["phone"], "current masked number");
        assert!(session.settings_action(action()).is_err());
        worker.join().unwrap();
    }

    #[test]
    fn management_settings_mutations_all_writes_reject_zt2_and_zt4() {
        let (base, seen, worker) = spawn_mock(vec![
            r#"{"zt":2}"#.to_owned(),
            r#"{"zt":4}"#.to_owned(),
            r#"{"zt":2}"#.to_owned(),
            r#"{"zt":4}"#.to_owned(),
            r#"{"zt":2}"#.to_owned(),
            r#"{"zt":4}"#.to_owned(),
        ]);
        let session = settings_session(base);
        for write in [
            OrdinarySettingsAction::SetDomain {
                domain: "new.example".to_owned(),
            },
            OrdinarySettingsAction::SetDefaultDomain {
                domain_id: "9".to_owned(),
            },
            OrdinarySettingsAction::SetSharing { enabled: true },
        ] {
            assert!(session.settings_action(write).is_err());
        }
        for write in [
            OrdinarySettingsAction::SetDomain {
                domain: "new.example".to_owned(),
            },
            OrdinarySettingsAction::SetDefaultDomain {
                domain_id: "9".to_owned(),
            },
            OrdinarySettingsAction::SetSharing { enabled: true },
        ] {
            assert!(session.settings_action(write).is_err());
        }
        let requests = seen.lock().unwrap().clone();
        worker.join().unwrap();
        assert_eq!(requests.len(), 6, "rejected writes must not be read back");
    }

    #[test]
    fn management_settings_mutations_default_domain_reads_back_domain_list() {
        let (base, seen, worker) = spawn_mock(vec![
            r#"{"zt":1}"#.to_owned(),
            r#"{"zt":1,"domains":[{"id":"9","domain":"a.example"}]}"#.to_owned(),
        ]);
        let session = settings_session(base);
        let value = session
            .settings_action(OrdinarySettingsAction::SetDefaultDomain {
                domain_id: "9".to_owned(),
            })
            .unwrap();
        let requests = seen.lock().unwrap().clone();
        worker.join().unwrap();
        assert_eq!(value["domains"][0]["domain"], "a.example");
        assert_eq!(requests.len(), 2);
        assert!(requests[0].contains("task=49"));
        assert!(requests[0].contains("type=2"));
        assert!(requests[0].contains("domainid=9"));
        assert!(requests[1].contains("task=49"));
        assert!(requests[1].contains("type=1"));
    }

    #[test]
    fn management_settings_mutations_domain_readback_error_propagates() {
        let (base, seen, worker) = spawn_mock(vec![
            r#"{"zt":1}"#.to_owned(),
            r#"{"zt":0,"info":"域名列表读取失败"}"#.to_owned(),
        ]);
        let session = settings_session(base);
        let error = session
            .settings_action(OrdinarySettingsAction::SetDomain {
                domain: "new.example".to_owned(),
            })
            .unwrap_err();
        let requests = seen.lock().unwrap().clone();
        worker.join().unwrap();
        assert_eq!(error.message, "域名列表读取失败");
        assert_eq!(requests.len(), 2, "readback must have been attempted");
    }

    #[test]
    fn management_settings_mutations_sharing_success_is_single_request_and_verbatim() {
        let (base, seen, worker) =
            spawn_mock(vec![r#"{"zt":1,"info":"已保存","extra":7}"#.to_owned()]);
        let session = settings_session(base);
        let value = session
            .settings_action(OrdinarySettingsAction::SetSharing { enabled: true })
            .unwrap();
        let requests = seen.lock().unwrap().clone();
        worker.join().unwrap();
        let expected: Value =
            serde_json::from_str(r#"{"zt":1,"info":"已保存","extra":7}"#).unwrap();
        assert_eq!(
            value, expected,
            "sharing must return the original JSON reply"
        );
        assert_eq!(requests.len(), 1, "sharing has no read-back request");
        assert!(requests[0].contains("task=51"));
        assert!(requests[0].contains("share=0"));
    }

    #[test]
    fn management_form_controls_exclude_disabled_hidden_and_readonly() {
        let html = r#"<form method="post">
          <input type="hidden" name="formhash" value="synthetic">
          <input type="hidden" name="stale" value="x" disabled>
          <input type="text" name="locked" value="fixed" readonly>
          <input type="text" name="locked_off" value="fixed" readonly disabled>
          <input type="text" name="off" value="ignored" disabled>
          <input type="text" name="code" value="access">
          <input type="submit" value="保存">
        </form>"#;
        let page =
            parse_account_page("https://pc.woozooo.com/mydisk.php?item=profile", html).unwrap();
        let values = page.forms[0]
            .submission_fields(&std::collections::BTreeMap::from([(
                "code".to_owned(),
                "updated".to_owned(),
            )]))
            .unwrap();
        assert_eq!(values["code"], "updated");
        assert_eq!(
            values["formhash"], "synthetic",
            "core-owned hidden fields still submit"
        );
        assert_eq!(
            values["locked"], "fixed",
            "enabled readonly controls still submit"
        );
        for withheld in ["stale", "locked_off", "off"] {
            assert!(
                !values.contains_key(withheld),
                "{withheld} must not be submitted"
            );
        }
    }

    #[test]
    fn management_form_controls_textarea_keeps_dom_whitespace() {
        let html = r#"<form method="post"><textarea name="note">
  first line
 second  
</textarea></form>"#;
        let page =
            parse_account_page("https://pc.woozooo.com/mydisk.php?item=profile", html).unwrap();
        let expected = "  first line\n second  \n";
        assert_eq!(
            page.forms[0].fields[0].value, expected,
            "textarea must keep raw DOM text instead of trimmed text"
        );
        let values = page.forms[0]
            .submission_fields(&std::collections::BTreeMap::from([(
                "note".to_owned(),
                expected.to_owned(),
            )]))
            .unwrap();
        assert_eq!(values["note"], expected);
    }
}
