use crate::catalog::Hit;
use crate::metrics::Metrics;
use anyhow::{Context, Result, ensure};
use redis::{AsyncCommands, RedisResult, aio::MultiplexedConnection as Connection};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    env,
    sync::{Arc, Mutex, atomic::Ordering::Relaxed},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub fn digest(s: &str) -> String {
    format!("{:x}", Sha256::digest(s.as_bytes()))
}

#[derive(Default)]
struct Window {
    minute: u64,
    counts: HashMap<i64, u32>,
}

struct Link {
    conn: Option<Connection>,
    retry: Instant,
}

pub struct Cache {
    client: Option<redis::Client>,
    link: tokio::sync::Mutex<Link>,
    local: Mutex<Window>,
    limit: u32,
    ttl: u64,
    pub metrics: Arc<Metrics>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            client: None,
            link: tokio::sync::Mutex::new(Link {
                conn: None,
                retry: Instant::now(),
            }),
            local: Mutex::default(),
            limit: 30,
            ttl: 60,
            metrics: Arc::default(),
        }
    }
}

impl Cache {
    pub fn from_env() -> Result<Self> {
        let url = env::var("REDIS_URL").unwrap_or_default();
        let limit = env::var("SEARCHES_PER_MINUTE")
            .unwrap_or_else(|_| "30".into())
            .parse()
            .context("SEARCHES_PER_MINUTE 无效")?;
        let ttl = env::var("CACHE_TTL_SECONDS")
            .unwrap_or_else(|_| "60".into())
            .parse()
            .context("CACHE_TTL_SECONDS 无效")?;
        Self::new(&url, limit, ttl)
    }

    pub fn new(url: &str, limit: u32, ttl: u64) -> Result<Self> {
        ensure!(limit > 0 && ttl <= 3600, "限额须为正数，缓存秒数为 0–3600");
        let client = if url.is_empty() {
            None
        } else {
            Some(redis::Client::open(url).map_err(|_| anyhow::anyhow!("REDIS_URL 无效"))?)
        };
        Ok(Self {
            client,
            limit,
            ttl,
            ..Default::default()
        })
    }

    // Bound blocking time and avoid retrying a failed connection on every update.
    async fn run<T, F: Future<Output = RedisResult<T>>>(
        &self,
        op: impl FnOnce(Connection) -> F,
    ) -> Option<T> {
        let client = self.client.as_ref()?;
        let result = tokio::time::timeout(Duration::from_millis(250), async {
            let mut link = self.link.lock().await;
            if Instant::now() < link.retry {
                return Ok(None);
            }
            if link.conn.is_none() {
                link.conn = Some(client.get_multiplexed_async_connection().await?);
            }
            let conn = link.conn.as_ref().unwrap().clone();
            drop(link);
            op(conn).await.map(Some)
        })
        .await;
        if let Ok(Ok(data)) = result {
            return data;
        }
        let mut link = self.link.lock().await;
        link.conn = None;
        link.retry = Instant::now() + Duration::from_secs(3);
        self.metrics.redis_errors.fetch_add(1, Relaxed);
        None
    }
    pub fn enabled(&self) -> bool {
        self.client.is_some() && self.ttl > 0
    }

    pub async fn get(&self, key: &str) -> Option<Vec<Hit>> {
        let text = self
            .run(|mut conn| async move { conn.get::<_, Option<String>>(key).await })
            .await??;
        let hits: Vec<Hit> = serde_json::from_str(&text).ok()?;
        hits.iter().all(Hit::valid).then_some(hits)
    }
    pub async fn set(&self, key: &str, hits: &[Hit]) {
        if let Ok(body) = serde_json::to_string(hits)
            && body.len() <= 256000
        {
            self.run(|mut conn| async move { conn.set_ex::<_, _, ()>(key, body, self.ttl).await })
                .await;
        }
    }
    pub async fn allow(&self, user: i64) -> bool {
        let minute = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            / 60;
        let local = {
            let mut w = self.local.lock().unwrap();
            if w.minute != minute {
                w.minute = minute;
                w.counts.clear();
            }
            let count = w.counts.entry(user).or_default();
            *count = count.saturating_add(1);
            *count <= self.limit
        };
        let allowed = local
            && self
                .run(|mut c| async move {
                    let script = redis::Script::new(
                        "local n = redis.call('INCR',KEYS[1])
                 if n == 1 then redis.call('EXPIRE',KEYS[1],120) end
                 return n",
                    );
                    let key = format!("tg:limit:{minute}:{}", digest(&user.to_string()));
                    script.key(key).invoke_async::<u64>(&mut c).await
                })
                .await
                .is_none_or(|n| n <= u64::from(self.limit));
        if !allowed {
            self.metrics.limited.fetch_add(1, Relaxed);
        }
        allowed
    }
}
