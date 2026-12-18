use std::{io::Read, time::Duration};

#[derive(serde::Serialize)]
pub(crate) struct WikiEntry {
    title: String,
    summary: String,
    url: String,
}

fn plain_text(input: &str) -> String {
    let mut output = String::new();
    let mut end = None;
    for ch in input.chars() {
        if let Some(expected) = end {
            if ch == expected {
                end = None;
            }
        } else if ch == '<' {
            end = Some('>');
        } else if ch == '[' {
            end = Some(']');
        } else {
            output.push(ch);
        }
    }
    output
        .replace("&nbsp;", " ")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
        .trim()
        .to_string()
}

fn normalize(text: &str) -> String {
    text.chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn extract(html: &str, name: &str) -> Option<WikiEntry> {
    let key = normalize(name);
    if key.is_empty() {
        return None;
    }
    let mut matches = html
        .split("href=\"https://www.mcmod.cn/class/")
        .skip(1)
        .filter_map(|part| {
            let (id, rest) = part.split_once(".html\">")?;
            if id.is_empty() || !id.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let (label, rest) = rest.split_once("</a>")?;
            let body = rest
                .strip_prefix("</div><div class=\"body\">")?
                .split_once("</div>")?
                .0;
            let title = plain_text(label);
            let english = title
                .rsplit_once('(')
                .and_then(|(_, s)| s.strip_suffix(')'));
            if normalize(&title) != key && english.is_none_or(|s| normalize(s) != key) {
                return None;
            }
            let summary = plain_text(body);
            if summary.is_empty() {
                return None;
            }
            Some(WikiEntry {
                title,
                summary: summary.chars().take(320).collect(),
                url: format!("https://www.mcmod.cn/class/{id}.html"),
            })
        });
    let entry = matches.next()?;
    matches.next().is_none().then_some(entry)
}

fn lookup(title: String) -> Option<WikiEntry> {
    if title.trim().is_empty() || title.len() > 256 {
        return None;
    }
    let client = reqwest::blocking::Client::builder()
        .user_agent("Mossbridge/0.1.4")
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(7))
        .build()
        .ok()?;
    let response = client
        .get("https://search.mcmod.cn/s")
        .query(&[("key", title.as_str()), ("mold", "1")])
        .send()
        .ok()?
        .error_for_status()
        .ok()?;
    let mut html = String::new();
    response.take(2_000_000).read_to_string(&mut html).ok()?;
    extract(&html, &title)
}

#[tauri::command]
pub(crate) async fn mod_wiki_summary(title: String) -> Option<WikiEntry> {
    tauri::async_runtime::spawn_blocking(move || lookup(title))
        .await
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wiki_only_returns_unique_exact_plain_text() {
        let html = r#"<a href="https://www.mcmod.cn/class/432.html">钠 (<em>Sodium</em>)</a></div><div class="body">[h1=简介]优化&nbsp;<em>画面</em></div>"#;
        assert_eq!(extract(html, "Sodium").unwrap().summary, "优化 画面");
        assert!(extract(html, "Sodium Extra").is_none());
        assert!(extract(&html.repeat(2), "Sodium").is_none());
    }

    #[test]
    #[ignore = "live public MC百科 lookup"]
    fn live_wiki() {
        let result = lookup("Sodium".into()).expect("exact match");
        assert!(result.url.starts_with("https://www.mcmod.cn/class/"));
        assert!(!result.summary.is_empty());
    }
}
