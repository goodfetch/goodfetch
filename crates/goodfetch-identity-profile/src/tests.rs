//! A refresh of a drawn profile's version rewrites its version fields and
//! nothing else (story 8-36); the drawing and narrowing themselves are
//! tested through the public interface in `tests/it`.

use rstest::rstest;

use crate::{
    BrowserVersion, Constraints, EngineFamily, ExitFacts, IdentityProfile, IdentitySeed, generate,
    refresh_version_fields,
};

fn version(dotted: &str) -> BrowserVersion {
    BrowserVersion::parse(dotted).expect("a dotted version")
}

fn header<'a>(profile: &'a IdentityProfile, name: &str) -> Option<&'a str> {
    profile
        .http
        .headers
        .iter()
        .find(|(sent, _)| sent == name)
        .map(|(_, value)| value.as_str())
}

/// `profile` with its version fields emptied, so two profiles that differ
/// only by version compare equal.
fn without_version_fields(mut profile: IdentityProfile) -> IdentityProfile {
    profile.version = version("1.0");
    profile.user_agent.clear();
    profile.navigator.app_version.clear();
    if let Some(hints) = &mut profile.client_hints {
        hints.brands.clear();
        hints.full_version_list.clear();
        hints.ua_full_version.clear();
    }
    for (name, value) in &mut profile.http.headers {
        if name == "user-agent" || name == "sec-ch-ua" {
            value.clear();
        }
    }
    profile
}

fn chrome_on_windows() -> IdentityProfile {
    let constraints = Constraints::narrowed(
        EngineFamily::Chromium,
        &["windows".to_owned()],
        &[],
        &["chrome".to_owned()],
    )
    .expect("Chrome on Windows is drawn from");
    generate(IdentitySeed(7), &constraints, ExitFacts::default())
}

/// Covers: story:8-36
#[rstest]
#[case::chrome_131(
    "131.0.6778.85",
    "Chrome/131.0.0.0 ",
    r#""Google Chrome";v="131", "Chromium";v="131", "Not_A Brand";v="24""#
)]
#[case::chrome_120(
    "120.0.6099.109",
    "Chrome/120.0.0.0 ",
    r#""Not_A Brand";v="8", "Chromium";v="120", "Google Chrome";v="120""#
)]
fn a_refresh_rewrites_the_version_fields(
    #[case] dotted: &str,
    #[case] token: &str,
    #[case] sec_ch_ua: &str,
) {
    let mut refreshed = chrome_on_windows();

    refresh_version_fields(&mut refreshed, version(dotted));

    assert!(
        refreshed.user_agent.contains(token),
        "{}",
        refreshed.user_agent
    );
    assert_eq!(header(&refreshed, "sec-ch-ua"), Some(sec_ch_ua));
    assert_eq!(
        header(&refreshed, "user-agent"),
        Some(refreshed.user_agent.as_str())
    );
    let hints = refreshed
        .client_hints
        .as_ref()
        .expect("Chrome has client hints");
    assert_eq!(hints.ua_full_version, dotted);
    assert!(
        hints
            .full_version_list
            .iter()
            .any(|entry| entry.brand == "Google Chrome" && entry.version == dotted)
    );
}

/// Covers: story:8-36
#[test]
fn a_refresh_changes_nothing_but_the_version_fields() {
    let drawn = chrome_on_windows();
    let mut refreshed = drawn.clone();

    refresh_version_fields(&mut refreshed, version("131.0.6778.85"));

    assert_eq!(
        without_version_fields(refreshed),
        without_version_fields(drawn)
    );
}

/// Covers: story:8-36
#[test]
fn a_firefox_refresh_rewrites_its_release_tokens() {
    let mut refreshed = generate(
        IdentitySeed(3),
        &Constraints::narrowed(EngineFamily::Firefox, &[], &[], &[])
            .expect("Firefox's whole population is drawn from"),
        ExitFacts::default(),
    );

    refresh_version_fields(&mut refreshed, version("150.0"));

    assert!(
        refreshed.user_agent.contains("rv:150.0)"),
        "{}",
        refreshed.user_agent
    );
    assert!(refreshed.user_agent.ends_with(" Firefox/150.0"));
    assert_eq!(refreshed.version.major(), 150);
}

#[test]
fn refresh_chromium_user_agent_rewrites_chrome_and_edge_tokens() {
    assert_eq!(
        crate::refresh_chromium_user_agent(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0",
            156,
        ),
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/156.0.0.0 Safari/537.36 Edg/156.0.0.0",
    );
    assert_eq!(
        crate::refresh_chromium_user_agent(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
            156,
        ),
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/156.0.0.0 Safari/537.36",
    );
}

#[test]
fn every_dataset_video_card_derives_coherent_webgpu_metadata() {
    use std::collections::BTreeSet;

    use crate::{Os, WebGpuBackend};

    let mut seen_oses = BTreeSet::new();
    let mut distinct_cards = BTreeSet::new();

    for candidate in crate::candidates::all() {
        let os = candidate.kind.os;
        seen_oses.insert(os);
        let expected_backend = match os {
            Os::Windows => WebGpuBackend::D3d12,
            Os::Macos => WebGpuBackend::Metal,
            Os::Linux | Os::Android => WebGpuBackend::Vulkan,
        };
        for (card, _) in &candidate.video_card {
            distinct_cards.insert((os, card.vendor.clone(), card.renderer.clone()));
            let gpu = &card.webgpu;
            assert_eq!(gpu.backend, expected_backend, "{card:?}");
            assert!(!gpu.vendor.is_empty(), "{card:?}");
            assert_eq!(gpu.vendor, gpu.vendor.to_ascii_lowercase(), "{card:?}");
            assert_ne!(gpu.vendor, "unknown", "{card:?}");
            assert!(!gpu.device.is_empty(), "{card:?}");
            assert_eq!(gpu.device, gpu.device.to_ascii_lowercase(), "{card:?}");
            assert!(!gpu.description.is_empty(), "{card:?}");
            assert!(!gpu.description.contains("ANGLE ("), "{card:?}");
            assert!(!gpu.description.contains("Direct3D11"), "{card:?}");
            assert!(!gpu.description.contains("OpenGL ES"), "{card:?}");
            let lower_renderer = card.renderer.to_ascii_lowercase();
            let software = lower_renderer.contains("swiftshader")
                || lower_renderer.contains("llvmpipe")
                || lower_renderer.contains("microsoft basic render");
            assert_eq!(gpu.is_fallback_adapter, software, "{card:?}");
            if software {
                assert!(gpu.architecture.is_empty(), "{card:?}");
            } else {
                assert!(!gpu.architecture.is_empty(), "{card:?}");
                assert_eq!(
                    gpu.architecture,
                    gpu.architecture.to_ascii_lowercase(),
                    "{card:?}"
                );
            }
        }
    }

    assert_eq!(
        seen_oses,
        BTreeSet::from([Os::Windows, Os::Macos, Os::Linux, Os::Android])
    );
    assert!(
        distinct_cards.len() >= 500,
        "expected broad dataset coverage, saw {}",
        distinct_cards.len()
    );
}

#[test]
fn webgpu_derivation_matches_expected_adapters_across_operating_systems() {
    use crate::{Os, WebGpuBackend, webgpu};

    let win = webgpu::derive(
        "Google Inc. (NVIDIA)",
        "ANGLE (NVIDIA, NVIDIA GeForce RTX 3060 (0x00002504) Direct3D11 vs_5_0 ps_5_0, D3D11)",
        Os::Windows,
    );
    assert_eq!(win.vendor, "nvidia");
    assert_eq!(win.architecture, "ampere");
    assert_eq!(win.device, "0x2504");
    assert_eq!(win.description, "NVIDIA GeForce RTX 3060");
    assert_eq!(win.backend, WebGpuBackend::D3d12);
    assert!(!win.is_fallback_adapter);

    let mac = webgpu::derive(
        "Google Inc. (Apple)",
        "ANGLE (Apple, ANGLE Metal Renderer: Apple M3 Pro, Unspecified Version)",
        Os::Macos,
    );
    assert_eq!(mac.vendor, "apple");
    assert_eq!(mac.architecture, "metal-3");
    assert_eq!(mac.device, "apple-m3-pro");
    assert_eq!(mac.description, "Apple M3 Pro");
    assert_eq!(mac.backend, WebGpuBackend::Metal);
    assert!(!mac.is_fallback_adapter);

    let linux = webgpu::derive(
        "Google Inc. (AMD)",
        "ANGLE (AMD, AMD Radeon 780M Graphics (radeonsi phoenix ACO), OpenGL ES 3.2)",
        Os::Linux,
    );
    assert_eq!(linux.vendor, "amd");
    assert_eq!(linux.architecture, "rdna-3");
    assert_eq!(linux.backend, WebGpuBackend::Vulkan);
    assert!(!linux.is_fallback_adapter);

    let android = webgpu::derive(
        "Google Inc. (Qualcomm)",
        "ANGLE (Qualcomm, Adreno (TM) 740, OpenGL ES 3.2)",
        Os::Android,
    );
    assert_eq!(android.vendor, "qualcomm");
    assert_eq!(android.architecture, "adreno-7xx");
    assert_eq!(android.description, "Adreno (TM) 740");
    assert_eq!(android.backend, WebGpuBackend::Vulkan);
    assert!(!android.is_fallback_adapter);

    let fallback = webgpu::derive(
        "Google Inc. (Google)",
        "ANGLE (Google, Vulkan 1.3.0 (SwiftShader Device (Subzero) (0x0000C0DE)), SwiftShader driver)",
        Os::Linux,
    );
    assert_eq!(fallback.vendor, "google");
    assert_eq!(fallback.architecture, "");
    assert_eq!(fallback.device, "0xc0de");
    assert!(fallback.is_fallback_adapter);
}
