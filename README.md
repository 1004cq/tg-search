# tg-search

用 Rust 和 PostgreSQL 构建的中文 Telegram 资源搜索机器人。用户在私聊发送关键词，或在群聊使用 `/search Rust 教程`，可以按分类筛选、翻页并打开原始链接。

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

最后一条应返回 Telegram Bot News。以上步骤无需 Telegram Token。Compose 只启动数据库，端口绑定到 127.0.0.1，数据保存在 pgdata 卷。修改 .env 不会改变既有数据库的密码。

1. 在 [@BotFather](https://t.me/BotFather) 运行 `/newbot`，将 Token 填入本地 .env 的 `BOT_TOKEN`，不要提交或公开它。
2. 执行 `cargo run --locked -- run`。私聊机器人发送 `/start`、`机器人` 或 `/browse`。
3. 发送 `/id` 获取自己的数字 ID，写到 `ADMIN_IDS` 后重启机器人。多个 ID 用英文逗号分隔。留空时关闭管理功能。
4. 如需内联搜索，在 BotFather 用 `/setinline` 开启，随后在任意聊天输入 `@你的机器人用户名 关键词`，点击结果即可分享。

机器人采用长轮询，无需公网入站端口。一个 Token 同时只运行一个轮询实例。若此前设置过 webhook，请先在原部署中停用它。发布构建可用 `cargo build --release --locked`，从项目根目录执行 `./target/release/tg-search`。

## 使用

| 操作 | 用法 |
| --- | --- |
| 私聊搜索 | 直接发文字，最多 100 字、10 个词 |
| 群聊搜索 | `/search 关键词` 或 `/search@你的机器人用户名 关键词`，普通聊天不会被收录 |
| 浏览和统计 | `/browse`、`/stats` |
| 帮助和个人 ID | `/help`、私聊 `/id` |
| 管理员私聊收录 | `/add 频道 @BotNews Telegram Bot News \| 机器人开发和接口更新` |
| 管理员私聊删除 | `/del https://t.me/BotNews` |

每页 5 条。按钮仅对原发起人有效，搜索会话保留在进程内，最长 30 分钟，容量 4096 个，重启后请重新搜索。内联结果由 Telegram 缓存 15 秒。

分类支持群组、频道、视频、音乐、电影、新闻、其他。标题限 1–100 字，简介可省略，最多 1000 字。支持 @用户名、公开频道或群组链接、公开帖子链接。只校验格式，收录前请核对链接归属和可访问性。

### 批量收录

按 resources.example.json 编写 UTF-8 JSON 数组，每项包含 kind、url、title，可选 description。运行 `cargo run --locked -- import 文件名.json`。链接统一为小写用户名的 https://t.me/ 地址，相同链接覆盖旧内容。单条失败会回滚整批。命令行 `search` 只显示第一页，`stats` 查看总量。

### 自动收录

将机器人加入有权管理的公开频道，把频道的数字 ID（例如 -1001234567890）写入 `CHANNEL_IDS`，多个用英文逗号分隔，重启生效。默认不收录任何频道。仅处理白名单中带公开用户名的频道新增或编辑的帖子。视频和音频分别归入视频和音乐，其余归入其他。只保存标题、文本摘要和链接，不下载媒体。

没有历史回填。频道删除帖子、改名或转私密时，原链接可能失效，需要管理员手动清理。请只收录适合向所有用户公开的内容。

## 数据库与测试

可直接设置 `DATABASE_URL` 连接已有 PostgreSQL，跳过 Compose。当前数据库连接使用 NoTls，仅用于本地或受保护的隧道。首次启动应用会执行 schema.sql，需要建表和安装 pg_trgm 的权限，或由 DBA 预装扩展。

搜索在标题、简介和链接路径中匹配全部关键词，忽略大小写，优先展示标题完全匹配、前缀匹配，再按更新时间倒序。使用 PostgreSQL GIN 和 pg_trgm。短于三个字符的词也可搜索，但可能扫描全表。当前采用单进程串行处理，适合小规模部署，尚未做高并发压测。

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

集成测试使用真实 PostgreSQL 和模拟 Telegram API。以下命令适用于上面的本地 Compose 配置，测试库只需创建一次。测试会创建独立 schema，成功后清理。

```bash
docker compose exec -T db createdb -U tg_search tg_search_test
export TEST_DATABASE_URL="postgresql://tg_search:$(sed -n 's/^POSTGRES_PASSWORD=//p' .env)@127.0.0.1:5432/tg_search_test"
cargo test --locked -- --include-ignored
```
