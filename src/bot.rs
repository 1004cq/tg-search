use crate::catalog::{Catalog, KINDS, PAGE, Resource};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

const HELP: &str = "🔎 TG 搜索\n\n私聊直接发送关键词，例如「Rust 教程」。多个词用空格分开。\n群聊使用 /search 关键词\n\n/hot 今日热搜\n/browse 浏览最新收录\n/stats 查看资源数量\n/id 查看自己的用户 ID\n/help 查看帮助\n\n仅搜索已收录的公开资源。命中公开标题的词可能计入热搜，每日至少 3 人搜索才上榜。";
const ADMIN: &str = "\n\n管理员私聊命令\n/metrics 运行指标\n/add 分类 链接 标题 | 简介\n/del 链接\n分类可选群组、频道、视频、音乐、电影、新闻、其他。";
const LIMITED: &str = "搜索太频繁，请在下一分钟再试。";
const EXPIRED: &str = "搜索已过期或不属于你，请重新搜索。";

pub trait Api {
    fn call(&self, method: &str, data: Value) -> Result<Value>;
}

struct Session {
    user: i64,
    chat: i64,
    query: String,
    created: Instant,
}

pub struct Bot<A> {
    pub api: A,
    pub db: Catalog,
    name: String,
    admins: Vec<i64>,
    channels: Vec<i64>,
    sessions: HashMap<i64, Session>,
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

fn channel_post(m: &Value) -> Option<Resource> {
    let name = m["chat"]["username"].as_str()?;
    let post = m["message_id"].as_i64()?;
    let audio = &m["audio"];
    let kind = if m.get("video").is_some() {
        "视频"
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
        .or_else(|| m["video"]["file_name"].as_str())?;
    if text.trim().is_empty() {
        return None;
    }
    let channel = m["chat"]["title"].as_str().unwrap_or(name);
    Some(Resource {
        kind: kind.into(),
        url: format!("https://t.me/{name}/{post}"),
        title: short(text.lines().find(|s| !s.trim().is_empty())?, 90),
        description: short(&format!("{channel} · {text}"), 950),
    })
}

impl<A: Api> Bot<A> {
    pub fn new(api: A, db: Catalog, name: String, admins: Vec<i64>, channels: Vec<i64>) -> Self {
        Self {
            api,
            db,
            name,
            admins,
            channels,
            sessions: HashMap::new(),
        }
    }

    pub fn handle(&mut self, u: &Value) -> Result<()> {
        if let Some(m) = u
            .get("channel_post")
            .or_else(|| u.get("edited_channel_post"))
        {
            if let Some(id) = m["chat"]["id"].as_i64()
                && self.channels.contains(&id)
                && m["chat"]["type"] == "channel"
            {
                if let Some(resource) = channel_post(m) {
                    self.db.put(&resource)?;
                } else if let (Some(name), Some(post)) =
                    (m["chat"]["username"].as_str(), m["message_id"].as_i64())
                {
                    self.db.remove(&format!("https://t.me/{name}/{post}"))?;
                }
            }
        } else if let Some(cb) = u.get("callback_query") {
            self.callback(cb, u["update_id"].as_i64())?;
        } else if let Some(inline) = u.get("inline_query") {
            self.inline(inline)?;
        } else if let Some(m) = u.get("message")
            && let (Some(chat), Some(user), Some(text), Some(key)) = (
                m["chat"]["id"].as_i64(),
                m["from"]["id"].as_i64(),
                m["text"].as_str(),
                u["update_id"].as_i64(),
            )
        {
            self.message(chat, user, key, m["chat"]["type"] == "private", text.trim())?;
        }
        Ok(())
    }

    fn send(&self, chat: i64, text: &str) -> Result<()> {
        self.api.call(
            "sendMessage",
            json!({"chat_id":chat,"text":text,"link_preview_options":{"is_disabled":true}}),
        )?;
        Ok(())
    }

    fn message(&mut self, chat: i64, user: i64, key: i64, private: bool, text: &str) -> Result<()> {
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
                return self.send(chat, &format!("{HELP}{}", if admin { ADMIN } else { "" }));
            }
            "/id" if private => return self.send(chat, &format!("你的用户 ID 为 {user}")),
            "/metrics" if admin => return self.send(chat, &self.db.cache.metrics.summary()),
            "/metrics" => return self.send(chat, "仅管理员可在私聊中查看指标。"),
            "/hot" => {
                if !self.db.cache.allow(user) {
                    return self.send(chat, LIMITED);
                }
                let words = self.db.hot()?;
                if words.is_empty() {
                    return self.send(chat, "今天还没有热搜，发送 /browse 浏览最新收录。");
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
                self.api.call("sendMessage",json!({"chat_id":chat,"text":"🔥 今日热搜 · UTC","reply_markup":{"inline_keyboard":rows}}))?;
                return Ok(());
            }
            "/stats" => {
                return self.send(chat, &format!("📚 已收录 {} 条公开资源", self.db.count()?));
            }
            "/add" | "/del" if !admin => return self.send(chat, "仅管理员可在私聊中管理资源。"),
            "/add" => {
                let reply = match self.db.put(&Resource::parse(args)) {
                    Ok(()) => "✅ 已收录或更新".into(),
                    Err(e) if e.is::<postgres::Error>() || e.is::<r2d2::Error>() => return Err(e),
                    Err(e) => format!("{e}\n示例 /add 频道 @telegram Telegram 官方频道 | 产品更新"),
                };
                return self.send(chat, &reply);
            }
            "/del" => {
                return match self.db.remove(args) {
                    Ok(true) => self.send(chat, "已删除"),
                    Ok(false) => self.send(chat, "未找到该链接"),
                    Err(e) if e.is::<postgres::Error>() || e.is::<r2d2::Error>() => Err(e),
                    Err(_) => self.send(chat, "用法 /del https://t.me/telegram"),
                };
            }
            "/browse" => "",
            "/search" if args.is_empty() => return self.send(chat, "用法 /search 关键词"),
            "/search" => args,
            "plain" => text,
            _ if private => return self.send(chat, HELP),
            _ => return Ok(()),
        };
        if !self.db.cache.allow(user) {
            return self.send(chat, LIMITED);
        }
        self.begin_search(chat, user, key, q)
    }

    fn begin_search(&mut self, chat: i64, user: i64, key: i64, q: &str) -> Result<()> {
        if q.chars().count() > 100 || q.split_whitespace().count() > 10 {
            return self.send(chat, "请将搜索内容限制在 100 字、10 个词以内。");
        }
        self.sessions
            .retain(|_, s| s.created.elapsed() < Duration::from_secs(1800));
        if self.sessions.len() >= 4096
            && let Some(old) = self
                .sessions
                .iter()
                .min_by_key(|(_, s)| s.created)
                .map(|(k, _)| *k)
        {
            self.sessions.remove(&old);
        }
        self.sessions.insert(
            key,
            Session {
                query: q.into(),
                user,
                chat,
                created: Instant::now(),
            },
        );
        self.results(key, 0, 0, None)
    }

    fn callback(&mut self, cb: &Value, update: Option<i64>) -> Result<()> {
        if let Some(word) = cb["data"].as_str().and_then(|s| s.strip_prefix("hot:"))
            && let (Some(chat), Some(user), Some(key)) = (
                cb["message"]["chat"]["id"].as_i64(),
                cb["from"]["id"].as_i64(),
                update,
            )
        {
            self.api
                .call("answerCallbackQuery", json!({"callback_query_id":cb["id"]}))?;
            if !self.db.cache.allow(user) {
                return self.send(chat, LIMITED);
            }
            if self.db.hot()?.iter().any(|w| w == word) {
                return self.begin_search(chat, user, key, word);
            }
            return self.send(chat, "热搜已更新，请重新发送 /hot。");
        }
        let action = cb["data"].as_str().and_then(|data| {
            let mut fields = data.split(':');
            let key = fields.next()?.parse::<i64>().ok()?;
            let kind = fields.next()?.parse::<usize>().ok()?;
            let page = fields.next()?.parse::<usize>().ok()?;
            let session = self.sessions.get(&key)?;
            if fields.next().is_some()
                || kind >= KINDS.len()
                || page > 10000
                || session.created.elapsed() >= Duration::from_secs(1800)
                || cb["from"]["id"] != session.user
                || cb["message"]["chat"]["id"] != session.chat
            {
                return None;
            }
            Some((key, kind, page, cb["message"]["message_id"].as_i64()?))
        });
        let mut ack = json!({"callback_query_id":cb["id"]});
        if let Some((key, _, _, _)) = action
            && !self.db.cache.allow(self.sessions[&key].user)
        {
            ack["text"] = json!(LIMITED);
            self.api.call("answerCallbackQuery", ack)?;
            return Ok(());
        }
        if action.is_none() {
            ack["text"] = json!(EXPIRED)
        }
        self.api.call("answerCallbackQuery", ack)?;
        if let Some((key, kind, page, msg)) = action {
            self.results(key, kind, page, Some(msg))?;
        }
        Ok(())
    }

    fn results(&self, key: i64, kind: usize, page: usize, msg: Option<i64>) -> Result<()> {
        let session = &self.sessions[&key];
        let q = &session.query;
        let hits = self.db.search(q, kind, page)?;
        if msg.is_none()
            && let Err(e) = self.db.record_vote(q, session.user, &hits)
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
            text.push_str("\n\n没有匹配的资源。试试其他关键词或分类。")
        }
        for (i, h) in hits.iter().take(PAGE).enumerate() {
            let r = &h.resource;
            text.push_str(&format!(
                "\n\n{}. <a href=\"{}\">{}</a>  ·  {}",
                page * PAGE + i + 1,
                r.url,
                escape(&short(&r.title, 64)),
                r.kind
            ));
            if !r.description.is_empty() {
                text.push_str(&format!("\n{}", escape(&short(&r.description, 90))))
            }
        }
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
        let mut data = json!({
            "chat_id": session.chat,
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
        self.api.call(method, data)?;
        Ok(())
    }

    fn inline(&self, inline: &Value) -> Result<()> {
        let q = inline["query"].as_str().unwrap_or("").trim();
        if inline["from"]["id"]
            .as_i64()
            .is_none_or(|user| !self.db.cache.allow(user))
            || q.chars().count() > 100
            || q.split_whitespace().count() > 10
        {
            self.api.call(
                "answerInlineQuery",
                json!({"inline_query_id":inline["id"],
                "results":[],"cache_time":0,"is_personal":true}),
            )?;
            return Ok(());
        }
        let page = inline["offset"]
            .as_str()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(0);
        ensure!(page <= 10000, "invalid offset");
        let hits = self.db.search(q, 0, page)?;
        let next = if hits.len() > PAGE && page < 10000 {
            (page + 1).to_string()
        } else {
            String::new()
        };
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
        self.api.call("answerInlineQuery", reply)?;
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
