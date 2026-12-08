use hyper::body::Bytes;
use json::Value;
use mbv_core::Slot;
use serde::Serialize;
use solana_rpc_client_api::response::{Response, RpcResponseContext};

use crate::{RpcResult, error::RpcError, requests::SubscriptionId};

fn encode_json(value: impl Serialize) -> RpcResult<Vec<u8>> {
    json::to_vec(&value)
        .map_err(|error| RpcError::internal(format!("response serialization failed: {error}")))
}

/// Represents a JSON-RPC 2.0 Notification object, used for pub/sub updates.
/// It is generic over the type of the result payload.
#[derive(Serialize)]
pub(crate) struct NotificationPayload<T> {
    jsonrpc: &'static str,
    method: &'static str,
    params: NotificationParams<T>,
}

/// Represents a successful JSON-RPC 2.0 Response object.
/// It is generic over the type of the result payload.
#[derive(Serialize)]
pub(crate) struct ResponsePayload<'id, R> {
    jsonrpc: &'static str,
    result: R,
    id: &'id Value,
}

/// Represents a JSON-RPC 2.0 Error Response object.
#[derive(Serialize)]
pub(crate) struct ResponseErrorPayload<'id> {
    jsonrpc: &'static str,
    error: &'id RpcError,
    /// The request ID, serialized as `null` when it could not be read (e.g. parse errors).
    id: Option<&'id Value>,
}

/// The `params` field of a pub/sub notification, containing the result and subscription ID.
#[derive(Serialize)]
struct NotificationParams<R> {
    result: R,
    subscription: SubscriptionId,
}

impl<T: Serialize> NotificationPayload<Response<T>> {
    /// Serializes a notification that includes a standard `context` object (with a `slot`).
    /// Returns the raw `Bytes` suitable for sending over a WebSocket.
    pub(crate) fn encode(
        value: T,
        slot: u64,
        method: &'static str,
        subscription: SubscriptionId,
    ) -> RpcResult<Bytes> {
        let context = RpcResponseContext { slot, api_version: None };
        Self::encode_no_context(Response { value, context }, method, subscription)
    }
}

impl<T: Serialize> NotificationPayload<T> {
    /// Serializes a notification for results that do not require a `context` object.
    /// Returns the raw `Bytes` suitable for sending over a WebSocket.
    pub(crate) fn encode_no_context(
        result: T,
        method: &'static str,
        subscription: SubscriptionId,
    ) -> RpcResult<Bytes> {
        let params = NotificationParams { result, subscription };
        let notification = Self { jsonrpc: "2.0", method, params };
        encode_json(notification).map(Bytes::from)
    }
}

impl<'id> ResponseErrorPayload<'id> {
    pub(crate) fn encode(id: Option<&'id Value>, error: &'id RpcError) -> RpcResult<Vec<u8>> {
        encode_json(Self { jsonrpc: "2.0", error, id })
    }
}

impl<'id, T: Serialize> ResponsePayload<'id, Response<T>> {
    pub(crate) fn encode(id: &'id Value, value: T, slot: Slot) -> RpcResult<Vec<u8>> {
        let context = RpcResponseContext { slot, api_version: None };
        Self::encode_no_context(id, Response { value, context })
    }
}

impl<'id, T: Serialize> ResponsePayload<'id, T> {
    pub(crate) fn encode_no_context(id: &'id Value, result: T) -> RpcResult<Vec<u8>> {
        encode_json(Self { jsonrpc: "2.0", id, result })
    }
}

#[cfg(test)]
mod tests {
    use json::JsonValueTrait;

    use super::*;

    fn encode_error(id: Option<&Value>) -> Value {
        let body = ResponseErrorPayload::encode(id, &RpcError::internal("boom"))
            .expect("error payload should encode");
        json::from_slice(&body).unwrap()
    }

    #[test]
    fn error_response_without_id_serializes_null() {
        let payload = encode_error(None);
        // The `id` member must be present and `null`, not omitted.
        assert!(payload.get("id").is_some_and(JsonValueTrait::is_null));
        assert!(payload.get("error").is_some());
    }

    #[test]
    fn error_response_keeps_request_id() {
        let id: Value = json::from_str("7").unwrap();
        let payload = encode_error(Some(&id));
        assert_eq!(payload.get("id"), Some(&id));
    }
}
