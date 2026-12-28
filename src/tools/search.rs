use super::{
    Tools, comment_end, decode_entities, html_to_text, is_public, tag_at, web_body, web_url,
};
use crate::progress::{credential_bearing, redact, redact_shapes};
use reqwest::Url;
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Clone, Copy)]
enum Source<'a> {
    Searx(&'a str),
    Tavily(&'a str),
    Brave(&'a str),
    Bing,
    Duck,
}

impl Tools {
    pub(super) async fn web_search(&self, args: &Value) -> crate::Result<String> {
        let query = args["query"].as_str().unwrap_or_default().trim();
        if query.is_empty() {
            return Err("web_search: query must not be empty".into());
        }
        let limit = match args.get("max_results") {
            None => 5,
            Some(n) => n
                .as_u64()
                .filter(|n| (1..=10).contains(n))
                .ok_or("web_search: max_results must be an integer from 1 to 10")?
                as usize,
        };
        let env = |name| std::env::var(name).unwrap_or_default();
        let searx = env("SEARXNG_URL");
        let tavily = env("TAVILY_API_KEY");
        let brave = env("BRAVE_API_KEY");
        let sources = [
            Source::Searx(searx.trim()),
            Source::Tavily(tavily.trim()),
            Source::Brave(brave.trim()),
            Source::Bing,
            Source::Duck,
        ];
        let site = query.split_whitespace().find_map(|w| w.strip_prefix("site:"))
            .filter(|s| s.contains('.') && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-'));
        let results = search_scoped(sources, limit, site, |source| request(source, query, limit));
        tokio::time::timeout(Duration::from_secs(8), async {
            if let Some(host) = site {
                let url = web_url(&format!("https://{host}/"))?;
                if let Ok(Ok(body)) = tokio::time::timeout(Duration::from_secs(3), async {
                    let response = Tools::pinned_client(&url).await?.get(url.clone()).send().await?.error_for_status()?;
                    web_body(response).await
                }).await {
                    let hits = site_links(&url, &String::from_utf8_lossy(&body), query, limit);
                    if !hits.is_empty() {
                        return Ok(hits.join("\n\n"));
                    }
                }
            }
            results.await
        }).await.map_err(|_| "web_search: search budget exhausted")?
    }
}

async fn request(source: Source<'_>, query: &str, limit: usize) -> Result<Vec<u8>, String> {
    let mut url = web_url(match source {
        Source::Searx(base) => base,
        Source::Tavily(_) => "https://api.tavily.com/search",
        Source::Brave(_) => "https://api.search.brave.com/res/v1/web/search",
        Source::Bing => "https://www.bing.com/search",
        Source::Duck => "https://html.duckduckgo.com/html/",
    })
    .map_err(|_| "invalid endpoint".to_owned())?;
    let client = Tools::pinned_client(&url).await.map_err(|_| "DNS or address policy".to_owned())?;
    let req = match source {
        Source::Searx(_) => {
            let path = url.path().trim_end_matches('/');
            if !path.ends_with("/search") {
                url.set_path(&format!("{path}/search"));
            }
            client.get(url).query(&[("q", query), ("format", "json")])
        }
        Source::Tavily(key) => client
            .post(url)
            .bearer_auth(key)
            .json(&json!({"query":query,"max_results":limit})),
        Source::Brave(key) => client
            .get(url)
            .header("X-Subscription-Token", key)
            .query(&[("q", query), ("count", &limit.to_string())]),
        Source::Bing | Source::Duck => client.get(url).query(&[("q", query)]).header(
            "User-Agent",
            "Mozilla/5.0 (compatible; Lyon/0.11; web search)",
        ),
    };
    // Never propagate request diagnostics, response error bodies or provider URLs.
    let mut response = req.send().await.map_err(|e| if e.is_timeout() { "timeout" } else { "connection failed" }.to_owned())?;
    // Bing routes some regions to cn.bing.com. Rebuild the public request
    // on a fresh pinned client. Never forward credentials or follow arbitrary URLs.
    if matches!(source, Source::Bing)
        && response.status().is_redirection()
        && response.headers().get("location")
            .and_then(|s| s.to_str().ok())
            .is_some_and(|s| s.starts_with("https://cn.bing.com/search?"))
    {
        let url = web_url("https://cn.bing.com/search").map_err(|_| "invalid endpoint".to_owned())?;
        response = Tools::pinned_client(&url).await.map_err(|_| "regional DNS or address policy".to_owned())?
            .get(url)
            .query(&[("q", query)])
            .header("User-Agent", "Mozilla/5.0 (compatible; Lyon; web search)")
            .send().await.map_err(|_| "regional connection failed".to_owned())?;
    }
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    web_body(response).await.map_err(|_| "unreadable response".to_owned())
}

fn href_attr(mut attrs: &str) -> Option<&str> {
    while !attrs.is_empty() {
        attrs = attrs.trim_start_matches(|c: char| c.is_ascii_whitespace() || matches!(c, '/' | '>'));
        let end = attrs
            .find(|c: char| c.is_ascii_whitespace() || matches!(c, '=' | '/' | '>'))
            .unwrap_or(attrs.len());
        let (name, rest) = attrs.split_at(end);
        let tail = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let Some(tail) = tail.strip_prefix('=') else {
            attrs = tail;
            continue;
        };
        let tail = tail.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let Some(quote @ ('\'' | '"')) = tail.chars().next() else {
            let end = tail
                .find(|c: char| c.is_ascii_whitespace() || c == '>')
                .unwrap_or(tail.len());
            attrs = &tail[end..];
            continue;
        };
        let (value, rest) = tail[1..].split_once(quote)?;
        if name.eq_ignore_ascii_case("href") {
            return Some(value);
        }
        attrs = rest;
    }
    None
}

fn raw_text(name: &str) -> bool {
    ["script", "style", "textarea", "title"]
        .into_iter()
        .any(|raw| name.eq_ignore_ascii_case(raw))
}

#[cfg(test)]
thread_local! {
    static CLOSING_SCAN_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn count_closing_scan(bytes: usize) {
    CLOSING_SCAN_BYTES.with(|count| count.set(count.get() + bytes));
}

#[cfg(test)]
fn closing_scan_bytes() -> usize {
    CLOSING_SCAN_BYTES.with(|count| count.get())
}

fn closing_a(html: &str) -> Option<(&str, &str)> {
    #[cfg(test)]
    CLOSING_SCAN_BYTES.with(|count| count.set(0));
    let mut from = 0;
    while let Some(at) = html[from..].find('<') {
        let start = from + at;
        let tail = &html[start..];
        if let Some(after) = comment_end(tail) {
            #[cfg(test)]
            count_closing_scan(tail.len() - after.len());
            from = html.len() - after.len();
            continue;
        }
        let Some(tag) = tag_at(tail) else {
            #[cfg(test)]
            count_closing_scan(1);
            from = start + 1;
            continue;
        };
        #[cfg(test)]
        count_closing_scan(tag.end);
        let after_tag = &tail[tag.end..];
        if !tag.closing {
            let after = if tag.delimited && raw_text(tag.name) {
                let after = super::raw_end(after_tag, tag.name).unwrap_or_default();
                #[cfg(test)]
                count_closing_scan(after_tag.len() - after.len());
                after
            } else {
                after_tag
            };
            from = html.len() - after.len();
            continue;
        }
        if tag.delimited
            && tag.name.eq_ignore_ascii_case("a")
            && tail.as_bytes().get(tag.end - 1) == Some(&b'>')
        {
            let close = &tail[2 + tag.name.len()..tag.end - 1];
            if close.bytes().all(|b| b.is_ascii_whitespace()) {
                return Some((&html[..start], after_tag));
            }
        }
        from = html.len() - after_tag.len();
    }
    None
}

fn site_links(base: &Url, html: &str, query: &str, limit: usize) -> Vec<String> {
    let terms: Vec<_> = query.split_whitespace().filter(|s| !s.starts_with("site:") && s.len() >= 3)
        .take(12).map(str::to_lowercase).collect();
    let mut hits = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut rest = html;
    while let Some(at) = rest.find('<') {
        rest = &rest[at..];
        if let Some(after) = comment_end(rest) {
            rest = after;
            continue;
        }
        let Some(tag) = tag_at(rest) else {
            rest = &rest[1..];
            continue;
        };
        let (open, after) = rest.split_at(tag.end);
        rest = after;
        if !tag.delimited {
            continue;
        }
        if !tag.closing && raw_text(tag.name) {
            rest = super::raw_end(rest, tag.name).unwrap_or_default();
            continue;
        }
        if tag.closing || !tag.name.eq_ignore_ascii_case("a") {
            continue;
        }
        let Some(path) = href_attr(&open[1 + tag.name.len()..]) else { continue };
        let Some((text, after)) = closing_a(rest) else { break };
        rest = after;
        let Ok(url) = base.join(&decode_entities(path)) else { continue };
        if url.origin() != base.origin() || url.path() == "/" || credential_bearing(url.as_str(), None)
            || destination(url.as_str()).as_ref() != Some(&url)
        {
            continue;
        }
        let title = html_to_text(text).replace(['\r','\n'], " ");
        let lower = title.to_lowercase();
        let score = terms.iter().filter(|t| lower.contains(t.as_str())).count();
        if score > 0 && seen.insert(url.clone()) {
            let label: String = redact_shapes(&title).chars().take(200).collect();
            hits.push((std::cmp::Reverse(score), format!("{label}\n   {url}")));
        }
    }
    hits.sort_by_key(|x| x.0);
    hits.into_iter().take(limit).enumerate().map(|(i, (_, hit))| format!("{}. {hit}", i+1)).collect()
}

#[cfg(test)]
async fn search<'a, F: Future<Output = Result<Vec<u8>, String>>>(
    sources: impl IntoIterator<Item = Source<'a>>, limit: usize, fetch: impl FnMut(Source<'a>) -> F,
) -> crate::Result<String> {
    search_scoped(sources, limit, None, fetch).await
}

async fn search_scoped<'a, F: Future<Output = Result<Vec<u8>, String>>>(
    sources: impl IntoIterator<Item = Source<'a>>,
    limit: usize,
    site: Option<&str>,
    mut fetch: impl FnMut(Source<'a>) -> F,
) -> crate::Result<String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    let mut failures = Vec::new();
    for source in sources {
        let key = match source {
            Source::Searx("") | Source::Tavily("") | Source::Brave("") => continue,
            Source::Tavily(key) | Source::Brave(key) => Some(key),
            _ => None,
        };
        let provider = match source {
            Source::Searx(_) => "Searx",
            Source::Tavily(_) => "Tavily",
            Source::Brave(_) => "Brave",
            Source::Bing => "Bing",
            Source::Duck => "DuckDuckGo",
        };
        let now = tokio::time::Instant::now();
        if now >= deadline {
            failures.push("search budget exhausted".into());
            break;
        }
        let until = deadline.min(now + Duration::from_secs(4));
        let body = match tokio::time::timeout_at(until, fetch(source)).await {
            Ok(Ok(body)) => body,
            failure => {
                let reason = match failure {
                    Ok(Err(reason)) => reason,
                    _ => "timeout".to_owned(),
                };
                failures.push(format!("{provider}: {reason}"));
                continue;
            }
        };
        let mut results = Vec::new();
        let mut add = |title: &str, link: &str, snippet: &str| {
            let Some(url) = destination(link) else {
                return false;
            };
            if site.is_some_and(|host| !url.host_str().is_some_and(|h| h.eq_ignore_ascii_case(host))) {
                return false;
            }
            if title.trim().is_empty() || credential_bearing(url.as_str(), key) {
                return false;
            }
            let clean = |s: &str, n| {
                let line = html_to_text(s).replace('\n', " ");
                redact_shapes(&redact(&line, key))
                    .chars()
                    .take(n)
                    .collect::<String>()
            };
            results.push(format!(
                "{}. {}\n   {}\n   {}",
                results.len() + 1,
                clean(title, 200),
                url,
                clean(snippet, 500)
            ));
            results.len() == limit
        };
        match source {
            Source::Bing | Source::Duck => html_results(&String::from_utf8_lossy(&body), &mut add),
            _ => {
                let Ok(data) = serde_json::from_slice::<Value>(&body) else {
                    failures.push(format!("{provider}: invalid JSON"));
                    continue;
                };
                let (rows, field) = if matches!(source, Source::Brave(_)) {
                    (&data["web"]["results"], "description")
                } else {
                    (&data["results"], "content")
                };
                if let Some(rows) = rows.as_array() {
                    for row in rows {
                        if add(
                            row["title"].as_str().unwrap_or_default(),
                            row["url"].as_str().unwrap_or_default(),
                            row[field].as_str().unwrap_or_default(),
                        ) {
                            break;
                        }
                    }
                }
            }
        }
        if !results.is_empty() {
            return Ok(results.join("\n\n"));
        }
        failures.push(format!("{provider}: no usable matches"));
    }
    Err(format!("web_search: no usable results from search providers ({})", failures.join("; ")).into())
}

// Bing wraps destinations as u=a1<base64url>; DuckDuckGo uses a percent-encoded uddg.
fn destination(link: &str) -> Option<Url> {
    let mut url = if link.starts_with("//") || link.starts_with("/l/?") {
        Url::parse("https://duckduckgo.com").ok()?.join(link).ok()?
    } else {
        Url::parse(link).ok()?
    };
    let param = |name| {
        url.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    match url.host_str()? {
        "duckduckgo.com" | "www.duckduckgo.com" | "html.duckduckgo.com"
            if url.path().starts_with("/l/") =>
        {
            url = Url::parse(&param("uddg")?).ok()?;
        }
        "bing.com" | "www.bing.com" | "cn.bing.com" if url.path().starts_with("/ck/") => {
            let u = param("u")?;
            let mut bytes = Vec::new();
            let (mut buf, mut bits) = (0u16, 0);
            for b in u.strip_prefix("a1")?.trim_end_matches('=').bytes() {
                let digit = match b {
                    b'A'..=b'Z' => b - b'A',
                    b'a'..=b'z' => b - b'a' + 26,
                    b'0'..=b'9' => b - b'0' + 52,
                    b'-' | b'+' => 62,
                    b'_' | b'/' => 63,
                    _ => return None,
                };
                buf = (buf << 6) | digit as u16;
                bits += 6;
                if bits >= 8 {
                    bits -= 8;
                    bytes.push((buf >> bits) as u8);
                }
            }
            url = Url::parse(std::str::from_utf8(&bytes).ok()?).ok()?;
        }
        _ => {}
    }
    let host = url.host_str()?.trim_matches(['[', ']']);
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.as_str().len() > super::WEB_URL_LIMIT
        || host == "localhost"
        || host.ends_with(".localhost")
        || host.parse().is_ok_and(|ip| !is_public(ip))
    {
        return None;
    }
    Some(url)
}

fn html_results(mut html: &str, mut add: impl FnMut(&str, &str, &str) -> bool) {
    let mut heading = false;
    let mut pending: Option<(&str, String)> = None;
    while let Some(at) = html.find('<') {
        html = &html[at..];
        if let Some(after) = comment_end(html) {
            html = after;
            continue;
        }
        let Some(tag) = tag_at(html) else {
            html = &html[1..];
            continue;
        };
        let (open, rest) = html.split_at(tag.end);
        html = rest;
        if !tag.delimited {
            continue;
        }
        if tag.name.eq_ignore_ascii_case("h2") {
            heading = !tag.closing;
        }
        if !tag.closing && raw_text(tag.name) {
            html = super::raw_end(html, tag.name).unwrap_or_default();
            continue;
        }
        if tag.closing {
            continue;
        }
        if tag.name.eq_ignore_ascii_case("a") && (heading || open.contains("result__a")) {
            if let Some((title, ref link)) = pending.take()
                && add(title, link, "")
            {
                return;
            }
            let Some(link) = href_attr(&open[1 + tag.name.len()..]) else {
                continue;
            };
            if let Some((title, after)) = closing_a(html) {
                pending = Some((title, decode_entities(link)));
                html = after;
            } else {
                break;
            }
        } else if (tag.name == "p" || open.contains("result__snippet"))
            && let Some((title, link)) = pending.take()
        {
            let (snippet, after) = if tag.name == "p" {
                html.split_once("</p>").unwrap_or_default()
            } else {
                closing_a(html).unwrap_or_default()
            };
            html = after;
            if add(title, &link, snippet) {
                return;
            }
        }
    }
    if let Some((title, link)) = pending {
        add(title, &link, "");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;
    use std::time::Instant;

    #[test]
    fn scoped_search_keeps_authoritative_links_only() {
        let base = Url::parse("https://example.org/").unwrap();
        let html = r#"<a href="/v2">Tool release</a><a href="//other.org/x">Tool release</a><a href="/v2">Tool release</a>"#;
        assert_eq!(site_links(&base, html, "site:example.org Tool", 5), ["1. Tool release\n   https://example.org/v2"]);
    }

    #[test]
    fn site_links_require_real_href_attributes() {
        let base = Url::parse("https://example.org/").unwrap();
        for attrs in [
            r#"data-href="/decoy" href="/guide?lang=en&amp;view=full""#,
            r#"data-href='/decoy' HREF = '/guide?lang=en&amp;view=full'"#,
        ] {
            let html = format!(r#"<a {attrs}>Tool guide</a><a xhref="/other">Tool other</a>"#);
            assert_eq!(
                site_links(&base, &html, "site:example.org Tool", 5),
                ["1. Tool guide\n   https://example.org/guide?lang=en&view=full"]
            );
        }
    }

    #[test]
    fn html_results_require_real_href_attributes() {
        let mut found = Vec::new();
        html_results(
            r#"<h2><a data-href="https://example.org/decoy" HREF = 'https://example.org/guide?lang=en&amp;view=full'>Tool guide</a></h2>"#,
            |title, link, _| {
                found.push((title.to_owned(), link.to_owned()));
                false
            },
        );
        assert_eq!(
            found,
            [("Tool guide".to_owned(), "https://example.org/guide?lang=en&view=full".to_owned())]
        );
    }

    fn non_content_anchor_fragments() -> Vec<String> {
        let anchor = r#"<a HREF = "https://example.org/ghost">Tool</a>"#;
        let mut fragments = vec![
            format!("<!-- note > {anchor} -->"),
            format!("<!-- {anchor} -->"),
        ];
        for name in ["script", "style", "textarea", "title"] {
            fragments.push(format!("<{name}>const t = '{anchor}';</{name}>"));
            let upper = name.to_ascii_uppercase();
            fragments.push(format!("<{upper}>const t = '{anchor}';</{upper}>"));
        }
        fragments
    }

    #[test]
    fn site_links_skip_comments_and_raw_text() {
        let base = Url::parse("https://example.org/").unwrap();
        for fragment in non_content_anchor_fragments() {
            assert!(
                site_links(&base, &fragment, "site:example.org Tool", 5).is_empty(),
                "{fragment}"
            );
        }
    }

    #[test]
    fn html_results_skip_comments_and_raw_text() {
        for fragment in non_content_anchor_fragments() {
            let mut found = Vec::new();
            html_results(&format!("<h2>{fragment}</h2>"), |_, link, _| {
                found.push(link.to_owned());
                false
            });
            assert!(found.is_empty(), "{fragment}: {found:?}");
        }
    }

    #[test]
    fn html_results_keep_the_result_after_an_uppercase_closer() {
        let mut found = Vec::new();
        html_results(
            r#"<h2><a HREF = "https://example.org/one">Tool one</A></h2><h2><a href="https://example.org/two">Tool two</a></h2>"#,
            |title, link, _| {
                found.push((title.to_owned(), link.to_owned()));
                false
            },
        );
        assert_eq!(
            found,
            [
                ("Tool one".to_owned(), "https://example.org/one".to_owned()),
                ("Tool two".to_owned(), "https://example.org/two".to_owned()),
            ]
        );
    }

    #[test]
    fn site_links_accept_anchor_tag_boundaries() {
        let base = Url::parse("https://example.org/").unwrap();
        for html in [
            "<a\nhref=\"/guide\">Tool guide</a>",
            "<A HREF=\"/guide\">Tool guide</A>",
            "<A HREF=\"/guide\">Tool guide</A >",
        ] {
            assert_eq!(
                site_links(&base, html, "site:example.org Tool", 5),
                ["1. Tool guide\n   https://example.org/guide"]
            );
        }
    }

    #[test]
    fn html_results_accept_anchor_tag_boundaries() {
        for anchor in [
            "<a\nhref=\"https://example.org/guide\">Tool guide</a>",
            "<A HREF=\"https://example.org/guide\">Tool guide</A>",
            "<A HREF=\"https://example.org/guide\">Tool guide</A >",
        ] {
            let mut found = Vec::new();
            html_results(&format!("<h2>{anchor}</h2>"), |title, link, _| {
                found.push((title.to_owned(), link.to_owned()));
                false
            });
            assert_eq!(
                found,
                [("Tool guide".to_owned(), "https://example.org/guide".to_owned())]
            );
        }
    }

    fn assert_link_in_both_scanners(html: &str, link: &str, title: &str) {
        let base = Url::parse("https://example.org/").unwrap();
        let url = base.join(link).unwrap().to_string();
        assert_eq!(
            site_links(&base, html, "site:example.org Tool", 5),
            [format!("1. {title}\n   {url}")]
        );
        let mut found = Vec::new();
        html_results(&format!("<h2>{html}</h2>"), |got_title, got_link, _| {
            found.push((html_to_text(got_title).replace('\n', " "), got_link.to_owned()));
            false
        });
        assert_eq!(found, [(title.to_owned(), link.to_owned())]);
    }

    fn assert_no_link_in_both_scanners(html: &str) {
        let base = Url::parse("https://example.org/").unwrap();
        assert!(site_links(&base, html, "site:example.org Tool", 5).is_empty(), "{html}");
        let mut found = Vec::new();
        html_results(&format!("<h2>{html}</h2>"), |title, link, _| {
            found.push((title.to_owned(), link.to_owned()));
            false
        });
        assert!(found.is_empty(), "{html}: {found:?}");
    }

    #[test]
    fn closing_a_ignores_a_closer_inside_a_comment() {
        assert_link_in_both_scanners(
            r#"<a href="https://example.org/guide"><!-- </A > -->Tool guide</a>"#,
            "https://example.org/guide",
            "Tool guide",
        );
    }

    #[test]
    fn closing_a_ignores_a_closer_inside_a_quoted_attribute() {
        assert_link_in_both_scanners(
            r#"<a href="/guide"><span title="</A >">Tool guide</span></a>"#,
            "/guide",
            "Tool guide",
        );
    }

    #[test]
    fn tag_name_requires_a_delimiter() {
        for html in [
            r#"<a:widget HREF="/ghost">Tool</a:widget></a>"#,
            r#"<abbr HREF="/ghost">Tool</abbr>"#,
            r#"<article HREF="/ghost">Tool</article>"#,
            r#"<a1 HREF="/ghost">Tool</a1>"#,
        ] {
            assert_no_link_in_both_scanners(html);
        }
    }

    #[test]
    fn raw_text_opener_requires_a_name_boundary() {
        assert_link_in_both_scanners(
            r#"<script:widget></script:widget><a href="/guide">Tool</a>"#,
            "/guide",
            "Tool",
        );
    }

    #[test]
    fn empty_comment_closes_abruptly() {
        for html in [
            r#"<!--><a href="/guide">Tool</a>"#,
            r#"<!---><a href="/guide">Tool</a>"#,
        ] {
            assert_link_in_both_scanners(html, "/guide", "Tool");
        }
        assert_no_link_in_both_scanners(r#"<!-- x -- y > <a href="/ghost">Tool</a> -->"#);
    }

    #[test]
    fn raw_text_block_ends_at_the_real_gt_of_its_end_tag() {
        // A quoted attribute value on the end tag may hold `>`.
        assert_no_link_in_both_scanners(
            r#"<script></script data-note="><a HREF='/ghost'>Tool</a>">"#,
        );
        // The scan resumes after the end tag's real `>`.
        assert_link_in_both_scanners(
            r#"<script></script data-note="><a HREF='/ghost'>Tool</a>"><a href="/guide">Tool guide</a>"#,
            "/guide",
            "Tool guide",
        );
    }

    #[test]
    fn abrupt_comment_inside_an_anchor_keeps_the_title() {
        for html in [
            r#"<a href="/guide"><!-->Tool guide</a>"#,
            r#"<a href="/guide"><!--->Tool guide</a>"#,
        ] {
            assert_link_in_both_scanners(html, "/guide", "Tool guide");
        }
    }

    #[tokio::test]
    async fn provider_output_keeps_the_title_and_drops_the_link_behind_the_end_tag() {
        let html = br#"<h2><a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.org%2Fdoc&amp;rut=x"><!-->A &amp; B</a></h2><script></script data-note="><a class="result__a" href='//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.org%2Fghost&amp;rut=x'>Ghost</a>">"#;
        let result = search([Source::Duck], 5, |_| ready(Ok(html.to_vec())))
            .await
            .unwrap();
        assert_eq!(result, "1. A & B\n   https://example.org/doc\n   ");
    }

    #[test]
    fn closing_scan_is_linear_in_a_comment() {
        let body = format!(
            "<!-- {}{}-->Tool</a>",
            "</b ".repeat(20_000),
            "x".repeat(120 * 1024)
        );
        let result = closing_a(&body);
        let scanned = closing_scan_bytes();
        assert!(
            scanned <= body.len() * 2,
            "scanned {scanned} bytes for {} bytes of input",
            body.len()
        );
        let (title, after) = result.unwrap();
        assert_eq!(html_to_text(title), "Tool");
        assert_eq!(after, "");
    }

    #[test]
    fn closing_scan_is_linear_in_raw_text() {
        // Every `</b ` inside the script is a candidate its name rejects at a bounded cost;
        // only the real closer gets its quote-aware `>` scanned.
        let body = format!(
            "<script>{}{}</script>Tool</a>",
            "</b ".repeat(40_000),
            "x".repeat(120 * 1024)
        );
        let started = Instant::now();
        let (title, after) = closing_a(&body).unwrap();
        let elapsed = started.elapsed();
        assert_eq!((html_to_text(title), after), ("Tool".to_owned(), ""));
        assert!(
            elapsed < Duration::from_secs(5),
            "scanned {} bytes in {elapsed:?}",
            body.len()
        );
    }

    #[tokio::test]
    async fn reports_provider_failures_without_keys_or_response_bodies() {
        let err = search([Source::Brave("test-key"), Source::Duck], 2, |source| {
            ready(match source {
                Source::Brave(_) => Err("HTTP 429".to_owned()),
                _ => Ok(b"private-body".to_vec()),
            })
        }).await.unwrap_err().to_string();
        assert!(err.contains("Brave: HTTP 429") && err.contains("DuckDuckGo: no usable matches"));
        assert!(!err.contains("test-key") && !err.contains("private-body"));
    }

    #[tokio::test]
    async fn fallback_on_failure_empty_and_challenge() {
        let sources = [
            Source::Searx("https://example.org"),
            Source::Tavily("token"),
            Source::Brave(""),
            Source::Bing,
            Source::Duck,
        ];
        let mut calls = 0;
        let result = search(sources, 5, |source| {
            calls += 1;
            ready(match source {
                Source::Searx(_) => Err("timeout".into()),
                Source::Tavily(_) => Ok(br#"{"results":[]}"#.to_vec()),
                Source::Brave(_) => panic!("missing key"),
                Source::Bing => Ok(b"<p>challenge</p>".to_vec()),
                Source::Duck => Ok(br#"<a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.org%2Fdoc&amp;rut=xx">A &amp; B</a><a class="result__snippet">Read <b>this</b></a>"#.to_vec()),
            })
        }).await.unwrap();
        assert_eq!(calls, 4);
        assert_eq!(result, "1. A & B\n   https://example.org/doc\n   Read this");
    }

    #[tokio::test]
    async fn json_shapes_limits_and_secrets() {
        for source in [
            Source::Searx("https://example.org"),
            Source::Tavily("secret"),
            Source::Brave("secret"),
        ] {
            let result = search([source, Source::Bing], 1, |source| {
                let data = match source {
                    Source::Brave(_) => json!({"web":{"results":[{"title":"Page", "url":"https://example.org/", "description":"secret info"}]}}),
                    Source::Searx(_) | Source::Tavily(_) => json!({"results":[
                        {"title":"Bad", "url":"https://user:secret@example.org"},
                        {"title":"Page", "url":"https://example.org/", "content":"info"},
                        {"title":"Extra", "url":"https://example.org/2"}]}),
                    _ => panic!("must stop on success"),
                };
                ready(Ok(data.to_string().into_bytes()))
            }).await.unwrap();
            assert!(result.starts_with("1. Page\n   https://example.org/\n   "));
            assert!(result.ends_with("info"));
            assert!(!result.contains("secret"));
        }
    }

    #[tokio::test]
    async fn bing_links_and_blocked_endpoints() {
        let html = br#"<li class="b_algo"><h2><a href='https://www.bing.com/ck/a?x=1&amp;u=a1aHR0cHM6Ly9leGFtcGxlLmNvbQ'>Site</a></h2><p>Summary</p></li>"#;
        let result = search([Source::Bing], 5, |_| ready(Ok(html.to_vec())))
            .await
            .unwrap();
        assert_eq!(result, "1. Site\n   https://example.com/\n   Summary");
        for url in [
            "http://example.org",
            "https://127.0.0.1",
            "https://[::1]",
            "https://user:pass@example.org",
        ] {
            assert!(request(Source::Searx(url), "query", 5).await.is_err());
        }
    }
}
