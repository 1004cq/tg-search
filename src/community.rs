use crate::catalog::{Catalog, Hit, Resource, normalize_url};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};

pub async fn audit(conn: &mut PgConnection, user: i64, action: &str, target: &str) -> Result<()> {
    sqlx::query("INSERT INTO audit(actor,action,target) VALUES($1,$2,$3)")
        .bind(user)
        .bind(action)
        .bind(target)
        .execute(conn)
        .await?;
    Ok(())
}

pub(crate) enum ForwardResult {
    Added,
    Pending,
    Skipped,
    Full,
}

async fn submission_available(conn: &mut PgConnection, user: i64) -> Result<bool> {
    // Serialize the shared submission, forward and report quota per Telegram user.
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(user)
        .execute(&mut *conn)
        .await?;
    Ok(sqlx::query_scalar(
        "SELECT count(*) < 10 FROM moderation WHERE actor=$1 AND created>now()-interval '1 day'",
    )
    .bind(user)
    .fetch_one(conn)
    .await?)
}

async fn can_forward(conn: &mut PgConnection, url: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT NOT EXISTS(SELECT FROM resources WHERE url=$1)
        AND NOT EXISTS(SELECT FROM audit WHERE action='/del' AND target=$1)
        AND NOT EXISTS(SELECT FROM sources WHERE paused AND username=split_part($1,'/',4))",
    )
    .bind(url)
    .fetch_one(conn)
    .await?)
}

async fn insert_forward(conn: &mut PgConnection, user: i64, r: &Resource) -> Result<bool> {
    let result = sqlx::query(
        "INSERT INTO resources(kind,url,title,description)
        VALUES('频道',$1,$2,$3) ON CONFLICT(url) DO NOTHING",
    )
    .bind(&r.url)
    .bind(&r.title)
    .bind(&r.description)
    .execute(&mut *conn)
    .await?;
    if result.rows_affected() == 0 {
        return Ok(false);
    }
    audit(conn, user, "/forward", &r.url).await?;
    Ok(true)
}

impl Catalog {
    pub(crate) async fn forward_channel(
        &self,
        user: i64,
        r: &Resource,
        admin: bool,
        post: Option<&Resource>,
    ) -> Result<(ForwardResult, bool)> {
        if r.gambling() || post.is_some_and(Resource::gambling) {
            return Ok((ForwardResult::Skipped, false));
        }
        let url = Self::checked_url(r)?;
        ensure!(
            r.kind == "频道"
                && url == r.url
                && url
                    .strip_prefix("https://t.me/")
                    .is_some_and(|name| !name.contains('/')),
            "需要公开频道主页"
        );
        let mut tx = self.pool.begin().await?;
        let status = if !can_forward(&mut tx, &url).await? {
            ForwardResult::Skipped
        } else if admin {
            if insert_forward(&mut tx, user, r).await? {
                ForwardResult::Added
            } else {
                ForwardResult::Skipped
            }
        } else {
            if !submission_available(&mut tx, user).await? {
                return Ok((ForwardResult::Full, false));
            }
            let n=sqlx::query("INSERT INTO moderation(actor,action,url,detail) VALUES($1,'/forward',$2,$3) ON CONFLICT DO NOTHING")
                .bind(user).bind(&url).bind(json!(r)).execute(&mut *tx).await?.rows_affected();
            if n > 0 {
                ForwardResult::Pending
            } else {
                ForwardResult::Skipped
            }
        };
        let mut added_post = false;
        if admin && let Some(post) = post {
            let link = Self::checked_url(post)?;
            ensure!(link.starts_with(&format!("{url}/")), "原帖与频道不匹配");
            // Preserve editorial edits, previous removals and paused/hidden channels.
            added_post = sqlx::query(
                "INSERT INTO resources(kind,url,title,description)
                SELECT $1,$2,$3,$4 WHERE EXISTS (
                    SELECT FROM resources WHERE url=$5 AND kind='频道' AND active AND NOT blocked)
                AND NOT EXISTS (SELECT FROM audit WHERE action='/del' AND target=$2)
                AND NOT EXISTS (SELECT FROM sources WHERE username=split_part($5,'/',4) AND paused)
                ON CONFLICT(url) DO NOTHING",
            )
            .bind(&post.kind)
            .bind(&link)
            .bind(&post.title)
            .bind(&post.description)
            .bind(&url)
            .execute(&mut *tx)
            .await?
            .rows_affected()
                > 0;
            if added_post {
                audit(&mut tx, user, "/forward-post", &link).await?;
            }
        }
        tx.commit().await?;
        Ok((status, added_post))
    }

    pub async fn source(
        &self,
        chat: i64,
        name: Option<&str>,
        title: &str,
        post: Option<(i64, Option<Resource>)>,
        members: i64,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let name = name.map(str::to_ascii_lowercase);
        let previous: Option<(Option<String>, bool)> =
            sqlx::query_as("SELECT username,paused FROM sources WHERE chat_id=$1 FOR UPDATE")
                .bind(chat)
                .fetch_optional(&mut *tx)
                .await?;
        sqlx::query("INSERT INTO sources(chat_id,username,title,checked,members) VALUES($1,$2,$3,now(),greatest(0,$4::bigint))
            ON CONFLICT(chat_id) DO UPDATE SET username=$2,title=$3,checked=now(),failures=0,
            members=CASE WHEN $4>=0 THEN $4 ELSE sources.members END")
            .bind(chat).bind(&name).bind(title).bind(members).execute(&mut *tx).await?;
        let paused = previous.as_ref().is_some_and(|(_, paused)| *paused);
        if name.is_none() {
            sqlx::query("UPDATE resources SET active=false WHERE chat_id=$1 AND active")
                .bind(chat)
                .execute(&mut *tx)
                .await?;
        } else if let Some(username) = &name {
            let base = normalize_url(&format!("@{username}"))?;
            if previous.as_ref().and_then(|v| v.0.as_ref()) != Some(username) {
                sqlx::query("UPDATE resources SET url=$1 || '/' || post_id::text,active=NOT blocked WHERE chat_id=$2")
                    .bind(base).bind(chat).execute(&mut *tx).await?;
            }
            if !paused && let Some((id, resource)) = post {
                if let Some(r) = resource {
                    Self::save(&mut tx, &r).await?;
                    let n=sqlx::query("UPDATE resources SET chat_id=$1,post_id=$2 WHERE url=$3 AND chat_id IS NULL")
                        .bind(chat).bind(id).bind(normalize_url(&r.url)?).execute(&mut *tx).await?;
                    if n.rows_affected() == 0 {
                        let owner: i64 =
                            sqlx::query_scalar("SELECT chat_id FROM resources WHERE url=$1")
                                .bind(normalize_url(&r.url)?)
                                .fetch_one(&mut *tx)
                                .await?;
                        ensure!(owner == chat, "频道链接归属冲突");
                    }
                } else {
                    sqlx::query("DELETE FROM resources WHERE chat_id=$1 AND post_id=$2")
                        .bind(chat)
                        .bind(id)
                        .execute(&mut *tx)
                        .await?;
                }
            }
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn record_vote(&self, q: &str, user: i64, hits: &[Hit]) -> Result<()> {
        if q.is_empty() || crate::gambling::matches([q]) {
            return Ok(());
        }
        sqlx::query("INSERT INTO history(user_id,term) SELECT user_id,$2 FROM history_optin WHERE user_id=$1
            ON CONFLICT(user_id,term) DO UPDATE SET searched=now()").bind(user).bind(q).execute(&self.pool).await?;
        let term = q
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        if term.len() > 60
            || !(2..=24).contains(&term.chars().count())
            || !term.chars().all(|c| c.is_alphabetic() || c == ' ')
            || !hits
                .iter()
                .take(5)
                .any(|h| h.resource.title.to_lowercase().contains(&term))
        {
            return Ok(());
        }
        sqlx::query("INSERT INTO search_votes(term,voter)
            SELECT $1,encode(sha256(convert_to($1 || ':' || (now() AT TIME ZONE 'UTC')::date::text || ':' || $2,'UTF8')),'hex')
            ON CONFLICT DO NOTHING").bind(term).bind(user.to_string()).execute(&self.pool).await?;
        Ok(())
    }
    pub async fn cleanup_votes(&self) -> Result<()> {
        sqlx::raw_sql(
            "DELETE FROM search_votes WHERE voted_at<now()-interval '7 days';
            DELETE FROM sessions WHERE expires<now();
            DELETE FROM history WHERE searched<now()-interval '30 days';
            DELETE FROM opens WHERE opened<now()-interval '7 days';
            DELETE FROM inbox WHERE payload IS NULL AND received<now()-interval '48 hours';",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }
    pub async fn hot(&self, window: &str) -> Result<Vec<String>> {
        let cutoff = match window {
            "hour" => "now()-interval '1 hour'",
            "week" => "now()-interval '7 days'",
            _ => "date_trunc('day',now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'",
        };
        Ok(sqlx::query_scalar::<_, String>(&format!(
            "SELECT term FROM search_votes WHERE voted_at>={cutoff}
            GROUP BY term HAVING max(day) IS NOT NULL AND count(*)>=3 AND EXISTS (
                SELECT 1 FROM search_votes v WHERE v.term=search_votes.term AND v.voted_at>={cutoff}
                GROUP BY day HAVING count(*)>=3)
            ORDER BY count(*) DESC,term LIMIT 30"
        ))
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .filter(|term| !crate::gambling::matches([term.as_str()]))
        .take(10)
        .collect())
    }
    pub async fn suggest(&self, q: &str) -> Result<Vec<String>> {
        if q.trim().chars().count() < 2 {
            return self.hot("").await;
        }
        Ok(sqlx::query_as::<_, (String, String, String)>(
            "SELECT title,description,url FROM resources WHERE active AND
            (lower(title) % lower($1) OR starts_with(lower(title),lower($1)))
            ORDER BY similarity(lower(title),lower($1)) DESC,updated DESC LIMIT 20",
        )
        .bind(q)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .filter(|(t, d, u)| !crate::gambling::matches([t.as_str(), d, u]))
        .take(5)
        .map(|(title, _, _)| title)
        .collect())
    }

    pub async fn command(
        &self,
        user: i64,
        cmd: &str,
        args: &str,
        admin: bool,
        reviewer: bool,
    ) -> Result<Option<String>> {
        let mut tx = self.pool.begin().await?;
        let reply = match cmd {
            "/history" => {
                match args {
                    "on" => {
                        sqlx::query("INSERT INTO history_optin VALUES($1) ON CONFLICT DO NOTHING")
                            .bind(user)
                            .execute(&mut *tx)
                            .await?;
                        "已开启，保留 30 天".into()
                    }
                    "off" | "clear" => {
                        sqlx::query("DELETE FROM history_optin WHERE user_id=$1")
                            .bind(user)
                            .execute(&mut *tx)
                            .await?;
                        "已清空并关闭".into()
                    }
                    _ => {
                        let rows:Vec<String>=sqlx::query_scalar("SELECT term FROM history WHERE user_id=$1 ORDER BY searched DESC LIMIT 10")
                        .bind(user).fetch_all(&mut *tx).await?;
                        if rows.is_empty() {
                            "没有历史。/history on 开启，/history off 清空并关闭".into()
                        } else {
                            rows.join("\n")
                        }
                    }
                }
            }
            "/suggest" => {
                drop(tx);
                let words = self.suggest(args).await?;
                return Ok(Some(if words.is_empty() {
                    "暂无建议".into()
                } else {
                    words.join("\n")
                }));
            }
            "/submit" | "/report" => {
                let (url, detail) = if cmd == "/submit" {
                    let r = Resource::parse(args);
                    (Self::checked_url(&r)?, json!(r))
                } else {
                    let (link, reason) = args.split_once(' ').context("用法 /report 链接 原因")?;
                    (
                        normalize_url(link)?,
                        json!(reason.chars().take(200).collect::<String>()),
                    )
                };
                ensure!(
                    submission_available(&mut tx, user).await?,
                    "每天最多 10 次提交或举报"
                );
                sqlx::query("INSERT INTO moderation(actor,action,url,detail) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING")
                    .bind(user).bind(cmd).bind(url).bind(detail).execute(&mut *tx).await?;
                "已进入审核队列，重复提交会合并".into()
            }
            "/review" if reviewer => {
                let rows=sqlx::query("SELECT id,action,url,detail FROM moderation WHERE state='pending' ORDER BY id LIMIT 5").fetch_all(&mut *tx).await?;
                let mut text = "待审核 · /approve 编号 或 /reject 编号".to_string();
                for row in rows {
                    text.push_str(&format!(
                        "\n#{} {} {}\n{}",
                        row.get::<i64, _>("id"),
                        row.get::<String, _>("action"),
                        row.get::<String, _>("url"),
                        row.get::<Value, _>("detail")
                            .to_string()
                            .chars()
                            .take(200)
                            .collect::<String>()
                    ))
                }
                text
            }
            "/approve" | "/reject" if reviewer => {
                let id = args.parse::<i64>().context("请输入审核编号")?;
                let row=sqlx::query("UPDATE moderation SET reviewer=$1,state=$2 WHERE id=$3 AND state='pending' AND actor<>$1 RETURNING action,url,detail")
                    .bind(user).bind(cmd).bind(id).fetch_optional(&mut *tx).await?.context("不存在、已处理或不可自审")?;
                let url = row.get::<String, _>("url");
                if cmd == "/approve" {
                    let action = row.get::<String, _>("action");
                    if action == "/forward" {
                        let r: Resource = serde_json::from_value(row.get("detail"))?;
                        ensure!(
                            Self::checked_url(&r)? == url && r.url == url,
                            "频道记录无效"
                        );
                        if !can_forward(&mut tx, &url).await?
                            || !insert_forward(&mut tx, user, &r).await?
                        {
                            audit(&mut tx, user, cmd, &format!("{id} {url} skipped")).await?;
                            tx.commit().await?;
                            return Ok(Some("该频道已收录或受限，本次未写入。".into()));
                        }
                    } else if action == "/submit" {
                        let r: Resource = serde_json::from_value(row.get("detail"))?;
                        Self::save(&mut tx, &r).await?;
                    } else {
                        sqlx::query("UPDATE resources SET active=false,blocked=true WHERE url=$1")
                            .bind(&url)
                            .execute(&mut *tx)
                            .await?;
                    }
                }
                audit(&mut tx, user, cmd, &format!("{id} {url}")).await?;
                "已处理".into()
            }
            "/add" if admin => {
                let r = Resource::parse(args);
                Self::save(&mut tx, &r).await?;
                sqlx::query(
                    "UPDATE resources SET active=true,blocked=false WHERE url=$1 AND NOT active",
                )
                .bind(Self::checked_url(&r)?)
                .execute(&mut *tx)
                .await?;
                audit(&mut tx, user, cmd, &r.url).await?;
                "✅ 已收录或更新".into()
            }
            "/del" if admin => {
                let url = normalize_url(args)?;
                let deleted = sqlx::query("DELETE FROM resources WHERE url=$1")
                    .bind(&url)
                    .execute(&mut *tx)
                    .await?;
                audit(&mut tx, user, cmd, &url).await?;
                if deleted.rows_affected() > 0 {
                    "已删除".into()
                } else {
                    "未找到该链接".into()
                }
            }
            "/score" if admin => {
                let (link, n) = args.split_once(' ').context("用法 /score 链接 0–100")?;
                let n = n.parse::<i32>()?;
                ensure!((0..=100).contains(&n), "评分范围 0–100");
                let row = sqlx::query("UPDATE resources SET quality=$1 WHERE url=$2")
                    .bind(n)
                    .bind(normalize_url(link)?)
                    .execute(&mut *tx)
                    .await?;
                ensure!(row.rows_affected() == 1, "未找到资源");
                audit(&mut tx, user, cmd, args).await?;
                "评分已更新".into()
            }
            "/pause" | "/resume" if admin => {
                let id = args.parse::<i64>()?;
                let row = sqlx::query("UPDATE sources SET paused=$1 WHERE chat_id=$2")
                    .bind(cmd == "/pause")
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                ensure!(row.rows_affected() > 0, "频道未登记");
                audit(&mut tx, user, cmd, args).await?;
                "采集状态已更新".into()
            }
            "/reload" if admin => {
                drop(tx);
                self.reload().await?;
                audit(
                    &mut *self.pool.acquire().await?,
                    user,
                    cmd,
                    "search-settings",
                )
                .await?;
                return Ok(Some("已重新加载搜索配置".into()));
            }
            "/add" | "/del" | "/score" | "/review" | "/approve" | "/reject" | "/reload"
            | "/pause" | "/resume" => "权限不足".into(),
            _ => return Ok(None),
        };
        tx.commit().await?;
        Ok(Some(reply))
    }
}
