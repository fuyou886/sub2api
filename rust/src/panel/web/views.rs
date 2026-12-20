use super::*;
use maud::DOCTYPE;

pub(super) fn layout(identity: &str, content: Markup) -> Markup {
    html! {
        (DOCTYPE)
        html lang="zh-CN"{
            head{
                meta charset="utf-8";
                meta name="viewport" content="width=device-width,initial-scale=1";
                title{"Sub2API · 网关控制台"}
                link rel="icon" href="/logo.svg";
                link rel="stylesheet" href="/console.css";
            }
            body{
                header{div.bar{img src="/logo.svg" width="34" height="34" alt="";
                    strong{"Sub2API"} small{"RUST"} span #identity{(identity)}}}
                main{(content)}
            }
        }
    }
}
pub(super) fn welcome(admin: bool) -> Markup {
    layout(
        "",
        html! {
            section #welcome{
                div{p.eyebrow{"SUB2API　/　GATEWAY"} h1{"网关控制台"} p{"管理 API 密钥，查看调用记录和订阅用量。"}}
                article{
                    nav{
                        a #member href="/" class=[(!admin).then_some("on")]{"用户登录"}
                        a #operator href="/?admin=true" class=[admin.then_some("on")]{"管理员登录"}
                    }
                    form #login .stack method="post" action="/console/login"{
                        input type="hidden" name="role" value=(if admin{"admin"}else{"user"});
                        @if !admin {label{"邮箱" input type="email" name="email" autocomplete="username" required;}}
                        label{(if admin{"管理员令牌"}else{"密码"})
                            input type="password" name="password" maxlength="512" autocomplete="current-password" required;}
                        button.primary{"登录"}
                    }
                }
            }
        },
    )
}
pub(super) fn secret(value: &Value, title: &str, tab: &str) -> Markup {
    layout(
        "",
        html! {
            article #result .receipt{
                p.eyebrow{"SUB2API　/　已创建"}
                h2{(title)"仅显示一次"}
                p{"请复制并妥善保存。关闭页面后无法再次查看完整内容。"}
                code #secret{(text(value))}
                a #hide .button .primary href=(format!("/?tab={tab}")){"已保存，返回控制台"}
            }
        },
    )
}
fn text(v: &Value) -> &str {
    v.as_str().unwrap_or("—")
}
fn num(v: &Value) -> i64 {
    v.as_i64().unwrap_or_default()
}
fn price(v: &Value) -> String {
    let mut s = format!("{}{:0.6}", "$", v.as_f64().unwrap_or_default());
    while s.ends_with('0') && s.len() - s.find('.').unwrap_or(0) > 3 {
        s.pop();
    }
    s
}
fn limit(v: &Value) -> String {
    if v.as_f64().unwrap_or_default() > 0. {
        price(v)
    } else {
        "不限".to_owned()
    }
}
fn rows(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], |items| items.as_slice())
}
fn table(labels: &[&str], elements: &[Value], row: impl Fn(&Value) -> Markup) -> Markup {
    html! {
        div.table{table{
            thead{tr{@for label in labels {th{(label)}}}}
            tbody{
                @if elements.is_empty(){tr{td colspan=(labels.len()){"暂无记录"}}}
                @for v in elements{tr{(row(v))}}
            }
        }}
    }
}
fn confirm(label: &str) -> Markup {
    html! {label.confirm{input type="checkbox" name="confirm" value="yes" required; (label)}}
}
pub(super) struct Context<'a> {
    pub app: &'a App,
    pub user: User,
    pub tab: &'a str,
    pub stats: &'a Value,
    pub me: &'a Value,
    pub data: &'a Value,
}
impl Context<'_> {
    fn admin(&self) -> bool {
        self.user.id == 1
    }
    fn group(&self, id: &Value) -> &str {
        self.app.config.group(num(id)).map_or("—", |g| &g.name)
    }
    fn groups(&self) -> Markup {
        html! {label{"分组" select name="group_id" required{
            @for g in &self.app.config.groups {@if self.user.allows(g.id){option value=(g.id){(&g.name)}}}
        }}}
    }
    fn form(&self, op: &str, body: Markup) -> Markup {
        html! {form method="post" action="/console/action" data-op=(op){
            (controls(self.user,op)) (body)
        }}
    }
    fn toggle(&self, op: &str, r: &Value) -> Markup {
        let on = r["status"] == "active";
        self.form(
            op,
            html! {
                input type="hidden" name="id" value=(num(&r["id"]));
                input type="hidden" name="status" value=(if on{"inactive"}else{"active"});
                button{(if on{"停用"}else{"启用"})}
            },
        )
    }
    pub fn render(&self, saved: bool) -> Markup {
        let s = self.stats;
        let list = rows(&self.data["items"]);
        let tabs = [
            ("keys", "API 密钥"),
            ("usage", "调用记录"),
            ("plans", "订阅与兑换"),
            ("orders", "充值订单"),
            ("accounts", "上游账号"),
            ("users", "用户管理"),
            ("audit", "操作审计"),
        ];
        let page = num(&self.data["page"]);
        let pages = num(&self.data["pages"]);
        layout(
            text(&self.me["email"]),
            html! {
                section #dashboard{
                    div.bar{
                        h2{(if self.admin(){"全站概览"}else{"用量概览"})}
                        a #refresh .button href=(format!("/?tab={}",self.tab)){"刷新"}
                        (self.form("logout",html!{button #logout{"退出"}}))
                    }
                    @if saved{p #notice role="status"{"操作已完成"}}
                    div.metrics{
                        article{"今日请求" b #today{(num(&s["today_requests"]))}}
                        article{"累计令牌" b #tokens{(num(&s["total_tokens"]))}}
                        article{"累计费用" b #cost{(price(&s["total_actual_cost"]))}}
                        @if self.admin(){article{"今日异常（含断开）" b{(num(&s["today_errors"]))}}}
                        @else{article{"账户余额" b #balance{(price(&self.me["balance"]))}}}
                    }
                    @if self.admin(){
                        div.summary{
                            span{"用户 " (num(&s["total_users"]))}
                            span{"密钥 " (num(&s["total_api_keys"]))}
                            span{"进行中 " (num(&s["in_flight"]))}
                            span{"异步任务 " (num(&s["pending_tasks"]))}
                            span{"已预留 " (price(&s["reserved_cost"]))}
                        }
                    }
                    nav #tabs{
                        @for (key,title) in tabs.into_iter().take(if self.admin(){7}else{4}){
                            a href=(format!("/?tab={key}")) data-pane=(key) class=[(self.tab==key).then_some("on")]{(title)}
                        }
                    }
                    article.pane id=(self.tab){
                        @match self.tab{
                            "keys"=>(self.keys(list)),
                            "plans"=>(self.plans()),
                            "users"=>(self.users(list)),
                            "orders"=>(self.orders(list)),
                            "accounts"=>{
                                h3{"账号池"}
                                (table(&["账号","平台","模型","并发","状态"],list,|v|html!{
                                    td{(text(&v["name"]))}td{(text(&v["platform"]))}
                                    td{(rows(&v["models"]).iter().map(text).collect::<Vec<_>>().join(", "))}
                                    td{(num(&v["in_flight"]))" / "(num(&v["concurrency"]))}
                                    td{(match text(&v["status"]){"active"=>"可用","expired"=>"已过期",_=>"冷却中"})}
                                }))
                            }
                            "usage"=>{
                                h3{"我的调用记录"}
                                (table(&["请求时间（UTC）","密钥 ID","模型","状态","输入 / 输出","费用"],list,|v|html!{
                                    td{(timestamp(&v["created_at"]))} td{(num(&v["api_key_id"]))} td{(text(&v["model"]))}
                                    td{(match num(&v["status"]){0=>"进行中".to_owned(),102=>"等待结果".to_owned(),n=>n.to_string()})}
                                    td{(num(&v["input_tokens"]))" / "(num(&v["output_tokens"]))}
                                    td{@if num(&v["status"])<200{"预留 "}(price(&v["actual_cost"]))}
                                }))
                            }
                            "audit"=>{
                                h3{"操作审计"}
                                (table(&["时间（UTC）","操作人","用户 ID","操作","变更信息"],list,|v|html!{
                                    td{(timestamp(&v["created_at"]))}
                                    td{(match num(&v["actor_id"]){0=>"系统".to_owned(),1=>"管理员".to_owned(),id=>id.to_string()})}
                                    td{(num(&v["user_id"]))}td{(action(text(&v["action"])))}
                                    td{(v["details"].to_string())}
                                }))
                            }
                            _=>{}
                        }
                        @if pages>1{
                            div.pages{
                                @if page>1 {a href=(format!("/?tab={}&page={}",self.tab,page-1)){"上一页"}}
                                span{(page)" / "(pages)}
                                @if page<pages {a href=(format!("/?tab={}&page={}",self.tab,page+1)){"下一页"}}
                            }
                        }
                    }
                }
            },
        )
    }

    fn keys(&self, list: &[Value]) -> Markup {
        html! {
            h3{"创建密钥"}
            (self.form("create",html!{
                label{"名称" input name="name" placeholder="例如，开发环境" maxlength="128" required;}
                (self.groups())
                label{"总额度（美元）" input name="quota" type="number" min="0" step="0.000001" placeholder="0 为不限";}
                label{"每分钟请求上限" input name="rpm" type="number" min="0" placeholder="0 为不限";}
                button.primary{"创建密钥"}
            }))
            div #key-list{
                (table(&["名称","密钥","分组","已用 / 额度","状态","操作"],list,|k|html!{
                    td{(text(&k["name"]))}td{(text(&k["key"]))}td{(self.group(&k["group_id"]))}
                    td{(price(&k["quota_used"]))" / "(limit(&k["quota"]))}
                    td{(if k["status"]=="active"{"已启用"}else{"已停用"})}
                    td{
                        (self.toggle("toggle-key",k))
                        details{summary{"删除"}
                            (self.form("remove-key",html!{
                                input type="hidden" name="id" value=(num(&k["id"]));
                                (confirm("确认永久删除")) button{"删除"}
                            }))
                        }
                    }
                }))
            }
        }
    }
    fn plans(&self) -> Markup {
        html! {
            h3{"我的订阅"}
            (table(&["分组","状态","到期时间（UTC）","今日已用","每日限额"],rows(self.data),|v|html!{
                td{(self.group(&v["group_id"]))} td{(if v["status"]=="active"{"有效"}else{"到期"})}
                td{(timestamp(&v["expires_at"]))}td{(price(&v["daily_usage"]))}td{(limit(&v["daily_limit"]))}
            }))
            (self.form("redeem",html!{label{"余额兑换码" input name="code" autocomplete="off" required;} button.primary{"兑换"}}))
            @if self.admin(){
                (self.form("generate",html!{label{"面额（美元）" input name="value" type="number" min="0.01" step="0.01" required;} button{"生成兑换码"}}))
            }
        }
    }
    fn user_select(&self, list: &[Value]) -> Markup {
        html! {label{"用户" select name="user_id" required{
            @for v in list {@if num(&v["id"])!=1{option value=(num(&v["id"])){(text(&v["email"]))}}}
        }}}
    }
    fn users(&self, list: &[Value]) -> Markup {
        let people: Vec<_> = list
            .iter()
            .filter(|v| num(&v["id"]) != 1)
            .cloned()
            .collect();
        html! {
            h3{"添加用户"}
            (self.form("add",html!{
                label{"邮箱" input type="email" name="email" required;}
                label{"初始密码" input type="password" name="password" required minlength="10" autocomplete="new-password";}
                (self.groups())
                label{"余额（美元）" input name="balance" type="number" min="0" step="0.01" value="0" required;}
                button.primary{"添加用户"}
            }))
            div #people{(table(&["ID","邮箱","分组","余额","状态","操作"],&people,|u|html!{
                td{(num(&u["id"]))}td{(text(&u["email"]))}td{(self.group(&u["group_id"]))}
                td{(price(&u["balance"]))}td{(if u["status"]=="active"{"已启用"}else{"已停用"})}
                td{(self.toggle("toggle-user",u))}
            }))}
            @if !people.is_empty(){
                h3.sub{"设置订阅"}
                (self.form("assign",html!{
                    (self.user_select(&people))
                    label{"有效天数" input name="validity_days" type="number" min="1" max="36500" value="30" required;}
                    label{"每日额度（美元）" input name="daily_limit" type="number" min="0" step=".01" value="0" required;}
                    (confirm("覆盖原订阅")) button{"设置订阅"}
                }))
                h3.sub{"调整余额"}
                (self.form("balance",html!{
                    (self.user_select(&people))
                    label{"操作" select name="operation"{option value="add"{"增加"}option value="subtract"{"扣减"}option value="set"{"设为"}}}
                    label{"金额（美元）" input name="balance" type="number" min="0" step=".000001" required;}
                    (confirm("确认调整")) button{"更新余额"}
                }))
            }
        }
    }
    fn orders(&self, list: &[Value]) -> Markup {
        html! {
            h3{(if self.admin(){"全站充值订单"}else{"我的充值订单"})}
            (table(&["创建时间（UTC）","用户 ID","订单号","金额","状态","操作"],list,|o|html!{
                td{(timestamp(&o["created_at"]))}td{(num(&o["user_id"]))}
                td{@if o["live"]==false{"测试 · "}(text(&o["id"]))} td{(price(&o["amount"]))}
                td{(match text(&o["status"]){"paid"=>"已入账","canceled"=>"已取消","pending"=>"待支付",_=>"创建中"})}
                td{@if o["status"]=="pending"{
                    (self.form("check-order",html!{input name="order" type="hidden" value=(text(&o["id"]));button{"查单"}}))
                    details{summary{"取消"}
                        (self.form("cancel-order",html!{input name="order" type="hidden" value=(text(&o["id"]));(confirm("确认取消"))button{"取消订单"}}))
                    }
                }}
            }))
        }
    }
}
fn timestamp(v: &Value) -> String {
    text(v)
        .chars()
        .take(19)
        .collect::<String>()
        .replace('T', " ")
}
fn action(code: &str) -> &str {
    match code {
        "key.created" => "创建密钥",
        "key.updated" => "修改密钥",
        "key.deleted" => "删除密钥",
        "user.created" => "添加用户",
        "user.updated" => "修改用户",
        "balance.adjusted" => "调整余额",
        "subscription.assigned" => "设置订阅",
        "codes.generated" => "生成兑换码",
        "code.redeemed" => "兑换余额",
        "order.created" => "创建订单",
        "order.paid" => "充值到账",
        "order.canceled" => "取消订单",
        other => other,
    }
}
