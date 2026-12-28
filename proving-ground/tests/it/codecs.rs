//! The codec samples (#328, ADR 0074) on `codecs.test`: one small sample per
//! codec that `canPlayType` or Media Capabilities can claim, each with its
//! expected decode result. A plain HTTP client reads the samples and their
//! expected results; a stock Chromium, never Goodfetch, decodes them and
//! shows what it finds. Each sample file is at most 256 KiB with a
//! `.source.toml` naming how it was generated (ADR 0062).

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::browser;
use crate::proving_ground::ProvingGround;

const SEED: u64 = 328;

const HOST: &str = "codecs.test";

/// The codecs every Chromium build decodes, royalty-free or out of patent.
const ROYALTY_FREE: [&str; 8] = ["vp8", "vp9", "av1", "opus", "vorbis", "flac", "pcm", "mp3"];

/// Expected contract for one listed codec sample.
struct ExpectedSample {
    name: &'static str,
    asked_type: &'static str,
    /// `Some(channels)` for audio samples; `None` for video samples.
    channels: Option<u8>,
}

/// Every codec a sample is for, with its literal expected codec string and
/// audio channel layout.
const EXPECTED_SAMPLES: [ExpectedSample; 16] = [
    ExpectedSample {
        name: "h264",
        asked_type: "video/mp4; codecs=\"avc1.42E01E\"",
        channels: None,
    },
    ExpectedSample {
        name: "hevc",
        asked_type: "video/mp4; codecs=\"hvc1.1.6.L30.90\"",
        channels: None,
    },
    ExpectedSample {
        name: "vp8",
        asked_type: "video/webm; codecs=\"vp8\"",
        channels: None,
    },
    ExpectedSample {
        name: "vp9",
        asked_type: "video/webm; codecs=\"vp09.00.10.08\"",
        channels: None,
    },
    ExpectedSample {
        name: "av1",
        asked_type: "video/mp4; codecs=\"av01.0.00M.08\"",
        channels: None,
    },
    ExpectedSample {
        name: "aac",
        asked_type: "audio/mp4; codecs=\"mp4a.40.2\"",
        channels: Some(1),
    },
    ExpectedSample {
        name: "he-aac",
        asked_type: "audio/mp4; codecs=\"mp4a.40.5\"",
        channels: Some(1),
    },
    ExpectedSample {
        name: "he-aac-v2",
        asked_type: "audio/mp4; codecs=\"mp4a.40.29\"",
        channels: Some(2),
    },
    ExpectedSample {
        name: "xhe-aac",
        asked_type: "audio/mp4; codecs=\"mp4a.40.42\"",
        channels: Some(1),
    },
    ExpectedSample {
        name: "mp3",
        asked_type: "audio/mpeg",
        channels: Some(1),
    },
    ExpectedSample {
        name: "opus",
        asked_type: "audio/webm; codecs=\"opus\"",
        channels: Some(1),
    },
    ExpectedSample {
        name: "vorbis",
        asked_type: "audio/ogg; codecs=\"vorbis\"",
        channels: Some(1),
    },
    ExpectedSample {
        name: "flac",
        asked_type: "audio/flac",
        channels: Some(1),
    },
    ExpectedSample {
        name: "pcm",
        asked_type: "audio/wav; codecs=\"1\"",
        channels: Some(1),
    },
    ExpectedSample {
        name: "ac3",
        asked_type: "audio/mp4; codecs=\"ac-3\"",
        channels: Some(1),
    },
    ExpectedSample {
        name: "eac3",
        asked_type: "audio/mp4; codecs=\"ec-3\"",
        channels: Some(1),
    },
];

fn samples_folder() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/codecs")
}

/// The samples the server lists, by name.
fn listed(proving_ground: &ProvingGround) -> Vec<Value> {
    let answer = proving_ground.get(&proving_ground.url(HOST, "/samples.json"));
    assert_eq!(answer.status, 200, "{}", answer.body);
    answer.json()["samples"]
        .as_array()
        .expect("the samples")
        .clone()
}

/// Required metadata keys in every fixture's `.source.toml`.
const REQUIRED_SOURCE_KEYS: [&str; 4] = ["generator", "version", "date", "command"];

/// Parses a fixture's `.source.toml` as valid TOML 1.0 and asserts that it
/// names a non-empty generator, version, date, and regeneration command.
fn assert_valid_source_toml(file: &str, source: &str) {
    let parsed: toml::Value =
        toml::from_str(source).unwrap_or_else(|error| panic!("{file} .source.toml: {error}"));
    for key in REQUIRED_SOURCE_KEYS {
        let value = parsed
            .get(key)
            .and_then(toml::Value::as_str)
            .unwrap_or_else(|| panic!("{file} .source.toml is missing string `{key}`"));
        assert!(
            !value.trim().is_empty(),
            "{file} .source.toml `{key}` must be non-empty"
        );
    }
}

/// Covers: story:2-91
#[test]
fn each_sample_is_served_as_its_file_with_its_media_type_and_expected_result() {
    let proving_ground = ProvingGround::start(SEED);

    let samples = listed(&proving_ground);
    let page = proving_ground.get(&proving_ground.url(HOST, "/"));
    let script = proving_ground.get_raw(&proving_ground.url(HOST, "/codecs.js"));

    let names: Vec<&str> = samples
        .iter()
        .map(|sample| sample["name"].as_str().expect("a name"))
        .collect();
    let expected_names: Vec<&str> = EXPECTED_SAMPLES.iter().map(|sample| sample.name).collect();
    assert_eq!(names, expected_names);
    for (sample, expected) in samples.iter().zip(EXPECTED_SAMPLES) {
        let file = sample["file"].as_str().expect("a file name");
        let served = proving_ground.get_raw(&proving_ground.url(HOST, &format!("/samples/{file}")));
        let path = samples_folder().join(file);
        let on_disk = std::fs::read(&path).expect("the sample's file exists");
        let source = std::fs::read_to_string(path.with_extension("source.toml"))
            .expect("the sample has its `.source.toml`");

        assert_eq!(served.status, 200, "{file}");
        assert_eq!(
            served.content_type.as_deref(),
            sample["media_type"].as_str(),
            "{file}"
        );
        assert!(served.body == on_disk, "{file} is served as generated");
        assert!(
            on_disk.len() <= 256 * 1024,
            "{file}: {} bytes",
            on_disk.len()
        );
        assert_valid_source_toml(file, &source);
        assert_eq!(sample["type"], json!(expected.asked_type), "{sample}");
        assert!(
            sample["type"]
                .as_str()
                .is_some_and(|kind| kind.starts_with(sample["media_type"].as_str().unwrap_or("?"))),
            "{sample}"
        );
        if let Some(channels) = expected.channels {
            assert_eq!(sample["kind"], json!("audio"), "{sample}");
            assert_eq!(
                sample["expected"],
                json!({ "channels": channels, "duration": 1.0, "frequency": 440 }),
                "{sample}"
            );
        } else {
            assert_eq!(sample["kind"], json!("video"), "{sample}");
            assert_eq!(
                sample["expected"],
                json!({ "width": 160, "height": 120, "duration": 1.0, "color": [0x20, 0x60, 0xc0] }),
                "{sample}"
            );
        }
    }
    assert_eq!(page.status, 200);
    assert!(page.body.contains("id=\"results\""), "{}", page.body);
    assert_eq!(
        (script.status, script.content_type.as_deref()),
        (200, Some("application/javascript"))
    );
    assert_eq!(
        proving_ground
            .get(&proving_ground.url(HOST, "/samples/missing.mp4"))
            .status,
        404
    );
}

/// Covers: story:2-91
#[test]
fn every_codec_a_stock_chromium_claims_decodes_its_sample_to_the_expected_result() {
    let proving_ground = ProvingGround::start(SEED);

    let results = browser::run(
        "codecs",
        "codecs",
        &proving_ground.url(HOST, "/"),
        json!({}),
    );

    let claimed = |name: &str| {
        let result = &results[name];
        result["can_play_type"]
            .as_str()
            .is_some_and(|answer| !answer.is_empty())
            || result["media_capabilities"]["supported"] == json!(true)
    };
    for expected in EXPECTED_SAMPLES {
        let name = expected.name;
        let result = &results[name];
        assert!(result.is_object(), "{name} has a result: {results}");
        if claimed(name) {
            assert_eq!(
                result["decoded"],
                json!(true),
                "{name} is claimed and decodes to its expected result: {result}"
            );
        }
    }
    for name in ROYALTY_FREE {
        assert!(claimed(name), "{name} is claimed: {}", results[name]);
    }
    if claimed("aac") {
        assert!(
            claimed("he-aac"),
            "he-aac is claimed whenever aac is claimed: {}",
            results["he-aac"]
        );
        assert!(
            claimed("he-aac-v2"),
            "he-aac-v2 is claimed whenever aac is claimed: {}",
            results["he-aac-v2"]
        );
    }
}
