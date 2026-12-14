//! Read-only web player. Never accept arbitrary sources, resolver arguments or Discord actions.
use crate::{sources::SourceResolver, state::AppState};
use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use std::{sync::LazyLock, time::Duration};
use tokio::sync::Semaphore;

static WORK: Semaphore = Semaphore::const_new(2);
static STREAMS: Semaphore = Semaphore::const_new(12);
static MEDIA: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(6))
        .read_timeout(Duration::from_secs(20))
        .build()
        .expect("web media client")
});

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/v1/web/{operation}",
            get(handle).options(|| async { StatusCode::NO_CONTENT }),
        )
        .route_layer(middleware::from_fn(authorize))
}

async fn authorize(req: Request, next: Next) -> Response {
    let browser = req.headers().contains_key(header::ORIGIN);
    let origin = std::env::var("AXAUDIO_WEB_ORIGIN").unwrap_or_else(|_| "https://amayo.me".into());
    if browser
        && req
            .headers()
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            != Some(origin.as_str())
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let supplied = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "));
    let valid = |name| {
        std::env::var(name).ok().is_some_and(|key| {
            let key = key.trim();
            !key.is_empty()
                && key != "youshallnotpass"
                && !key.eq_ignore_ascii_case("none")
                && Some(key) == supplied
        })
    };
    let mut res = if req.method() == Method::OPTIONS
        || valid("AXAUDIO_WEB_KEY")
        || (!browser && valid("AXAUDIO_PASSWORD"))
    {
        next.run(req).await
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    };
    if browser && let Ok(value) = origin.parse() {
        let h = res.headers_mut();
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, value);
        h.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            "GET, OPTIONS".parse().unwrap(),
        );
        h.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            "authorization, range".parse().unwrap(),
        );
        h.insert(header::VARY, "Origin".parse().unwrap());
    }
    res.headers_mut()
        .insert(header::CACHE_CONTROL, "private, no-store".parse().unwrap());
    res
}

#[derive(Deserialize)]
struct Input {
    q: String,
}

fn video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

fn youtube_url_video_id(input: &str) -> Option<String> {
    let url = reqwest::Url::parse(input).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let allowed = matches!(
        host.as_str(),
        "youtube.com"
            | "www.youtube.com"
            | "m.youtube.com"
            | "music.youtube.com"
            | "youtu.be"
            | "www.youtu.be"
    );
    if !allowed {
        return None;
    }
    let id = SourceResolver::extract_video_id(input)?;
    video_id(&id).then_some(id)
}

async fn handle(
    State(state): State<AppState>,
    Path(op): Path<String>,
    Query(input): Query<Input>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let raw_q = input.q.trim();
    if op == "status" {
        return Ok(Json(serde_json::json!({"version":1})).into_response());
    }
    let search_q: String;
    let q = if op == "search" {
        if raw_q.contains("://") {
            search_q = youtube_url_video_id(raw_q).ok_or(StatusCode::BAD_REQUEST)?;
            search_q.as_str()
        } else {
            if !(2..=120).contains(&raw_q.chars().count()) || raw_q.chars().any(char::is_control) {
                return Err(StatusCode::BAD_REQUEST);
            }
            raw_q
        }
    } else if !matches!(op.as_str(), "related" | "stream") || !video_id(raw_q) {
        return Err(StatusCode::BAD_REQUEST);
    } else {
        raw_q
    };
    state
        .rate_limiter
        .check_resolve(0)
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let work = WORK
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    if op != "stream" {
        let items = if op == "search" {
            state
                .resolver
                .search(q, 8, "youtube", None, None, None)
                .await
                .map(|(_, v)| v)
        } else {
            state.resolver.related_innertube(q, 10).await
        }
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
        let out: Vec<_> = items
            .into_iter()
            .filter_map(|item| {
                let id = SourceResolver::extract_video_id(&item.url)?;
                video_id(&id).then(|| {
                    serde_json::json!({
                        "id": id,
                        "title": item.title,
                        "artist": item.author.unwrap_or_default(),
                        "duration": item.duration_secs,
                    })
                })
            })
            .collect();
        return Ok(Json(out).into_response());
    }
    let permit = STREAMS
        .try_acquire()
        .map_err(|_| StatusCode::TOO_MANY_REQUESTS)?;
    let source = format!("https://www.youtube.com/watch?v={q}");
    let meta = state
        .resolver
        .resolve(&source, None, None, None, None)
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    drop(work);
    let url = reqwest::Url::parse(&meta.stream_url).map_err(|_| StatusCode::BAD_GATEWAY)?;
    if meta.is_live
        || url.scheme() != "https"
        || !url
            .host_str()
            .is_some_and(|h| h.ends_with(".googlevideo.com"))
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let mut request = MEDIA.get(url);
    for (name, value) in meta.stream_headers {
        if matches!(
            name.to_ascii_lowercase().as_str(),
            "user-agent" | "accept" | "accept-language" | "referer" | "origin"
        ) {
            request = request.header(name, value);
        }
    }
    if let Some(range) = headers.get(header::RANGE) {
        let s = range.to_str().map_err(|_| StatusCode::BAD_REQUEST)?;
        if !s.starts_with("bytes=") || s.contains(',') || s.len() > 48 {
            return Err(StatusCode::RANGE_NOT_SATISFIABLE);
        }
        request = request.header(header::RANGE, range.clone());
    }
    let response = request.send().await.map_err(|_| StatusCode::BAD_GATEWAY)?;
    if !response.status().is_success() {
        state.resolver.invalidate_stream(&meta.stream_url);
        return Err(StatusCode::BAD_GATEWAY);
    }
    let mut builder = Response::builder().status(response.status());
    for name in [
        header::CONTENT_TYPE,
        header::CONTENT_LENGTH,
        header::CONTENT_RANGE,
        header::ACCEPT_RANGES,
    ] {
        if let Some(v) = response.headers().get(&name) {
            builder = builder.header(name, v);
        }
    }
    let stream =
        futures_util::stream::try_unfold((response, permit), |(mut r, permit)| async move {
            Ok::<_, reqwest::Error>(r.chunk().await?.map(|chunk| (chunk, (r, permit))))
        });
    builder
        .body(Body::from_stream(stream))
        .map_err(|_| StatusCode::BAD_GATEWAY)
}

#[test]
fn only_video_ids() {
    assert!(video_id("abc-123_456"));
    for invalid in ["https://localhost", "../etc/file", "a?b=1234567", "abc"] {
        assert!(!video_id(invalid));
    }
    assert_eq!(
        youtube_url_video_id("https://www.youtube.com/watch?v=tm0YOk9ERSk").as_deref(),
        Some("tm0YOk9ERSk")
    );
    assert_eq!(
        youtube_url_video_id("https://youtu.be/tm0YOk9ERSk?t=30").as_deref(),
        Some("tm0YOk9ERSk")
    );
    assert_eq!(
        youtube_url_video_id("https://music.youtube.com/watch?v=tm0YOk9ERSk").as_deref(),
        Some("tm0YOk9ERSk")
    );
    assert!(youtube_url_video_id("https://evil.example/watch?v=tm0YOk9ERSk").is_none());
    assert!(youtube_url_video_id("file:///etc/passwd").is_none());
}
