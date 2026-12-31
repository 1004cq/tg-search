mod forward;
mod results;

use crate::catalog::{Catalog, KINDS, PAGE, Resource};
use anyhow::{Context, Result};
use serde_json::{Value, json};

const HELP: &str = "🔎 TG 搜索\n\n私聊直接发送关键词，例如「Rust 教程」。可查看频道、视频和相关内容，点击标题打开原帖。多个词用空格分开。\n群聊使用 /search 关键词\n\n/hot 今日热搜 · /hot hour · /hot week\n/suggest 搜索建议\n/history 搜索历史（默认关闭）\n私聊转发公开频道原帖可投稿频道，转发搜索结果可识别频道链接。\n/submit 分类 链接 标题 | 简介\n/report 链接 原因\n/browse 浏览最新收录\n/stats 查看资源数量\n/id 查看自己的用户 ID\n/help 查看帮助\n\n仅搜索已收录的公开资源。命中公开标题的词可能计入热搜，每日至少 3 人搜索才上榜。";
const ADMIN: &str = "\n\n管理员私聊命令\n转发公开频道直接收录，每条消息最多 10 个。\n/metrics 运行指标\n/add 分类 链接 标题 | 简介\n/del 链接\n分类可选群组、频道、视频、音乐、电影、新闻、图片、文件、其他。\n/review 审核 · /score 评分 · /reload 重新加载\n/pause 频道ID · /resume 频道ID";
const LIMITED: &str = "搜索太频繁，请在下一分钟再试。";
const EXPIRED: &str = "搜索已过期或不属于你，请重新搜索。";

#[async_trait::async_trait]
pub trait Api: Send + Sync {
    async fn call(&self, method: &str, data: Value) -> Result<Value>;
}

pub struct Bot<A> {
    pub api: A,
    pub db: Catalog,
    name: String,
    admins: Vec<i64>,
    pub channels: Vec<i64>,
    pub reviewers: Vec<i64>,
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
fn short(text: &str, n: usize) -> String {
    let mut s = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((end, _)) = s.char_indices().nth(n) {
        s.truncate(end);
        s.push('…');
    }
    s
}

fn gambling_message(m: &Value) -> bool {
    let mut fields = vec![
        &m["text"],
        &m["caption"],
        &m["chat"]["title"],
        &m["chat"]["username"],
        &m["video"]["file_name"],
        &m["document"]["file_name"],
        &m["audio"]["title"],
        &m["audio"]["file_name"],
        &m["audio"]["performer"],
    ];
    for key in ["entities", "caption_entities"] {
        for entity in m[key].as_array().into_iter().flatten() {
            fields.push(&entity["url"]);
        }
    }
    for row in m["reply_markup"]["inline_keyboard"]
        .as_array()
        .into_iter()
        .flatten()
    {
        for button in row.as_array().into_iter().flatten() {
            fields.extend([&button["text"], &button["url"]]);
        }
    }
    crate::gambling::matches(fields.into_iter().filter_map(Value::as_str))
}

pub(crate) fn channel_post(m: &Value) -> Option<Resource> {
    if gambling_message(m) {
        return None;
    }
    let name = m["chat"]["username"].as_str()?;
    let post = m["message_id"].as_i64()?;
    let audio = &m["audio"];
    let kind = if m.get("video").is_some() {
        "视频"
    } else if m.get("photo").is_some() {
        "图片"
    } else if m.get("document").is_some() {
        "文件"
    } else if !audio.is_null() {
        "音乐"
    } else {
        "其他"
    };
    let text = ["text", "caption"]
        .iter()
        .find_map(|k| m[*k].as_str())
        .or_else(|| audio["title"].as_str())
        .or_else(|| m["document"]["file_name"].as_str())
        .or_else(|| m["video"]["file_name"].as_str())
        .or_else(|| (kind != "其他").then_some(kind))?;
    if text.trim().is_empty() {
        return None;
    }
    let channel = m["chat"]["title"].as_str().unwrap_or(name);
    let mut title = short(text.lines().find(|s| !s.trim().is_empty())?, 90);
    if let Some(seconds) = m["video"]["duration"].as_u64().filter(|&n| n > 0) {
        title = short(
            &format!("[{}:{:02}] {title}", seconds / 60, seconds % 60),
            98,
        );
    }
    let resource = Resource {
        kind: kind.into(),
        url: format!("https://t.me/{name}/{post}"),
        title,
        description: short(&format!("{channel} · {text}"), 950),
    };
    (!resource.gambling()).then_some(resource)
}

impl<A: Api> Bot<A> {
    pub fn new(api: A, db: Catalog, name: String, admins: Vec<i64>, channels: Vec<i64>) -> Self {
        Self {
            api,
            db,
            name,
            admins,
            channels,
            reviewers: vec![],
        }
    }

    pub async fn handle(&self, u: &Value) -> Result<()> {
        if let Some(m) = u
            .get("channel_post")
            .or_else(|| u.get("edited_channel_post"))
        {
            if let Some(id) = m["chat"]["id"].as_i64()
                && self.channels.contains(&id)
                && m["chat"]["type"] == "channel"
            {
                self.db
                    .source(
                        id,
                        m["chat"]["username"].as_str(),
                        m["chat"]["title"].as_str().unwrap_or(""),
                        Some((
                            m["message_id"].as_i64().context("缺少帖子编号")?,
                            channel_post(m),
                        )),
                        -1,
                    )
                    .await?;
            }
        } else if let Some(cb) = u.get("callback_query") {
            self.callback(cb, u["update_id"].as_i64()).await?;
        } else if let Some(inline) = u.get("inline_query") {
            self.inline(inline).await?;
        } else if let Some(m) = u.get("message")
            && let (Some(chat), Some(user), Some(key)) = (
                m["chat"]["id"].as_i64(),
                m["from"]["id"].as_i64(),
                u["update_id"].as_i64(),
            )
        {
            let private = m["chat"]["type"] == "private";
            if m.get("forward_origin").is_some()
                || m.get("forward_date").is_some()
                || m.get("forward_from_chat").is_some()
            {
                // A forwarded post may itself start with a command.
                if private {
                    self.forward(chat, user, m).await?;
                }
            } else if let Some(text) = m["text"].as_str() {
                self.message(chat, user, key, private, text.trim()).await?;
            }
        }
        Ok(())
    }

    async fn send(&self, chat: i64, text: &str) -> Result<()> {
        self.api
            .call(
                "sendMessage",
                json!({"chat_id":chat,"text":text,"link_preview_options":{"is_disabled":true}}),
            )
            .await?;
        Ok(())
    }

    async fn message(
        &self,
        chat: i64,
        user: i64,
        key: i64,
        private: bool,
        text: &str,
    ) -> Result<()> {
        let admin = private && self.admins.contains(&user);
        let (cmd, args) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let args = args.trim();
        let cmd = if text.starts_with('/') {
            if let Some((c, target)) = cmd.split_once('@') {
                if !target.eq_ignore_ascii_case(&self.name) {
                    return Ok(());
                }
                c
            } else {
                cmd
            }
        } else if private {
            "plain"
        } else {
            return Ok(());
        };
        let q = match cmd {
            "/start" | "/help" => {
                return self
                    .send(chat, &format!("{HELP}{}", if admin { ADMIN } else { "" }))
                    .await;
            }
            "/id" if private => return self.send(chat, &format!("你的用户 ID 为 {user}")).await,
            "/metrics" if admin => return self.send(chat, &self.db.cache.metrics.summary()).await,
            "/metrics" => return self.send(chat, "仅管理员可在私聊中查看指标。").await,
            "/hot" => {
                if !self.db.cache.allow(user).await {
                    return self.send(chat, LIMITED).await;
                }
                let words = self.db.hot(args).await?;
                if words.is_empty() {
                    return self
                        .send(chat, "今天还没有热搜，发送 /browse 浏览最新收录。")
                        .await;
                }
                let buttons: Vec<_> = words
                    .iter()
                    .enumerate()
                    .map(|(i, word)| {
                        json!({
                            "text": format!("{}. {word}",i+1),
                            "callback_data":format!("hot:{word}")
                        })
                    })
                    .collect();
                let rows: Vec<_> = buttons.chunks(2).collect();
                self.api.call("sendMessage",json!({"chat_id":chat,"text":match args{"hour"=>"🔥 小时热搜","week"=>"🔥 七日热搜",_=>"🔥 今日热搜 · UTC"},"reply_markup":{"inline_keyboard":rows}})).await?;
                return Ok(());
            }
            "/stats" => {
                return self
                    .send(
                        chat,
                        &format!("📚 已收录 {} 条公开资源", self.db.count().await?),
                    )
                    .await;
            }
            "/add" | "/del" | "/history" | "/suggest" | "/report" | "/submit" | "/score"
            | "/approve" | "/review" | "/reject" | "/pause" | "/resume" | "/reload" => {
                if !private {
                    return self.send(chat, "请在私聊中使用此功能。").await;
                }
                if !admin && !self.db.cache.allow(user).await {
                    return self.send(chat, LIMITED).await;
                }
                let response = match self
                    .db
                    .command(
                        user,
                        cmd,
                        args,
                        admin,
                        admin || self.reviewers.contains(&user),
                    )
                    .await
                {
                    Ok(Some(text)) => text,
                    Err(e) if e.is::<sqlx::Error>() || e.is::<reqwest::Error>() => return Err(e),
                    Err(e) => format!("操作失败：{e}"),
                    _ => HELP.into(),
                };
                return self.send(chat, &response).await;
            }
            "/browse" => "",
            "/search" if args.is_empty() => return self.send(chat, "用法 /search 关键词").await,
            "/search" => args,
            "plain" => text,
            _ if private => return self.send(chat, HELP).await,
            _ => return Ok(()),
        };
        if !self.db.cache.allow(user).await {
            return self.send(chat, LIMITED).await;
        }
        self.begin_search(chat, user, key, q).await
    }

    async fn begin_search(&self, chat: i64, user: i64, key: i64, q: &str) -> Result<()> {
        if q.chars().count() > 100 || q.split_whitespace().count() > 10 {
            return self
                .send(chat, "请将搜索内容限制在 100 字、10 个词以内。")
                .await;
        }
        self.results(key, 0, 0, None, chat, user, q).await
    }

    async fn callback(&self, cb: &Value, update: Option<i64>) -> Result<()> {
        if let Some(word) = cb["data"].as_str().and_then(|s| s.strip_prefix("hot:"))
            && let (Some(chat), Some(user), Some(key)) = (
                cb["message"]["chat"]["id"].as_i64(),
                cb["from"]["id"].as_i64(),
                update,
            )
        {
            self.api
                .call("answerCallbackQuery", json!({"callback_query_id":cb["id"]}))
                .await?;
            if !self.db.cache.allow(user).await {
                return self.send(chat, LIMITED).await;
            }
            if word.chars().all(|c| c.is_alphabetic() || c == ' ') && word.len() <= 60 {
                return self.begin_search(chat, user, key, word).await;
            }
            return self.send(chat, "热搜已更新，请重新发送 /hot。").await;
        }
        let mut ack = json!({"callback_query_id":cb["id"]});
        let user = cb["from"]["id"].as_i64().context("缺少用户")?;
        let chat = cb["message"]["chat"]["id"].as_i64().unwrap_or_default();
        let data = cb["data"].as_str().unwrap_or("");
        if !self.db.cache.allow(user).await {
            ack["text"] = json!(LIMITED);
        } else if let Some(id) = data
            .strip_prefix("open:")
            .and_then(|v| v.parse::<i64>().ok())
        {
            self.api.call("answerCallbackQuery", ack).await?;
            if let Some(hit) = self.db.by_ids(&[id], 0).await?.first() {
                sqlx::query("INSERT INTO opens(resource_id,voter) VALUES($1,$2) ON CONFLICT(resource_id,voter) DO UPDATE SET opened=now()")
                .bind(id).bind(crate::cache::digest(&format!("{id}:{user}"))).execute(&self.db.pool).await?;
                self.send(chat, &hit.resource.url).await?;
            }
            return Ok(());
        } else if let Some((key, kind, page)) = parse_action(data)
            && let Some(msg) = cb["message"]["message_id"].as_i64()
            && let Some(q) = self.db.session(key, chat, user).await?
        {
            self.api.call("answerCallbackQuery", ack).await?;
            return self
                .results(key, kind, page, Some(msg), chat, user, &q)
                .await;
        } else {
            ack["text"] = json!(EXPIRED)
        }
        self.api.call("answerCallbackQuery", ack).await?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn results(
        &self,
        key: i64,
        kind: usize,
        page: usize,
        msg: Option<i64>,
        chat: i64,
        user: i64,
        q: &str,
    ) -> Result<()> {
        let Some(mut hits) = self.db.snapshot(key, kind, page, chat, user, q).await? else {
            return self.send(chat, EXPIRED).await;
        };
        if msg.is_none()
            && let Err(e) = self.db.record_vote(q, user, &hits).await
        {
            eprintln!("热搜统计失败：{e}");
        }
        let heading = if q.is_empty() {
            "最新收录".into()
        } else {
            escape(q)
        };
        let mut text = format!(
            "🔎 <b>{heading}</b>  ·  {}  ·  第 {} 页",
            KINDS[kind],
            page + 1
        );
        if hits.is_empty() {
            text.push_str("\n\n已收录的资源中暂无匹配结果。");
            if !q.is_empty() {
                let words = self.db.suggest(q).await?;
                if !words.is_empty() {
                    text.push_str(&format!(
                        "\n试试：{}",
                        escape(&short(&words.join("、"), 150))
                    ))
                }
            }
        }
        let visible = hits.len().min(PAGE);
        results::render(&mut text, &mut hits[..visible], q, kind, page);
        let mut rows: Vec<Vec<Value>> = vec![];
        for (i, k) in KINDS.iter().enumerate() {
            if i % 4 == 0 {
                rows.push(vec![])
            }
            let mark = if i == kind { "✓ " } else { "" };
            rows[i / 4].push(json!({
                "text": format!("{mark}{k}"),
                "callback_data": format!("{key}:{i}:0")
            }));
        }
        let mut nav = vec![];
        if page > 0 {
            nav.push(json!({"text":"‹ 上一页","callback_data":format!("{key}:{kind}:{}",page-1)}))
        }
        if hits.len() > PAGE && page < 10000 {
            nav.push(json!({"text":"下一页 ›","callback_data":format!("{key}:{kind}:{}",page+1)}))
        }
        if !nav.is_empty() {
            rows.push(nav)
        }
        if chat == user && !hits.is_empty() {
            rows.push(hits.iter().take(PAGE).enumerate().map(|(i,h)|json!({"text":format!("打开 {}",i+page*PAGE+1),"callback_data":format!("open:{}",h.id)})).collect());
        }
        let mut data = json!({
            "chat_id": chat,
            "text": text,
            "parse_mode": "HTML",
            "link_preview_options": {"is_disabled": true},
            "reply_markup": {"inline_keyboard": rows}
        });
        let method = if let Some(id) = msg {
            data["message_id"] = json!(id);
            "editMessageText"
        } else {
            "sendMessage"
        };
        self.api.call(method, data).await?;
        Ok(())
    }

    async fn inline(&self, inline: &Value) -> Result<()> {
        let q = inline["query"].as_str().unwrap_or("").trim();
        if !self
            .db
            .cache
            .allow(inline["from"]["id"].as_i64().unwrap_or_default())
            .await
            || q.chars().count() > 100
            || q.split_whitespace().count() > 10
        {
            self.api
                .call(
                    "answerInlineQuery",
                    json!({"inline_query_id":inline["id"],
                "results":[],"cache_time":0,"is_personal":true}),
                )
                .await?;
            return Ok(());
        }
        let user = inline["from"]["id"].as_i64().context("缺少用户")?;
        let offset = inline["offset"].as_str().unwrap_or_default();
        // Negative keys keep inline sessions separate from Telegram update IDs.
        let cursor = if matches!(offset, "" | "0") {
            let digest = crate::cache::digest(&format!("{user}:{}:{q}", inline["id"]));
            Some((-1 - i64::from_str_radix(&digest[..15], 16)?, 0))
        } else {
            offset
                .split_once(':')
                .and_then(|(k, p)| Some((k.parse::<i64>().ok()?, p.parse::<usize>().ok()?)))
                .filter(|&(k, p)| k < 0 && (1..=10000).contains(&p))
        };
        let mut next = String::new();
        let mut hits = Vec::new();
        if let Some((key, page)) = cursor
            && (page == 0 || self.db.session(key, user, user).await?.as_deref() == Some(q))
            && let Some(window) = self.db.snapshot(key, 0, page, user, user, q).await?
        {
            hits = window;
            if hits.len() > PAGE && page < 10000 {
                next = format!("{key}:{}", page + 1);
            }
        }
        let items: Vec<_> = hits
            .iter()
            .take(PAGE)
            .map(|h| {
                let r = &h.resource;
                json!({
                    "type": "article",
                    "id": h.id.to_string(),
                    "title": format!("【{}】{}", r.kind, r.title),
                    "description": short(&r.description, 90),
                    "input_message_content": {"message_text": format!("{}\n{}", r.title, r.url)}
                })
            })
            .collect();
        let reply = json!({
            "inline_query_id": inline["id"],
            "results": items,
            "next_offset": next,
            "cache_time": 0,
            "is_personal": true
        });
        self.api.call("answerInlineQuery", reply).await?;
        Ok(())
    }
}

#[test]
fn rendering() {
    assert_eq!(short("中文\n  词", 2), "中文…");
    assert_eq!(escape("<a>&"), "&lt;a&gt;&amp;");
}

#[test]
fn channel_metadata() {
    let mut m = json!({"chat":{"title":"音乐"},"message_id":1,"audio":{"title":"一首歌"}});
    assert!(channel_post(&m).is_none());
    m["chat"]["username"] = json!("TestChannel");
    let item = channel_post(&m).unwrap();
    assert_eq!(item.kind, "音乐");
    assert_eq!(item.title, "一首歌");
}

fn parse_action(data: &str) -> Option<(i64, usize, usize)> {
    let mut f = data.split(':');
    let key = f.next()?.parse().ok()?;
    let kind = f.next()?.parse().ok()?;
    let page = f.next()?.parse().ok()?;
    (kind < KINDS.len() && page <= 10000 && f.next().is_none()).then_some((key, kind, page))
}

fn highlight(text: &str, q: &str) -> String {
    let mut result = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if let Some(word) = q
            .split_whitespace()
            .filter_map(|w| rest.get(..w.len()).filter(|v| v.eq_ignore_ascii_case(w)))
            .max_by_key(|w| w.len())
        {
            result.push_str(&format!("<b>{}</b>", escape(word)));
            rest = &rest[word.len()..];
        } else {
            result.push_str(&escape(&rest[..c.len_utf8()]));
            rest = &rest[c.len_utf8()..];
        }
    }
    result
}
