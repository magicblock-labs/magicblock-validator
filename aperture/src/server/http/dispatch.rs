use crate::{
    RpcResult,
    error::RpcError,
    requests::{JsonHttpRequest, http::RpcHandlers, payload::ResponseErrorPayload},
};
use futures::{StreamExt, stream::FuturesOrdered};
use http_body_util::{BodyExt, Full};
use hyper::{
    Method, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::{
        ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
        ACCESS_CONTROL_MAX_AGE, CONTENT_TYPE, HeaderName, HeaderValue,
    },
};
use json::Value;
use std::{convert::Infallible, sync::Arc};
use tracing::error;

const REMOTE_ACCOUNT_CLAIMS_HEADER: HeaderName =
    HeaderName::from_static("x-mb-remote-account-claims");

/// Retains a single body chunk without copying; allocates only for fragmented bodies.
enum RequestBody {
    Empty,
    Single(Bytes),
    Multi(Vec<u8>),
}

impl RequestBody {
    fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Empty => None,
            Self::Single(data) => Some(data),
            Self::Multi(data) => Some(data),
        }
    }
}

enum RpcRequest {
    Single(JsonHttpRequest),
    Multi(Vec<JsonHttpRequest>),
}

/// Distinguishes a missing body from malformed single or batch JSON.
fn parse_body(body: RequestBody) -> RpcResult<RpcRequest> {
    let bytes = body
        .as_bytes()
        .ok_or_else(|| RpcError::invalid_request("missing request body"))?;
    let bytes = bytes.trim_ascii_start();
    if bytes.first() == Some(&b'{') {
        json::from_slice(bytes).map(RpcRequest::Single)
    } else {
        json::from_slice(bytes).map(RpcRequest::Multi)
    }
    .map_err(RpcError::parse_error)
}

/// Collects data frames under the HTTP body limit, ignoring trailers.
async fn extract_bytes(request: Request<Incoming>) -> RpcResult<RequestBody> {
    const MAX_BODY_SIZE: usize = 1024 * 1024;
    let mut body = request.into_body();
    let mut data = RequestBody::Empty;
    while let Some(frame) = body.frame().await {
        let Ok(chunk) = frame?.into_data() else {
            continue;
        };
        // Reject oversized chunks before allocating or extending the body buffer.
        if data.as_bytes().map_or(0, <[u8]>::len) + chunk.len() > MAX_BODY_SIZE {
            return Err(RpcError::invalid_request("request body exceed 1MiB limit"));
        }
        match &mut data {
            RequestBody::Empty => data = RequestBody::Single(chunk),
            RequestBody::Single(first) => {
                let mut buffer = Vec::with_capacity(first.len() + chunk.len());
                buffer.extend_from_slice(first);
                buffer.extend_from_slice(&chunk);
                data = RequestBody::Multi(buffer);
            }
            RequestBody::Multi(buffer) => buffer.extend_from_slice(&chunk),
        }
    }
    Ok(data)
}

pub(super) async fn dispatch(
    handlers: Arc<RpcHandlers>,
    request: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let (body, status, fetches) = if request.method() == Method::OPTIONS {
        (Vec::new(), StatusCode::OK, 0)
    } else {
        match extract_bytes(request).await.and_then(parse_body) {
            Ok(request) => process(&handlers, request).await,
            Err(error) => (error_body(None, &error), error.http_status(), 0),
        }
    };
    let mut response = Response::new(Full::new(body.into()));
    *response.status_mut() = status;
    set_headers(response.headers_mut(), fetches);
    Ok(response)
}

async fn process(handlers: &RpcHandlers, request: RpcRequest) -> (Vec<u8>, StatusCode, u64) {
    match request {
        RpcRequest::Single(request) => {
            let mut fetches = 0;
            match handlers.process(&request, &mut fetches).await {
                Ok(body) => (body, StatusCode::OK, fetches),
                Err(error) => (
                    error_body(Some(&request.id), &error),
                    error.http_status(),
                    fetches,
                ),
            }
        }
        RpcRequest::Multi(requests) => {
            // Poll calls concurrently while assembling responses in request order.
            let mut jobs = FuturesOrdered::new();
            for request in requests {
                jobs.push_back(async move {
                    let mut fetches = 0;
                    let result = handlers.process(&request, &mut fetches).await;
                    (result, fetches, request.id)
                });
            }
            let mut body = vec![b'['];
            let mut fetches = 0;
            while let Some((result, count, id)) = jobs.next().await {
                // Claims remain observable even when a later operation fails.
                fetches += count;
                if body.len() != 1 {
                    body.push(b',');
                }
                let payload = result.unwrap_or_else(|error| error_body(Some(&id), &error));
                body.extend_from_slice(&payload);
            }
            body.push(b']');
            (body, StatusCode::OK, fetches)
        }
    }
}

/// Produces an error envelope, with an explicit fallback if serialization fails.
fn error_body(id: Option<&Value>, error: &RpcError) -> Vec<u8> {
    ResponseErrorPayload::encode(id, error).unwrap_or_else(|error| {
        error!(?error, "failed to serialize RPC error");
        br#"{"jsonrpc":"2.0","error":{"code":-32603,"message":"response serialization failed"},"id":null}"#.to_vec()
    })
}

/// Set CORS/Access control related headers (required by explorers/web apps)
/// and the custom header to count the number of remote account requests
fn set_headers(headers: &mut hyper::HeaderMap, fetches: u64) {
    /// Converts static header values without parsing or allocating.
    const fn hv(v: &'static str) -> HeaderValue {
        HeaderValue::from_static(v)
    }

    headers.insert(REMOTE_ACCOUNT_CLAIMS_HEADER, HeaderValue::from(fetches));
    headers.insert(CONTENT_TYPE, hv("application/json"));
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, hv("*"));
    headers.insert(ACCESS_CONTROL_ALLOW_METHODS, hv("POST, OPTIONS, GET"));
    headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, hv("*"));
    headers.insert(ACCESS_CONTROL_MAX_AGE, hv("86400"));
}
