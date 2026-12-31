import json
import tempfile
import unittest
from datetime import datetime, timezone
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch

try:
    from telethon import types, functions, errors
except ImportError:
    raise unittest.SkipTest("可选 MTProto 测试需要 requirements-userbot.txt")

import collect
import userbot as bot


NOW = datetime.now(timezone.utc)
CONFIG = dict(archive_private=False, only_ids=[], delay=5)


def channel(name="Alpha", cid=42, **kwargs):
    return types.Channel(cid, "测试频道", types.ChatPhotoEmpty(), NOW, broadcast=True,
                         username=name, access_hash=123, **kwargs)


def msg(mid, text="月球新闻", cid=42, **kwargs):
    return types.Message(mid, types.PeerChannel(cid), date=NOW, message=text, post=True, **kwargs)


def reply(source, *messages):
    return types.messages.ChannelMessages(1, len(messages), list(messages), [], [source], [])


class TestUserbot(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.db = bot.archive(":memory:")
        self.addCleanup(self.db.close)
        self.client = AsyncMock()
        self.worker = bot.Worker(self.client, self.db, CONFIG)
        self.source = channel()
        self.worker.channels = {42: (self.source, "alpha", 120)}
        self.index = {}

        def inspect(_, urls):
            return [dict(url=url, protected=False, current=self.index.get(url)) for url in urls]

        def send(_, rows):
            self.index.update({r["url"]: r for r in rows})

        self.enter_patch("inspect_rows", inspect)
        self.send = self.enter_patch("import_rows", send)

    def enter_patch(self, name, side_effect):
        mock = patch.object(collect, name, side_effect=side_effect)
        self.addCleanup(mock.stop)
        return mock.start()

    async def test_fresh_login_and_new_memberships_without_ids(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(bot, "TelegramClient") as client:
            root = Path(directory)
            client.return_value = AsyncMock()
            client.return_value.get_me.return_value = SimpleNamespace(id=1, bot=False)
            with patch("builtins.input", return_value="123"), patch.object(
                    bot.getpass, "getpass", return_value="a"*32):
                await bot.execute("login", root)
            cfg = bot.configuration(root / "config.json", False)
            self.assertNotIn("only_ids", cfg)
            self.assertEqual(bot.scope(channel(None, 99), cfg), "")
            self.assertEqual(bot.scope(self.source, cfg), "alpha")
            self.assertIsNone(bot.scope(channel("Protected", 12, noforwards=True), cfg))
            self.assertIsNone(bot.scope(channel("CasinoClub", 11), cfg))
            self.assertIsNone(bot.scope(channel("Chat", 17, megagroup=True), cfg))

            class Dialogs:
                sources = [channel(), channel(None, 99)]

                async def __aiter__(self):
                    for source in self.sources:
                        yield SimpleNamespace(entity=source, dialog=SimpleNamespace(top_message=1))

            dialogs = Dialogs()
            worker = bot.Worker(SimpleNamespace(iter_dialogs=lambda: dialogs), self.db, cfg)
            await worker.refresh()
            self.assertEqual(set(worker.channels), {42, 99})
            dialogs.sources = [channel(None, 99), channel("Bravo", 13)]
            await worker.refresh()
            self.assertEqual(set(worker.channels), {13, 99})
            self.assertEqual(set(worker.queue), {(13, "history"), (99, "history")})

    async def test_legacy_scope_only_changes_after_verified_all(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(bot, "TelegramClient") as client:
            root = Path(directory)
            path = root / "config.json"
            original = dict(CONFIG, only_ids=[42], api_id=1, api_hash="b"*32)
            collect.save(path, original)
            client.return_value = AsyncMock()
            client.return_value.get_me.return_value = SimpleNamespace(id=1, bot=False)
            await bot.execute("login", root)
            self.assertEqual(bot.configuration(path, False), original)
            client.return_value.get_me.return_value = SimpleNamespace(id=2, bot=False)
            with self.assertRaises(ValueError):
                await bot.execute("all", root)
            self.assertEqual(bot.configuration(path, False), original)
            client.return_value.get_me.return_value = SimpleNamespace(id=1, bot=False)
            await bot.execute("all", root)
            expected = dict(original, archive_private=True)
            del expected["only_ids"]
            self.assertEqual(bot.configuration(path, False), expected)

    def test_selection(self):
        self.assertEqual(bot.scope(self.source, CONFIG), "alpha")
        self.assertIsNone(bot.scope(self.source, dict(CONFIG, only_ids=[7])))
        for source in (channel(None), channel(left=True), channel(megagroup=True),
                       channel(noforwards=True), channel(restricted=True), types.User(42)):
            self.assertIsNone(bot.scope(source, CONFIG))
        for message in (msg(1, cid=22), msg(1, noforwards=True), msg(1, ttl_period=60),
                        types.MessageEmpty(1, types.PeerChannel(42))):
            self.assertIsNone(bot.post(self.source, message))

    async def test_local_private_and_visibility_change(self):
        private = channel(None)
        self.assertEqual(bot.scope(private, dict(CONFIG, archive_private=True)), "")
        await bot.store_page(self.db, private, "", [msg(4, "仅本地")], (4, 0))
        self.assertEqual(self.worker.cursor(42, ""), (4, 0))
        self.assertIsNone(self.worker.cursor(42, "alpha"))
        self.client.return_value = reply(private, msg(8))
        await self.worker.page(42, "history")
        self.assertNotIn(42, self.worker.channels)
        self.send.assert_not_called()

    async def test_joined_dialogs_and_allowlist(self):
        class Dialogs:
            async def __aiter__(self):
                for source in (channel(), channel(None, 22), channel("Bravo", 33),
                               channel("Forum", 77, megagroup=True), types.User(1)):
                    yield SimpleNamespace(entity=source, dialog=SimpleNamespace(top_message=7))

        dialogs = Dialogs()
        client = SimpleNamespace(iter_dialogs=lambda: dialogs)
        self.assertEqual(set(await bot.joined(client, CONFIG)), {42, 33})
        cfg = dict(CONFIG, archive_private=True, only_ids=[22, 33, 77])
        self.assertEqual(set(await bot.joined(client, cfg)), {22, 33})
        self.assertEqual(dialogs.wait_time, CONFIG["delay"])

    async def test_missing_metadata_recheck_and_deleted_event(self):
        self.client.return_value = types.messages.ChannelMessages(1, 0, [], [], [], [])
        self.client.get_entity.return_value = self.source
        with patch.object(bot.asyncio, "sleep"):
            await self.worker.page(42, "history")
        self.assertEqual(self.worker.cursor(42, "alpha"), (0, 0))
        await self.worker.notify(SimpleNamespace(message=msg(8)))
        self.client.side_effect = errors.MessageIdsEmptyError(request=None)
        await self.worker.page(42, "live", self.worker.live_batch()[1])
        self.assertIsNone(self.worker.live_batch())

    async def test_gambling_before_archive_or_truncation(self):
        self.assertIsNone(bot.scope(channel("CasinoDeals"), CONFIG))
        self.source.title = "線上賭場"
        self.assertIsNone(bot.scope(self.source, CONFIG))
        source = channel()
        await bot.store_page(self.db, source, "alpha", [
            msg(1, "测试" * 700 + "百💰家樂"),
            msg(2, "点这里", entities=[types.MessageEntityTextUrl(0, 3, "https://bet365.example")]),
            msg(3, "反诈中心提醒，远离网络赌博")], (3, 0))
        self.assertEqual(set(self.index), {"https://t.me/alpha", "https://t.me/alpha/3"})
        self.assertEqual(self.db.execute("SELECT count(*) FROM posts").fetchone()[0], 2)
        self.assertEqual(self.worker.cursor(42, "alpha"), (3, 0))
        with patch.object(collect, "compose") as compose:
            await bot.store_page(self.db, source, "alpha", [msg(3, "在线投注")])
            self.assertIn("UPDATE resources r SET active=false", compose.call_args.args[2])
        await bot.store_page(self.db, channel(None), "", [msg(4, "网络赌博")])
        self.assertIsNone(self.db.execute("SELECT data FROM posts WHERE mid=4").fetchone())

    async def test_video_and_full_text(self):
        video = types.Document(10, 1, b"", NOW, "video/mp4", 50, 1, [
            types.DocumentAttributeFilename("moon.mp4"), types.DocumentAttributeVideo(71, 1280, 720)])
        text = "月" * 3600
        await bot.store_page(self.db, self.source, "alpha", [
            msg(8, "", media=types.MessageMediaDocument(document=video)),
            msg(9, text), msg(10, "", media=types.MessageMediaPhoto())])
        row = self.index["https://t.me/alpha/8"]
        self.assertEqual((row["kind"], row["title"]), ("视频", "[01:11] moon.mp4"))
        self.assertEqual(self.index["https://t.me/alpha/10"]["kind"], "图片")
        self.assertEqual(len(self.index["https://t.me/alpha/9"]["description"]), 1000)
        data, = self.db.execute("SELECT data FROM posts WHERE mid=9").fetchone()
        self.assertEqual(json.loads(data)["body"], text)

    async def test_live_during_history_and_catchup(self):
        self.client.side_effect = [
            reply(self.source, msg(120), msg(21)), reply(self.source, msg(180)),
            reply(self.source, msg(20), msg(1)), reply(self.source, msg(180), msg(121))]
        self.assertTrue(await self.worker.page(42, "history"))
        await self.worker.notify(SimpleNamespace(message=msg(180)))
        _, pending = self.worker.live_batch()
        await self.worker.page(42, "live", pending)
        self.assertIsInstance(self.client.call_args.args[0], functions.channels.GetMessagesRequest)
        self.assertIsNone(self.worker.live_batch())
        self.assertEqual(self.worker.cursor(42, "alpha"), (120, 21))
        self.assertFalse(await self.worker.page(42, "history"))
        self.assertEqual(self.client.call_args.args[0].offset_id, 21)
        self.worker.channels[42] = (self.source, "alpha", 180)
        self.assertFalse(await self.worker.page(42, "new"))
        req = self.client.call_args.args[0]
        self.assertEqual((req.offset_id, req.add_offset), (121, -100))
        self.assertEqual(self.worker.cursor(42, "alpha"), (180, 0))
        self.assertEqual(len(self.index), 7)

    async def test_retries_edits_and_manual_changes(self):
        self.client.return_value = reply(self.source, msg(1))
        send = self.send.side_effect
        self.send.side_effect = RuntimeError
        with self.assertRaises(RuntimeError):
            await self.worker.page(42, "history")
        self.assertIsNone(self.worker.cursor(42, "alpha"))
        self.send.side_effect = send
        await self.worker.page(42, "history")
        link = "https://t.me/alpha/1"
        for text in ("更新", "人工编辑之后"):
            await self.worker.notify(SimpleNamespace(message=msg(1)))
            _, pending = self.worker.live_batch()
            await self.worker.notify(SimpleNamespace(message=msg(1)))
            self.client.return_value = reply(self.source, msg(1, text))
            await self.worker.page(42, "live", pending)
            self.assertIsNotNone(self.worker.live_batch())
            self.assertEqual(self.index[link]["title"], "更新" if text == "更新" else "人工")
            self.index[link]["title"] = "人工"

    async def test_once_round_robin(self):
        joined = {42: (self.source, "alpha", 130), 99: (channel("Bravo", 99), "bravo", 1)}
        self.client.side_effect = [
            reply(self.source, msg(130)), reply(joined[99][0], msg(1, cid=99)),
            reply(self.source, msg(1))]
        self.client.is_connected = lambda: True
        with patch.object(bot, "joined", return_value=joined), patch.object(bot.asyncio, "sleep"):
            await self.worker.run(True)
            await self.worker.run(True)
        self.assertEqual([call.args[0].peer.id for call in self.client.call_args_list], [42, 99, 42])

    async def test_rate_limit_persists_before_reconnect(self):
        with tempfile.TemporaryDirectory() as directory, patch.object(bot, "TelegramClient") as client:
            root = Path(directory)
            collect.save(root / "config.json", dict(CONFIG, api_id=1, api_hash="a"*32))
            client.return_value = AsyncMock()
            client.return_value.connect.side_effect = errors.FloodWaitError(request=None, capture=900)
            with self.assertRaises(errors.FloodWaitError):
                await bot.execute("list", root)
            self.assertGreater(json.loads((root / "cooldown.json").read_text()), bot.time.time() + 899)
