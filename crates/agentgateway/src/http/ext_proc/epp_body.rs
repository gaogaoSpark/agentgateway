//! Request body handling for the endpoint picker (EPP) used by inference routing.
//!
//! The EPP only needs a small subset of the OpenAI-style request body to select a
//! destination. Before the request is handed to ext_proc the body is replaced with a
//! projection containing only those fields. Once ext_proc returns, the client's original
//! body is put back so the upstream receives it untouched; only the header mutations
//! returned by the EPP (such as the destination header) are kept.

use bytes::Bytes;
use http_body::Body;
use serde_json::{Map, Value};

use headers::Header as _;

use super::epp_prefix::{self, PrefixCacheComputer};
use crate::http;

/// Body fields read by the EPP (llm-d inference scheduler / GIE) across the
/// `/chat/completions`, `/completions`, `/embeddings` and `/responses` shapes.
const EPP_BODY_FIELDS: &[&str] = &[
	"model",
	"prompt",
	"messages",
	"tools",
	"tool_choice",
	"input",
	"instructions",
	"max_tokens",
	"max_completion_tokens",
	"max_output_tokens",
	"stream",
	"cache_salt",
];

/// Fields the EPP `gateway-parser` fast path reads when the envelope is present. The prompt
/// content itself (`messages`, `prompt`, `tools`, ...) is only needed by the EPP to
/// tokenize and hash locally, which the envelope makes unnecessary, so it is dropped: the
/// projection then has a small fixed size regardless of prompt length.
const EPP_ENVELOPE_FIELDS: &[&str] = &[
	"model",
	"stream",
	"max_tokens",
	"max_completion_tokens",
	"max_output_tokens",
	"cache_salt",
];

/// Why a request could not be projected. These fail the request: with the projection channel
/// on, a request the gateway cannot reduce to hashes is rejected instead of being shipped to
/// the EPP whole.
#[derive(Debug)]
pub(super) enum ProjectionError {
	/// Reading the client's body failed.
	Read(anyhow::Error),
	/// The client's request is unusable: no body, or a body that is not a JSON object.
	InvalidBody(String),
	/// The body's `Content-Encoding` cannot be decoded.
	Encoding(String),
	/// The body does not fit the gateway buffer, so it cannot be hashed.
	TooLarge(String),
	/// Computing the prefix-cache hashes failed.
	Hash(String),
}

/// The client's request body, held aside while ext_proc sees the projection.
pub(super) struct OriginalBody {
	body: http::Body,
	content_length: Option<http::HeaderValue>,
	content_encoding: Option<http::HeaderValue>,
}

/// Replace the request body with the EPP projection and return the original so it can be
/// restored later.
///
/// When `prefix` is configured, the gateway computes the prefix-cache hashes and embeds them
/// in the projection under [`epp_prefix::ENVELOPE_FIELD`], dropping the prompt content. A
/// compressed body is decompressed for hashing only; the upstream still gets the client's
/// bytes.
///
/// Returns `Ok(None)`, leaving the request untouched, only for a bodyless request whose
/// method does not carry a body. Everything else is either projected or an error, see
/// [`ProjectionError`]: prompt content never reaches the EPP.
pub(super) async fn project_for_epp(
	req: &mut http::Request,
	prefix: Option<&PrefixCacheComputer>,
) -> Result<Option<OriginalBody>, ProjectionError> {
	if req.body().is_end_stream() {
		if matches!(
			*req.method(),
			http::Method::GET | http::Method::HEAD | http::Method::OPTIONS | http::Method::DELETE
		) {
			return Ok(None);
		}
		return Err(ProjectionError::InvalidBody(
			"request body is required".to_string(),
		));
	}
	let content_encoding = req.headers().get(http::header::CONTENT_ENCODING).cloned();
	let limit = http::buffer_limit(req);
	let inspection = http::inspect_body(req)
		.await
		.map_err(ProjectionError::Read)?;
	let http::BodyInspection::Complete(raw) = inspection else {
		// The gateway cannot hold this body in memory, so it cannot hash it.
		return Err(ProjectionError::TooLarge(too_large(limit, "request body")));
	};
	let bytes = if has_content_encoding(req.headers()) {
		let shown = content_encoding
			.as_ref()
			.map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
			.unwrap_or_default();
		let Some(encoding) = content_encoding
			.as_ref()
			.and_then(|value| headers::ContentEncoding::decode(&mut std::iter::once(value)).ok())
		else {
			return Err(ProjectionError::Encoding(format!(
				"invalid Content-Encoding {shown:?}"
			)));
		};
		let body = http::Body::from(raw.clone());
		match http::compression::to_bytes_with_decompression(body, Some(&encoding), limit).await {
			Ok((_, decoded)) => decoded,
			Err(http::compression::Error::LimitExceeded) => {
				return Err(ProjectionError::TooLarge(too_large(
					limit,
					"decompressed request body",
				)));
			},
			Err(http::compression::Error::UnsupportedEncoding) => {
				return Err(ProjectionError::Encoding(format!(
					"unsupported Content-Encoding {shown:?}: only a single gzip, deflate, br or zstd encoding can be decoded"
				)));
			},
			Err(e) => {
				return Err(ProjectionError::Encoding(format!(
					"Content-Encoding {shown:?}: {e}"
				)));
			},
		}
	} else {
		raw
	};
	let mut fields = project(&bytes).map_err(ProjectionError::InvalidBody)?;
	if let Some(prefix) = prefix {
		let envelope = prefix
			.compute(&fields)
			.await
			.map_err(|e| ProjectionError::Hash(format!("{e:#}")))?;
		// With or without hashes, the prompt content stays in the gateway. A request with
		// nothing to hash (no prompt content) goes out as the scalar fields alone.
		fields.retain(|k, _| EPP_ENVELOPE_FIELDS.contains(&k.as_str()));
		if let Some(envelope) = envelope {
			let v = serde_json::to_value(&envelope)
				.map_err(|e| ProjectionError::Hash(format!("cannot encode envelope: {e}")))?;
			fields.insert(epp_prefix::ENVELOPE_FIELD.to_string(), v);
		}
	}
	let projected = serde_json::to_vec(&Value::Object(fields))
		.map(Bytes::from)
		.map_err(|e| ProjectionError::InvalidBody(format!("cannot encode projection: {e}")))?;
	let body = req.body_mut().take_content();
	let content_length = req.headers_mut().remove(http::header::CONTENT_LENGTH);
	// The projection is plain JSON even when the client body was compressed.
	req.headers_mut().remove(http::header::CONTENT_ENCODING);
	req
		.headers_mut()
		.insert(http::header::CONTENT_LENGTH, projected.len().into());
	req.body_mut().replace_bytes(projected);
	Ok(Some(OriginalBody {
		body,
		content_length,
		content_encoding,
	}))
}

/// Put the client's original body (and its `Content-Length`) back on the request, discarding
/// whatever body ext_proc produced. Header mutations applied by ext_proc are preserved.
pub(super) fn restore_original(req: &mut http::Request, original: OriginalBody) {
	req.body_mut().restore_content(original.body);
	req.headers_mut().remove(http::header::CONTENT_LENGTH);
	req.headers_mut().remove(http::header::CONTENT_ENCODING);
	if let Some(encoding) = original.content_encoding {
		req
			.headers_mut()
			.insert(http::header::CONTENT_ENCODING, encoding);
	}
	if let Some(content_length) = original.content_length {
		req
			.headers_mut()
			.insert(http::header::CONTENT_LENGTH, content_length);
	}
}

fn too_large(limit: usize, what: &str) -> String {
	format!(
		"{what} exceeds the gateway buffer limit of {limit} bytes; raise frontend.http.maxBufferSize to at least the largest request size"
	)
}

fn has_content_encoding(headers: &http::HeaderMap) -> bool {
	headers
		.get(http::header::CONTENT_ENCODING)
		.and_then(|v| v.to_str().ok())
		.is_some_and(|v| !v.trim().eq_ignore_ascii_case("identity"))
}

/// Keep only [`EPP_BODY_FIELDS`] from a JSON object body.
fn project(body: &Bytes) -> Result<Map<String, Value>, String> {
	match serde_json::from_slice::<Value>(body) {
		Ok(Value::Object(fields)) => Ok(
			fields
				.into_iter()
				.filter(|(k, _)| EPP_BODY_FIELDS.contains(&k.as_str()))
				.collect(),
		),
		Ok(_) => Err("request body must be a JSON object".to_string()),
		Err(e) => Err(format!("request body is not valid JSON: {e}")),
	}
}

#[cfg(test)]
mod tests {
	use http_body_util::BodyExt;

	use super::*;

	fn request(body: &'static str) -> http::Request {
		let mut req = ::http::Request::builder()
			.method("POST")
			.uri("http://example.com/v1/chat/completions")
			.body(http::Body::from(body))
			.unwrap();
		req
			.headers_mut()
			.insert(http::header::CONTENT_LENGTH, body.len().into());
		req
	}

	#[test]
	fn project_keeps_only_epp_fields() {
		let body = Bytes::from_static(
			br#"{"model":"m","messages":[{"role":"user","content":"hi"}],"temperature":0.7,"top_p":1,"max_tokens":8,"user":"u"}"#,
		);
		let obj = project(&body).unwrap();
		assert_eq!(obj.len(), 3);
		assert_eq!(obj["model"], "m");
		assert_eq!(obj["max_tokens"], 8);
		assert!(obj.contains_key("messages"));
	}

	#[test]
	fn project_rejects_non_object_or_invalid_json() {
		assert!(project(&Bytes::from_static(b"[1,2]")).is_err());
		assert!(project(&Bytes::from_static(b"not json")).is_err());
	}

	#[tokio::test]
	async fn project_then_restore_round_trips_original_body() {
		let original = r#"{"model":"m","prompt":"p","temperature":0.5}"#;
		let mut req = request(original);
		let held = project_for_epp(&mut req, None).await.unwrap().unwrap();

		let projected = req.body().known_bytes().unwrap().clone();
		let projected_json: Value = serde_json::from_slice(&projected).unwrap();
		assert!(projected_json.get("temperature").is_none());
		assert_eq!(
			req.headers()[http::header::CONTENT_LENGTH],
			projected.len().to_string()
		);

		// Simulate ext_proc swapping in its own body and stripping Content-Length.
		req
			.body_mut()
			.replace_bytes(Bytes::from_static(b"from epp"));
		req.headers_mut().remove(http::header::CONTENT_LENGTH);
		req.headers_mut().insert("x-from-epp", "1".parse().unwrap());

		restore_original(&mut req, held);
		assert_eq!(req.headers()["x-from-epp"], "1");
		assert_eq!(
			req.headers()[http::header::CONTENT_LENGTH],
			original.len().to_string()
		);
		let bytes = req.into_body().collect().await.unwrap().to_bytes();
		assert_eq!(bytes, original.as_bytes());
	}

	/// With hashes computed, the prompt content is dead weight for the EPP: the projection
	/// must shrink to the fixed set of scalar fields plus the envelope.
	#[tokio::test]
	async fn envelope_replaces_prompt_content() {
		use std::sync::Arc;
		let pc = PrefixCacheComputer::new(Arc::new(epp_prefix::PrefixCache::default())).unwrap();
		let text = "y".repeat(5000);
		let original = format!(
			r#"{{"model":"m","messages":[{{"role":"user","content":"{text}"}}],"max_tokens":8,"stream":true,"tool_choice":"auto","temperature":0.2}}"#
		);
		let mut req = request(Box::leak(original.clone().into_boxed_str()));
		project_for_epp(&mut req, Some(&pc)).await.unwrap().unwrap();
		let projected = req.body().known_bytes().unwrap().clone();
		let obj: Map<String, Value> = serde_json::from_slice(&projected).unwrap();
		assert!(
			obj.get("messages").is_none(),
			"prompt content must be stripped"
		);
		assert!(obj.get("tool_choice").is_none());
		assert_eq!(obj["model"], "m");
		assert_eq!(obj["max_tokens"], 8);
		assert_eq!(obj["stream"], true);
		assert!(obj.contains_key(epp_prefix::ENVELOPE_FIELD));
		assert!(
			projected.len() < 1024,
			"projection should be small and independent of prompt length, got {}",
			projected.len()
		);
		assert!(projected.len() * 4 < original.len());

		// Tools are hashed by the gateway too, so they are stripped like the rest of the prompt.
		let mut req = request(
			r#"{"model":"m","messages":[{"role":"user","content":"hi"}],"tools":[{"type":"function","function":{"name":"f"}}],"tool_choice":"auto"}"#,
		);
		project_for_epp(&mut req, Some(&pc)).await.unwrap().unwrap();
		let obj: Map<String, Value> =
			serde_json::from_slice(req.body().known_bytes().unwrap()).unwrap();
		assert!(obj.contains_key(epp_prefix::ENVELOPE_FIELD));
		assert!(obj.get("tools").is_none(), "tools must not reach the EPP");
		assert!(obj.get("tool_choice").is_none());
		assert!(obj.get("messages").is_none());

		// Multimodal content is hashed from the asset reference too, so the image and the
		// surrounding prompt are stripped like any other chat request.
		let mut req = request(
			r#"{"model":"m","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,AAA"}}]}]}"#,
		);
		project_for_epp(&mut req, Some(&pc)).await.unwrap().unwrap();
		let obj: Map<String, Value> =
			serde_json::from_slice(req.body().known_bytes().unwrap()).unwrap();
		assert!(obj.contains_key(epp_prefix::ENVELOPE_FIELD));
		assert!(obj.get("messages").is_none());

		// When hashing itself fails (here /render is unreachable) the request fails; the
		// prompt is not handed to the EPP instead.
		let failing = epp_prefix::PrefixCache {
			tokenizer_url: "http://127.0.0.1:1".into(),
			disable_precise: false,
			..Default::default()
		};
		let failing = PrefixCacheComputer::new(std::sync::Arc::new(failing)).unwrap();
		let mut req = request(r#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#);
		assert!(matches!(
			project_for_epp(&mut req, Some(&failing)).await,
			Err(ProjectionError::Hash(_))
		));

		// Nothing to hash: only the scalar fields go out, never the remaining content.
		let mut req = request(
			r#"{"model":"m","max_tokens":4,"messages":[{"tool_calls":[{"id":"big"}]}],"tool_choice":"auto"}"#,
		);
		project_for_epp(&mut req, Some(&pc)).await.unwrap().unwrap();
		let obj: Map<String, Value> =
			serde_json::from_slice(req.body().known_bytes().unwrap()).unwrap();
		assert_eq!(obj.len(), 2, "{obj:?}");
		assert!(obj.contains_key("model") && obj.contains_key("max_tokens"));
	}

	/// A gzip request body must still be projected: the EPP cannot parse compressed bytes, and
	/// shipping them whole is what fails large requests with "no more response messages".
	#[tokio::test]
	async fn compressed_body_is_projected_and_restored() {
		use std::sync::Arc;
		let pc = PrefixCacheComputer::new(Arc::new(epp_prefix::PrefixCache::default())).unwrap();
		let original =
			r#"{"model":"m","messages":[{"role":"user","content":"hello compressed world"}]}"#;
		let gz = crate::http::compression::encode_body(original.as_bytes(), "gzip")
			.await
			.unwrap();
		let mut req = ::http::Request::builder()
			.method("POST")
			.uri("http://example.com/v1/chat/completions")
			.body(http::Body::from(gz.clone()))
			.unwrap();
		req
			.headers_mut()
			.insert(http::header::CONTENT_ENCODING, "gzip".parse().unwrap());
		req
			.headers_mut()
			.insert(http::header::CONTENT_LENGTH, gz.len().into());

		let held = project_for_epp(&mut req, Some(&pc)).await.unwrap().unwrap();
		assert!(
			req.headers().get(http::header::CONTENT_ENCODING).is_none(),
			"the projection is plain JSON"
		);
		let obj: Map<String, Value> =
			serde_json::from_slice(req.body().known_bytes().unwrap()).unwrap();
		assert!(obj.contains_key(epp_prefix::ENVELOPE_FIELD));
		assert!(obj.get("messages").is_none());

		// The client's compressed body and header come back for the upstream call.
		restore_original(&mut req, held);
		assert_eq!(req.headers()[http::header::CONTENT_ENCODING], "gzip");
		let restored = req.into_body().collect().await.unwrap().to_bytes();
		assert_eq!(restored, gz);
	}

	/// Requests that cannot be projected are rejected rather than shipped to the EPP whole.
	#[tokio::test]
	async fn unprojectable_requests_are_errors() {
		// A bodyless GET (for example /v1/models) has nothing to project.
		let mut get = ::http::Request::builder()
			.method("GET")
			.body(http::Body::empty())
			.unwrap();
		assert!(project_for_epp(&mut get, None).await.unwrap().is_none());

		// A bodyless POST is a client error.
		let mut post = ::http::Request::builder()
			.method("POST")
			.body(http::Body::empty())
			.unwrap();
		assert!(matches!(
			project_for_epp(&mut post, None).await,
			Err(ProjectionError::InvalidBody(_))
		));

		// So is a body that is not a JSON object.
		for body in ["not json", "[1,2]", "\"text\""] {
			let mut req = request(body);
			assert!(
				matches!(
					project_for_epp(&mut req, None).await,
					Err(ProjectionError::InvalidBody(_))
				),
				"{body}"
			);
		}

		// Encodings the gateway cannot decode: corrupt data, several encodings, unknown ones.
		for encoding in ["gzip", "gzip, br", "compress"] {
			let mut req = request(r#"{"model":"m"}"#);
			req
				.headers_mut()
				.insert(http::header::CONTENT_ENCODING, encoding.parse().unwrap());
			let err = project_for_epp(&mut req, None).await;
			let Err(ProjectionError::Encoding(reason)) = err else {
				panic!("{encoding}: expected an encoding error");
			};
			assert!(reason.contains(encoding), "{reason}");
		}

		// A body over the gateway buffer limit cannot be hashed, compressed or not.
		let mut req = request(r#"{"model":"m","prompt":"0123456789012345678901234567890123456789"}"#);
		req.extensions_mut().insert(http::BufferLimit::new(16));
		let Err(ProjectionError::TooLarge(reason)) = project_for_epp(&mut req, None).await else {
			panic!("expected a too-large error");
		};
		assert!(
			reason.contains("16 bytes") && reason.contains("maxBufferSize"),
			"{reason}"
		);

		// An explicit identity encoding is not an encoding.
		let mut req = request(r#"{"model":"m"}"#);
		req
			.headers_mut()
			.insert(http::header::CONTENT_ENCODING, "identity".parse().unwrap());
		assert!(project_for_epp(&mut req, None).await.unwrap().is_some());
	}

	#[test]
	fn projection_errors_map_to_400_and_500() {
		use crate::proxy::ProxyError;
		let invalid = ProxyError::ExtProc(super::super::Error::InvalidRequestBody(
			"request body must be a JSON object".into(),
		));
		assert_eq!(
			invalid.to_string(),
			"ext_proc failed: invalid request body: request body must be a JSON object"
		);
		assert_eq!(invalid.into_response_with_grpc(false).status(), 400);
		for error in [
			super::super::Error::RequestBodyEncoding("unsupported Content-Encoding".into()),
			super::super::Error::RequestBodyTooLarge("request body exceeds the limit".into()),
			super::super::Error::PrefixCacheConfig("invalid prefixCache".into()),
			super::super::Error::PrefixCacheCompute("render failed".into()),
		] {
			let text = error.to_string();
			let resp = ProxyError::ExtProc(error).into_response_with_grpc(false);
			assert_eq!(resp.status(), 500, "{text}");
		}
	}

	/// Shapes the EPP's own parser would choke on are still hashed and stripped.
	#[tokio::test]
	async fn odd_shapes_are_projected_to_an_envelope() {
		use std::sync::Arc;
		let pc = PrefixCacheComputer::new(Arc::new(epp_prefix::PrefixCache::default())).unwrap();
		let image = "A".repeat(4096);
		for body in [
			format!(
				r#"{{"model":"m","messages":[{{"role":"user","content":[{{"type":"image_url","image_url":"{image}"}}]}}]}}"#
			),
			format!(
				r#"{{"model":"m","messages":[{{"role":"user","content":[{{"type":"image_url","image_url":{{"url":{{"url":"{image}"}}}}}}]}}]}}"#
			),
			format!(r#"{{"model":"m","messages":[{{"role":"user","content":{{"text":"{image}"}}}}]}}"#),
			format!(
				r#"{{"model":"m","messages":[{{"role":"user","content":"{image}"}}],"tools":"{image}"}}"#
			),
			format!(r#"{{"model":"m","input":[{{"role":"user","content":"{image}"}}]}}"#),
		] {
			let mut req = request(Box::leak(body.clone().into_boxed_str()));
			project_for_epp(&mut req, Some(&pc)).await.unwrap().unwrap();
			let projected = req.body().known_bytes().unwrap().clone();
			let obj: Map<String, Value> = serde_json::from_slice(&projected).unwrap();
			assert!(obj.contains_key(epp_prefix::ENVELOPE_FIELD), "{body:.80}");
			assert!(
				projected.len() < 1024,
				"prompt content leaked into the projection ({} bytes): {body:.80}",
				projected.len()
			);
		}
	}
}
