//! Deterministic benchmark scenarios for `goodfetch-identity-profile`
//! (ADR 0071): seeded profile generation from the embedded population and
//! browser version field refresh.

use goodfetch_identity_profile::{
    BrowserVersion, Constraints, EngineFamily, ExitFacts, IdentitySeed, generate,
    refresh_version_fields,
};

pub(crate) struct ProfileFixture {
    constraints: Constraints,
    exit: ExitFacts,
    version: BrowserVersion,
}

pub(crate) fn fixture() -> ProfileFixture {
    let constraints = Constraints::narrowed(EngineFamily::Chromium, &[], &[], &[])
        .expect("invariant: unconstrained Chromium narrowing succeeds");
    let exit = ExitFacts {
        country: Some("US".to_owned()),
        language: Some("en-US".to_owned()),
        time_zone: Some("America/New_York".to_owned()),
        geolocation: None,
        webrtc_address: None,
    };
    // Warm the lazy embedded population archive once outside the measured pass.
    let _ = generate(IdentitySeed(0), &constraints, exit.clone());
    let version = BrowserVersion::parse("156.0.8078.4").expect("invariant: valid browser version");
    ProfileFixture {
        constraints,
        exit,
        version,
    }
}

pub(crate) fn generate_and_refresh(fixture: &ProfileFixture, count: u64) -> usize {
    let mut total_ua_bytes = 0usize;
    for seed in 1..=count {
        let mut profile = generate(
            IdentitySeed(seed),
            &fixture.constraints,
            fixture.exit.clone(),
        );
        refresh_version_fields(&mut profile, fixture.version.clone());
        total_ua_bytes += profile.user_agent.len();
    }
    assert!(
        total_ua_bytes > 0,
        "generated profiles must have user agents"
    );
    total_ua_bytes
}
