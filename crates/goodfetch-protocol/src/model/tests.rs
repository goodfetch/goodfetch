use serde_json::json;

use super::{ModelResponse, ModelResponsePart, ModelTokens};

fn tokens() -> serde_json::Value {
    json!({
        "input_tokens": 1200,
        "cache_read_tokens": 1000,
        "cache_write_tokens": 0,
        "output_tokens": 80,
        "reasoning_tokens": 30
    })
}

/// A stream ends with the whole response, its token counts included, after
/// the text it streamed in pieces.
#[test]
fn a_streams_last_part_carries_the_whole_response_and_its_tokens() {
    let parts = json!([
        { "kind": "text", "text": "The title is " },
        { "kind": "text", "text": "Dune." },
        {
            "kind": "done",
            "response": {
                "text": "The title is Dune.",
                "finish_reason": "stop",
                "usage": tokens()
            }
        }
    ]);

    let read: Vec<ModelResponsePart> = serde_json::from_value(parts.clone()).unwrap();

    let Some(ModelResponsePart::Done { response }) = read.last() else {
        panic!("the last part is no response: {read:?}");
    };
    assert_eq!(
        response.usage,
        ModelTokens {
            input_tokens: 1200,
            cache_read_tokens: 1000,
            cache_write_tokens: 0,
            output_tokens: 80,
            reasoning_tokens: 30,
        }
    );
    assert_eq!(serde_json::to_value(&read).unwrap(), parts);
}

/// A provider that reports no token counts gives no response: the driver
/// counts every call (ADR 0101), so an adapter must say what it used.
#[test]
fn a_response_without_its_token_counts_is_refused() {
    let sent = json!({ "text": "Dune.", "finish_reason": "stop" });

    let read = serde_json::from_value::<ModelResponse>(sent);

    assert!(read.is_err(), "{read:?}");
}

/// A finish reason a newer engine or provider gives is kept as it is, so a
/// safety signal this reader does not know is still journaled.
#[test]
fn a_finish_reason_this_reader_does_not_know_is_kept() {
    let sent = json!({
        "text": "",
        "finish_reason": "a_newer_reason",
        "refusal": "I can't help with that.",
        "usage": tokens()
    });

    let read: ModelResponse = serde_json::from_value(sent.clone()).unwrap();

    assert_eq!(read.finish_reason, "a_newer_reason");
    assert_eq!(serde_json::to_value(&read).unwrap(), sent);
}

#[test]
fn model_reference_parses_provider_and_verbatim_model_id() {
    let reference = super::ModelReference::parse("vercel/anthropic/claude-sonnet-4.5").unwrap();
    assert_eq!(reference.provider(), "vercel");
    assert_eq!(reference.model_id(), "anthropic/claude-sonnet-4.5");
    assert_eq!(reference.as_str(), "vercel/anthropic/claude-sonnet-4.5");

    let local = super::ModelReference::parse("ollama/qwen3:8b").unwrap();
    assert_eq!(local.provider(), "ollama");
    assert_eq!(local.model_id(), "qwen3:8b");

    for invalid in [
        "gpt-5-mini",
        "",
        "/qwen3",
        "lab/",
        "Lab/qwen3",
        "-lab/qwen3",
        "lab/ qwen3",
        "lab/qwen3\n",
    ] {
        assert!(
            super::ModelReference::parse(invalid).is_err(),
            "expected invalid model reference: {invalid:?}"
        );
    }
}

#[test]
fn declared_model_provider_requires_valid_base_url_and_secret_references() {
    let valid = json!({
        "format": "openai",
        "base_url": "http://127.0.0.1:8080/v1",
        "api_key": "env:LAB_API_KEY",
        "headers": { "x-tenant": "env:LAB_TENANT" }
    });
    assert!((super::DECLARED_MODEL_PROVIDER_SHAPE.check)(&valid).is_ok());

    let no_auth = json!({
        "format": "openai",
        "base_url": "http://model.test:9000/v1"
    });
    assert!((super::DECLARED_MODEL_PROVIDER_SHAPE.check)(&no_auth).is_ok());

    let literal_secret = "sk-literal-canary-never-echoed";
    let bad_api_key = json!({
        "format": "openai",
        "base_url": "https://api.example.test/v1",
        "api_key": literal_secret
    });
    let err = (super::DECLARED_MODEL_PROVIDER_SHAPE.check)(&bad_api_key).unwrap_err();
    assert!(
        !err.contains(literal_secret),
        "error must not echo secret: {err}"
    );

    let bad_header_secret = json!({
        "format": "openai",
        "base_url": "https://api.example.test/v1",
        "headers": { "x-api-key": literal_secret }
    });
    let err = (super::DECLARED_MODEL_PROVIDER_SHAPE.check)(&bad_header_secret).unwrap_err();
    assert!(
        !err.contains(literal_secret),
        "error must not echo secret: {err}"
    );

    for forbidden in ["Authorization", "authorization", "Host", "Content-Length"] {
        let entry = json!({
            "format": "openai",
            "base_url": "https://api.example.test/v1",
            "headers": { forbidden: "env:LAB_SECRET" }
        });
        assert!(
            (super::DECLARED_MODEL_PROVIDER_SHAPE.check)(&entry).is_err(),
            "expected forbidden header to be rejected: {forbidden}"
        );
    }

    let valid_ipv6 = json!({
        "format": "openai",
        "base_url": "http://[::1]:8080/v1"
    });
    assert!((super::DECLARED_MODEL_PROVIDER_SHAPE.check)(&valid_ipv6).is_ok());

    for bad_url in [
        "ftp://example.test/v1",
        "https://user:pass@example.test/v1",
        "https://@example.test/v1",
        "https://example.test/v1?key=1",
        "https://example.test/v1#frag",
        "http:///v1",
        "https://example.test:0/v1",
        "https://example.test/v1\r\n",
        "https://[bad]/v1",
        "https://[fe80::1%25eth0]/v1",
        "https://[fe80::1%eth0]/v1",
        "https://example.test\\v1",
    ] {
        let entry = json!({ "format": "openai", "base_url": bad_url });
        assert!(
            (super::DECLARED_MODEL_PROVIDER_SHAPE.check)(&entry).is_err(),
            "expected rejected base_url: {bad_url:?}"
        );
    }
}

#[test]
fn model_reference_rejects_overlong_input_and_provider_names() {
    let huge = format!("lab/{}", "a".repeat(300));
    assert!(matches!(
        super::ModelReference::parse(&huge),
        Err(super::ModelReferenceError::TooLong { .. })
    ));

    let long_provider = format!("{}/qwen3", "a".repeat(65));
    assert!(matches!(
        super::ModelReference::parse(&long_provider),
        Err(super::ModelReferenceError::InvalidProvider(_))
    ));
    assert!(!super::is_valid_provider_name(&"a".repeat(65)));
    assert!(super::is_valid_provider_name(&"a".repeat(64)));
}
