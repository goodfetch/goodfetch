//! Live view WebRTC video streaming over `str0m` and single-threaded libvpx
//! VP8 (ADRs 0031, 0060 and 0130).
//!
//! Each Product's executable crate (`goodfetch-collie` and `goodfetch-foxhound`
//! behind their `executable` feature) passes [`contribution`] into its engine
//! composition; linked SDK engines omit it and stay on JPEG frames over the
//! Live view channel.

#![deny(unsafe_op_in_unsafe_fn)]

mod peer;
mod stun;
mod translate;
mod vp8;

use std::sync::Arc;

use goodfetch_engine::Contribution;

pub use vp8::parse_vp8_keyframe_dimensions;

/// The bundled upstream libvpx version linked into this crate (ADR 0018).
#[must_use]
pub const fn libvpx_version() -> &'static str {
    hwcodec_libvpx_src::VERSION
}

/// The engine [`Contribution`] registering Live view WebRTC VP8 video peers
/// (ADRs 0031, 0087 and 0130).
#[must_use]
pub fn contribution() -> Contribution {
    Contribution::new("goodfetch-live-view").with_live_view_webrtc(Arc::new(peer::Str0mPeerFactory))
}

#[cfg(test)]
mod tests {
    use super::{contribution, libvpx_version};

    #[test]
    fn bundled_libvpx_version_is_1_15_2() {
        assert_eq!(libvpx_version(), "1.15.2");
    }

    #[test]
    fn contribution_registers_live_view_webrtc() {
        let composition = goodfetch_engine::Composition::default().with(contribution());
        let names: Vec<&str> = composition.contributions().collect();
        assert_eq!(names, ["goodfetch-live-view"]);
    }
}
