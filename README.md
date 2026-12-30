# tg-search

用 Rust、PostgreSQL、Meilisearch 和 Redis 构建的中文 Telegram 资源搜索机器人。用户在私聊发送关键词，或在群聊使用 `/search Rust 教程`，可以按分类筛选、翻页并打开原始链接。

搜索范围是你维护的资源库。Telegram Bot API 没有全站搜索接口，项目也没有接入 @kuai 的数据。资源来自管理员添加、JSON 导入和已授权公开频道的新帖。参考 [Telegram Bot FAQ](https://core.telegram.org/bots/faq#what-messages-will-my-bot-get)。

## 快速开始

安装 Rust stable、Docker Compose v2 和 OpenSSL，在解压后的项目根目录运行。已有 .env 的工作区跳过初始化密码这一步，沿用原密码。

```bash
umask 077
test -f .env || sed "s/^POSTGRES_PASSWORD=$/POSTGRES_PASSWORD=$(openssl rand -hex 24)/" .env.example > .env
docker compose up -d --wait db
cargo run --locked -- import resources.example.json
cargo run --locked -- search 机器人
```

最后一条应返回 Telegram Bot News。以上步骤无需 Telegram Token。上面的命令只启动 PostgreSQL，端口绑定到 127.0.0.1，数据保存在 pgdata 卷。修改 .env 不会改变既有数据库的密码。

1. 在 [@BotFather](https://t.me/BotFather) 运行 `/newbot`，将 Token 填入本地 .env 的 `BOT_TOKEN`，不要提交或公开它。
2. 执行 `cargo run --locked -- run`。私聊机器人发送 `/start`、`机器人` 或 `/browse`。
3. 发送 `/id` 获取自己的数字 ID，写到 `ADMIN_IDS` 后重启机器人。多个 ID 用英文逗号分隔。留空时关闭管理功能。
4. 如需内联搜索，在 BotFather 用 `/setinline` 开启，随后在任意聊天输入 `@你的机器人用户名 关键词`，点击结果即可分享。

机器人采用长轮询，无需公网入站端口。一个 Token 同时只运行一个轮询实例。若此前设置过 webhook，请先在原部署中停用它。发布构建可用 `cargo build --release --locked`，从项目根目录执行 `./target/release/tg-search`。

## 启用 Meilisearch

先完成上面的 PostgreSQL 配置。旧版用户可以直接沿用原来的 .env 和数据库，首次运行新版程序会自动创建 Outbox 并将已有资源加入同步队列。

在 .env 中启用以下两行。使用 `openssl rand -hex 32` 生成独立的密钥，替换示例值。已有密钥时沿用原值。

```dotenv
MEILI_URL=http://127.0.0.1:7700
MEILI_MASTER_KEY=替换为生成的随机密钥
```

```bash
docker compose --profile search up -d --wait db meili
cargo run --locked -- sync
cargo run --locked -- search 开发
cargo run --locked -- run
```

Meilisearch 仅绑定本机端口，数据存储在 meilidata 卷中。应用和容器使用同一个密钥。每个 PostgreSQL 资源库请使用独立的 Meilisearch 实例，程序管理的索引名为 `tg_resources`。连接远程实例时使用 HTTPS。删除或注释 MEILI_URL 即可切回 PostgreSQL 模式。

### 同步与故障恢复

- PostgreSQL 保存资源。触发器在同一事务中写入 search_outbox，失败时一起回滚。同一资源的多次操作合并为最新版本，重复导入相同内容不会刷新时间或触发同步。
- `run` 在后台线程自动同步，每批最多 256 条。收到 Meilisearch 异步任务的成功状态后，才移除该批对应版本的队列记录。同步期间的编辑会保留到下一批。失败会按 1 至 60 秒的间隔指数退避重试。
- `sync` 适合未启动机器人的场景，执行一次配置和增量同步，无需 Bot Token。索引不存在时自动补齐全部资源。`reindex` 重新推送所有现存资源，保留索引和待处理删除任务，不清除外部写入的文档。
- 搜索使用 Meilisearch 返回的 ID 排序，从 PostgreSQL 取回展示内容。队列积压、引擎超时或请求失败时回退 PostgreSQL。浏览最新和纯符号搜索也直接查 PostgreSQL。单库模式下变更仍会入队，按资源 ID 合并。
- [search-settings.json](search-settings.json) 定义中英文分词、同义词、分类过滤和排序。优先考虑匹配词数、拼写、词距、字段和精确度，同分时优先展示更新的内容。修改配置后重新编译并执行 `sync`。回退期间仅按字面子串匹配，排序和结果可能不同。

查看待同步记录数：

```bash
docker compose exec -T db psql -U tg_search -c 'SELECT count(*) FROM search_outbox'
```

## 缓存、限流和热搜

Redis 可选。使用 `openssl rand -hex 32` 生成独立密码，在 .env 中设置以下变量。用已有 .env 时请合并配置，避免重复定义。

```dotenv
REDIS_PASSWORD=替换为随机十六进制密码
REDIS_URL=redis://:${REDIS_PASSWORD}@127.0.0.1:6379/0
CACHE_TTL_SECONDS=60
SEARCHES_PER_MINUTE=30
METRICS_ADDR=127.0.0.1:9108
```

完成 PostgreSQL、Meilisearch 和 Redis 配置后，可用以下命令启动全部服务。单独启用 Redis 时只需运行 `docker compose --profile cache up -d --wait db redis` 再启动应用。

```bash
docker compose --profile cache --profile search up -d --wait
cargo run --locked -- sync
cargo run --locked -- run
```

- **缓存**。Redis 只保存结果 ID，键按数据库版本、搜索引擎、分类、页码和查询摘要区分。资源增删改会在同一事务内切换版本，旧缓存按 TTL 过期。缓存秒数可设为 0–3600，0 表示禁用结果缓存。命中后仍需访问 PostgreSQL。Compose 仅在本机暴露 Redis，使用 128 MB 内存上限和 LRU 淘汰，不持久化。建议每个机器人使用独立 Redis 库。
- **限流**。每位用户每个自然分钟默认 30 次。私聊、群聊、热搜、翻页、分类和内联请求共享计数。Redis 通过原子操作跨进程计数，本地同时维护计数。Redis 未配置或请求失败时使用进程内限流，跳过结果缓存。连接失败后 3 秒再试。多实例降级期间各自计数，重启会重置本地计数。
- **热搜**。发送 `/hot` 查看 UTC 当天前 10 个搜索词，点击按钮即可搜索。仅统计首次发起搜索的请求，不计翻页、分类和内联输入。候选词需出现在首页公开标题中，转小写后仅含文字与空格，长度 2–24 字且最多 60 字节。同一用户同一词每天只计一次，至少 3 位用户搜索后上榜。PostgreSQL 保存候选词、日期和按日期及词区分的用户 ID 摘要。摘要是假名化数据，数据库仍需限制访问。机器人启动后每小时清理过期记录。

## 性能监控

管理员私聊发送 `/metrics` 可查看本进程的搜索次数、平均耗时、失败率、缓存命中、限流和后端错误。配置 METRICS_ADDR 后，`run` 还会在本地回环地址提供 Prometheus 端点。未配置时不开 HTTP 端口。

```bash
curl -fsS http://127.0.0.1:9108/metrics
```

搜索计时包括缓存、搜索引擎和数据库查询，不含 Telegram 网络往返。Meilisearch 失败但 PostgreSQL 回退成功时仅增加引擎错误计数。指标不包含用户或查询标签。可用以下 PromQL 查看最近五分钟的延迟和失败率。

```promql
histogram_quantile(0.95, sum by (le) (rate(tg_search_seconds_bucket[5m])))
100 * sum(increase(tg_search_failures_total[5m])) / clamp_min(sum(increase(tg_searches_total[5m])), 1)
```

## 使用

| 操作 | 用法 |
| --- | --- |
| 私聊搜索 | 直接发文字，最多 100 字、10 个词 |
| 群聊搜索 | `/search 关键词` 或 `/search@你的机器人用户名 关键词`，普通聊天不会被收录 |
| 浏览、热搜和统计 | `/browse`、`/hot`、`/stats` |
| 管理员私聊监控 | `/metrics` |
| 帮助和个人 ID | `/help`、私聊 `/id` |
| 管理员私聊收录 | `/add 频道 @BotNews Telegram Bot News \| 机器人开发和接口更新` |
| 管理员私聊删除 | `/del https://t.me/BotNews` |

每页 5 条。分类和翻页按钮仅对原发起人有效，搜索会话保留在进程内，最长 30 分钟，容量 4096 个，重启后请重新搜索。内联结果按用户返回，Telegram 端缓存时间设为 0。

分类支持群组、频道、视频、音乐、电影、新闻、其他。标题限 1–100 字，简介可省略，最多 1000 字。支持 @用户名、公开频道或群组链接、公开帖子链接。只校验格式，收录前请核对链接归属和可访问性。

### 批量收录

按 resources.example.json 编写 UTF-8 JSON 数组，每项包含 kind、url、title，可选 description。运行 `cargo run --locked -- import 文件名.json`。链接统一为小写用户名的 https://t.me/ 地址，相同链接按文件顺序覆盖旧内容。程序先校验文件，再在同一事务中分批写入，每批最多 512 条。重复链接会触发提前分批。任何一批失败都会回滚整个文件。命令行 `search` 只显示第一页，`stats` 查看总量。

### 自动收录

将机器人加入有权管理的公开频道，把频道的数字 ID（例如 -1001234567890）写入 `CHANNEL_IDS`，多个用英文逗号分隔，重启生效。默认不收录任何频道。仅处理白名单中带公开用户名的频道新增或编辑的帖子。视频和音频分别归入视频和音乐，其余归入其他。只保存标题、文本摘要和链接，不下载媒体。

没有历史回填。频道删除帖子、改名或转私密时，原链接可能失效，需要管理员手动清理。请只收录适合向所有用户公开的内容。

## 旧版升级

首次启动时程序会在现有资源表上创建汉字对索引，并将原有的逐行同步触发器切换为按语句处理。已排队的索引任务会保留，无需全量重建 Meilisearch。请使用拥有资源表的数据库账号。普通索引构建会暂时阻塞资源写入，大库建议在低峰期执行。可先运行 `cargo run --locked -- stats` 完成迁移，再启动机器人。

## 数据库与测试

可直接设置 `DATABASE_URL` 连接已有 PostgreSQL，跳过 Compose。当前数据库连接使用 NoTls，仅用于本地或受保护的隧道。首次启动应用会执行 schema.sql，需要建表和安装 pg_trgm 的权限，或由 DBA 预装扩展。

PostgreSQL 模式在标题、简介和链接路径中匹配全部关键词，忽略大小写，优先展示标题完全匹配、前缀匹配，再按更新时间倒序。长度为两个汉字（U+4E00–U+9FFF）的关键词使用相邻汉字对 GIN 索引，例如「教程」能命中「开发教程」。其他词沿用字面子串查询，较长的词可使用 pg_trgm 索引。单字及部分短词仍可能扫描全表。Telegram 更新仍串行处理，索引同步在独立线程运行，适合小规模部署，尚未做高并发压测。

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

集成测试使用真实 PostgreSQL 和模拟 Telegram API。以下命令适用于上面的本地 Compose 配置，测试库只需创建一次。测试会创建独立 schema，成功后清理。

```bash
docker compose exec -T db createdb -U tg_search tg_search_test
export TEST_DATABASE_URL="postgresql://tg_search:$(sed -n 's/^POSTGRES_PASSWORD=//p' .env)@127.0.0.1:5432/tg_search_test"
cargo test --locked postgres_and_bot -- --ignored
# 已启用 Meilisearch 时，使用临时索引验证同义词、更新、删除、重建和回退
cargo test --locked meili_sync_and_fallback -- --ignored
# 仅需 PostgreSQL 即可验证热搜和本地限流
cargo test --locked hot_and_limits -- --ignored
# 配置并启动 Redis 后验证跨连接限流、缓存和故障降级
cargo test --locked redis_cache_and_limits -- --ignored
# 同时启用全部服务后执行完整测试
cargo test --locked -- --include-ignored --test-threads=1
```

### 本地性能对比

配置好上面的 TEST_DATABASE_URL 后运行以下命令。测试在独立的临时 schema 中生成 5 万条资源，并输出首次导入、重复导入 2,000 条的耗时，以及双字词、三字词、最新浏览的查询延迟。每项查询预热 5 次，再取 50 次样本的中位数和 P95，单位为微秒。配置 REDIS_URL 后额外检查缓存命中。测试不包含 Telegram 网络往返或 Meilisearch 查询。

```bash
cargo test --locked compare_search_paths -- --ignored --nocapture
```
