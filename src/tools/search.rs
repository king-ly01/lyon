use super::{Tools, decode_entities, html_to_text, is_public, tag_at, web_body, web_url};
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

fn site_links(base: &Url, html: &str, query: &str, limit: usize) -> Vec<String> {
    let terms: Vec<_> = query.split_whitespace().filter(|s| !s.starts_with("site:") && s.len() >= 3)
        .take(12).map(str::to_lowercase).collect();
    let mut hits = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for chunk in html.split("<a ").skip(1) {
        let Some((attrs, body)) = chunk.split_once('>') else { continue };
        let Some((_, href)) = attrs.split_once("href=") else { continue };
        let Some(q @ ('"' | '\'')) = href.chars().next() else { continue };
        let Some((path, _)) = href[1..].split_once(q) else { continue };
        let Some((text, _)) = body.split_once("</a>") else { continue };
        let Ok(url) = base.join(&decode_entities(path)) else { continue };
        if url.origin() != base.origin() || url.path() == "/" || credential_bearing(url.as_str(), None)
            || destination(url.as_str()).as_ref() != Some(&url) {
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
        let Some(tag) = tag_at(html) else {
            html = &html[1..];
            continue;
        };
        let (open, rest) = html.split_at(tag.end);
        html = rest;
        if tag.name.eq_ignore_ascii_case("h2") {
            heading = !tag.closing;
        }
        if tag.closing {
            continue;
        }
        if tag.name == "script" || tag.name == "style" {
            html = super::raw_end(html, tag.name).unwrap_or_default();
            continue;
        }
        if tag.name.eq_ignore_ascii_case("a") && (heading || open.contains("result__a")) {
            if let Some((title, ref link)) = pending.take()
                && add(title, link, "")
            {
                return;
            }
            let Some((_, attr)) = open.split_once("href=") else {
                continue;
            };
            let Some(quote @ ('\'' | '"')) = attr.chars().next() else {
                continue;
            };
            let Some((link, _)) = attr[1..].split_once(quote) else {
                continue;
            };
            if let Some((title, after)) = html.split_once("</a>") {
                pending = Some((title, decode_entities(link)));
                html = after;
            } else {
                break;
            }
        } else if (tag.name == "p" || open.contains("result__snippet"))
            && let Some((title, link)) = pending.take()
        {
            let end = if tag.name == "p" { "</p>" } else { "</a>" };
            let (snippet, after) = html.split_once(end).unwrap_or_default();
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

    #[test]
    fn scoped_search_keeps_authoritative_links_only() {
        let base = Url::parse("https://example.org/").unwrap();
        let html = r#"<a href="/v2">Tool release</a><a href="//other.org/x">Tool release</a><a href="/v2">Tool release</a>"#;
        assert_eq!(site_links(&base, html, "site:example.org Tool", 5), ["1. Tool release\n   https://example.org/v2"]);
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
