use crate::{arguments, cancelled, invalid};
use htmd::{HtmlToMarkdown, Node};
use markup5ever_rcdom::NodeData;
use paper_core::tool::ToolResult;
use reqwest::{Client, Response, Url};
use serde::Deserialize;
use serde_json::json;
use std::{rc::Rc, time::Duration};
use tokio_util::sync::CancellationToken;

const TIMEOUT: Duration = Duration::from_secs(25);
const MAX_REDIRECTS: usize = 5;
const MAX_BYTES: usize = 512 * 1024;
const MAX_MARKDOWN: usize = 30_000;
const MAX_RESULTS: usize = 10;

#[derive(Clone)]
pub struct WebTools {
    fetch: Client,
    search: Client,
    brave: Option<(Url, Option<String>)>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fetch {
    url: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    query: String,
}

impl WebTools {
    pub fn new(brave: Option<(Url, Option<String>)>) -> Result<Self, reqwest::Error> {
        Ok(Self {
            fetch: Client::builder()
                .timeout(TIMEOUT)
                .redirect(reqwest::redirect::Policy::custom(|attempt| {
                    if attempt.previous().len() > MAX_REDIRECTS || !allowed(attempt.url()) {
                        attempt.error("Redirect limit or URL policy exceeded")
                    } else {
                        attempt.follow()
                    }
                }))
                .build()?,
            search: Client::builder()
                .timeout(TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            brave,
        })
    }

    pub async fn dispatch(&self, name: &str, args: &str, cancel: &CancellationToken) -> ToolResult {
        let Ok(args) = serde_json::from_str(args) else {
            return invalid("Expected valid JSON arguments");
        };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return cancelled(),
            result = async {
                match name {
                    "web.fetch" => self.fetch(arguments(args)?).await,
                    "web.search" => self.search(arguments(args)?).await,
                    _ => unreachable!(),
                }
            } => result,
        };
        result.unwrap_or_else(|error| error)
    }

    async fn fetch(&self, args: Fetch) -> Result<ToolResult, ToolResult> {
        let url = Url::parse(&args.url)
            .ok()
            .filter(allowed)
            .ok_or_else(|| invalid("Expected an HTTP(S) URL without credentials"))?;
        let mut response = checked(self.fetch.get(url).send().await)?;
        let url = response.url().clone();
        let mime = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !matches!(
            mime.as_str(),
            "text/html" | "application/xhtml+xml" | "text/plain" | "text/markdown"
        ) {
            return Err(ToolResult::failure(
                "unsupported_content",
                "Expected text or HTML content",
                None,
            ));
        }
        let (body, mut truncated) = read(&mut response).await?;
        let (title, text) = if matches!(mime.as_str(), "text/html" | "application/xhtml+xml") {
            tokio::task::spawn_blocking(move || markdown(&String::from_utf8_lossy(&body)))
                .await
                .map_err(|_| {
                    ToolResult::failure("invalid_document", "HTML could not be converted", None)
                })??
        } else {
            (String::new(), String::from_utf8_lossy(&body).into_owned())
        };
        truncated |= text.len() > MAX_MARKDOWN;
        let text = clip(&text, MAX_MARKDOWN);
        Ok(ToolResult::success(
            json!({"url":url.as_str(),"title":clip(&title,512),"markdown":text,"truncated":truncated}),
        ))
    }

    async fn search(&self, args: Search) -> Result<ToolResult, ToolResult> {
        if args.query.trim().is_empty() || args.query.len() > 4096 {
            return Err(invalid("Expected a nonempty query up to 4096 bytes"));
        }
        let Some((url, key)) = &self.brave else {
            return Err(ToolResult::failure(
                "search_unconfigured",
                "Configure a web search backend in paperd",
                None,
            ));
        };
        let key = key.as_ref().ok_or_else(|| {
            ToolResult::failure(
                "missing_credentials",
                "Brave search credentials are unavailable",
                None,
            )
        })?;
        let request = self
            .search
            .get(url.clone())
            .header("X-Subscription-Token", key)
            .query(&[("q", args.query.as_str()), ("count", "10")]);
        let mut response = checked(request.send().await)?;
        let (body, truncated) = read(&mut response).await?;
        let parsed: BraveResponse = serde_json::from_slice(&body).map_err(|_| {
            ToolResult::failure(
                "invalid_response",
                "Brave returned malformed search results",
                None,
            )
        })?;
        let capped = truncated || parsed.web.results.len() > MAX_RESULTS;
        let result = tokio::task::spawn_blocking(move || normalize_results(parsed.web.results))
            .await
            .map_err(|_| {
                ToolResult::failure(
                    "invalid_response",
                    "Brave results could not be converted",
                    None,
                )
            })?;
        Ok(ToolResult::success(
            json!({"results":result,"truncated":capped}),
        ))
    }
}

fn normalize_results(items: Vec<BraveItem>) -> Vec<serde_json::Value> {
    let mut result = Vec::new();
    for item in items.into_iter().take(MAX_RESULTS) {
        let Some(url) = Url::parse(&item.url).ok().filter(allowed) else {
            continue;
        };
        result.push(json!({
            "title":clip(&plain_snippet(&item.title),512),
            "snippet":clip(&plain_snippet(&item.description),2048),
            "url":url.as_str(),
        }));
    }
    result
}

#[derive(Deserialize)]
struct BraveResponse {
    web: BraveWeb,
}
#[derive(Deserialize)]
struct BraveWeb {
    results: Vec<BraveItem>,
}
#[derive(Deserialize)]
struct BraveItem {
    title: String,
    description: String,
    url: String,
}

fn allowed(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.host().is_some()
        && url.username().is_empty()
        && url.password().is_none()
}

fn checked(response: Result<Response, reqwest::Error>) -> Result<Response, ToolResult> {
    let response = response.map_err(network)?;
    let status = response.status();
    if !status.is_success() {
        let code = if status.as_u16() == 429 {
            "rate_limited"
        } else {
            "http_status"
        };
        return Err(ToolResult::failure(code, format!("HTTP {status}"), None));
    }
    Ok(response)
}

fn network(error: reqwest::Error) -> ToolResult {
    let code = if error.is_timeout() {
        "timeout"
    } else {
        "network_error"
    };
    ToolResult::failure(code, error.without_url().to_string(), None)
}

async fn read(response: &mut Response) -> Result<(Vec<u8>, bool), ToolResult> {
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(network)? {
        let size = chunk.len().min(MAX_BYTES - data.len());
        data.extend_from_slice(&chunk[..size]);
        if size < chunk.len() {
            return Ok((data, true));
        }
    }
    Ok((data, false))
}

fn clip(input: &str, limit: usize) -> &str {
    let mut end = input.len().min(limit);
    while !input.is_char_boundary(end) {
        end -= 1;
    }
    &input[..end]
}

fn markdown(html: &str) -> Result<(String, String), ToolResult> {
    const MAX_TAGS: usize = 16_384;
    const MAX_DEPTH: usize = 128;
    let invalid_document =
        || ToolResult::failure("invalid_document", "HTML is too complex to convert", None);
    if html.bytes().filter(|&byte| byte == b'<').count() > MAX_TAGS {
        return Err(invalid_document());
    }
    let converter = HtmlToMarkdown::builder()
        .skip_tags(vec![
            "head", "script", "style", "nav", "footer", "svg", "noscript", "aside", "form",
        ])
        .build();
    let root = converter
        .html_to_tree(html)
        .map_err(|_| invalid_document())?;
    let mut title = String::new();
    let mut main = None;
    let mut article = None;
    let mut nodes = vec![(root.clone(), 0)];
    while let Some((node, depth)) = nodes.pop() {
        if depth > MAX_DEPTH {
            return Err(invalid_document());
        }
        if let NodeData::Element { name, .. } = &node.data {
            match name.local.as_ref() {
                "title" if title.is_empty() => title = text_content(&node, 512),
                "main" if main.is_none() => main = Some(node.clone()),
                "article" if article.is_none() => article = Some(node.clone()),
                _ => {}
            }
        }
        nodes.extend(
            node.children
                .borrow()
                .iter()
                .rev()
                .cloned()
                .map(|child| (child, depth + 1)),
        );
    }
    // The DOM root owns the descendants even while a handle to a subtree exists.
    let target = main.as_ref().or(article.as_ref()).unwrap_or(&root);
    Ok((title, converter.tree_to_markdown(target)))
}

fn plain_snippet(html: &str) -> String {
    HtmlToMarkdown::new()
        .html_to_tree(clip(html, 8192))
        .map_or_else(|_| String::new(), |root| text_content(&root, 2048))
}

fn text_content(root: &Rc<Node>, limit: usize) -> String {
    let mut result = String::new();
    let mut stack = vec![root.clone()];
    while let Some(node) = stack.pop() {
        if let NodeData::Text { contents } = &node.data {
            let contents = contents.borrow();
            result.push_str(clip(&contents, limit - result.len()));
            if result.len() == limit {
                break;
            }
        }
        stack.extend(node.children.borrow().iter().rev().cloned());
    }
    result.split_whitespace().collect::<Vec<_>>().join(" ")
}
