# tg-search

用 Rust 编写的 Telegram 公开资源搜索机器人。PostgreSQL 17 保存资源、审核记录、搜索会话和任务队列。Meilisearch 提供中文分词、容错和同义词搜索，Redis 提供结果缓存与共享限流。后两个服务均可选。

只能搜索已收录的公开资源。机器人通过 Bot API 长轮询接收更新，不读取私人聊天记录，也无法搜索 Telegram 全站或自行拉取旧帖。

## Ubuntu 24.04 VPS 首次部署

适用于支持 Docker 的新服务器，按 2 核、4 GB 内存配置。在 SSH 终端下载并检查[部署脚本](ops/deploy-tg-search.sh)，然后运行。请准备好 @BotFather 提供的 Token，并确保同一个机器人没有其他轮询进程或 Webhook。

```bash
curl -fsSLo deploy-tg-search.sh https://raw.githubusercontent.com/1004cq/tg-search/main/ops/deploy-tg-search.sh
cat deploy-tg-search.sh
sudo bash deploy-tg-search.sh
```

脚本在 `/opt/tg-search` 安装固定版本 [350cbc5](https://github.com/1004cq/tg-search/commit/350cbc5bdb3193870796d07ceb0fcf5878971dd6)，按需安装 Docker，创建独立密码和 Meilisearch 读写密钥，运行迁移并启动 PostgreSQL、Meilisearch、Redis、机器人和每日备份。已有 Docker 时需安装 Buildx 和 Compose v2.24.4 或更高版本。脚本关闭宿主机端口映射，机器人使用长轮询。

按提示输入 Token，私聊机器人发送 `/id`，把自己的数字 ID 填回终端。首次启动资源库为空，可在私聊中发送 `/add 频道 @telegram Telegram 官方频道`，再搜索 `Telegram`。查看状态和日志可执行以下命令。

```bash
sudo docker compose --project-directory /opt/tg-search ps
sudo docker compose --project-directory /opt/tg-search logs --tail 50 bot
```

妥善保存 `/opt/tg-search/.env` 和 `/opt/tg-search/backups/` 的异地副本。定期检查剩余磁盘空间。重新运行脚本会沿用原密钥和固定版本，升级请参照下方维护说明。

## 本地启动

使用稳定版 Rust、Docker Compose v2 和 OpenSSL。首次创建数据库前生成密码，已有部署请保留原密码。

```bash
umask 077
test -f .env || sed "s/^POSTGRES_PASSWORD=$/POSTGRES_PASSWORD=$(openssl rand -hex 24)/" .env.example > .env
docker compose up -d --wait db
cargo build --locked
target/debug/tg-search migrate
target/debug/tg-search import resources.example.json
target/debug/tg-search search 机器人开发
target/debug/tg-search stats
```

在 @BotFather 创建机器人，将令牌写入本机 `.env` 的 `BOT_TOKEN`。执行 `target/debug/tg-search run`。私聊发送 `/id`，将返回的数字写入 `ADMIN_IDS` 后重启。多个 ID 用英文逗号隔开。每个 Token 只运行一个轮询实例，启用长轮询前先解除已有 Webhook。内联搜索需在 @BotFather 用 `/setinline` 开启。

也可全部用容器启动。仅 PostgreSQL 时执行 `docker compose --profile app up -d --build`。下文命令中的 `target/debug/tg-search` 可以替换为 `docker compose --profile app run --rm bot`，访问本地文件时还需以只读方式挂载对应文件。

## 搜索与收录

| 场景 | 操作 |
| --- | --- |
| 私聊、群聊、内联 | 私聊直接发送关键词，群聊发送 `/search Rust 教程`，内联输入 `@机器人用户名 Rust` |
| 发现资源 | `/browse` 浏览最新，`/suggest 关键词` 查看建议，`/hot` 查看 UTC 当日热搜，`/hot hour` 和 `/hot week` 查看近一小时和七天 |
| 个人历史 | 私聊 `/history on` 开启，`/history` 查看最近十个词，`/history off` 清空并关闭 |
| 用户投稿与举报 | 私聊 `/submit 频道 @BotNews Telegram Bot News \| 机器人开发` 或 `/report @BotNews 链接失效`。标题与简介之间用英文竖线。两项合计每人 24 小时最多 10 条 |
| 审核员 | `REVIEWER_IDS` 指定审核员。私聊 `/review`、`/approve 编号`、`/reject 编号`。禁止自审。举报通过后隐藏资源 |
| 管理员 | 具备审核权限，另可私聊 `/add 分类 链接 标题`、`/del 链接`、`/score 链接 0至100之间的整数`、`/pause 频道ID`、`/resume 频道ID`、`/reload`、`/metrics` |

支持群组、频道、视频、音乐、电影、新闻、图片、文件和其他。只接受公开用户名或帖子链接。批量导入格式见 [resources.example.json](resources.example.json)，同一规范化链接更新原记录，任意一行不合法则整批回滚。

### 关键词搜索

私聊发送关键词（例如「月球」），群聊发送 `/search 月球`。在「全部」页，机器人按相关频道、视频和其他内容分区，尽量在首页展示每类命中。点标题打开原帖，点旁边的 @用户名进入来源主页。视频有时长时会显示在标题前。下方按钮可单独筛选「频道」或「视频」并翻页。

当关键词只命中帖子时，机器人会查找已收录且可见的来源频道。完整频道名只命中频道主页时，还会通过公开用户名查找该频道已收录的帖子。搜索依据频道名、标题、正文、媒体说明、可用的文件名和公开链接，不识别视频画面或语音，也不会在搜索时抓取 Telegram 全站。

### 转发收录

在 Telegram 长按原帖，选择「转发」并发送到机器人的私聊。请保留原始来源。机器人通过 getChat 核对频道 ID 和公开用户名，保存频道主页、名称和简介。支持没有文字的照片或视频。转发的正文不会当作命令执行，群聊内转发也不会触发收录。

- **频道原帖**由管理员私聊转发时，同时收录经核验的公开频道和这条原帖。已收录同一频道后仍可继续转发其他帖子。只保存标题、说明、媒体类型和原帖链接，不下载媒体。普通用户仅提交频道主页供审核。私密频道、缺少可用来源或无法核验的频道会被跳过。
- **其他来源转发的搜索列表**会解析 Telegram 标记的蓝色链接、网址和 @用户名，最多核验 10 个不同的候选。帖子链接会归到频道主页。截图本身、私人邀请和没有链接的纯标题无法识别。
- **权限**由 ADMIN_IDS 确定。管理员转发直接收录，其他人转发按频道进入 /review 审核队列，与投稿和举报共享每人 24 小时 10 条额度。每个核验请求占一次每分钟限流额度。不会覆盖已有记录或恢复已删除的链接。
- **自动采集更多帖子**可启用[定时采集器](ops/collector/README.md)。在其 config.json 中设置 `"forwarded_seeds": true` 可自动加入通过收录的频道。若只采集转发收录的频道，可同时设置 `"seeds": []` 和 `"depth": 0`。单条原帖的转发收录无需启动采集器。

### 已授权频道

1. 将机器人加入有权收录的公开频道，在 `CHANNEL_IDS` 写入数字聊天 ID（通常为 `-100…`），重启。机器人会登记公开用户名，接收新帖和编辑，记录文本、媒体类型及可用的文件名，不下载附件。
2. 使用 Telegram Desktop 导出单个公开频道的 JSON，用 `target/debug/tg-search import-history /path/to/result.json` 补录。导出中的频道 ID 必须和白名单及已登记的公开来源相符。已暂停的来源无法导入。已有帖子会跳过，服务事件也会跳过。请将导出文件放在仓库外。
3. 以频道 ID 和帖子 ID 跟踪帖子，频道改名会更新链接，失去公开用户名时隐藏帖子。暂停只停止新帖与编辑采集。每小时刷新白名单频道信息，另轮查最多 20 个群组或频道主页，每个主页至少间隔一天。连续三次查无该主页后进入人工审核。Bot API 无法可靠获知单帖删除，请用举报或管理命令处理。

### 定时采集公开频道预览

可选的[公开预览采集器](ops/collector/README.md)在宿主机上运行，默认关闭。它从配置的种子频道或本地导航页快照开始，按层发现公开频道，生成 JSON 并通过已有 Rust 导入命令增量更新。无需登录个人账号。公开预览可能缺失或被限流，仅覆盖最近的可见帖子。

```bash
cd /opt/tg-search
test -f ops/collector/config.json || cp ops/collector/config.example.json ops/collector/config.json
# 修改种子和发现深度后，先检查输出
python3 ops/collector/collect.py
# 确认后手动导入一次，或按采集器说明启用 systemd 定时任务
python3 ops/collector/collect.py --apply
```

旧版服务器可同时复制采集器目录和 `src/gambling.json` 运行基础采集。要支持私聊转发和转发种子，请同时更新机器人代码并重建 bot 镜像。

### 用 Telegram 小号同步历史和新帖

可选的 [MTProto 采集器](ops/collector/USERBOT.md)可轮流补录已加入频道的可见历史，监听新帖和编辑，并在重启后继续。公开频道的内容通过现有导入命令进入搜索。新安装时私密频道仅在本机归档，不进入公开搜索。无需自动加群，不下载附件。

确认有权收录后，在服务器 `/opt/tg-search` 目录执行 `sudo bash ops/collector/userbot.sh setup`。在终端登录小号后，服务会自动启动并同步全部符合条件的频道，无需填写频道 ID。旧安装保留原有范围，可按[升级说明](ops/collector/USERBOT.md#旧版切换到全部频道)切换。请保护好会话和本地归档。

### 赌博内容过滤

默认启用。网页采集、小号、频道消息、转发、投稿、管理员添加和批量导入共用 [过滤规则](src/gambling.json)。高置信度词直接匹配，棋牌、彩票等通用词需要同时出现充值、下注等推广信号。识别常见简繁体、全角字母和插入符号。部分反诈、戒赌和案件报道会保留，出现明确引导开户或下注的文案仍会过滤。规则无法识别仅出现在图片、画面或语音中的广告，可能误判或漏判。

- 采集器在截断正文前检查，命中时跳过该帖。批量导入先校验格式，再跳过匹配的记录以及同批命中频道下的帖子。格式错误仍会导致整批回滚。
- 机器人读取旧库时会过滤匹配的结果、分页、搜索建议及热搜，不批量删除历史数据。统计仍包括库中未停用的旧记录。网页采集或小号发现自己收录的帖子改成赌博推广时，会校验旧版本，并将仍匹配的公开资源停用。人工改写和其他来源记录受保护。要恢复误拦记录，请核实内容并通过管理员 `/add` 写入合规版本。
- 修改规则后重建机器人镜像并重启已启用的小号服务，网页采集器下轮生效。使用 Meilisearch 时可执行 `docker compose exec bot tg-search reindex` 让旧索引同步规则。规则文件只含归一化后的简体与小写关键词，前两行繁简映射按位置对应。

## 启用 Meilisearch 和 Redis

分别用 `openssl rand -hex 24` 生成独立的 `MEILI_MASTER_KEY` 和 `REDIS_PASSWORD`。本地二进制按示例取消 `MEILI_URL`、`REDIS_URL` 注释。容器部署则设置 `BOT_MEILI_URL`、`BOT_REDIS_URL`。

```bash
docker compose --profile search --profile cache up -d --wait db meili redis
```

在 Meilisearch 的 `/keys` 接口创建两把仅限 `tg_resources` 的密钥。将拥有 `search` 权限的密钥写入 `MEILI_SEARCH_KEY`。将具有 `indexes.get`、`indexes.create`、`documents.add`、`documents.delete`、`settings.update`、`tasks.get` 权限的密钥写入 `MEILI_WRITE_KEY`。主密钥只供管理服务使用。为兼容旧配置，本地二进制未指定写入密钥时会回退到主密钥，未指定查询密钥时会复用写入密钥。Compose 不向 bot 传递主密钥。

```bash
# 本地二进制执行一次同步，run 会持续同步
target/debug/tg-search sync
# 或启用全套应用容器
docker compose --profile app --profile search --profile cache up -d --build
```

- PostgreSQL 使用 pg_trgm 和相邻汉字对 GIN 索引，多词取交集，扩展繁简体和同义词。单字和高频宽泛查询仍可能扫描大量记录。
- Meilisearch 先召回候选项，再由 PostgreSQL 校验状态并补上待同步资源。请求超时或索引积压超过两分钟时回退到 PostgreSQL。两套引擎的容错与分词效果有差异。设置 `SEARCH_SETTINGS=./search-settings.json` 后可编辑词典、同义词和纠错规则，再用 `/reload` 生效。容器默认挂载该文件。
- 候选重排权重为相关性 40、人工评分 20、近七天打开人数 15、新鲜度 10、频道成员规模 10、已登记来源 5。成员规模只估计覆盖面。仅私聊“打开”按钮可计数，直接点击链接无法跟踪。简介至少 20 字时，按规范化标题和简介指纹合并相同内容。
- 每页 5 条，最多 100 字、10 个词。按用户、聊天和分类保存约 30 分钟的结果 ID 快照，首次最多 100 条，后续翻页按需扩展。会重新检查可见性，删除或隐藏可能使一页不足 5 条。
- 默认每人每分钟 30 次，Redis 不可用时按进程限流。缓存按分类版本失效，默认 60 秒，设置 `CACHE_TTL_SECONDS=0` 关闭缓存。热度和成员数的变化可能延迟一个缓存周期。

## 升级、恢复和运行维护

升级前先备份，在低峰期停旧进程。用数据库所有者执行 `target/debug/tg-search migrate`，已有旧版表会原地升级，大表构建索引与新增生成列可能短时锁表。使用过旧索引时再执行一次 `target/debug/tg-search reindex` 以更新简体搜索字段。SQLx 会校验 [migrations](migrations)，请用新增迁移变更结构。生产环境可预装 pg_trgm、单独执行迁移并给运行账号配置 `AUTO_MIGRATE=false`。远程 PostgreSQL 推荐 `sslmode=verify-full`，私有 CA 另配 `sslrootcert` 可读路径。容器可用 `BOT_DATABASE_URL` 指定连接串。

Tokio 默认 6 个处理任务、数据库连接池 12 个连接。可用 `BOT_WORKERS`（1–64）和 `DB_POOL_SIZE`（3–100）调整。更新先写 PostgreSQL 再推进 Telegram offset，同一聊天有序处理，重复更新按 ID 去重。索引变更与资源同事务写入 Outbox，先提交租约再请求 Meilisearch，确认异步任务成功后再清队列。更新最多尝试 6 次，索引发布最多 8 次。外部调用按至少一次处理，发送成功后若进程中断，重试可能重复回复。

```bash
target/debug/tg-search dead           # 最多 100 条失败更新和索引死信数量
target/debug/tg-search replay 123456  # 排除故障后按 update_id 重新入队
target/debug/tg-search replay index   # 重新投递索引死信
target/debug/tg-search sync           # 处理当前可领取的索引任务
```

成功更新立即清除正文，去重 ID 保留约 48 小时。失败更新保留原始载荷供重放。即使历史默认关闭，短期翻页会话仍包含查询文本和用户 ID。开启的历史保留 30 天。符合条件的公开标题词每天按用户摘要去重，同一天至少 3 人搜索才展示。热搜、打开统计保留约 7 天。每小时清理过期数据。审核和管理操作保留记录，请限制数据库和备份访问。

### 备份与监控

- `docker compose --profile backup up -d backup` 启用每日 pg_dump，保留约 14 天。文件位于 `./backups`，另行安排加密异地存储。下面的恢复演练使用新空库。正式切换前核对资源数量、队列和权限，切换后重建搜索索引。
- 本地运行设置 `METRICS_ADDR=127.0.0.1:9108`，访问 `/metrics`。容器部署先设置强随机 `GRAFANA_PASSWORD`，在启动命令中加 `--profile monitor`，同时保留 `--profile app` 和已启用的其他配置。Prometheus、Alertmanager、Grafana 分别使用本机 9090、9093、3030 端口。Grafana 自动加载 TG Search 面板。告警规则见 [ops/alerts.yml](ops/alerts.yml)，默认仅本地展示，外部通知需自行配置接收方。

```bash
docker compose --profile backup run --rm --no-deps backup sh /backup.sh
docker compose exec -T db createdb -U tg_search tg_restore
docker compose --profile backup run --rm --no-deps backup pg_restore --no-owner --exit-on-error -d tg_restore /backups/替换为备份文件名.dump
docker compose exec -T db psql -U tg_search -d tg_restore -c 'SELECT count(*) FROM resources'
```

## 测试

在隔离环境启动 PostgreSQL、Meilisearch 和 Redis。测试使用独立 schema、临时索引、短期缓存键和模拟 Telegram API。完整集成测试需要能创建索引和删除测试索引的测试主密钥。

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
docker compose exec -T db createdb -U tg_search tg_search_test
# 将 TEST_DATABASE_URL 设置为测试库连接串，另外导出 MEILI_URL、MEILI_MASTER_KEY、REDIS_URL
cargo test --locked -- --include-ignored --test-threads=1
TG_LOAD_TEST=1 cargo test --locked million_rows -- --ignored --nocapture
```

百万条压测需显式设置 `TG_LOAD_TEST=1`。测试在临时 schema 内生成 100 万条短记录，16 个并发任务共执行 320 次 PostgreSQL 首页检索，混合“教程”“机器人”和浏览。测量不包含数据生成、Telegram 网络、Redis、Meilisearch、会话持久化或发送消息的开销。
