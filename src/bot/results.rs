use super::{highlight, short};
use crate::catalog::{Hit, PAGE};

fn section(hit: &Hit) -> usize {
    match hit.resource.kind.as_str() {
        "频道" => 0,
        "视频" => 1,
        _ => 2,
    }
}

// Show the matching part even when a long caption starts with unrelated text.
fn excerpt(description: &str, q: &str) -> String {
    let start = q
        .split_whitespace()
        .filter_map(|w| description.find(w))
        .min()
        .unwrap_or(0);
    let skip = description[..start].chars().count().saturating_sub(20);
    if skip == 0 {
        short(description, 90)
    } else {
        format!(
            "…{}",
            short(&description.chars().skip(skip).collect::<String>(), 89)
        )
    }
}

pub(super) fn render(text: &mut String, hits: &mut [Hit], q: &str, kind: usize, page: usize) {
    let grouped = !q.is_empty() && kind == 0;
    if grouped {
        // Sort only visible entries; the lookahead stays outside the numbered buttons.
        hits.sort_by_key(section);
    }
    let mut last = None;
    for (i, hit) in hits.iter().enumerate() {
        let r = &hit.resource;
        let group = section(hit);
        if grouped && last != Some(group) {
            let title = ["📢 相关频道", "🎬 相关视频", "📄 相关内容"][group];
            text.push_str(&format!("\n\n<b>{title}</b>"));
            last = Some(group);
        }
        let n = page * PAGE + i + 1;
        text.push_str(&format!(
            "\n{n}. <a href=\"{}\">{}</a>",
            r.url,
            highlight(&short(&r.title, 64), q)
        ));
        if !grouped || group == 2 {
            text.push_str(&format!(" · {}", r.kind));
        }
        if let Some((name, _)) = r
            .url
            .strip_prefix("https://t.me/")
            .and_then(|s| s.split_once('/'))
        {
            text.push_str(&format!(" · <a href=\"https://t.me/{name}\">@{name}</a>"));
        }
        if !r.description.is_empty() && r.title != r.description {
            text.push_str(&format!("\n{}", highlight(&excerpt(&r.description, q), q)));
        }
    }
}
