import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch
from urllib.error import HTTPError

import collect


def fixture(name="alpha", number=8, text="编程教程", prev=""):
    return f"""<html><head><meta property="og:title" content="频道 &amp; 测试">
    <meta property="og:description" content="简介">{prev}</head><body>
    <div class="tgme_widget_message js-widget_message" data-post="{name}/{number}">
      <div><a class="tgme_widget_message_photo_wrap"></a></div>
      <div class="tgme_widget_message_text js-message_text">{text}</div>
      <a href="https://t.me/unrelated">footer</a>
    </div></body></html>"""


class TestCollector(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.path = Path(temp.name) / "config.json"
        self.path.write_text('{"seeds":["@Alpha"], "delay":3}')
        self.cfg = collect.load_config(self.path)

    def test_body_and_links(self):
        page = collect.Preview("alpha")
        page.feed(fixture("ALPHA", text='新闻 <b>标题</b><br/>@Example '
                          '<a href="https://t.me/s/Other/42">链接</a>' + "中" * 1200))
        rows = page.resources()
        self.assertEqual(len(rows), 2)
        self.assertEqual(rows[0]["title"], "频道 & 测试")
        self.assertEqual(rows[1]["url"], "https://t.me/alpha/8")
        self.assertEqual(rows[1]["title"], "新闻 标题")
        self.assertEqual(rows[1]["kind"], "图片")
        self.assertLessEqual(len(rows[1]["description"]), 1000)
        self.assertEqual(page.links, {"example", "other"})

    def test_gambling_filters_before_link_discovery(self):
        page = collect.Preview("alpha")
        page.feed(fixture(text='@secret <a href="https://t.me/CasinoClub">点我</a>'))
        self.assertEqual(len(page.resources()), 1)
        self.assertEqual(page.links, set())
        self.assertEqual(page.filtered, {"https://t.me/alpha/8"})
        page = collect.Preview("alpha")
        page.feed(fixture(text="@secret").replace("简介", "賭 場 @blocked"))
        self.assertEqual(page.resources(), [])
        self.assertEqual(page.links, set())

    def test_gambling_and_public_interest(self):
        for text in ("棋牌首充", "賭\u200b博", "ＢＥＴ_３６５", "百💰家樂", "反诈 赌场 立即下注"):
            self.assertTrue(collect.gambling(text), text)
        for text in ("警方通报网络赌博案", "电竞上分攻略", "棋牌大赛", "戒赌互助", "体育新闻"):
            self.assertFalse(collect.gambling(text), text)

    def test_video_duration(self):
        html = fixture(text="天文讲座").replace('tgme_widget_message_photo_wrap',
                                                 'tgme_widget_message_video_player')
        html = html.replace('</a>', '</a><time class="message_video_duration">1:24</time>', 1)
        page = collect.Preview("alpha")
        page.feed(html)
        video = page.resources()[1]
        self.assertEqual(video["kind"], "视频")
        self.assertEqual(video["title"], "[1:24] 天文讲座")

    def test_links_and_directory(self):
        self.assertFalse(list(collect.names("a@domain.com https://evil.t.me/fake1 "
                         "t.me/joinchat/abc https://t.me/+abc t.me/c/123 t.me/share/url")))
        (self.path.parent / "links.html").write_text('<a href="https://t.me/Alpha">A</a> @bravo')
        self.path.write_text('{"directories":["links.html"],"exclude":["bravo"]}')
        self.assertEqual(collect.load_config(self.path)["seeds"], {"alpha"})
        for value in ["@ok", "t.me/abcd/9", "https://evil.invalid", "@../foo", "share"]:
            with self.assertRaises(ValueError):
                collect.username(value)

    @patch("collect.compose", return_value="blocked\nsecondchan\nthirdchan\n")
    def test_forwarded_seeds_respect_exclusions_and_total(self, compose):
        self.cfg.update(max_channels=2, exclude={"blocked"})
        collect.add_forwarded(None, self.cfg)
        self.assertEqual(self.cfg["seeds"], {"alpha", "secondchan"})
        self.assertIn("BEGIN READ ONLY", compose.call_args.args[2])

    def test_wrong_channel_and_non_preview(self):
        for html in (fixture("other"), "<title>Telegram</title>", fixture(number=2**32)):
            page = collect.Preview("alpha")
            page.feed(html)
            self.assertEqual(page.resources(), [])

    def test_pagination_and_discovery(self):
        get = Mock(side_effect=[
            fixture(text="@bravo @hidden @Alpha",
                    prev='<link rel="prev" href="/s/Alpha?before=8">'),
            fixture(number=7, text="旧帖"),
            fixture("bravo", text="@third"),
        ])
        self.cfg["exclude"].add("hidden")
        sleep = Mock()
        state = {}
        rows, errors = collect.crawl(self.cfg, state, get, sleep)
        self.assertEqual(errors, 0)
        self.assertEqual(len(rows), 5)
        self.assertEqual(sleep.call_count, 2)
        self.assertEqual(get.call_args_list[1].args, ("alpha", 8))
        self.assertEqual(set(state["channels"]), {"alpha", "bravo"})
        self.cfg["depth"] = 0
        collect.crawl(self.cfg, state, lambda *_: fixture())
        self.assertEqual(set(state["channels"]), {"alpha"})

    def test_request_cap_and_rotation(self):
        state = {}
        self.cfg.update(requests=1, max_channels=2)
        collect.crawl(self.cfg, state, lambda *_: fixture(text="@bravo @charlie"))
        get = Mock(return_value=fixture("bravo"))
        collect.crawl(self.cfg, state, get)
        get.assert_called_once_with("bravo", None)

    def test_rate_limit_survives_restart(self):
        get = Mock(side_effect=HTTPError("https://t.me/", 429, "slow", {"Retry-After": "3600"}, None))
        state = {}
        self.assertEqual(collect.crawl(self.cfg, state, get), ({}, 1))
        self.assertEqual(collect.crawl(self.cfg, state, get), ({}, 0))
        get.assert_called_once()

    @patch("collect.import_rows")
    @patch("collect.inspect_rows")
    def test_incremental_and_manual_protection(self, inspect, send):
        state = {}
        url = "https://t.me/alpha/12"
        row = dict(title="第一版", url=url, kind="其他", description="")
        inspect.return_value = [dict(url=url, protected=False, current=None)]
        collect.apply(None, {url: row}, state)
        collect.apply(None, {url: row}, state)
        self.assertEqual(send.call_count, 1)
        edited = dict(row, title="第二版")
        for protected, current in [(True, None), (False, dict(row, title="人工修改"))]:
            inspect.return_value = [dict(url=url, protected=protected, current=current)]
            collect.apply(None, {url: edited}, state)
        self.assertEqual(send.call_count, 1)
        inspect.return_value = [dict(url=url, protected=False, current=row)]
        collect.apply(None, {url: edited}, state)
        self.assertEqual(send.call_count, 2)

    def test_failed_import_not_checkpointed(self):
        with patch.object(collect.sys, "argv", ["collect.py", "--config", str(self.path),
                                                "--apply", "--project", str(self.path.parent)]), \
                patch("collect.crawl", return_value=({"item": {"title": "测试"}}, 0)), \
                patch("collect.import_rows", side_effect=subprocess.CalledProcessError(1, "import")), \
                patch("collect.inspect_rows", return_value=[dict(url="item", protected=False, current=None)]):
            (self.path.parent / "compose.yaml").touch()
            with self.assertRaises(subprocess.CalledProcessError):
                collect.main()
        self.assertFalse((self.path.parent / "state.json").exists())


if __name__ == "__main__":
    unittest.main()
