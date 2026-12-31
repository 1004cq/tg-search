# 公开频道预览采集器

适用于标准 Docker Compose 部署的 tg-search，运行在 Linux 宿主机，需要 Python 3.10+ 标准库、Docker Compose 和 systemd。沿用运行中的 db、bot 容器和 Rust 导入命令，无需个人 Telegram 账号或额外 Token。定时任务默认关闭。

## 第一次使用

使用 /opt/tg-search 部署的服务器，以 root 登录。如果应用版本没有 ops/collector，请将独立压缩包上传到 /root 并解压到现有项目目录。无需替换数据库、.env 或机器人镜像。

```bash
cd /opt/tg-search
# 仅独立压缩包安装时执行下一行
tar -xzf /root/tg-search-collector.tar.gz -C /opt/tg-search
test -f ops/collector/config.json || cp ops/collector/config.example.json ops/collector/config.json
nano ops/collector/config.json
python3 ops/collector/collect.py > /root/tg-preview.json
jq -r '.[] | [.kind, .url, .title] | @tsv' /root/tg-preview.json | head -30
```

默认种子为示例频道 @BotNews。先换成有权收录的公开频道。预览不写入数据库，输出本轮候选，实际导入会额外过滤受保护记录。确认范围后启用定时任务，将立即运行一次并在每次运行结束约 30 分钟后再次执行。脚本会获取并发布符合条件的内容，无人工审批环节。

```bash
cd /opt/tg-search
bash ops/collector/enable.sh
journalctl -u tg-search-collector.service -n 30 --no-pager
systemctl list-timers tg-search-collector.timer
```

只执行一次导入可用 `python3 ops/collector/collect.py --apply`。停止后续任务及正在运行的任务可用 `systemctl disable --now tg-search-collector.timer && systemctl stop tg-search-collector.service`。已导入资源将保留。修改配置后下轮生效。

## 赌博过滤

采集目录与项目根目录下的 `src/gambling.json` 需要配套更新。采集器检查频道名、简介、正文和链接，跳过疑似赌博推广，不从这些帖子继续发现频道。预览只读。应用模式还会通过 db 容器的 psql 将改成赌博推广的已收录旧帖设为不可见，仅处理仍与本采集器指纹匹配的记录。

## 收录范围

| 配置 | 说明 |
| --- | --- |
| seeds | 公开频道名数组，接受 @BotNews、BotNews、https://t.me/BotNews |
| forwarded_seeds | 默认 false。设为 true 后通过 db 容器只读查询，将管理员转发收录或审核通过的公开频道补入种子，手动种子优先。种子总数受 max_channels 限制，超限时优先最新收录的频道。不会选取已删除、屏蔽或由 Bot API 管理的来源。开启后可将 seeds 设为 []，预览也需要运行中的 db 容器 |
| directories | 可选，本地导航页 HTML 快照路径数组，相对配置文件解析，每份限制 3 MiB，提取的名字也算作种子。不会访问任意导航网站 |
| exclude | 排除的频道名，优先于种子及自动发现。停止采集某个频道时在此填写 |
| depth | 默认 1，表示允许从种子再发现一层，0 为仅种子，最大 3 |
| max_channels | 队列上限，默认 40，最大 500，包含待验证的用户名 |
| requests | 每轮 HTTP 请求上限，默认 12，最大 100。队列按上次访问时间轮换 |
| pages | 每频道从最新页向前读取的页数，默认 2，最大 5 |
| delay | 同一轮请求之间等待的秒数，默认 5，最少 3，最多 60 |

- 只读取公开 t.me/s/ 预览页。禁止跳转，只从匹配频道名和有效帖子 ID 的页面建立频道和帖子记录。提取正文、标题、简介、媒体类型和频道线索，不下载附件。非公开预览、用户、机器人、邀请链接可能不可用。遇到 HTTP 429 停止本轮，导入模式会记录至少 15 分钟的冷却期。
- 仅刷新最近窗口。高频发帖可能漏掉窗口外的帖子，无法检测远端删除。已获授权的频道宜用现有 Bot API 监听和 import-history 补录。遵守来源和 Telegram 的使用条款、版权与隐私要求。
- 通过 db 容器的本地 psql 只读检查，跳过已登记的 Bot API 来源、受屏蔽或删除记录、既有非采集器资源及人工改写的记录。再次导入前比较 SHA-256 指纹。读检查与 Rust 导入是两个事务，批量人工编辑前宜暂停定时任务，避免并发覆盖。/pause 管理 Bot API 来源，网页采集用 exclude。
- latest.json 保存最近一次非空候选，state.json 记录发现队列、冷却时间及导入指纹。失败时不会标记本批已导入。请限制访问，备份时保留 state.json。请勿将配置、网页快照或采集结果提交到 Git。
- 本工具假定使用项目默认的 db 和 bot 服务、tg_search 数据库与账号。自定义外部数据库部署需先调整检查逻辑，确保读写指向同一个库。自定义项目路径请同步修改 systemd 路径。测试可执行 `python3 -m unittest discover -s ops/collector`。
