//! Compiles the bundled libvpx 1.15.2 VP8 encoder (generic C, single-threaded,
//! zero H.264/VP9/decoder) and the small C shim in `csrc/vpx_vp8_shim.c`
//! (ADRs 0031, 0060 and 0130).
#![expect(
    clippy::disallowed_methods,
    reason = "build script runs synchronously at compile time and reads Cargo's env vars"
)]

use std::path::PathBuf;

/// Upstream libvpx 1.15.2 C sources required for the generic-C single-threaded
/// VP8 encoder (`CONFIG_VP8_ENCODER=1`, `CONFIG_VP8_DECODER=0`, `CONFIG_VP9=0`,
/// `CONFIG_MULTITHREAD=0`, `CONFIG_REALTIME_ONLY=1`).
const LIBVPX_VP8_ENCODER_SOURCES: &[&str] = &[
    "vp8/common/alloccommon.c",
    "vp8/common/blockd.c",
    "vp8/common/dequantize.c",
    "vp8/common/entropy.c",
    "vp8/common/entropymode.c",
    "vp8/common/entropymv.c",
    "vp8/common/extend.c",
    "vp8/common/filter.c",
    "vp8/common/findnearmv.c",
    "vp8/common/generic/systemdependent.c",
    "vp8/common/idct_blk.c",
    "vp8/common/idctllm.c",
    "vp8/common/loopfilter_filters.c",
    "vp8/common/mbpitch.c",
    "vp8/common/modecont.c",
    "vp8/common/quant_common.c",
    "vp8/common/reconinter.c",
    "vp8/common/reconintra.c",
    "vp8/common/reconintra4x4.c",
    "vp8/common/rtcd.c",
    "vp8/common/setupintrarecon.c",
    "vp8/common/swapyv12buffer.c",
    "vp8/common/treecoder.c",
    "vp8/common/vp8_loopfilter.c",
    "vp8/common/vp8_skin_detection.c",
    "vp8/encoder/bitstream.c",
    "vp8/encoder/boolhuff.c",
    "vp8/encoder/copy_c.c",
    "vp8/encoder/dct.c",
    "vp8/encoder/denoising.c",
    "vp8/encoder/encodeframe.c",
    "vp8/encoder/encodeintra.c",
    "vp8/encoder/encodemb.c",
    "vp8/encoder/encodemv.c",
    "vp8/encoder/lookahead.c",
    "vp8/encoder/mcomp.c",
    "vp8/encoder/modecosts.c",
    "vp8/encoder/onyx_if.c",
    "vp8/encoder/pickinter.c",
    "vp8/encoder/picklpf.c",
    "vp8/encoder/ratectrl.c",
    "vp8/encoder/rdopt.c",
    "vp8/encoder/segmentation.c",
    "vp8/encoder/tokenize.c",
    "vp8/encoder/treewriter.c",
    "vp8/encoder/vp8_quantize.c",
    "vp8/vp8_cx_iface.c",
    "vpx/src/vpx_codec.c",
    "vpx/src/vpx_encoder.c",
    "vpx/src/vpx_image.c",
    "vpx_dsp/bitwriter.c",
    "vpx_dsp/bitwriter_buffer.c",
    "vpx_dsp/intrapred.c",
    "vpx_dsp/prob.c",
    "vpx_dsp/psnr.c",
    "vpx_dsp/sad.c",
    "vpx_dsp/skin_detection.c",
    "vpx_dsp/sse.c",
    "vpx_dsp/subtract.c",
    "vpx_dsp/sum_squares.c",
    "vpx_dsp/variance.c",
    "vpx_dsp/vpx_dsp_rtcd.c",
    "vpx_mem/vpx_mem.c",
    "vpx_scale/generic/gen_scalers.c",
    "vpx_scale/generic/vpx_scale.c",
    "vpx_scale/generic/yv12config.c",
    "vpx_scale/generic/yv12extend.c",
    "vpx_scale/vpx_scale_rtcd.c",
    "vpx_util/vpx_thread.c",
];

fn main() {
    let manifest_dir = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR")
            .expect("invariant: CARGO_MANIFEST_DIR is set by Cargo for build scripts"),
    );
    let csrc_dir = manifest_dir.join("csrc");
    let config_dir = csrc_dir.join("config");
    let libvpx_dir = hwcodec_libvpx_src::source_dir();

    println!("cargo:rerun-if-changed=csrc/vpx_vp8_shim.h");
    println!("cargo:rerun-if-changed=csrc/vpx_vp8_shim.c");
    println!("cargo:rerun-if-changed=csrc/config/vpx_config.h");
    println!("cargo:rerun-if-changed=csrc/config/vpx_config.c");
    println!("cargo:rerun-if-changed=csrc/config/vpx_version.h");
    println!("cargo:rerun-if-changed=csrc/config/vp8_rtcd.h");
    println!("cargo:rerun-if-changed=csrc/config/vpx_dsp_rtcd.h");
    println!("cargo:rerun-if-changed=csrc/config/vpx_scale_rtcd.h");

    let mut build = cc::Build::new();
    build
        .include(&config_dir)
        .include(&csrc_dir)
        .include(&libvpx_dir)
        .opt_level(2)
        .warnings(false);

    for rel in LIBVPX_VP8_ENCODER_SOURCES {
        build.file(libvpx_dir.join(rel));
    }
    build.file(config_dir.join("vpx_config.c"));
    build.file(csrc_dir.join("vpx_vp8_shim.c"));
    build.compile("goodfetch_vpx_vp8");
}
