use super::{Api, Bot, LIMITED, Resource, channel_post, short};
use crate::{catalog::normalize_url, community::ForwardResult};
use anyhow::Result;
use serde_json::{Value, json};

const LIMIT: usize = 10;

// Only keep a public channel username. Never follow URLs supplied by users.
fn username(link: &str) -> Option<String> {
    let link = link.trim().to_ascii_lowercase();
    let path = if let Some(name) = link.strip_prefix('@') {
        name
    } else {
        let path = link
            .strip_prefix("https://")
            .or_else(|| link.strip_prefix("http://"))
            .unwrap_or(&link)
            .strip_prefix("t.me/")?
            .split(['?', '#'])
            .next()?;
        path.strip_prefix("s/").unwrap_or(path)
    };
    let url = normalize_url(&format!("@{path}")).ok()?;
    let name = url.strip_prefix("https://t.me/")?.split('/').next()?;
    (!matches!(
        name,
        "joinchat"
            | "share"
            | "proxy"
            | "login"
            | "addstickers"
            | "addlist"
            | "socks"
            | "boost"
            | "invoice"
            | "giftcode"
    ))
    .then(|| name.to_owned())
}

// Bot API entity offsets count UTF-16 code units, including both halves of emoji.
fn entity_link(entity: &Value, text: &[u16]) -> Option<String> {
    match entity["type"].as_str()? {
        "text_link" => username(entity["url"].as_str()?),
        "url" | "mention" => {
            let start = usize::try_from(entity["offset"].as_u64()?).ok()?;
            let len = usize::try_from(entity["length"].as_u64()?).ok()?;
            username(&String::from_utf16(text.get(start..start.checked_add(len)?)?).ok()?)
        }
        _ => None,
    }
}

fn candidates(m: &Value) -> Vec<(String, Option<i64>)> {
    let origin = &m["forward_origin"];
    if origin["type"] == "channel" || m["forward_from_chat"]["type"] == "channel" {
        let channel = if origin["type"] == "channel" {
            &origin["chat"]
        } else {
            &m["forward_from_chat"]
        };
        // Do not expand unrelated links in an original channel post.
        return match (channel["username"].as_str(), channel["id"].as_i64()) {
            (Some(name), Some(id)) if let Some(name) = username(&format!("@{name}")) => {
                vec![(name, Some(id))]
            }
            _ => vec![],
        };
    }
    let mut links = vec![];
    for (field, entities) in [("text", "entities"), ("caption", "caption_entities")] {
        let text: Vec<_> = m[field]
            .as_str()
            .unwrap_or_default()
            .encode_utf16()
            .collect();
        for entity in m[entities].as_array().into_iter().flatten() {
            if let Some(name) = entity_link(entity, &text)
                && !links.iter().any(|(n, _)| n == &name)
            {
                links.push((name, None));
                if links.len() > LIMIT {
                    return links;
                }
            }
        }
    }
    links
}

impl<A: Api> Bot<A> {
    pub(super) async fn forward(&self, chat: i64, user: i64, message: &Value) -> Result<()> {
        if super::gambling_message(message) {
            return self.send(chat, "已过滤赌博相关内容，未收录。").await;
        }
        let links = candidates(message);
        if links.is_empty() {
            return self.send(chat, "没有识别到公开频道。请保留来源转发频道原帖，或用 /submit 频道 @用户名 标题 投稿。").await;
        }
        let mut replies = vec![];
        for (name, id) in links {
            if replies.len() == LIMIT {
                replies.push("每条消息只处理前 10 个不同链接，其余请另发。".into());
                break;
            }
            if !self.db.cache.allow(user).await {
                replies.push(LIMITED.into());
                break;
            }
            let data = match self
                .api
                .call("getChat", json!({"chat_id":format!("@{name}")}))
                .await
            {
                Ok(value) => value,
                Err(e) if e.is::<crate::inbox::Retry>() || e.is::<reqwest::Error>() => {
                    return Err(e);
                }
                Err(_) => {
                    replies.push(format!("无法核验 @{name}，已跳过"));
                    continue;
                }
            };
            let valid = data["type"] == "channel"
                && data["id"]
                    .as_i64()
                    .is_some_and(|actual| id.is_none_or(|expected| actual == expected))
                && data["username"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&name));
            if !valid {
                replies.push(format!("未匹配公开频道 @{name}，已跳过"));
                continue;
            }
            if crate::gambling::matches([
                name.as_str(),
                data["title"].as_str().unwrap_or_default(),
                data["description"].as_str().unwrap_or_default(),
            ]) {
                replies.push("已过滤赌博相关频道，未收录。".into());
                continue;
            }
            let resource = Resource {
                url: format!("https://t.me/{name}"),
                kind: "频道".into(),
                title: short(
                    data["title"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or(&name),
                    90,
                ),
                description: short(data["description"].as_str().unwrap_or_default(), 950),
            };
            let admin = self.admins.contains(&user);
            // Only Telegram's channel origin supplies a trustworthy public post ID.
            let post = if admin && id.is_some() && message["has_protected_content"] != true {
                let mid = message["forward_origin"]["message_id"]
                    .as_i64()
                    .or_else(|| message["forward_from_message_id"].as_i64());
                mid.filter(|n| (1..=i64::from(i32::MAX)).contains(n))
                    .and_then(|mid| {
                        let mut original = message.clone();
                        original["chat"] = data;
                        original["message_id"] = json!(mid);
                        channel_post(&original)
                    })
            } else {
                None
            };
            let (result, added_post) = self
                .db
                .forward_channel(user, &resource, admin, post.as_ref())
                .await?;
            let status = match result {
                ForwardResult::Added if added_post => "✅ 已收录频道和原帖",
                ForwardResult::Added => "✅ 已收录",
                ForwardResult::Pending => "📨 已提交审核",
                ForwardResult::Skipped if added_post => "✅ 已收录新原帖",
                ForwardResult::Skipped => "已收录、待审或受限，跳过",
                ForwardResult::Full => {
                    replies.push("24 小时内最多投稿或举报 10 条，剩余频道未提交。".into());
                    break;
                }
            };
            replies.push(format!("{status} · {} @{name}", resource.title));
        }
        self.send(chat, &replies.join("\n")).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caption_links_use_utf16_and_deduplicate() {
        let message = json!({"caption":"📢 @NewsClub 频道",
        "caption_entities":[
            {"type":"mention","offset":3,"length":9},
            {"type":"text_link","url":"https://t.me/s/newsclub/32?single"},
            {"type":"text_link","url":"http://t.me/OtherLink/9"},
            {"type":"url","offset":1,"length":500},
            {"type":"text_link","url":"https://t.me.evil.org/spoof"},
            {"type":"text_link","url":"https://t.me/+invitelink"},
            {"type":"text_link","url":"https://t.me/c/123/3"}
        ]});
        assert_eq!(
            candidates(&message),
            [("newsclub".into(), None), ("otherlink".into(), None)]
        );
    }

    #[test]
    fn only_origin_of_a_channel_post_is_used() {
        let mut message = json!({"forward_origin":{"type":"channel","chat":{"id":-42,"username":"ChannelOne"}},
            "entities":[{"type":"text_link","url":"https://t.me/OtherChannel"}]});
        assert_eq!(candidates(&message), [("channelone".into(), Some(-42))]);
        message["forward_origin"]["chat"]["username"] = Value::Null;
        assert!(candidates(&message).is_empty());
    }
}
