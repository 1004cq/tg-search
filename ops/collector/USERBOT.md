# 用小号同步已加入的频道

此扩展使用 Python 3.10+ 和 Telethon，运行在标准 Ubuntu 24.04 宿主机上。适用于 `/opt/tg-search` 中使用默认数据库及账号的 Docker Compose 部署。无需改 Rust 程序、开放端口或将小号设为机器人管理员。默认关闭。

## 安装与登录

1. 在 Telegram 用专用账号手动加入有权采集的频道。登录 [my.telegram.org](https://my.telegram.org)，在 API development tools 创建应用，准备 API ID 和 API Hash。
2. 在服务器 SSH 终端执行以下命令。安装脚本会建立独立的 Python 环境。依次输入 API ID、API Hash、含国家码的手机号、验证码和可能的两步验证密码。请勿将任何凭据或会话文件发送给他人。

```bash
cd /opt/tg-search
sudo bash ops/collector/userbot.sh setup
```

3. 核对屏幕上的频道清单。此时尚未导入帖子。默认将所有符合条件的已加入公开频道（包括归档对话）及以后新加入的公开频道加入搜索。请先确认有权发布相应内容。可用 `sudo nano /var/lib/tg-search-userbot/config.json` 修改范围，保留现有 API 凭据，然后用 `sudo bash ops/collector/userbot.sh list` 复核。

| 配置 | 含义 |
| --- | --- |
| `only_ids` | 默认 `[]` 表示全部。填入列表输出的正整数，例如 `[12345678, 87654321]`，可只同步这两个频道。这里使用 MTProto 原始频道 ID |
| `archive_private` | 默认 `false`。若有权归档私密频道，可改成布尔值 `true`。无公开用户名的频道只保存到本机 SQLite，绝不会通过该脚本导入公共搜索库 |
| `delay` | 每批请求间隔秒数，默认 5，允许 3 到 60。历史与事件队列共用一个读取进程 |

4. 启动常驻服务。公开内容会直接导入，搜索用户可以看到。也可以先用 `sudo bash ops/collector/userbot.sh once` 在前台补录一轮后退出，这同样会写入数据库。首次补录可能耗时数小时或更久。

```bash
sudo bash ops/collector/userbot.sh enable
sudo journalctl -u tg-search-userbot.service -n 30 -f
# Ctrl+C 退出日志，服务继续运行
sudo docker compose exec bot tg-search stats
```

服务运行期间独占会话。修改配置后执行 `sudo systemctl restart tg-search-userbot`。需要重新登录或查看频道列表时，先执行 `sudo systemctl stop tg-search-userbot`，再执行 `sudo bash ops/collector/userbot.sh login` 或 `list`，完成后重新启动服务。彻底停用可执行 `sudo systemctl disable --now tg-search-userbot`。停用和退出频道都不会删除已导入数据。

## 覆盖范围和恢复

- 默认按项目根目录下的 `src/gambling.json` 过滤赌博频道、正文、媒体文件名、隐藏链接和按钮。命中时跳过新内容，本地归档和搜索库均不写入该版本。对编辑为赌博推广的已采集帖子，仅当旧内容仍与本采集器记录的指纹一致时才通过 db 容器停用搜索记录。历史 SQLite 归档不会被批量清空。修改规则需重启服务。

- 通过 MTProto 读取账号已加入的广播频道，每约 15 分钟更新一次列表。每个频道从最近的帖子向过去逐页补录，每批最多 100 条，不设历史总页数上限。不同频道轮流执行。通过 NewMessage 和 MessageEdited 收到新帖和编辑时，先将 ID 写入本地队列，再按批核验来源、重新读取当前版本。不会自动加入频道、发消息、采集评论群或个人对话。
- 会话有权以账号身份操作，请保护好整个 `/var/lib/tg-search-userbot/` 目录。目录权限为 700，包含 API 凭据、`account.session` 和本地明文 `archive.db`。不保存验证码和两步验证密码。怀疑泄露时，在 Telegram 设置的「设备」中终止该会话。不要把整个目录上传到 Git 或共享网盘。
- 本地 SQLite 的 `posts` 表按频道 ID、用户名和帖子 ID 保存完整正文、可用的文件名、时长、相册 ID、投票文字和时间等信息。mid 为 0 代表频道本身。公开频道通过现有 `tg-search import` 导入标题（最多 100 字）、简介（最多 1000 字）、类别和原帖链接，沿用 PostgreSQL、Outbox 和搜索索引。长文超出搜索字段的部分只在本机归档。视频、照片、音频和文件保留索引信息，不下载附件、不转写音视频。请定期检查磁盘空间，项目原有 PostgreSQL 备份不包含此目录。
- 仅采集当前账号可读的普通频道帖子。跳过受保护、付费媒体、限时消息和服务事件等。账号能读到的最早一条由 Telegram 决定。仅处理当前可见版本，离线期间旧帖的编辑可能遗漏。远端删除、改名、转私密和退订不会自动撤回旧搜索结果，必要时使用管理员的 `/del` 逐条移除。公开用户名变化会形成新的链接和补录进度。
- 每批导入成功后才保存进度。重启后继续向前补历史，并根据频道最新消息 ID 补齐停机期间的新帖。限流时将冷却截止时间写入磁盘，systemd 自动重启后仍会等待。手动命令遇到限流会退出，可稍后重新执行。间隔不能保证不受限，请遵守 Telegram 条款以及来源的版权和隐私要求。
- 复用网页采集器的导入前检查，跳过已登记 Bot API 来源、被屏蔽、删除、已有其他来源或人工改写的搜索记录。此检查只影响发布至 PostgreSQL，本地归档范围由上面的配置决定。检查与导入分为两个事务，请避免多个采集器同时维护同一频道，批量人工编辑时先停服务。自定义数据库部署需确保 `collect.py` 的只读检查和 Rust 导入指向同一库。
- 标准部署依赖 Docker 管理权限。安装前检查脚本和依赖来源。离线测试在项目根目录执行 `/var/lib/tg-search-userbot/venv/bin/python -m unittest discover -s ops/collector`，无需真实 Telegram 登录。
