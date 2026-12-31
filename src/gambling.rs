use crate::catalog::Resource;
use serde::Deserialize;
use std::{collections::HashMap, sync::LazyLock};

#[derive(Deserialize)]
struct Rules {
    traditional: String,
    simplified: String,
    direct: Vec<String>,
    context: Vec<String>,
    promotion: Vec<String>,
    call_to_action: Vec<String>,
    public_interest: Vec<String>,
}

static RULES: LazyLock<Rules> =
    LazyLock::new(|| serde_json::from_str(include_str!("gambling.json")).unwrap());
static VARIANTS: LazyLock<HashMap<char, char>> = LazyLock::new(|| {
    assert_eq!(
        RULES.traditional.chars().count(),
        RULES.simplified.chars().count()
    );
    RULES
        .traditional
        .chars()
        .zip(RULES.simplified.chars())
        .collect()
});

// Mirror ops/collector/collect.py. Keep field boundaries to avoid joining a
// partial word at the end of a title to the beginning of a username.
pub fn matches<'a>(fields: impl IntoIterator<Item = &'a str>) -> bool {
    let mut text = String::new();
    for field in fields {
        text.push('|');
        for mut c in field.chars() {
            if ('！'..='～').contains(&c) {
                c = char::from_u32(c as u32 - 0xfee0).unwrap();
            }
            if c.is_ascii_alphanumeric() {
                text.push(c.to_ascii_lowercase());
            } else if ('㐀'..='鿿').contains(&c) {
                text.push(*VARIANTS.get(&c).unwrap_or(&c));
            }
        }
    }
    let has = |list: &[String]| list.iter().any(|term| text.contains(term));
    (has(&RULES.direct) || (has(&RULES.context) && has(&RULES.promotion)))
        && (!has(&RULES.public_interest) || has(&RULES.call_to_action))
}

impl Resource {
    pub(crate) fn gambling(&self) -> bool {
        matches([self.url.as_str(), &self.title, &self.description])
    }
}

#[test]
fn rules() {
    for (fields, expected) in [
        (vec!["賭\u{200b}博", "注册送"], true),
        (vec!["棋牌大赛", "首充送彩金"], true),
        (vec!["https://t.me/ＢＥＴ_３６５"], true),
        (vec!["棋牌大赛", "象棋赛程"], false),
        (vec!["警方通报网络赌博案"], false),
        (vec!["反诈中心", "远离网络赌博"], false),
        (vec!["反诈中心", "百家乐立即下注"], true),
        (vec!["游戏充值", "电竞上分攻略"], false),
    ] {
        assert_eq!(matches(fields.iter().copied()), expected, "{fields:?}");
    }
}
